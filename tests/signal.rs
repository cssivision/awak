use std::future::{Future, poll_fn};
use std::io;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use awak::block_on;
use awak::signal::unix::{SignalKind, Signals, signal};
use awak::time::{delay_for, timeout};
use futures_util::StreamExt;

const LIMIT: Duration = Duration::from_secs(10);

/// OS signals are process-global, so serialize tests in this binary to prevent
/// cross-test signal interference under parallel `cargo test`.
static SERIAL: Mutex<()> = Mutex::new(());

fn lock_signals() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn send_signal(sig: libc::c_int) {
    let rc = unsafe { libc::kill(libc::getpid(), sig) };
    assert_eq!(rc, 0, "kill({sig}) failed: {}", io::Error::last_os_error());
}

#[test]
fn signal_outside_block_on_and_pre_arrival_not_lost() {
    let _guard = lock_signals();

    // Construct outside `block_on`, then deliver the signal *before* polling.
    let mut s1 = signal(SignalKind::user_defined1()).unwrap();
    unsafe {
        assert_eq!(libc::raise(libc::SIGUSR1), 0);
    }

    // Creating a second listener *after* the signal arrived must flush the
    // pending bit to `s1` without delivering that pre-existing signal to `s2`.
    let mut s2 = signal(SignalKind::user_defined1()).unwrap();

    block_on(timeout(LIMIT, async {
        assert_eq!(s1.recv().await, Some(()));
        assert!(
            timeout(Duration::from_millis(40), s2.recv()).await.is_err(),
            "s2 must not observe a signal sent before s2 was created"
        );
    }))
    .expect("pre-arrival check timed out");
}

#[test]
fn coalesces_multiple_deliveries_between_polls() {
    let _guard = lock_signals();

    let mut sig = signal(SignalKind::user_defined1()).unwrap();

    // Case 1: burst before any poll (`raise` ensures all 5 handlers run
    // synchronously before polling begins, unlike `kill(getpid(), ...)` which
    // may still be queued on another worker thread).
    for _ in 0..5 {
        assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);
    }

    block_on(timeout(LIMIT, async {
        assert_eq!(sig.recv().await, Some(()));
        assert!(
            timeout(Duration::from_millis(40), sig.recv())
                .await
                .is_err(),
            "burst before poll was not coalesced into a single notification"
        );

        // Case 2: multiple reactor-driven broadcasts while `sig` is not being polled.
        let mut background_driver = signal(SignalKind::user_defined1()).unwrap();
        for _ in 0..3 {
            let mut recv_fut = pin!(background_driver.recv());
            poll_fn(|cx| {
                assert!(recv_fut.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            let sender = awak::spawn(async {
                delay_for(Duration::from_millis(1)).await;
                send_signal(libc::SIGUSR1);
            });

            assert_eq!(recv_fut.await, Some(()));
            sender.await;
        }

        // `background_driver` observed 3 distinct broadcasts, advancing `version`
        // by 3, while `sig` did not poll during that window: `sig` must still
        // coalesce all 3 into exactly one notification.
        assert_eq!(sig.recv().await, Some(()));
        assert!(
            timeout(Duration::from_millis(40), sig.recv())
                .await
                .is_err(),
            "multiple broadcasts between polls must coalesce into one recv()"
        );
    }))
    .expect("coalescing test timed out");
}

#[test]
fn broadcasts_to_multiple_concurrent_subscribers() {
    let _guard = lock_signals();
    const SPAWNED: usize = 8;

    block_on(timeout(LIMIT, async {
        let parked = Arc::new(AtomicUsize::new(0));
        let woken = Arc::new(AtomicUsize::new(0));

        let mut tasks = Vec::with_capacity(SPAWNED);
        for _ in 0..SPAWNED {
            let parked = Arc::clone(&parked);
            let woken = Arc::clone(&woken);
            tasks.push(awak::spawn(async move {
                let mut sig = signal(SignalKind::user_defined1()).unwrap();
                let mut first = true;
                poll_fn(|cx| {
                    let res = sig.poll_recv(cx);
                    if first {
                        first = false;
                        assert!(res.is_pending());
                        parked.fetch_add(1, Ordering::Release);
                    }
                    res
                })
                .await;
                woken.fetch_add(1, Ordering::Relaxed);
            }));
        }

        // Also hold two subscribers on the `block_on` thread itself.
        let mut local_a = signal(SignalKind::user_defined1()).unwrap();
        let mut local_b = signal(SignalKind::user_defined1()).unwrap();
        poll_fn(|cx| {
            assert!(local_a.poll_recv(cx).is_pending());
            assert!(local_b.poll_recv(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        while parked.load(Ordering::Acquire) < SPAWNED {
            delay_for(Duration::from_millis(1)).await;
        }

        // A single OS signal must wake all 10 subscribers.
        send_signal(libc::SIGUSR1);

        let (ra, rb) = futures_util::future::join(local_a.recv(), local_b.recv()).await;
        assert_eq!(ra, Some(()));
        assert_eq!(rb, Some(()));

        for t in tasks {
            t.await;
        }
        assert_eq!(woken.load(Ordering::Relaxed), SPAWNED);
    }))
    .expect("broadcast to concurrent subscribers timed out");
}

struct CountingWaker {
    wakes: AtomicUsize,
    inner: Waker,
}

impl Wake for CountingWaker {
    fn wake(self: Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        self.inner.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.wakes.fetch_add(1, Ordering::SeqCst);
        self.inner.wake_by_ref();
    }
}

#[test]
fn isolates_distinct_signal_kinds_without_spurious_wakeups() {
    let _guard = lock_signals();

    block_on(timeout(LIMIT, async {
        let mut usr1 = signal(SignalKind::user_defined1()).unwrap();
        let mut usr2 = signal(SignalKind::user_defined2()).unwrap();

        let usr2_counter = poll_fn(|cx| {
            assert!(usr1.poll_recv(cx).is_pending());
            let counter = Arc::new(CountingWaker {
                wakes: AtomicUsize::new(0),
                inner: cx.waker().clone(),
            });
            let waker = Waker::from(Arc::clone(&counter));
            let mut custom_cx = Context::from_waker(&waker);
            assert!(usr2.poll_recv(&mut custom_cx).is_pending());
            Poll::Ready(counter)
        })
        .await;

        send_signal(libc::SIGUSR1);
        assert_eq!(usr1.recv().await, Some(()));

        // `usr2` must neither complete nor suffer a cross-signal wake-up.
        assert_eq!(
            usr2_counter.wakes.load(Ordering::SeqCst),
            0,
            "SIGUSR1 spuriously woke a SIGUSR2 subscriber"
        );
        assert!(
            timeout(Duration::from_millis(30), usr2.recv())
                .await
                .is_err()
        );

        send_signal(libc::SIGUSR2);
        assert_eq!(usr2.recv().await, Some(()));
    }))
    .expect("signal isolation test timed out");
}

#[test]
fn cancel_recv_and_drop_unpolled_subscriber_stay_consistent() {
    let _guard = lock_signals();

    block_on(timeout(LIMIT, async {
        let mut s1 = signal(SignalKind::user_defined1()).unwrap();
        let mut s2 = signal(SignalKind::user_defined1()).unwrap();

        // Cancel `s2.recv()` mid-wait via timeout (allocates slab waiter slot).
        assert!(timeout(Duration::from_millis(15), s2.recv()).await.is_err());

        // Park `s1` once as well so both hold active slab waiter slots.
        poll_fn(|cx| {
            assert!(s1.poll_recv(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        // Deliver SIGUSR1, wait for `s2` to observe it (confirming the
        // broadcast ran while `s1` held an active waiter slot), then drop `s1`
        // without polling it.
        send_signal(libc::SIGUSR1);
        assert_eq!(s2.recv().await, Some(()));
        drop(s1);

        // Subsequent signals must not trip over `s1`'s freed slab slot.
        send_signal(libc::SIGUSR1);
        assert_eq!(s2.recv().await, Some(()));
    }))
    .expect("cancel/drop consistency test timed out");
}

#[test]
fn stream_many_rounds_and_no_idle_spin() {
    let _guard = lock_signals();
    const ROUNDS: usize = 50;

    block_on(timeout(LIMIT, async {
        let mut stream = signal(SignalKind::user_defined2()).unwrap();

        for round in 0..ROUNDS {
            let mut next_fut = pin!(stream.next());
            poll_fn(|cx| {
                assert!(
                    next_fut.as_mut().poll(cx).is_pending(),
                    "round {round} was unexpectedly ready before signal"
                );
                Poll::Ready(())
            })
            .await;

            let sender = awak::spawn(async {
                delay_for(Duration::from_millis(1)).await;
                send_signal(libc::SIGUSR2);
            });

            assert_eq!(next_fut.await, Some(()), "stream ended on round {round}");
            sender.await;
        }

        // Verify the signal source stays quiet and does not spin when idle.
        let mut completions = 0usize;
        let deadline = Instant::now() + Duration::from_millis(150);
        while Instant::now() < deadline {
            if timeout(Duration::from_millis(25), stream.recv())
                .await
                .is_ok()
            {
                completions += 1;
            }
        }
        assert_eq!(
            completions, 0,
            "idle signal stream completed {completions} times without any signal"
        );
    }))
    .expect("multi-round stream test timed out");
}

#[test]
fn rejects_invalid_and_forbidden_signals_and_conversions_work() {
    for bad in [
        0,
        -1,
        129,
        999,
        libc::SIGKILL,
        libc::SIGSTOP,
        libc::SIGILL,
        libc::SIGFPE,
        libc::SIGSEGV,
    ] {
        let err = signal(SignalKind::from_raw(bad)).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "unexpected error kind for signal {bad}: {err:?}"
        );
    }

    let raw: std::os::raw::c_int = SignalKind::hangup().into();
    assert_eq!(raw, libc::SIGHUP);
    assert_eq!(SignalKind::from(raw), SignalKind::hangup());
    assert_eq!(format!("{:?}", SignalKind::terminate()), "SIGTERM");
    assert_eq!(format!("{:?}", SignalKind::interrupt()), "SIGINT");
    assert_eq!(
        format!("{:?}", SignalKind::from_raw(999)),
        "SignalKind(999)"
    );

    #[cfg(any(target_os = "linux", target_os = "android"))]
    assert_eq!(libc::c_int::from(SignalKind::power()), libc::SIGPWR);

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))]
    assert_eq!(libc::c_int::from(SignalKind::info()), libc::SIGINFO);
}

#[test]
fn signals_aggregates_and_deduplicates() {
    let _guard = lock_signals();

    // Empty input terminates immediately instead of hanging forever.
    let mut empty = Signals::new([]).unwrap();
    assert_eq!(block_on(empty.recv()), None);

    // Invalid signal in the batch fails with `InvalidInput`.
    let err = Signals::new([
        SignalKind::user_defined1(),
        SignalKind::from_raw(libc::SIGKILL),
    ])
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

    // Deduplicates repeated entries.
    let mut signals = Signals::new([
        SignalKind::user_defined1(),
        SignalKind::user_defined1(),
        SignalKind::user_defined2(),
    ])
    .unwrap();
    let mut second_listener =
        Signals::new([SignalKind::user_defined1(), SignalKind::user_defined2()]).unwrap();

    block_on(timeout(LIMIT, async {
        // Deduplication check: one `SIGUSR1` yields at most one notification.
        assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);
        assert_eq!(signals.recv().await, Some(SignalKind::user_defined1()));
        assert!(
            timeout(Duration::from_millis(30), signals.recv())
                .await
                .is_err(),
            "duplicate SignalKind in Signals::new caused duplicate recv()"
        );
        assert_eq!(
            second_listener.next().await,
            Some(SignalKind::user_defined1())
        );

        // Reactor-driven delivery identifies each distinct `SignalKind`.
        for expected in [SignalKind::user_defined2(), SignalKind::user_defined1()] {
            let raw_sig: libc::c_int = expected.into();
            let mut recv_fut = pin!(signals.recv());
            poll_fn(|cx| {
                assert!(recv_fut.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            let sender = awak::spawn(async move {
                delay_for(Duration::from_millis(1)).await;
                send_signal(raw_sig);
            });
            assert_eq!(recv_fut.await, Some(expected));
            assert_eq!(second_listener.recv().await, Some(expected));
            sender.await;
        }

        // Simultaneous distinct signals: yielded in subscription order without loss.
        for _ in 0..3 {
            assert_eq!(unsafe { libc::raise(libc::SIGUSR2) }, 0);
            assert_eq!(unsafe { libc::raise(libc::SIGUSR1) }, 0);

            assert_eq!(signals.recv().await, Some(SignalKind::user_defined1()));
            assert_eq!(signals.recv().await, Some(SignalKind::user_defined2()));
            assert!(
                timeout(Duration::from_millis(25), signals.recv())
                    .await
                    .is_err()
            );
        }

        // `second_listener` was unpolled during the 3 bursts above, so it
        // coalesced them into one `SIGUSR1` and one `SIGUSR2` in subscription order.
        assert_eq!(
            second_listener.recv().await,
            Some(SignalKind::user_defined1())
        );
        assert_eq!(
            second_listener.recv().await,
            Some(SignalKind::user_defined2())
        );

        // Cancel safety + clean drop while `second_listener` continues working.
        assert!(
            timeout(Duration::from_millis(15), signals.recv())
                .await
                .is_err()
        );
        drop(signals);

        send_signal(libc::SIGUSR2);
        assert_eq!(
            second_listener.recv().await,
            Some(SignalKind::user_defined2())
        );
    }))
    .expect("Signals test timed out");
}
