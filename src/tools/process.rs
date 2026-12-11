//! Running a reviewed command: scrubbed environment, bounded pipes, deadline.
use crate::CancelToken;
use anyhow::{Context, Result};
use command_group::{CommandGroup, GroupChild};
use serde_json::json;
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc::RecvTimeoutError,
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

#[cfg(windows)]
fn interrupter(child: &mut GroupChild) -> Result<impl FnOnce() -> bool + Send> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::System::Threading::TerminateProcess;

    // The watcher needs its own process handle while the main thread owns the group.
    let process = child.inner().as_handle().try_clone_to_owned()?;
    Ok(move || unsafe { TerminateProcess(process.as_raw_handle(), 1) != 0 })
}

#[cfg(unix)]
fn interrupter(child: &mut GroupChild) -> Result<impl FnOnce() -> bool + Send> {
    let group = i32::try_from(child.id())?;
    Ok(move || unsafe { libc::killpg(group, libc::SIGKILL) == 0 })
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
    let mut group = command.group();
    #[cfg(windows)]
    group.creation_flags(0x08000000).kill_on_drop(true); // CREATE_NO_WINDOW
    let mut child = group.spawn().with_context(|| format!("Starting {program}"))?;
    let interrupt = interrupter(&mut child).inspect_err(|_| {
        let _ = child.kill();
        let _ = child.inner().wait();
    })?;
    let stdout = drain(child.inner().stdout.take().context("No stdout pipe")?);
    let stderr = drain(child.inner().stderr.take().context("No stderr pipe")?);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let (subscription, fired) = cancelled.subscribe();
    let (status, stopped) = thread::scope(|scope| {
        let watcher = scope.spawn(move || {
            match fired.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Err(RecvTimeoutError::Disconnected) => false,
                Ok(()) | Err(RecvTimeoutError::Timeout) => interrupt(),
            }
        });
        let status = child.inner().wait();
        // Close the channel on normal exit so the watcher can return before the deadline.
        cancelled.unsubscribe(subscription);
        (status, watcher.join().unwrap())
    });
    // Descendants may still hold the output pipes open after the leader exits.
    let _ = child.kill();
    let status = status?;
    Ok(json!({"exit_code":status.code(),"stopped":stopped,"stdout":stdout.join().unwrap_or_default(),"stderr":stderr.join().unwrap_or_default()}).to_string())
}
