//! Offline host tests for W2A-WAIT:
//! * kernel scheduler WaitParker adapter state machine (`os/src/sync/sched.rs`)
//!   with the real `EventState`/`WaitQueue` modules pulled in verbatim;
//! * UART overwrite ring policy (`os/src/drivers/uart/ring.rs`) and a mock
//!   non-blocking UART that exercises THRE-stuck writes, IRQ drain and RX
//!   overwrite counting.

extern crate alloc;

#[path = "../../../../os/src/sync/mod.rs"]
pub mod sync;

#[path = "../../../../os/src/drivers/uart/ring.rs"]
pub mod uart_ring;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use super::sync::{
        make_wait_token, split_wait_token, CancelToken, Deadline, EventMask, EventState,
        NeverCancel, ParkOutcome, ParkRequest, WaitError, WaitParker, WaitState, WaiterToken,
        WakeEffect,
    };
    use super::uart_ring::OverwriteRing;

    #[test]
    fn wait_token_generation_rejects_stale_aba_wake() {
        let mut ws = WaitState::new(7);
        let t1 = ws.issue_token();
        assert_eq!(split_wait_token(t1), (7, 1));
        assert_eq!(ws.wake(t1, ParkOutcome::Woken), WakeEffect::Latched);
        assert!(ws.has_latched_wake());

        // A new wait must discard the old latch and reject stale token t1.
        let t2 = ws.issue_token();
        assert_ne!(t1, t2);
        assert!(!ws.has_latched_wake());
        assert_eq!(ws.wake(t1, ParkOutcome::Woken), WakeEffect::Ignored);
        assert_eq!(ws.decide_park(t2, 1, Deadline::Infinite, 0, false), None);
        assert!(ws.is_blocked());
        assert_eq!(ws.wake(t2, ParkOutcome::Woken), WakeEffect::Unblocked);
        assert!(!ws.is_blocked());
        assert_eq!(
            ws.decide_park(t2, 1, Deadline::Infinite, 0, false),
            Some(ParkOutcome::Woken)
        );
        ws.finish(t2);
    }

    #[test]
    fn wait_latch_before_park_and_nested_scheduler_generation() {
        let mut ws = WaitState::new(3);
        let token = ws.issue_token();
        // IRQ/notifier fires between EventState registration and park():
        assert_eq!(ws.wake(token, ParkOutcome::Woken), WakeEffect::Latched);
        assert_eq!(
            ws.decide_park(token, 42, Deadline::Infinite, 100, false),
            Some(ParkOutcome::Woken)
        );
        assert!(!ws.is_blocked());
        assert_eq!(make_wait_token(3, 1), token);
    }

    #[test]
    fn wait_cancel_kill_and_timeout_single_winner() {
        let mut ws = WaitState::new(4);
        let token = ws.issue_token();
        assert_eq!(ws.decide_park(token, 9, Deadline::at(100), 50, false), None);
        assert!(ws.is_blocked());
        assert!(!ws.timeout_if_due(99));
        assert!(ws.timeout_if_due(100));
        assert!(!ws.is_blocked());
        // Wake after timeout cannot overwrite the single terminal outcome.
        assert_eq!(ws.wake(token, ParkOutcome::Woken), WakeEffect::Latched);
        assert_eq!(
            ws.decide_park(token, 9, Deadline::at(100), 100, false),
            Some(ParkOutcome::TimedOut)
        );

        let token2 = ws.issue_token();
        assert_eq!(
            ws.decide_park(token2, 10, Deadline::Infinite, 0, false),
            None
        );
        assert!(ws.cancel());
        assert_eq!(
            ws.decide_park(token2, 10, Deadline::Infinite, 0, false),
            Some(ParkOutcome::Canceled)
        );
        // Cancellation before park is latched too.
        let token3 = ws.issue_token();
        assert!(!ws.cancel());
        assert_eq!(
            ws.decide_park(token3, 11, Deadline::Infinite, 0, false),
            Some(ParkOutcome::Canceled)
        );
        ws.finish(token3);
    }

    // ---- Mock scheduler using WaitState (mirrors the kernel adapter) ----

    #[derive(Default)]
    struct SchedState {
        now: u64,
        waits: BTreeMap<u64, WaitState>,
        park_calls: BTreeMap<u64, usize>,
    }

    struct MockScheduler {
        state: Mutex<SchedState>,
        cv: Condvar,
        irq_thread_calls: AtomicUsize,
    }

    impl MockScheduler {
        fn new(start: u64) -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(SchedState {
                    now: start,
                    ..SchedState::default()
                }),
                cv: Condvar::new(),
                irq_thread_calls: AtomicUsize::new(0),
            })
        }

        fn issue(&self, tid: u64) -> WaiterToken {
            let mut st = self.state.lock().unwrap();
            let ws = st.waits.entry(tid).or_insert_with(|| WaitState::new(tid));
            ws.issue_token()
        }

        fn finish(&self, tid: u64, token: WaiterToken) {
            let mut st = self.state.lock().unwrap();
            if let Some(ws) = st.waits.get_mut(&tid) {
                ws.finish(token);
            }
        }

        fn wake(&self, token: WaiterToken) -> bool {
            let mut st = self.state.lock().unwrap();
            let (tid, _) = split_wait_token(token);
            let eff = match st.waits.get_mut(&tid) {
                Some(ws) => ws.wake(token, ParkOutcome::Woken),
                None => WakeEffect::Ignored,
            };
            self.cv.notify_all();
            matches!(eff, WakeEffect::Unblocked | WakeEffect::Latched)
        }

        fn cancel(&self, tid: u64) -> bool {
            let mut st = self.state.lock().unwrap();
            let unblocked = st
                .waits
                .get_mut(&tid)
                .map(|ws| ws.cancel())
                .unwrap_or(false);
            self.cv.notify_all();
            unblocked
        }

        fn advance(&self, delta: u64) -> bool {
            let mut st = self.state.lock().unwrap();
            st.now += delta;
            let now = st.now;
            let mut any = false;
            for ws in st.waits.values_mut() {
                if ws.timeout_if_due(now) {
                    any = true;
                }
            }
            self.cv.notify_all();
            any
        }

        fn wake_batch(&self, b: super::sync::WakeBatch) {
            for w in b {
                self.wake(w.token);
            }
        }

        fn wait_blocked(&self, tid: u64, min_calls: usize) {
            let mut st = self.state.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let calls = st.park_calls.get(&tid).copied().unwrap_or(0);
                let blocked = st.waits.get(&tid).map(|w| w.is_blocked()).unwrap_or(false);
                if blocked && calls >= min_calls {
                    return;
                }
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timeout waiting for tid {tid} parked calls={calls}"
                );
                let (guard, _) = self.cv.wait_timeout(st, rem).unwrap();
                st = guard;
            }
        }

        fn park_calls(&self, tid: u64) -> usize {
            self.state
                .lock()
                .unwrap()
                .park_calls
                .get(&tid)
                .copied()
                .unwrap_or(0)
        }

        fn park(&self, tid: u64, req: ParkRequest<'_>) -> ParkOutcome {
            let mut st = self.state.lock().unwrap();
            *st.park_calls.entry(tid).or_insert(0) += 1;
            loop {
                let now = st.now;
                let canceled = req.cancel.is_canceled();
                let ws = st
                    .waits
                    .get_mut(&tid)
                    .expect("wait state must be issued before park");
                match ws.decide_park(req.token, req.waiter_id, req.deadline, now, canceled) {
                    Some(outcome) => {
                        self.cv.notify_all();
                        return outcome;
                    }
                    None => {
                        self.cv.notify_all();
                        st = self.cv.wait(st).unwrap();
                    }
                }
            }
        }
    }

    struct MockParker {
        sched: Arc<MockScheduler>,
        tid: u64,
        token: WaiterToken,
        hook: Option<Box<dyn FnOnce()>>,
    }

    impl WaitParker for MockParker {
        fn token(&self) -> WaiterToken {
            self.token
        }
        fn now(&self) -> u64 {
            self.sched.state.lock().unwrap().now
        }
        fn park(&mut self, req: ParkRequest<'_>) -> ParkOutcome {
            if let Some(hook) = self.hook.take() {
                hook();
            }
            self.sched.park(self.tid, req)
        }
    }

    fn make_parker(sched: &Arc<MockScheduler>, tid: u64) -> MockParker {
        let token = sched.issue(tid);
        MockParker {
            sched: sched.clone(),
            tid,
            token,
            hook: None,
        }
    }

    fn spawn_event_waiter(
        ev: Arc<EventState>,
        sched: &Arc<MockScheduler>,
        tid: u64,
        mask: EventMask,
        deadline: Deadline,
    ) -> JoinHandle<Result<EventMask, WaitError>> {
        let sched = sched.clone();
        thread::spawn(move || {
            let never = NeverCancel;
            let mut parker = make_parker(&sched, tid);
            let res = ev.wait_events(mask, deadline, &never, &mut parker);
            sched.finish(tid, parker.token);
            res
        })
    }

    #[test]
    fn irq_wake_from_other_thread_and_lost_wake_window() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let handle = spawn_event_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE,
            Deadline::Infinite,
        );
        sched.wait_blocked(1, 1);
        // Simulate an IRQ thread calling notify + scheduler.wake(token).
        let ev_irq = ev.clone();
        let sched_irq = sched.clone();
        let irq = thread::spawn(move || {
            sched_irq.irq_thread_calls.fetch_add(1, Ordering::Relaxed);
            let batch = ev_irq.notify(EventMask::READABLE);
            sched_irq.wake_batch(batch);
        });
        irq.join().unwrap();
        assert_eq!(handle.join().unwrap(), Ok(EventMask::READABLE));
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn notify_between_registration_and_park_is_latched() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(0);
        let ev_hook = ev.clone();
        let sched_hook = sched.clone();
        let token = sched.issue(5);
        let mut parker = MockParker {
            sched: sched.clone(),
            tid: 5,
            token,
            hook: Some(Box::new(move || {
                let batch = ev_hook.notify(EventMask::READABLE);
                sched_hook.wake_batch(batch);
            })),
        };
        let never = NeverCancel;
        let res = ev.wait_events(EventMask::READABLE, Deadline::Infinite, &never, &mut parker);
        sched.finish(5, token);
        assert_eq!(res, Ok(EventMask::READABLE));
        assert_eq!(sched.park_calls(5), 1);
        assert_eq!(ev.waiters(), 0);
    }

    #[test]
    fn deadline_timeout_and_cancel_return_through_adapter() {
        let ev = Arc::new(EventState::new());
        let sched = MockScheduler::new(1_000);
        let h = spawn_event_waiter(
            ev.clone(),
            &sched,
            1,
            EventMask::READABLE,
            Deadline::at(1_100),
        );
        sched.wait_blocked(1, 1);
        sched.advance(99);
        assert_eq!(sched.park_calls(1), 1);
        sched.advance(1);
        assert_eq!(h.join().unwrap(), Err(WaitError::TimedOut));
        assert_eq!(ev.waiters(), 0);

        let ev2 = Arc::new(EventState::new());
        let cancel = Arc::new(CancelToken::new());
        let tid = 2u64;
        let token = sched.issue(tid);
        let cancel_thread = cancel.clone();
        let ev_thread = ev2.clone();
        let sched_thread = sched.clone();
        let h2 = thread::spawn(move || {
            let mut parker = MockParker {
                sched: sched_thread.clone(),
                tid,
                token,
                hook: None,
            };
            let res = ev_thread.wait_events(
                EventMask::READABLE,
                Deadline::Infinite,
                cancel_thread.as_ref(),
                &mut parker,
            );
            sched_thread.finish(tid, token);
            res
        });
        sched.wait_blocked(tid, 1);
        // Kernel kill path: cancel predicate + scheduler cancel latch.
        cancel.cancel();
        assert!(sched.cancel(tid));
        assert_eq!(h2.join().unwrap(), Err(WaitError::Canceled));
        assert_eq!(ev2.waiters(), 0);
    }

    #[test]
    fn multiple_waiters_partial_events_and_stress() {
        const N: u64 = 16;
        for round in 0..20u64 {
            let ev = Arc::new(EventState::new());
            let sched = MockScheduler::new(0);
            let mut handles = Vec::new();
            for i in 0..N {
                let tid = i + 1;
                let mask = if i % 2 == 0 {
                    EventMask::READABLE
                } else {
                    EventMask::WRITABLE
                };
                handles.push(spawn_event_waiter(
                    ev.clone(),
                    &sched,
                    tid,
                    mask,
                    Deadline::Infinite,
                ));
            }
            for i in 0..N {
                sched.wait_blocked(i + 1, 1);
            }
            let batch = ev.notify(EventMask::READABLE);
            assert_eq!(batch.len() as u64, N / 2);
            sched.wake_batch(batch);
            let batch = ev.notify(EventMask::WRITABLE);
            assert_eq!(batch.len() as u64, N / 2);
            sched.wake_batch(batch);
            for h in handles {
                let r = h.join().unwrap().unwrap();
                assert!(r == EventMask::READABLE || r == EventMask::WRITABLE);
            }
            assert_eq!(ev.waiters(), 0, "round {round}");
        }
    }

    #[test]
    fn concurrent_wake_cancel_timeout_single_winner_stress() {
        for round in 0..60u64 {
            let ev = Arc::new(EventState::new());
            let sched = MockScheduler::new(0);
            let cancel = Arc::new(CancelToken::new());
            let tid = 1 + (round % 7);
            let token = sched.issue(tid);
            let cancel_t = cancel.clone();
            let ev_t = ev.clone();
            let sched_t = sched.clone();
            let h = thread::spawn(move || {
                let mut parker = MockParker {
                    sched: sched_t.clone(),
                    tid,
                    token,
                    hook: None,
                };
                let res = ev_t.wait_events(
                    EventMask::READABLE,
                    Deadline::at(10 + round),
                    cancel_t.as_ref(),
                    &mut parker,
                );
                sched_t.finish(tid, token);
                res
            });
            sched.wait_blocked(tid, 1);
            let s1 = sched.clone();
            let s2 = sched.clone();
            let ev1 = ev.clone();
            let ev2 = ev.clone();
            let c = cancel.clone();
            let t1 = thread::spawn(move || {
                let b = ev1.notify(EventMask::READABLE);
                s1.wake_batch(b);
            });
            let t2 = thread::spawn(move || {
                c.cancel();
                s2.cancel(tid);
                s2.advance(100);
                let b = ev2.notify(EventMask::READABLE);
                s2.wake_batch(b);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            let res = h.join().unwrap();
            assert!(
                matches!(
                    res,
                    Ok(EventMask::READABLE) | Err(WaitError::Canceled) | Err(WaitError::TimedOut)
                ),
                "round {round}: unexpected {res:?}"
            );
            assert_eq!(ev.waiters(), 0, "round {round}: waiter leaked");
        }
    }

    // ---- UART overwrite ring and mock non-blocking driver ----

    #[test]
    fn uart_ring_overwrite_oldest_and_accounting() {
        let mut ring: OverwriteRing<4> = OverwriteRing::new();
        assert!(ring.is_empty());
        assert_eq!(ring.capacity(), 4);
        for b in b"ABCD".iter() {
            assert!(!ring.push(*b));
        }
        assert!(ring.is_full());
        assert_eq!(ring.overwritten(), 0);
        // Full push must return immediately, discard oldest ('A'), keep D.
        assert!(ring.push(b'E'));
        assert!(ring.push(b'F'));
        assert_eq!(ring.overwritten(), 2);
        assert_eq!(ring.pushed(), 6);
        let mut out = Vec::new();
        while let Some(b) = ring.pop() {
            out.push(b);
        }
        assert_eq!(out, b"CDEF");
        assert_eq!(ring.popped(), 4);
        assert!(ring.pop().is_none());
    }

    struct MockUart {
        tx: OverwriteRing<8>,
        rx: OverwriteRing<4>,
        thre_ready: Arc<AtomicBool>,
        rx_wire: Vec<u8>,
        tx_wire: Vec<u8>,
    }

    impl MockUart {
        fn new(thre_ready: Arc<AtomicBool>) -> Self {
            Self {
                tx: OverwriteRing::new(),
                rx: OverwriteRing::new(),
                thre_ready,
                rx_wire: Vec::new(),
                tx_wire: Vec::new(),
            }
        }

        /// Non-blocking write path: enqueue bytes and opportunistically pump
        /// while THRE is ready.  Never waits for THRE.
        fn write_bytes(&mut self, bytes: &[u8]) {
            self.tx.push_slice(bytes);
            self.pump();
        }

        fn pump(&mut self) {
            let mut sent = 0usize;
            while sent < 4 && self.thre_ready.load(Ordering::Acquire) {
                match self.tx.pop() {
                    Some(b) => {
                        self.tx_wire.push(b);
                        sent += 1;
                    }
                    None => break,
                }
            }
        }

        /// IRQ handler: drain staged RX wire into the RX overwrite ring and
        /// pump TX if hardware can accept it.
        fn irq(&mut self) {
            for b in self.rx_wire.drain(..) {
                self.rx.push(b);
            }
            self.pump();
        }
    }

    #[test]
    fn uart_write_never_blocks_when_thre_stuck_and_overwrites() {
        let ready = Arc::new(AtomicBool::new(false));
        let mut uart = MockUart::new(ready.clone());
        let (tx, rx) = mpsc::channel();
        let start = Instant::now();
        // Simulate a large log write with a dead/unplugged terminal.
        uart.write_bytes(&vec![b'x'; 10_000]);
        tx.send(()).unwrap();
        rx.recv_timeout(Duration::from_millis(200))
            .expect("write_bytes must return immediately with THRE stuck");
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(uart.tx.len(), uart.tx.capacity());
        assert!(uart.tx.overwritten() > 0);
        assert_eq!(uart.tx_wire.len(), 0);
        // The newest bytes are retained (overwrite-oldest policy).
        let kept: Vec<u8> = {
            let mut r = uart.tx;
            let mut v = Vec::new();
            while let Some(b) = r.pop() {
                v.push(b);
            }
            v
        };
        assert_eq!(kept, vec![b'x'; 8]);

        // Later, when THRE becomes ready, the IRQ drain path sends bytes
        // without any polling wait.
        let ready2 = Arc::new(AtomicBool::new(false));
        let mut uart2 = MockUart::new(ready2.clone());
        uart2.write_bytes(b"IRQLOG");
        assert_eq!(uart2.tx_wire.len(), 0);
        ready2.store(true, Ordering::Release);
        uart2.irq();
        assert_eq!(uart2.tx_wire, b"IRQL");
        uart2.irq();
        assert_eq!(uart2.tx_wire, b"IRQLOG");
        assert!(uart2.tx.is_empty());
    }

    #[test]
    fn uart_rx_ring_overwrite_semantics_and_irq_log_no_deadlock() {
        // RX full overwrite: oldest unread bytes are discarded and counted.
        let mut ring: OverwriteRing<4> = OverwriteRing::new();
        ring.push_slice(b"123456");
        assert_eq!(ring.len(), 4);
        assert_eq!(ring.overwritten(), 2);
        let mut got = Vec::new();
        while let Some(b) = ring.pop() {
            got.push(b);
        }
        assert_eq!(got, b"3456");

        // IRQ context enqueue + task context writer sharing a short lock (modelled
        // with a std Mutex): neither path waits on hardware; no deadlock.
        let ready = Arc::new(AtomicBool::new(true));
        let uart = Arc::new(Mutex::new(MockUart::new(ready)));
        let uart_irq = uart.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_irq = stop.clone();
        let irq_thread = thread::spawn(move || {
            while !stop_irq.load(Ordering::Acquire) {
                let mut g = uart_irq.lock().unwrap();
                g.rx_wire.extend_from_slice(b"rx!");
                g.irq();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut both_done = false;
        while Instant::now() < deadline {
            let mut g = uart.lock().unwrap();
            g.write_bytes(b"log\n");
            if g.tx.pushed() > 1000 && g.rx.overwritten() > 0 {
                both_done = true;
                break;
            }
        }
        stop.store(true, Ordering::Release);
        irq_thread.join().unwrap();
        assert!(both_done, "writer and IRQ thread should make progress");
        let g = uart.lock().unwrap();
        assert!(g.tx.pushed() > 0);
        assert!(g.rx.overwritten() > 0);
    }
}
