//! Running a reviewed command: scrubbed environment, bounded pipes, deadline.
use crate::CancelToken;
use anyhow::{Context, Result};
use command_group::CommandGroup;
use serde_json::json;
use std::{
    io::Read,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut saved = Vec::new();
        let mut buffer = [0; 4096];
        let mut truncated = false;
        while let Ok(n) = pipe.read(&mut buffer) {
            if n == 0 {
                break;
            }
            let keep = n.min((16 * 1024usize).saturating_sub(saved.len()));
            saved.extend_from_slice(&buffer[..keep]);
            truncated |= keep < n;
        }
        let mut text = String::from_utf8_lossy(&saved).into_owned();
        if truncated {
            text.push_str("\n[truncated]");
        }
        text
    })
}

/// Removes API keys (every `*_API_KEY` variable) from a child's environment. Programs run
/// as the daemon user but must not inherit credentials they never need.
fn scrub_child_env(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper == "API_KEY" || upper.ends_with("_API_KEY") {
            command.env_remove(&name);
        }
    }
}

pub(super) fn run(
    root: &Path,
    program: &str,
    args: &[String],
    timeout: u64,
    cancelled: &CancelToken,
) -> Result<String> {
    let mut command = Command::new(program);
    scrub_child_env(&mut command);
    command.args(args).current_dir(root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.group_spawn().with_context(|| format!("Starting {program}"))?;
    let stdout = drain(child.inner().stdout.take().context("No stdout pipe")?);
    let stderr = drain(child.inner().stderr.take().context("No stderr pipe")?);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    // A waiter thread blocks in `wait()` until the child exits; a watcher thread
    // blocks on the cancellation channel and, on cancel (or when the waiter
    // reaches the deadline), kills the group and wakes the waiter to reap it.
    // The calling thread blocks on the status channel. No timed polling loop.
    struct Shared {
        child: command_group::GroupChild,
        stopped: bool,
    }
    let shared = Arc::new(Mutex::new(Shared { child, stopped: false }));
    let woken = Arc::new(Condvar::new());
    let (sender, status_rx) = mpsc::channel::<std::result::Result<(ExitStatus, bool), std::io::Error>>();
    {
        let shared = Arc::clone(&shared);
        let woken = Arc::clone(&woken);
        thread::spawn(move || {
            let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
            let result = loop {
                match shared.child.try_wait() {
                    Ok(Some(status)) => break Ok((status, shared.stopped)),
                    Ok(None) => {}
                    Err(error) => break Err(error),
                }
                if !shared.stopped && deadline.saturating_duration_since(Instant::now()).is_zero() {
                    shared.stopped = true;
                }
                if shared.stopped {
                    let _ = shared.child.kill();
                    break shared.child.wait().map(|status| (status, true));
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                shared = match woken.wait_timeout(shared, remaining) {
                    Ok((guard, _)) => guard,
                    Err(poison) => poison.into_inner().0,
                };
            };
            let _ = sender.send(result);
        });
    }
    let (subscription, fired) = cancelled.subscribe();
    {
        let shared = Arc::clone(&shared);
        let woken = Arc::clone(&woken);
        thread::spawn(move || {
            // Fires at once if already cancelled; closes when unsubscribed below.
            if fired.recv().is_ok() {
                let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
                if !shared.stopped {
                    shared.stopped = true;
                    let _ = shared.child.kill();
                }
                woken.notify_all();
            }
        });
    }
    let grace = deadline.saturating_duration_since(Instant::now()) + Duration::from_secs(30);
    let (status, stopped) =
        status_rx.recv_timeout(grace).context("Waiting for the process ended")??;
    cancelled.unsubscribe(subscription);
    {
        let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
        let _ = shared.child.kill();
    }
    Ok(json!({"exit_code":status.code(),"stopped":stopped,"stdout":stdout.join().unwrap_or_default(),"stderr":stderr.join().unwrap_or_default()}).to_string())
}
