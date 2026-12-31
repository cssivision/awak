use std::collections::HashSet;
use std::process::Command;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use awak::time::timeout;

fn run_isolated(case: &str, envs: &[(&str, Option<&str>)]) {
    let exe = std::env::current_exe().expect("current_exe");
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", case, "--ignored", "--nocapture"]);
    for &(k, v) in envs {
        match v {
            Some(val) => {
                cmd.env(k, val);
            }
            None => {
                cmd.env_remove(k);
            }
        }
    }
    let output = cmd.output().expect("spawn isolated test child");
    assert!(
        output.status.success(),
        "isolated case `{case}` failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
#[should_panic(expected = "worker_threads cannot be set to 0")]
fn worker_threads_zero_panics() {
    awak::Builder::new().worker_threads(0);
}

#[test]
fn builder_configures_worker_threads_and_thread_name() {
    run_isolated(
        "child_configured_workers_and_name",
        &[("AWAK_WORKERS", None)],
    );
}

#[test]
fn default_uses_available_parallelism_and_awak_worker_name() {
    run_isolated("child_default_workers_and_name", &[("AWAK_WORKERS", None)]);
}

#[test]
fn env_var_fallback_applies_when_worker_threads_unset() {
    run_isolated("child_env_fallback", &[("AWAK_WORKERS", Some("2"))]);
}

#[test]
#[ignore]
fn child_configured_workers_and_name() {
    awak::Builder::new()
        .worker_threads(2)
        .thread_name("custom-worker")
        .block_on(timeout(Duration::from_secs(10), async {
            // Barrier of size 2 proves both workers run concurrently without deadlocking.
            let barrier = Arc::new(Barrier::new(2));
            let ids = Arc::new(Mutex::new(HashSet::new()));
            let names = Arc::new(Mutex::new(HashSet::new()));

            let mut pair = Vec::new();
            for _ in 0..2 {
                let b = Arc::clone(&barrier);
                let ids = Arc::clone(&ids);
                let names = Arc::clone(&names);
                pair.push(awak::spawn(async move {
                    b.wait();
                    let cur = thread::current();
                    ids.lock().unwrap().insert(cur.id());
                    names
                        .lock()
                        .unwrap()
                        .insert(cur.name().unwrap().to_string());
                }));
            }
            for t in pair {
                t.await;
            }
            assert_eq!(ids.lock().unwrap().len(), 2);
            assert_eq!(
                *names.lock().unwrap(),
                HashSet::from(["custom-worker-0".to_string(), "custom-worker-1".to_string(),])
            );

            // Spawn more tasks and verify total distinct worker threads never exceeds 2.
            let mut extra = Vec::new();
            for _ in 0..64 {
                let ids = Arc::clone(&ids);
                let names = Arc::clone(&names);
                extra.push(awak::spawn(async move {
                    let cur = thread::current();
                    ids.lock().unwrap().insert(cur.id());
                    names
                        .lock()
                        .unwrap()
                        .insert(cur.name().unwrap().to_string());
                }));
            }
            for t in extra {
                t.await;
            }
            assert_eq!(ids.lock().unwrap().len(), 2);
            assert_eq!(
                *names.lock().unwrap(),
                HashSet::from(["custom-worker-0".to_string(), "custom-worker-1".to_string(),])
            );
        }))
        .expect("configured workers test timed out");
}

#[test]
#[ignore]
fn child_default_workers_and_name() {
    let expected = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let concurrency = expected.min(4);

    awak::Builder::new()
        .block_on(timeout(Duration::from_secs(10), async {
            let barrier = Arc::new(Barrier::new(concurrency));
            let mut tasks = Vec::with_capacity(concurrency);
            for _ in 0..concurrency {
                let b = Arc::clone(&barrier);
                tasks.push(awak::spawn(async move {
                    b.wait();
                    let cur = thread::current();
                    let name = cur.name().expect("worker should be named");
                    let idx: usize = name
                        .strip_prefix("awak-worker-")
                        .expect("worker name should start with `awak-worker-`")
                        .parse()
                        .expect("worker suffix should be an index");
                    assert!(idx < expected);
                }));
            }
            for t in tasks {
                t.await;
            }
        }))
        .expect("default workers test timed out");
}

#[test]
#[ignore]
fn child_env_fallback() {
    awak::Builder::new()
        .block_on(timeout(Duration::from_secs(10), async {
            let barrier = Arc::new(Barrier::new(2));
            let names = Arc::new(Mutex::new(HashSet::new()));

            let mut tasks = Vec::new();
            for _ in 0..2 {
                let b = Arc::clone(&barrier);
                let names = Arc::clone(&names);
                tasks.push(awak::spawn(async move {
                    b.wait();
                    names
                        .lock()
                        .unwrap()
                        .insert(thread::current().name().unwrap().to_string());
                }));
            }
            for t in tasks {
                t.await;
            }
            for _ in 0..32 {
                let names = Arc::clone(&names);
                awak::spawn(async move {
                    names
                        .lock()
                        .unwrap()
                        .insert(thread::current().name().unwrap().to_string());
                })
                .await;
            }
            assert_eq!(
                *names.lock().unwrap(),
                HashSet::from(["awak-worker-0".to_string(), "awak-worker-1".to_string()])
            );
        }))
        .expect("AWAK_WORKERS fallback test timed out");
}
