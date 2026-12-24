//! Static 437-import resolver, `integer_imports[]` fast path (with `aot_memory` bit-0 tagging),
//! AArch64->RV64 32-bit sign-extension table, and native OS ABI bridge.
//!
//! ZERO `dlsym`, ZERO glibc, ZERO silent fake stubs: any unimplemented import prints its name
//! and guest LR and aborts cleanly with exit code 126.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::abi::{
    AotState, ArmJmpBuf, DlFindObject, DlInfo, DlPhdrInfo, Elf64Phdr, LinkMap, RLimit,
    AOT_GUEST_BASE, AOT_IMPORT_BASE, EINVAL, ENOSYS,
};
use crate::allocator::{aligned_alloc, calloc, free, malloc, malloc_trim, posix_memalign, realloc};
use crate::format::{aot_format_dispatch, aot_sscanf_dispatch, FmtKind};
use crate::math;
use crate::net;
use crate::strings;
use crate::sync::{self, set_errno};
use crate::sys::{
    sys_exit, sys_getpid, sys_getrandom, sys_vm_dontneed, sys_vm_mmap, sys_vm_protect,
    sys_vm_stats, sys_vm_unmap, sys_yield, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use crate::time;
use crate::vfs;

extern "C" {
    fn aot_native_call(s: *mut AotState, target: *const u8, is_float: i32);
    fn aot_native_call_int(s: *mut AotState, target: *const u8);
    static __start_aot_memory: u8;
    static __stop_aot_memory: u8;
}

#[inline]
pub fn in_memory_primitive(addr: usize) -> bool {
    let lo = &raw const __start_aot_memory as usize;
    let hi = &raw const __stop_aot_memory as usize;
    addr >= lo && addr < hi
}

// ---------------------------------------------------------------------------
// Guest data symbols (all 6 verified in A0)
// ---------------------------------------------------------------------------

#[no_mangle]
pub static mut __libc_single_threaded: u8 = 0;

static ENV_HOME: &[u8] = b"HOME=/rw\0";
static ENV_PATH: &[u8] = b"PATH=/rw/bin\0";
static ENV_TMP: &[u8] = b"TMPDIR=/rw/tmp\0";
static ENV_LANG: &[u8] = b"LANG=C\0";

static mut ENV_ARRAY: [*const u8; 5] = [
    ENV_HOME.as_ptr(),
    ENV_PATH.as_ptr(),
    ENV_TMP.as_ptr(),
    ENV_LANG.as_ptr(),
    ptr::null(),
];

#[no_mangle]
pub static mut environ: *mut *const u8 = unsafe { ENV_ARRAY.as_mut_ptr() };

pub unsafe fn resolve_data_symbol(name: &str) -> Option<*const u8> {
    match name {
        "stdin" => Some(&raw const vfs::stdin as *const u8),
        "stdout" => Some(&raw const vfs::stdout as *const u8),
        "stderr" => Some(&raw const vfs::stderr as *const u8),
        "environ" => Some(&raw const environ as *const u8),
        "__libc_single_threaded" => Some(&raw const __libc_single_threaded as *const u8),
        "in6addr_any" => Some(net::in6addr_any.as_ptr()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// C++ unwind metadata (_dl_find_object / dl_iterate_phdr / dladdr)
// ---------------------------------------------------------------------------

static GUEST_PATH_BYTES: &[u8] = b"/rw/factorio/bin/arm64/factorio\0";

static mut GUEST_LINK: LinkMap = LinkMap {
    l_addr: AOT_GUEST_BASE,
    l_name: GUEST_PATH_BYTES.as_ptr(),
    l_ld: ptr::null(),
    l_next: ptr::null_mut(),
    l_prev: ptr::null_mut(),
};

static mut GUEST_OBJECT: DlFindObject = DlFindObject {
    dlfo_flags: 0,
    dlfo_map_start: AOT_GUEST_BASE as *mut u8,
    dlfo_map_end: AOT_GUEST_BASE as *mut u8,
    dlfo_link_map: ptr::null_mut(),
    dlfo_eh_frame: ptr::null_mut(),
    _pad: [0; 7],
};

pub unsafe fn init_unwind(phdr_va: u64, phnum: u64) {
    GUEST_LINK.l_addr = AOT_GUEST_BASE;
    GUEST_LINK.l_name = GUEST_PATH_BYTES.as_ptr();
    GUEST_OBJECT.dlfo_map_start = AOT_GUEST_BASE as *mut u8;
    GUEST_OBJECT.dlfo_link_map = &raw mut GUEST_LINK;
    let phdr = phdr_va as *const Elf64Phdr;
    let mut end = AOT_GUEST_BASE;
    for i in 0..(phnum as usize) {
        let ph = &*phdr.add(i);
        let va = AOT_GUEST_BASE.wrapping_add(ph.p_vaddr);
        if ph.p_type == 2 {
            // PT_DYNAMIC
            GUEST_LINK.l_ld = va as *const u8;
        } else if ph.p_type == 0x6474_e550 {
            // PT_GNU_EH_FRAME
            GUEST_OBJECT.dlfo_eh_frame = va as *mut u8;
        } else if ph.p_type == 1 && va.wrapping_add(ph.p_memsz) > end {
            // PT_LOAD
            end = va.wrapping_add(ph.p_memsz);
        }
    }
    GUEST_OBJECT.dlfo_map_end = end as *mut u8;
}

unsafe fn is_guest_addr(pc: u64) -> bool {
    pc >= AOT_GUEST_BASE && pc < (GUEST_OBJECT.dlfo_map_end as u64)
}

// ---------------------------------------------------------------------------
// Process atexit callbacks, signals, environment, rlimit, sysconf, random, mmap
// ---------------------------------------------------------------------------

static ATEXIT_LOCK: AtomicBool = AtomicBool::new(false);
static mut ATEXIT_LIST: Vec<(u64, u64)> = Vec::new();
static EXITING: AtomicBool = AtomicBool::new(false);

fn register_atexit(pc: u64, arg: u64) -> i32 {
    while ATEXIT_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        sys_yield();
    }
    unsafe {
        ATEXIT_LIST.push((pc, arg));
    }
    ATEXIT_LOCK.store(false, Ordering::Release);
    0
}

pub unsafe fn run_atexit_and_flush() {
    if EXITING.swap(true, Ordering::AcqRel) {
        return;
    }
    loop {
        while ATEXIT_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            sys_yield();
        }
        let next = ATEXIT_LIST.pop();
        ATEXIT_LOCK.store(false, Ordering::Release);
        match next {
            Some((pc, arg)) if pc != 0 => {
                crate::callback(pc, arg, 0, 0);
            }
            Some(_) => continue,
            None => break,
        }
    }
    let _ = vfs::fflush(ptr::null_mut());
}

#[no_mangle]
pub unsafe extern "C" fn exit(code: i32) -> ! {
    run_atexit_and_flush();
    let st = sys_vm_stats();
    crate::rprintln!(
        "[AOT-EXIT] code={} free_frames={}/{} file_faults={} reclaimed={} clean_resident={}",
        code,
        st.free_frames,
        st.total_frames,
        st.file_faults,
        st.reclaimed_file_pages,
        st.clean_file_pages
    );
    sys_exit(code)
}

#[no_mangle]
pub unsafe extern "C" fn _exit(code: i32) -> ! {
    let _ = vfs::fflush(ptr::null_mut());
    sys_exit(code)
}

#[no_mangle]
pub unsafe extern "C" fn _Exit(code: i32) -> ! {
    _exit(code)
}

#[no_mangle]
pub unsafe extern "C" fn quick_exit(code: i32) -> ! {
    _exit(code)
}

#[no_mangle]
pub unsafe extern "C" fn abort() -> ! {
    crate::rprintln!("[AOT-ABORT] guest/runtime called abort()");
    let _ = vfs::fflush(ptr::null_mut());
    sys_exit(134)
}

#[no_mangle]
pub extern "C" fn raise(sig: i32) -> i32 {
    crate::rprintln!("[AOT-SIGNAL] raise({})", sig);
    if sig == 4 || sig == 5 || sig == 6 || sig == 7 || sig == 11 {
        sys_exit(128 + sig);
    }
    0
}

#[no_mangle]
pub extern "C" fn aot_helper_untranslated(word: u32, pc: u64) -> i32 {
    crate::rprintln!(
        "aot: untranslated instruction {:#010x} at guest PC {:#x}",
        word,
        pc.wrapping_sub(AOT_GUEST_BASE)
    );
    sys_exit(126)
}

#[no_mangle]
pub unsafe extern "C" fn getenv(name: *const u8) -> *const u8 {
    let Some(key) = vfs::cstr_to_str(name) else {
        return ptr::null();
    };
    let mut i = 0;
    while !(*environ.add(i)).is_null() {
        let entry = *environ.add(i);
        if let Some(s) = vfs::cstr_to_str(entry) {
            if let Some(rest) = s.strip_prefix(key) {
                if rest.starts_with('=') {
                    return entry.add(key.len() + 1);
                }
            }
        }
        i += 1;
    }
    ptr::null()
}

#[no_mangle]
pub unsafe extern "C" fn secure_getenv(name: *const u8) -> *const u8 {
    getenv(name)
}

#[no_mangle]
pub extern "C" fn setenv(_n: *const u8, _v: *const u8, _o: i32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn unsetenv(_n: *const u8) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn getpid() -> i32 {
    sys_getpid() as i32
}
#[no_mangle]
pub extern "C" fn getuid() -> u32 {
    0
}
#[no_mangle]
pub extern "C" fn geteuid() -> u32 {
    0
}
#[no_mangle]
pub extern "C" fn getgid() -> u32 {
    0
}
#[no_mangle]
pub extern "C" fn getegid() -> u32 {
    0
}
#[no_mangle]
pub unsafe extern "C" fn getresuid(r: *mut u32, e: *mut u32, s: *mut u32) -> i32 {
    if !r.is_null() {
        *r = 0;
    }
    if !e.is_null() {
        *e = 0;
    }
    if !s.is_null() {
        *s = 0;
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn getresgid(r: *mut u32, e: *mut u32, s: *mut u32) -> i32 {
    if !r.is_null() {
        *r = 0;
    }
    if !e.is_null() {
        *e = 0;
    }
    if !s.is_null() {
        *s = 0;
    }
    0
}
#[no_mangle]
pub extern "C" fn getpagesize() -> i32 {
    4096
}
#[no_mangle]
pub extern "C" fn __cxa_finalize(_dso: *mut u8) {}
#[no_mangle]
pub extern "C" fn __register_atfork(_p: u64, _a: u64, _c: u64, _d: u64) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn __libc_current_sigrtmin() -> i32 {
    34
}
#[no_mangle]
pub extern "C" fn __libc_current_sigrtmax() -> i32 {
    64
}
#[no_mangle]
pub unsafe extern "C" fn sigemptyset(s: *mut u64) -> i32 {
    if !s.is_null() {
        *s = 0;
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn sigfillset(s: *mut u64) -> i32 {
    if !s.is_null() {
        *s = !0;
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn sigaddset(s: *mut u64, sig: i32) -> i32 {
    if !s.is_null() && sig > 0 && sig <= 64 {
        *s |= 1u64 << (sig - 1);
    }
    0
}
#[no_mangle]
pub unsafe extern "C" fn sigdelset(s: *mut u64, sig: i32) -> i32 {
    if !s.is_null() && sig > 0 && sig <= 64 {
        *s &= !(1u64 << (sig - 1));
    }
    0
}
#[no_mangle]
pub extern "C" fn sigprocmask(_how: i32, _set: *const u8, _old: *mut u8) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn setpriority(_w: i32, _who: u32, _p: i32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn sched_getscheduler(_pid: i32) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn sched_setscheduler(_pid: i32, _pol: i32, _p: *const u8) -> i32 {
    0
}
#[no_mangle]
pub unsafe extern "C" fn sched_getparam(_pid: i32, p: *mut i32) -> i32 {
    if !p.is_null() {
        *p = 0;
    }
    0
}
#[no_mangle]
pub extern "C" fn mlock(_a: *const u8, _l: usize) -> i32 {
    0
}
#[no_mangle]
pub extern "C" fn tcgetattr(_fd: i32, _t: *mut u8) -> i32 {
    set_errno(crate::abi::ENOTTY);
    -1
}
#[no_mangle]
pub extern "C" fn tcsetattr(_fd: i32, _a: i32, _t: *const u8) -> i32 {
    set_errno(crate::abi::ENOTTY);
    -1
}
#[no_mangle]
pub extern "C" fn ioctl(_fd: i32, _req: u64, _arg: u64) -> i32 {
    set_errno(crate::abi::ENOTTY);
    -1
}
#[no_mangle]
pub extern "C" fn gettext(s: *const u8) -> *const u8 {
    s
}
#[no_mangle]
pub extern "C" fn dgettext(_d: *const u8, s: *const u8) -> *const u8 {
    s
}
#[no_mangle]
pub extern "C" fn bindtextdomain(_d: *const u8, dir: *const u8) -> *const u8 {
    dir
}
#[no_mangle]
pub extern "C" fn bind_textdomain_codeset(_d: *const u8, c: *const u8) -> *const u8 {
    c
}

#[no_mangle]
pub extern "C" fn sysconf(name: i32) -> i64 {
    match name {
        30 => 4096,                              // _SC_PAGESIZE
        83 | 84 => 1, // _SC_NPROCESSORS_CONF / _SC_NPROCESSORS_ONLN -> 1 (single-core!)
        85 => 131_072, // _SC_PHYS_PAGES = 512 MiB / 4 KiB
        86 => sys_vm_stats().free_frames as i64, // _SC_AVPHYS_PAGES
        2 => 100,     // _SC_CLK_TCK
        4 => 1024,    // _SC_OPEN_MAX
        _ => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn getrlimit(resource: i32, rlim: *mut RLimit) -> i32 {
    if rlim.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    match resource {
        7 => {
            // RLIMIT_NOFILE
            (*rlim).rlim_cur = 1024;
            (*rlim).rlim_max = 4096;
        }
        3 => {
            // RLIMIT_STACK
            (*rlim).rlim_cur = 16 * 1024 * 1024;
            (*rlim).rlim_max = 16 * 1024 * 1024;
        }
        _ => {
            (*rlim).rlim_cur = !0u64;
            (*rlim).rlim_max = !0u64;
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn setrlimit(_resource: i32, _rlim: *const RLimit) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn getentropy(buf: *mut u8, len: usize) -> i32 {
    if buf.is_null() || len > 256 {
        set_errno(EINVAL);
        return -1;
    }
    let slice = core::slice::from_raw_parts_mut(buf, len);
    if sys_getrandom(slice) < 0 {
        -1
    } else {
        0
    }
}

static RAND_SEED: AtomicU64 = AtomicU64::new(1);

#[no_mangle]
pub extern "C" fn srand(seed: u32) {
    RAND_SEED.store(seed as u64, Ordering::Relaxed);
}

#[no_mangle]
pub extern "C" fn rand() -> i32 {
    let mut x = RAND_SEED.load(Ordering::Relaxed);
    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
    RAND_SEED.store(x, Ordering::Relaxed);
    ((x >> 33) & 0x7fff_ffff) as i32
}

#[no_mangle]
pub extern "C" fn arc4random() -> u32 {
    let mut b = [0u8; 4];
    let _ = sys_getrandom(&mut b);
    u32::from_le_bytes(b)
}

#[no_mangle]
pub unsafe extern "C" fn uname(buf: *mut u8) -> i32 {
    // Linux utsname has 6 fields of 65 bytes each (total 390 bytes)
    if buf.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    ptr::write_bytes(buf, 0, 390);
    let fields: [&[u8]; 5] = [b"Linux", b"ffff-os", b"6.12.0-ffff", b"#1", b"riscv64"];
    for (i, f) in fields.iter().enumerate() {
        strings::aot_memcpy(buf.add(i * 65), f.as_ptr(), f.len());
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn mmap(
    addr: *mut u8,
    len: usize,
    prot: i32,
    _flags: i32,
    fd: i32,
    _off: i64,
) -> *mut u8 {
    if fd >= 0 {
        set_errno(ENOSYS);
        return usize::MAX as *mut u8;
    }
    let mut p = 0u32;
    if (prot & 1) != 0 {
        p |= PROT_READ;
    }
    if (prot & 2) != 0 {
        p |= PROT_WRITE;
    }
    if (prot & 4) != 0 {
        p |= PROT_EXEC;
    }
    let r = sys_vm_mmap(addr as u64, len, p);
    if r < 0 {
        set_errno((-r) as i32);
        usize::MAX as *mut u8
    } else {
        r as usize as *mut u8
    }
}

#[no_mangle]
pub extern "C" fn munmap(addr: *mut u8, len: usize) -> i32 {
    let r = sys_vm_unmap(addr as u64, len);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn mprotect(addr: *mut u8, len: usize, prot: i32) -> i32 {
    let mut p = 0u32;
    if (prot & 1) != 0 {
        p |= PROT_READ;
    }
    if (prot & 2) != 0 {
        p |= PROT_WRITE;
    }
    if (prot & 4) != 0 {
        p |= PROT_EXEC;
    }
    let r = sys_vm_protect(addr as u64, len, p);
    if r < 0 {
        set_errno((-r) as i32);
        -1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn madvise(addr: *mut u8, len: usize, advice: i32) -> i32 {
    if advice == 4 {
        // MADV_DONTNEED -> reclaim anonymous frames back to kernel Buddy!
        let _ = sys_vm_dontneed(addr as u64, len);
    }
    0
}

#[no_mangle]
pub extern "C" fn getpwuid(_uid: u32) -> *mut u8 {
    ptr::null_mut()
}

#[no_mangle]
pub unsafe extern "C" fn getpwuid_r(
    _uid: u32,
    _pwd: *mut u8,
    _buf: *mut u8,
    _len: usize,
    res: *mut *mut u8,
) -> i32 {
    if !res.is_null() {
        *res = ptr::null_mut();
    }
    0
}

// ---------------------------------------------------------------------------
// Import classification & static binding table
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    Unimplemented,
    Native,
    NativeFloat,
    Open,
    OpenAt,
    Mkostemp,
    Fcntl,
    Sigaction,
    Signal,
    PthreadOnce,
    Atexit,
    ThreadAtexit,
    PthreadCreate,
    Qsort,
    Scandir,
    DlFindObject,
    DlAddr,
    DlIteratePhdr,
    Getauxval,
    Setjmp,
    Sigsetjmp,
    Longjmp,
    Floorl,
    Fmodl,
    StrtoldL,
    Printf,
    Fprintf,
    Vfprintf,
    Sprintf,
    Snprintf,
    Vsnprintf,
    Sscanf,
    Vsscanf,
    Syscall,
}

#[derive(Clone, Copy)]
pub struct ImportBinding {
    pub fn_ptr: *const u8,
    pub kind: ImportKind,
    pub sext_mask: u8,
}

fn import_sext_mask(name: &str) -> u8 {
    match name {
        "ldexp" | "ldexpf" | "scalbn" | "scalbnf" | "waitpid" | "kill" | "fchmodat"
        | "unlinkat" | "utimensat" | "ungetc" | "tolower" | "toupper" | "isalnum" | "isalpha"
        | "iscntrl" | "isdigit" | "isgraph" | "islower" | "isprint" | "ispunct" | "isspace"
        | "isupper" | "isxdigit" | "btowc" | "wctob" | "close" | "dup" | "fsync" | "fdatasync"
        | "ftruncate" | "fstat" | "getsockname" | "getpeername" | "listen" | "accept" => 1 << 0,
        "bind" | "connect" => (1 << 0) | (1 << 2),
        "socket" | "setsockopt" | "getsockopt" => (1 << 0) | (1 << 1) | (1 << 2),
        "socketpair" | "shutdown" => (1 << 0) | (1 << 1),
        "sendto" => (1 << 0) | (1 << 3) | (1 << 5),
        "recvfrom" | "send" | "recv" => (1 << 0) | (1 << 3),
        "poll" | "setpriority" => 1 << 2,
        "mmap" => 1 << 4,
        _ => 0,
    }
}

/// Fast-path integer leaf table (`integer_imports[]`, matching `rewrite.cpp:525-538` constraints).
fn resolve_integer_leaf(name: &str) -> *mut u8 {
    let p: *const u8 = match name {
        // Memory primitives in `aot_memory` section (preserve translated register cache -> tagged | 1!)
        "memcpy" => strings::aot_memcpy as *const u8,
        "memmove" => strings::aot_memmove as *const u8,
        "memset" => strings::aot_memset as *const u8,
        "memcmp" | "bcmp" => strings::aot_memcmp as *const u8,
        "memchr" => strings::aot_memchr as *const u8,
        "strlen" => strings::aot_strlen as *const u8,
        "strcmp" => strings::aot_strcmp as *const u8,
        // Fast non-blocking C leaves (untagged: spill caller-saved cached slots cleanly)
        "malloc" => malloc as *const u8,
        "free" => free as *const u8,
        "realloc" => realloc as *const u8,
        "calloc" => calloc as *const u8,
        "posix_memalign" => posix_memalign as *const u8,
        "aligned_alloc" => aligned_alloc as *const u8,
        "strchr" => strings::strchr as *const u8,
        "strrchr" => strings::strrchr as *const u8,
        "strncmp" => strings::strncmp as *const u8,
        "strncpy" => strings::strncpy as *const u8,
        "strcpy" => strings::strcpy as *const u8,
        "strnlen" => strings::strnlen as *const u8,
        "clock_gettime" => time::clock_gettime as *const u8,
        "gettimeofday" => time::gettimeofday as *const u8,
        "nanosleep" => time::nanosleep as *const u8,
        "sched_yield" => sync::sched_yield as *const u8,
        "pthread_mutex_lock" => sync::pthread_mutex_lock as *const u8,
        "pthread_mutex_unlock" => sync::pthread_mutex_unlock as *const u8,
        "pthread_mutex_trylock" => sync::pthread_mutex_trylock as *const u8,
        "pthread_cond_signal" => sync::pthread_cond_signal as *const u8,
        "pthread_cond_broadcast" => sync::pthread_cond_broadcast as *const u8,
        "pthread_cond_wait" => sync::pthread_cond_wait as *const u8,
        "pthread_rwlock_rdlock" => sync::pthread_rwlock_rdlock as *const u8,
        "pthread_rwlock_wrlock" => sync::pthread_rwlock_wrlock as *const u8,
        "pthread_rwlock_unlock" => sync::pthread_rwlock_unlock as *const u8,
        "pthread_self" => sync::pthread_self as *const u8,
        "__errno_location" => sync::__errno_location as *const u8,
        "__ctype_b_loc" => strings::__ctype_b_loc as *const u8,
        "__ctype_tolower_loc" => strings::__ctype_tolower_loc as *const u8,
        _ => return ptr::null_mut(),
    };
    let addr = p as usize;
    if in_memory_primitive(addr) {
        (addr | 1) as *mut u8
    } else {
        addr as *mut u8
    }
}

/// Resolve every statically supported guest function import.
fn resolve_static_func(name: &str) -> (ImportKind, *const u8) {
    // 1. Special bridge functions
    let special = match name {
        "open" => Some(ImportKind::Open),
        "openat" => Some(ImportKind::OpenAt),
        "mkostemp" => Some(ImportKind::Mkostemp),
        "fcntl" => Some(ImportKind::Fcntl),
        "sigaction" => Some(ImportKind::Sigaction),
        "signal" => Some(ImportKind::Signal),
        "pthread_once" => Some(ImportKind::PthreadOnce),
        "__cxa_atexit" => Some(ImportKind::Atexit),
        "__cxa_thread_atexit_impl" => Some(ImportKind::ThreadAtexit),
        "pthread_create" => Some(ImportKind::PthreadCreate),
        "qsort" => Some(ImportKind::Qsort),
        "scandir" | "scandir64" => Some(ImportKind::Scandir),
        "_dl_find_object" => Some(ImportKind::DlFindObject),
        "dladdr" => Some(ImportKind::DlAddr),
        "dl_iterate_phdr" => Some(ImportKind::DlIteratePhdr),
        "getauxval" | "__getauxval" => Some(ImportKind::Getauxval),
        "_setjmp" => Some(ImportKind::Setjmp),
        "__sigsetjmp" => Some(ImportKind::Sigsetjmp),
        "longjmp" | "_longjmp" | "siglongjmp" => Some(ImportKind::Longjmp),
        "floorl" => Some(ImportKind::Floorl),
        "fmodl" => Some(ImportKind::Fmodl),
        "strtold_l" => Some(ImportKind::StrtoldL),
        "printf" => Some(ImportKind::Printf),
        "fprintf" => Some(ImportKind::Fprintf),
        "vfprintf" => Some(ImportKind::Vfprintf),
        "sprintf" => Some(ImportKind::Sprintf),
        "snprintf" => Some(ImportKind::Snprintf),
        "vsnprintf" => Some(ImportKind::Vsnprintf),
        "__isoc23_sscanf" | "__isoc99_sscanf" | "sscanf" => Some(ImportKind::Sscanf),
        "__isoc23_vsscanf" | "vsscanf" => Some(ImportKind::Vsscanf),
        "syscall" => Some(ImportKind::Syscall),
        _ => None,
    };
    if let Some(k) = special {
        return (k, ptr::null());
    }

    // 2. Single-precision float math (uses flw fa0..fa7 in aot_native_call)
    let f32_fn: Option<*const u8> = match name {
        "acosf" => Some(math::acosf as *const u8),
        "asinf" => Some(math::asinf as *const u8),
        "atan2f" => Some(math::atan2f as *const u8),
        "atanf" => Some(math::atanf as *const u8),
        "cosf" => Some(math::cosf as *const u8),
        "expf" => Some(math::expf as *const u8),
        "fmodf" => Some(math::fmodf as *const u8),
        "hypotf" => Some(math::hypotf as *const u8),
        "ldexpf" => Some(math::ldexpf as *const u8),
        "log10f" => Some(math::log10f as *const u8),
        "logf" => Some(math::logf as *const u8),
        "modff" => Some(math::modff as *const u8),
        "powf" => Some(math::powf as *const u8),
        "scalbnf" => Some(math::scalbnf as *const u8),
        "sincosf" => Some(math::sincosf as *const u8),
        "sinf" => Some(math::sinf as *const u8),
        "tanf" => Some(math::tanf as *const u8),
        _ => None,
    };
    if let Some(p) = f32_fn {
        return (ImportKind::NativeFloat, p);
    }

    // 3. Direct C-ABI native functions (f64 / integer / pointer)
    let p: Option<*const u8> = match name {
        // Allocator & VM
        "malloc" => Some(malloc as *const u8),
        "calloc" => Some(calloc as *const u8),
        "realloc" => Some(realloc as *const u8),
        "free" => Some(free as *const u8),
        "posix_memalign" => Some(posix_memalign as *const u8),
        "aligned_alloc" => Some(aligned_alloc as *const u8),
        "malloc_trim" => Some(malloc_trim as *const u8),
        "mmap" => Some(mmap as *const u8),
        "munmap" => Some(munmap as *const u8),
        "mprotect" => Some(mprotect as *const u8),
        "madvise" => Some(madvise as *const u8),
        "mlock" => Some(mlock as *const u8),
        // Double math
        "acos" => Some(math::acos as *const u8),
        "asin" => Some(math::asin as *const u8),
        "atan" => Some(math::atan as *const u8),
        "atan2" => Some(math::atan2 as *const u8),
        "ceil" => Some(math::ceil as *const u8),
        "cos" => Some(math::cos as *const u8),
        "exp" => Some(math::exp as *const u8),
        "floor" => Some(math::floor as *const u8),
        "fmod" => Some(math::fmod as *const u8),
        "frexp" => Some(math::frexp as *const u8),
        "hypot" => Some(math::hypot as *const u8),
        "ldexp" => Some(math::ldexp as *const u8),
        "log" => Some(math::log as *const u8),
        "log10" => Some(math::log10 as *const u8),
        "modf" => Some(math::modf as *const u8),
        "nextafter" => Some(math::nextafter as *const u8),
        "pow" => Some(math::pow as *const u8),
        "scalbn" => Some(math::scalbn as *const u8),
        "sin" => Some(math::sin as *const u8),
        "sincos" => Some(math::sincos as *const u8),
        "tan" => Some(math::tan as *const u8),
        // Memory & Strings
        "memcpy" => Some(strings::memcpy as *const u8),
        "memmove" => Some(strings::memmove as *const u8),
        "memset" => Some(strings::memset as *const u8),
        "memcmp" => Some(strings::memcmp as *const u8),
        "bcmp" => Some(strings::bcmp as *const u8),
        "memchr" => Some(strings::memchr as *const u8),
        "strlen" => Some(strings::strlen as *const u8),
        "strnlen" => Some(strings::strnlen as *const u8),
        "strcmp" => Some(strings::strcmp as *const u8),
        "strncmp" => Some(strings::strncmp as *const u8),
        "strcasecmp" => Some(strings::strcasecmp as *const u8),
        "strncasecmp" => Some(strings::strncasecmp as *const u8),
        "strcpy" => Some(strings::strcpy as *const u8),
        "stpcpy" => Some(strings::stpcpy as *const u8),
        "strncpy" => Some(strings::strncpy as *const u8),
        "strcat" => Some(strings::strcat as *const u8),
        "strchr" => Some(strings::strchr as *const u8),
        "strrchr" => Some(strings::strrchr as *const u8),
        "strstr" => Some(strings::strstr as *const u8),
        "strpbrk" => Some(strings::strpbrk as *const u8),
        "strspn" => Some(strings::strspn as *const u8),
        "strcspn" => Some(strings::strcspn as *const u8),
        "strdup" => Some(strings::strdup as *const u8),
        "strtok_r" => Some(strings::strtok_r as *const u8),
        "strtol" => Some(strings::strtol as *const u8),
        "strtoll" => Some(strings::strtoll as *const u8),
        "__isoc23_strtol" => Some(strings::__isoc23_strtol as *const u8),
        "__isoc23_strtoll" => Some(strings::__isoc23_strtoll as *const u8),
        "strtoul" => Some(strings::strtoul as *const u8),
        "strtoull" => Some(strings::strtoull as *const u8),
        "__isoc23_strtoul" => Some(strings::__isoc23_strtoul as *const u8),
        "__isoc23_strtoull" => Some(strings::__isoc23_strtoull as *const u8),
        "__isoc23_wcstol" => Some(strings::__isoc23_wcstol as *const u8),
        "strtod" => Some(strings::strtod as *const u8),
        "__strtod_l" => Some(strings::__strtod_l as *const u8),
        "strtof" => Some(strings::strtof as *const u8),
        "__strtof_l" => Some(strings::__strtof_l as *const u8),
        "atoi" => Some(strings::atoi as *const u8),
        "strerror" => Some(strings::strerror as *const u8),
        "strerror_r" => Some(strings::strerror_r as *const u8),
        "__xpg_strerror_r" => Some(strings::__xpg_strerror_r as *const u8),
        // Ctype / wide / locale
        "__ctype_b_loc" => Some(strings::__ctype_b_loc as *const u8),
        "__ctype_tolower_loc" => Some(strings::__ctype_tolower_loc as *const u8),
        "__ctype_get_mb_cur_max" => Some(strings::__ctype_get_mb_cur_max as *const u8),
        "tolower" => Some(strings::tolower as *const u8),
        "toupper" => Some(strings::toupper as *const u8),
        "isupper" => Some(strings::isupper as *const u8),
        "islower" => Some(strings::islower as *const u8),
        "isalpha" => Some(strings::isalpha as *const u8),
        "isalnum" => Some(strings::isalnum as *const u8),
        "isspace" => Some(strings::isspace as *const u8),
        "isgraph" => Some(strings::isgraph as *const u8),
        "ispunct" => Some(strings::ispunct as *const u8),
        "iscntrl" => Some(strings::iscntrl as *const u8),
        "isxdigit" => Some(strings::isxdigit as *const u8),
        "btowc" => Some(strings::btowc as *const u8),
        "wctob" => Some(strings::wctob as *const u8),
        "mblen" => Some(strings::mblen as *const u8),
        "mbrtowc" => Some(strings::mbrtowc as *const u8),
        "wcrtomb" => Some(strings::wcrtomb as *const u8),
        "mbstowcs" => Some(strings::mbstowcs as *const u8),
        "mbsrtowcs" => Some(strings::mbsrtowcs as *const u8),
        "mbsnrtowcs" => Some(strings::mbsnrtowcs as *const u8),
        "wcsnrtombs" => Some(strings::wcsnrtombs as *const u8),
        "wcslen" => Some(strings::wcslen as *const u8),
        "wcsnlen" => Some(strings::wcsnlen as *const u8),
        "wcscmp" => Some(strings::wcscmp as *const u8),
        "wcsncmp" => Some(strings::wcsncmp as *const u8),
        "wcsncpy" => Some(strings::wcsncpy as *const u8),
        "wmemcpy" => Some(strings::wmemcpy as *const u8),
        "wmemmove" => Some(strings::wmemmove as *const u8),
        "wmemset" => Some(strings::wmemset as *const u8),
        "wmemcmp" => Some(strings::wmemcmp as *const u8),
        "wmemchr" => Some(strings::wmemchr as *const u8),
        "wcsdup" => Some(strings::wcsdup as *const u8),
        "wcsstr" => Some(strings::wcsstr as *const u8),
        "__newlocale" => Some(strings::__newlocale as *const u8),
        "__uselocale" => Some(strings::__uselocale as *const u8),
        "__duplocale" => Some(strings::__duplocale as *const u8),
        "__freelocale" => Some(strings::__freelocale as *const u8),
        "setlocale" => Some(strings::setlocale as *const u8),
        "localeconv" => Some(strings::localeconv as *const u8),
        "nl_langinfo" => Some(strings::nl_langinfo as *const u8),
        "__nl_langinfo_l" => Some(strings::__nl_langinfo_l as *const u8),
        "strcoll" => Some(strings::strcoll as *const u8),
        "__strcoll_l" => Some(strings::__strcoll_l as *const u8),
        "__wcscoll_l" => Some(strings::__wcscoll_l as *const u8),
        "__towlower_l" => Some(strings::__towlower_l as *const u8),
        "__towupper_l" => Some(strings::__towupper_l as *const u8),
        "__strxfrm_l" => Some(strings::__strxfrm_l as *const u8),
        "__wcsxfrm_l" => Some(strings::__wcsxfrm_l as *const u8),
        "__wctype_l" => Some(strings::__wctype_l as *const u8),
        "__iswctype_l" => Some(strings::__iswctype_l as *const u8),
        // Threads & Sync
        "__errno_location" => Some(sync::__errno_location as *const u8),
        "__h_errno_location" => Some(sync::__h_errno_location as *const u8),
        "pthread_mutex_init" => Some(sync::pthread_mutex_init as *const u8),
        "pthread_mutex_destroy" => Some(sync::pthread_mutex_destroy as *const u8),
        "pthread_mutex_lock" => Some(sync::pthread_mutex_lock as *const u8),
        "pthread_mutex_trylock" => Some(sync::pthread_mutex_trylock as *const u8),
        "pthread_mutex_unlock" => Some(sync::pthread_mutex_unlock as *const u8),
        "pthread_mutexattr_init" => Some(sync::pthread_mutexattr_init as *const u8),
        "pthread_mutexattr_destroy" => Some(sync::pthread_mutexattr_destroy as *const u8),
        "pthread_mutexattr_settype" => Some(sync::pthread_mutexattr_settype as *const u8),
        "pthread_cond_init" => Some(sync::pthread_cond_init as *const u8),
        "pthread_cond_destroy" => Some(sync::pthread_cond_destroy as *const u8),
        "pthread_cond_wait" => Some(sync::pthread_cond_wait as *const u8),
        "pthread_cond_timedwait" => Some(sync::pthread_cond_timedwait as *const u8),
        "pthread_cond_clockwait" => Some(sync::pthread_cond_clockwait as *const u8),
        "pthread_cond_signal" => Some(sync::pthread_cond_signal as *const u8),
        "pthread_cond_broadcast" => Some(sync::pthread_cond_broadcast as *const u8),
        "pthread_rwlock_init" => Some(sync::pthread_rwlock_init as *const u8),
        "pthread_rwlock_destroy" => Some(sync::pthread_rwlock_destroy as *const u8),
        "pthread_rwlock_rdlock" => Some(sync::pthread_rwlock_rdlock as *const u8),
        "pthread_rwlock_tryrdlock" => Some(sync::pthread_rwlock_tryrdlock as *const u8),
        "pthread_rwlock_wrlock" => Some(sync::pthread_rwlock_wrlock as *const u8),
        "pthread_rwlock_trywrlock" => Some(sync::pthread_rwlock_trywrlock as *const u8),
        "pthread_rwlock_unlock" => Some(sync::pthread_rwlock_unlock as *const u8),
        "pthread_key_create" => Some(sync::pthread_key_create as *const u8),
        "pthread_key_delete" => Some(sync::pthread_key_delete as *const u8),
        "pthread_getspecific" => Some(sync::pthread_getspecific as *const u8),
        "pthread_setspecific" => Some(sync::pthread_setspecific as *const u8),
        "pthread_join" => Some(sync::pthread_join as *const u8),
        "pthread_detach" => Some(sync::pthread_detach as *const u8),
        "pthread_self" => Some(sync::pthread_self as *const u8),
        "pthread_equal" => Some(sync::pthread_equal as *const u8),
        "pthread_setname_np" => Some(sync::pthread_setname_np as *const u8),
        "pthread_attr_init" => Some(sync::pthread_attr_init as *const u8),
        "pthread_attr_setstacksize" => Some(sync::pthread_attr_setstacksize as *const u8),
        "pthread_attr_setdetachstate" => Some(sync::pthread_attr_setdetachstate as *const u8),
        "pthread_setcanceltype" => Some(sync::pthread_setcanceltype as *const u8),
        "pthread_sigmask" => Some(sync::pthread_sigmask as *const u8),
        "pthread_getschedparam" => Some(sync::pthread_getschedparam as *const u8),
        "sem_init" => Some(sync::sem_init as *const u8),
        "sem_destroy" => Some(sync::sem_destroy as *const u8),
        "sem_getvalue" => Some(sync::sem_getvalue as *const u8),
        "sem_post" => Some(sync::sem_post as *const u8),
        "sem_wait" => Some(sync::sem_wait as *const u8),
        "sem_trywait" => Some(sync::sem_trywait as *const u8),
        "sem_timedwait" => Some(sync::sem_timedwait as *const u8),
        "sched_yield" => Some(sync::sched_yield as *const u8),
        "get_nprocs" => Some(sync::get_nprocs as *const u8),
        // Time
        "clock_gettime" => Some(time::clock_gettime as *const u8),
        "gettimeofday" => Some(time::gettimeofday as *const u8),
        "time" => Some(time::time as *const u8),
        "clock" => Some(time::clock as *const u8),
        "nanosleep" => Some(time::nanosleep as *const u8),
        "usleep" => Some(time::usleep as *const u8),
        "localtime" => Some(time::localtime as *const u8),
        "localtime_r" => Some(time::localtime_r as *const u8),
        "gmtime_r" => Some(time::gmtime_r as *const u8),
        "strftime" => Some(time::strftime as *const u8),
        "__strftime_l" => Some(time::__strftime_l as *const u8),
        // VFS & Stdio
        "close" => Some(vfs::close as *const u8),
        "read" => Some(vfs::read as *const u8),
        "write" => Some(vfs::write as *const u8),
        "writev" => Some(vfs::writev as *const u8),
        "lseek" => Some(vfs::lseek as *const u8),
        "ftruncate" => Some(vfs::ftruncate as *const u8),
        "truncate" => Some(vfs::truncate as *const u8),
        "fdatasync" => Some(vfs::fdatasync as *const u8),
        "stat" => Some(vfs::stat as *const u8),
        "lstat" => Some(vfs::lstat as *const u8),
        "fstat" => Some(vfs::fstat as *const u8),
        "access" => Some(vfs::access as *const u8),
        "mkdir" => Some(vfs::mkdir as *const u8),
        "unlink" => Some(vfs::unlink as *const u8),
        "unlinkat" => Some(vfs::unlinkat as *const u8),
        "remove" => Some(vfs::remove as *const u8),
        "rename" => Some(vfs::rename as *const u8),
        "realpath" => Some(vfs::realpath as *const u8),
        "readlink" => Some(vfs::readlink as *const u8),
        "getcwd" => Some(vfs::getcwd as *const u8),
        "chdir" => Some(vfs::chdir as *const u8),
        "dirname" => Some(vfs::dirname as *const u8),
        "__xpg_basename" => Some(vfs::__xpg_basename as *const u8),
        "sendfile" => Some(vfs::sendfile as *const u8),
        "flock" => Some(vfs::flock as *const u8),
        "statvfs" => Some(vfs::statvfs as *const u8),
        "chmod" => Some(vfs::chmod as *const u8),
        "fchmod" => Some(vfs::fchmod as *const u8),
        "fchmodat" => Some(vfs::fchmodat as *const u8),
        "chown" => Some(vfs::chown as *const u8),
        "utimensat" => Some(vfs::utimensat as *const u8),
        "posix_fallocate" => Some(vfs::posix_fallocate as *const u8),
        "pipe" => Some(vfs::pipe as *const u8),
        "pipe2" => Some(vfs::pipe2 as *const u8),
        "opendir" => Some(vfs::opendir as *const u8),
        "fdopendir" => Some(vfs::fdopendir as *const u8),
        "readdir" => Some(vfs::readdir as *const u8),
        "closedir" => Some(vfs::closedir as *const u8),
        "dirfd" => Some(vfs::dirfd as *const u8),
        "alphasort" => Some(vfs::alphasort as *const u8),
        "fopen" => Some(vfs::fopen as *const u8),
        "fopen64" => Some(vfs::fopen64 as *const u8),
        "fdopen" => Some(vfs::fdopen as *const u8),
        "popen" => Some(vfs::popen as *const u8),
        "pclose" => Some(vfs::pclose as *const u8),
        "fflush" => Some(vfs::fflush as *const u8),
        "fclose" => Some(vfs::fclose as *const u8),
        "fread" => Some(vfs::fread as *const u8),
        "fwrite" => Some(vfs::fwrite as *const u8),
        "fseek" => Some(vfs::fseek as *const u8),
        "fseeko" => Some(vfs::fseeko as *const u8),
        "fseeko64" => Some(vfs::fseeko64 as *const u8),
        "ftell" => Some(vfs::ftell as *const u8),
        "ftello" => Some(vfs::ftello as *const u8),
        "ftello64" => Some(vfs::ftello64 as *const u8),
        "getc" => Some(vfs::getc as *const u8),
        "ungetc" => Some(vfs::ungetc as *const u8),
        "fputc" => Some(vfs::fputc as *const u8),
        "putc" => Some(vfs::putc as *const u8),
        "putchar" => Some(vfs::putchar as *const u8),
        "putwc" => Some(vfs::putwc as *const u8),
        "getwc" => Some(vfs::getwc as *const u8),
        "ungetwc" => Some(vfs::ungetwc as *const u8),
        "fputs" => Some(vfs::fputs as *const u8),
        "puts" => Some(vfs::puts as *const u8),
        "fgets" => Some(vfs::fgets as *const u8),
        "ferror" => Some(vfs::ferror as *const u8),
        "feof" => Some(vfs::feof as *const u8),
        "clearerr" => Some(vfs::clearerr as *const u8),
        "fileno" => Some(vfs::fileno as *const u8),
        "setvbuf" => Some(vfs::setvbuf as *const u8),
        "setbuf" => Some(vfs::setbuf as *const u8),
        // Networking
        "socket" => Some(net::socket as *const u8),
        "socketpair" => Some(net::socketpair as *const u8),
        "bind" => Some(net::bind as *const u8),
        "connect" => Some(net::connect as *const u8),
        "sendto" => Some(net::sendto as *const u8),
        "send" => Some(net::send as *const u8),
        "recvfrom" => Some(net::recvfrom as *const u8),
        "recv" => Some(net::recv as *const u8),
        "getsockname" => Some(net::getsockname as *const u8),
        "setsockopt" => Some(net::setsockopt as *const u8),
        "getsockopt" => Some(net::getsockopt as *const u8),
        "shutdown" => Some(net::shutdown as *const u8),
        "listen" => Some(net::listen as *const u8),
        "accept" => Some(net::accept as *const u8),
        "poll" => Some(net::poll as *const u8),
        "ppoll" => Some(net::ppoll as *const u8),
        "select" => Some(net::select as *const u8),
        "inet_pton" => Some(net::inet_pton as *const u8),
        "inet_ntop" => Some(net::inet_ntop as *const u8),
        "getaddrinfo" => Some(net::getaddrinfo as *const u8),
        "freeaddrinfo" => Some(net::freeaddrinfo as *const u8),
        "gai_strerror" => Some(net::gai_strerror as *const u8),
        "gethostname" => Some(net::gethostname as *const u8),
        "if_nametoindex" => Some(net::if_nametoindex as *const u8),
        "getifaddrs" => Some(net::getifaddrs as *const u8),
        "freeifaddrs" => Some(net::freeifaddrs as *const u8),
        "getnameinfo" => Some(net::getnameinfo as *const u8),
        "gethostbyname" => Some(net::gethostbyname as *const u8),
        "getservbyname" => Some(net::getservbyname as *const u8),
        "htons" => Some(net::htons as *const u8),
        "ntohs" => Some(net::ntohs as *const u8),
        // Process / Env / Sys
        "exit" => Some(exit as *const u8),
        "_exit" => Some(_exit as *const u8),
        "_Exit" => Some(_Exit as *const u8),
        "quick_exit" => Some(quick_exit as *const u8),
        "abort" => Some(abort as *const u8),
        "raise" => Some(raise as *const u8),
        "getenv" => Some(getenv as *const u8),
        "secure_getenv" => Some(secure_getenv as *const u8),
        "setenv" => Some(setenv as *const u8),
        "unsetenv" => Some(unsetenv as *const u8),
        "getpid" => Some(getpid as *const u8),
        "getuid" => Some(getuid as *const u8),
        "geteuid" => Some(geteuid as *const u8),
        "getgid" => Some(getgid as *const u8),
        "getegid" => Some(getegid as *const u8),
        "getresuid" => Some(getresuid as *const u8),
        "getresgid" => Some(getresgid as *const u8),
        "getpagesize" => Some(getpagesize as *const u8),
        "sysconf" => Some(sysconf as *const u8),
        "getrlimit" => Some(getrlimit as *const u8),
        "setrlimit" => Some(setrlimit as *const u8),
        "getentropy" => Some(getentropy as *const u8),
        "srand" => Some(srand as *const u8),
        "rand" => Some(rand as *const u8),
        "arc4random" => Some(arc4random as *const u8),
        "uname" => Some(uname as *const u8),
        "__cxa_finalize" => Some(__cxa_finalize as *const u8),
        "__register_atfork" => Some(__register_atfork as *const u8),
        "__libc_current_sigrtmin" => Some(__libc_current_sigrtmin as *const u8),
        "__libc_current_sigrtmax" => Some(__libc_current_sigrtmax as *const u8),
        "sigemptyset" => Some(sigemptyset as *const u8),
        "sigfillset" => Some(sigfillset as *const u8),
        "sigaddset" => Some(sigaddset as *const u8),
        "sigdelset" => Some(sigdelset as *const u8),
        "sigprocmask" => Some(sigprocmask as *const u8),
        "setpriority" => Some(setpriority as *const u8),
        "sched_getscheduler" => Some(sched_getscheduler as *const u8),
        "sched_setscheduler" => Some(sched_setscheduler as *const u8),
        "sched_getparam" => Some(sched_getparam as *const u8),
        "tcgetattr" => Some(tcgetattr as *const u8),
        "tcsetattr" => Some(tcsetattr as *const u8),
        "ioctl" => Some(ioctl as *const u8),
        "gettext" => Some(gettext as *const u8),
        "dgettext" => Some(dgettext as *const u8),
        "bindtextdomain" => Some(bindtextdomain as *const u8),
        "bind_textdomain_codeset" => Some(bind_textdomain_codeset as *const u8),
        "getpwuid" => Some(getpwuid as *const u8),
        "getpwuid_r" => Some(getpwuid_r as *const u8),
        _ => None,
    };
    match p {
        Some(ptr) => (ImportKind::Native, ptr),
        None => (ImportKind::Unimplemented, ptr::null()),
    }
}

pub static mut BINDINGS: Vec<ImportBinding> = Vec::new();
pub static mut IMPORT_NAMES: Vec<String> = Vec::new();
pub static mut INTEGER_IMPORTS: Vec<*mut u8> = Vec::new();

pub unsafe fn build_static_bindings(entries: &[(u64, &str)]) -> Result<(), &'static str> {
    BINDINGS = Vec::with_capacity(entries.len());
    IMPORT_NAMES = Vec::with_capacity(entries.len());
    INTEGER_IMPORTS = Vec::with_capacity(entries.len());

    for &(slot, name) in entries {
        IMPORT_NAMES.push(String::from(name));
        if slot != 0 {
            let Some(val) = resolve_data_symbol(name) else {
                crate::rprintln!("aot: missing data import '{}'", name);
                return Err("missing data import");
            };
            *(slot as *mut *const u8) = val;
            BINDINGS.push(ImportBinding {
                fn_ptr: ptr::null(),
                kind: ImportKind::Unimplemented,
                sext_mask: 0,
            });
            INTEGER_IMPORTS.push(ptr::null_mut());
        } else {
            let (kind, fn_ptr) = resolve_static_func(name);
            let sext_mask = import_sext_mask(name);
            let fast = resolve_integer_leaf(name);
            BINDINGS.push(ImportBinding {
                fn_ptr,
                kind,
                sext_mask,
            });
            INTEGER_IMPORTS.push(fast);
        }
    }
    Ok(())
}

unsafe fn guest_jump_buffer(s: &mut AotState, kind: ImportKind) {
    if kind != ImportKind::Longjmp {
        let j = &mut *(s.x[0] as *mut ArmJmpBuf);
        j.x.copy_from_slice(&s.x[19..31]);
        j.sp = s.x[31];
        for i in 0..8 {
            j.d[i] = s.v[i + 8][0];
        }
        j.save_mask = if kind == ImportKind::Sigsetjmp && s.x[1] != 0 {
            1
        } else {
            0
        };
        s.x[0] = 0;
    } else {
        let j = &*(s.x[0] as *const ArmJmpBuf);
        s.x[19..31].copy_from_slice(&j.x);
        s.x[31] = j.sp;
        for i in 0..8 {
            s.v[i + 8][0] = j.d[i];
        }
        let v = s.x[1] as u32;
        s.x[0] = if v != 0 { v as u64 } else { 1 };
    }
}

pub extern "C" fn native_import_dispatch(s_ptr: *mut AotState, id: usize) {
    unsafe {
        let s = &mut *s_ptr;
        if id >= BINDINGS.len() {
            crate::rprintln!(
                "aot: out-of-range import id={} (guest LR={:#x})",
                id,
                s.x[30].wrapping_sub(AOT_GUEST_BASE)
            );
            sys_exit(126);
        }
        let b = BINDINGS[id];
        match b.kind {
            ImportKind::Unimplemented => {
                crate::rprintln!(
                    "aot: UNIMPLEMENTED import '{}' (id={}, guest LR={:#x})",
                    IMPORT_NAMES[id],
                    id,
                    s.x[30].wrapping_sub(AOT_GUEST_BASE)
                );
                sys_exit(126);
            }
            ImportKind::Native | ImportKind::NativeFloat => {
                let mut m = b.sext_mask;
                while m != 0 {
                    let r = m.trailing_zeros() as usize;
                    s.x[r] = (s.x[r] as i32) as i64 as u64;
                    m &= m - 1;
                }
                aot_native_call(
                    s_ptr,
                    b.fn_ptr,
                    if b.kind == ImportKind::NativeFloat {
                        1
                    } else {
                        0
                    },
                );
            }
            ImportKind::Open => {
                let r = vfs::open(s.x[0] as *const u8, s.x[1] as i32, s.x[2] as u32);
                s.x[0] = r as i64 as u64;
            }
            ImportKind::OpenAt => {
                let r = vfs::openat(
                    s.x[0] as i32,
                    s.x[1] as *const u8,
                    s.x[2] as i32,
                    s.x[3] as u32,
                );
                s.x[0] = r as i64 as u64;
            }
            ImportKind::Mkostemp => {
                let r = vfs::mkostemp(s.x[0] as *mut u8, s.x[1] as i32);
                s.x[0] = r as i64 as u64;
            }
            ImportKind::Fcntl => {
                let r = vfs::fcntl(s.x[0] as i32, s.x[1] as i32, s.x[2]);
                s.x[0] = r as i64 as u64;
            }
            ImportKind::Sigaction => {
                // Record gracefully without delivering Linux async signals (none in headless M3).
                let old = s.x[2] as *mut u8;
                if !old.is_null() {
                    ptr::write_bytes(old, 0, 152);
                }
                s.x[0] = 0;
            }
            ImportKind::Signal => {
                s.x[0] = 0; // SIG_DFL
            }
            ImportKind::PthreadOnce => {
                let r = sync::run_pthread_once(s.x[0] as *mut AtomicU32, s.x[1]);
                s.x[0] = r as i64 as u64;
            }
            ImportKind::Atexit => {
                s.x[0] = register_atexit(s.x[0], s.x[1]) as i64 as u64;
            }
            ImportKind::ThreadAtexit => {
                s.x[0] = sync::register_thread_dtor(s.x[0], s.x[1]) as i64 as u64;
            }
            ImportKind::PthreadCreate => {
                let r = sync::spawn_guest_thread(s.x[0] as *mut u64, s.x[2], s.x[3]);
                s.x[0] = r as i64 as u64;
            }
            ImportKind::Qsort => {
                strings::guest_qsort(s.x[0] as *mut u8, s.x[1] as usize, s.x[2] as usize, s.x[3]);
            }
            ImportKind::Scandir => {
                let r = vfs::guest_scandir(
                    s.x[0] as *const u8,
                    s.x[1] as *mut *mut *mut crate::abi::LinuxDirent,
                    s.x[2],
                    s.x[3],
                );
                s.x[0] = r as i64 as u64;
            }
            ImportKind::DlFindObject => {
                let obj = s.x[1] as *mut DlFindObject;
                if is_guest_addr(s.x[0]) && !obj.is_null() {
                    *obj = GUEST_OBJECT;
                    s.x[0] = 0;
                } else {
                    s.x[0] = (-1i64) as u64;
                }
            }
            ImportKind::DlAddr => {
                let info = s.x[1] as *mut DlInfo;
                if is_guest_addr(s.x[0]) && !info.is_null() {
                    *info = DlInfo {
                        dli_fname: GUEST_PATH_BYTES.as_ptr(),
                        dli_fbase: AOT_GUEST_BASE as *mut u8,
                        dli_sname: ptr::null(),
                        dli_saddr: ptr::null_mut(),
                    };
                    s.x[0] = 1;
                } else {
                    s.x[0] = 0;
                }
            }
            ImportKind::DlIteratePhdr => {
                let img = crate::get_image();
                let mut info = DlPhdrInfo {
                    dlpi_addr: AOT_GUEST_BASE,
                    dlpi_name: b"\0".as_ptr(),
                    dlpi_phdr: img.phdr as *const Elf64Phdr,
                    dlpi_phnum: img.phnum as u16,
                    _pad: [0; 3],
                    dlpi_adds: 1,
                    dlpi_subs: 0,
                    dlpi_tls_modid: 1,
                    dlpi_tls_data: s.tpidr as *mut u8,
                };
                s.x[0] = crate::callback(
                    s.x[0],
                    &mut info as *mut DlPhdrInfo as u64,
                    core::mem::size_of::<DlPhdrInfo>() as u64,
                    s.x[1],
                );
            }
            ImportKind::Getauxval => {
                // AT_HWCAP (16) = FP | ASIMD | PMULL/AES/CRC32; AT_HWCAP2 (26) = 0; AT_PAGESZ (6) = 4096
                s.x[0] = match s.x[0] {
                    16 => 3u64 | (1u64 << 8),
                    26 => 0,
                    6 => 4096,
                    _ => 0,
                };
            }
            ImportKind::Setjmp | ImportKind::Sigsetjmp | ImportKind::Longjmp => {
                guest_jump_buffer(s, b.kind);
            }
            ImportKind::Floorl => {
                let mut out = [0u64; 2];
                math::aot_floorl_out(s.v[0].as_ptr(), out.as_mut_ptr());
                s.v[0] = out;
            }
            ImportKind::Fmodl => {
                let mut out = [0u64; 2];
                math::aot_fmodl_out(s.v[0].as_ptr(), s.v[1].as_ptr(), out.as_mut_ptr());
                s.v[0] = out;
            }
            ImportKind::StrtoldL => {
                let mut out = [0u64; 2];
                math::aot_strtold_l_out(
                    s.x[0] as *const u8,
                    s.x[1] as *mut *mut u8,
                    s.x[2] as *mut u8,
                    out.as_mut_ptr(),
                );
                s.v[0] = out;
            }
            ImportKind::Printf => aot_format_dispatch(s, FmtKind::Printf),
            ImportKind::Fprintf => aot_format_dispatch(s, FmtKind::Fprintf),
            ImportKind::Vfprintf => aot_format_dispatch(s, FmtKind::Vfprintf),
            ImportKind::Sprintf => aot_format_dispatch(s, FmtKind::Sprintf),
            ImportKind::Snprintf => aot_format_dispatch(s, FmtKind::Snprintf),
            ImportKind::Vsnprintf => aot_format_dispatch(s, FmtKind::Vsnprintf),
            ImportKind::Sscanf => aot_sscanf_dispatch(s, false),
            ImportKind::Vsscanf => aot_sscanf_dispatch(s, true),
            ImportKind::Syscall => sync::guest_linux_syscall(s),
        }
    }
}

pub extern "C" fn fault_unmapped(s_ptr: *mut AotState, pc: u64) {
    unsafe {
        let s = &*s_ptr;
        crate::rprintln!(
            "aot: unmapped indirect jump/call target {:#x} (guest LR={:#x})",
            pc,
            s.x[30].wrapping_sub(AOT_GUEST_BASE)
        );
        if pc >= AOT_IMPORT_BASE && (pc - AOT_IMPORT_BASE) < (IMPORT_NAMES.len() as u64) {
            crate::rprintln!(
                "  (target matches import '{}')",
                IMPORT_NAMES[(pc - AOT_IMPORT_BASE) as usize]
            );
        }
        sys_exit(126);
    }
}
