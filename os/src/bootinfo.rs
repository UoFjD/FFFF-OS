//! Unified dual-platform `BootInfo` contract and minimal FDT (DTB) parser.

use core::cell::UnsafeCell;
use core::mem::{align_of, offset_of, size_of};
use core::ptr;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::bsp;

static DTB_PA: AtomicU64 = AtomicU64::new(0);
static DTB_SIZE: AtomicU64 = AtomicU64::new(0);

#[allow(dead_code)]
pub fn dtb_region() -> Option<(u64, u64)> {
    let pa = DTB_PA.load(Ordering::Acquire);
    let sz = DTB_SIZE.load(Ordering::Acquire);
    if pa != 0 && sz != 0 {
        Some((pa, sz))
    } else {
        None
    }
}

/// Unified boot information passed to S-mode across QEMU `virt` and MinisysSoC (`FFSP`).
///
/// Layout strictly matches SPEC §2.4 (`#[repr(C)]`, 4 KiB page aligned, all little-endian).
#[repr(C, align(4096))]
#[derive(Clone, Copy)]
pub struct BootInfo {
    pub magic: u32,
    pub version: u32,
    pub size: u32,
    pub platform_id: u32,
    pub ram_base: u64,
    pub ram_size: u64,
    pub reserved_base: u64,
    pub reserved_size: u64,
    pub cpu_hz: u64,
    pub mtime_hz: u64,
    pub boot_unix_sec: u64,
    pub uart_base: u64,
    pub clint_base: u64,
    pub plic_base: u64,
    pub net_base: u64,
    pub sysctrl_base: u64,
    pub uart_irq: u32,
    pub net_irq: u32,
    pub flags: u32,
    pub reserved0: u32,
    pub mac_addr: [u8; 6],
    pub nbd_port: u16,
    pub ipv4_addr: [u8; 4],
    pub host_ipv4: [u8; 4],
    pub overlay_port: u16,
    pub game_udp_port: u16,
    pub cmdline: [u8; 256],
}

pub const BOOTINFO_PAYLOAD_BYTES: u32 = (offset_of!(BootInfo, cmdline) + 256) as u32;

// Compile-time ABI layout assertions against SPEC §2.4.
const _: () = {
    assert!(align_of::<BootInfo>() == 4096);
    assert!(size_of::<BootInfo>() == 4096);
    assert!(offset_of!(BootInfo, magic) == 0);
    assert!(offset_of!(BootInfo, platform_id) == 12);
    assert!(offset_of!(BootInfo, ram_base) == 16);
    assert!(offset_of!(BootInfo, uart_irq) == 112);
    assert!(offset_of!(BootInfo, mac_addr) == 128);
    assert!(offset_of!(BootInfo, nbd_port) == 134);
    assert!(offset_of!(BootInfo, ipv4_addr) == 136);
    assert!(offset_of!(BootInfo, host_ipv4) == 140);
    assert!(offset_of!(BootInfo, overlay_port) == 144);
    assert!(offset_of!(BootInfo, game_udp_port) == 146);
    assert!(offset_of!(BootInfo, cmdline) == 148);
    assert!(BOOTINFO_PAYLOAD_BYTES == 404);
};

/// `BootInfo.flags` bit definitions.
pub const FLAG_PMP_SUPPORTED: u32 = 1 << 0;
pub const FLAG_FROM_DTB: u32 = 1 << 1;
pub const FLAG_FROM_FFBI: u32 = 1 << 2;
pub const FLAG_BOOTINFO_DEFAULT: u32 = 1 << 3;
const KNOWN_FLAGS: u32 =
    FLAG_PMP_SUPPORTED | FLAG_FROM_DTB | FLAG_FROM_FFBI | FLAG_BOOTINFO_DEFAULT;

impl BootInfo {
    /// Compile-time Minisys defaults. Only used as the static storage template until
    /// `init()` installs a validated boot source, and as an explicit debug-only fallback.
    pub const fn empty() -> Self {
        Self {
            magic: bsp::BOOTINFO_MAGIC,
            version: bsp::BOOTINFO_VERSION,
            size: BOOTINFO_PAYLOAD_BYTES,
            platform_id: bsp::PLATFORM_MINISYS_SOC,
            ram_base: bsp::DDR_BASE,
            ram_size: bsp::DDR_SIZE,
            reserved_base: bsp::DDR_BASE,
            reserved_size: 0x0020_0000, // 0x8000_0000..0x8020_0000 (kernel + BOOTINFO_PA)
            cpu_hz: bsp::CPU_HZ,
            mtime_hz: bsp::MTIME_HZ,
            boot_unix_sec: 0,
            uart_base: bsp::UART_BASE,
            clint_base: bsp::CLINT_BASE,
            plic_base: bsp::PLIC_BASE,
            net_base: bsp::ETH_BASE,
            sysctrl_base: bsp::SYSCTRL_BASE,
            uart_irq: bsp::UART_IRQ,
            net_irq: bsp::ETH_IRQ,
            flags: 0,
            reserved0: 0,
            mac_addr: bsp::DEFAULT_MAC,
            nbd_port: bsp::NBD_PORT,
            ipv4_addr: bsp::DEFAULT_BOARD_IPV4,
            host_ipv4: bsp::DEFAULT_HOST_IPV4,
            overlay_port: 0,
            game_udp_port: bsp::GAME_UDP_PORT,
            cmdline: [0u8; 256],
        }
    }

    /// QEMU `virt` defaults, overridden by the parsed DTB where available.
    pub const fn qemu_defaults() -> Self {
        Self {
            magic: bsp::BOOTINFO_MAGIC,
            version: bsp::BOOTINFO_VERSION,
            size: BOOTINFO_PAYLOAD_BYTES,
            platform_id: bsp::PLATFORM_QEMU_VIRT,
            ram_base: bsp::DDR_BASE,
            ram_size: bsp::DDR_SIZE,
            reserved_base: bsp::DDR_BASE,
            reserved_size: 0x0020_0000,
            cpu_hz: bsp::QEMU_DEFAULT_MTIME_HZ,
            mtime_hz: bsp::QEMU_DEFAULT_MTIME_HZ,
            boot_unix_sec: 0,
            uart_base: bsp::UART_BASE,
            clint_base: 0x0200_0000,
            plic_base: bsp::PLIC_BASE,
            net_base: 0x1000_1000,
            sysctrl_base: 0,
            uart_irq: bsp::QEMU_UART_IRQ,
            net_irq: 1,
            flags: FLAG_FROM_DTB,
            reserved0: 0,
            mac_addr: bsp::DEFAULT_MAC,
            nbd_port: bsp::NBD_PORT,
            ipv4_addr: bsp::DEFAULT_BOARD_IPV4,
            host_ipv4: bsp::DEFAULT_HOST_IPV4,
            overlay_port: 0,
            game_udp_port: bsp::GAME_UDP_PORT,
            cmdline: [0u8; 256],
        }
    }

    /// Strict sanity validation of a boot descriptor. A failure is fatal: callers must
    /// not silently boot with partial/garbage boot information.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.magic != bsp::BOOTINFO_MAGIC {
            return Err("bad magic");
        }
        if self.version != bsp::BOOTINFO_VERSION {
            return Err("unsupported version");
        }
        if self.size != BOOTINFO_PAYLOAD_BYTES {
            return Err("bad payload size");
        }
        if self.platform_id != bsp::PLATFORM_QEMU_VIRT
            && self.platform_id != bsp::PLATFORM_MINISYS_SOC
        {
            return Err("unknown platform_id");
        }
        if self.ram_base != bsp::DDR_BASE
            || self.ram_size == 0
            || self.ram_size > bsp::DDR_SIZE
            || (self.ram_size & 0xFFF) != 0
        {
            return Err("invalid RAM range");
        }
        if (self.reserved_base & 0xFFF) != 0
            || (self.reserved_size & 0xFFF) != 0
            || self.reserved_size == 0
            || self.reserved_base < self.ram_base
            || self
                .reserved_base
                .checked_add(self.reserved_size)
                .map_or(true, |end| end > self.ram_base + self.ram_size)
        {
            return Err("invalid reserved range");
        }
        let reserved_end = self.reserved_base + self.reserved_size;
        if bsp::BOOTINFO_PA < self.reserved_base || bsp::BOOTINFO_PA + 0x1000 > reserved_end {
            return Err("BOOTINFO_PA outside reserved range");
        }
        if self.cpu_hz == 0 || self.mtime_hz == 0 {
            return Err("zero CPU/mtime frequency");
        }
        if self.uart_base == 0 || self.clint_base == 0 || self.plic_base == 0 {
            return Err("missing MMIO base");
        }
        if self.uart_irq == 0 {
            return Err("missing UART IRQ");
        }
        if self.net_base == 0 || self.net_irq == 0 || self.net_irq == self.uart_irq {
            return Err("invalid network base/IRQ");
        }
        if self.mac_addr == [0; 6] || (self.mac_addr[0] & 1) != 0 {
            return Err("invalid MAC address");
        }
        if self.nbd_port == 0 || self.game_udp_port == 0 || self.nbd_port == self.game_udp_port {
            return Err("invalid service ports");
        }
        if self.ipv4_addr == [0; 4]
            || self.host_ipv4 == [0; 4]
            || self.ipv4_addr == self.host_ipv4
            || self.ipv4_addr[0] == 0
            || self.host_ipv4[0] == 0
        {
            return Err("invalid IPv4 addresses");
        }
        if (self.flags & !KNOWN_FLAGS) != 0 {
            return Err("unknown flags");
        }
        if self.platform_id == bsp::PLATFORM_MINISYS_SOC {
            if self.uart_base != bsp::UART_BASE
                || self.clint_base != bsp::CLINT_BASE
                || self.plic_base != bsp::PLIC_BASE
                || self.net_base != bsp::ETH_BASE
                || self.sysctrl_base != bsp::SYSCTRL_BASE
            {
                return Err("Minisys MMIO bases mismatch BSP");
            }
        } else if self.sysctrl_base != 0 || self.net_base != 0x1000_1000 {
            return Err("QEMU MMIO bases mismatch platform");
        }
        Ok(())
    }

    pub fn platform_name(&self) -> &'static str {
        match self.platform_id {
            bsp::PLATFORM_QEMU_VIRT => "QEMU_VIRT",
            bsp::PLATFORM_MINISYS_SOC => "MINISYS_SOC",
            _ => "UNKNOWN",
        }
    }

    #[allow(dead_code)]
    pub fn cmdline_str(&self) -> &str {
        let len = self
            .cmdline
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.cmdline.len());
        core::str::from_utf8(&self.cmdline[..len]).unwrap_or("")
    }
}

struct BootInfoCell(UnsafeCell<BootInfo>);
unsafe impl Sync for BootInfoCell {}

static BOOT_INFO: BootInfoCell = BootInfoCell(UnsafeCell::new(BootInfo::empty()));

struct DtbParsed {
    timebase_hz: Option<u64>,
    ram_base: Option<u64>,
    ram_size: Option<u64>,
    uart_irq: Option<u32>,
    bootargs: [u8; 256],
    bootargs_len: usize,
    total_size: u32,
}

impl DtbParsed {
    const fn empty(total_size: u32) -> Self {
        Self {
            timebase_hz: None,
            ram_base: None,
            ram_size: None,
            uart_irq: None,
            bootargs: [0; 256],
            bootargs_len: 0,
            total_size,
        }
    }
}

#[inline]
fn read_be32(base: *const u8, off: usize) -> u32 {
    let mut b = [0u8; 4];
    unsafe {
        ptr::copy_nonoverlapping(base.add(off), b.as_mut_ptr(), 4);
    }
    u32::from_be_bytes(b)
}

#[inline]
fn read_be64(base: *const u8, off: usize) -> u64 {
    let mut b = [0u8; 8];
    unsafe {
        ptr::copy_nonoverlapping(base.add(off), b.as_mut_ptr(), 8);
    }
    u64::from_be_bytes(b)
}

unsafe fn cstr_slice<'a>(base: *const u8, off: usize, limit: usize) -> &'a [u8] {
    let mut len = 0usize;
    while off + len < limit && *base.add(off + len) != 0 {
        len += 1;
    }
    core::slice::from_raw_parts(base.add(off), len)
}

/// Minimal safe FDT v17 parser reading from the kernel linear direct map.
fn parse_dtb(dtb_pa: u64) -> Option<DtbParsed> {
    if dtb_pa == 0 || (dtb_pa & 3) != 0 {
        return None;
    }
    if dtb_pa < bsp::DDR_BASE || dtb_pa >= bsp::DDR_BASE + bsp::DDR_SIZE {
        return None;
    }
    let base = bsp::pa_to_phys_va(dtb_pa) as *const u8;
    let magic = read_be32(base, 0);
    if magic != 0xD00D_FEED {
        return None;
    }
    let totalsize = read_be32(base, 4) as usize;
    let off_dt_struct = read_be32(base, 8) as usize;
    let off_dt_strings = read_be32(base, 12) as usize;
    let size_dt_strings = read_be32(base, 32) as usize;
    let size_dt_struct = read_be32(base, 36) as usize;

    if totalsize < 40
        || totalsize > 4 * 1024 * 1024
        || off_dt_struct + size_dt_struct > totalsize
        || off_dt_strings + size_dt_strings > totalsize
    {
        return None;
    }

    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_NOP: u32 = 4;
    const FDT_END: u32 = 9;

    let mut out = DtbParsed::empty(totalsize as u32);

    let mut off = off_dt_struct;
    let end = off_dt_struct + size_dt_struct;
    let mut depth: usize = 0;
    let mut in_cpus = false;
    let mut in_memory = false;
    let mut in_chosen = false;
    let mut in_uart = false;

    while off + 4 <= end {
        let token = read_be32(base, off);
        off += 4;
        match token {
            FDT_BEGIN_NODE => {
                let name = unsafe { cstr_slice(base, off, end) };
                off = (off + name.len() + 1 + 3) & !3;
                depth += 1;
                if depth == 2 {
                    in_cpus = name == b"cpus";
                    in_memory = name.starts_with(b"memory");
                    in_chosen = name == b"chosen";
                    in_uart =
                        name.starts_with(b"serial@10000000") || name.starts_with(b"uart@10000000");
                } else if depth == 3 {
                    if name.starts_with(b"serial@10000000") || name.starts_with(b"uart@10000000") {
                        in_uart = true;
                    }
                }
            }
            FDT_END_NODE => {
                if depth == 2 {
                    in_cpus = false;
                    in_memory = false;
                    in_chosen = false;
                    in_uart = false;
                } else if depth == 3 {
                    in_uart = false;
                }
                depth = depth.saturating_sub(1);
            }
            FDT_PROP => {
                if off + 8 > end {
                    break;
                }
                let len = read_be32(base, off) as usize;
                let nameoff = read_be32(base, off + 4) as usize;
                off += 8;
                if off + len > end || nameoff >= size_dt_strings {
                    break;
                }
                let pname = unsafe {
                    cstr_slice(
                        base,
                        off_dt_strings + nameoff,
                        off_dt_strings + size_dt_strings,
                    )
                };
                if in_cpus && depth == 2 && pname == b"timebase-frequency" {
                    if len == 4 {
                        out.timebase_hz = Some(read_be32(base, off) as u64);
                    } else if len == 8 {
                        out.timebase_hz = Some(read_be64(base, off));
                    }
                } else if in_memory && depth == 2 && pname == b"reg" && len >= 16 {
                    out.ram_base = Some(read_be64(base, off));
                    out.ram_size = Some(read_be64(base, off + 8));
                } else if in_chosen && depth == 2 && pname == b"bootargs" && len > 0 {
                    let copy_len = len.min(out.bootargs.len() - 1);
                    unsafe {
                        ptr::copy_nonoverlapping(
                            base.add(off),
                            out.bootargs.as_mut_ptr(),
                            copy_len,
                        );
                    }
                    out.bootargs_len = copy_len;
                } else if in_uart && pname == b"interrupts" && len >= 4 {
                    out.uart_irq = Some(read_be32(base, off));
                }
                off = (off + len + 3) & !3;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => break,
        }
    }

    Some(out)
}

fn try_read_ffbi(pa: u64) -> Result<BootInfo, &'static str> {
    if pa == 0 || (pa & 0xFFF) != 0 {
        return Err("unaligned or zero BootInfo address");
    }
    if pa < bsp::DDR_BASE || pa + 4096 > bsp::DDR_BASE + bsp::DDR_SIZE {
        return Err("BootInfo address outside DDR");
    }
    let ptr = bsp::pa_to_phys_va(pa) as *const BootInfo;
    let info = unsafe { ptr::read_volatile(ptr) };
    info.validate()?;
    Ok(info)
}

/// Discover and construct the unified `BootInfo` structure.
///
/// Discovery order matches SPEC §2.4:
/// 1. `raw_arg` (from M-mode `a1`) has little-endian DTB magic `0xEDFE_0DD0` -> QEMU `virt`.
/// 2. `raw_arg` has `"FFBI"` magic `0x4646_4249` -> prebuilt `BootInfo`.
/// 3. Fixed `BOOTINFO_PA` (`0x801F_F000`) has `"FFBI"` -> hardware `spi_autoboot` `bootinfo.bin`.
/// 4. Only with explicit feature `debug-default-bootinfo`: compile-time Minisys defaults.
/// Any other case halts with a panic/diagnostic instead of silently guessing.
pub fn init(raw_arg: u64, pmp_supported: bool) -> &'static BootInfo {
    let first_word = if raw_arg != 0
        && (raw_arg & 3) == 0
        && raw_arg >= bsp::DDR_BASE
        && raw_arg + 4 <= bsp::DDR_BASE + bsp::DDR_SIZE
    {
        unsafe { ptr::read_volatile(bsp::pa_to_phys_va(raw_arg) as *const u32) }
    } else {
        0
    };

    let info = if first_word == bsp::DTB_MAGIC_LE {
        let dtb = match parse_dtb(raw_arg) {
            Some(d) => d,
            None => panic!("BootInfo: invalid QEMU DTB at 0x{:x}", raw_arg),
        };
        let mut info = BootInfo::qemu_defaults();
        if pmp_supported {
            info.flags |= FLAG_PMP_SUPPORTED;
        }
        if let Some(hz) = dtb.timebase_hz {
            info.mtime_hz = hz;
            info.cpu_hz = hz;
        }
        if let (Some(base), Some(size)) = (dtb.ram_base, dtb.ram_size) {
            info.ram_base = base;
            info.ram_size = size;
        }
        if let Some(irq) = dtb.uart_irq {
            info.uart_irq = irq;
        }
        if dtb.bootargs_len > 0 {
            info.cmdline[..dtb.bootargs_len].copy_from_slice(&dtb.bootargs[..dtb.bootargs_len]);
        }
        if let Err(e) = info.validate() {
            panic!("BootInfo: invalid QEMU DTB fields: {}", e);
        }
        DTB_PA.store(raw_arg, Ordering::Release);
        DTB_SIZE.store(dtb.total_size as u64, Ordering::Release);
        info
    } else if first_word == bsp::BOOTINFO_MAGIC {
        let mut loaded = match try_read_ffbi(raw_arg) {
            Ok(v) => v,
            Err(e) => panic!("BootInfo: invalid FFBI at 0x{:x}: {}", raw_arg, e),
        };
        if pmp_supported {
            loaded.flags |= FLAG_PMP_SUPPORTED;
        }
        loaded.flags |= FLAG_FROM_FFBI;
        if let Err(e) = loaded.validate() {
            panic!("BootInfo: invalid FFBI fields at 0x{:x}: {}", raw_arg, e);
        }
        loaded
    } else {
        match try_read_ffbi(bsp::BOOTINFO_PA) {
            Ok(mut loaded) => {
                if pmp_supported {
                    loaded.flags |= FLAG_PMP_SUPPORTED;
                }
                loaded.flags |= FLAG_FROM_FFBI;
                if let Err(e) = loaded.validate() {
                    panic!(
                        "BootInfo: invalid FFBI fields at 0x{:x}: {}",
                        bsp::BOOTINFO_PA,
                        e
                    );
                }
                loaded
            }
            Err(e) => {
                #[cfg(feature = "debug-default-bootinfo")]
                {
                    crate::kprintln!(
                        "[M1] BootInfo: WARNING missing/invalid at 0x{:x} ({}), using DEBUG defaults",
                        bsp::BOOTINFO_PA,
                        e
                    );
                    let mut info = BootInfo::empty();
                    if pmp_supported {
                        info.flags |= FLAG_PMP_SUPPORTED;
                    }
                    info.flags |= FLAG_BOOTINFO_DEFAULT;
                    info
                }
                #[cfg(not(feature = "debug-default-bootinfo"))]
                {
                    panic!(
                        "BootInfo: missing/invalid FFBI at 0x{:x}: {} (no debug-default-bootinfo feature)",
                        bsp::BOOTINFO_PA,
                        e
                    );
                }
            }
        }
    };
    if let Err(e) = info.validate() {
        panic!("BootInfo: final validation failed: {}", e);
    }
    unsafe {
        *BOOT_INFO.0.get() = info;
        &*BOOT_INFO.0.get()
    }
}

#[allow(dead_code)]
pub fn get() -> &'static BootInfo {
    unsafe { &*BOOT_INFO.0.get() }
}
