//! Network device abstraction (`PacketDevice` trait) and lock-free trap-context IRQ ack
//! for both QEMU `virt` Modern `virtio-net` MMIO v2 and MinisysSoC `eth_minisys_top`.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::boxed::Box;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::bootinfo::BootInfo;
use crate::bsp;

pub mod minisys_eth;
pub mod virtio_net;

/// Maximum Ethernet frame size without FCS (14B header + 1500B MTU + optional VLAN).
pub const MAX_ETH_FRAME: usize = 1522;

/// Unified network hardware driver boundary.
pub trait PacketDevice: Send {
    fn name(&self) -> &'static str;
    fn mac_addr(&self) -> [u8; 6];
    fn link_up(&self) -> bool;
    fn irq_num(&self) -> u32;
    fn poll_rx(&mut self, buf: &mut [u8]) -> Option<usize>;
    fn send_tx(&mut self, frame: &[u8]) -> Result<(), i32>;
    fn handle_irq(&mut self);
}

// Lock-free IRQ acknowledgement state accessed from S-mode PLIC trap handler.
const IRQ_KIND_NONE: u32 = 0;
const IRQ_KIND_VIRTIO: u32 = 1;
const IRQ_KIND_MINISYS: u32 = 2;

static NET_IRQ_KIND: AtomicU32 = AtomicU32::new(IRQ_KIND_NONE);
static NET_IRQ_NUM: AtomicU32 = AtomicU32::new(0);
static NET_IRQ_MMIO_VA: AtomicUsize = AtomicUsize::new(0);
static NET_IRQ_PENDING: AtomicBool = AtomicBool::new(false);
static NET_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);

pub fn register_irq_handler(kind: u32, irq: u32, mmio_va: usize) {
    NET_IRQ_MMIO_VA.store(mmio_va, Ordering::Release);
    NET_IRQ_KIND.store(kind, Ordering::Release);
    NET_IRQ_NUM.store(irq, Ordering::Release);
}

pub fn net_irq_num() -> u32 {
    NET_IRQ_NUM.load(Ordering::Acquire)
}

pub fn has_irq_pending() -> bool {
    NET_IRQ_PENDING.load(Ordering::Acquire)
}

pub fn take_irq_pending() -> bool {
    NET_IRQ_PENDING.swap(false, Ordering::AcqRel)
}

pub fn irq_count() -> u64 {
    NET_IRQ_COUNT.load(Ordering::Acquire)
}

/// Called directly from S-mode PLIC external interrupt handler (`trap.rs`).
/// Must be strictly lock-free and deassert the level-triggered device IRQ before `plic::complete`.
pub fn ack_irq_from_trap() {
    let kind = NET_IRQ_KIND.load(Ordering::Acquire);
    let base = NET_IRQ_MMIO_VA.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    unsafe {
        match kind {
            IRQ_KIND_VIRTIO => {
                // VirtIO MMIO INTERRUPT_STATUS (+0x60) -> INTERRUPT_ACK (+0x64)
                let isr = ptr::read_volatile((base + 0x060) as *const u32);
                if isr != 0 {
                    ptr::write_volatile((base + 0x064) as *mut u32, isr);
                }
            }
            IRQ_KIND_MINISYS => minisys_eth::ack_irq(base),
            _ => {}
        }
    }
    NET_IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
    NET_IRQ_PENDING.store(true, Ordering::Release);
}

/// Probe and initialize the active platform's network device.
/// Returns `None` on offline QEMU runs (no `virtio-net-device` attached).
pub fn probe_device(info: &BootInfo) -> Option<Box<dyn PacketDevice>> {
    if info.platform_id == bsp::PLATFORM_QEMU_VIRT {
        virtio_net::VirtioNetDevice::probe(info.mac_addr)
            .map(|dev| Box::new(dev) as Box<dyn PacketDevice>)
    } else {
        minisys_eth::MinisysEthDevice::init(info.net_base, info.net_irq, info.mac_addr)
            .map(|dev| Box::new(dev) as Box<dyn PacketDevice>)
    }
}
