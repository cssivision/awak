pub mod blocking;
pub mod executor;
pub mod io;
pub mod net;
mod parking;
mod queue;
pub mod signal;
pub mod time;
pub mod util;
mod waker_fn;

use std::future::Future;
use std::panic::catch_unwind;
use std::sync::OnceLock;
use std::thread;

pub use async_task::Task;
pub use blocking::block_on;
pub use executor::Executor;

const DEFAULT_THREAD_NAME: &str = "awak-worker";

/// Configures the global worker pool and runs a future to completion.
///
/// ```no_run
/// awak::Builder::new()
///     .worker_threads(4)
///     .thread_name("my-worker")
///     .block_on(async {
///         awak::spawn(async {}).await;
///     });
/// ```
#[derive(Debug, Default, Clone)]
pub struct Builder {
    worker_threads: Option<usize>,
    thread_name: Option<String>,
}

impl Builder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn worker_threads(&mut self, val: usize) -> &mut Self {
        assert!(val > 0, "worker_threads cannot be set to 0");
        self.worker_threads = Some(val);
        self
    }

    pub fn thread_name(&mut self, val: impl Into<String>) -> &mut Self {
        self.thread_name = Some(val.into());
        self
    }

    pub fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        let _ = global_executor(self.worker_threads, self.thread_name.as_deref());
        block_on(future)
    }
}

fn global_executor(workers: Option<usize>, thread_name: Option<&str>) -> &'static Executor {
    static EXECUTOR: OnceLock<Executor> = OnceLock::new();

    EXECUTOR.get_or_init(|| {
        let workers = workers
            .or_else(|| {
                std::env::var("AWAK_WORKERS")
                    .ok()?
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
            })
            .unwrap_or_else(|| {
                thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1)
            });

        let name = thread_name.unwrap_or(DEFAULT_THREAD_NAME);
        for i in 0..workers {
            thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(|| {
                    loop {
                        let _ = catch_unwind(|| {
                            block_on(global_executor(None, None).ticker().run());
                        });
                    }
                })
                .expect("spawn worker thread fail");
        }
        Executor::new()
    })
}

pub fn spawn<T: Send + 'static>(future: impl Future<Output = T> + Send + 'static) -> Task<T> {
    global_executor(None, None).spawn(future)
}
