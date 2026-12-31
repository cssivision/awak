use std::collections::BTreeMap;
use std::future::poll_fn;
use std::io;
use std::mem;
use std::os::unix::io::RawFd;
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use slab::Slab;

use super::poller::Poller;
use crate::parking;
use crate::queue::Queue;

const DEFAULT_TIME_OP_SIZE: usize = 1000;
const READ: usize = 0;
const WRITE: usize = 1;
/// Reserved poller key for the signal self-pipe (`Slab` keys never exceed `isize::MAX`).
const SIGNAL_KEY: usize = usize::MAX - 1;

pub(crate) struct Reactor {
    block_on_count: AtomicUsize,
    unparker: parking::Unparker,
    ticker: AtomicUsize,
    poller: Poller,
    sources: Mutex<Slab<Arc<Source>>>,
    lock: Mutex<()>,
    timer_ops: Queue<TimerOp>,
    timers: Mutex<BTreeMap<(Instant, usize), Waker>>,
}

/// A single timer operation.
enum TimerOp {
    Insert(Instant, usize, Waker),
    Remove(Instant, usize),
}

impl Drop for Reactor {
    fn drop(&mut self) {
        self.unpark();
    }
}

impl Reactor {
    fn ticker(&self) -> usize {
        self.ticker.load(Ordering::SeqCst)
    }

    pub fn unpark(&self) -> bool {
        self.unparker.unpark()
    }

    pub fn add_block_on_count(&self) {
        self.block_on_count.fetch_add(1, Ordering::Relaxed);
    }

    pub fn sub_block_on_count(&self) {
        self.block_on_count.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn get() -> &'static Reactor {
        static REACTOR: OnceLock<Reactor> = OnceLock::new();
        REACTOR.get_or_init(|| {
            let (parker, unparker) = parking::pair();

            thread::Builder::new()
                .name("awak-reactor".to_owned())
                .spawn(move || {
                    // The last observed reactor tick.
                    let mut last_tick = 0;
                    // Number of sleeps since this thread has called `react()`.
                    let mut sleeps = 0u64;

                    loop {
                        let tick = Reactor::get().ticker();

                        if last_tick == tick {
                            let reactor_lock = if sleeps >= 10 {
                                // If no new ticks have occurred for a while, stop sleeping and spinning in
                                // this loop and just block on the reactor lock.
                                Some(Reactor::get().lock())
                            } else {
                                Reactor::get().try_lock()
                            };

                            if let Some(reactor_lock) = reactor_lock {
                                reactor_lock.react(None).ok();
                                last_tick = Reactor::get().ticker();
                                sleeps = 0;
                            }
                        } else {
                            last_tick = tick;
                        }

                        if Reactor::get().block_on_count.load(Ordering::Relaxed) > 0 {
                            // Exponential backoff from 50us to 10ms.
                            let delay_us = [50, 75, 100, 250, 500, 750, 1000, 2500, 5000]
                                .get(sleeps as usize)
                                .unwrap_or(&10_000);

                            if parker.park_timeout(Some(Duration::from_micros(*delay_us))) {
                                // If notified before timeout, reset the last tick and the sleep counter.
                                last_tick = Reactor::get().ticker();
                                sleeps = 0;
                            } else {
                                sleeps += 1;
                            }
                        }
                    }
                })
                .expect("spawn reactor thread fail");

            Reactor {
                unparker,
                block_on_count: AtomicUsize::new(0),
                ticker: AtomicUsize::new(0),
                poller: Poller::new(),
                sources: Mutex::new(Slab::new()),
                lock: Mutex::new(()),
                timer_ops: Queue::bound(DEFAULT_TIME_OP_SIZE),
                timers: Mutex::new(BTreeMap::new()),
            }
        })
    }

    pub fn try_lock(&self) -> Option<ReactorLock<'_>> {
        self.lock.try_lock().ok().map(|_guard| ReactorLock {
            reactor: self,
            _guard,
        })
    }

    pub fn lock(&self) -> ReactorLock<'_> {
        let _guard = self.lock.lock().unwrap();
        ReactorLock {
            reactor: self,
            _guard,
        }
    }

    fn react(&self, timeout: Option<Duration>) -> io::Result<()> {
        let mut wakers = Vec::new();
        // compute the timeout for blocking on I/O events.
        let next_timer = self.process_timers(&mut wakers);

        // compute the timeout for blocking on I/O events.
        let timeout = match (next_timer, timeout) {
            (None, None) => None,
            (Some(t), None) | (None, Some(t)) => Some(t),
            (Some(a), Some(b)) => Some(a.min(b)),
        };

        // Bump the ticker before polling I/O.
        let tick = self.ticker.fetch_add(1, Ordering::SeqCst).wrapping_add(1);

        let res = match self.poller.wait(timeout) {
            Ok(events) if events.is_empty() => {
                if timeout != Some(Duration::from_secs(0)) {
                    // The non-zero timeout was hit so fire ready timers.
                    self.process_timers(&mut wakers);
                }
                Ok(())
            }
            Ok(events) => {
                let mut signal_ready = false;
                let sources = self.sources.lock().unwrap();

                for ev in events.iter() {
                    if ev.key == SIGNAL_KEY {
                        signal_ready = true;
                        continue;
                    }
                    if let Some(source) = sources.get(ev.key) {
                        let mut states = source.states.lock().unwrap();

                        // Wake readers if a readability event was emitted.
                        //
                        // `closed` is a latch: once a hangup or error is seen
                        // the direction is finished and nothing clears it. It
                        // deliberately does not let `poll_ready` short-circuit
                        // -- see `bugs/closed-latch-read-spin.md`.
                        if ev.readable {
                            states.dirs[READ].tick = tick;
                            states.dirs[READ].ready = true;
                            states.dirs[READ].closed |= ev.read_closed;
                            wakers.append(&mut states.dirs[READ].wakers);
                        }

                        // Wake writers if a writability event was emitted.
                        if ev.writable {
                            states.dirs[WRITE].tick = tick;
                            states.dirs[WRITE].ready = true;
                            states.dirs[WRITE].closed |= ev.write_closed;
                            wakers.append(&mut states.dirs[WRITE].wakers);
                        }

                        // A one-shot registration is disarmed by the kernel as
                        // soon as *any* event for this descriptor is delivered.
                        // The direction that got the event above has its
                        // readiness bit set, so it is covered, but waiters on
                        // the other direction are still parked in `wakers`.
                        // Re-arm the descriptor for them or they would never be
                        // woken again (their `poll_ready` sees a non-empty
                        // `wakers` list and therefore skips `interest`).
                        #[cfg(not(feature = "edge-triggered"))]
                        {
                            let read_waiting = !states.dirs[READ].wakers.is_empty();
                            let write_waiting = !states.dirs[WRITE].wakers.is_empty();
                            if read_waiting || write_waiting {
                                let _ = self.interest(
                                    source.raw,
                                    source.key,
                                    read_waiting,
                                    write_waiting,
                                );
                            }
                        }
                    }
                }
                drop(sources);

                if signal_ready {
                    let raw = crate::signal::unix::deliver(&mut wakers);
                    if cfg!(not(feature = "edge-triggered")) {
                        let _ = self.interest(raw, SIGNAL_KEY, true, false);
                    }
                }
                Ok(())
            }
            // The syscall was interrupted.
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(()),
            // An actual error occurred.
            Err(err) => Err(err),
        };

        // Wake up ready tasks.
        for waker in wakers {
            waker.wake();
        }
        res
    }

    fn interest(&self, raw: RawFd, key: usize, read: bool, write: bool) -> io::Result<()> {
        self.poller.interest(raw, key, read, write)
    }

    pub fn insert_io(&self, raw: RawFd) -> io::Result<Arc<Source>> {
        let mut sources = self.sources.lock().unwrap();
        // Reserve the slab key before registering: the poller needs it, and a
        // descriptor registered under a placeholder key would have its events
        // attributed to whichever source owns key 0 until the first re-arm.
        let entry = sources.vacant_entry();
        let key = entry.key();
        self.poller.insert(raw, key)?;
        let source = Arc::new(Source {
            raw,
            key,
            states: Default::default(),
        });
        entry.insert(source.clone());
        Ok(source)
    }

    pub fn remove_io(&self, source: &Source) -> io::Result<()> {
        let mut sources = self.sources.lock().unwrap();
        sources.remove(source.key);
        self.poller.remove(source.raw)
    }

    pub(crate) fn register_signal(&self, raw: RawFd) -> io::Result<()> {
        self.poller.insert(raw, SIGNAL_KEY)?;
        if let Err(err) = self.poller.interest(raw, SIGNAL_KEY, true, false) {
            let _ = self.poller.remove(raw);
            return Err(err);
        }
        Ok(())
    }

    pub fn insert_timer(&self, when: Instant, waker: &Waker) -> usize {
        // Generate a new timer ID.
        static ID_GENERATOR: AtomicUsize = AtomicUsize::new(1);
        let id = ID_GENERATOR.fetch_add(1, Ordering::Relaxed);
        while self
            .timer_ops
            .push(TimerOp::Insert(when, id, waker.clone()))
            .is_err()
        {
            let mut timers = self.timers.lock().unwrap();
            self.process_timer_ops(&mut timers);
        }
        self.notify();
        id
    }

    pub fn remove_timer(&self, when: Instant, id: usize) {
        while self.timer_ops.push(TimerOp::Remove(when, id)).is_err() {
            let mut timers = self.timers.lock().unwrap();
            self.process_timer_ops(&mut timers);
        }
    }

    fn process_timers(&self, wakers: &mut Vec<Waker>) -> Option<Duration> {
        let mut timers = self.timers.lock().unwrap();
        self.process_timer_ops(&mut timers);
        let now = Instant::now();

        // Split timers into ready and pending timers.
        let pending = timers.split_off(&(now, 0));
        let ready = mem::replace(&mut *timers, pending);
        let dur = if ready.is_empty() {
            timers
                .keys()
                .next()
                .map(|(when, _)| when.saturating_duration_since(now))
        } else {
            Some(Duration::from_secs(0))
        };
        drop(timers);
        for (_, waker) in ready {
            wakers.push(waker);
        }
        dur
    }

    fn process_timer_ops(&self, timers: &mut MutexGuard<'_, BTreeMap<(Instant, usize), Waker>>) {
        for _ in 0..self.timer_ops.capacity() {
            match self.timer_ops.pop() {
                Ok(TimerOp::Insert(when, id, waker)) => {
                    timers.insert((when, id), waker);
                }
                Ok(TimerOp::Remove(when, id)) => {
                    timers.remove(&(when, id));
                }
                Err(_) => break,
            }
        }
    }

    pub fn notify(&self) {
        self.poller.notify().expect("failed to notify reactor");
    }
}

/// A lock on the reactor.
pub(crate) struct ReactorLock<'a> {
    reactor: &'a Reactor,
    _guard: MutexGuard<'a, ()>,
}

impl<'a> ReactorLock<'a> {
    pub fn react(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.reactor.react(timeout)
    }
}

/// A registered source of I/O events.
#[derive(Debug)]
pub(crate) struct Source {
    /// Raw file descriptor on Unix platforms.
    pub raw: RawFd,
    /// The key of this source obtained during registration.
    key: usize,
    /// Tasks interested in events on this source.
    states: Mutex<States>,
}

#[derive(Default, Debug)]
struct States {
    /// Readiness state for the read and write directions.
    dirs: [State; 2],
    /// Whether an edge-triggered registration is already armed.
    #[cfg(feature = "edge-triggered")]
    armed: bool,
}

#[derive(Default, Debug)]
struct State {
    /// Tasks waiting for the next event.
    wakers: Vec<Waker>,
    /// Last reactor tick that delivered an event.
    tick: usize,
    /// Whether an event has been delivered and not consumed yet.
    ready: bool,
    /// Whether the source has been closed in this direction.
    closed: bool,
}

impl Source {
    pub async fn readable(&self) -> io::Result<()> {
        self.readable_tick().await.map(|_| ())
    }

    pub async fn writable(&self) -> io::Result<()> {
        self.writable_tick().await.map(|_| ())
    }

    /// Waits until the source is readable and returns the readiness tick.
    pub async fn readable_tick(&self) -> io::Result<usize> {
        poll_fn(|cx| self.poll_ready(READ, cx)).await
    }

    /// Waits until the source is writable and returns the readiness tick.
    pub async fn writable_tick(&self) -> io::Result<usize> {
        poll_fn(|cx| self.poll_ready(WRITE, cx)).await
    }

    pub fn poll_readable_tick(&self, cx: &Context) -> Poll<io::Result<usize>> {
        self.poll_ready(READ, cx)
    }

    pub fn poll_writable_tick(&self, cx: &Context) -> Poll<io::Result<usize>> {
        self.poll_ready(WRITE, cx)
    }

    /// Clears the readiness bit for `op` unless a newer event has arrived.
    ///
    /// The `tick` comparison is what makes this safe under edge-triggered
    /// polling: the caller clears the bit it consumed, and if a newer event has
    /// landed in the meantime the tick no longer matches and the fresh
    /// readiness survives. Without it a late clear would erase an edge that
    /// nobody has read yet, and the source would go quiet with data pending.
    ///
    /// `closed` is deliberately left alone: a finished direction stays finished.
    /// It does not make `poll_ready` report ready on its own, so clearing it
    /// would only lose the information that the direction is done.
    pub fn clear_ready(&self, op: usize, tick: usize) {
        let mut states = self.states.lock().unwrap();
        let state = &mut states.dirs[op];
        if state.tick == tick {
            state.ready = false;
        }
    }

    pub fn clear_readable(&self, tick: usize) {
        self.clear_ready(READ, tick);
    }

    pub fn clear_writable(&self, tick: usize) {
        self.clear_ready(WRITE, tick);
    }

    pub fn poll_ready(&self, op: usize, cx: &Context) -> Poll<io::Result<usize>> {
        let mut states = self.states.lock().unwrap();
        // Only `ready` short-circuits. `closed` must not: it is a latch that
        // nothing clears, so returning `Ready` for it would report a hung-up
        // direction as readable forever, even with nothing to read. The caller
        // would then loop on `recv` -> `WouldBlock` -> clear `ready` ->
        // `poll_ready` -> `Ready`, without ever issuing a syscall. See
        // `bugs/closed-latch-read-spin.md`.
        if states.dirs[op].ready {
            return Poll::Ready(Ok(states.dirs[op].tick));
        }

        #[cfg(not(feature = "edge-triggered"))]
        let was_empty = states.dirs[op].wakers.is_empty();

        if states.dirs[op]
            .wakers
            .iter()
            .all(|w| !w.will_wake(cx.waker()))
        {
            states.dirs[op].wakers.push(cx.waker().clone());
        }

        #[cfg(feature = "edge-triggered")]
        if !states.armed {
            // Edge-triggered registrations stay armed for the lifetime of the
            // source, so events keep flowing without further `epoll_ctl` calls.
            //
            // This is the only place the key is written to the kernel for an
            // edge-triggered source, which is why `Poller::insert` must get it
            // right up front: between `insert` and this call the descriptor is
            // addressed with whatever `insert` used, and a peer reset in that
            // window reports `HUP`/`ERR` against that key.
            Reactor::get().interest(self.raw, self.key, true, true)?;
            states.armed = true;
        }

        #[cfg(not(feature = "edge-triggered"))]
        if was_empty {
            // One-shot registrations must be re-armed on every wait.
            Reactor::get().interest(
                self.raw,
                self.key,
                !states.dirs[READ].wakers.is_empty(),
                !states.dirs[WRITE].wakers.is_empty(),
            )?;
        }

        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    #[cfg(not(feature = "edge-triggered"))]
    use std::sync::atomic::AtomicBool;
    use std::task::Waker;

    /// Builds a `Source` over a socketpair, registered with the reactor.
    ///
    /// The peer end is returned so the test can drive readiness by writing to or
    /// shutting down the socket.
    fn socketpair_source() -> (Arc<Source>, std::os::unix::net::UnixStream) {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        let raw = {
            use std::os::unix::io::AsRawFd;
            a.as_raw_fd()
        };
        let source = Reactor::get().insert_io(raw).expect("register source");
        // Keep `a` alive for the lifetime of the test by leaking it; the
        // `Source` in the reactor holds only the raw fd.
        std::mem::forget(a);
        (source, b)
    }

    /// A no-op waker; the test drives `poll_ready` directly.
    fn noop_waker() -> Waker {
        use std::task::{RawWaker, RawWakerVTable};
        fn clone(_: *const ()) -> RawWaker {
            RawWaker::new(std::ptr::null(), &VTABLE)
        }
        fn noop(_: *const ()) {}
        static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
        unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
    }

    /// `closed` alone must not make `poll_ready` report ready.
    ///
    /// This is the invariant `bugs/closed-latch-read-spin.md` is about. It is
    /// checked on the state machine directly rather than by measuring throughput
    /// under load, so it cannot flake and does not depend on machine speed.
    ///
    /// The regression it guards: `poll_ready` returned `Ready` when
    /// `closed || ready`, so a hung-up direction reported ready forever even
    /// after the caller cleared `ready`. The caller's read loop then spun on
    /// `WouldBlock` without ever issuing a syscall.
    ///
    /// The invariant holds in both modes; the bug was only *reachable* with
    /// `edge-triggered` because one-shot re-arms on every wait and so refreshes
    /// the state before it can be observed.
    #[test]
    fn closed_without_ready_is_pending() {
        let (source, _peer) = socketpair_source();
        let waker = noop_waker();
        let cx = Context::from_waker(&waker);

        // Simulate what `react` does for a hangup: set `closed` but leave
        // `ready` false, which is the state after the caller consumed the event
        // and cleared the bit.
        {
            let mut states = source.states.lock().unwrap();
            states.dirs[READ].closed = true;
            states.dirs[READ].ready = false;
        }

        let polled = source.poll_ready(READ, &cx);
        assert!(
            matches!(polled, Poll::Pending),
            "poll_ready reported {} for a closed direction with no pending \
             readiness; the read loop will spin",
            match polled {
                Poll::Ready(_) => "Ready",
                Poll::Pending => "Pending",
            }
        );
    }

    /// `ready` alone must still short-circuit.
    #[test]
    fn ready_is_reported_immediately() {
        let (source, _peer) = socketpair_source();
        let waker = noop_waker();
        let cx = Context::from_waker(&waker);

        {
            let mut states = source.states.lock().unwrap();
            states.dirs[READ].tick = 42;
            states.dirs[READ].ready = true;
        }

        match source.poll_ready(READ, &cx) {
            Poll::Ready(Ok(tick)) => assert_eq!(tick, 42, "wrong tick reported"),
            _ => panic!("poll_ready should report ready when the bit is set"),
        }
    }

    /// Clearing a stale tick must not erase a newer readiness.
    #[test]
    fn clear_ignores_a_stale_tick() {
        let (source, _peer) = socketpair_source();

        {
            let mut states = source.states.lock().unwrap();
            states.dirs[READ].tick = 7;
            states.dirs[READ].ready = true;
        }

        // A late clear carrying an older tick must be ignored.
        source.clear_readable(3);

        let waker = noop_waker();
        let cx = Context::from_waker(&waker);
        assert!(
            matches!(source.poll_ready(READ, &cx), Poll::Ready(_)),
            "a stale clear erased newer readiness"
        );

        // The matching tick does clear it.
        source.clear_readable(7);
        {
            let states = source.states.lock().unwrap();
            assert!(!states.dirs[READ].ready, "matching clear did not apply");
        }
    }

    /// `closed` survives a clear, since a finished direction stays finished.
    #[test]
    fn clear_leaves_closed_alone() {
        let (source, _peer) = socketpair_source();

        {
            let mut states = source.states.lock().unwrap();
            states.dirs[READ].tick = 5;
            states.dirs[READ].ready = true;
            states.dirs[READ].closed = true;
        }
        source.clear_readable(5);

        let states = source.states.lock().unwrap();
        assert!(!states.dirs[READ].ready, "ready should be cleared");
        assert!(states.dirs[READ].closed, "closed should survive the clear");
    }

    // Keep the unused import warning away when the feature is off.
    #[allow(dead_code)]
    fn _unused(_: Pin<&mut ()>) {}
    /// A waker that records whether it was woken.
    #[cfg(not(feature = "edge-triggered"))]
    struct Flag(AtomicBool);

    #[cfg(not(feature = "edge-triggered"))]
    impl std::task::Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[cfg(not(feature = "edge-triggered"))]
    fn wait_for(flag: &Arc<Flag>, timeout: Duration, what: &str) {
        let deadline = Instant::now() + timeout;
        while !flag.0.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(flag.0.load(Ordering::SeqCst), "{} was never woken", what);
    }

    /// A writer parked behind a full send buffer must still be woken when a
    /// read event arrives.
    ///
    /// With a one-shot registration the kernel disarms the *whole* descriptor
    /// when it reports any event. `react` sets the readiness bit for the
    /// direction in the event and drains its wakers, but a waiter on the other
    /// direction is left in `wakers`; unless the descriptor is re-armed for
    /// that direction, it waits forever. This is the 0.2.41 regression: the
    /// readiness-bit rework removed the per-event re-arm.
    #[test]
    #[cfg(not(feature = "edge-triggered"))]
    fn one_shot_rearms_a_writer_parked_behind_a_read_event() {
        let (source, mut peer) = socketpair_source();

        // Shrink the send buffer, then fill it so the write direction is not
        // ready. (`source` keeps the descriptor registered.)
        let sndbuf: libc::c_int = 4096;
        unsafe {
            libc::setsockopt(
                source.raw,
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                &sndbuf as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let chunk = [0u8; 4096];
        loop {
            let n = unsafe {
                libc::write(
                    source.raw,
                    chunk.as_ptr() as *const libc::c_void,
                    chunk.len(),
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                panic!("fill: {}", err);
            }
        }

        let write_flag = Arc::new(Flag(AtomicBool::new(false)));
        let read_flag = Arc::new(Flag(AtomicBool::new(false)));
        let write_waker = Waker::from(write_flag.clone());
        let read_waker = Waker::from(read_flag.clone());
        let write_cx = Context::from_waker(&write_waker);
        let read_cx = Context::from_waker(&read_waker);

        assert!(source.poll_ready(WRITE, &write_cx).is_pending());
        assert!(source.poll_ready(READ, &read_cx).is_pending());

        // Deliver a read event while the writer is parked.
        std::io::Write::write_all(&mut peer, b"x").unwrap();
        wait_for(&read_flag, Duration::from_secs(2), "read waker");

        // Free space in the send buffer; the parked writer must be woken.
        let mut buf = [0u8; 16384];
        loop {
            match std::io::Read::read(&mut peer, &mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("drain: {}", err),
            }
        }
        wait_for(&write_flag, Duration::from_secs(2), "write waker");
    }
}
