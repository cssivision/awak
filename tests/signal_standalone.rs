//! Verifies that `awak::signal::ctrl_c()` works when driven solely by
//! `awak::block_on` on a single thread, without ever initializing the global
//! multi-threaded `Executor` (`awak::spawn`).

use std::future::{Future, poll_fn};
use std::pin::pin;
use std::thread;
use std::time::Duration;

use awak::block_on;
use awak::time::timeout;

const LIMIT: Duration = Duration::from_secs(5);

#[test]
fn ctrl_c_works_in_standalone_block_on_twice_in_a_row() {
    let pid = unsafe { libc::getpid() };

    for _ in 0..2 {
        block_on(timeout(LIMIT, async {
            let mut fut = pin!(awak::signal::ctrl_c());

            // Poll once so the SIGINT handler is installed and the waiter is
            // parked before the helper thread sends SIGINT.
            poll_fn(|cx| {
                assert!(fut.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;

            let sender = thread::spawn(move || {
                thread::sleep(Duration::from_millis(15));
                assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
            });

            fut.await.expect("ctrl_c failed");
            sender.join().unwrap();
        }))
        .expect("standalone ctrl_c timed out");
    }
}
