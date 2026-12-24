//! Modern VirtIO 1.2 `virtio-net` MMIO v2 driver.
//!
//! Scans QEMU `virt` VirtIO MMIO slots `0x1000_1000 .. 0x1000_9000` (8 slots, 4 KiB each,
//! PLIC IRQ `1..8`), negotiates `VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC`, configures Split
//! RX/TX Virtqueues using real physical addresses (PA) from Buddy, and handles 12-byte
//! `VirtioNetHdrV1` framing.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use core::ptr;
use core::sync::atomic::{fence, Ordering};

use crate::bsp::{self, PAGE_SIZE};
use crate::drivers::net::{register_irq_handler, PacketDevice, IRQ_KIND_VIRTIO, MAX_ETH_FRAME};
use crate::errno;
use crate::mm::buddy;

// QEMU `virt` VirtIO MMIO layout (8 slots x 0x1000, PLIC IRQ 1..=8)
const VIRTIO_MMIO_BASE: u64 = 0x1000_1000;
const VIRTIO_MMIO_STRIDE: u64 = 0x1000;
const VIRTIO_MMIO_SLOTS: usize = 8;
const VIRTIO_MMIO_IRQ_BASE: u32 = 1;

// VirtIO MMIO v2 register offsets
const REG_MAGIC: usize = 0x000;
const REG_VERSION: usize = 0x004;
const REG_DEVICE_ID: usize = 0x008;
const REG_DEVICE_FEATURES: usize = 0x010;
const REG_DEVICE_FEATURES_SEL: usize = 0x014;
const REG_DRIVER_FEATURES: usize = 0x020;
const REG_DRIVER_FEATURES_SEL: usize = 0x024;
const REG_QUEUE_SEL: usize = 0x030;
const REG_QUEUE_NUM_MAX: usize = 0x034;
const REG_QUEUE_NUM: usize = 0x038;
const REG_QUEUE_READY: usize = 0x044;
const REG_QUEUE_NOTIFY: usize = 0x050;
const REG_INTERRUPT_STATUS: usize = 0x060;
const REG_INTERRUPT_ACK: usize = 0x064;
const REG_STATUS: usize = 0x070;
const REG_QUEUE_DESC_LOW: usize = 0x080;
const REG_QUEUE_DESC_HIGH: usize = 0x084;
const REG_QUEUE_DRIVER_LOW: usize = 0x090;
const REG_QUEUE_DRIVER_HIGH: usize = 0x094;
const REG_QUEUE_DEVICE_LOW: usize = 0x0A0;
const REG_QUEUE_DEVICE_HIGH: usize = 0x0A4;
const REG_CONFIG: usize = 0x100;

const VIRTIO_MAGIC: u32 = 0x7472_6976; // "virt"
const VIRTIO_VERSION_MODERN: u32 = 2;
const VIRTIO_DEV_NET: u32 = 1;

// Device status bits
const STATUS_ACKNOWLEDGE: u32 = 1 << 0;
const STATUS_DRIVER: u32 = 1 << 1;
const STATUS_DRIVER_OK: u32 = 1 << 2;
const STATUS_FEATURES_OK: u32 = 1 << 3;
const STATUS_FAILED: u32 = 1 << 7;

// Feature bits
const VIRTIO_NET_F_MAC: u32 = 1 << 5;
const VIRTIO_NET_F_STATUS: u32 = 1 << 16;
const VIRTIO_F_VERSION_1_HI: u32 = 1 << 0; // bit 32 overall

// Virtqueue descriptor flags
const VIRTQ_DESC_F_WRITE: u16 = 2;

const QSIZE: usize = 32;
const PKT_BUF_STRIDE: usize = 2048;
const PKT_POOL_ORDER: usize = 4; // 16 pages = 64 KiB = 32 * 2048 B
const VIRTIO_NET_HDR_LEN: usize = 12;

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
struct VirtqAvail {
    flags: u16,
    idx: u16,
    ring: [u16; QSIZE],
    used_event: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqUsedElem {
    id: u32,
    len: u32,
}

#[repr(C)]
struct VirtqUsed {
    flags: u16,
    idx: u16,
    ring: [VirtqUsedElem; QSIZE],
    avail_event: u16,
}

struct SplitQueue {
    /// Physical address of the 2-page ring allocation (page 0: desc+avail, page 1: used).
    ring_pa: u64,
    /// Physical address of the 64 KiB packet buffer pool (`QSIZE * 2048 B`).
    buf_pool_pa: u64,
    desc: *mut VirtqDesc,
    avail: *mut VirtqAvail,
    used: *mut VirtqUsed,
    last_used_idx: u16,
    avail_idx: u16,
    /// Track which TX slots are currently in flight.
    in_flight: [bool; QSIZE],
    next_slot: usize,
}

unsafe impl Send for SplitQueue {}

impl SplitQueue {
    fn alloc() -> Option<Self> {
        let ring_pa = buddy::alloc_zeroed_frames(1)?; // 2 contiguous 4 KiB pages
        let buf_pool_pa = match buddy::alloc_zeroed_frames(PKT_POOL_ORDER) {
            Some(pa) => pa,
            None => {
                buddy::free_frames(ring_pa, 1);
                return None;
            }
        };
        let ring_va = bsp::pa_to_phys_va(ring_pa);
        let desc = ring_va as *mut VirtqDesc;
        // 32 * 16 = 512 bytes for desc; place avail at +1024 (well aligned)
        let avail = (ring_va + 1024) as *mut VirtqAvail;
        // Place used ring at page 1 (+4096)
        let used = (ring_va + PAGE_SIZE) as *mut VirtqUsed;
        Some(Self {
            ring_pa,
            buf_pool_pa,
            desc,
            avail,
            used,
            last_used_idx: 0,
            avail_idx: 0,
            in_flight: [false; QSIZE],
            next_slot: 0,
        })
    }

    #[inline]
    fn desc_pa(&self) -> u64 {
        self.ring_pa
    }

    #[inline]
    fn avail_pa(&self) -> u64 {
        self.ring_pa + 1024
    }

    #[inline]
    fn used_pa(&self) -> u64 {
        self.ring_pa + PAGE_SIZE as u64
    }

    #[inline]
    fn slot_pa(&self, idx: usize) -> u64 {
        self.buf_pool_pa + (idx * PKT_BUF_STRIDE) as u64
    }

    #[inline]
    fn slot_va(&self, idx: usize) -> *mut u8 {
        bsp::pa_to_phys_va(self.slot_pa(idx)) as *mut u8
    }
}

impl Drop for SplitQueue {
    fn drop(&mut self) {
        if self.ring_pa != 0 {
            buddy::free_frames(self.ring_pa, 1);
        }
        if self.buf_pool_pa != 0 {
            buddy::free_frames(self.buf_pool_pa, PKT_POOL_ORDER);
        }
    }
}

pub struct VirtioNetDevice {
    mmio_va: usize,
    irq: u32,
    mac: [u8; 6],
    has_status_feature: bool,
    rxq: SplitQueue,
    txq: SplitQueue,
}

impl VirtioNetDevice {
    #[inline]
    fn read_reg(&self, off: usize) -> u32 {
        unsafe { ptr::read_volatile((self.mmio_va + off) as *const u32) }
    }

    #[inline]
    fn write_reg(&self, off: usize, val: u32) {
        unsafe { ptr::write_volatile((self.mmio_va + off) as *mut u32, val) }
    }

    fn setup_queue(&self, queue_index: u32, q: &SplitQueue) -> bool {
        self.write_reg(REG_QUEUE_SEL, queue_index);
        if self.read_reg(REG_QUEUE_READY) != 0 {
            return false;
        }
        let max_num = self.read_reg(REG_QUEUE_NUM_MAX) as usize;
        if max_num < QSIZE {
            return false;
        }
        self.write_reg(REG_QUEUE_NUM, QSIZE as u32);

        let dpa = q.desc_pa();
        let apa = q.avail_pa();
        let upa = q.used_pa();
        self.write_reg(REG_QUEUE_DESC_LOW, dpa as u32);
        self.write_reg(REG_QUEUE_DESC_HIGH, (dpa >> 32) as u32);
        self.write_reg(REG_QUEUE_DRIVER_LOW, apa as u32);
        self.write_reg(REG_QUEUE_DRIVER_HIGH, (apa >> 32) as u32);
        self.write_reg(REG_QUEUE_DEVICE_LOW, upa as u32);
        self.write_reg(REG_QUEUE_DEVICE_HIGH, (upa >> 32) as u32);
        fence(Ordering::SeqCst);
        self.write_reg(REG_QUEUE_READY, 1);
        self.read_reg(REG_QUEUE_READY) == 1
    }

    fn push_rx_slot(&mut self, slot: usize) {
        unsafe {
            let d = self.rxq.desc.add(slot);
            (*d).addr = self.rxq.slot_pa(slot);
            (*d).len = PKT_BUF_STRIDE as u32;
            (*d).flags = VIRTQ_DESC_F_WRITE;
            (*d).next = 0;

            let ring_pos = (self.rxq.avail_idx as usize) % QSIZE;
            ptr::write_volatile(&mut (*self.rxq.avail).ring[ring_pos], slot as u16);
            fence(Ordering::SeqCst);
            self.rxq.avail_idx = self.rxq.avail_idx.wrapping_add(1);
            ptr::write_volatile(&mut (*self.rxq.avail).idx, self.rxq.avail_idx);
            fence(Ordering::SeqCst);
        }
    }

    fn reclaim_tx(&mut self) {
        fence(Ordering::SeqCst);
        loop {
            let used_idx = unsafe { ptr::read_volatile(&(*self.txq.used).idx) };
            if self.txq.last_used_idx == used_idx {
                break;
            }
            let pos = (self.txq.last_used_idx as usize) % QSIZE;
            let elem = unsafe { ptr::read_volatile(&(*self.txq.used).ring[pos]) };
            let id = elem.id as usize;
            if id < QSIZE {
                self.txq.in_flight[id] = false;
            }
            self.txq.last_used_idx = self.txq.last_used_idx.wrapping_add(1);
        }
    }

    /// Probe all 8 QEMU `virt` VirtIO MMIO slots for a Modern v2 `virtio-net` device.
    pub fn probe(default_mac: [u8; 6]) -> Option<Self> {
        for slot in 0..VIRTIO_MMIO_SLOTS {
            let pa = VIRTIO_MMIO_BASE + (slot as u64) * VIRTIO_MMIO_STRIDE;
            let va = bsp::pa_to_phys_va(pa);
            let magic = unsafe { ptr::read_volatile((va + REG_MAGIC) as *const u32) };
            let version = unsafe { ptr::read_volatile((va + REG_VERSION) as *const u32) };
            let dev_id = unsafe { ptr::read_volatile((va + REG_DEVICE_ID) as *const u32) };
            if magic != VIRTIO_MAGIC || version != VIRTIO_VERSION_MODERN || dev_id != VIRTIO_DEV_NET
            {
                continue;
            }
            let irq = VIRTIO_MMIO_IRQ_BASE + slot as u32;
            if let Some(dev) = Self::init_slot(va, irq, default_mac) {
                return Some(dev);
            }
        }
        None
    }

    fn init_slot(mmio_va: usize, irq: u32, default_mac: [u8; 6]) -> Option<Self> {
        let rxq = SplitQueue::alloc()?;
        let txq = SplitQueue::alloc()?;

        let mut dev = Self {
            mmio_va,
            irq,
            mac: default_mac,
            has_status_feature: false,
            rxq,
            txq,
        };

        // 1. Reset device
        dev.write_reg(REG_STATUS, 0);
        fence(Ordering::SeqCst);
        for _ in 0..10_000 {
            if dev.read_reg(REG_STATUS) == 0 {
                break;
            }
        }

        // 2. ACKNOWLEDGE | DRIVER
        dev.write_reg(REG_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);

        // 3. Negotiate features: VIRTIO_F_VERSION_1 + optional MAC + STATUS
        dev.write_reg(REG_DEVICE_FEATURES_SEL, 0);
        let dev_feat_lo = dev.read_reg(REG_DEVICE_FEATURES);
        dev.write_reg(REG_DEVICE_FEATURES_SEL, 1);
        let dev_feat_hi = dev.read_reg(REG_DEVICE_FEATURES);

        if (dev_feat_hi & VIRTIO_F_VERSION_1_HI) == 0 {
            dev.write_reg(REG_STATUS, STATUS_FAILED);
            return None;
        }
        let drv_feat_lo = dev_feat_lo & (VIRTIO_NET_F_MAC | VIRTIO_NET_F_STATUS);
        let drv_feat_hi = VIRTIO_F_VERSION_1_HI;
        dev.has_status_feature = (drv_feat_lo & VIRTIO_NET_F_STATUS) != 0;

        dev.write_reg(REG_DRIVER_FEATURES_SEL, 0);
        dev.write_reg(REG_DRIVER_FEATURES, drv_feat_lo);
        dev.write_reg(REG_DRIVER_FEATURES_SEL, 1);
        dev.write_reg(REG_DRIVER_FEATURES, drv_feat_hi);

        // 4. FEATURES_OK
        dev.write_reg(
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK,
        );
        if (dev.read_reg(REG_STATUS) & STATUS_FEATURES_OK) == 0 {
            dev.write_reg(REG_STATUS, STATUS_FAILED);
            return None;
        }

        // 5. Read MAC from device config if negotiated
        if (drv_feat_lo & VIRTIO_NET_F_MAC) != 0 {
            for i in 0..6 {
                dev.mac[i] = unsafe { ptr::read_volatile((mmio_va + REG_CONFIG + i) as *const u8) };
            }
        }

        // 6. Configure Queue 0 (RX) and Queue 1 (TX)
        if !dev.setup_queue(0, &dev.rxq) || !dev.setup_queue(1, &dev.txq) {
            dev.write_reg(REG_STATUS, STATUS_FAILED);
            return None;
        }

        // Pre-post all RX buffers
        for slot in 0..QSIZE {
            dev.push_rx_slot(slot);
        }

        // 7. DRIVER_OK + kick RX queue
        dev.write_reg(
            REG_STATUS,
            STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
        );
        fence(Ordering::SeqCst);
        dev.write_reg(REG_QUEUE_NOTIFY, 0);

        register_irq_handler(IRQ_KIND_VIRTIO, irq, mmio_va);
        Some(dev)
    }
}

impl PacketDevice for VirtioNetDevice {
    fn name(&self) -> &'static str {
        "virtio-net-mmio-v2"
    }

    fn mac_addr(&self) -> [u8; 6] {
        self.mac
    }

    fn link_up(&self) -> bool {
        if !self.has_status_feature {
            return true;
        }
        let st = unsafe { ptr::read_volatile((self.mmio_va + REG_CONFIG + 6) as *const u16) };
        (st & 1) != 0
    }

    fn irq_num(&self) -> u32 {
        self.irq
    }

    fn poll_rx(&mut self, buf: &mut [u8]) -> Option<usize> {
        fence(Ordering::SeqCst);
        let used_idx = unsafe { ptr::read_volatile(&(*self.rxq.used).idx) };
        if self.rxq.last_used_idx == used_idx {
            return None;
        }
        let pos = (self.rxq.last_used_idx as usize) % QSIZE;
        let elem = unsafe { ptr::read_volatile(&(*self.rxq.used).ring[pos]) };
        self.rxq.last_used_idx = self.rxq.last_used_idx.wrapping_add(1);

        let slot = elem.id as usize;
        let total_len = elem.len as usize;
        let mut frame_len = None;

        if slot < QSIZE && total_len > VIRTIO_NET_HDR_LEN {
            let payload_len = total_len - VIRTIO_NET_HDR_LEN;
            if payload_len <= buf.len() && payload_len <= MAX_ETH_FRAME {
                unsafe {
                    let src = self.rxq.slot_va(slot).add(VIRTIO_NET_HDR_LEN);
                    ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), payload_len);
                }
                frame_len = Some(payload_len);
            }
        }

        if slot < QSIZE {
            self.push_rx_slot(slot);
            self.write_reg(REG_QUEUE_NOTIFY, 0);
        }
        frame_len
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), i32> {
        if frame.is_empty() || frame.len() > MAX_ETH_FRAME {
            return Err(-errno::EINVAL);
        }
        self.reclaim_tx();

        let mut chosen = None;
        for step in 0..QSIZE {
            let idx = (self.txq.next_slot + step) % QSIZE;
            if !self.txq.in_flight[idx] {
                chosen = Some(idx);
                self.txq.next_slot = (idx + 1) % QSIZE;
                break;
            }
        }
        let slot = chosen.ok_or(-errno::EAGAIN)?;
        let total_len = VIRTIO_NET_HDR_LEN + frame.len();
        if total_len > PKT_BUF_STRIDE {
            return Err(-errno::EINVAL);
        }

        unsafe {
            let dst = self.txq.slot_va(slot);
            // Zero 12-byte VirtioNetHdrV1
            ptr::write_bytes(dst, 0, VIRTIO_NET_HDR_LEN);
            ptr::copy_nonoverlapping(frame.as_ptr(), dst.add(VIRTIO_NET_HDR_LEN), frame.len());

            let d = self.txq.desc.add(slot);
            (*d).addr = self.txq.slot_pa(slot);
            (*d).len = total_len as u32;
            (*d).flags = 0;
            (*d).next = 0;

            self.txq.in_flight[slot] = true;
            let ring_pos = (self.txq.avail_idx as usize) % QSIZE;
            ptr::write_volatile(&mut (*self.txq.avail).ring[ring_pos], slot as u16);
            fence(Ordering::SeqCst);
            self.txq.avail_idx = self.txq.avail_idx.wrapping_add(1);
            ptr::write_volatile(&mut (*self.txq.avail).idx, self.txq.avail_idx);
            fence(Ordering::SeqCst);
        }
        self.write_reg(REG_QUEUE_NOTIFY, 1);
        Ok(())
    }

    fn handle_irq(&mut self) {
        let isr = self.read_reg(REG_INTERRUPT_STATUS);
        if isr != 0 {
            self.write_reg(REG_INTERRUPT_ACK, isr);
        }
        self.reclaim_tx();
    }
}
