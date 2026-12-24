//! MinisysSoC `eth_minisys_top` Ethernet driver (`0x1001_0000`, Frozen SPEC v1.1 §3.2, IV3.2 RMII).
//!
//! Matches `rtl/eth-1g/eth_minisys_top.sv`:
//! - 32-bit CSRs at `0x0000..0x0054`
//! - 2 KiB direct 64-bit `TX_SLOT_WIN` (`0x1000..0x17FF`) & `RX_SLOT_WIN` (`0x1800..0x1FFF`)
//! - Clause 22 MDIO helper (`MDIO_CTRL`/`MDIO_DATA`) for SMSC LAN8720A RMII PHY (PHYAD=1)
//! - Dual-clock MTU 1500 8-slot queues (`TX_COMMIT`/`RX_POP`, `IRQ_STATUS` RW1C)

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use core::ptr;
use core::sync::atomic::{fence, Ordering};

use crate::bsp;
use crate::drivers::net::{register_irq_handler, PacketDevice, IRQ_KIND_MINISYS, MAX_ETH_FRAME};
use crate::errno;

// CSR offsets (SPEC §3.2)
const REG_CTRL: usize = 0x0000;
const REG_STATUS: usize = 0x0004;
const REG_IRQ_STATUS: usize = 0x0008;
const REG_IRQ_ENABLE: usize = 0x000C;
const REG_MAC_LO: usize = 0x0010;
const REG_MAC_HI: usize = 0x0014;
const REG_TX_META: usize = 0x0018;
const REG_TX_CSUM: usize = 0x001C;
const REG_TX_COMMIT: usize = 0x0020;
const REG_RX_META: usize = 0x0024;
const REG_RX_POP: usize = 0x0028;
const REG_MDIO_CTRL: usize = 0x0030;
const REG_MDIO_DATA: usize = 0x0034;
const REG_STAT_TX_FRAMES: usize = 0x0040;
const REG_STAT_RX_FRAMES: usize = 0x0044;
const REG_STAT_RX_ERRORS: usize = 0x0048;
const REG_STAT_RX_DROPPED: usize = 0x004C;
const REG_STAT_PCS_ERR_CNT: usize = 0x0050;
const REG_STAT_RX_PARTNER_ABILITY: usize = 0x0054;

const TX_SLOT_WIN: usize = 0x1000;
const RX_SLOT_WIN: usize = 0x1800;

// CTRL bits
const CTRL_SOFT_RESET: u32 = 1 << 0;
const CTRL_PROMISC: u32 = 1 << 1;
const CTRL_RMII_100M: u32 = 0 << 2;
const CTRL_AN_RESTART: u32 = 1 << 4;
const CTRL_CNT_CLEAR: u32 = 1 << 5;

// STATUS bits
const LAN8720A_ADDR: u8 = 1;
const STATUS_RMII_100M: u32 = 1 << 1;
const STATUS_AN_COMPLETE: u32 = 1 << 2;
const STATUS_RX_AVAIL: u32 = 1 << 3;
const STATUS_TX_SPACE: u32 = 1 << 4;

// IRQ bits
const IRQ_RX_AVAIL: u32 = 1 << 0;
const IRQ_TX_SPACE: u32 = 1 << 1;
const IRQ_LINK_CHG: u32 = 1 << 2;

// RX_META bits
const RX_META_LEN_MASK: u32 = 0x3FFF;
const RX_META_VALID: u32 = 1 << 31;

// MDIO_CTRL bits
const MDIO_WRITE: u32 = 1 << 10;
const MDIO_START: u32 = 1 << 11;
const MDIO_BUSY: u32 = 1 << 31;

const MIN_TX_FRAME: usize = 60;
const MAX_TX_FRAME: usize = 1518;

#[derive(Clone, Copy, Debug)]
pub struct MinisysEthHwStats {
    pub tx_frames: u32,
    pub rx_frames: u32,
    pub rx_errors: u32,
    pub rx_dropped: u32,
    pub pcs_err_cnt: u32,
    pub partner_ability: u16,
}

pub struct MinisysEthDevice {
    mmio_va: usize,
    irq: u32,
    mac: [u8; 6],
}

/// RX_AVAIL reasserts every cycle until the queue drains. Mask it before
/// completing the PLIC claim so the consumer can run and pop the packet.
pub(super) fn ack_irq(base: usize) {
    unsafe {
        let status = (base + REG_IRQ_STATUS) as *mut u32;
        let pending = ptr::read_volatile(status);
        if pending & IRQ_RX_AVAIL != 0 {
            ptr::write_volatile((base + REG_IRQ_ENABLE) as *mut u32, IRQ_LINK_CHG);
        }
        if pending != 0 {
            ptr::write_volatile(status, pending);
        }
    }
}

impl MinisysEthDevice {
    #[inline]
    fn read32(&self, off: usize) -> u32 {
        unsafe { ptr::read_volatile((self.mmio_va + off) as *const u32) }
    }

    #[inline]
    fn write32(&self, off: usize, val: u32) {
        unsafe { ptr::write_volatile((self.mmio_va + off) as *mut u32, val) }
    }

    #[inline]
    fn read64(&self, off: usize) -> u64 {
        unsafe { ptr::read_volatile((self.mmio_va + off) as *const u64) }
    }

    #[inline]
    fn write64(&self, off: usize, val: u64) {
        unsafe { ptr::write_volatile((self.mmio_va + off) as *mut u64, val) }
    }

    /// Initialize `eth_minisys_top` at `mmio_pa` (`0x1001_0000`).
    pub fn init(mmio_pa: u64, irq: u32, mac: [u8; 6]) -> Option<Self> {
        if mmio_pa == 0 {
            return None;
        }
        let mmio_va = bsp::pa_to_phys_va(mmio_pa);
        let dev = Self { mmio_va, irq, mac };

        // 1. Pulse soft reset to cleanly initialize dual-clock queues & MAC/PCS.
        dev.write32(REG_IRQ_ENABLE, 0);
        dev.write32(REG_CTRL, CTRL_SOFT_RESET | CTRL_RMII_100M);
        for _ in 0..64 {
            core::hint::spin_loop();
        }
        dev.write32(REG_CTRL, CTRL_RMII_100M);

        // eth_mac compares the first destination octet with mac_address[7:0].
        let mac_lo = u32::from_le_bytes([mac[0], mac[1], mac[2], mac[3]]);
        let mac_hi = u16::from_le_bytes([mac[4], mac[5]]) as u32;
        dev.write32(REG_MAC_LO, mac_lo);
        dev.write32(REG_MAC_HI, mac_hi);

        // 3. Clear sticky IRQs and enable RX_AVAIL + LINK_CHG interrupts.
        dev.write32(REG_IRQ_STATUS, IRQ_RX_AVAIL | IRQ_TX_SPACE | IRQ_LINK_CHG);
        dev.write32(REG_IRQ_ENABLE, IRQ_RX_AVAIL | IRQ_LINK_CHG);
        fence(Ordering::SeqCst);

        register_irq_handler(IRQ_KIND_MINISYS, irq, mmio_va);
        Some(dev)
    }

    /// Clause 22 MDIO register read (e.g., Reg 2/3 for SMSC LAN8720A PHY ID `0x0007C0F1`).
    pub fn mdio_read(&self, phy_addr: u8, reg_addr: u8) -> Result<u16, i32> {
        self.wait_mdio_idle()?;
        let ctrl = ((phy_addr as u32) & 0x1F) | (((reg_addr as u32) & 0x1F) << 5) | MDIO_START;
        self.write32(REG_MDIO_CTRL, ctrl);
        self.wait_mdio_idle()?;
        Ok((self.read32(REG_MDIO_DATA) & 0xFFFF) as u16)
    }

    /// Clause 22 MDIO register write.
    pub fn mdio_write(&self, phy_addr: u8, reg_addr: u8, val: u16) -> Result<(), i32> {
        self.wait_mdio_idle()?;
        self.write32(REG_MDIO_DATA, val as u32);
        let ctrl = ((phy_addr as u32) & 0x1F)
            | (((reg_addr as u32) & 0x1F) << 5)
            | MDIO_WRITE
            | MDIO_START;
        self.write32(REG_MDIO_CTRL, ctrl);
        self.wait_mdio_idle()
    }

    fn wait_mdio_idle(&self) -> Result<(), i32> {
        for _ in 0..200_000 {
            if (self.read32(REG_MDIO_CTRL) & MDIO_BUSY) == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(-errno::ETIMEDOUT)
    }

    pub fn hw_stats(&self) -> MinisysEthHwStats {
        MinisysEthHwStats {
            tx_frames: self.read32(REG_STAT_TX_FRAMES),
            rx_frames: self.read32(REG_STAT_RX_FRAMES),
            rx_errors: self.read32(REG_STAT_RX_ERRORS),
            rx_dropped: self.read32(REG_STAT_RX_DROPPED),
            pcs_err_cnt: self.read32(REG_STAT_PCS_ERR_CNT),
            partner_ability: (self.read32(REG_STAT_RX_PARTNER_ABILITY) & 0xFFFF) as u16,
        }
    }
}

impl PacketDevice for MinisysEthDevice {
    fn name(&self) -> &'static str {
        "minisys-eth-rmii"
    }

    fn mac_addr(&self) -> [u8; 6] {
        self.mac
    }

    fn link_up(&self) -> bool {
        // Clear the latch-low indication first. MAC ready does not imply PHY link.
        if self.mdio_read(LAN8720A_ADDR, 1).is_err() {
            return false;
        }
        matches!(self.mdio_read(LAN8720A_ADDR, 1), Ok(bmsr) if bmsr != 0xffff && bmsr & 4 != 0)
    }

    fn irq_num(&self) -> u32 {
        self.irq
    }

    fn poll_rx(&mut self, buf: &mut [u8]) -> Option<usize> {
        if (self.read32(REG_STATUS) & STATUS_RX_AVAIL) == 0 {
            // Only clear a stale RX indication after draining. A new packet
            // racing the clear reasserts the level until it too is consumed.
            if self.read32(REG_IRQ_ENABLE) & IRQ_RX_AVAIL == 0 {
                self.write32(REG_IRQ_STATUS, IRQ_RX_AVAIL);
                self.write32(REG_IRQ_ENABLE, IRQ_RX_AVAIL | IRQ_LINK_CHG);
            }
            return None;
        }
        let meta = self.read32(REG_RX_META);
        if (meta & RX_META_VALID) == 0 {
            return None;
        }
        let frame_len = (meta & RX_META_LEN_MASK) as usize;
        let result = if frame_len > 0 && frame_len <= buf.len() && frame_len <= MAX_ETH_FRAME {
            let full_words = frame_len / 8;
            for i in 0..full_words {
                let w = self.read64(RX_SLOT_WIN + i * 8).to_le_bytes();
                buf[i * 8..(i + 1) * 8].copy_from_slice(&w);
            }
            let rem = frame_len % 8;
            if rem > 0 {
                let w = self.read64(RX_SLOT_WIN + full_words * 8).to_le_bytes();
                buf[full_words * 8..frame_len].copy_from_slice(&w[..rem]);
            }
            Some(frame_len)
        } else {
            None
        };
        fence(Ordering::SeqCst);
        self.write32(REG_RX_POP, 1);
        result
    }

    fn send_tx(&mut self, frame: &[u8]) -> Result<(), i32> {
        if frame.is_empty() || frame.len() > MAX_TX_FRAME {
            return Err(-errno::EINVAL);
        }
        if (self.read32(REG_STATUS) & STATUS_TX_SPACE) == 0 {
            return Err(-errno::EAGAIN);
        }

        let tx_len = frame.len().max(MIN_TX_FRAME);
        let words = (tx_len + 7) / 8;
        for i in 0..words {
            let mut lane = [0u8; 8];
            let start = i * 8;
            if start < frame.len() {
                let copy_n = (frame.len() - start).min(8);
                lane[..copy_n].copy_from_slice(&frame[start..start + copy_n]);
            }
            self.write64(TX_SLOT_WIN + i * 8, u64::from_le_bytes(lane));
        }

        self.write32(REG_TX_META, (tx_len as u32) & 0x3FFF);
        self.write32(REG_TX_CSUM, 0);
        fence(Ordering::SeqCst);
        self.write32(REG_TX_COMMIT, 1);
        Ok(())
    }

    fn handle_irq(&mut self) {
        ack_irq(self.mmio_va);
    }
}
