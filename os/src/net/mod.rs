//! Kernel TCP/IP/UDP/ICMP stack (`smoltcp`), QoS dual-budget throttling,
//! TCP client transport for NBD, and user-space UDP
//! socket service.
//!
//! Execution model (OS-PRD DEC-2 candidate E):
//! * `netd` is the single owner worker that actually drives `Interface::poll`.
//!   It sleeps on `NETD_WAKE` (notified by the NIC IRQ / task kicks) or on the
//!   deadline returned by `smoltcp`'s `poll_delay()` -- no fixed 1 ms polling.
//! * Request paths (`TcpConn`, UDP syscalls, QoS gate) only take the short
//!   `NET_STACK` critical section to inspect/submit socket state, release it,
//!   then sleep on object-local `EventState` bits with deadlines/cancel.  They
//!   never hold `NET_STACK` across a wait and never spin with
//!   `poll()+yield_now()`.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{self, Device, DeviceCapabilities, Medium};
use smoltcp::socket::tcp::{self, State as TcpState};
use smoltcp::socket::udp::{
    self, PacketBuffer as UdpPacketBuffer, PacketMetadata as UdpPacketMeta,
};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, IpEndpoint, Ipv4Address};

use crate::arch::IrqLock;
use crate::bootinfo::BootInfo;
use crate::drivers::net::{self as drv_net, PacketDevice, MAX_ETH_FRAME};
use crate::drivers::plic;
use crate::errno;
use crate::sync::{Deadline, EventMask, EventState, WaitError, WakeBatch};
use crate::task::{self, TaskMutex};

/// QoS dual-limit constants inspired by `transfer_window.py` (`SPEC §5.4`).
pub const MAX_NBD_INFLIGHT_SLOTS: usize = 2;
pub const MAX_NBD_INFLIGHT_BYTES: usize = 65536;
const UDP_ECHO_BURST_BUDGET: usize = 16;

const TCP_RX_BUF_BYTES: usize = 65536;
const TCP_TX_BUF_BYTES: usize = 16384;
const UDP_META_SLOTS: usize = 32;
const UDP_DATA_BUF_BYTES: usize = 32768;

#[derive(Clone, Copy, Debug, Default)]
pub struct NetStats {
    pub present: bool,
    pub link_up: bool,
    pub dev_name: &'static str,
    pub mac: [u8; 6],
    pub local_ip: [u8; 4],
    pub host_ip: [u8; 4],
    pub irq: u32,
    pub irq_count: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub tx_errors: u64,
    pub udp_rx_pkts: u64,
    pub udp_tx_pkts: u64,
    pub nbd_throttled_yields: u64,
    pub poll_cycles: u64,
}

struct NetPhyAdapter {
    dev: Box<dyn PacketDevice>,
    rx_packets: u64,
    tx_packets: u64,
    rx_bytes: u64,
    tx_bytes: u64,
    tx_errors: u64,
}

struct NetRxToken {
    buf: Vec<u8>,
}

impl phy::RxToken for NetRxToken {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(&self.buf)
    }
}

struct NetTxToken<'a> {
    phy: &'a mut NetPhyAdapter,
}

impl<'a> phy::TxToken for NetTxToken<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut frame = vec![0u8; len];
        let r = f(&mut frame);
        match self.phy.dev.send_tx(&frame) {
            Ok(()) => {
                self.phy.tx_packets += 1;
                self.phy.tx_bytes += len as u64;
            }
            Err(_) => {
                self.phy.tx_errors += 1;
            }
        }
        r
    }
}

impl Device for NetPhyAdapter {
    type RxToken<'a>
        = NetRxToken
    where
        Self: 'a;
    type TxToken<'a>
        = NetTxToken<'a>
    where
        Self: 'a;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        let mut tmp = [0u8; MAX_ETH_FRAME];
        let n = self.dev.poll_rx(&mut tmp)?;
        self.rx_packets += 1;
        self.rx_bytes += n as u64;
        let rx = NetRxToken {
            buf: tmp[..n].to_vec(),
        };
        let tx = NetTxToken { phy: self };
        Some((rx, tx))
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        Some(NetTxToken { phy: self })
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut caps = DeviceCapabilities::default();
        caps.medium = Medium::Ethernet;
        caps.max_transmission_unit = 1514;
        caps.max_burst_size = Some(8);
        caps
    }
}

struct UserUdpEntry {
    handle: SocketHandle,
    bound_port: u16,
    events: Arc<EventState>,
}

struct NetStackInner {
    phy: NetPhyAdapter,
    iface: Interface,
    sockets: SocketSet<'static>,
    local_ip: [u8; 4],
    host_ip: [u8; 4],
    game_udp_port: u16,
    nbd_port: u16,
    next_ephemeral_port: u16,
    kernel_udp_echo: Option<SocketHandle>,
    next_udp_id: u32,
    user_udp: BTreeMap<u32, UserUdpEntry>,
    /// Per-TCP-connection readiness events, keyed by smoltcp socket handle.
    tcp_events: BTreeMap<SocketHandle, Arc<EventState>>,
    udp_rx_pkts: u64,
    udp_tx_pkts: u64,
    poll_cycles: u64,
    last_udp_activity: bool,
}

impl NetStackInner {
    fn now() -> Instant {
        // Pure integer microseconds since boot (0 FP).
        Instant::from_micros((task::monotonic_ns() / 1000) as i64)
    }

    fn alloc_ephemeral_port(&mut self) -> u16 {
        let p = self.next_ephemeral_port;
        self.next_ephemeral_port = if p >= 64000 { 49152 } else { p + 1 };
        p
    }

    fn create_udp_socket(sockets: &mut SocketSet<'static>) -> SocketHandle {
        let rx_buf = UdpPacketBuffer::new(
            vec![UdpPacketMeta::EMPTY; UDP_META_SLOTS],
            vec![0u8; UDP_DATA_BUF_BYTES],
        );
        let tx_buf = UdpPacketBuffer::new(
            vec![UdpPacketMeta::EMPTY; UDP_META_SLOTS],
            vec![0u8; UDP_DATA_BUF_BYTES],
        );
        sockets.add(udp::Socket::new(rx_buf, tx_buf))
    }

    fn ensure_kernel_udp_echo(&mut self) {
        if self.kernel_udp_echo.is_some() || self.game_udp_port == 0 {
            return;
        }
        // Only enable kernel echo if no user socket owns game_udp_port.
        if self
            .user_udp
            .values()
            .any(|u| u.bound_port == self.game_udp_port)
        {
            return;
        }
        let h = Self::create_udp_socket(&mut self.sockets);
        let sock = self.sockets.get_mut::<udp::Socket>(h);
        if sock.bind(self.game_udp_port).is_ok() {
            self.kernel_udp_echo = Some(h);
        } else {
            self.sockets.remove(h);
        }
    }

    fn poll_once(&mut self) {
        let _ = drv_net::take_irq_pending();
        let ts = Self::now();
        let _ = self.iface.poll(ts, &mut self.phy, &mut self.sockets);
        self.poll_cycles += 1;

        // High-priority UDP QoS lane: service kernel UDP echo on game_udp_port before NBD work.
        let mut echoed = 0usize;
        if let Some(eh) = self.kernel_udp_echo {
            let mut pkt_buf = [0u8; 1500];
            let sock = self.sockets.get_mut::<udp::Socket>(eh);
            while echoed < UDP_ECHO_BURST_BUDGET && sock.can_recv() && sock.can_send() {
                match sock.recv_slice(&mut pkt_buf) {
                    Ok((len, meta)) => {
                        self.udp_rx_pkts += 1;
                        if sock.send_slice(&pkt_buf[..len], meta.endpoint).is_ok() {
                            self.udp_tx_pkts += 1;
                        }
                        echoed += 1;
                    }
                    Err(_) => break,
                }
            }
        }
        self.last_udp_activity = echoed > 0;
        UDP_ACTIVE.store(self.last_udp_activity, Ordering::Release);
        if echoed > 0 {
            let ts2 = Self::now();
            let _ = self.iface.poll(ts2, &mut self.phy, &mut self.sockets);
        }
    }

    fn refresh_all_events(&self) -> Vec<WakeBatch> {
        let mut batches = Vec::new();
        for (&h, ev) in self.tcp_events.iter() {
            let desired = tcp_event_mask(self.sockets.get::<tcp::Socket>(h));
            if let Some(batch) = publish_mask(ev, desired) {
                batches.push(batch);
            }
        }
        for entry in self.user_udp.values() {
            let desired = udp_event_mask(self.sockets.get::<udp::Socket>(entry.handle));
            if let Some(batch) = publish_mask(&entry.events, desired) {
                batches.push(batch);
            }
        }
        // Wake any `udp_poll_readable` waiters after every poll cycle.
        let activity = NET_ACTIVITY.notify(EventMask::READABLE);
        if !activity.is_empty() {
            batches.push(activity);
        }
        batches
    }
}

/// Publish the exact readiness mask of an object: clear stale bits, then
/// notify the current true bits (sticky level-triggered).  Must be called with
/// `NET_STACK` held (or before waiters exist) so condition changes and event
/// bit updates are ordered with respect to waiters' check/clear.
fn publish_mask(events: &EventState, desired: EventMask) -> Option<WakeBatch> {
    let batch = events.sync(desired);
    if batch.is_empty() {
        None
    } else {
        Some(batch)
    }
}

fn tcp_event_mask(sock: &tcp::Socket<'_>) -> EventMask {
    let state = sock.state();
    let mut mask = EventMask::NONE;
    if sock.can_recv() {
        mask |= EventMask::READABLE;
    }
    if sock.can_send() {
        mask |= EventMask::WRITABLE;
    }
    match state {
        TcpState::Established => {}
        TcpState::CloseWait => {
            // Peer sent FIN; buffered bytes stay READABLE, then close is visible.
            mask |= EventMask::PEER_CLOSED;
        }
        TcpState::Closed => {
            mask |= EventMask::PEER_CLOSED | EventMask::ERROR;
        }
        TcpState::Closing | TcpState::TimeWait | TcpState::LastAck => {
            mask |= EventMask::PEER_CLOSED;
        }
        _ => {}
    }
    if !sock.is_active() && state != TcpState::Closed {
        mask |= EventMask::PEER_CLOSED | EventMask::ERROR;
    }
    mask
}

fn udp_event_mask(sock: &udp::Socket<'_>) -> EventMask {
    let mut mask = EventMask::NONE;
    if sock.can_recv() {
        mask |= EventMask::READABLE;
    }
    if sock.can_send() {
        mask |= EventMask::WRITABLE;
    }
    mask
}

fn refresh_tcp_in(
    sockets: &SocketSet<'static>,
    handle: SocketHandle,
    events: &EventState,
) -> Option<WakeBatch> {
    publish_mask(events, tcp_event_mask(sockets.get::<tcp::Socket>(handle)))
}

fn refresh_udp_in(
    sockets: &SocketSet<'static>,
    handle: SocketHandle,
    events: &EventState,
) -> Option<WakeBatch> {
    publish_mask(events, udp_event_mask(sockets.get::<udp::Socket>(handle)))
}

static NET_READY: AtomicBool = AtomicBool::new(false);
static NET_STACK: TaskMutex<Option<NetStackInner>> = TaskMutex::new(None);
static NBD_INFLIGHT_SLOTS: AtomicUsize = AtomicUsize::new(0);
static NBD_INFLIGHT_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Wakes `netd` when the NIC IRQ fires or a task submits new socket work.
static NETD_WAKE: EventState = EventState::new();
/// Notified after every netd poll for multi-socket `udp_poll_readable`.
static NET_ACTIVITY: EventState = EventState::new();
/// QoS gate: WRITABLE iff the NBD in-flight gate is completely drained.
static NBD_EVENTS: EventState = EventState::new();
static UDP_ACTIVE: AtomicBool = AtomicBool::new(false);
static NBD_THROTTLED_YIELDS: AtomicU64 = AtomicU64::new(0);

/// Notify `netd` that new work is available (IRQ/notifier context safe).
pub fn notify_irq() {
    let batch = NETD_WAKE.notify(EventMask::READABLE);
    if !batch.is_empty() {
        let _ = task::wake_batch(batch);
    }
}

fn kick_netd() {
    notify_irq();
}

/// Probe NIC, initialize `smoltcp`, register PLIC IRQ, and return `true` if networking is active.
pub fn init(info: &BootInfo) -> bool {
    let dev = match drv_net::probe_device(info) {
        Some(d) => d,
        None => return false,
    };

    let mac = dev.mac_addr();
    let irq = dev.irq_num();
    if irq != 0 {
        plic::set_priority(irq, 1);
        plic::enable_irq(irq);
    }

    let mut phy = NetPhyAdapter {
        dev,
        rx_packets: 0,
        tx_packets: 0,
        rx_bytes: 0,
        tx_bytes: 0,
        tx_errors: 0,
    };

    let config = Config::new(HardwareAddress::Ethernet(EthernetAddress(mac)));
    let mut iface = Interface::new(config, &mut phy, NetStackInner::now());
    let local_ipv4 = Ipv4Address::from_octets(info.ipv4_addr);
    let host_ipv4 = Ipv4Address::from_octets(info.host_ipv4);
    iface.update_ip_addrs(|addrs| {
        let _ = addrs.push(IpCidr::new(IpAddress::Ipv4(local_ipv4), 24));
    });
    let _ = iface.routes_mut().add_default_ipv4_route(host_ipv4);

    let sockets = SocketSet::new(Vec::new());
    let mut inner = NetStackInner {
        phy,
        iface,
        sockets,
        local_ip: info.ipv4_addr,
        host_ip: info.host_ipv4,
        game_udp_port: info.game_udp_port,
        nbd_port: info.nbd_port,
        // A host can still have the previous JTAG boot's TCP sessions open.
        next_ephemeral_port: 49152 + (crate::arch::rdtime() % 14849) as u16,
        kernel_udp_echo: None,
        next_udp_id: 1,
        user_udp: BTreeMap::new(),
        tcp_events: BTreeMap::new(),
        udp_rx_pkts: 0,
        udp_tx_pkts: 0,
        poll_cycles: 0,
        last_udp_activity: false,
    };
    inner.ensure_kernel_udp_echo();
    inner.poll_once();

    *NET_STACK.lock() = Some(inner);
    NET_READY.store(true, Ordering::Release);
    true
}

pub fn is_available() -> bool {
    NET_READY.load(Ordering::Acquire)
}

/// Poll the stack once outside netd (kept for init/diagnostics); this is not a
/// waiting primitive and is never called in a loop.
pub fn poll() {
    let _ = poll_stack_once();
}

/// Single netd poll step: poll smoltcp, refresh per-object events, return the
/// next `smoltcp` poll delay in nanoseconds (None = no timer deadline).
fn poll_stack_once() -> Option<u64> {
    let mut batches: Vec<WakeBatch> = Vec::new();
    let delay_ns;
    {
        let mut guard = NET_STACK.lock();
        if let Some(ref mut s) = *guard {
            s.poll_once();
            batches = s.refresh_all_events();
            let now = NetStackInner::now();
            delay_ns = s
                .iface
                .poll_delay(now, &s.sockets)
                .map(|d| d.total_micros().saturating_mul(1000));
        } else {
            delay_ns = None;
        }
    }
    for batch in batches {
        let _ = task::wake_batch(batch);
    }
    delay_ns
}

pub fn stats() -> NetStats {
    if !is_available() {
        return NetStats::default();
    }
    let guard = NET_STACK.lock();
    match *guard {
        Some(ref s) => NetStats {
            present: true,
            link_up: s.phy.dev.link_up(),
            dev_name: s.phy.dev.name(),
            mac: s.phy.dev.mac_addr(),
            local_ip: s.local_ip,
            host_ip: s.host_ip,
            irq: s.phy.dev.irq_num(),
            irq_count: drv_net::irq_count(),
            rx_packets: s.phy.rx_packets,
            tx_packets: s.phy.tx_packets,
            rx_bytes: s.phy.rx_bytes,
            tx_bytes: s.phy.tx_bytes,
            tx_errors: s.phy.tx_errors,
            udp_rx_pkts: s.udp_rx_pkts,
            udp_tx_pkts: s.udp_tx_pkts,
            nbd_throttled_yields: NBD_THROTTLED_YIELDS.load(Ordering::Relaxed),
            poll_cycles: s.poll_cycles,
        },
        None => NetStats::default(),
    }
}

/// QoS dual-budget admission for NBD background read transfers (slots + bytes cap).
pub fn qos_acquire_nbd(bytes: usize) {
    let want = bytes.min(MAX_NBD_INFLIGHT_BYTES);
    loop {
        // Preserve the previous UDP-priority behavior: if the last poll had
        // UDP echo activity, account one cooperative yield before admitting
        // the background NBD transfer.  This is a one-shot yield, not a
        // poll()+yield_now() retry loop.
        if UDP_ACTIVE.load(Ordering::Acquire) {
            NBD_THROTTLED_YIELDS.fetch_add(1, Ordering::Relaxed);
            task::yield_now();
        }
        let (acquired, batch) = {
            let mut gate = NBD_GATE.lock();
            let fits = gate.slots < MAX_NBD_INFLIGHT_SLOTS
                && gate.bytes.saturating_add(want) <= MAX_NBD_INFLIGHT_BYTES;
            if fits {
                gate.slots += 1;
                gate.bytes += want;
                let batch = publish_mask(&NBD_EVENTS, nbd_gate_mask(&gate));
                (true, batch)
            } else {
                let batch = publish_mask(&NBD_EVENTS, nbd_gate_mask(&gate));
                (false, batch)
            }
        };
        if let Some(batch) = batch {
            let _ = task::wake_batch(batch);
        }
        if acquired {
            return;
        }
        match task::wait_events_current_ignoring_cancel(
            &NBD_EVENTS,
            EventMask::WRITABLE,
            Deadline::Infinite,
        ) {
            Ok(_) | Err(WaitError::TimedOut) | Err(WaitError::Canceled) => {
                // Re-check the gate; a one-shot cancel latch is harmless.
            }
        }
    }
}

pub fn qos_release_nbd(bytes: usize) {
    let want = bytes.min(MAX_NBD_INFLIGHT_BYTES);
    let batch = {
        let mut gate = NBD_GATE.lock();
        gate.slots = gate.slots.saturating_sub(1);
        gate.bytes = gate.bytes.saturating_sub(want);
        publish_mask(&NBD_EVENTS, nbd_gate_mask(&gate))
    };
    if let Some(batch) = batch {
        let _ = task::wake_batch(batch);
    }
}

struct NbdGateState {
    slots: usize,
    bytes: usize,
}

static NBD_GATE: IrqLock<NbdGateState> = IrqLock::new(NbdGateState { slots: 0, bytes: 0 });

fn nbd_gate_mask(gate: &NbdGateState) -> EventMask {
    if gate.slots == 0 && gate.bytes == 0 {
        EventMask::WRITABLE
    } else {
        EventMask::NONE
    }
}

/// Background kernel worker that owns `smoltcp` polling.
///
/// Wakes on NIC IRQ / task kick (`NETD_WAKE`), or on the deadline derived from
/// `Interface::poll_delay()`.  No fixed 1 ms polling loop.
pub extern "C" fn netd_task_entry(_arg: usize) -> ! {
    crate::arch::set_sstatus_bits(crate::arch::SSTATUS_SIE);
    loop {
        // Clear before polling; a kick/IRQ arriving during or after the poll
        // leaves the sticky bit set so the following wait returns immediately.
        NETD_WAKE.clear(EventMask::READABLE);
        let delay_ns = poll_stack_once();
        let deadline = match delay_ns {
            Some(ns) => Deadline::at(task::monotonic_ns().saturating_add(ns)),
            None => Deadline::Infinite,
        };
        match task::wait_events_current(&NETD_WAKE, EventMask::READABLE, deadline) {
            Ok(_) | Err(WaitError::TimedOut) | Err(WaitError::Canceled) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Blocking TCP Client (used by NBD client)
// ---------------------------------------------------------------------------

pub struct TcpConn {
    handle: Option<SocketHandle>,
    events: Arc<EventState>,
}

enum TcpOpStep {
    Done,
    Wait,
    Closed,
    Err(i32),
}

impl TcpConn {
    fn wait_mask_error(err: WaitError, timed_out: i32) -> i32 {
        match err {
            WaitError::TimedOut => timed_out,
            WaitError::Canceled => -errno::EINTR,
        }
    }

    pub fn connect(remote_ip: [u8; 4], remote_port: u16, timeout_ms: u64) -> Result<Self, i32> {
        if !is_available() {
            return Err(-errno::EIO);
        }
        let events = Arc::new(EventState::new());
        let handle = {
            let mut guard = NET_STACK.lock();
            let s = guard.as_mut().ok_or(-errno::EIO)?;
            let rx_buf = tcp::SocketBuffer::new(vec![0u8; TCP_RX_BUF_BYTES]);
            let tx_buf = tcp::SocketBuffer::new(vec![0u8; TCP_TX_BUF_BYTES]);
            let h = s.sockets.add(tcp::Socket::new(rx_buf, tx_buf));
            let local_port = s.alloc_ephemeral_port();
            let remote = IpEndpoint::new(
                IpAddress::Ipv4(Ipv4Address::from_octets(remote_ip)),
                remote_port,
            );
            let cx = s.iface.context();
            let sock = s.sockets.get_mut::<tcp::Socket>(h);
            // Request/response RPCs are latency-sensitive; disable Nagle and delayed ACK.
            sock.set_nagle_enabled(false);
            sock.set_ack_delay(None);
            if sock.connect(cx, remote, local_port).is_err() {
                s.sockets.remove(h);
                return Err(-errno::EIO);
            }
            s.tcp_events.insert(h, events.clone());
            h
        };
        kick_netd();

        let mut conn = Self {
            handle: Some(handle),
            events: events.clone(),
        };
        let deadline_ns = task::monotonic_ns().saturating_add(timeout_ms.saturating_mul(1_000_000));
        loop {
            let (step, batch) = {
                let mut guard = NET_STACK.lock();
                let Some(s) = guard.as_mut() else {
                    return Err(-errno::EIO);
                };
                let state = s.sockets.get::<tcp::Socket>(handle).state();
                let step = match state {
                    TcpState::Established => TcpOpStep::Done,
                    TcpState::Closed
                    | TcpState::Closing
                    | TcpState::CloseWait
                    | TcpState::TimeWait => TcpOpStep::Closed,
                    _ => TcpOpStep::Wait,
                };
                let batch = refresh_tcp_in(&s.sockets, handle, &conn.events);
                (step, batch)
            };
            if let Some(batch) = batch {
                let _ = task::wake_batch(batch);
            }
            match step {
                TcpOpStep::Done => return Ok(conn),
                TcpOpStep::Closed => {
                    conn.close();
                    return Err(-errno::ECONNRESET);
                }
                TcpOpStep::Err(e) => return Err(e),
                TcpOpStep::Wait => {
                    let mask = EventMask::WRITABLE | EventMask::PEER_CLOSED | EventMask::ERROR;
                    match task::wait_events_current(&conn.events, mask, Deadline::at(deadline_ns)) {
                        Ok(_) => continue,
                        Err(e) => {
                            let err = Self::wait_mask_error(e, -errno::ETIMEDOUT);
                            conn.close();
                            return Err(err);
                        }
                    }
                }
            }
        }
    }

    pub fn is_open(&self) -> bool {
        let Some(h) = self.handle else {
            return false;
        };
        let guard = NET_STACK.lock();
        let Some(ref s) = *guard else {
            return false;
        };
        matches!(
            s.sockets.get::<tcp::Socket>(h).state(),
            TcpState::Established | TcpState::CloseWait
        )
    }

    pub fn send_all(&mut self, mut data: &[u8], timeout_ms: u64) -> Result<(), i32> {
        let h = self.handle.ok_or(-errno::ENOTCONN)?;
        let deadline_ns = task::monotonic_ns().saturating_add(timeout_ms.saturating_mul(1_000_000));
        let mask = EventMask::WRITABLE | EventMask::PEER_CLOSED | EventMask::ERROR;

        while !data.is_empty() {
            let (step, sent, batch) = {
                let mut guard = NET_STACK.lock();
                let s = guard.as_mut().ok_or(-errno::EIO)?;
                let (step, sent) = {
                    let sock = s.sockets.get_mut::<tcp::Socket>(h);
                    let state = sock.state();
                    if !sock.is_active()
                        || matches!(
                            state,
                            TcpState::Closed | TcpState::Closing | TcpState::TimeWait
                        )
                    {
                        (TcpOpStep::Err(-errno::ECONNRESET), 0)
                    } else if sock.can_send() {
                        match sock.send_slice(data) {
                            Ok(n) if n > 0 => (TcpOpStep::Done, n),
                            Ok(_) => (TcpOpStep::Wait, 0),
                            Err(_) => (TcpOpStep::Err(-errno::ECONNRESET), 0),
                        }
                    } else {
                        (TcpOpStep::Wait, 0)
                    }
                };
                let batch = refresh_tcp_in(&s.sockets, h, &self.events);
                (step, sent, batch)
            };
            if let Some(batch) = batch {
                let _ = task::wake_batch(batch);
            }
            match step {
                TcpOpStep::Done => {
                    data = &data[sent..];
                    kick_netd();
                }
                TcpOpStep::Wait => {
                    match task::wait_events_current(&self.events, mask, Deadline::at(deadline_ns)) {
                        Ok(_) => continue,
                        Err(e) => return Err(Self::wait_mask_error(e, -errno::ETIMEDOUT)),
                    }
                }
                TcpOpStep::Closed => return Err(-errno::ECONNRESET),
                TcpOpStep::Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub fn recv_exact(&mut self, mut buf: &mut [u8], timeout_ms: u64) -> Result<(), i32> {
        let h = self.handle.ok_or(-errno::ENOTCONN)?;
        let deadline_ns = task::monotonic_ns().saturating_add(timeout_ms.saturating_mul(1_000_000));
        let mask = EventMask::READABLE | EventMask::PEER_CLOSED | EventMask::ERROR;

        while !buf.is_empty() {
            let (step, got, batch) = {
                let mut guard = NET_STACK.lock();
                let s = guard.as_mut().ok_or(-errno::EIO)?;
                let (step, got) = {
                    let sock = s.sockets.get_mut::<tcp::Socket>(h);
                    let state = sock.state();
                    if sock.can_recv() {
                        match sock.recv_slice(buf) {
                            Ok(n) if n > 0 => (TcpOpStep::Done, n),
                            Ok(_) => (TcpOpStep::Wait, 0),
                            Err(_) => (TcpOpStep::Err(-errno::ECONNRESET), 0),
                        }
                    } else if !sock.is_active()
                        || matches!(
                            state,
                            TcpState::Closed
                                | TcpState::CloseWait
                                | TcpState::TimeWait
                                | TcpState::Closing
                        )
                    {
                        (TcpOpStep::Err(-errno::ECONNRESET), 0)
                    } else {
                        (TcpOpStep::Wait, 0)
                    }
                };
                let batch = refresh_tcp_in(&s.sockets, h, &self.events);
                (step, got, batch)
            };
            if let Some(batch) = batch {
                let _ = task::wake_batch(batch);
            }
            match step {
                TcpOpStep::Done => {
                    buf = &mut buf[got..];
                    kick_netd();
                }
                TcpOpStep::Closed => return Err(-errno::ECONNRESET),
                TcpOpStep::Err(e) => return Err(e),
                TcpOpStep::Wait => {
                    match task::wait_events_current(&self.events, mask, Deadline::at(deadline_ns)) {
                        Ok(_) => {}
                        Err(e) => return Err(Self::wait_mask_error(e, -errno::ETIMEDOUT)),
                    }
                }
            }
        }
        Ok(())
    }

    pub fn close(&mut self) {
        if let Some(h) = self.handle.take() {
            let batch = {
                let mut guard = NET_STACK.lock();
                if let Some(ref mut s) = *guard {
                    {
                        let sock = s.sockets.get_mut::<tcp::Socket>(h);
                        sock.abort();
                    }
                    s.poll_once();
                    let _ = s.sockets.remove(h);
                    s.tcp_events.remove(&h);
                    publish_mask(&self.events, EventMask::PEER_CLOSED | EventMask::ERROR)
                } else {
                    None
                }
            };
            if let Some(batch) = batch {
                let _ = task::wake_batch(batch);
            }
            kick_netd();
        }
    }
}

impl Drop for TcpConn {
    fn drop(&mut self) {
        self.close();
    }
}

// ---------------------------------------------------------------------------
// User-space UDP Socket Service (exposed via SYS_UDP_* syscalls)
// ---------------------------------------------------------------------------

pub fn udp_open() -> Result<u32, i32> {
    if !is_available() {
        return Err(-errno::EIO);
    }
    let mut guard = NET_STACK.lock();
    let s = guard.as_mut().ok_or(-errno::EIO)?;
    let handle = NetStackInner::create_udp_socket(&mut s.sockets);
    let id = s.next_udp_id;
    s.next_udp_id = s.next_udp_id.wrapping_add(1).max(1);
    let events = Arc::new(EventState::new());
    let _ = refresh_udp_in(&s.sockets, handle, &events);
    s.user_udp.insert(
        id,
        UserUdpEntry {
            handle,
            bound_port: 0,
            events,
        },
    );
    Ok(id)
}

pub fn udp_event_state(sock_id: u32) -> Option<Arc<EventState>> {
    let guard = NET_STACK.lock();
    let s = guard.as_ref()?;
    s.user_udp.get(&sock_id).map(|e| e.events.clone())
}

/// Query (and refresh) a UDP socket's current readiness mask.
pub fn udp_ready(sock_id: u32) -> Result<EventMask, i32> {
    let (mask, batch) = {
        let mut guard = NET_STACK.lock();
        let s = guard.as_mut().ok_or(-errno::EIO)?;
        let entry = s.user_udp.get(&sock_id).ok_or(-errno::EBADF)?;
        let desired = udp_event_mask(s.sockets.get::<udp::Socket>(entry.handle));
        let batch = refresh_udp_in(&s.sockets, entry.handle, &entry.events);
        (desired, batch)
    };
    if let Some(batch) = batch {
        let _ = task::wake_batch(batch);
    }
    Ok(mask)
}

pub fn udp_bind(sock_id: u32, port: u16) -> Result<(), i32> {
    let mut guard = NET_STACK.lock();
    let s = guard.as_mut().ok_or(-errno::EIO)?;
    let port = if port == 0 {
        s.alloc_ephemeral_port()
    } else {
        port
    };
    if s.user_udp
        .iter()
        .any(|(&id, e)| id != sock_id && e.bound_port == port)
    {
        return Err(-errno::EADDRINUSE);
    }
    // If binding the game UDP port, yield ownership from the built-in kernel echo socket.
    if port == s.game_udp_port {
        if let Some(eh) = s.kernel_udp_echo.take() {
            s.sockets.get_mut::<udp::Socket>(eh).close();
            s.sockets.remove(eh);
        }
    }
    let handle = s.user_udp.get(&sock_id).ok_or(-errno::EBADF)?.handle;
    let sock = s.sockets.get_mut::<udp::Socket>(handle);
    sock.bind(port).map_err(|_| -errno::EADDRINUSE)?;
    if let Some(entry) = s.user_udp.get_mut(&sock_id) {
        entry.bound_port = port;
    }
    Ok(())
}

pub fn udp_sendto(sock_id: u32, dst_ip: [u8; 4], dst_port: u16, data: &[u8]) -> Result<usize, i32> {
    if data.len() > 1472 {
        return Err(-errno::EINVAL);
    }
    let mut batches: Vec<WakeBatch> = Vec::new();
    let result = {
        let mut guard = NET_STACK.lock();
        let s = guard.as_mut().ok_or(-errno::EIO)?;
        let (handle, bound_port, events) = {
            let e = s.user_udp.get(&sock_id).ok_or(-errno::EBADF)?;
            (e.handle, e.bound_port, e.events.clone())
        };
        if bound_port == 0 {
            let ep = s.alloc_ephemeral_port();
            s.sockets
                .get_mut::<udp::Socket>(handle)
                .bind(ep)
                .map_err(|_| -errno::EIO)?;
            if let Some(e) = s.user_udp.get_mut(&sock_id) {
                e.bound_port = ep;
            }
        }
        let endpoint = IpEndpoint::new(IpAddress::Ipv4(Ipv4Address::from_octets(dst_ip)), dst_port);
        let sent = {
            let sock = s.sockets.get_mut::<udp::Socket>(handle);
            if !sock.can_send() {
                Err(-errno::EAGAIN)
            } else {
                sock.send_slice(data, endpoint).map_err(|_| -errno::EIO)
            }
        };
        match sent {
            Ok(()) => {
                s.udp_tx_pkts += 1;
                if let Some(batch) = refresh_udp_in(&s.sockets, handle, &events) {
                    batches.push(batch);
                }
                Ok(data.len())
            }
            Err(e) => Err(e),
        }
    };
    for batch in batches {
        let _ = task::wake_batch(batch);
    }
    if result.is_ok() {
        kick_netd();
    }
    result
}

/// Receive one UDP datagram. `timeout_ms == 0` is non-blocking (`-EAGAIN` if empty).
pub fn udp_recvfrom(
    sock_id: u32,
    buf: &mut [u8],
    timeout_ms: u64,
) -> Result<(usize, [u8; 4], u16), i32> {
    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(task::monotonic_ns().saturating_add(timeout_ms.saturating_mul(1_000_000)))
    };

    loop {
        let mut batches: Vec<WakeBatch> = Vec::new();
        let (attempt, events) = {
            let mut guard = NET_STACK.lock();
            let s = guard.as_mut().ok_or(-errno::EIO)?;
            let (handle, events) = {
                let e = s.user_udp.get(&sock_id).ok_or(-errno::EBADF)?;
                (e.handle, e.events.clone())
            };
            let attempt = {
                let sock = s.sockets.get_mut::<udp::Socket>(handle);
                if sock.can_recv() {
                    match sock.recv_slice(buf) {
                        Ok((n, meta)) => {
                            let IpAddress::Ipv4(v4) = meta.endpoint.addr;
                            s.udp_rx_pkts += 1;
                            Ok(Some((n, v4.octets(), meta.endpoint.port)))
                        }
                        Err(_) => Err(-errno::EIO),
                    }
                } else {
                    Ok(None)
                }
            };
            if let Some(batch) = refresh_udp_in(&s.sockets, handle, &events) {
                batches.push(batch);
            }
            (attempt, events)
        };
        for batch in batches {
            let _ = task::wake_batch(batch);
        }
        match attempt {
            Ok(None) => {
                if timeout_ms == 0 {
                    return Err(-errno::EAGAIN);
                }
                let mask = EventMask::READABLE | EventMask::PEER_CLOSED | EventMask::ERROR;
                match task::wait_events_current(&events, mask, Deadline::at(deadline.unwrap())) {
                    Ok(_) => continue,
                    Err(e) => {
                        return Err(match e {
                            WaitError::TimedOut => -errno::ETIMEDOUT,
                            WaitError::Canceled => -errno::EINTR,
                        })
                    }
                }
            }
            Ok(Some((n, ip, port))) => return Ok((n, ip, port)),
            Err(e) => return Err(e),
        }
    }
}

pub fn udp_getsockname(sock_id: u32) -> Result<([u8; 4], u16), i32> {
    let guard = NET_STACK.lock();
    let s = guard.as_ref().ok_or(-errno::EIO)?;
    let entry = s.user_udp.get(&sock_id).ok_or(-errno::EBADF)?;
    Ok((s.local_ip, entry.bound_port))
}

/// Poll up to 64 UDP socket IDs for readability (`can_recv`). Returns bitmask of ready indices.
pub fn udp_poll_readable(sock_ids: &[u32], timeout_ms: u64) -> Result<u64, i32> {
    if sock_ids.is_empty() {
        if timeout_ms > 0 {
            task::sleep_ms(timeout_ms);
        }
        return Ok(0);
    }
    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(task::monotonic_ns().saturating_add(timeout_ms.saturating_mul(1_000_000)))
    };
    loop {
        let mut mask = 0u64;
        {
            let mut guard = NET_STACK.lock();
            let s = guard.as_mut().ok_or(-errno::EIO)?;
            for (idx, &sid) in sock_ids.iter().take(64).enumerate() {
                if let Some(entry) = s.user_udp.get(&sid) {
                    if s.sockets.get::<udp::Socket>(entry.handle).can_recv() {
                        mask |= 1u64 << idx;
                    }
                }
            }
            if mask == 0 {
                // Clear stale readiness under the same NET_STACK lock used by
                // netd's refresh_all_events before sleeping.
                NET_ACTIVITY.clear(EventMask::READABLE);
            }
        }
        if mask != 0 || timeout_ms == 0 {
            return Ok(mask);
        }
        match task::wait_events_current(
            &NET_ACTIVITY,
            EventMask::READABLE,
            Deadline::at(deadline.unwrap()),
        ) {
            Ok(_) => continue,
            Err(WaitError::TimedOut) => return Ok(0),
            Err(WaitError::Canceled) => return Err(-errno::EINTR),
        }
    }
}

pub fn udp_close(sock_id: u32) -> Result<(), i32> {
    let mut batches: Vec<WakeBatch> = Vec::new();
    {
        let mut guard = NET_STACK.lock();
        let s = guard.as_mut().ok_or(-errno::EIO)?;
        // Flush any queued TX datagram while the socket is still registered
        // (a synchronous non-blocking poll, not a wait); otherwise a sendto
        // immediately followed by close could discard the final datagram
        // before netd gets scheduled.
        s.poll_once();
        let entry = s.user_udp.remove(&sock_id).ok_or(-errno::EBADF)?;
        s.sockets.get_mut::<udp::Socket>(entry.handle).close();
        s.sockets.remove(entry.handle);
        if entry.bound_port == s.game_udp_port {
            s.ensure_kernel_udp_echo();
        }
        if let Some(batch) = publish_mask(&entry.events, EventMask::PEER_CLOSED | EventMask::ERROR)
        {
            batches.push(batch);
        }
    }
    for batch in batches {
        let _ = task::wake_batch(batch);
    }
    kick_netd();
    Ok(())
}
