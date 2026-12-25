//! The signals that ask hbridge to end. Its runs are then cancelled and cleaned up instead of left behind.
#[cfg(unix)]
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// Listens until dropped.
pub struct SignalListener {
    _tasks: JoinSet<()>,
}

/// Cancels `stop` at the first signal. Later ones have no effect, so the cleanup can finish.
#[cfg(unix)]
pub fn cancel_on_signal(stop: &CancellationToken) -> Result<SignalListener, String> {
    let mut tasks = JoinSet::new();
    for kind in stop_signals() {
        let mut received =
            signal(kind).map_err(|problem| format!("could not listen for signals: {problem}"))?;
        let stop = stop.clone();
        tasks.spawn(async move {
            received.recv().await;
            stop.cancel();
        });
    }
    Ok(SignalListener { _tasks: tasks })
}

#[cfg(not(unix))]
pub fn cancel_on_signal(stop: &CancellationToken) -> Result<SignalListener, String> {
    let mut tasks = JoinSet::new();
    let stop = stop.clone();
    tasks.spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        stop.cancel();
    });
    Ok(SignalListener { _tasks: tasks })
}

/// A closed terminal sends SIGHUP. `nohup` starts a program with that signal ignored, so that it outlives the
/// terminal, and a handler would undo this.
#[cfg(unix)]
fn stop_signals() -> Vec<SignalKind> {
    let mut signals = vec![SignalKind::interrupt(), SignalKind::terminate()];
    if !hangup_is_ignored() {
        signals.push(SignalKind::hangup());
    }
    signals
}

#[cfg(unix)]
fn hangup_is_ignored() -> bool {
    // SAFETY: `sigaction` is a C struct without references, and all zero bytes are a valid value of each field.
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: without a new action the call only writes the current one to `current`, which outlives it.
    let outcome = unsafe { libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut current) };
    outcome == 0 && current.sa_sigaction == libc::SIG_IGN
}
