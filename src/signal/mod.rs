pub mod unix;

use std::io;

/// Completes when a "ctrl-c" (`SIGINT`) notification is sent to the process.
///
/// Once called, the underlying OS `SIGINT` handler stays registered for the
/// lifetime of the process, so subsequent `SIGINT` deliveries during shutdown
/// do not revert to `SIG_DFL` and abruptly terminate cleanup code.
///
/// ```no_run
/// fn main() -> std::io::Result<()> {
///     awak::block_on(async {
///         awak::signal::ctrl_c().await?;
///         Ok(())
///     })
/// }
/// ```
pub async fn ctrl_c() -> io::Result<()> {
    let mut sig = unix::signal(unix::SignalKind::interrupt())?;
    sig.recv()
        .await
        .ok_or_else(|| io::Error::other("signal driver closed"))
}
