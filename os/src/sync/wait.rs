//! Waiter queue used by [`EventState`](super::EventState).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::mask::EventMask;

/// Unique registration id for one pending wait.
pub type WaiterId = u64;

/// Caller-chosen identity of a waiter (typically a task/thread id).
///
/// Tokens are returned with wakeups so the scheduler adapter can make the
/// corresponding task runnable.  Multiple tokens may wait on the same
/// [`EventState`](super::EventState), and one token may wait on different
/// event states at different times (but only on one pending wait per state at
/// a time).
pub type WaiterToken = u64;

static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

fn alloc_waiter_id() -> WaiterId {
    NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed)
}

/// A pending waiter entry (immutable snapshot exposed for diagnostics/tests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitEntry {
    pub id: WaiterId,
    pub token: WaiterToken,
    pub mask: EventMask,
}

/// Description of a waiter whose condition was satisfied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WokenWaiter {
    pub id: WaiterId,
    pub token: WaiterToken,
    /// Intersection of the waiter's request mask with the ready event bits.
    pub events: EventMask,
}

/// FIFO queue of pending waiters.
///
/// The queue itself is not synchronized; it lives inside
/// [`EventState`](super::EventState)'s IRQ-safe critical section so checking
/// event bits and registering/removing a waiter are atomic with respect to
/// `notify()` and `clear()`.
#[derive(Default)]
pub struct WaitQueue {
    entries: Vec<WaitEntry>,
}

impl WaitQueue {
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> core::slice::Iter<'_, WaitEntry> {
        self.entries.iter()
    }

    /// True if a waiter with this registration id is still pending.
    pub fn contains(&self, id: WaiterId) -> bool {
        self.entries.iter().any(|e| e.id == id)
    }

    /// Append a pending waiter.  Returns its unique registration id.
    ///
    /// An empty mask is rejected by debug assertion; `EventState::wait_events`
    /// returns immediately for an empty mask and never enqueues one.
    pub fn enqueue(&mut self, token: WaiterToken, mask: EventMask) -> WaiterId {
        debug_assert!(!mask.is_empty(), "cannot wait on an empty event mask");
        let id = alloc_waiter_id();
        self.entries.push(WaitEntry { id, token, mask });
        id
    }

    /// Remove a pending waiter by registration id.  Idempotent.
    pub fn remove(&mut self, id: WaiterId) -> bool {
        if let Some(pos) = self.entries.iter().position(|e| e.id == id) {
            self.entries.remove(pos);
            true
        } else {
            false
        }
    }

    /// Detach all waiters whose requested mask intersects `ready` and return
    /// them in FIFO order with the satisfied event subset.
    ///
    /// Waiters whose mask has no intersection stay queued.  A waiter can be
    /// detached at most once; later wakeups cannot report it again.
    pub fn take_ready(&mut self, ready: EventMask) -> Vec<WokenWaiter> {
        let mut woken = Vec::new();
        let mut idx = 0;
        while idx < self.entries.len() {
            let entry = self.entries[idx];
            let matched = entry.mask.intersection(ready);
            if matched.is_empty() {
                idx += 1;
            } else {
                self.entries.remove(idx);
                woken.push(WokenWaiter {
                    id: entry.id,
                    token: entry.token,
                    events: matched,
                });
            }
        }
        woken
    }
}
