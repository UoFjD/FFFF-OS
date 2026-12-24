//! Per-thread TLS (anchored in RV64 `tp`/`x4`), `errno`, `pthread_*`, `sem_*`,
//! and AArch64 `SYS_futex` over native FFFF-OS `SYS_PARK`/`SYS_WAKE`/`SYS_THREAD_*`.

#![allow(dead_code)]

use alloc::boxed::Box;
use core::arch::asm;
use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::abi::{AotState, LinuxTimespec, EAGAIN, EBUSY, EINVAL, ETIMEDOUT};
use crate::allocator::{alloc_aligned, free_ptr};
use crate::sys::{
    sys_gettid, sys_park, sys_thread_create, sys_thread_exit, sys_thread_join, sys_wake, sys_yield,
};
use crate::time::{now_monotonic_ns, now_realtime_ns};

pub const MAX_TLS_KEYS: usize = 64;

#[repr(C)]
pub struct ThreadLocal {
    pub tid: u64,
    pub errno_val: i32,
    pub h_errno_val: i32,
    pub current: *mut AotState,
    pub thread_root: *mut AotState,
    pub once_pc: u64,
    pub cmp_pc: u64,
    pub scandir_filter_pc: u64,
    pub scandir_cmp_pc: u64,
    pub keys: [*mut u8; MAX_TLS_KEYS],
    pub thread_dtors: [(u64, u64); 32],
    pub thread_dtor_count: usize,
}

impl ThreadLocal {
    pub const fn zeroed() -> Self {
        Self {
            tid: 0,
            errno_val: 0,
            h_errno_val: 0,
            current: ptr::null_mut(),
            thread_root: ptr::null_mut(),
            once_pc: 0,
            cmp_pc: 0,
            scandir_filter_pc: 0,
            scandir_cmp_pc: 0,
            keys: [ptr::null_mut(); MAX_TLS_KEYS],
            thread_dtors: [(0, 0); 32],
            thread_dtor_count: 0,
        }
    }
}

static mut MAIN_TL: ThreadLocal = ThreadLocal::zeroed();

#[inline(always)]
pub unsafe fn set_tp(tl: *mut ThreadLocal) {
    asm!("mv tp, {}", in(reg) tl, options(nostack, preserves_flags));
}

#[inline(always)]
pub unsafe fn get_tl() -> &'static mut ThreadLocal {
    let p: usize;
    asm!("mv {}, tp", out(reg) p, options(nostack, preserves_flags, readonly));
    if p == 0 {
        &mut *(&raw mut MAIN_TL)
    } else {
        &mut *(p as *mut ThreadLocal)
    }
}

pub unsafe fn init_main_thread_local() {
    MAIN_TL.tid = sys_gettid();
    set_tp(&raw mut MAIN_TL);
}

#[inline]
pub fn set_errno(e: i32) {
    unsafe {
        get_tl().errno_val = e;
    }
}

#[inline]
pub fn get_errno() -> i32 {
    unsafe { get_tl().errno_val }
}

#[no_mangle]
pub unsafe extern "C" fn __errno_location() -> *mut i32 {
    &mut get_tl().errno_val as *mut i32
}

#[no_mangle]
pub unsafe extern "C" fn __h_errno_location() -> *mut i32 {
    &mut get_tl().h_errno_val as *mut i32
}

// ---------------------------------------------------------------------------
// pthread_key_t
// ---------------------------------------------------------------------------

static KEY_USED: [AtomicU32; MAX_TLS_KEYS] = [const { AtomicU32::new(0) }; MAX_TLS_KEYS];
static KEY_DTOR: [AtomicU64; MAX_TLS_KEYS] = [const { AtomicU64::new(0) }; MAX_TLS_KEYS];

#[no_mangle]
pub unsafe extern "C" fn pthread_key_create(key_out: *mut u32, dtor: u64) -> i32 {
    if key_out.is_null() {
        return EINVAL;
    }
    for i in 0..MAX_TLS_KEYS {
        if KEY_USED[i]
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            KEY_DTOR[i].store(dtor, Ordering::Release);
            *key_out = i as u32;
            return 0;
        }
    }
    EAGAIN
}

#[no_mangle]
pub unsafe extern "C" fn pthread_key_delete(key: u32) -> i32 {
    let idx = key as usize;
    if idx >= MAX_TLS_KEYS {
        return EINVAL;
    }
    KEY_DTOR[idx].store(0, Ordering::Release);
    KEY_USED[idx].store(0, Ordering::Release);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_getspecific(key: u32) -> *mut u8 {
    let idx = key as usize;
    if idx >= MAX_TLS_KEYS {
        return ptr::null_mut();
    }
    get_tl().keys[idx]
}

#[no_mangle]
pub unsafe extern "C" fn pthread_setspecific(key: u32, val: *mut u8) -> i32 {
    let idx = key as usize;
    if idx >= MAX_TLS_KEYS {
        return EINVAL;
    }
    get_tl().keys[idx] = val;
    0
}

pub fn register_thread_dtor(pc: u64, arg: u64) -> i32 {
    unsafe {
        let tl = get_tl();
        if tl.thread_dtor_count < tl.thread_dtors.len() {
            tl.thread_dtors[tl.thread_dtor_count] = (pc, arg);
            tl.thread_dtor_count += 1;
            0
        } else {
            -1
        }
    }
}

// ---------------------------------------------------------------------------
// pthread_mutex_t (40 bytes; all-zeros = unlocked normal mutex)
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct NativeMutex {
    state: AtomicU32, // 0=unlocked, 1=locked(no waiters), 2=locked(contended)
    kind: u32,        // 0=normal, 1=recursive, 2=errorcheck
    owner: AtomicU64, // tid of owner (used for recursive)
    recursion: u32,
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_init(attr: *mut u32) -> i32 {
    if !attr.is_null() {
        *attr = 0;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_destroy(_attr: *mut u32) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutexattr_settype(attr: *mut u32, kind: i32) -> i32 {
    if !attr.is_null() {
        *attr = kind as u32;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_init(m: *mut NativeMutex, attr: *const u32) -> i32 {
    if m.is_null() {
        return EINVAL;
    }
    ptr::write_bytes(m as *mut u8, 0, 40);
    if !attr.is_null() {
        (*m).kind = *attr;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_destroy(_m: *mut NativeMutex) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_trylock(m: *mut NativeMutex) -> i32 {
    if m.is_null() {
        return EINVAL;
    }
    let tid = get_tl().tid;
    if (*m).kind == 1 && (*m).owner.load(Ordering::Relaxed) == tid {
        (*m).recursion += 1;
        return 0;
    }
    if (*m)
        .state
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        (*m).owner.store(tid, Ordering::Relaxed);
        (*m).recursion = 1;
        0
    } else {
        EBUSY
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_lock(m: *mut NativeMutex) -> i32 {
    if m.is_null() {
        return EINVAL;
    }
    let tid = get_tl().tid;
    if (*m).kind == 1 && (*m).owner.load(Ordering::Relaxed) == tid {
        (*m).recursion += 1;
        return 0;
    }
    if (*m)
        .state
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        (*m).owner.store(tid, Ordering::Relaxed);
        (*m).recursion = 1;
        return 0;
    }
    loop {
        let cur = (*m).state.load(Ordering::Relaxed);
        if cur == 0 {
            if (*m)
                .state
                .compare_exchange(0, 2, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                (*m).owner.store(tid, Ordering::Relaxed);
                (*m).recursion = 1;
                return 0;
            }
            continue;
        }
        if cur == 1 {
            let _ = (*m)
                .state
                .compare_exchange(1, 2, Ordering::Relaxed, Ordering::Relaxed);
        }
        sys_park(&(*m).state as *const AtomicU32 as *const u32, 2, 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_mutex_unlock(m: *mut NativeMutex) -> i32 {
    if m.is_null() {
        return EINVAL;
    }
    if (*m).kind == 1 && (*m).recursion > 1 {
        (*m).recursion -= 1;
        return 0;
    }
    (*m).recursion = 0;
    (*m).owner.store(0, Ordering::Relaxed);
    if (*m).state.swap(0, Ordering::Release) == 2 {
        sys_wake(&(*m).state as *const AtomicU32 as *const u32, 1);
    }
    0
}

// ---------------------------------------------------------------------------
// pthread_cond_t (48 bytes; all-zeros valid)
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct NativeCond {
    seq: AtomicU32,
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_init(c: *mut NativeCond, _attr: *const u8) -> i32 {
    if !c.is_null() {
        ptr::write_bytes(c as *mut u8, 0, 48);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_destroy(_c: *mut NativeCond) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_signal(c: *mut NativeCond) -> i32 {
    if c.is_null() {
        return EINVAL;
    }
    (*c).seq.fetch_add(1, Ordering::Release);
    sys_wake(&(*c).seq as *const AtomicU32 as *const u32, 1);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_broadcast(c: *mut NativeCond) -> i32 {
    if c.is_null() {
        return EINVAL;
    }
    (*c).seq.fetch_add(1, Ordering::Release);
    sys_wake(&(*c).seq as *const AtomicU32 as *const u32, u32::MAX);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_wait(c: *mut NativeCond, m: *mut NativeMutex) -> i32 {
    if c.is_null() || m.is_null() {
        return EINVAL;
    }
    let seq = (*c).seq.load(Ordering::Acquire);
    pthread_mutex_unlock(m);
    sys_park(&(*c).seq as *const AtomicU32 as *const u32, seq, 0);
    pthread_mutex_lock(m);
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_clockwait(
    c: *mut NativeCond,
    m: *mut NativeMutex,
    clk_id: i32,
    abstime: *const LinuxTimespec,
) -> i32 {
    if c.is_null() || m.is_null() || abstime.is_null() {
        return EINVAL;
    }
    let ts = *abstime;
    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return EINVAL;
    }
    let abs_ns = (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64);
    let mono_deadline = if clk_id == 0 {
        // CLOCK_REALTIME -> convert to monotonic deadline
        let now_rt = now_realtime_ns();
        if abs_ns <= now_rt {
            return ETIMEDOUT;
        }
        now_monotonic_ns().saturating_add(abs_ns - now_rt)
    } else {
        let now_m = now_monotonic_ns();
        if abs_ns <= now_m {
            return ETIMEDOUT;
        }
        abs_ns
    };
    let seq = (*c).seq.load(Ordering::Acquire);
    pthread_mutex_unlock(m);
    let r = sys_park(
        &(*c).seq as *const AtomicU32 as *const u32,
        seq,
        mono_deadline,
    );
    pthread_mutex_lock(m);
    if r == -(ETIMEDOUT as isize) {
        ETIMEDOUT
    } else {
        0
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_cond_timedwait(
    c: *mut NativeCond,
    m: *mut NativeMutex,
    abstime: *const LinuxTimespec,
) -> i32 {
    pthread_cond_clockwait(c, m, 0, abstime)
}

// ---------------------------------------------------------------------------
// pthread_rwlock_t (56 bytes; all-zeros = unlocked)
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct NativeRwLock {
    // 0 = unlocked, 1..=0x7FFF_FFFE = readers, 0xFFFF_FFFF = write-locked
    state: AtomicU32,
    waiters: AtomicU32,
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_init(rw: *mut NativeRwLock, _attr: *const u8) -> i32 {
    if !rw.is_null() {
        ptr::write_bytes(rw as *mut u8, 0, 56);
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_destroy(_rw: *mut NativeRwLock) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_tryrdlock(rw: *mut NativeRwLock) -> i32 {
    if rw.is_null() {
        return EINVAL;
    }
    loop {
        let s = (*rw).state.load(Ordering::Acquire);
        if s == u32::MAX {
            return EBUSY;
        }
        if (*rw)
            .state
            .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return 0;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_rdlock(rw: *mut NativeRwLock) -> i32 {
    if rw.is_null() {
        return EINVAL;
    }
    loop {
        let s = (*rw).state.load(Ordering::Acquire);
        if s != u32::MAX {
            if (*rw)
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        (*rw).waiters.fetch_add(1, Ordering::AcqRel);
        sys_park(&(*rw).state as *const AtomicU32 as *const u32, u32::MAX, 0);
        (*rw).waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_trywrlock(rw: *mut NativeRwLock) -> i32 {
    if rw.is_null() {
        return EINVAL;
    }
    if (*rw)
        .state
        .compare_exchange(0, u32::MAX, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        0
    } else {
        EBUSY
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_wrlock(rw: *mut NativeRwLock) -> i32 {
    if rw.is_null() {
        return EINVAL;
    }
    loop {
        let s = (*rw).state.load(Ordering::Acquire);
        if s == 0 {
            if (*rw)
                .state
                .compare_exchange(0, u32::MAX, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        (*rw).waiters.fetch_add(1, Ordering::AcqRel);
        sys_park(&(*rw).state as *const AtomicU32 as *const u32, s, 0);
        (*rw).waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

#[no_mangle]
pub unsafe extern "C" fn pthread_rwlock_unlock(rw: *mut NativeRwLock) -> i32 {
    if rw.is_null() {
        return EINVAL;
    }
    let s = (*rw).state.load(Ordering::Relaxed);
    if s == u32::MAX {
        (*rw).state.store(0, Ordering::Release);
        if (*rw).waiters.load(Ordering::Acquire) > 0 {
            sys_wake(&(*rw).state as *const AtomicU32 as *const u32, u32::MAX);
        }
    } else if s > 0 {
        let prev = (*rw).state.fetch_sub(1, Ordering::Release);
        if prev == 1 && (*rw).waiters.load(Ordering::Acquire) > 0 {
            sys_wake(&(*rw).state as *const AtomicU32 as *const u32, u32::MAX);
        }
    }
    0
}

// ---------------------------------------------------------------------------
// sem_t (32 bytes)
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct NativeSem {
    val: AtomicU32,
}

#[no_mangle]
pub unsafe extern "C" fn sem_init(s: *mut NativeSem, _pshared: i32, value: u32) -> i32 {
    if s.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    (*s).val.store(value, Ordering::Release);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sem_destroy(_s: *mut NativeSem) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn sem_getvalue(s: *mut NativeSem, out: *mut i32) -> i32 {
    if !s.is_null() && !out.is_null() {
        *out = (*s).val.load(Ordering::Acquire) as i32;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn sem_post(s: *mut NativeSem) -> i32 {
    if s.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    (*s).val.fetch_add(1, Ordering::Release);
    sys_wake(&(*s).val as *const AtomicU32 as *const u32, 1);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sem_trywait(s: *mut NativeSem) -> i32 {
    if s.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    loop {
        let v = (*s).val.load(Ordering::Acquire);
        if v == 0 {
            set_errno(EAGAIN);
            return -1;
        }
        if (*s)
            .val
            .compare_exchange_weak(v, v - 1, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            return 0;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn sem_wait(s: *mut NativeSem) -> i32 {
    if s.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    loop {
        let v = (*s).val.load(Ordering::Acquire);
        if v > 0 {
            if (*s)
                .val
                .compare_exchange_weak(v, v - 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        sys_park(&(*s).val as *const AtomicU32 as *const u32, 0, 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn sem_timedwait(s: *mut NativeSem, abstime: *const LinuxTimespec) -> i32 {
    if s.is_null() || abstime.is_null() {
        set_errno(EINVAL);
        return -1;
    }
    let ts = *abstime;
    let abs_ns = (ts.tv_sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec as u64);
    let now_rt = now_realtime_ns();
    let deadline = if abs_ns <= now_rt {
        1
    } else {
        now_monotonic_ns().saturating_add(abs_ns - now_rt)
    };
    loop {
        let v = (*s).val.load(Ordering::Acquire);
        if v > 0 {
            if (*s)
                .val
                .compare_exchange_weak(v, v - 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return 0;
            }
            continue;
        }
        if deadline == 1 || now_monotonic_ns() >= deadline {
            set_errno(ETIMEDOUT);
            return -1;
        }
        let r = sys_park(&(*s).val as *const AtomicU32 as *const u32, 0, deadline);
        if r == -(ETIMEDOUT as isize) {
            set_errno(ETIMEDOUT);
            return -1;
        }
    }
}

// ---------------------------------------------------------------------------
// pthread_once_t (4 bytes)
// ---------------------------------------------------------------------------

pub unsafe fn run_pthread_once(once: *mut AtomicU32, init_guest_pc: u64) -> i32 {
    if once.is_null() {
        return EINVAL;
    }
    loop {
        let st = (*once).load(Ordering::Acquire);
        if st == 2 {
            return 0;
        }
        if st == 0
            && (*once)
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            crate::callback(init_guest_pc, 0, 0, 0);
            (*once).store(2, Ordering::Release);
            sys_wake(once as *const u32, u32::MAX);
            return 0;
        }
        sys_park(once as *const u32, 1, 0);
    }
}

// ---------------------------------------------------------------------------
// Thread spawn / join / misc pthread
// ---------------------------------------------------------------------------

struct ThreadStartArgs {
    guest_pc: u64,
    guest_arg: u64,
    ret_val: AtomicU64,
    done: AtomicU32,
}

static THREAD_RETS: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

extern "C" fn guest_thread_trampoline(raw_arg: usize) -> ! {
    unsafe {
        let args = Box::from_raw(raw_arg as *mut ThreadStartArgs);
        let tl_ptr = alloc_aligned(core::mem::size_of::<ThreadLocal>(), 16) as *mut ThreadLocal;
        if tl_ptr.is_null() {
            sys_thread_exit(126);
        }
        *tl_ptr = ThreadLocal::zeroed();
        let tid = sys_gettid();
        (*tl_ptr).tid = tid;
        set_tp(tl_ptr);

        let state = alloc_aligned(core::mem::size_of::<AotState>(), 16) as *mut AotState;
        if state.is_null() {
            sys_thread_exit(126);
        }
        *state = AotState::zeroed();
        crate::init_guest_state(&mut *state);
        (*tl_ptr).thread_root = state;

        let ret = crate::callback(args.guest_pc, args.guest_arg, 0, 0);

        // Run registered thread_atexit destructors in LIFO order.
        while (*tl_ptr).thread_dtor_count > 0 {
            (*tl_ptr).thread_dtor_count -= 1;
            let (pc, darg) = (*tl_ptr).thread_dtors[(*tl_ptr).thread_dtor_count];
            if pc != 0 {
                crate::callback(pc, darg, 0, 0);
            }
        }

        // Run pthread_key destructors (up to 4 iterations per POSIX).
        for _ in 0..4 {
            let mut any = false;
            for k in 0..MAX_TLS_KEYS {
                let v = (*tl_ptr).keys[k];
                if !v.is_null() {
                    let dtor = KEY_DTOR[k].load(Ordering::Acquire);
                    if dtor != 0 {
                        (*tl_ptr).keys[k] = ptr::null_mut();
                        any = true;
                        crate::callback(dtor, v as u64, 0, 0);
                    }
                }
            }
            if !any {
                break;
            }
        }

        THREAD_RETS[(tid as usize) & 255].store(ret, Ordering::Release);
        crate::cleanup_guest_state(&*state);
        free_ptr(state as *mut u8);
        set_tp(ptr::null_mut());
        free_ptr(tl_ptr as *mut u8);
        sys_thread_exit(0);
    }
}

pub unsafe fn spawn_guest_thread(out_tid: *mut u64, guest_pc: u64, guest_arg: u64) -> i32 {
    let args = Box::new(ThreadStartArgs {
        guest_pc,
        guest_arg,
        ret_val: AtomicU64::new(0),
        done: AtomicU32::new(0),
    });
    let raw = Box::into_raw(args) as usize;
    let tid = sys_thread_create(guest_thread_trampoline as *const () as usize, raw);
    if tid < 0 {
        crate::rprintln!("[aot_runner] sys_thread_create failed: {}", tid);
        drop(Box::from_raw(raw as *mut ThreadStartArgs));
        return (-tid) as i32;
    }
    if !out_tid.is_null() {
        *out_tid = tid as u64;
    }
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_join(tid: u64, retval: *mut *mut u8) -> i32 {
    let mut code = 0i32;
    let r = sys_thread_join(tid, &mut code as *mut i32);
    if r < 0 {
        return (-r) as i32;
    }
    if !retval.is_null() {
        *retval = THREAD_RETS[(tid as usize) & 255].load(Ordering::Acquire) as *mut u8;
    }
    0
}

#[no_mangle]
pub extern "C" fn pthread_detach(_tid: u64) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn pthread_self() -> u64 {
    get_tl().tid
}

#[no_mangle]
pub extern "C" fn pthread_equal(a: u64, b: u64) -> i32 {
    if a == b {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn pthread_setname_np(_tid: u64, _name: *const u8) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn pthread_attr_init(_attr: *mut u8) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn pthread_attr_setstacksize(_attr: *mut u8, _sz: usize) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn pthread_attr_setdetachstate(_attr: *mut u8, _state: i32) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn pthread_setcanceltype(_ty: i32, old: *mut i32) -> i32 {
    if !old.is_null() {
        unsafe {
            *old = 0;
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn pthread_sigmask(_how: i32, _set: *const u8, _old: *mut u8) -> i32 {
    0
}

#[no_mangle]
pub extern "C" fn pthread_getschedparam(_tid: u64, policy: *mut i32, param: *mut i32) -> i32 {
    unsafe {
        if !policy.is_null() {
            *policy = 0;
        }
        if !param.is_null() {
            *param = 0;
        }
    }
    0
}

#[no_mangle]
pub extern "C" fn sched_yield() -> i32 {
    sys_yield();
    0
}

#[no_mangle]
pub extern "C" fn get_nprocs() -> i32 {
    // Single-core FFFF-OS: always report 1 CPU so Factorio keeps thread count & RSS compact!
    1
}

/// Handle AArch64 `syscall(nr, a0, a1, a2, a3, a4)` — A0 confirmed only `nr == 98` (`SYS_futex`).
pub unsafe fn guest_linux_syscall(s: &mut AotState) {
    let nr = s.x[0];
    match nr {
        98 => {
            // AArch64 SYS_futex(uaddr, op, val, timeout_or_val2, uaddr2, val3)
            let uaddr = s.x[1] as *const u32;
            let op = (s.x[2] as u32) & 0x7F; // strip FUTEX_PRIVATE_FLAG (128) & CLOCK_REALTIME (256)
            let is_rt = ((s.x[2] as u32) & 256) != 0;
            let val = s.x[3] as u32;
            let timeout = s.x[4] as *const LinuxTimespec;
            match op {
                0 | 9 => {
                    // FUTEX_WAIT (0) / FUTEX_WAIT_BITSET (9)
                    let deadline = if timeout.is_null() {
                        0
                    } else {
                        let ts = *timeout;
                        let ns = (ts.tv_sec as u64)
                            .saturating_mul(1_000_000_000)
                            .saturating_add(ts.tv_nsec as u64);
                        if op == 9 {
                            // WAIT_BITSET uses absolute timeout
                            if is_rt {
                                let now_rt = now_realtime_ns();
                                if ns <= now_rt {
                                    set_errno(ETIMEDOUT);
                                    s.x[0] = (-1i64) as u64;
                                    return;
                                }
                                now_monotonic_ns().saturating_add(ns - now_rt)
                            } else {
                                ns
                            }
                        } else {
                            // FUTEX_WAIT uses relative timeout
                            now_monotonic_ns().saturating_add(ns)
                        }
                    };
                    let r = sys_park(uaddr, val, deadline);
                    if r < 0 {
                        set_errno((-r) as i32);
                        s.x[0] = (-1i64) as u64;
                    } else {
                        s.x[0] = 0;
                    }
                }
                1 | 10 => {
                    // FUTEX_WAKE (1) / FUTEX_WAKE_BITSET (10)
                    let r = sys_wake(uaddr, val);
                    s.x[0] = r.max(0) as u64;
                }
                _ => {
                    set_errno(crate::abi::ENOSYS);
                    s.x[0] = (-1i64) as u64;
                }
            }
        }
        178 => {
            // AArch64 SYS_gettid
            s.x[0] = get_tl().tid;
        }
        278 => {
            // AArch64 SYS_getrandom
            let buf = core::slice::from_raw_parts_mut(s.x[1] as *mut u8, s.x[2] as usize);
            let r = crate::sys::sys_getrandom(buf);
            s.x[0] = r as u64;
        }
        _ => {
            crate::rprintln!(
                "aot: unsupported Linux syscall nr={} (guest LR={:#x})",
                nr,
                s.x[30]
            );
            set_errno(crate::abi::ENOSYS);
            s.x[0] = (-1i64) as u64;
        }
    }
}
