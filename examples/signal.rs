//! Listens for `SIGHUP` reload notifications and exits gracefully on `Ctrl+C`
//! (`SIGINT`) or `SIGTERM`.
//!
//! ```sh
//! cargo run --example signal
//! ```

use std::io;

use awak::signal::unix::{SignalKind, Signals};

fn main() -> io::Result<()> {
    awak::block_on(async {
        let pid = std::process::id();
        println!("listening for signals on pid {pid}");
        println!("  kill -HUP {pid}   -> reload");
        println!("  kill -TERM {pid}  -> shutdown (or press Ctrl+C)");

        let mut signals = Signals::new([
            SignalKind::hangup(),
            SignalKind::interrupt(),
            SignalKind::terminate(),
        ])?;

        while let Some(kind) = signals.recv().await {
            if kind == SignalKind::hangup() {
                println!("received SIGHUP: reloading configuration");
            } else {
                println!("received {kind:?}: shutting down");
                break;
            }
        }

        Ok(())
    })
}
