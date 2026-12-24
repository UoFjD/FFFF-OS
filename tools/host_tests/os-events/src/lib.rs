//! Offline host mock tests for `os/src/sync/`.
//!
//! The real `no_std` module is pulled in verbatim with `#[path]`; tests provide
//! a mock scheduler/parker (condition variable + controllable clock + wake
//! latch) and exercise the race boundaries the kernel scheduler adapter must
//! preserve later.

extern crate alloc;

#[path = "../../../../os/src/sync/mod.rs"]
pub mod sync;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::sync::{
        Cancel, CancelToken, Deadline, EventMask, EventState, NeverCancel, ParkOutcome,
        ParkRequest, WaitError, WaitParker, WaitQueue, WaiterId, WakeBatch,
    };

    #[derive(Default)]
    struct SchedState {
        now: u64,
        /// Latched wakeups: `wake(token)` sets this even if the thread is not
        /// parked yet, preventing lost wakeups in the register->park window.
        wake: BTreeMap<u64, bool>,
        /// Currently parked tokens -> registration id.
        parked: BTreeMap<u64, WaiterId>,
        /// Number of times each token entered `park`.
        park_calls: BTreeMap<u64, usize>,
    }

    /// Mock scheduler implementing the `WaitParker` contract race-free.
    struct MockScheduler {
        state: Mutex<SchedState>,
        cv: Condvar,
    }

    impl MockScheduler {
        fn new(start: u64) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(SchedState {
                    now: start,
                    ..SchedState::default()
                }),
                cv: Condvar::new(),
            })
        }

        fn now(&self) -> u64 {
            self.state.lock().unwrap().now
        }

        fn advance(&self, delta: u64) {
            let mut st = self.state.lock().unwrap();
            st.now += delta;
            self.cv.notify_all();
        }

        /// Latch a wakeup for `token`; callable from any thread/IRQ context.
        fn wake(&self, token: u64) {
            let mut st = self.state.lock().unwrap();
            st.wake.insert(token, true);
            self.cv.notify_all();
        }

        fn wake_batch(&self, batch: WakeBatch) {
            for w in batch {
                self.wake(w.token);
            }
        }

        fn is_parked(&self, token: u64) -> bool {
            self.state.lock().unwrap().parked.contains_key(&token)
        }

        fn park_calls(&self, token: u64) -> usize {
            self.state
                .lock()
                .unwrap()
                .park_calls
                .get(&token)
                .copied()
                .unwrap_or(0)
        }

        /// Wait until `token` has entered `park` at least `min_calls` times and
        /// is currently parked.
        fn wait_parked(&self, token: u64, min_calls: usize) {
            let mut st = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let calls = st.park_calls.get(&token).copied().unwrap_or(0);
                if st.parked.contains_key(&token) && calls >= min_calls {
                    return;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for token {token} to park (calls={calls}, min={min_calls}, parked={})",
                    st.parked.contains_key(&token)
                );
                let (guard, _timeout) = self.cv.wait_timeout(st, remaining).unwrap();
                st = guard;
            }
        }

        fn park(&self, req: ParkRequest<'_>) -> ParkOutcome {
            let mut st = self.state.lock().unwrap();
            *st.park_calls.entry(req.token).or_insert(0) += 1;
            loop {
                // Cancellation and deadline are checked under the scheduler
                // lock before sleeping; `wake()` also takes this lock.
                if req.cancel.is_canceled() {
                    st.wake.remove(&req.token);
                    st.parked.remove(&req.token);
                    self.cv.notify_all();
                    return ParkOutcome::Canceled;
                }
                if st.wake.remove(&req.token).unwrap_or(false) {
                    st.parked.remove(&req.token);
                    self.cv.notify_all();
                    return ParkOutcome::Woken;
                }
                if req.deadline.is_expired(st.now) {
                    st.parked.remove(&req.token);
                    self.cv.notify_all();
                    return ParkOutcome::TimedOut;
                }
                st.parked.insert(req.token, req.waiter_id);
                self.cv.notify_all();
                st = self.cv.wait(st).unwrap();
            }
        }
    }

    impl WaitParker for MockParker {
        fn token(&self) -> u64 {
            self.token
        }

        fn now(&self) -> u64 {
            self.sched.now()
        }

        fn park(&mut self, request: ParkRequest<'_>) -> ParkOutcome {
            if let Some(hook) = self.on_park.take() {
                hook();
            }
            self.sched.park(request)
        }
    }

    struct MockParker {
        sched: Arc<MockScheduler>,
        token: u64,
        /// Optional one-shot hook run at `park` entry (after registration,
        /// before blocking) to deterministically exercise race windows.
        on_park: Option<Box<dyn FnOnce()>>,
    }

    impl MockParker {
        fn new(sched: &Arc<MockScheduler>, token: u64) -> Self {
            Self {
                sched: sched.clone(),
                token,
                on_park: None,
            }
        }

        fn with_hook(
            sched: &Arc<MockScheduler>,
            token: u64,
            hook: impl FnOnce() + 'static,
        ) -> Self {
            Self {
                sched: sched.clone(),
                token,
                on_park: Some(Box::new(hook)),
            }
        }
    }

    fn spawn_waiter(
        ev: Arc<EventState>,
        sched: &Arc<MockScheduler>,
        token: u64,
        mask: EventMask,
        deadline: Deadline,
    ) -> JoinHandle<Result<EventMask, WaitError>> {
        let sched = sched.clone();
        thread::spawn(move || {
            let never = NeverCancel;
            let mut parker = MockParker::new(&sched, token);
            ev.wait_events(mask, deadline, &never, &mut parker)
        })
    }

    #[test]
    fn event_mask_bits_and_operators() {
        assert!(EventMask::NONE.is_empty());
        assert_eq!(EventMask::READABLE.bits(), 1);
        assert_eq!(EventMask::WRITABLE.bits(), 2);
        assert_eq!(EventMask::PEER_CLOSED.bits(), 4);
        assert_eq!(EventMask::TERMINATED.bits(), 8);
        assert_eq!(EventMask::SIGCHLD.bits(), 16);
        assert_eq!(EventMask::ERROR.bits(), 32);
        assert!(EventMask::ALL
            .contains(EventMask::READABLE | EventMask::WRITABLE | EventMask::PEER_CLOSED));
        assert!(
            EventMask::ALL.contains(EventMask::TERMINATED | EventMask::SIGCHLD | EventMask::ERROR)
        );

        let m = EventMask::READABLE | EventMask::PEER_CLOSED;
        assert!(m.contains(EventMask::READABLE));
        assert!(!m.contains(EventMask::WRITABLE));
        assert!(m.intersects(EventMask::READABLE | EventMask::ERROR));
        assert!(!m.intersects(EventMask::WRITABLE));
        assert_eq!(m & EventMask::READABLE, EventMask::READABLE);
        assert_eq!(m & EventMask::WRITABLE, EventMask::NONE);
        assert_eq!(
            m.union(EventMask::WRITABLE),
            EventMask::READABLE | EventMask::WRITABLE | EventMask::PEER_CLOSED
        );
        assert_eq!(m.difference(EventMask::READABLE), EventMask::PEER_CLOSED);
        assert_eq!(EventMask::from_bits_truncate(0xffff_ffff), EventMask::ALL);
        assert_eq!(EventMask::from_bits(0x8000_0001).bits(), 0x8000_0001);

        let mut x = EventMask::NONE;
        x |= EventMask::READABLE;
        x |= EventMask::SIGCHLD;
        assert_eq!(x, EventMask::READABLE | EventMask::SIGCHLD);
        x &= !EventMask::READABLE;
        assert_eq!(x, EventMask::SIGCHLD);

        assert_eq!(format!("{:?}", EventMask::NONE), "NONE");
        assert_eq!(
            format!("{:?}", EventMask::READABLE | EventMask::PEER_CLOSED),
            "READABLE|PEER_CLOSED"
        );
        assert_eq!(format!("{:?}", EventMask::from_bits(0x8000)), "0x8000");
    }

    #[test]
    fn deadline_semantics() {
        assert!(!Deadline::Infinite.is_expired(u64::MAX));
        assert!(!Deadline::at(100).is_expired(99));
        assert!(Deadline::at(100).is_expired(100));
        assert!(Deadline::at(100).is_expired(101));
        assert_eq!(Deadline::after(100, 50), Deadline::at(150));
        assert_eq!(Deadline::after(u64::MAX, 50), Deadline::at(u64::MAX));
        assert_eq!(Deadline::INFINITE, Deadline::infinite());
    }

    #[test]
    fn wait_queue_fifo_partial_wake_and_remove() {
        let mut q = WaitQueue::new();
        assert!(q.is_empty());
        let id1 = q.enqueue(11, EventMask::READABLE | EventMask::PEER_CLOSED);
        let id2 = q.enqueue(22, EventMask::WRITABLE);
        let id3 = q.enqueue(33, EventMask::READABLE);
        assert_eq!(q.len(), 3);
        assert!(id1 < id2 && id2 < id3);
        assert!(q.contains(id2));

        // READABLE only detaches waiters 11 and 33 in FIFO order; 22 stays.
        let woken = q.take_ready(EventMask::READABLE);
        assert_eq!(woken.len(), 2);
        assert_eq!(woken[0].id, id1);
        assert_eq!(woken[0].token, 11);
        // Only READABLE was ready, even though waiter 11 also requested PEER_CLOSED.
        assert_eq!(woken[0].events, EventMask::READABLE);
        assert_eq!(woken[1].id, id3);
        assert_eq!(woken[1].token, 33);
        assert_eq!(woken[1].events, EventMask::READABLE);
        assert_eq!(q.len(), 1);
        assert!(!q.contains(id1));
        assert!(q.contains(id2));

        // Already detached ids cannot wake twice and remove is idempotent.
        assert!(!q.remove(id1));
        assert!(q.remove(id2));
        assert!(!q.remove(id2));
        assert!(q.is_empty());
        assert!(q.take_ready(EventMask::ALL).is_empty());
    }

    #[test]
    fn sticky_bits_make_wait_immediate() {
        let ev = EventState::new();
        let sched = MockScheduler::new(1_000);
        assert_eq!(ev.try_wait(EventMask::READABLE), EventMask::NONE);

        let batch = ev.notify(EventMask::READABLE | EventMask::WRITABLE);
        assert!(batch.is_empty());
        assert_eq!(ev.bits(), EventMask::READABLE | EventMask::WRITABLE);
        assert_eq!(
            ev.try_wait(EventMask::READABLE | EventMask::SIGCHLD),
            EventMask::READABLE
        );

        let never = NeverCancel;
        let mut parker = MockParker::new(&sched, 1);
        let res = ev.wait_events(EventMask::READABLE, Deadline::Infinite, &never, &mut parker);
        assert_eq!(res, Ok(EventMask::READABLE));
        assert_eq!(sched.park_calls(1), 0);
        assert_eq!(ev.waiters(), 0);

        ev.clear(EventMask::READABLE);
        assert_eq!(ev.bits(), EventMask::WRITABLE);
        assert_eq!(ev.try_wait(EventMask::READABLE), EventMask::NONE);
        assert_eq!(
            ev.wait_events(
                EventMask::READABLE | EventMask::WRITABLE,
                Deadline::Infinite,
                &never,
                &mut parker
            ),
            Ok(EventMask::WRITABLE)
        );
        assert_eq!(sched.park_calls(1), 0);
    }

    #[test]
    fn empty_mask_returns_immediately_without_parking() {
        let ev = EventState::new();
        let sched = MockScheduler::new(0);
        let never = NeverCancel;
        let mut parker = MockParker::new(&sched, 7);
        assert_eq!(
            ev.wait_events(EventMask::NONE, Deadline::Infinite, &never, &mut parker),
            Ok(EventMask::NONE)
        );
        assert_eq!(sched.park_calls(7), 0);
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn single_waiter_parks_and_wakes_on_notify() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let handle = spawn_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE,
            Deadline::Infinite,
        );
        sched.wait_parked(1, 1);
        assert_eq!(ev.waiters(), 1);
        assert!(sched.is_parked(1));

        let batch = ev.notify(EventMask::READABLE);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.as_slice()[0].token, 1);
        assert_eq!(batch.as_slice()[0].events, EventMask::READABLE);
        // Notify detached the waiter immediately and set sticky bits.
        assert_eq!(ev.waiters(), 0);
        assert_eq!(ev.bits(), EventMask::READABLE);
        // Even if scheduler dispatch is delayed, sticky bits let the waiter
        // resolve once it runs.
        sched.wake_batch(batch);

        assert_eq!(handle.join().unwrap(), Ok(EventMask::READABLE));
        assert_eq!(sched.park_calls(1), 1);
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn partial_mask_returns_only_ready_subset() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let handle = spawn_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE | EventMask::WRITABLE,
            Deadline::Infinite,
        );
        sched.wait_parked(1, 1);

        let batch = ev.notify(EventMask::WRITABLE);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch.as_slice()[0].events, EventMask::WRITABLE);
        sched.wake_batch(batch);

        assert_eq!(handle.join().unwrap(), Ok(EventMask::WRITABLE));
        assert_eq!(ev.waiters(), 0);
        assert_eq!(ev.bits(), EventMask::WRITABLE);
    }

    #[test]
    fn multiple_waiters_wake_by_mask_in_fifo_order() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        // Spawn/wait one at a time so registration order is deterministic.
        let h1 = spawn_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE | EventMask::PEER_CLOSED,
            Deadline::Infinite,
        );
        sched.wait_parked(1, 1);
        let h2 = spawn_waiter(
            ev.clone(),
            &sched,
            2,
            EventMask::READABLE,
            Deadline::Infinite,
        );
        sched.wait_parked(2, 1);
        let h3 = spawn_waiter(
            ev.clone(),
            &sched,
            3,
            EventMask::WRITABLE,
            Deadline::Infinite,
        );
        sched.wait_parked(3, 1);
        assert_eq!(ev.waiters(), 3);

        let batch = ev.notify(EventMask::READABLE);
        assert_eq!(batch.len(), 2);
        let tokens: Vec<u64> = batch.iter().map(|w| w.token).collect();
        assert_eq!(tokens, vec![1, 2]);
        assert_eq!(batch.as_slice()[0].events, EventMask::READABLE);
        assert_eq!(batch.as_slice()[1].events, EventMask::READABLE);
        // Waiter 3 requested only WRITABLE and must remain queued.
        assert_eq!(ev.waiters(), 1);
        assert!(sched.is_parked(3));
        sched.wake_batch(batch);

        assert_eq!(h1.join().unwrap(), Ok(EventMask::READABLE));
        assert_eq!(h2.join().unwrap(), Ok(EventMask::READABLE));
        assert!(sched.is_parked(3));
        assert_eq!(ev.waiters(), 1);

        let batch2 = ev.notify(EventMask::WRITABLE);
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2.as_slice()[0].token, 3);
        assert_eq!(batch2.as_slice()[0].events, EventMask::WRITABLE);
        sched.wake_batch(batch2);
        assert_eq!(h3.join().unwrap(), Ok(EventMask::WRITABLE));
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn timeout_while_parked_and_no_stale_waiter() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(1_000);
        let handle = spawn_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE,
            Deadline::after(1_000, 100),
        );
        sched.wait_parked(1, 1);
        assert_eq!(ev.waiters(), 1);

        sched.advance(99);
        assert!(sched.is_parked(1));
        assert_eq!(ev.waiters(), 1);
        assert_eq!(sched.park_calls(1), 1);

        sched.advance(1);
        assert_eq!(handle.join().unwrap(), Err(WaitError::TimedOut));
        assert_eq!(ev.waiters(), 0);
        // A later notification cannot wake the timed-out registration.
        assert!(ev.notify(EventMask::READABLE).is_empty());
        assert_eq!(ev.bits(), EventMask::READABLE);
    }

    #[test]
    fn expired_deadline_does_not_park_or_register() {
        let ev = EventState::new();
        let sched = MockScheduler::new(500);
        let never = NeverCancel;
        let mut parker = MockParker::new(&sched, 9);
        assert_eq!(
            ev.wait_events(EventMask::READABLE, Deadline::at(500), &never, &mut parker),
            Err(WaitError::TimedOut)
        );
        assert_eq!(sched.park_calls(9), 0);
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn cancel_while_parked_wakes_and_cleans_queue() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let cancel = Arc::new(CancelToken::new());
        let cancel_thread = cancel.clone();
        let ev_thread = ev.clone();
        let sched_thread = sched.clone();
        let handle = thread::spawn(move || {
            let mut parker = MockParker::new(&sched_thread, 1);
            ev_thread.wait_events(
                EventMask::READABLE,
                Deadline::Infinite,
                cancel_thread.as_ref(),
                &mut parker,
            )
        });
        sched.wait_parked(1, 1);
        assert_eq!(ev.waiters(), 1);

        cancel.cancel();
        sched.wake(1);
        assert_eq!(handle.join().unwrap(), Err(WaitError::Canceled));
        assert_eq!(ev.waiters(), 0);
        assert!(!sched.is_parked(1));
        assert!(ev.notify(EventMask::READABLE).is_empty());
    }

    #[test]
    fn pre_canceled_wait_returns_canceled_without_parking() {
        let ev = EventState::new();
        let sched = MockScheduler::new(0);
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut parker = MockParker::new(&sched, 4);
        assert_eq!(
            ev.wait_events(
                EventMask::READABLE,
                Deadline::Infinite,
                &cancel,
                &mut parker
            ),
            Err(WaitError::Canceled)
        );
        assert_eq!(sched.park_calls(4), 0);
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn ready_event_has_priority_over_cancel_and_timeout() {
        // Cancel + notify racing: if notification set the sticky bit before
        // the waiter resolves, the ready event wins with a single outcome.
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let cancel = Arc::new(CancelToken::new());
        let cancel_thread = cancel.clone();
        let ev_thread = ev.clone();
        let sched_thread = sched.clone();
        let handle = thread::spawn(move || {
            let mut parker = MockParker::new(&sched_thread, 1);
            ev_thread.wait_events(
                EventMask::READABLE,
                Deadline::at(10),
                cancel_thread.as_ref(),
                &mut parker,
            )
        });
        sched.wait_parked(1, 1);

        let batch = ev.notify(EventMask::READABLE);
        assert_eq!(batch.len(), 1);
        cancel.cancel();
        sched.advance(10);
        sched.wake_batch(batch);

        assert_eq!(handle.join().unwrap(), Ok(EventMask::READABLE));
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn cancel_has_priority_over_expired_deadline() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let cancel = Arc::new(CancelToken::new());
        let cancel_thread = cancel.clone();
        let ev_thread = ev.clone();
        let sched_thread = sched.clone();
        let handle = thread::spawn(move || {
            let mut parker = MockParker::new(&sched_thread, 1);
            ev_thread.wait_events(
                EventMask::READABLE,
                Deadline::at(10),
                cancel_thread.as_ref(),
                &mut parker,
            )
        });
        sched.wait_parked(1, 1);

        cancel.cancel();
        sched.advance(10);
        sched.wake(1);

        assert_eq!(handle.join().unwrap(), Err(WaitError::Canceled));
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn notify_between_register_and_park_is_not_lost() {
        // Deterministic lost-wakeup regression: notification fires after the
        // waiter is registered but before the parker starts sleeping.
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let ev_for_hook = ev.clone();
        let sched_for_hook = sched.clone();
        let mut parker = MockParker::with_hook(&sched, 1, move || {
            assert_eq!(ev_for_hook.waiters(), 1);
            let batch = ev_for_hook.notify(EventMask::READABLE);
            assert_eq!(batch.len(), 1);
            sched_for_hook.wake_batch(batch);
        });
        let never = NeverCancel;
        let res = ev.wait_events(EventMask::READABLE, Deadline::Infinite, &never, &mut parker);
        assert_eq!(res, Ok(EventMask::READABLE));
        assert_eq!(sched.park_calls(1), 1);
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn wake_latched_before_park_returns_and_spurious_wake_rewaits() {
        // First park is woken by a latched wake(token) without any event bit;
        // wait_events must treat it as spurious, re-register and park again.
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let sched_hook = sched.clone();
        let ev_thread = ev.clone();
        let sched_thread = sched.clone();
        let handle = thread::spawn(move || {
            let mut parker = MockParker::with_hook(&sched_thread, 1, move || {
                sched_hook.wake(1);
            });
            let never = NeverCancel;
            ev_thread.wait_events(EventMask::READABLE, Deadline::Infinite, &never, &mut parker)
        });
        // Second park proves the waiter re-registered after the wakeup.
        sched.wait_parked(1, 2);
        assert_eq!(ev.waiters(), 1);
        assert_eq!(sched.park_calls(1), 2);

        let batch = ev.notify(EventMask::READABLE);
        assert_eq!(batch.len(), 1);
        sched.wake_batch(batch);
        assert_eq!(handle.join().unwrap(), Ok(EventMask::READABLE));
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn condition_consumed_before_resume_re_waits() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let handle = spawn_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE | EventMask::WRITABLE,
            Deadline::Infinite,
        );
        sched.wait_parked(1, 1);

        let batch = ev.notify(EventMask::READABLE);
        assert_eq!(batch.len(), 1);
        ev.clear(EventMask::READABLE);
        sched.wake_batch(batch);

        // Waiter sees READABLE already consumed and parks again.
        sched.wait_parked(1, 2);
        assert_eq!(ev.waiters(), 1);

        let batch2 = ev.notify(EventMask::WRITABLE);
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2.as_slice()[0].events, EventMask::WRITABLE);
        sched.wake_batch(batch2);
        assert_eq!(handle.join().unwrap(), Ok(EventMask::WRITABLE));
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn concurrent_notifies_detach_waiter_exactly_once() {
        for round in 0..40u64 {
            let ev = Arc::new(EventState::new());
            let sched = MockScheduler::new(0);
            let handle = spawn_waiter(
                ev.clone(),
                &sched,
                1,
                EventMask::READABLE,
                Deadline::Infinite,
            );
            sched.wait_parked(1, 1);

            let ev1 = ev.clone();
            let ev2 = ev.clone();
            let n1 = thread::spawn(move || ev1.notify(EventMask::READABLE).len());
            let n2 = thread::spawn(move || ev2.notify(EventMask::READABLE).len());
            let total = n1.join().unwrap() + n2.join().unwrap();
            assert_eq!(total, 1, "round {round}: waiter detached more than once");
            assert_eq!(ev.waiters(), 0);

            sched.wake(1);
            assert_eq!(handle.join().unwrap(), Ok(EventMask::READABLE));
            assert_eq!(ev.waiters(), 0);
        }
    }

    #[test]
    fn many_waiters_partial_notify_stress() {
        const READS: u64 = 12;
        const WRITES: u64 = 12;
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let (tx, rx) = mpsc::channel();

        let mut handles = Vec::new();
        for i in 0..(READS + WRITES) {
            let token = i + 1;
            let mask = if i < READS {
                EventMask::READABLE
            } else {
                EventMask::WRITABLE
            };
            let ev = ev.clone();
            let sched = sched.clone();
            let tx = tx.clone();
            handles.push(thread::spawn(move || {
                let never = NeverCancel;
                let mut parker = MockParker::new(&sched, token);
                let res = ev.wait_events(mask, Deadline::Infinite, &never, &mut parker);
                tx.send((token, mask, res)).unwrap();
            }));
        }
        drop(tx);

        for token in 1..=(READS + WRITES) {
            sched.wait_parked(token, 1);
        }
        assert_eq!(ev.waiters(), (READS + WRITES) as usize);

        let read_batch = ev.notify(EventMask::READABLE);
        assert_eq!(read_batch.len() as u64, READS);
        assert_eq!(ev.waiters() as u64, WRITES);
        sched.wake_batch(read_batch);

        let mut got_reads = 0u64;
        while got_reads < READS {
            let (token, mask, res) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(mask, EventMask::READABLE);
            assert!(token <= READS);
            assert_eq!(res, Ok(EventMask::READABLE));
            got_reads += 1;
        }
        assert_eq!(ev.waiters() as u64, WRITES);

        let write_batch = ev.notify(EventMask::WRITABLE);
        assert_eq!(write_batch.len() as u64, WRITES);
        assert_eq!(ev.waiters(), 0);
        sched.wake_batch(write_batch);

        let mut got_writes = 0u64;
        while got_writes < WRITES {
            let (token, mask, res) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(mask, EventMask::WRITABLE);
            assert!(token > READS);
            assert_eq!(res, Ok(EventMask::WRITABLE));
            got_writes += 1;
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(ev.waiters(), 0);
        assert_eq!(ev.bits(), EventMask::READABLE | EventMask::WRITABLE);
    }

    #[test]
    fn cancel_trait_object_and_event_state_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<EventState>();
        assert_send_sync::<CancelToken>();

        let cancel = CancelToken::new();
        let dyn_cancel: &dyn Cancel = &cancel;
        assert!(!dyn_cancel.is_canceled());
        cancel.cancel();
        assert!(dyn_cancel.is_canceled());
        cancel.reset();
        assert!(!dyn_cancel.is_canceled());
    }
}
