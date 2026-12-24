//! `EventState`: sticky event bits plus a wait queue, and the unified
//! `notify` / `wait_events` protocol.
//!
//! # Semantics
//!
//! * **Level-triggered, sticky bits.** `notify(events)` ORs `events` into the
//!   state and wakes every pending waiter whose request mask intersects the
//!   *current* bits.  Owners call `clear(events)` when a condition stops being
//!   true (for example after draining a pipe).  A waiter always observes the
//!   current `bits & mask`, so notifications are never lost even if a waiter
//!   is not yet parked or was woken spuriously.
//! * **Atomic registration.** Checking bits and enqueueing a waiter happen in
//!   one IRQ-safe critical section.  `notify`, `clear`, `try_wait` and the
//!   registration/withdraw steps of `wait_events` share that same lock.
//! * **Lock discipline.** The `EventState` lock is a leaf lock: `notify()`
//!   returns a [`WakeBatch`] after releasing the lock, and `wait_events()`
//!   releases the lock before calling [`WaitParker::park`].  Scheduler wakeups
//!   are therefore dispatched outside the lock, with no lock held across a
//!   context switch.
//! * **Result priority.** When a wait resumes, the outcome is resolved in one
//!   critical section in this order: (1) if `bits & mask` is non-empty return
//!   `Ok(bits & mask)`; (2) else if cancellation was requested return
//!   `Err(Canceled)`; (3) else if the deadline elapsed return `Err(TimedOut)`;
//!   (4) else the wakeup was spurious (or the condition was consumed before
//!   resume) and the waiter re-registers and parks again.  This gives exactly
//!   one terminal outcome per wait and removes the waiter from the queue on
//!   every exit path.
//!
//! # Scheduler integration contract (important)
//!
//! `wait_events` registers the waiter, then calls [`WaitParker::park`].  A
//! notification may be dispatched (`wake(token)`) in the window between those
//! two steps.  Therefore a [`WaitParker`] implementation **must latch wakeups
//! per token** (or check a pending-wake flag under the scheduler lock before
//! sleeping): `park` must return `Woken` immediately if `wake(token)` was
//! already called, and `wake(token)` must be callable from IRQ/notifier
//! context.  Likewise `park` must not miss cancellation or deadline expiry
//! (test `cancel.is_canceled()` while holding the scheduler lock before
//! sleeping, and arrange a timer/interrupt to wake parked tokens at their
//! deadline).  The host mock in `tools/host_tests/os-events` demonstrates a
//! race-free implementation.
//!
//! Typical owner side:
//!
//! ```ignore
//! let batch = events.notify(EventMask::READABLE);
//! for w in batch {
//!     scheduler.wake(w.token);
//! }
//! ```
//!
//! Waiter side:
//!
//! ```ignore
//! match events.wait_events(EventMask::READABLE, deadline, &cancel, &mut parker) {
//!     Ok(mask) => { /* use ready events */ }
//!     Err(WaitError::TimedOut) => { /* deadline */ }
//!     Err(WaitError::Canceled) => { /* canceled/interrupted */ }
//! }
//! ```

use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};

use super::lock::IrqSafeLock;
use super::mask::EventMask;
use super::wait::{WaitQueue, WaiterId, WaiterToken, WokenWaiter};

/// Absolute deadline on the [`WaitParker`] clock (units chosen by the parker).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deadline {
    /// Wait until notified or canceled.
    Infinite,
    /// Absolute deadline; expires once `now >= at`.
    At(u64),
}

impl Deadline {
    pub const INFINITE: Self = Self::Infinite;

    pub const fn infinite() -> Self {
        Self::Infinite
    }

    pub const fn at(timestamp: u64) -> Self {
        Self::At(timestamp)
    }

    /// Deadline `timeout` ticks from `now` (saturating).
    pub const fn after(now: u64, timeout: u64) -> Self {
        Self::At(now.saturating_add(timeout))
    }

    /// True if the deadline has been reached at `now`.
    pub const fn is_expired(self, now: u64) -> bool {
        match self {
            Deadline::Infinite => false,
            Deadline::At(t) => now >= t,
        }
    }
}

/// Cancellation predicate checked by `wait_events` and by the parker.
pub trait Cancel {
    fn is_canceled(&self) -> bool;
}

/// Cancel token that stays canceled until explicitly reset.
#[derive(Default)]
pub struct CancelToken {
    canceled: AtomicBool,
}

impl CancelToken {
    pub const fn new() -> Self {
        Self {
            canceled: AtomicBool::new(false),
        }
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::Release);
    }

    pub fn reset(&self) {
        self.canceled.store(false, Ordering::Release);
    }

    pub fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::Acquire)
    }
}

impl Cancel for CancelToken {
    fn is_canceled(&self) -> bool {
        CancelToken::is_canceled(self)
    }
}

/// Cancellation predicate that never triggers.
pub struct NeverCancel;

impl Cancel for NeverCancel {
    fn is_canceled(&self) -> bool {
        false
    }
}

/// Outcome reported by [`WaitParker::park`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParkOutcome {
    /// Woken by a matching notification (or another wakeup for this token).
    Woken,
    /// The parker observed deadline expiry.
    TimedOut,
    /// The parker observed cancellation/interruption.
    Canceled,
}

/// Parameters passed to [`WaitParker::park`].
pub struct ParkRequest<'a> {
    pub waiter_id: WaiterId,
    pub token: WaiterToken,
    pub mask: EventMask,
    pub deadline: Deadline,
    pub cancel: &'a dyn Cancel,
}

/// Scheduler-facing blocking backend used by `EventState::wait_events`.
///
/// This is the single seam between the event machinery and the task
/// scheduler.  The kernel implementation will park the current thread and be
/// woken by `scheduler.wake(token)`; the host mock parks on a condition
/// variable with a controllable clock.
pub trait WaitParker {
    /// Identity token of the current waiter/thread.
    fn token(&self) -> WaiterToken;

    /// Current monotonic time in the same units as [`Deadline::At`].
    fn now(&self) -> u64;

    /// Block until `wake(request.token)` is latched/observed, the deadline is
    /// reached, or cancellation is observed.
    ///
    /// Must not be called while holding the event-state lock; must not miss a
    /// `wake(token)` that happened before `park` was entered.
    fn park(&mut self, request: ParkRequest<'_>) -> ParkOutcome;
}

/// Terminal error results from `wait_events`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitError {
    TimedOut,
    Canceled,
}

/// Set of waiters detached by one `notify()` call.
#[derive(Default)]
pub struct WakeBatch {
    woken: Vec<WokenWaiter>,
}

impl WakeBatch {
    fn from_vec(woken: Vec<WokenWaiter>) -> Self {
        Self { woken }
    }

    pub fn len(&self) -> usize {
        self.woken.len()
    }

    pub fn is_empty(&self) -> bool {
        self.woken.is_empty()
    }

    pub fn iter(&self) -> core::slice::Iter<'_, WokenWaiter> {
        self.woken.iter()
    }

    pub fn as_slice(&self) -> &[WokenWaiter] {
        &self.woken
    }
}

impl IntoIterator for WakeBatch {
    type Item = WokenWaiter;
    type IntoIter = alloc::vec::IntoIter<WokenWaiter>;

    fn into_iter(self) -> Self::IntoIter {
        self.woken.into_iter()
    }
}

impl<'a> IntoIterator for &'a WakeBatch {
    type Item = &'a WokenWaiter;
    type IntoIter = core::slice::Iter<'a, WokenWaiter>;

    fn into_iter(self) -> Self::IntoIter {
        self.woken.iter()
    }
}

impl fmt::Debug for WakeBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.woken.iter()).finish()
    }
}

struct EventStateInner {
    bits: EventMask,
    wait_queue: WaitQueue,
}

/// Atomically guarded `(bits, wait_queue)` shared by all waiters of an object.
pub struct EventState {
    inner: IrqSafeLock<EventStateInner>,
}

impl EventState {
    pub const fn new() -> Self {
        Self {
            inner: IrqSafeLock::new(EventStateInner {
                bits: EventMask::NONE,
                wait_queue: WaitQueue::new(),
            }),
        }
    }

    /// Snapshot of the current event bits.
    pub fn bits(&self) -> EventMask {
        self.inner.lock().bits
    }

    /// Number of currently registered (pending) waiters.
    pub fn waiters(&self) -> usize {
        self.inner.lock().wait_queue.len()
    }

    /// Non-blocking readiness check: returns `bits & mask`.
    pub fn try_wait(&self, mask: EventMask) -> EventMask {
        self.inner.lock().bits.intersection(mask)
    }

    /// Clear conditions that are no longer true.  Does not wake waiters.
    pub fn clear(&self, events: EventMask) {
        let mut guard = self.inner.lock();
        guard.bits = guard.bits.difference(events);
    }

    /// Register a waiter without parking (used by the multi-object wait path).
    pub fn enqueue_waiter(&self, token: WaiterToken, mask: EventMask) -> WaiterId {
        self.inner.lock().wait_queue.enqueue(token, mask)
    }

    /// Remove a waiter registration.  Idempotent; safe if `notify` already
    /// detached the waiter.
    pub fn remove_waiter(&self, id: WaiterId) -> bool {
        self.inner.lock().wait_queue.remove(id)
    }

    /// Make `events` true and wake all waiters whose requested mask matches.
    ///
    /// Returns the woken waiters after releasing the lock; the caller is
    /// responsible for dispatching scheduler wakeups (`scheduler.wake(token)`)
    /// for each entry in the batch.
    pub fn notify(&self, events: EventMask) -> WakeBatch {
        let woken = {
            let mut guard = self.inner.lock();
            guard.bits = guard.bits.union(events);
            let ready = guard.bits;
            guard.wait_queue.take_ready(ready)
        };
        WakeBatch::from_vec(woken)
    }

    /// Atomically replace the sticky readiness bits and wake matching waiters.
    ///
    /// Equivalent to clearing stale bits and notifying `desired`, but performs
    /// both under one critical section (hot path for per-poll socket readiness).
    pub fn sync(&self, desired: EventMask) -> WakeBatch {
        let woken = {
            let mut guard = self.inner.lock();
            guard.bits = desired;
            if desired.is_empty() {
                Vec::new()
            } else {
                guard.wait_queue.take_ready(desired)
            }
        };
        WakeBatch::from_vec(woken)
    }

    /// Wait until `mask` is satisfied, the deadline elapses, or cancellation
    /// is requested.
    ///
    /// An empty `mask` returns `Ok(EventMask::NONE)` immediately without
    /// parking.  The event-state lock is never held across `park`.
    pub fn wait_events<P: WaitParker>(
        &self,
        mask: EventMask,
        deadline: Deadline,
        cancel: &dyn Cancel,
        parker: &mut P,
    ) -> Result<EventMask, WaitError> {
        if mask.is_empty() {
            return Ok(EventMask::NONE);
        }
        let token = parker.token();
        loop {
            // Snapshot external predicates outside the event-state lock to
            // avoid lock-order inversions with parker/cancel implementations.
            let now = parker.now();
            let canceled = cancel.is_canceled();

            let waiter_id = {
                let mut guard = self.inner.lock();
                let ready = guard.bits.intersection(mask);
                if !ready.is_empty() {
                    return Ok(ready);
                }
                if canceled {
                    return Err(WaitError::Canceled);
                }
                if deadline.is_expired(now) {
                    return Err(WaitError::TimedOut);
                }
                guard.wait_queue.enqueue(token, mask)
            };

            let outcome = parker.park(ParkRequest {
                waiter_id,
                token,
                mask,
                deadline,
                cancel,
            });

            let now = parker.now();
            let canceled = cancel.is_canceled();

            {
                let mut guard = self.inner.lock();
                let ready = guard.bits.intersection(mask);
                if !ready.is_empty() {
                    guard.wait_queue.remove(waiter_id);
                    return Ok(ready);
                }
                // No ready event: withdraw from the queue (idempotent if
                // notify already detached us) before resolving the failure or
                // re-registering.
                guard.wait_queue.remove(waiter_id);
                if canceled || outcome == ParkOutcome::Canceled {
                    return Err(WaitError::Canceled);
                }
                if deadline.is_expired(now) || outcome == ParkOutcome::TimedOut {
                    return Err(WaitError::TimedOut);
                }
                // Either a spurious wakeup while still queued, or we were
                // woken but the condition was consumed before resume.  Loop
                // to atomically re-check and re-register.
            }
            continue;
        }
    }
}

/// Wait for readiness on multiple objects at once.
///
/// `targets` pairs each [`EventState`] with the interest mask for that object.
/// The return value is a bitmap of target indices whose interest mask is
/// currently ready (`bit i` corresponds to `targets[i]`).  At most 64 targets
/// are waited on; extra entries are checked once but not registered.
///
/// Every waiter registration is withdrawn on every exit path (ready, timeout,
/// cancellation, or spurious wake), and a notification for any target latches
/// a wakeup for the caller's token so no event can be lost between registering
/// one target and the next.
pub fn wait_on_many<P: WaitParker>(
    targets: &[(&EventState, EventMask)],
    deadline: Deadline,
    cancel: &dyn Cancel,
    parker: &mut P,
) -> Result<u64, WaitError> {
    if targets.is_empty() {
        return Ok(0);
    }
    let token = parker.token();
    let limit = targets.len().min(64);
    let mut union_mask = EventMask::NONE;
    for &(_, m) in targets.iter() {
        union_mask = union_mask.union(m);
    }
    loop {
        let now = parker.now();
        let canceled = cancel.is_canceled();
        let mut registered: Vec<(usize, WaiterId)> = Vec::new();
        let mut ready_now = 0u64;
        let mut hit = false;
        for (i, &(ev, mask)) in targets.iter().enumerate() {
            if mask.is_empty() {
                continue;
            }
            let mut guard = ev.inner.lock();
            let ready = guard.bits.intersection(mask);
            if !ready.is_empty() {
                hit = true;
                break;
            }
            if i < limit {
                let id = guard.wait_queue.enqueue(token, mask);
                registered.push((i, id));
            }
        }
        if hit {
            for (idx, id) in registered {
                targets[idx].0.inner.lock().wait_queue.remove(id);
            }
            for (i, &(ev, mask)) in targets.iter().enumerate() {
                if i < 64 && !ev.inner.lock().bits.intersection(mask).is_empty() {
                    ready_now |= 1u64 << i;
                }
            }
            if ready_now != 0 {
                return Ok(ready_now);
            }
            // Condition was consumed before we re-checked; retry.
            continue;
        }
        if !registered.is_empty() && (canceled || deadline.is_expired(now)) {
            for (idx, id) in registered {
                targets[idx].0.inner.lock().wait_queue.remove(id);
            }
            return if canceled {
                Err(WaitError::Canceled)
            } else {
                Err(WaitError::TimedOut)
            };
        }
        let waiter_id = registered.first().map(|&(_, id)| id).unwrap_or(0);
        let outcome = parker.park(ParkRequest {
            waiter_id,
            token,
            mask: union_mask,
            deadline,
            cancel,
        });
        for (idx, id) in registered {
            targets[idx].0.inner.lock().wait_queue.remove(id);
        }
        let now = parker.now();
        let canceled = cancel.is_canceled();
        let mut ready_after = 0u64;
        for (i, &(ev, mask)) in targets.iter().enumerate() {
            if i < 64 && !ev.inner.lock().bits.intersection(mask).is_empty() {
                ready_after |= 1u64 << i;
            }
        }
        if ready_after != 0 {
            return Ok(ready_after);
        }
        if canceled || outcome == ParkOutcome::Canceled {
            return Err(WaitError::Canceled);
        }
        if deadline.is_expired(now) || outcome == ParkOutcome::TimedOut {
            return Err(WaitError::TimedOut);
        }
        // Spurious wakeup or the condition was consumed; re-register.
    }
}

impl Default for EventState {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for EventState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock();
        f.debug_struct("EventState")
            .field("bits", &guard.bits)
            .field("waiters", &guard.wait_queue.len())
            .finish()
    }
}
