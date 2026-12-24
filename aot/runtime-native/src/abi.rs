//! Exact AOT state, `pie-meta.bin`, and AArch64/Linux glibc ABI structure definitions.
//! All offsets are verified at compile time against `aot/runtime/abi.h` and Linux asm-generic headers.

#![allow(dead_code)]

use core::mem::{offset_of, size_of};

pub const AOT_NZCV: usize = 784;
pub const AOT_TPIDR: usize = 792;
pub const AOT_HELPER: usize = 800;
pub const AOT_IMPORT: usize = 808;
pub const AOT_FAULT: usize = 816;
pub const AOT_FPCR: usize = 824;
pub const AOT_FPSR: usize = 832;
pub const AOT_EXCL: usize = 840;
pub const AOT_EXCL_WORD: usize = 848;
pub const AOT_CACHE_LIVE: usize = 856;
pub const AOT_AUDIO_RESAMPLE: usize = 872;
pub const AOT_CACHE_SLOTS: usize = 14;
pub const AOT_VECTOR_STATE: usize = 256;
pub const AOT_UNCACHED: u8 = 255;
pub const AOT_GUEST_BASE: u64 = 0x1000_0000;
pub const AOT_IMPORT_BASE: u64 = 0x2000_0000;
pub const AOT_CODE_BASE: u64 = 0x4000_0000;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AotState {
    pub x: [u64; 32],
    pub v: [[u64; 2]; 32],
    pub stage: [u64; 2],
    pub nzcv: u64,
    pub tpidr: u64,
    pub helper: Option<unsafe extern "C" fn(*mut AotState, u32, u64)>,
    pub import: Option<extern "C" fn(*mut AotState, usize)>,
    pub fault: Option<extern "C" fn(*mut AotState, u64)>,
    pub fpcr: u64,
    pub fpsr: u64,
    pub exclusive: u64,
    pub exclusive_word: u64,
    pub cache_live: u64,
    pub integer_imports: *mut *mut u8,
    /// Preserved offset-872 zero slot per SPEC §6.2 #1.
    pub audio_resample: *const u8,
}

impl AotState {
    pub const fn zeroed() -> Self {
        Self {
            x: [0; 32],
            v: [[0; 2]; 32],
            stage: [0; 2],
            nzcv: 0,
            tpidr: 0,
            helper: None,
            import: None,
            fault: None,
            fpcr: 0,
            fpsr: 0,
            exclusive: 0,
            exclusive_word: 0,
            cache_live: 0,
            integer_imports: core::ptr::null_mut(),
            audio_resample: core::ptr::null(),
        }
    }
}

const _: () = {
    assert!(offset_of!(AotState, v) == AOT_VECTOR_STATE);
    assert!(offset_of!(AotState, nzcv) == AOT_NZCV);
    assert!(offset_of!(AotState, tpidr) == AOT_TPIDR);
    assert!(offset_of!(AotState, helper) == AOT_HELPER);
    assert!(offset_of!(AotState, import) == AOT_IMPORT);
    assert!(offset_of!(AotState, fault) == AOT_FAULT);
    assert!(offset_of!(AotState, fpcr) == AOT_FPCR);
    assert!(offset_of!(AotState, fpsr) == AOT_FPSR);
    assert!(offset_of!(AotState, exclusive) == AOT_EXCL);
    assert!(offset_of!(AotState, exclusive_word) == AOT_EXCL_WORD);
    assert!(offset_of!(AotState, cache_live) == AOT_CACHE_LIVE);
    assert!(offset_of!(AotState, audio_resample) == AOT_AUDIO_RESAMPLE);
};

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct AotImage {
    pub lo: u64,
    pub count: u64,
    pub map_offset: u64,
    pub rx_size: u64,
    pub main: u64,
    pub init: u64,
    pub init_array: u64,
    pub init_count: u64,
    pub fini: u64,
    pub fini_array: u64,
    pub fini_count: u64,
    pub tls_addr: u64,
    pub tls_init: u64,
    pub tls_size: u64,
    pub tls_align: u64,
    pub phdr: u64,
    pub phnum: u64,
    pub import_count: u64,
    pub hot_bytes: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PieMetaHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub header_bytes: u32,
    pub image: AotImage,
    pub cached_gprs: [u8; AOT_CACHE_SLOTS],
    pub pad0: [u8; 2],
    pub fp_signal_count: u64,
    pub fp_signal_nan: [u32; 2],
    pub code_base: u64,
    pub guest_base: u64,
    pub load_count: u32,
    pub import_count: u32,
    pub loads_offset: u32,
    pub imports_offset: u32,
    pub strings_offset: u32,
    pub strings_bytes: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PieMetaLoad {
    pub vaddr: u64,
    pub page_vaddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub page_file_bytes: u64,
    pub page_offset: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PieMetaImport {
    pub slot: u64,
    pub name_off: u32,
    pub name_len: u32,
}

const _: () = {
    assert!(size_of::<AotImage>() == 152);
    assert!(size_of::<PieMetaHeader>() == 240);
    assert!(size_of::<PieMetaLoad>() == 48);
    assert!(size_of::<PieMetaImport>() == 16);
};

// ---------------------------------------------------------------------------
// Verified AArch64 / Linux asm-generic glibc 2.39 structs
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxTimespec {
    pub tv_sec: i64,
    pub tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxTimeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxStat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pub __pad1: u64,
    pub st_size: i64,
    pub st_blksize: i32,
    pub __pad2: i32,
    pub st_blocks: i64,
    pub st_atim: LinuxTimespec,
    pub st_mtim: LinuxTimespec,
    pub st_ctim: LinuxTimespec,
    pub __unused: [i32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinuxDirent {
    pub d_ino: u64,
    pub d_off: i64,
    pub d_reclen: u16,
    pub d_type: u8,
    pub d_name: [u8; 256],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxStatVfs {
    pub f_bsize: u64,
    pub f_frsize: u64,
    pub f_blocks: u64,
    pub f_bfree: u64,
    pub f_bavail: u64,
    pub f_files: u64,
    pub f_ffree: u64,
    pub f_favail: u64,
    pub f_fsid: u64,
    pub f_flag: u64,
    pub f_namemax: u64,
    pub __f_spare: [i32; 6],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinuxPollFd {
    pub fd: i32,
    pub events: i16,
    pub revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockAddrIn {
    pub sin_family: u16,
    pub sin_port: u16,
    pub sin_addr: u32,
    pub sin_zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SockAddrIn6 {
    pub sin6_family: u16,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: [u8; 16],
    pub sin6_scope_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AddrInfo {
    pub ai_flags: i32,
    pub ai_family: i32,
    pub ai_socktype: i32,
    pub ai_protocol: i32,
    pub ai_addrlen: u32,
    pub _pad: u32,
    pub ai_addr: *mut u8,
    pub ai_canonname: *mut u8,
    pub ai_next: *mut AddrInfo,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RLimit {
    pub rlim_cur: u64,
    pub rlim_max: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinuxTm {
    pub tm_sec: i32,
    pub tm_min: i32,
    pub tm_hour: i32,
    pub tm_mday: i32,
    pub tm_mon: i32,
    pub tm_year: i32,
    pub tm_wday: i32,
    pub tm_yday: i32,
    pub tm_isdst: i32,
    pub _pad: i32,
    pub tm_gmtoff: i64,
    pub tm_zone: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Elf64Phdr {
    pub p_type: u32,
    pub p_flags: u32,
    pub p_offset: u64,
    pub p_vaddr: u64,
    pub p_paddr: u64,
    pub p_filesz: u64,
    pub p_memsz: u64,
    pub p_align: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct LinkMap {
    pub l_addr: u64,
    pub l_name: *const u8,
    pub l_ld: *const u8,
    pub l_next: *mut LinkMap,
    pub l_prev: *mut LinkMap,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DlFindObject {
    pub dlfo_flags: u64,
    pub dlfo_map_start: *mut u8,
    pub dlfo_map_end: *mut u8,
    pub dlfo_link_map: *mut LinkMap,
    pub dlfo_eh_frame: *mut u8,
    pub _pad: [u64; 7],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DlPhdrInfo {
    pub dlpi_addr: u64,
    pub dlpi_name: *const u8,
    pub dlpi_phdr: *const Elf64Phdr,
    pub dlpi_phnum: u16,
    pub _pad: [u16; 3],
    pub dlpi_adds: u64,
    pub dlpi_subs: u64,
    pub dlpi_tls_modid: u64,
    pub dlpi_tls_data: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DlInfo {
    pub dli_fname: *const u8,
    pub dli_fbase: *mut u8,
    pub dli_sname: *const u8,
    pub dli_saddr: *mut u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ArmJmpBuf {
    pub x: [u64; 12], // x19..x30
    pub sp: u64,      // x31
    pub d: [u64; 8],  // v8..v15 low 64
    pub save_mask: i32,
    pub _pad: i32,
    pub mask: [u64; 16],
}

const _: () = {
    assert!(size_of::<LinuxStat>() == 128);
    assert!(offset_of!(LinuxStat, st_size) == 48);
    assert!(offset_of!(LinuxStat, st_blocks) == 64);
    assert!(offset_of!(LinuxStat, st_atim) == 72);
    assert!(size_of::<LinuxDirent>() == 280);
    assert!(offset_of!(LinuxDirent, d_type) == 18);
    assert!(offset_of!(LinuxDirent, d_name) == 19);
    assert!(size_of::<LinuxStatVfs>() == 112);
    assert!(size_of::<LinuxPollFd>() == 8);
    assert!(size_of::<SockAddrIn>() == 16);
    assert!(size_of::<SockAddrIn6>() == 28);
    assert!(size_of::<AddrInfo>() == 48);
    assert!(size_of::<RLimit>() == 16);
    assert!(size_of::<LinuxTm>() == 56);
    assert!(size_of::<DlFindObject>() == 96);
    assert!(offset_of!(DlFindObject, dlfo_eh_frame) == 32);
    assert!(size_of::<DlPhdrInfo>() == 64);
    assert!(offset_of!(DlPhdrInfo, dlpi_tls_data) == 56);
};

// Standard Linux errno constants (positive values).
pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const ESRCH: i32 = 3;
pub const EINTR: i32 = 4;
pub const EIO: i32 = 5;
pub const EBADF: i32 = 9;
pub const ECHILD: i32 = 10;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EACCES: i32 = 13;
pub const EFAULT: i32 = 14;
pub const EBUSY: i32 = 16;
pub const EEXIST: i32 = 17;
pub const ENOTDIR: i32 = 20;
pub const EISDIR: i32 = 21;
pub const EINVAL: i32 = 22;
pub const EMFILE: i32 = 24;
pub const ENOTTY: i32 = 25;
pub const ESPIPE: i32 = 29;
pub const EROFS: i32 = 30;
pub const EPIPE: i32 = 32;
pub const ERANGE: i32 = 34;
pub const ENOSYS: i32 = 38;
pub const ENOTEMPTY: i32 = 39;
pub const EOVERFLOW: i32 = 75;
pub const ENOTSOCK: i32 = 88;
pub const EAFNOSUPPORT: i32 = 97;
pub const EADDRINUSE: i32 = 98;
pub const ECONNRESET: i32 = 104;
pub const ENOTCONN: i32 = 107;
pub const ETIMEDOUT: i32 = 110;
pub const ECONNREFUSED: i32 = 111;
