//! Listens for `SIGHUP` reload notifications and exits gracefully on `Ctrl+C`
//! (`SIGINT`) or `SIGTERM`.
//!
//! ```sh
//! cargo run --example signal
//! ```

use std::io;
use std::pin::pin;

use awak::signal::ctrl_c;
use awak::signal::unix::{SignalKind, signal};
use futures_util::StreamExt;
use futures_util::future::{Either, select};

fn main() -> io::Result<()> {
    awak::block_on(async {
        let pid = std::process::id();
        println!("listening for signals on pid {pid}");
        println!("  kill -HUP {pid}   -> reload");
        println!("  kill -TERM {pid}  -> shutdown (or press Ctrl+C)");

        let mut sighup = signal(SignalKind::hangup())?;
        awak::spawn(async move {
            while sighup.next().await.is_some() {
                println!("received SIGHUP: reloading configuration");
            }
        })
        .detach();

        let mut sigterm = signal(SignalKind::terminate())?;
        match select(pin!(ctrl_c()), pin!(sigterm.recv())).await {
            Either::Left((res, _)) => {
                res?;
                println!("received Ctrl+C (SIGINT): shutting down");
            }
            Either::Right((_, _)) => {
                println!("received SIGTERM: shutting down");
            }
        }

        Ok(())
    })
}
