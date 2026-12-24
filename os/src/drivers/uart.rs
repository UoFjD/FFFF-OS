//! 16550-compatible UART driver mapped via the kernel linear direct map
//! (`0xFFFF_FFC0_0000_0000 + pa`).
//!
//! Semantics (P0-4 / OS-PRD DEC-2):
//! * **Non-blocking, non-interlocking writes.** `write_bytes`/`kprint` only
//!   push bytes into a fixed-size TX [`OverwriteRing`] and opportunistically
//!   hand bytes to the THR **if the hardware already reports THRE**.  The
//!   driver never polls/waits for `LSR_THRE`, never sleeps/parks, never
//!   back-pressures the caller and never depends on a terminal being attached.
//!   When UART RX/TX interrupts are enabled the IRQ handler drains the TX ring
//!   as THRE becomes ready; if the ring fills, the oldest queued byte is
//!   overwritten and counted (`tx_overwritten`).
//! * **Overwrite RX ring.** The RX IRQ drains the hardware FIFO into a fixed
//!   `OverwriteRing`; a full ring overwrites the oldest unread byte and counts
//!   it (`rx_overwritten`).  Hardware overrun bits are also counted.
//! * All shared state sits behind a short IRQ-safe leaf lock that is never
//!   held across waits, I/O loops or scheduler calls, so log/panic/IRQ contexts
//!   can safely enqueue output.

#![allow(dead_code)]

use core::fmt::{self, Write};
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::arch::IrqLock;
use crate::bsp;

pub mod ring;
use ring::OverwriteRing;

const REG_RBR_THR: usize = 0;
const REG_IER: usize = 1;
const REG_FCR: usize = 2;
const REG_LCR: usize = 3;
const REG_MCR: usize = 4;
const REG_LSR: usize = 5;

const IER_RX_AVAIL: u8 = 1 << 0;
const IER_THRE: u8 = 1 << 1;
const LSR_DR: u8 = 1 << 0;
const LSR_OE: u8 = 1 << 1;
const LSR_THRE: u8 = 1 << 5;

const RX_CAP: usize = 8192;
const TX_CAP: usize = 4096;
/// Max bytes handed to THRE per pump call (no waiting; often less if THRE
/// deasserts after the first byte on real hardware).
const TX_PUMP_BUDGET: usize = 64;
const RX_IRQ_BUDGET: usize = 64;

static UART_VA: AtomicUsize = AtomicUsize::new(bsp::pa_to_phys_va(bsp::UART_BASE));

#[derive(Clone, Copy, Debug, Default)]
pub struct UartStats {
    pub tx_buffered: usize,
    pub tx_capacity: usize,
    pub tx_overwritten: u64,
    pub tx_pushed: u64,
    pub tx_sent: u64,
    pub rx_buffered: usize,
    pub rx_capacity: usize,
    pub rx_overwritten: u64,
    pub rx_received: u64,
    pub rx_hw_overruns: u64,
    pub rx_irqs: u64,
    pub tx_irqs: u64,
}

struct UartState {
    rx: OverwriteRing<RX_CAP>,
    tx: OverwriteRing<TX_CAP>,
    irq_enabled: bool,
    rx_irq_enabled: bool,
    tx_irq_enabled: bool,
    rx_hw_overruns: u64,
    rx_irqs: u64,
    tx_irqs: u64,
}

impl UartState {
    const fn new() -> Self {
        Self {
            rx: OverwriteRing::new(),
            tx: OverwriteRing::new(),
            irq_enabled: false,
            rx_irq_enabled: false,
            tx_irq_enabled: false,
            rx_hw_overruns: 0,
            rx_irqs: 0,
            tx_irqs: 0,
        }
    }
}

static UART: IrqLock<UartState> = IrqLock::new(UartState::new());

#[inline]
fn base() -> *mut u8 {
    UART_VA.load(Ordering::Relaxed) as *mut u8
}

#[inline]
unsafe fn read_reg(off: usize) -> u8 {
    ptr::read_volatile(base().add(off))
}

#[inline]
unsafe fn write_reg(off: usize, val: u8) {
    ptr::write_volatile(base().add(off), val);
}

/// Program the interrupt-enable mask from the current ring state.  Never
/// blocks; enables THRE interrupt only while there is queued TX data and
/// interrupts have been turned on for the driver.
unsafe fn update_ier_locked(st: &mut UartState) {
    let mut ier = 0u8;
    if st.irq_enabled {
        if st.rx_irq_enabled {
            ier |= IER_RX_AVAIL;
        }
        if !st.tx.is_empty() {
            ier |= IER_THRE;
        }
    }
    write_reg(REG_IER, ier);
    st.tx_irq_enabled = (ier & IER_THRE) != 0;
}

/// Opportunistically send up to `budget` bytes to THR while the hardware
/// reports THRE.  **Never polls or waits**: as soon as THRE is not ready the
/// function returns and leaves the remaining bytes queued in the TX ring.
unsafe fn pump_tx_locked(st: &mut UartState, budget: usize) {
    let mut sent = 0usize;
    while sent < budget {
        if (read_reg(REG_LSR) & LSR_THRE) == 0 {
            break;
        }
        let Some(b) = st.tx.pop() else {
            break;
        };
        write_reg(REG_RBR_THR, b);
        sent += 1;
    }
    update_ier_locked(st);
}

/// Drain currently available RX bytes into the overwrite ring.  Bounded so an
/// IRQ handler cannot loop forever; no waiting.
unsafe fn drain_rx_locked(st: &mut UartState, budget: usize) -> usize {
    let mut got = 0usize;
    while got < budget {
        let lsr = read_reg(REG_LSR);
        if (lsr & LSR_OE) != 0 {
            st.rx_hw_overruns = st.rx_hw_overruns.wrapping_add(1);
        }
        if (lsr & LSR_DR) == 0 {
            break;
        }
        let b = read_reg(REG_RBR_THR);
        st.rx.push(b);
        got += 1;
    }
    got
}

/// Initialize 16550 UART in 8N1 mode with FIFO enabled.  TX/RX IRQs start
/// masked until [`enable_rx_irq`] is called after the PLIC is configured.
pub fn init(uart_pa: u64) {
    UART_VA.store(bsp::pa_to_phys_va(uart_pa), Ordering::Release);
    let mut st = UART.lock();
    st.irq_enabled = false;
    st.rx_irq_enabled = false;
    st.tx_irq_enabled = false;
    unsafe {
        write_reg(REG_IER, 0x00);
        write_reg(REG_LCR, 0x03); // 8N1, DLAB=0
        write_reg(REG_FCR, 0x07); // enable & reset RX/TX FIFOs
        write_reg(REG_MCR, 0x03); // DTR + RTS
                                  // Try to flush any bytes queued during very early boot, without waiting.
        pump_tx_locked(&mut st, TX_PUMP_BUDGET);
    }
}

/// Enable UART RX + TX-empty interrupts (paired with PLIC enable).
pub fn enable_rx_irq() {
    let mut st = UART.lock();
    st.irq_enabled = true;
    st.rx_irq_enabled = true;
    unsafe {
        update_ier_locked(&mut st);
    }
}

/// IRQ top-half handler: drain RX FIFO into the overwrite ring and
/// opportunistically push TX ring bytes to THRE.  Returns `true` if at least
/// one RX byte was moved into the software ring so the trap layer can notify
/// the console waiter.  Caller must not hold the UART lock.
pub fn handle_irq() -> bool {
    let mut st = UART.lock();
    let got = unsafe { drain_rx_locked(&mut st, RX_IRQ_BUDGET) };
    if got > 0 {
        st.rx_irqs = st.rx_irqs.wrapping_add(1);
    }
    unsafe {
        let before = st.tx.popped();
        pump_tx_locked(&mut st, TX_PUMP_BUDGET);
        if st.tx.popped() != before {
            st.tx_irqs = st.tx_irqs.wrapping_add(1);
        }
    }
    got > 0
}

/// Drain all pending bytes from the hardware RX FIFO into the software ring
/// (bounded, non-blocking).  Kept for compatibility/poll paths.
pub fn drain_rx_fifo() -> bool {
    let mut st = UART.lock();
    unsafe { drain_rx_locked(&mut st, RX_IRQ_BUDGET) > 0 }
}

/// Pop one received byte from the RX ring, opportunistically draining the
/// hardware FIFO first if the ring is empty.  Non-blocking.
pub fn try_pop_rx() -> Option<u8> {
    let mut st = UART.lock();
    if st.rx.is_empty() {
        unsafe {
            drain_rx_locked(&mut st, RX_IRQ_BUDGET);
        }
    }
    st.rx.pop()
}

pub fn has_rx_data() -> bool {
    let mut st = UART.lock();
    if st.rx.is_empty() {
        unsafe {
            drain_rx_locked(&mut st, RX_IRQ_BUDGET);
        }
    }
    !st.rx.is_empty()
}

/// Enqueue a single byte into the TX ring and opportunistically kick the
/// hardware.  Never waits for THRE.
pub fn put_byte(ch: u8) {
    let mut st = UART.lock();
    st.tx.push(ch);
    unsafe {
        pump_tx_locked(&mut st, TX_PUMP_BUDGET);
    }
}

fn flush_tx_chunk(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let mut st = UART.lock();
    st.tx.push_slice(bytes);
    unsafe {
        pump_tx_locked(&mut st, TX_PUMP_BUDGET);
    }
}

/// Non-blocking console write: expand `\n` to `\r\n`, enqueue into the TX
/// overwrite ring in bounded chunks and opportunistically transmit when THRE
/// is already ready.  Returns immediately even if hardware FIFO/THRE is
/// stuck or the terminal is unplugged; overflow is accounted in [`stats`].
pub fn write_bytes(bytes: &[u8]) {
    let mut chunk = [0u8; 64];
    let mut n = 0usize;
    for &b in bytes {
        if b == b'\n' {
            if n == chunk.len() {
                flush_tx_chunk(&chunk[..n]);
                n = 0;
            }
            chunk[n] = b'\r';
            n += 1;
        }
        if n == chunk.len() {
            flush_tx_chunk(&chunk[..n]);
            n = 0;
        }
        chunk[n] = b;
        n += 1;
    }
    if n > 0 {
        flush_tx_chunk(&chunk[..n]);
    }
}

pub fn stats() -> UartStats {
    let st = UART.lock();
    UartStats {
        tx_buffered: st.tx.len(),
        tx_capacity: st.tx.capacity(),
        tx_overwritten: st.tx.overwritten(),
        tx_pushed: st.tx.pushed(),
        tx_sent: st.tx.popped(),
        rx_buffered: st.rx.len(),
        rx_capacity: st.rx.capacity(),
        rx_overwritten: st.rx.overwritten(),
        rx_received: st.rx.pushed(),
        rx_hw_overruns: st.rx_hw_overruns,
        rx_irqs: st.rx_irqs,
        tx_irqs: st.tx_irqs,
    }
}

pub fn try_get_byte() -> Option<u8> {
    try_pop_rx()
}

pub struct UartWriter;

impl Write for UartWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_bytes(s.as_bytes());
        Ok(())
    }
}

pub fn _print(args: fmt::Arguments<'_>) {
    let _ = UartWriter.write_fmt(args);
}

#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {{
        $crate::drivers::uart::_print(core::format_args!($($arg)*));
    }};
}

#[macro_export]
macro_rules! kprintln {
    () => {{
        $crate::kprint!("\n");
    }};
    ($($arg:tt)*) => {{
        $crate::kprint!("{}\n", core::format_args!($($arg)*));
    }};
}
