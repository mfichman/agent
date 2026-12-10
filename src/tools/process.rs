//! Running a reviewed command: scrubbed environment, bounded pipes, deadline.
use anyhow::{Context, Result};
use command_group::CommandGroup;
use serde_json::json;
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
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
    cancelled: &AtomicBool,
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
    let mut stopped = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if cancelled.load(Ordering::Relaxed) || Instant::now() > deadline {
            stopped = true;
            child.kill()?;
            break child.wait()?;
        }
        thread::sleep(Duration::from_millis(30));
    };
    let _ = child.kill();
    Ok(json!({"exit_code":status.code(),"stopped":stopped,"stdout":stdout.join().unwrap_or_default(),"stderr":stderr.join().unwrap_or_default()}).to_string())
}
