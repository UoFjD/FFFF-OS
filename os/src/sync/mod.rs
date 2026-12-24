//! Unified waitable event / wait-queue skeleton.
//!
//! This module provides the object-agnostic primitives that Process/Thread,
//! Pipe, UDP socket, UART/console and PageFS request paths share:
//!
//! * [`EventMask`] — condition bits (`READABLE`, `WRITABLE`, `PEER_CLOSED`,
//!   `TERMINATED`, `SIGCHLD`, `ERROR`).
//! * [`WaitQueue`] — FIFO waiter registrations.
//! * [`EventState`] — atomically guarded `(bits, wait_queue)` with
//!   `notify(events)` and `wait_events(mask, deadline, cancel, parker)`.
//! * [`WaitParker`] / [`Cancel`] / [`Deadline`] — the small interface between
//!   the event state and the scheduler.
//!
//! Design constraints:
//! * No Zircon-style `KernelObject/Rights/Channel/Port` hierarchy and no async
//!   runtime: one level-triggered sticky bit set + waiter queue per object.
//! * Single-hart atomicity: checking bits and registering/withdrawing a waiter
//!   happen in one IRQ-safe critical section.  The lock is a leaf lock and is
//!   never held while a waiter is parked or while wake callbacks run.
//! * `park`/`wake` remains the user-facing futex; kernel-internal blocking
//!   paths migrate to `EventState::wait_events` + scheduler wakeups.

#![allow(dead_code)]

mod events;
mod lock;
mod mask;
mod sched;
mod wait;

#[allow(unused_imports)]
pub use events::{
    wait_on_many, Cancel, CancelToken, Deadline, EventState, NeverCancel, ParkOutcome, ParkRequest,
    WaitError, WaitParker, WakeBatch,
};
pub use mask::EventMask;
#[allow(unused_imports)]
pub use sched::{
    make_wait_token, split_wait_token, WaitState, WakeEffect, WAIT_TID_BITS, WAIT_TID_MASK,
};
#[allow(unused_imports)]
pub use wait::{WaitEntry, WaitQueue, WaiterId, WaiterToken, WokenWaiter};
