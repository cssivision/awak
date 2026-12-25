use std::future::poll_fn;
use std::io::{self, Read};
use std::os::raw::c_int;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::task::{Context, Poll, Waker};

use futures_core::stream::Stream;
use slab::Slab;

use crate::io::Reactor;

/// Covers all standard Unix signals and real-time signals (`1..=128`), mapped
/// zero-based as `(signum - 1)`.
const MAX_SIGNALS: usize = 128;
const PENDING_WORDS: usize = MAX_SIGNALS / 64;

/// Represents the specific kind of Unix signal to listen for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SignalKind(c_int);

impl SignalKind {
    /// Creates a `SignalKind` from a raw OS signal number.
    // Use `std::os::raw::c_int` on public API to avoid leaking `libc`'s type alias.
    pub const fn from_raw(signum: c_int) -> Self {
        Self(signum)
    }

    /// Represents the `SIGALRM` signal.
    pub const fn alarm() -> Self {
        Self(libc::SIGALRM)
    }

    /// Represents the `SIGCHLD` signal.
    pub const fn child() -> Self {
        Self(libc::SIGCHLD)
    }

    /// Represents the `SIGHUP` signal.
    pub const fn hangup() -> Self {
        Self(libc::SIGHUP)
    }

    /// Represents the `SIGINFO` signal.
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))]
    pub const fn info() -> Self {
        Self(libc::SIGINFO)
    }

    /// Represents the `SIGINT` signal.
    pub const fn interrupt() -> Self {
        Self(libc::SIGINT)
    }

    /// Represents the `SIGIO` signal.
    pub const fn io() -> Self {
        Self(libc::SIGIO)
    }

    /// Represents the `SIGPIPE` signal.
    pub const fn pipe() -> Self {
        Self(libc::SIGPIPE)
    }

    /// Represents the `SIGPWR` signal.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub const fn power() -> Self {
        Self(libc::SIGPWR)
    }

    /// Represents the `SIGQUIT` signal.
    pub const fn quit() -> Self {
        Self(libc::SIGQUIT)
    }

    /// Represents the `SIGTERM` signal.
    pub const fn terminate() -> Self {
        Self(libc::SIGTERM)
    }

    /// Represents the `SIGUSR1` signal.
    pub const fn user_defined1() -> Self {
        Self(libc::SIGUSR1)
    }

    /// Represents the `SIGUSR2` signal.
    pub const fn user_defined2() -> Self {
        Self(libc::SIGUSR2)
    }

    /// Represents the `SIGWINCH` signal.
    pub const fn window_change() -> Self {
        Self(libc::SIGWINCH)
    }
}

impl From<c_int> for SignalKind {
    fn from(signum: c_int) -> Self {
        Self::from_raw(signum)
    }
}

impl From<SignalKind> for c_int {
    fn from(kind: SignalKind) -> Self {
        kind.0
    }
}

struct Globals {
    pipe_rx: UnixStream,
    /// Kept alive for the lifetime of the process; its raw fd is captured by signal handlers.
    pipe_tx: UnixStream,
    /// Async-signal-safe delivery bitmap (`2 × 64` bits) touched by OS signal handlers.
    pending: [AtomicU64; PENDING_WORDS],
    slots: [SignalInfo; MAX_SIGNALS],
}

#[derive(Debug)]
struct SignalInfo {
    signum: c_int,
    registered: AtomicBool,
    state: Mutex<SlotState>,
}

#[derive(Default, Debug)]
struct SlotState {
    /// Monotonically incremented per broadcast batch, coalescing intermediate bursts.
    version: u64,
    /// Persistent slot per live `Signal` instance to avoid slab churn across polls.
    waiters: Slab<Option<Waker>>,
}

impl SignalInfo {
    const fn new(signum: c_int) -> Self {
        Self {
            signum,
            registered: AtomicBool::new(false),
            state: Mutex::new(SlotState {
                version: 0,
                waiters: Slab::new(),
            }),
        }
    }
}

impl Globals {
    fn get() -> &'static Globals {
        static GLOBALS: OnceLock<Globals> = OnceLock::new();

        GLOBALS.get_or_init(|| {
            let (pipe_rx, pipe_tx) = UnixStream::pair().expect("init signal pipe fail");
            pipe_rx
                .set_nonblocking(true)
                .expect("set signal pipe nonblocking fail");
            pipe_tx
                .set_nonblocking(true)
                .expect("set signal pipe nonblocking fail");
            Reactor::get()
                .register_signal(pipe_rx.as_raw_fd())
                .expect("register signal pipe fail");

            Globals {
                pipe_rx,
                pipe_tx,
                pending: std::array::from_fn(|_| AtomicU64::new(0)),
                slots: std::array::from_fn(|i| SignalInfo::new((i + 1) as c_int)),
            }
        })
    }

    fn slot(&self, kind: SignalKind) -> io::Result<&SignalInfo> {
        let signum = kind.0;
        if signum <= 0 || (signum as usize) > MAX_SIGNALS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("signal number {signum} out of range"),
            ));
        }
        if signal_hook_registry::FORBIDDEN.contains(&signum) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("signal {signum} cannot be caught asynchronously"),
            ));
        }
        Ok(&self.slots[(signum as usize) - 1])
    }

    fn register(&'static self, info: &SignalInfo) -> io::Result<()> {
        static INIT: Mutex<()> = Mutex::new(());

        if info.registered.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = INIT.lock().unwrap();
        if info.registered.load(Ordering::Relaxed) {
            return Ok(());
        }
        let signum = info.signum;
        let idx = (signum - 1) as usize;
        let pending = &self.pending[idx / 64];
        let mask = 1u64 << (idx % 64);
        let tx_fd = self.pipe_tx.as_raw_fd();

        // SAFETY: The closure only performs an atomic `fetch_or` on a `'static`
        // `AtomicU64` and a non-blocking `libc::write` of 1 byte to `pipe_tx`
        // (kept open for the process lifetime), both strictly async-signal-safe.
        // `errno` is saved and restored by `signal_hook_registry`.
        unsafe {
            signal_hook_registry::register(signum, move || {
                pending.fetch_or(mask, Ordering::SeqCst);
                let byte = [1u8];
                let _ = libc::write(tx_fd, byte.as_ptr().cast(), 1);
            })?;
        }
        info.registered.store(true, Ordering::Release);
        Ok(())
    }

    fn drain_pipe(&self) -> RawFd {
        let mut buf = [0u8; 128];
        loop {
            match (&self.pipe_rx).read(&mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        self.pipe_rx.as_raw_fd()
    }

    fn broadcast(&self, wakers: &mut Vec<Waker>) {
        for (word_idx, atomic_word) in self.pending.iter().enumerate() {
            let mut bits = atomic_word.swap(0, Ordering::SeqCst);
            while bits != 0 {
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let idx = word_idx * 64 + bit;
                if idx < MAX_SIGNALS {
                    let mut state = self.slots[idx].state.lock().unwrap();
                    state.version = state.version.wrapping_add(1);
                    for (_, slot) in &mut state.waiters {
                        if let Some(waker) = slot.take() {
                            wakers.push(waker);
                        }
                    }
                }
            }
        }
    }

    /// Drains the signal self-pipe *before* swapping `pending` so any concurrent
    /// signal handler either has its bit observed in `broadcast` or
    /// writes a fresh byte into an already drained pipe to wake the next turn.
    fn deliver(&self, wakers: &mut Vec<Waker>) -> RawFd {
        let raw = self.drain_pipe();
        self.broadcast(wakers);
        raw
    }

    fn flush(&self) {
        if self.pending.iter().all(|w| w.load(Ordering::Acquire) == 0) {
            return;
        }
        let mut wakers = Vec::new();
        let _ = self.deliver(&mut wakers);
        for waker in wakers {
            waker.wake();
        }
    }
}

pub(crate) fn deliver(wakers: &mut Vec<Waker>) -> RawFd {
    Globals::get().deliver(wakers)
}

/// Creates a new listener which receives notifications whenever the process
/// receives the specified Unix `kind` signal.
///
/// ```no_run
/// use awak::signal::unix::{signal, SignalKind};
///
/// fn main() -> std::io::Result<()> {
///     awak::block_on(async {
///         let mut sig = signal(SignalKind::terminate())?;
///         sig.recv().await;
///         Ok(())
///     })
/// }
/// ```
pub fn signal(kind: SignalKind) -> io::Result<Signal> {
    let globals = Globals::get();
    let info = globals.slot(kind)?;

    // Flush any pending deliveries from already-registered signals first so a
    // newly created `Signal` does not observe signals that arrived prior to
    // calling `signal(kind)`.
    globals.flush();

    // Snapshot `version` *before* installing the OS handler so any signal
    // arriving immediately after registration advances `version` past ours.
    let version = info.state.lock().unwrap().version;

    globals.register(info)?;

    Ok(Signal {
        info,
        version,
        waiter_key: None,
    })
}

/// An asynchronous listener for Unix signal notifications.
#[must_use = "streams do nothing unless polled"]
#[derive(Debug)]
pub struct Signal {
    info: &'static SignalInfo,
    version: u64,
    waiter_key: Option<usize>,
}

impl Signal {
    /// Receives the next signal notification event.
    ///
    /// Multiple deliveries of the same signal before this method is polled are
    /// coalesced into a single notification. Cancel-safe: if dropped before
    /// returning `Some(())`, no notification is consumed.
    pub async fn recv(&mut self) -> Option<()> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Polls to receive the next signal notification event, outside of an
    /// `async` context.
    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<()>> {
        // Fast path: if a signal arrived in `PENDING` before the reactor polled
        // the self-pipe (e.g. synchronous `raise`), drain and broadcast inline.
        Globals::get().flush();

        let mut state = self.info.state.lock().unwrap();
        if self.version != state.version {
            self.version = state.version;
            if let Some(key) = self.waiter_key {
                state.waiters[key] = None;
            }
            return Poll::Ready(Some(()));
        }

        match self.waiter_key {
            Some(key) => match &mut state.waiters[key] {
                Some(w) if w.will_wake(cx.waker()) => {}
                slot => *slot = Some(cx.waker().clone()),
            },
            None => {
                let key = state.waiters.insert(Some(cx.waker().clone()));
                self.waiter_key = Some(key);
            }
        }

        Poll::Pending
    }
}

impl Stream for Signal {
    type Item = ();

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<()>> {
        self.poll_recv(cx)
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        if let Some(key) = self.waiter_key.take() {
            let mut state = self.info.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = state.waiters.try_remove(key);
        }
    }
}
