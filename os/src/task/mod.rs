//! Preemptive 4 ms round-robin scheduler, per-process Sv39 lifecycle, full FP context isolation,
//! unified `mtime` deadline sleep queue, and atomic `park`/`wake` synchronization.

#![cfg(not(feature = "m0-selftest"))]
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::arch::{
    self,
    fp::{fp_ctx_restore, fp_ctx_save, FpContext},
    switch::{switch_context, task_bootstrap_trampoline, TaskContext},
    trap::{self, TrapFrame},
    IrqLock, EXC_INST_PAGE_FAULT, EXC_LOAD_PAGE_FAULT, EXC_STORE_PAGE_FAULT, EXC_USER_ECALL,
    IRQ_S_EXT, IRQ_S_TIMER, SCAUSE_INTERRUPT_BIT, SSTATUS_FS_CLEAN, SSTATUS_FS_MASK, SSTATUS_SIE,
    SSTATUS_SPIE, SSTATUS_SPP, SSTATUS_SUM,
};
use crate::bootinfo;
use crate::bsp::{self, PAGE_SIZE};
use crate::drivers::uart;
use crate::elf;
use crate::errno;
use crate::fs::fileobj::{FdEntry, FdTable, OpenFile};
use crate::fs::{self, objects};
use crate::mm::accounting::{
    default_low_watermark_frames, GlobalMemoryAccount, MemoryLimits, ProcessAccount, ResourceKind,
    ResourceUsage,
};
use crate::mm::buddy;
use crate::mm::oom::{CleanPageReclaimer, FanoutReclaimer, OomPolicy, OomVictimTerminator};
use crate::mm::sv39::{PTE_R, PTE_W, PTE_X};
use crate::mm::vm::{
    AddressSpace, AnonFaultRequest, BuddyFrameAllocator, FaultPlan, FileFaultRequest,
    FrameAllocator, MsyncReport, Sv39PageTable,
};
use crate::sync::{
    split_wait_token, wait_on_many, Cancel, CancelToken, Deadline, EventMask, EventState,
    NeverCancel, ParkOutcome, ParkRequest, WaitError, WaitParker, WaitState, WaiterToken,
    WakeBatch, WakeEffect,
};
use crate::syscall;

/// Kernel stack size per task: 16 KiB (Buddy order 2 = 4 pages).
const KERNEL_STACK_ORDER: usize = 2;
const KERNEL_STACK_BYTES: usize = PAGE_SIZE << KERNEL_STACK_ORDER;

/// Time slice duration in nanoseconds (4 ms per SPEC §5.3).
pub const TIME_SLICE_NS: u64 = 4_000_000;

/// Convert `mtime` ticks to monotonic nanoseconds without 128-bit division.
#[inline]
pub fn ticks_to_ns(ticks: u64) -> u64 {
    let hz = bootinfo::get().mtime_hz.max(1);
    let secs = ticks / hz;
    let rem = ticks % hz;
    secs.saturating_mul(1_000_000_000)
        .saturating_add(rem.saturating_mul(1_000_000_000) / hz)
}

/// Convert monotonic nanoseconds to `mtime` ticks (rounded up so deadlines never fire early).
#[inline]
pub fn ns_to_ticks(ns: u64) -> u64 {
    let hz = bootinfo::get().mtime_hz.max(1);
    let secs = ns / 1_000_000_000;
    let rem = ns % 1_000_000_000;
    secs.saturating_mul(hz)
        .saturating_add((rem.saturating_mul(hz) + 999_999_999) / 1_000_000_000)
}

pub fn monotonic_ns() -> u64 {
    ticks_to_ns(arch::rdtime())
}

pub fn slice_ticks() -> u64 {
    let hz = bootinfo::get().mtime_hz.max(1);
    ((hz * 4) / 1000).max(1000)
}

/// Cooperative task-level mutex that NEVER disables S-mode interrupts.
/// Safe to hold across blocking NBD operations while timer/UART/Net IRQs remain live.
pub struct TaskMutex<T> {
    locked: core::sync::atomic::AtomicBool,
    data: core::cell::UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for TaskMutex<T> {}
unsafe impl<T: Send> Send for TaskMutex<T> {}

pub struct TaskMutexGuard<'a, T> {
    lock: &'a TaskMutex<T>,
}

impl<T> TaskMutex<T> {
    pub const fn new(data: T) -> Self {
        Self {
            locked: core::sync::atomic::AtomicBool::new(false),
            data: core::cell::UnsafeCell::new(data),
        }
    }

    pub fn lock(&self) -> TaskMutexGuard<'_, T> {
        use core::sync::atomic::Ordering;
        while self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            yield_now();
        }
        TaskMutexGuard { lock: self }
    }

    pub fn try_lock(&self) -> Option<TaskMutexGuard<'_, T>> {
        use core::sync::atomic::Ordering;
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(TaskMutexGuard { lock: self })
        } else {
            None
        }
    }
}

impl<T> core::ops::Deref for TaskMutexGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> core::ops::DerefMut for TaskMutexGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for TaskMutexGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock
            .locked
            .store(false, core::sync::atomic::Ordering::Release);
    }
}

pub fn sleep_ms(ms: u64) {
    let target = monotonic_ns().saturating_add(ms.saturating_mul(1_000_000));
    sleep_until_ns(target);
}

#[derive(Clone, Copy, Debug)]
pub struct StackSlot {
    pub slot_base: u64,
    pub guard_end: u64,
    pub slot_top: u64,
}

/// Low-memory watermark for clean RO/RX file-page reclamation (24 MiB = 6,144 pages per SPEC §5.2).
const RECLAIM_LOW_WATERMARK_PAGES: usize = 6144;
/// Number of clean RO/RX file pages to evict per reclamation sweep (1 MiB = 256 pages).
const RECLAIM_BATCH_PAGES: usize = 256;

#[derive(Clone, Copy, Debug)]
pub struct SigAction {
    pub handler: u64,
    pub restorer: u64,
    pub flags: u32,
    pub mask: u32,
}

/// Global per-process memory/VMA/FD account table (drives OOM victim selection and
/// global stats). Always accessed in short IrqLock critical sections; never held across
/// `ProcessInner` locks, I/O, or blocking waits.
static GLOBAL_MEM: IrqLock<Option<GlobalMemoryAccount>> = IrqLock::new(None);

fn global_mem_init() {
    let bs = buddy::stats();
    *GLOBAL_MEM.lock() = Some(GlobalMemoryAccount::new(bs.total_pages, bs.free_pages));
}

fn global_remove_process(pid: u64) {
    if pid == 0 {
        return;
    }
    if let Some(g) = GLOBAL_MEM.lock().as_mut() {
        g.remove_process(pid);
    }
}

fn global_accounts_snapshot() -> BTreeMap<u64, ProcessAccount> {
    let bs = buddy::stats();
    // Refresh from live per-process accounts only on the cold OOM path.  The
    // hot fault/syscall path keeps `ProcessInner::account` current without
    // touching a global lock/BTreeMap on every page fault.
    let procs: Vec<ProcessRef> = {
        let sched = SCHED.lock();
        let mut seen: Vec<u64> = Vec::new();
        let mut out: Vec<ProcessRef> = Vec::new();
        for t in sched.tasks.values() {
            if t.pid == 0 || seen.contains(&t.pid) {
                continue;
            }
            if let Some(p) = &t.proc {
                seen.push(t.pid);
                out.push(p.clone());
            }
        }
        out
    };
    let mut accounts = BTreeMap::new();
    for proc in procs {
        let mut p = proc.lock();
        let inner = &mut *p;
        let pid = inner.pid;
        let ProcessInner {
            account,
            space,
            fds,
            ..
        } = inner;
        account.sync_from_space(space, fds.len());
        accounts.insert(pid, account.clone());
    }
    let mut guard = GLOBAL_MEM.lock();
    if let Some(g) = guard.as_mut() {
        g.set_frame_stats(bs.total_pages, bs.free_pages);
        g.replace_accounts(accounts.clone());
    }
    accounts
}

pub struct ProcessInner {
    pub pid: u64,
    pub name: String,
    /// Unified Sv39 address space with VMA/backing taxonomy, clean-file accounting and
    /// two-phase file faults.
    pub space: AddressSpace<Sv39PageTable>,
    /// Per-process memory/VMA/FD usage snapshot and limits.
    pub account: ProcessAccount,
    pub stack_slots: Vec<StackSlot>,
    pub next_stack_slot: usize,
    pub fds: FdTable,
    pub killed: bool,
    pub wait_cancel: Arc<CancelToken>,
    pub exit_code: Option<i32>,
    pub live_threads: usize,
    pub main_tid: u64,
    pub thread_tids: Vec<u64>,
    /// Parent process id (`0` = orphan / kernel-owned, auto-reapable by shell).
    pub parent_pid: u64,
    /// Pending asynchronous signals bitmask (bit `signo - 1`).
    pub pending_signals: u32,
    /// Per-process signal dispositions (`handler`/`restorer`/`flags`/`mask`).
    pub sig_actions: BTreeMap<u32, SigAction>,
    /// Child-state-change event queue (`SIGCHLD`); parents wait here in `wait`.
    pub child_events: Arc<EventState>,
    /// Inherited/passed working directory and environment strings.
    pub cwd: String,
    pub envp: Vec<String>,
    /// Per-process capability mask (`CAP_*` bits from the single-source ABI).
    pub caps: u64,
}

impl ProcessInner {
    /// Refresh the per-process account from the live address space + FD table.
    /// Global OOM snapshots refresh/synchronize their table lazily on the cold path.
    pub fn sync_account(&mut self) {
        self.account.sync_from_space(&self.space, self.fds.len());
    }

    fn admit_vma_add(&self) -> Result<(), i32> {
        let usage = ResourceUsage::from_space(&self.space, self.fds.len());
        self.account
            .limits
            .check_add(ResourceKind::Vmas, &usage, 1)
            .map_err(|e| e.errno())
    }

    pub fn admit_fd_add(&mut self, add: usize) -> Result<(), i32> {
        self.sync_account();
        let usage = ResourceUsage::from_space(&self.space, self.fds.len());
        self.account
            .limits
            .check_add(ResourceKind::Fds, &usage, add)
            .map_err(|e| e.errno())
    }

    fn admit_anon_stack_add(&self) -> Result<(), i32> {
        let usage = ResourceUsage::from_space(&self.space, self.fds.len());
        self.account
            .limits
            .check_add(ResourceKind::ResidentPages, &usage, 1)
            .map_err(|e| e.errno())?;
        self.account
            .limits
            .check_add(ResourceKind::AnonPages, &usage, 1)
            .map_err(|e| e.errno())?;
        Ok(())
    }

    /// Allocate a frame with local clean-page reclamation only (safe while `ProcessInner`
    /// is locked, e.g. eagerly mapping the first stack pages). Fault paths use the global
    /// OOM allocator outside the process lock instead.
    fn alloc_frame_local(&mut self) -> Option<u64> {
        let bs = buddy::stats();
        let low = default_low_watermark_frames(bs.total_pages);
        let policy = OomPolicy::default();
        let target = policy.proactive_reclaim_target(bs.free_pages, low);
        if target > 0 {
            let _ = self.reclaim_clean_file_pages(target);
        }
        if let Some(pa) = buddy::alloc_zeroed_frame() {
            return Some(pa);
        }
        if self.reclaim_clean_file_pages(policy.reclaim_target_pages) > 0 {
            return buddy::alloc_zeroed_frame();
        }
        None
    }

    /// Allocate a new 16 MiB user stack slot with an unmapped 4 KiB bottom guard page
    /// and eagerly map its top `USER_STACK_INIT_PAGES` pages.
    pub fn alloc_stack_slot(&mut self) -> Result<(StackSlot, u64), i32> {
        let idx = self.next_stack_slot as u64;
        let offset = (idx + 1)
            .checked_mul(bsp::USER_STACK_SLOT_SIZE)
            .ok_or(-errno::ENOMEM)?;
        let slot_top = bsp::USER_STACK_POOL_TOP
            .checked_sub(idx * bsp::USER_STACK_SLOT_SIZE)
            .ok_or(-errno::ENOMEM)?;
        let slot_base = bsp::USER_STACK_POOL_TOP
            .checked_sub(offset)
            .ok_or(-errno::ENOMEM)?;
        if slot_base < bsp::USER_MMAP_END {
            return Err(-errno::ENOMEM);
        }

        let init_bytes = (bsp::USER_STACK_INIT_PAGES * PAGE_SIZE) as u64;
        let init_start = slot_top - init_bytes;
        let mut page = init_start;
        let mut alloc = BuddyFrameAllocator;
        let fail =
            |this: &mut Self, mapped_until: u64, err: i32| -> Result<(StackSlot, u64), i32> {
                if mapped_until > init_start {
                    let mut a = BuddyFrameAllocator;
                    let _ = this
                        .space
                        .munmap(init_start, mapped_until - init_start, &mut a);
                    this.sync_account();
                }
                Err(err)
            };
        while page < slot_top {
            if let Err(e) = self.admit_anon_stack_add() {
                return fail(self, page, e);
            }
            let pa = match self.alloc_frame_local() {
                Some(pa) => pa,
                None => return fail(self, page, -errno::ENOMEM),
            };
            if let Err(e) = self
                .space
                .install_anon_frame(page, pa, PTE_R | PTE_W, &mut alloc)
            {
                return fail(self, page, e);
            }
            page += PAGE_SIZE as u64;
        }
        arch::sfence_vma_all();

        let slot = StackSlot {
            slot_base,
            guard_end: slot_base + bsp::USER_STACK_GUARD_SIZE,
            slot_top,
        };
        self.stack_slots.push(slot);
        self.next_stack_slot += 1;
        self.sync_account();
        Ok((slot, slot_top - 16))
    }

    /// Reclaim up to `target_pages` clean RO/RX file-backed pages using a Clock sweep.
    /// Never touches anonymous heap, stacks, dirty writable segments, or kernel frames.
    pub fn reclaim_clean_file_pages(&mut self, target_pages: usize) -> usize {
        let mut alloc = BuddyFrameAllocator;
        let reclaimed = self
            .space
            .reclaim_clean_file_pages(&mut alloc, target_pages);
        if reclaimed != 0 {
            self.sync_account();
        }
        reclaimed
    }

    /// Register a file-backed demand-paged VMA at fixed or auto-allocated canonical user VA.
    pub fn map_file_vma(
        &mut self,
        va_hint: u64,
        len: u64,
        flags: u64,
        backing_off: u64,
        file_bytes: u64,
        writable_private: bool,
    ) -> Result<u64, i32> {
        self.admit_vma_add()?;
        let file_id = backing_off >> 32;
        let file_off = backing_off & 0xFFFF_FFFF;
        let va = self.space.map_file(
            va_hint,
            len,
            flags,
            file_id,
            file_off,
            file_bytes,
            writable_private,
        )?;
        self.sync_account();
        Ok(va)
    }

    pub fn map_file_vma_shared(
        &mut self,
        va_hint: u64,
        len: u64,
        flags: u64,
        file_id: u64,
        file_off: u64,
        file_bytes: u64,
    ) -> Result<u64, i32> {
        self.admit_vma_add()?;
        let va = self
            .space
            .map_file_shared(va_hint, len, flags, file_id, file_off, file_bytes)?;
        self.sync_account();
        Ok(va)
    }

    pub fn mprotect_range(&mut self, va: u64, len: usize, flags: u64) -> Result<(), i32> {
        let mut alloc = BuddyFrameAllocator;
        self.space.mprotect(va, len as u64, flags, &mut alloc)?;
        self.sync_account();
        if (flags & PTE_X) != 0 {
            arch::fence_i();
        }
        Ok(())
    }

    /// Free resident anonymous pages in `[va, va + len)` back to Buddy while keeping the VMA valid
    /// so future touches demand-zero fresh frames (`madvise(MADV_DONTNEED)`).
    pub fn madvise_dontneed(&mut self, va: u64, len: usize) -> Result<(), i32> {
        let mut alloc = BuddyFrameAllocator;
        self.space.madvise_dontneed(va, len as u64, &mut alloc)?;
        self.sync_account();
        Ok(())
    }

    pub fn mmap_anon(&mut self, hint_va: u64, len: usize, flags: u64) -> Result<u64, i32> {
        self.admit_vma_add()?;
        let va = self.space.map_anon(hint_va, len as u64, flags)?;
        self.sync_account();
        Ok(va)
    }

    pub fn munmap_anon(&mut self, va: u64, len: usize) -> Result<(), i32> {
        let mut alloc = BuddyFrameAllocator;
        self.space.munmap(va, len as u64, &mut alloc)?;
        self.sync_account();
        Ok(())
    }

    pub fn msync_range(&mut self, va: u64, len: usize, flags: u32) -> Result<MsyncReport, i32> {
        let mut alloc = BuddyFrameAllocator;
        let report = self.space.msync(va, len as u64, flags, &mut alloc)?;
        self.sync_account();
        Ok(report)
    }

    /// Release every user mapping while keeping an empty page-table root (OOM victim).
    pub fn release_all_mappings(&mut self) -> Result<usize, i32> {
        let mut alloc = BuddyFrameAllocator;
        let released = self.space.release_all(&mut alloc)?;
        self.sync_account();
        Ok(released)
    }

    pub fn get_file(&self, fd: i32) -> Option<Arc<OpenFile>> {
        self.fds.get(fd).map(|e| Arc::clone(&e.file))
    }

    pub fn remove_fd(&mut self, fd: i32) -> Option<FdEntry> {
        let removed = self.fds.remove(fd);
        if removed.is_some() {
            self.sync_account();
        }
        removed
    }

    pub fn insert_fd(&mut self, file: Arc<OpenFile>, cloexec: bool) -> Result<i32, i32> {
        self.admit_fd_add(1)?;
        let fd = self.fds.insert(file, cloexec)?;
        self.sync_account();
        Ok(fd)
    }
}

impl Drop for ProcessInner {
    fn drop(&mut self) {
        crate::syscall::release_flocks_for_pid(self.pid);
        global_remove_process(self.pid);
        // `FdTable::drop` drops the last `Arc<OpenFile>`s; each backend's
        // `FileOps::release` closes its OverlayFS handle / UDP socket / pipe end.
        // Free every user leaf/page-table frame through Buddy (including the root).
        let mut alloc = BuddyFrameAllocator;
        let _ = self.space.destroy(&mut alloc);
    }
}

pub type ProcessRef = Arc<IrqLock<ProcessInner>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Sleeping {
        deadline_ticks: u64,
    },
    Parked {
        pid: u64,
        uaddr: u64,
        deadline_ticks: Option<u64>,
    },
    WaitingTid {
        target_tid: u64,
    },
    WaitingProcess {
        target_pid: u64,
    },
    /// Parked on an `EventState` via the scheduler WaitParker adapter.
    WaitingEvent,
    Zombie {
        exit_code: i32,
    },
}

impl TaskState {
    pub fn label(&self) -> &'static str {
        match self {
            TaskState::Ready => "READY",
            TaskState::Running => "RUN",
            TaskState::Sleeping { .. } => "SLEEP",
            TaskState::Parked { .. } => "PARK",
            TaskState::WaitingTid { .. } => "JOIN",
            TaskState::WaitingProcess { .. } => "WAIT",
            TaskState::WaitingEvent => "EVENT",
            TaskState::Zombie { .. } => "ZOMBIE",
        }
    }
}

pub struct Task {
    pub tid: u64,
    pub pid: u64,
    pub name: String,
    pub is_user: bool,
    pub state: TaskState,
    pub ctx: TaskContext,
    pub tf: TrapFrame,
    pub fp: FpContext,
    pub proc: Option<ProcessRef>,
    pub park_result: isize,
    pub kernel_stack_pa: u64, // 0 for boot/idle stack
    pub wait: WaitState,
    pub cancel: Arc<CancelToken>,
    /// Per-thread signal mask (bit `signo - 1`).
    pub sigmask: u32,
}

impl Drop for Task {
    fn drop(&mut self) {
        if self.kernel_stack_pa != 0 {
            buddy::free_frames(self.kernel_stack_pa, KERNEL_STACK_ORDER);
            self.kernel_stack_pa = 0;
        }
    }
}

#[derive(Clone, Debug)]
pub struct PsEntry {
    pub pid: u64,
    pub tid: u64,
    pub state: &'static str,
    pub kind: &'static str,
    pub sepc: usize,
    pub name: String,
}

struct Scheduler {
    initialized: bool,
    next_tid: u64,
    next_pid: u64,
    current_tid: u64,
    idle_tid: u64,
    tasks: BTreeMap<u64, Box<Task>>,
    ready_queue: VecDeque<u64>,
    /// FIFO park wait queue storing `(pid, uaddr, tid)`.
    park_waiters: VecDeque<(u64, u64, u64)>,
    /// Completed process exit codes awaiting collection.
    proc_exit_codes: BTreeMap<u64, i32>,
    /// Preemptive context-switch counter (for diagnostics & M1 gate verification).
    preempt_switches: u64,
    total_switches: u64,
}

impl Scheduler {
    const fn new() -> Self {
        Self {
            initialized: false,
            next_tid: 1,
            next_pid: 1,
            current_tid: 0,
            idle_tid: 0,
            tasks: BTreeMap::new(),
            ready_queue: VecDeque::new(),
            park_waiters: VecDeque::new(),
            proc_exit_codes: BTreeMap::new(),
            preempt_switches: 0,
            total_switches: 0,
        }
    }

    fn enqueue_ready(&mut self, tid: u64) {
        if tid == self.idle_tid {
            return;
        }
        if let Some(t) = self.tasks.get_mut(&tid) {
            if t.state != TaskState::Ready {
                t.state = TaskState::Ready;
                self.ready_queue.push_back(tid);
            }
        }
    }

    /// Wake tasks whose sleep/park/event deadline has expired.
    fn wake_due_tasks(&mut self, now_ticks: u64) {
        let now_ns = ticks_to_ns(now_ticks);
        let mut to_ready: Vec<u64> = Vec::new();
        let mut expired_parked: Vec<u64> = Vec::new();

        for (&tid, task) in self.tasks.iter_mut() {
            match task.state {
                TaskState::Sleeping { deadline_ticks } => {
                    if now_ticks >= deadline_ticks {
                        to_ready.push(tid);
                    }
                }
                TaskState::Parked {
                    deadline_ticks: Some(dl),
                    ..
                } => {
                    if now_ticks >= dl {
                        task.park_result = -errno::ETIMEDOUT as isize;
                        expired_parked.push(tid);
                        to_ready.push(tid);
                    }
                }
                TaskState::WaitingEvent => {
                    if task.wait.timeout_if_due(now_ns) {
                        to_ready.push(tid);
                    }
                }
                _ => {}
            }
        }

        if !expired_parked.is_empty() {
            self.park_waiters
                .retain(|&(_, _, wtid)| !expired_parked.contains(&wtid));
        }

        for tid in to_ready {
            self.enqueue_ready(tid);
        }
    }

    /// Issue a fresh generation-tagged wait token for `tid`.
    fn issue_wait_token(&mut self, tid: u64) -> Option<WaiterToken> {
        self.tasks.get_mut(&tid).map(|t| t.wait.issue_token())
    }

    fn finish_wait_token(&mut self, token: WaiterToken) {
        let (tid, _) = split_wait_token(token);
        if let Some(t) = self.tasks.get_mut(&tid) {
            t.wait.finish(token);
        }
    }

    /// Latch or deliver a wake for a generation-tagged token.  Safe to call
    /// from IRQ/notifier context (caller holds `SCHED.lock()`).
    fn wake_wait_token(&mut self, token: WaiterToken) -> bool {
        let (tid, _) = split_wait_token(token);
        let effect = match self.tasks.get_mut(&tid) {
            Some(task) => task.wait.wake(token, ParkOutcome::Woken),
            None => WakeEffect::Ignored,
        };
        match effect {
            WakeEffect::Ignored => false,
            WakeEffect::Latched => true,
            WakeEffect::Unblocked => {
                if let Some(task) = self.tasks.get_mut(&tid) {
                    if task.state != TaskState::Ready {
                        task.state = TaskState::Ready;
                        self.ready_queue.push_back(tid);
                    }
                }
                true
            }
        }
    }

    fn cancel_wait_token(&mut self, tid: u64) -> bool {
        let Some(task) = self.tasks.get_mut(&tid) else {
            return false;
        };
        task.wait.cancel()
    }

    fn wake_tid_waiters(&mut self, finished_tid: u64) {
        let mut to_wake = Vec::new();
        for (&tid, task) in self.tasks.iter() {
            if task.state
                == (TaskState::WaitingTid {
                    target_tid: finished_tid,
                })
            {
                to_wake.push(tid);
            }
        }
        for tid in to_wake {
            self.enqueue_ready(tid);
        }
    }

    fn wake_process_waiters(&mut self, finished_pid: u64) {
        let mut to_wake = Vec::new();
        for (&tid, task) in self.tasks.iter() {
            if task.state
                == (TaskState::WaitingProcess {
                    target_pid: finished_pid,
                })
            {
                to_wake.push(tid);
            }
        }
        for tid in to_wake {
            self.enqueue_ready(tid);
        }
    }

    /// Pick next task to run and return `(old_ctx_ptr, new_ctx_ptr)` if a switch is needed.
    fn pick_next(&mut self, preempted: bool) -> Option<(*mut TaskContext, *const TaskContext)> {
        let now = arch::rdtime();
        self.wake_due_tasks(now);

        let old_tid = self.current_tid;
        if let Some(old) = self.tasks.get_mut(&old_tid) {
            if old.state == TaskState::Running {
                if old_tid != self.idle_tid {
                    old.state = TaskState::Ready;
                    self.ready_queue.push_back(old_tid);
                } else {
                    old.state = TaskState::Ready;
                }
            }
        }

        let mut next_tid = self.idle_tid;
        while let Some(cand) = self.ready_queue.pop_front() {
            if let Some(t) = self.tasks.get(&cand) {
                if t.state == TaskState::Ready {
                    next_tid = cand;
                    break;
                }
            }
        }

        if let Some(next) = self.tasks.get_mut(&next_tid) {
            next.state = TaskState::Running;
        }
        self.current_tid = next_tid;

        if old_tid == next_tid {
            return None;
        }

        self.total_switches += 1;
        if preempted {
            self.preempt_switches += 1;
        }

        let old_ctx = &mut self.tasks.get_mut(&old_tid).unwrap().ctx as *mut TaskContext;
        let new_ctx = &self.tasks.get(&next_tid).unwrap().ctx as *const TaskContext;
        Some((old_ctx, new_ctx))
    }
}

static SCHED: IrqLock<Scheduler> = IrqLock::new(Scheduler::new());

pub fn preempt_switches() -> u64 {
    SCHED.lock().preempt_switches
}

pub fn total_switches() -> u64 {
    SCHED.lock().total_switches
}

/// Wake one scheduler wait token.  Callable from IRQ/notifier context: it
/// only takes the short scheduler critical section and never sleeps or does
/// I/O.
pub fn wake_token(token: WaiterToken) -> bool {
    SCHED.lock().wake_wait_token(token)
}

/// Dispatch all scheduler wakeups in a [`WakeBatch`] returned by
/// `EventState::notify`/`sync`.  Must be called after releasing the event
/// object lock; safe from IRQ/notifier context.
pub fn wake_batch(batch: WakeBatch) -> usize {
    if batch.is_empty() {
        return 0;
    }
    let mut sched = SCHED.lock();
    let mut woken = 0usize;
    for w in batch.iter() {
        if sched.wake_wait_token(w.token) {
            woken += 1;
        }
    }
    woken
}

static UART_RX_EVENTS: EventState = EventState::new();

/// Notify waiters after the UART IRQ handler drained at least one byte into
/// the software RX ring.
pub fn notify_uart_rx() {
    let batch = UART_RX_EVENTS.notify(EventMask::READABLE);
    if !batch.is_empty() {
        let _ = wake_batch(batch);
    }
}

/// Initialize the scheduler with the current boot context becoming the `idle` task (TID 0).
pub fn init() {
    global_mem_init();
    let mut sched = SCHED.lock();
    assert!(!sched.initialized, "task::init called twice");
    let idle = Box::new(Task {
        tid: 0,
        pid: 0,
        name: String::from("idle"),
        is_user: false,
        state: TaskState::Running,
        ctx: TaskContext::zeroed(),
        tf: TrapFrame::zeroed(),
        fp: FpContext::zeroed(),
        proc: None,
        park_result: 0,
        kernel_stack_pa: 0,
        wait: WaitState::new(0),
        cancel: Arc::new(CancelToken::new()),
        sigmask: 0,
    });
    sched.tasks.insert(0, idle);
    sched.current_tid = 0;
    sched.idle_tid = 0;
    sched.initialized = true;
}

/// Spawn a kernel task running `entry(arg)`.
pub fn spawn_kernel(name: &str, entry: extern "C" fn(usize) -> !, arg: usize) -> Result<u64, i32> {
    let stack_pa = buddy::alloc_zeroed_frames(KERNEL_STACK_ORDER).ok_or(-errno::ENOMEM)?;
    let stack_top = bsp::pa_to_phys_va(stack_pa) + KERNEL_STACK_BYTES;

    let mut sched = SCHED.lock();
    let tid = sched.next_tid;
    sched.next_tid += 1;

    let mut ctx = TaskContext::zeroed();
    ctx.ra = task_bootstrap_trampoline as *const () as usize;
    ctx.sp = stack_top & !15;
    ctx.s[0] = entry as usize;
    ctx.s[1] = arg;

    let task = Box::new(Task {
        tid,
        pid: 0,
        name: String::from(name),
        is_user: false,
        state: TaskState::Ready,
        ctx,
        tf: TrapFrame::zeroed(),
        fp: FpContext::zeroed(),
        proc: None,
        park_result: 0,
        kernel_stack_pa: stack_pa,
        wait: WaitState::new(tid),
        cancel: Arc::new(CancelToken::new()),
        sigmask: 0,
    });
    sched.tasks.insert(tid, task);
    sched.ready_queue.push_back(tid);
    Ok(tid)
}

/// Descriptor action applied to a spawned child's inherited descriptor table.
#[derive(Clone)]
pub enum SpawnFdAction {
    Close(i32),
    Dup2 {
        oldfd: i32,
        newfd: i32,
    },
    Open {
        newfd: i32,
        path: String,
        flags: u32,
        mode: u32,
    },
    /// Kernel-only action used by the shell to place an existing open-file
    /// description (e.g. a pipe end) into a child descriptor slot.
    Attach {
        newfd: i32,
        file: Arc<OpenFile>,
    },
}

/// Kernel-side spawn request (`posix_spawn`-style; no fork/COW).
pub struct SpawnRequest {
    pub path: String,
    pub argv: Vec<String>,
    /// `Some` passes an explicit environment; `None` inherits from parent/default.
    pub envp: Option<Vec<String>>,
    /// `Some` sets cwd; `None` inherits from parent/default.
    pub cwd: Option<String>,
    pub actions: Vec<SpawnFdAction>,
    /// Parent process whose non-cloexec FDs/env/cwd are inherited and which
    /// receives `SIGCHLD` when the child exits.  `None` for kernel-shell spawned
    /// processes (descriptor table starts with stdio consoles, parent_pid = 0).
    pub parent: Option<ProcessRef>,
}

/// Spawn a new user process from an `ET_EXEC` ELF path in `/rw` with `argv`. Returns `pid`.
pub fn spawn_elf(path: &str, argv: &[&str]) -> Result<u64, i32> {
    let req = SpawnRequest {
        path: String::from(path),
        argv: argv.iter().map(|s| String::from(*s)).collect(),
        envp: None,
        cwd: None,
        actions: Vec::new(),
        parent: None,
    };
    spawn_process(req)
}

/// Spawn a user process with explicit argv/env/cwd/fd actions and parent inheritance.
pub fn spawn_process(req: SpawnRequest) -> Result<u64, i32> {
    let parent_pid = match req.parent {
        Some(ref p) => p.lock().pid,
        None => 0,
    };
    let (mut fds, envp, cwd, caps) = if let Some(ref parent) = req.parent {
        let p = parent.lock();
        (
            p.fds.clone_inherited(),
            req.envp.clone().unwrap_or_else(|| p.envp.clone()),
            req.cwd.clone().unwrap_or_else(|| p.cwd.clone()),
            p.caps,
        )
    } else {
        (
            objects::default_console_fds(),
            req.envp.clone().unwrap_or_default(),
            req.cwd.clone().unwrap_or_else(|| String::from("/rw")),
            crate::errno::CAP_ALL,
        )
    };

    for action in &req.actions {
        match action {
            SpawnFdAction::Close(fd) => {
                let _old = fds.remove(*fd);
            }
            SpawnFdAction::Dup2 { oldfd, newfd } => {
                let (_fd, old) = fds.dup2_replacing(*oldfd, *newfd)?;
                drop(old);
            }
            SpawnFdAction::Open {
                newfd,
                path,
                flags,
                mode,
            } => {
                let (file, _rel, _inode) = objects::open_file(path, *flags, *mode)?;
                let old = fds.insert_at_replacing(*newfd, file, false)?;
                drop(old);
            }
            SpawnFdAction::Attach { newfd, file } => {
                let old = fds.insert_at_replacing(*newfd, Arc::clone(file), false)?;
                drop(old);
            }
        }
    }

    // Load ELF image before allocating the child's kernel stack / task slot.
    let elf_bytes = fs::read_all(&req.path)?;
    let argv_refs: Vec<&str> = req.argv.iter().map(|s| s.as_str()).collect();
    let loaded = elf::load_et_exec(&elf_bytes, &argv_refs)?;

    let stack_pa = buddy::alloc_zeroed_frames(KERNEL_STACK_ORDER).ok_or(-errno::ENOMEM)?;
    let kstack_top = bsp::pa_to_phys_va(stack_pa) + KERNEL_STACK_BYTES;

    let mut sched = SCHED.lock();
    let pid = sched.next_pid;
    sched.next_pid += 1;
    let tid = sched.next_tid;
    sched.next_tid += 1;

    let proc_name = match req.path.rfind('/') {
        Some(i) => String::from(&req.path[i + 1..]),
        None => req.path.clone(),
    };

    let mut stack_slots = Vec::new();
    stack_slots.push(StackSlot {
        slot_base: loaded.stack_slot_base,
        guard_end: loaded.stack_slot_base + bsp::USER_STACK_GUARD_SIZE,
        slot_top: loaded.stack_slot_top,
    });

    let space = AddressSpace::from_loaded_user_space(loaded.space);
    let fd_limit = fds.limit();
    let limits = MemoryLimits {
        max_fds: Some(fd_limit),
        ..MemoryLimits::unlimited()
    };
    let mut account = ProcessAccount::new(pid, limits);
    account.sync_from_space(&space, fds.len());
    let proc = Arc::new(IrqLock::new(ProcessInner {
        pid,
        name: proc_name.clone(),
        space,
        account,
        stack_slots,
        next_stack_slot: 1,
        fds,
        killed: false,
        wait_cancel: Arc::new(CancelToken::new()),
        exit_code: None,
        live_threads: 1,
        main_tid: tid,
        thread_tids: alloc::vec![tid],
        parent_pid,
        pending_signals: 0,
        sig_actions: BTreeMap::new(),
        child_events: Arc::new(EventState::new()),
        cwd,
        envp,
        caps,
    }));
    proc.lock().sync_account();

    let mut tf = TrapFrame::zeroed();
    tf.sepc = loaded.entry_va as usize;
    tf.regs[2] = loaded.initial_sp as usize; // sp
    tf.regs[10] = loaded.argc; // a0 = argc
    tf.regs[11] = loaded.argv_va as usize; // a1 = argv
    tf.sstatus = SSTATUS_SPIE | SSTATUS_FS_CLEAN;

    let mut ctx = TaskContext::zeroed();
    ctx.ra = task_bootstrap_trampoline as *const () as usize;
    ctx.sp = kstack_top & !15;
    ctx.s[0] = user_thread_entry as *const () as usize;
    ctx.s[1] = tid as usize;

    let task = Box::new(Task {
        tid,
        pid,
        name: proc_name,
        is_user: true,
        state: TaskState::Ready,
        ctx,
        tf,
        fp: FpContext::zeroed(),
        proc: Some(proc.clone()),
        park_result: 0,
        kernel_stack_pa: stack_pa,
        wait: WaitState::new(tid),
        cancel: proc.lock().wait_cancel.clone(),
        sigmask: 0,
    });

    sched.tasks.insert(tid, task);
    sched.ready_queue.push_back(tid);
    Ok(pid)
}

/// Spawn an additional user thread inside the current process (`SYS_THREAD_CREATE`).
pub fn spawn_user_thread(entry_va: u64, arg: usize) -> Result<u64, i32> {
    if entry_va < PAGE_SIZE as u64 || entry_va > bsp::USER_VA_MAX {
        return Err(-errno::EINVAL);
    }
    let proc = current_process().ok_or(-errno::EINVAL)?;
    let proc_cancel = proc.lock().wait_cancel.clone();
    let (pid, proc_name, user_sp, stack_slot) = {
        let mut p = proc.lock();
        if p.killed {
            return Err(-errno::ESRCH);
        }
        let (slot, sp) = p.alloc_stack_slot()?;
        p.live_threads += 1;
        (p.pid, p.name.clone(), sp, slot)
    };

    let stack_pa = match buddy::alloc_zeroed_frames(KERNEL_STACK_ORDER) {
        Some(pa) => pa,
        None => {
            // Roll back the eagerly mapped stack pages and slot metadata.
            let mut p = proc.lock();
            p.live_threads -= 1;
            let init_bytes = (bsp::USER_STACK_INIT_PAGES * PAGE_SIZE) as u64;
            let mut alloc = BuddyFrameAllocator;
            let _ = p
                .space
                .munmap(stack_slot.slot_top - init_bytes, init_bytes, &mut alloc);
            if p.stack_slots
                .last()
                .map(|s| s.slot_base == stack_slot.slot_base)
                .unwrap_or(false)
            {
                p.stack_slots.pop();
                p.next_stack_slot = p.next_stack_slot.saturating_sub(1);
            }
            p.sync_account();
            return Err(-errno::ENOMEM);
        }
    };
    let kstack_top = bsp::pa_to_phys_va(stack_pa) + KERNEL_STACK_BYTES;

    let mut sched = SCHED.lock();
    let tid = sched.next_tid;
    sched.next_tid += 1;
    proc.lock().thread_tids.push(tid);

    let mut tf = TrapFrame::zeroed();
    tf.sepc = entry_va as usize;
    tf.regs[2] = user_sp as usize;
    tf.regs[10] = arg; // a0 = arg
    tf.sstatus = SSTATUS_SPIE | SSTATUS_FS_CLEAN;

    let mut ctx = TaskContext::zeroed();
    ctx.ra = task_bootstrap_trampoline as *const () as usize;
    ctx.sp = kstack_top & !15;
    ctx.s[0] = user_thread_entry as *const () as usize;
    ctx.s[1] = tid as usize;

    let mut tname = proc_name;
    tname.push_str("/t");

    let task = Box::new(Task {
        tid,
        pid,
        name: tname,
        is_user: true,
        state: TaskState::Ready,
        ctx,
        tf,
        fp: FpContext::zeroed(),
        proc: Some(proc),
        park_result: 0,
        kernel_stack_pa: stack_pa,
        wait: WaitState::new(tid),
        cancel: proc_cancel,
        sigmask: 0,
    });

    sched.tasks.insert(tid, task);
    sched.ready_queue.push_back(tid);
    Ok(tid)
}

pub fn current_tid() -> u64 {
    SCHED.lock().current_tid
}

pub fn current_pid() -> u64 {
    let sched = SCHED.lock();
    sched
        .tasks
        .get(&sched.current_tid)
        .map(|t| t.pid)
        .unwrap_or(0)
}

pub fn current_process() -> Option<ProcessRef> {
    let sched = SCHED.lock();
    sched
        .tasks
        .get(&sched.current_tid)
        .and_then(|t| t.proc.clone())
}

/// Trigger a safe-point schedule switch (`preempted = true` when invoked from a 4 ms timer tick).
pub fn schedule_inner(preempted: bool) {
    let prev_sie = arch::irq_disable();
    let pair = {
        let mut sched = SCHED.lock();
        sched.pick_next(preempted)
    };
    if let Some((old_ctx, new_ctx)) = pair {
        // Keep the current Sv39 root across kernel-only/context switches:
        // every user page table shares the kernel upper-half mappings, and
        // `user_thread_entry` switches to the target process root immediately
        // before entering U-mode.  This avoids flushing the user TLB every
        // time a user task briefly parks for netd/PageFS I/O.  Roots are still
        // switched back to the kernel root before destruction.
        unsafe {
            switch_context(old_ctx, new_ctx);
        }
    }
    arch::irq_restore(prev_sie);
}

pub fn yield_now() {
    schedule_inner(false);
}

pub fn preempt_yield() {
    schedule_inner(true);
}

/// Sleep until monotonic `deadline_ns` (nanoseconds since boot).
pub fn sleep_until_ns(deadline_ns: u64) {
    let deadline_ticks = ns_to_ticks(deadline_ns);
    if arch::rdtime() >= deadline_ticks {
        return;
    }
    let prev_sie = arch::irq_disable();
    {
        let mut sched = SCHED.lock();
        let tid = sched.current_tid;
        if let Some(t) = sched.tasks.get_mut(&tid) {
            t.state = TaskState::Sleeping { deadline_ticks };
        }
    }
    schedule_inner(false);
    arch::irq_restore(prev_sie);
}

/// Block current task until the UART RX ring has at least one byte.
///
/// Uses `UART_RX_EVENTS` + the kernel WaitParker; the IRQ handler notifies
/// the event after draining the hardware FIFO.  Returns `0` if the task is
/// canceled/killed so the caller can return to its exit check.
pub fn wait_uart_rx() -> u8 {
    loop {
        if let Some(b) = uart::try_pop_rx() {
            return b;
        }
        // Clear the sticky readability bit and re-check atomically with
        // respect to the IRQ handler; a byte arriving afterwards notifies the
        // event again (sticky bit + wake latch) so no wakeup is lost.
        let prev_sie = arch::irq_disable();
        UART_RX_EVENTS.clear(EventMask::READABLE);
        let got = uart::try_pop_rx();
        arch::irq_restore(prev_sie);
        if let Some(b) = got {
            return b;
        }
        match wait_events_current(&UART_RX_EVENTS, EventMask::READABLE, Deadline::Infinite) {
            Ok(_) => {}
            Err(WaitError::Canceled) => return 0,
            Err(WaitError::TimedOut) => {}
        }
    }
}

/// Scheduler WaitParker adapter used by `EventState::wait_events`.
struct KernelWaitParker {
    token: WaiterToken,
}

impl WaitParker for KernelWaitParker {
    fn token(&self) -> WaiterToken {
        self.token
    }

    fn now(&self) -> u64 {
        monotonic_ns()
    }

    fn park(&mut self, request: ParkRequest<'_>) -> ParkOutcome {
        let prev_sie = arch::irq_disable();
        let outcome = loop {
            let now_ns = ticks_to_ns(arch::rdtime());
            let canceled = request.cancel.is_canceled();
            let decision = {
                let mut sched = SCHED.lock();
                let tid = split_wait_token(self.token).0;
                match sched.tasks.get_mut(&tid) {
                    None => Some(ParkOutcome::Canceled),
                    Some(task) => match task.wait.decide_park(
                        self.token,
                        request.waiter_id,
                        request.deadline,
                        now_ns,
                        canceled,
                    ) {
                        Some(outcome) => Some(outcome),
                        None => {
                            task.state = TaskState::WaitingEvent;
                            None
                        }
                    },
                }
            };
            if let Some(outcome) = decision {
                break outcome;
            }
            // Sleep until `scheduler.wake(token)`, timer deadline expiry, or
            // kill/cancel makes us runnable again.
            schedule_inner(false);
        };
        arch::irq_restore(prev_sie);
        outcome
    }
}

struct CurrentCancel(Arc<CancelToken>);

impl Cancel for CurrentCancel {
    fn is_canceled(&self) -> bool {
        self.0.is_canceled()
    }
}

fn wait_events_inner(
    events: &EventState,
    mask: EventMask,
    deadline: Deadline,
    cancel: &dyn Cancel,
) -> Result<EventMask, WaitError> {
    let (token, cancel_arc) = {
        let mut sched = SCHED.lock();
        let tid = sched.current_tid;
        let Some(token) = sched.issue_wait_token(tid) else {
            return Err(WaitError::Canceled);
        };
        let cancel_arc = sched
            .tasks
            .get(&tid)
            .map(|t| t.cancel.clone())
            .ok_or(WaitError::Canceled)?;
        (token, cancel_arc)
    };
    let mut parker = KernelWaitParker { token };
    // `cancel` is either the current process/thread cancel token or a
    // never-cancel policy; keep the Arc alive for the whole wait.
    let _keep_alive = cancel_arc;
    let result = events.wait_events(mask, deadline, cancel, &mut parker);
    let mut sched = SCHED.lock();
    sched.finish_wait_token(token);
    result
}

/// Wait on `events` from the current task using the kernel scheduler
/// WaitParker.  Process kill/cancel wakes the wait and returns
/// `Err(WaitError::Canceled)` (callers map that to `-EINTR`).
pub fn wait_events_current(
    events: &EventState,
    mask: EventMask,
    deadline: Deadline,
) -> Result<EventMask, WaitError> {
    let cancel = {
        let sched = SCHED.lock();
        let tid = sched.current_tid;
        sched
            .tasks
            .get(&tid)
            .map(|t| t.cancel.clone())
            .ok_or(WaitError::Canceled)?
    };
    let holder = CurrentCancel(cancel);
    wait_events_inner(events, mask, deadline, &holder)
}

/// Like [`wait_events_current`], but ignores process kill/cancel predicate
/// (used by kernel-internal admission gates that must keep accounting
/// balanced).  A one-shot scheduler cancel latch can still make the wait
/// return `Canceled`; callers should retry in that case.
pub fn wait_events_current_ignoring_cancel(
    events: &EventState,
    mask: EventMask,
    deadline: Deadline,
) -> Result<EventMask, WaitError> {
    let never = NeverCancel;
    wait_events_inner(events, mask, deadline, &never)
}

/// Wait on multiple event objects from the current task (used by `poll`).
///
/// Returns a bitmap of ready target indices; each wait registration is removed
/// on every exit path by [`wait_on_many`].  Process kill/cancel returns
/// `Err(WaitError::Canceled)`.
pub fn wait_events_current_multi(
    targets: &[(&EventState, EventMask)],
    deadline: Deadline,
) -> Result<u64, WaitError> {
    let (token, cancel_arc) = {
        let mut sched = SCHED.lock();
        let tid = sched.current_tid;
        let Some(token) = sched.issue_wait_token(tid) else {
            return Err(WaitError::Canceled);
        };
        let cancel_arc = sched
            .tasks
            .get(&tid)
            .map(|t| t.cancel.clone())
            .ok_or(WaitError::Canceled)?;
        (token, cancel_arc)
    };
    let mut parker = KernelWaitParker { token };
    let holder = CurrentCancel(cancel_arc);
    let result = wait_on_many(targets, deadline, &holder, &mut parker);
    let mut sched = SCHED.lock();
    sched.finish_wait_token(token);
    result
}

/// Atomic `park(uaddr, expected, deadline_ns)`.
/// Value comparison and wait-queue insertion occur in the same `SIE = 0` critical section,
/// guaranteeing single-winner resolution across `wake`, timeout, and process kill.
pub fn sys_park(uaddr: u64, expected: u32, deadline_ns: u64) -> isize {
    let proc = match current_process() {
        Some(p) => p,
        None => return -errno::EINVAL as isize,
    };

    // Pre-fault `uaddr` (including static mutexes in FileVma!) while interrupts are enabled.
    if let Err(e) = ensure_user_range(&proc, uaddr, 4, false) {
        return e as isize;
    }

    let prev_sie = arch::irq_disable();
    // The pre-fault above mapped `uaddr`; atomically check *uaddr == expected with SIE=0.
    let actual = {
        let p = proc.lock();
        match p.space.load_user_u32_atomic(uaddr) {
            Ok(v) => v,
            Err(e) => {
                arch::irq_restore(prev_sie);
                return e as isize;
            }
        }
    };

    if actual != expected {
        arch::irq_restore(prev_sie);
        return -errno::EAGAIN as isize;
    }

    let deadline_ticks = if deadline_ns == 0 {
        None
    } else {
        let dl = ns_to_ticks(deadline_ns);
        if arch::rdtime() >= dl {
            arch::irq_restore(prev_sie);
            return -errno::ETIMEDOUT as isize;
        }
        Some(dl)
    };

    {
        let mut sched = SCHED.lock();
        let tid = sched.current_tid;
        let pid = sched.tasks.get(&tid).map(|t| t.pid).unwrap_or(0);
        if let Some(t) = sched.tasks.get_mut(&tid) {
            t.park_result = 0;
            t.state = TaskState::Parked {
                pid,
                uaddr,
                deadline_ticks,
            };
            sched.park_waiters.push_back((pid, uaddr, tid));
        }
    }

    schedule_inner(false);

    let res = {
        let sched = SCHED.lock();
        sched
            .tasks
            .get(&sched.current_tid)
            .map(|t| t.park_result)
            .unwrap_or(0)
    };
    arch::irq_restore(prev_sie);
    res
}

/// Atomic `wake(uaddr, max_count)`. Returns number of woken threads.
pub fn sys_wake(uaddr: u64, max_count: u32) -> isize {
    if max_count == 0 {
        return 0;
    }
    let pid = current_pid();
    let mut sched = SCHED.lock();
    let mut woken = 0u32;
    let mut kept = VecDeque::with_capacity(sched.park_waiters.len());

    while let Some((wpid, wuaddr, wtid)) = sched.park_waiters.pop_front() {
        if woken < max_count && wpid == pid && wuaddr == uaddr {
            if let Some(t) = sched.tasks.get_mut(&wtid) {
                if matches!(t.state, TaskState::Parked { .. }) {
                    t.park_result = 0;
                    t.state = TaskState::Ready;
                    sched.ready_queue.push_back(wtid);
                    woken += 1;
                    continue;
                }
            }
        }
        kept.push_back((wpid, wuaddr, wtid));
    }
    sched.park_waiters = kept;
    woken as isize
}

/// Join a sibling user thread within the same process (`SYS_THREAD_JOIN`).
pub fn join_thread(target_tid: u64) -> Result<i32, i32> {
    let my_pid = current_pid();
    let my_tid = current_tid();
    if target_tid == my_tid {
        return Err(-errno::EINVAL);
    }

    loop {
        let prev_sie = arch::irq_disable();
        let outcome = {
            let mut sched = SCHED.lock();
            match sched.tasks.get(&target_tid) {
                None => Err(-errno::ESRCH),
                Some(t) if t.pid != my_pid => Err(-errno::ESRCH),
                Some(t) => match t.state {
                    TaskState::Zombie { exit_code } => {
                        // Reap the joined child thread (never drop main_tid until process reap).
                        let is_main = t
                            .proc
                            .as_ref()
                            .map(|p| p.lock().main_tid == target_tid)
                            .unwrap_or(false);
                        let removed = if !is_main {
                            sched.tasks.remove(&target_tid)
                        } else {
                            None
                        };
                        Ok(Some((exit_code, removed)))
                    }
                    _ => {
                        if let Some(cur) = sched.tasks.get_mut(&my_tid) {
                            cur.state = TaskState::WaitingTid { target_tid };
                        }
                        Ok(None)
                    }
                },
            }
        };

        match outcome {
            Err(e) => {
                arch::irq_restore(prev_sie);
                return Err(e);
            }
            Ok(Some((code, removed))) => {
                arch::irq_restore(prev_sie);
                drop(removed);
                return Ok(code);
            }
            Ok(None) => {
                schedule_inner(false);
                arch::irq_restore(prev_sie);
            }
        }
    }
}

/// Mark all threads of process `pid` killed and wake any blocked threads so they exit cleanly.
pub fn kill_process(pid: u64, exit_code: i32) -> Result<(), i32> {
    let mut sched = SCHED.lock();
    let mut found_proc: Option<ProcessRef> = None;
    let mut tids_to_wake = Vec::new();

    for (&tid, task) in sched.tasks.iter_mut() {
        if task.pid == pid {
            if found_proc.is_none() {
                found_proc = task.proc.clone();
            }
            match task.state {
                TaskState::WaitingEvent => {
                    task.park_result = -errno::EINTR as isize;
                    if task.wait.cancel() {
                        tids_to_wake.push(tid);
                    }
                }
                TaskState::Sleeping { .. }
                | TaskState::Parked { .. }
                | TaskState::WaitingTid { .. }
                | TaskState::WaitingProcess { .. } => {
                    task.park_result = -errno::EINTR as isize;
                    tids_to_wake.push(tid);
                }
                _ => {}
            }
        }
    }

    let proc = found_proc.ok_or(-errno::ESRCH)?;
    {
        let mut p = proc.lock();
        p.killed = true;
        p.wait_cancel.cancel();
        if p.exit_code.is_none() {
            p.exit_code = Some(exit_code);
        }
    }
    sched.park_waiters.retain(|&(wpid, _, _)| wpid != pid);
    for tid in tids_to_wake {
        sched.enqueue_ready(tid);
    }
    Ok(())
}

/// Wait for all threads of user process `pid` to exit, reap its tasks/stacks/address space,
/// and return its exit code.
pub fn wait_process(pid: u64) -> Result<i32, i32> {
    loop {
        let prev_sie = arch::irq_disable();
        let status = {
            let mut sched = SCHED.lock();
            let mut any_task = false;
            let mut all_zombie = true;
            let mut fallback_code = 0i32;
            let mut proc_ref: Option<ProcessRef> = None;

            for task in sched.tasks.values() {
                if task.pid == pid {
                    any_task = true;
                    if proc_ref.is_none() {
                        proc_ref = task.proc.clone();
                    }
                    match task.state {
                        TaskState::Zombie { exit_code } => {
                            fallback_code = exit_code;
                        }
                        _ => {
                            all_zombie = false;
                        }
                    }
                }
            }

            if !any_task {
                if let Some(code) = sched.proc_exit_codes.remove(&pid) {
                    Ok(Some((code, Vec::new(), None)))
                } else {
                    Err(-errno::ESRCH)
                }
            } else if all_zombie {
                let final_code = proc_ref
                    .as_ref()
                    .and_then(|p| p.lock().exit_code)
                    .or_else(|| sched.proc_exit_codes.remove(&pid))
                    .unwrap_or(fallback_code);
                let my_tid = sched.current_tid;
                let to_reap: Vec<u64> = sched
                    .tasks
                    .iter()
                    .filter(|&(&tid, t)| t.pid == pid && tid != my_tid)
                    .map(|(&tid, _)| tid)
                    .collect();
                let mut reaped_tasks = Vec::with_capacity(to_reap.len());
                for tid in to_reap {
                    if let Some(t) = sched.tasks.remove(&tid) {
                        reaped_tasks.push(t);
                    }
                }
                sched.park_waiters.retain(|&(wpid, _, _)| wpid != pid);
                sched.proc_exit_codes.remove(&pid);
                Ok(Some((final_code, reaped_tasks, proc_ref)))
            } else {
                let my_tid = sched.current_tid;
                if let Some(cur) = sched.tasks.get_mut(&my_tid) {
                    cur.state = TaskState::WaitingProcess { target_pid: pid };
                }
                Ok(None)
            }
        };

        match status {
            Err(e) => {
                arch::irq_restore(prev_sie);
                return Err(e);
            }
            Ok(Some((code, reaped_tasks, proc_ref))) => {
                // Drop reaped tasks & ProcessInner AFTER releasing SCHED.lock() and restoring SIE
                // so `fs::close` / `release_flocks_for_pid` can safely perform ext2 TCP I/O!
                arch::irq_restore(prev_sie);
                drop(reaped_tasks);
                drop(proc_ref);
                return Ok(code);
            }
            Ok(None) => {
                schedule_inner(false);
                arch::irq_restore(prev_sie);
            }
        }
    }
}

/// Wait for a child of `parent_pid` to exit and reap it.
///
/// `target_pid == u64::MAX` waits for any child; otherwise only that child.
/// Returns `Ok(None)` for `WNOHANG` when children exist but none have exited,
/// and `Err(-ECHILD)` when there is no matching child.  The parent waits on its
/// `child_events` queue (`SIGCHLD`) so exit notifications are event-driven and
/// a pending kill/signal wakes the wait with `Err(-EINTR)`.
pub fn wait_child(
    parent_pid: u64,
    target_pid: u64,
    nohang: bool,
) -> Result<Option<(u64, i32)>, i32> {
    let parent = current_process().ok_or(-errno::EINVAL)?;
    let events = parent.lock().child_events.clone();

    loop {
        events.clear(EventMask::SIGCHLD);
        let mut reaped_tasks: Vec<Box<Task>> = Vec::new();
        let mut found: Option<(u64, i32)> = None;
        let mut exit_err = false;
        {
            let mut sched = SCHED.lock();
            // Discover this parent's children (one ProcessInner may own several threads).
            let mut child_pids: Vec<u64> = Vec::new();
            for t in sched.tasks.values() {
                if t.pid == parent_pid || !t.is_user {
                    continue;
                }
                if let Some(ref p) = t.proc {
                    if p.lock().parent_pid == parent_pid && !child_pids.contains(&t.pid) {
                        child_pids.push(t.pid);
                    }
                }
            }
            if target_pid == u64::MAX {
                if child_pids.is_empty() {
                    exit_err = true;
                }
            } else if !child_pids.contains(&target_pid) {
                exit_err = true;
            }
            if !exit_err {
                let candidates: Vec<u64> = if target_pid == u64::MAX {
                    child_pids
                } else {
                    alloc::vec![target_pid]
                };
                for cpid in candidates {
                    let tids: Vec<u64> = sched
                        .tasks
                        .iter()
                        .filter(|(_, t)| t.pid == cpid)
                        .map(|(&tid, _)| tid)
                        .collect();
                    if tids.is_empty() {
                        if let Some(code) = sched.proc_exit_codes.remove(&cpid) {
                            found = Some((cpid, code));
                            break;
                        }
                        continue;
                    }
                    let all_zombie = tids.iter().all(|tid| {
                        matches!(
                            sched.tasks.get(tid).map(|t| &t.state),
                            Some(TaskState::Zombie { .. })
                        )
                    });
                    if !all_zombie {
                        continue;
                    }
                    let mut code = 0i32;
                    let mut have_code = false;
                    if let Some(t) = sched.tasks.get(&tids[0]) {
                        if let Some(ref p) = t.proc {
                            if let Some(c) = p.lock().exit_code {
                                code = c;
                                have_code = true;
                            }
                        }
                    }
                    if !have_code {
                        for tid in &tids {
                            if let Some(TaskState::Zombie { exit_code }) =
                                sched.tasks.get(tid).map(|t| t.state)
                            {
                                code = exit_code;
                                break;
                            }
                        }
                    }
                    let my_tid = sched.current_tid;
                    for tid in tids {
                        if tid != my_tid {
                            if let Some(t) = sched.tasks.remove(&tid) {
                                reaped_tasks.push(t);
                            }
                        }
                    }
                    sched.park_waiters.retain(|&(wpid, _, _)| wpid != cpid);
                    sched.proc_exit_codes.remove(&cpid);
                    found = Some((cpid, code));
                    break;
                }
            }
        }
        drop(reaped_tasks);
        if exit_err {
            return Err(-errno::ECHILD);
        }
        if let Some(pair) = found {
            return Ok(Some(pair));
        }
        if nohang {
            return Ok(None);
        }
        match wait_events_current(&events, EventMask::SIGCHLD, Deadline::Infinite) {
            Ok(_) => continue,
            Err(WaitError::Canceled) => return Err(-errno::EINTR),
            Err(WaitError::TimedOut) => continue,
        }
    }
}

/// Interrupt tasks of process `pid` so they return to U-mode (or wake from a
/// blocking syscall) to observe a pending signal.  Does not permanently kill.
fn interrupt_process_tasks(pid: u64) -> usize {
    let mut sched = SCHED.lock();
    let mut tids_to_wake = Vec::new();
    for (&tid, task) in sched.tasks.iter_mut() {
        if task.pid != pid || !task.is_user {
            continue;
        }
        match task.state {
            TaskState::WaitingEvent => {
                if task.wait.cancel() {
                    tids_to_wake.push(tid);
                }
            }
            TaskState::Sleeping { .. }
            | TaskState::Parked { .. }
            | TaskState::WaitingTid { .. }
            | TaskState::WaitingProcess { .. } => {
                task.park_result = -errno::EINTR as isize;
                tids_to_wake.push(tid);
            }
            _ => {}
        }
    }
    let n = tids_to_wake.len();
    for tid in tids_to_wake {
        sched.enqueue_ready(tid);
    }
    n
}

/// Send a signal to a user process (`SIGKILL`/`SIGTERM`/`SIGCHLD` plus any
/// user-registered handler).  Default actions terminate with `-sig` for
/// `SIGTERM`/`SIGKILL`, ignore `SIGCHLD`; a user handler becomes pending and
/// wakes all blocked waits with `EINTR` so the handler runs on return to U-mode.
pub fn kill_pid(pid: u64, sig: u32) -> Result<(), i32> {
    if pid == 0 || sig > 64 {
        return Err(-errno::EINVAL);
    }
    let target = {
        let sched = SCHED.lock();
        let mut found: Option<ProcessRef> = None;
        for t in sched.tasks.values() {
            if t.pid == pid && t.is_user {
                found = t.proc.clone();
                break;
            }
        }
        found
    };
    let Some(target_proc) = target else {
        return Err(-errno::ESRCH);
    };
    if sig == 0 {
        return Ok(());
    }
    let action = target_proc
        .lock()
        .sig_actions
        .get(&sig)
        .copied()
        .unwrap_or(SigAction {
            handler: 0,
            restorer: 0,
            flags: 0,
            mask: 0,
        });
    if sig == 9 {
        // SIGKILL cannot be caught, blocked or ignored.
        return kill_process(pid, -(sig as i32));
    }
    if action.handler == 1 {
        // SIG_IGN
        return Ok(());
    }
    if action.handler == 0 {
        // Default action.
        if sig == 15 || sig == 17 {
            if sig == 17 {
                return Ok(());
            }
            return kill_process(pid, -(sig as i32));
        }
        return kill_process(pid, -(sig as i32));
    }
    // User handler pending; interrupt any blocked syscall (EINTR) so the task
    // returns to the user-mode entry loop where the signal is delivered.
    {
        let mut p = target_proc.lock();
        if p.killed {
            return Ok(());
        }
        p.pending_signals |= 1u32 << (sig - 1);
    }
    let _ = interrupt_process_tasks(pid);
    Ok(())
}

/// Read the current task's per-thread signal mask.
pub fn current_sigmask() -> u32 {
    let sched = SCHED.lock();
    sched
        .tasks
        .get(&sched.current_tid)
        .map(|t| t.sigmask)
        .unwrap_or(0)
}

/// Apply `sigprocmask(how, set)` to the current task; returns the old mask.
/// `how`: 0 = SIG_BLOCK, 1 = SIG_UNBLOCK, 2 = SIG_SETMASK.
pub fn update_sigmask(how: u32, set: u32) -> Result<u32, i32> {
    let mut sched = SCHED.lock();
    let tid = sched.current_tid;
    let task = sched.tasks.get_mut(&tid).ok_or(-errno::EINVAL)?;
    let old = task.sigmask;
    let mut next = match how {
        0 => old | set,
        1 => old & !set,
        2 => set,
        _ => return Err(-errno::EINVAL),
    };
    // SIGKILL cannot be blocked.
    next &= !(1u32 << (9 - 1));
    task.sigmask = next;
    Ok(old)
}

/// Set the current task's mask directly (used by `sigreturn`).
pub fn set_current_sigmask(mask: u32) {
    let mut sched = SCHED.lock();
    let tid = sched.current_tid;
    if let Some(task) = sched.tasks.get_mut(&tid) {
        task.sigmask = mask & !(1u32 << (9 - 1));
    }
}

/// Deliver at most one pending catchable signal to the current user task by
/// building a `SignalFrameAbi` on the user stack and redirecting the trap frame
/// to the registered handler.  Must be called with `proc` unlocked, just before
/// re-entering U-mode.  Returns `true` if `tf` was modified.
pub fn deliver_pending_signal(proc: &ProcessRef, tf: &mut TrapFrame, fp: &FpContext) -> bool {
    let mask = current_sigmask();
    let (sig, action) = {
        let p = proc.lock();
        let deliverable = p.pending_signals & !mask;
        if deliverable == 0 {
            return false;
        }
        let idx = deliverable.trailing_zeros();
        let sig = idx + 1;
        let action = p.sig_actions.get(&sig).copied().unwrap_or(SigAction {
            handler: 0,
            restorer: 0,
            flags: 0,
            mask: 0,
        });
        (sig, action)
    };
    if action.handler == 0 || action.handler == 1 {
        let mut p = proc.lock();
        p.pending_signals &= !(1u32 << (sig - 1));
        return false;
    }
    let old_sp = tf.regs[2] as u64;
    let frame_size = core::mem::size_of::<crate::syscall::SignalFrameAbi>() as u64;
    if old_sp < frame_size.saturating_add(4096) {
        let mut p = proc.lock();
        p.pending_signals &= !(1u32 << (sig - 1));
        p.killed = true;
        if p.exit_code.is_none() {
            p.exit_code = Some(-errno::EFAULT);
        }
        return false;
    }
    let frame_addr = (old_sp - frame_size) & !15u64;
    let new_sp = frame_addr.saturating_sub(16) & !15u64;
    let mut frame = crate::syscall::SignalFrameAbi {
        magic: crate::syscall::FRAME_MAGIC,
        signo: sig as u64,
        saved_mask: mask as u64,
        regs: [0; 32],
        sepc: tf.sepc as u64,
        sstatus: tf.sstatus as u64,
        fp_f: fp.f,
        fcsr: fp.fcsr,
        _pad: 0,
    };
    for i in 0..32 {
        frame.regs[i] = tf.regs[i] as u64;
    }
    if ensure_user_range(proc, frame_addr, frame_size as usize, true).is_err() {
        let mut p = proc.lock();
        p.pending_signals &= !(1u32 << (sig - 1));
        p.killed = true;
        if p.exit_code.is_none() {
            p.exit_code = Some(-errno::EFAULT);
        }
        return false;
    }
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&frame as *const crate::syscall::SignalFrameAbi) as *const u8,
            frame_size as usize,
        )
    };
    if proc.lock().space.copy_to_user(frame_addr, bytes).is_err() {
        let mut p = proc.lock();
        p.pending_signals &= !(1u32 << (sig - 1));
        p.killed = true;
        if p.exit_code.is_none() {
            p.exit_code = Some(-errno::EFAULT);
        }
        return false;
    }
    {
        let mut p = proc.lock();
        p.pending_signals &= !(1u32 << (sig - 1));
    }
    let new_mask = (mask | action.mask | (1u32 << (sig - 1))) & !(1u32 << (9 - 1));
    set_current_sigmask(new_mask);
    tf.sepc = action.handler as usize;
    tf.regs[2] = new_sp as usize;
    tf.regs[1] = action.restorer as usize;
    tf.regs[10] = sig as usize;
    tf.regs[11] = frame_addr as usize;
    true
}

/// Reap any fully-exited background user processes so they don't linger as zombies.
pub fn reap_finished_processes() -> usize {
    let mut reaped = 0usize;
    let mut reaped_tasks: Vec<Box<Task>> = Vec::new();
    {
        let mut sched = SCHED.lock();
        let cur_tid = sched.current_tid;
        let mut pids: Vec<u64> = Vec::new();
        for t in sched.tasks.values() {
            if t.pid != 0 && !pids.contains(&t.pid) {
                pids.push(t.pid);
            }
        }
        for pid in pids {
            // Don't reap if someone is actively WaitingProcess on it or if it still
            // has a living parent process that will collect it with `wait`.
            let has_waiter = sched
                .tasks
                .values()
                .any(|t| t.state == TaskState::WaitingProcess { target_pid: pid });
            if has_waiter {
                continue;
            }
            let mut has_live_parent = false;
            for t in sched.tasks.values() {
                if t.pid == pid && t.is_user {
                    if let Some(ref p) = t.proc {
                        let ppid = p.lock().parent_pid;
                        if ppid != 0 && sched.tasks.values().any(|pt| pt.pid == ppid && pt.is_user)
                        {
                            has_live_parent = true;
                        }
                    }
                    break;
                }
            }
            if has_live_parent {
                continue;
            }
            let all_zombie = sched
                .tasks
                .values()
                .filter(|t| t.pid == pid)
                .all(|t| matches!(t.state, TaskState::Zombie { .. }));
            if all_zombie {
                let tids: Vec<u64> = sched
                    .tasks
                    .iter()
                    .filter(|&(&tid, t)| t.pid == pid && tid != cur_tid)
                    .map(|(&tid, _)| tid)
                    .collect();
                for tid in tids {
                    if let Some(t) = sched.tasks.remove(&tid) {
                        reaped_tasks.push(t);
                    }
                }
                sched.proc_exit_codes.remove(&pid);
                reaped += 1;
            }
        }
    }
    // Drop reaped tasks outside SCHED.lock() so `ProcessInner::drop` can close ext2 FDs safely!
    drop(reaped_tasks);
    reaped
}

/// Snapshot active tasks for the shell `ps` command.
pub fn ps_snapshot() -> Vec<PsEntry> {
    let sched = SCHED.lock();
    let mut out = Vec::with_capacity(sched.tasks.len());
    for t in sched.tasks.values() {
        out.push(PsEntry {
            pid: t.pid,
            tid: t.tid,
            state: t.state.label(),
            kind: if t.is_user { "user" } else { "kern" },
            sepc: if t.is_user { t.tf.sepc } else { 0 },
            name: t.name.clone(),
        });
    }
    out
}

/// Return the highest active user PID (used by `stop` with no arguments).
pub fn latest_user_pid() -> Option<u64> {
    let sched = SCHED.lock();
    sched
        .tasks
        .values()
        .filter(|t| t.is_user && !matches!(t.state, TaskState::Zombie { .. }))
        .map(|t| t.pid)
        .max()
}

/// Mark current thread as exited, wake join/process waiters, and switch away permanently.
pub fn exit_current_thread(exit_code: i32, exit_whole_process: bool) -> ! {
    let prev_sie = arch::irq_disable();
    let (tid, pid, proc) = {
        let sched = SCHED.lock();
        let tid = sched.current_tid;
        let t = sched.tasks.get(&tid).unwrap();
        (tid, t.pid, t.proc.clone())
    };

    if exit_whole_process && pid != 0 {
        let _ = kill_process(pid, exit_code);
    }

    let mut process_finished = false;
    let mut final_proc_code = exit_code;
    let mut parent_pid = 0u64;
    let mut exited_fds: Option<FdTable> = None;
    if let Some(ref p) = proc {
        let mut inner = p.lock();
        parent_pid = inner.parent_pid;
        inner.live_threads = inner.live_threads.saturating_sub(1);
        if inner.live_threads == 0 {
            if inner.exit_code.is_none() {
                inner.exit_code = Some(exit_code);
            }
            final_proc_code = inner.exit_code.unwrap_or(exit_code);
            process_finished = true;
            // Close descriptors and release pipe/UDP/file handles at process exit,
            // not only when the zombie task is reaped, so pipe EOF/PEER_CLOSED
            // propagates immediately while the exit status stays waitable.
            exited_fds = Some(core::mem::replace(&mut inner.fds, FdTable::new()));
            inner.sync_account();
        }
    }

    // Release descriptors (closing files, releasing pipe ends/UDP sockets) while
    // this task is still Running and before publishing the zombie/exit event, so
    // backend `release` I/O can safely block/preempt and a parent cannot reap the
    // task while its teardown is in progress.
    if exited_fds.is_some() {
        arch::irq_restore(prev_sie);
        drop(exited_fds);
        if process_finished && pid != 0 {
            crate::syscall::release_flocks_for_pid(pid);
        }
        let _ = arch::irq_disable();
    }

    let mut parent_proc: Option<ProcessRef> = None;
    let mut orphan_children: Vec<ProcessRef> = Vec::new();
    {
        let mut sched = SCHED.lock();
        if let Some(t) = sched.tasks.get_mut(&tid) {
            t.state = TaskState::Zombie { exit_code };
        }
        sched.wake_tid_waiters(tid);
        if process_finished {
            sched.proc_exit_codes.insert(pid, final_proc_code);
            sched.wake_process_waiters(pid);
            if parent_pid != 0 {
                for t in sched.tasks.values() {
                    if t.pid == parent_pid && t.proc.is_some() {
                        parent_proc = t.proc.clone();
                        break;
                    }
                }
            }
            for t in sched.tasks.values() {
                if t.pid != pid && t.is_user {
                    if let Some(ref p) = t.proc {
                        if p.lock().parent_pid == pid {
                            orphan_children.push(p.clone());
                        }
                    }
                }
            }
        }
    }

    // Reparent this process's children so they become shell-reapable orphans,
    // then notify the parent's SIGCHLD event queue (outside all kernel locks).
    for cp in orphan_children {
        let mut cp_guard = cp.lock();
        if cp_guard.parent_pid == pid {
            cp_guard.parent_pid = 0;
        }
    }
    if let Some(pp) = parent_proc {
        let ev = pp.lock().child_events.clone();
        {
            let mut ppg = pp.lock();
            ppg.pending_signals |= 1u32 << (17 - 1);
        }
        let batch = ev.notify(EventMask::SIGCHLD);
        if !batch.is_empty() {
            let _ = wake_batch(batch);
        }
    }

    // Explicitly drop our local `Arc<ProcessInner>` before parking forever so the process's
    // `UserAddressSpace` is reclaimed when `wait_process` reaps the Zombie task.
    drop(proc);

    let _ = prev_sie;
    loop {
        schedule_inner(false);
        arch::wfi();
    }
}

/// Snapshot all user process references (one per pid) without holding `SCHED` while
/// touching address spaces.  Used by the global OOM reclaimer fanout.
fn snapshot_user_processes() -> Vec<ProcessRef> {
    let sched = SCHED.lock();
    let mut seen: BTreeMap<u64, ProcessRef> = BTreeMap::new();
    for task in sched.tasks.values() {
        if task.is_user && task.pid != 0 {
            if let Some(ref proc) = task.proc {
                if !seen.contains_key(&task.pid) {
                    seen.insert(task.pid, proc.clone());
                }
            }
        }
    }
    drop(sched);
    seen.into_iter().map(|(_, p)| p).collect()
}

struct ProcessReclaimer {
    proc: ProcessRef,
}

impl CleanPageReclaimer for ProcessReclaimer {
    fn reclaim_clean_pages(
        &mut self,
        alloc: &mut dyn FrameAllocator,
        target_pages: usize,
    ) -> usize {
        let mut p = self.proc.lock();
        let freed = p.space.reclaim_clean_file_pages(alloc, target_pages);
        if freed != 0 {
            p.sync_account();
        }
        freed
    }
}

/// Multi-process clean-page reclamation fanout (`mm/oom.rs::FanoutReclaimer`).
fn reclaim_global_clean_pages(alloc: &mut dyn FrameAllocator, target_pages: usize) -> usize {
    if target_pages == 0 {
        return 0;
    }
    let procs = snapshot_user_processes();
    if procs.is_empty() {
        return 0;
    }
    let mut members: Vec<ProcessReclaimer> = procs
        .into_iter()
        .map(|proc| ProcessReclaimer { proc })
        .collect();
    let refs: Vec<&mut dyn CleanPageReclaimer> = members
        .iter_mut()
        .map(|r| r as &mut dyn CleanPageReclaimer)
        .collect();
    let mut fanout = FanoutReclaimer::new(refs);
    fanout.reclaim_clean_pages(alloc, target_pages)
}

struct GlobalProcessReclaimer;

impl CleanPageReclaimer for GlobalProcessReclaimer {
    fn reclaim_clean_pages(
        &mut self,
        alloc: &mut dyn FrameAllocator,
        target_pages: usize,
    ) -> usize {
        reclaim_global_clean_pages(alloc, target_pages)
    }
}

/// Terminate an OOM victim: mark it killed, wake blocked tasks, release its mappings and
/// free its page-table/frames so the caller can retry allocation. Must run without any
/// `ProcessInner`/`SCHED` lock held.
fn terminate_oom_victim(alloc: &mut dyn FrameAllocator, victim: u64) -> bool {
    if victim == current_pid() {
        // Self-victim: mark killed and let the fault return so the entry loop exits.
        if let Some(proc) = current_process() {
            let mut p = proc.lock();
            p.killed = true;
            p.wait_cancel.cancel();
            if p.exit_code.is_none() {
                p.exit_code = Some(-9);
            }
        }
        return false;
    }
    if kill_process(victim, -9).is_err() {
        return false;
    }
    let target = {
        let sched = SCHED.lock();
        sched
            .tasks
            .values()
            .find(|t| t.is_user && t.pid == victim)
            .and_then(|t| t.proc.clone())
    };
    let Some(proc) = target else {
        return false;
    };
    let mut p = proc.lock();
    let released = match p.space.release_all(alloc) {
        Ok(n) => n,
        Err(_) => 0,
    };
    if released != 0 {
        p.sync_account();
    }
    released != 0
}

struct KernelOomTerminator;

impl OomVictimTerminator for KernelOomTerminator {
    fn terminate_victim(&mut self, alloc: &mut dyn FrameAllocator, victim: u64) -> bool {
        terminate_oom_victim(alloc, victim)
    }
}

/// Allocate one zeroed user frame using the global OOM policy: proactive/reactive clean
/// page reclamation fanout, then victim selection + termination, else `-ENOMEM`.
/// Must be called with all process locks released.
fn allocate_user_frame_oom() -> Result<u64, i32> {
    let policy = OomPolicy::default();
    let bs = buddy::stats();
    let low = default_low_watermark_frames(bs.total_pages);
    let proactive = policy.proactive_reclaim_target(bs.free_pages, low);
    let mut alloc = BuddyFrameAllocator;
    if proactive != 0 {
        let _ = reclaim_global_clean_pages(&mut alloc, proactive);
    }
    // Fast path: do not clone the global account table unless allocation
    // actually fails.  This runs on every anonymous page fault.
    if let Some(pa) = alloc.alloc_zeroed_frame() {
        return Ok(pa);
    }
    let accounts = global_accounts_snapshot();
    let mut reclaimer = GlobalProcessReclaimer;
    let mut terminator = KernelOomTerminator;
    let outcome = policy.allocate_frame(&mut alloc, &mut reclaimer, &mut terminator, &accounts);
    outcome.into_result()
}

/// Async-safe Sv39 page-fault handler supporting lazy stacks, anonymous VMAs,
/// and NBD-backed file VMAs with two-phase `vma_gen` validation and global OOM policy
///. Must be called with `proc` UNLOCKED and `SSTATUS_SIE` enabled.
pub fn handle_user_page_fault(
    proc: &ProcessRef,
    fault_va: u64,
    is_write: bool,
    is_exec: bool,
) -> bool {
    enum Plan {
        Stack,
        Anon(AnonFaultRequest),
        File(FileFaultRequest),
    }
    enum Outcome {
        Retry,
        Done(bool),
    }

    let page_va = fault_va & !(PAGE_SIZE as u64 - 1);
    let mut retries = 0u32;
    let mut retried = false;
    loop {
        let plan = {
            let mut p = proc.lock();
            if p.killed || fault_va < PAGE_SIZE as u64 || fault_va > bsp::USER_VA_MAX {
                return false;
            }
            if p.space.query_page(page_va).is_some() {
                // A stale-generation retry can race with another thread mapping the
                // same page; that satisfies the original fault. On the initial pass
                // an already-present page is a permission violation, not a miss.
                return retried;
            }

            let mut stack_lazy = false;
            if !is_exec {
                for slot in &p.stack_slots {
                    if fault_va >= slot.slot_base && fault_va < slot.guard_end {
                        return false; // guard page hit
                    }
                    if fault_va >= slot.guard_end && fault_va < slot.slot_top {
                        stack_lazy = true;
                        break;
                    }
                }
            }
            if stack_lazy {
                if p.admit_anon_stack_add().is_err() {
                    return false;
                }
                Plan::Stack
            } else {
                let mut limits = p.account.limits;
                match p.space.classify_fault_unmapped(
                    fault_va,
                    page_va,
                    is_write,
                    is_exec,
                    &mut limits,
                ) {
                    FaultPlan::Anon(req) => Plan::Anon(req),
                    FaultPlan::AsyncFile(req) => Plan::File(req),
                    FaultPlan::AlreadyMapped => return retried,
                    FaultPlan::NotMapped
                    | FaultPlan::PermissionDenied
                    | FaultPlan::AdmissionDenied(_) => return false,
                }
            }
        };

        let frame = match allocate_user_frame_oom() {
            Ok(pa) => pa,
            Err(_) => {
                crate::kprintln!("[PF-ERR] OOM va={:#x}", fault_va);
                return false;
            }
        };
        let mut alloc = BuddyFrameAllocator;

        let outcome = match plan {
            Plan::Stack => {
                let mut p = proc.lock();
                let already = p.space.query_page(page_va).is_some();
                let still_stack = !p.killed
                    && p.stack_slots
                        .iter()
                        .any(|slot| fault_va >= slot.guard_end && fault_va < slot.slot_top);
                if !still_stack || already {
                    drop(p);
                    let _ = alloc.free_frame(frame);
                    Outcome::Done(already && still_stack)
                } else {
                    if p.admit_anon_stack_add().is_err() {
                        drop(p);
                        let _ = alloc.free_frame(frame);
                        return false;
                    }
                    let res = p
                        .space
                        .install_anon_frame(page_va, frame, PTE_R | PTE_W, &mut alloc);
                    let ok = match res {
                        Ok(_) => {
                            p.sync_account();
                            true
                        }
                        Err(_) => {
                            p.sync_account();
                            false
                        }
                    };
                    drop(p);
                    if ok {
                        arch::sfence_vma_addr(page_va as usize);
                    }
                    Outcome::Done(ok)
                }
            }
            Plan::Anon(req) => {
                let mut p = proc.lock();
                if p.killed {
                    drop(p);
                    let _ = alloc.free_frame(frame);
                    Outcome::Done(false)
                } else if p.space.vma_gen != req.vma_gen {
                    drop(p);
                    let _ = alloc.free_frame(frame);
                    Outcome::Retry
                } else {
                    let res = p.space.complete_anon_fault(&req, frame, &mut alloc);
                    let (done, ok) = match res {
                        Ok(_) => {
                            p.sync_account();
                            (true, true)
                        }
                        Err(e) if e == -errno::EAGAIN => (false, false),
                        Err(_) => (true, false),
                    };
                    drop(p);
                    if done {
                        if ok {
                            arch::sfence_vma_addr(req.page_va as usize);
                            if (req.vma_flags & PTE_X) != 0 {
                                arch::fence_i();
                            }
                        }
                        Outcome::Done(ok)
                    } else {
                        Outcome::Retry
                    }
                }
            }
            Plan::File(req) => {
                // Populate the frame outside `proc.lock()` so timer/net IRQs stay live and
                // PageFS/NBD I/O never runs with the process lock held.
                if req.valid_bytes != 0 {
                    let dst = unsafe { &mut *(bsp::pa_to_phys_va(frame) as *mut [u8; PAGE_SIZE]) };
                    let backing_off = (req.file_id << 32) | (req.file_off & 0xFFFF_FFFF);
                    if let Err(e) = fs::read_file_page(backing_off, dst) {
                        crate::kprintln!(
                            "[PF-ERR] read_file_page va={:#x} off={:#x} err={}",
                            req.page_va,
                            backing_off,
                            e
                        );
                        let _ = alloc.free_frame(frame);
                        return false;
                    }
                    if req.valid_bytes < PAGE_SIZE {
                        dst[req.valid_bytes..].fill(0);
                    }
                }

                let mut p = proc.lock();
                if p.killed {
                    drop(p);
                    let _ = alloc.free_frame(frame);
                    Outcome::Done(false)
                } else if p.space.query_page(req.page_va).is_some() {
                    // Another thread mapped the page while we were doing I/O.
                    drop(p);
                    let _ = alloc.free_frame(frame);
                    Outcome::Done(true)
                } else if p.space.vma_gen != req.vma_gen {
                    // An unrelated VMA mutation invalidated the global generation while
                    // we were reading the file; free the frame and retry classification.
                    drop(p);
                    let _ = alloc.free_frame(frame);
                    Outcome::Retry
                } else {
                    let res = p.space.complete_file_fault(&req, frame, &mut alloc);
                    let (done, ok) = match res {
                        Ok(()) => {
                            p.sync_account();
                            (true, true)
                        }
                        Err(e) if e == -errno::EAGAIN => (false, false),
                        Err(_) => (true, false),
                    };
                    drop(p);
                    if done {
                        if ok {
                            arch::sfence_vma_addr(req.page_va as usize);
                            if (req.vma_flags & PTE_X) != 0 {
                                arch::fence_i();
                            }
                        }
                        Outcome::Done(ok)
                    } else {
                        Outcome::Retry
                    }
                }
            }
        };

        match outcome {
            Outcome::Retry => {
                retries = retries.saturating_add(1);
                if retries > 16 {
                    crate::kprintln!(
                        "[PF-ERR] stale VMA generation retry limit va={:#x}",
                        fault_va
                    );
                    return false;
                }
                retried = true;
                continue;
            }
            Outcome::Done(ok) => return ok,
        }
    }
}

/// Ensure all pages covering `[va, va + len)` are resident (including file-backed demand-paged
/// regions). Must be called with `proc` UNLOCKED and `SSTATUS_SIE` enabled.
pub fn ensure_user_range(proc: &ProcessRef, va: u64, len: usize, write: bool) -> Result<(), i32> {
    if len == 0 {
        return Ok(());
    }
    let end = va.checked_add(len as u64).ok_or(-errno::EFAULT)?;
    if end - 1 > bsp::USER_VA_MAX {
        return Err(-errno::EFAULT);
    }
    let mut page = va & !(PAGE_SIZE as u64 - 1);
    while page < end {
        let mapped = proc.lock().space.query_page(page).is_some();
        if !mapped && !handle_user_page_fault(proc, page, write, false) {
            return Err(-errno::EFAULT);
        }
        page += PAGE_SIZE as u64;
    }
    Ok(())
}

static USER_FAULT_DUMP_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Unified user exception diagnostic.  Always emits pid/tid/scause/sepc/stval/reason/m_inject
/// and a register minidump; the full 32-register dump is rate-limited to the first two faults
/// per boot, later faults get a compact summary (non-blocking UART ring, no backpressure).
fn log_user_fault(tid: u64, pid: u64, tf: &TrapFrame, m_inject: u64, reason: &str) {
    use core::sync::atomic::Ordering;
    let seq = USER_FAULT_DUMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let r = &tf.regs;
    if seq < 2 {
        crate::kprint!(
            "[FAULT] pid={} tid={} scause={} sepc={:#x} stval={:#x} reason={} m_inject={} (killed) minidump=full seq={}",
            pid,
            tid,
            tf.scause,
            tf.sepc,
            tf.stval,
            reason,
            m_inject,
            seq + 1
        );
        for (i, val) in r.iter().enumerate() {
            crate::kprint!(" x{}={:#x}", i, val);
        }
        crate::kprintln!();
    } else {
        crate::kprintln!(
            "[FAULT] pid={} tid={} scause={} sepc={:#x} stval={:#x} reason={} m_inject={} (killed) minidump=summary seq={} ra={:#x} sp={:#x} s0={:#x} s1={:#x} a0={:#x} a1={:#x} a2={:#x} a3={:#x} a4={:#x} a5={:#x}",
            pid,
            tid,
            tf.scause,
            tf.sepc,
            tf.stval,
            reason,
            m_inject,
            seq + 1,
            r[1],
            r[2],
            r[8],
            r[9],
            r[10],
            r[11],
            r[12],
            r[13],
            r[14],
            r[15]
        );
    }
}

/// Kernel entry loop for every user thread (runs on the thread's dedicated 16 KiB kernel stack).
extern "C" fn user_thread_entry(tid_usize: usize) -> ! {
    let tid = tid_usize as u64;

    // Fetch raw pointers to this thread's own TrapFrame & FpContext (stable inside Box<Task>
    // for the entire lifetime of this running thread) and its ProcessRef.
    let (tf_ptr, fp_ptr, proc) = {
        let sched = SCHED.lock();
        let t = sched.tasks.get(&tid).expect("missing user task");
        let tf_ptr = &t.tf as *const TrapFrame as *mut TrapFrame;
        let fp_ptr = &t.fp as *const FpContext as *mut FpContext;
        let proc = t.proc.clone().expect("user task missing process");
        (tf_ptr, fp_ptr, proc)
    };

    let (exit_code, exit_whole_process) = loop {
        // Safe point: a 4 ms timer tick may have landed while this thread was
        // executing S-mode syscall/page-fault code. Consume the request before
        // re-entering U-mode so user threads still get their full time slice
        // instead of probabilistically losing ticks taken in the kernel path.
        if trap::take_preempt_request() {
            preempt_yield();
        }
        // Snapshot kill state, Sv39 root and pending signals under one lock:
        // this path runs after every syscall, page fault and IRQ return.
        let (killed, kill_code, satp, pending_signals) = {
            let p = proc.lock();
            (
                p.killed,
                p.exit_code.unwrap_or(-1),
                p.space.satp_value(),
                p.pending_signals,
            )
        };
        if killed {
            break (kill_code, false);
        }

        // Deliver at most one pending catchable signal before re-entering U-mode.
        if pending_signals != 0 {
            unsafe {
                let _ = deliver_pending_signal(&proc, &mut *tf_ptr, &*fp_ptr);
            }
            let p = proc.lock();
            if p.killed {
                let code = p.exit_code.unwrap_or(-1);
                drop(p);
                break (code, false);
            }
        }

        // Enter U-mode atomically with SIE = 0 across SATP + FP restore + sret.
        let _ = arch::irq_disable();
        if arch::read_satp() != satp {
            arch::write_satp(satp);
        }
        unsafe {
            (*tf_ptr).sstatus = ((*tf_ptr).sstatus
                & !(SSTATUS_SPP | SSTATUS_SIE | SSTATUS_SUM | SSTATUS_FS_MASK))
                | SSTATUS_SPIE
                | SSTATUS_FS_CLEAN;
            fp_ctx_restore(fp_ptr);
            trap::enter_user_mode(&mut *tf_ptr);
            // Returned from U-mode with SIE == 0. Immediately save FP & set sstatus.FS = Off!
            fp_ctx_save(fp_ptr);
        }

        let scause = unsafe { (*tf_ptr).scause };
        let stval = unsafe { (*tf_ptr).stval };
        let sepc = unsafe { (*tf_ptr).sepc };

        if (scause & SCAUSE_INTERRUPT_BIT) != 0 {
            let code = scause & !SCAUSE_INTERRUPT_BIT;
            match code {
                IRQ_S_TIMER => {
                    trap::handle_s_interrupt(IRQ_S_TIMER);
                    // 4 ms preemptive round-robin switch!
                    let _ = trap::take_preempt_request();
                    preempt_yield();
                }
                IRQ_S_EXT => {
                    trap::handle_s_interrupt(IRQ_S_EXT);
                    // Opportunistically wake shell if UART input arrived.
                    let mut sched = SCHED.lock();
                    sched.wake_due_tasks(arch::rdtime());
                }
                _ => {
                    let _ = trap::handle_s_interrupt(code);
                }
            }
            continue;
        }

        match scause {
            EXC_USER_ECALL => {
                // Advance past 4-byte ecall instruction before handling syscall.
                unsafe {
                    (*tf_ptr).sepc = sepc.wrapping_add(4);
                }
                // Enable S-interrupts during syscall processing; blocking syscalls manage SIE cleanly.
                arch::set_sstatus_bits(SSTATUS_SIE);
                match unsafe { syscall::dispatch(&mut *tf_ptr, &proc) } {
                    syscall::SyscallOutcome::Return(ret) => unsafe {
                        (*tf_ptr).regs[10] = ret as usize;
                    },
                    syscall::SyscallOutcome::ExitThread(code) => break (code, false),
                    syscall::SyscallOutcome::ExitProcess(code) => break (code, true),
                    syscall::SyscallOutcome::SigReturn(fp_state) => unsafe {
                        (*fp_ptr).f = fp_state.f;
                        (*fp_ptr).fcsr = fp_state.fcsr;
                    },
                }
            }
            EXC_INST_PAGE_FAULT | EXC_LOAD_PAGE_FAULT | EXC_STORE_PAGE_FAULT => {
                // Enable S-interrupts while servicing page faults (FileVma faults perform NBD I/O).
                arch::set_sstatus_bits(SSTATUS_SIE);
                let is_write = scause == EXC_STORE_PAGE_FAULT;
                let is_exec = scause == EXC_INST_PAGE_FAULT;
                let handled = handle_user_page_fault(&proc, stval as u64, is_write, is_exec);
                if !handled {
                    let pid = proc.lock().pid;
                    unsafe {
                        log_user_fault(
                            tid,
                            pid,
                            &*tf_ptr,
                            arch::m_inject_count(),
                            "user-page-fault",
                        );
                    }
                    break (-(128 + scause as i32), true);
                }
            }
            _ => {
                // Illegal instruction (2), misaligned (4/6), inst page fault (12), access faults (1/5/7), etc.
                let pid = proc.lock().pid;
                let reason = match scause {
                    1 => "inst-access-fault",
                    2 => "illegal-instruction",
                    4 | 6 => "misaligned-access",
                    5 => "load-access-fault",
                    7 => "store-access-fault",
                    12 => "inst-page-fault",
                    _ => "user-exception",
                };
                unsafe {
                    log_user_fault(tid, pid, &*tf_ptr, arch::m_inject_count(), reason);
                }
                break (-(128 + scause as i32), true);
            }
        }
    };

    // Drop our local `ProcessRef` before diverging into `exit_current_thread` so zero frames leak!
    drop(proc);
    exit_current_thread(exit_code, exit_whole_process);
}

/// Run the boot/idle loop forever (called by `kernel_main` after spawning the shell).
pub fn run_idle_loop() -> ! {
    loop {
        let _ = arch::irq_disable();
        let has_work = {
            let mut sched = SCHED.lock();
            sched.wake_due_tasks(arch::rdtime());
            !sched.ready_queue.is_empty()
        };
        if has_work {
            arch::set_sstatus_bits(SSTATUS_SIE);
            yield_now();
        } else {
            // RISC-V WFI wakes on any pending enabled interrupt even while SIE == 0.
            arch::wfi();
            arch::set_sstatus_bits(SSTATUS_SIE);
            yield_now();
        }
    }
}
