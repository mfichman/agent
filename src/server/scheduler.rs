//! Run slots and queue handoff. Acquire the run lock before the store lock.

use super::Server;
use crate::{lock, model::Model, protocol::Thread};
use anyhow::{bail, Context, Result};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(super) type ActiveRuns = HashMap<i64, Arc<AtomicBool>>;

pub(super) fn ensure_run_capacity(runs: &ActiveRuns) -> Result<()> {
    if runs.len() >= 4 {
        bail!("At most four runs may execute at once");
    }
    Ok(())
}

fn repository_root(project: &Path) -> Result<PathBuf> {
    let output =
        Command::new("git").arg("-C").arg(project).args(["rev-parse", "--show-toplevel"]).output()?;
    if !output.status.success() {
        bail!("Project is outside a Git worktree");
    }
    let path = String::from_utf8(output.stdout)?;
    Ok(fs::canonicalize(path.trim_end_matches(['\r', '\n']))?)
}

pub(crate) fn worktree_project_root(project: &Path, worktree: &Path) -> Result<PathBuf> {
    let project = fs::canonicalize(project)?;
    let repository = repository_root(&project)?;
    let subdirectory = project.strip_prefix(&repository)?;
    let worktree = fs::canonicalize(worktree).context("This thread's worktree is missing")?;
    let root = fs::canonicalize(worktree.join(subdirectory))
        .context("The project directory is missing from this thread's worktree")?;
    if !root.is_dir() || !root.starts_with(worktree) {
        bail!("Invalid project directory in this thread's worktree");
    }
    Ok(root)
}

fn create_worktree(project: &Path, thread_id: i64) -> Option<PathBuf> {
    let project = fs::canonicalize(project).ok()?;
    let repository = repository_root(&project).ok()?;
    let subdirectory = project.strip_prefix(&repository).ok()?;
    let git = || {
        let mut command = Command::new("git");
        command.arg("-C").arg(&repository);
        command
    };
    if !subdirectory.as_os_str().is_empty() {
        let pathspec = subdirectory.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
        let output =
            git().args(["--literal-pathspecs", "ls-tree", "-d", "HEAD", "--"]).arg(pathspec).output().ok()?;
        if !output.status.success() || output.stdout.is_empty() {
            return None;
        }
    }
    let name = repository.file_name()?.to_string_lossy();
    let directory = repository.with_file_name(format!("{name}.agent-worktrees"));
    fs::create_dir_all(&directory).ok()?;
    // Thread IDs can be reused after deletion. Keep old worktrees and their branches available.
    let checkout =
        tempfile::Builder::new().prefix(&format!("thread-{thread_id}-")).tempdir_in(&directory).ok()?;
    let checkout_name = checkout.path().file_name()?.to_str()?;
    let branch = format!("agent/{checkout_name}");
    // Git for Windows accepts a relative destination without the verbatim path prefix.
    let destination = Path::new("..").join(directory.file_name()?).join(checkout_name);
    let added = git().args(["worktree", "add", "-b", &branch]).arg(destination).output().ok()?;
    added.status.success().then(|| checkout.keep())
}

impl Server {
    pub(super) fn spawn_thread(
        self: &Arc<Self>,
        parent: i64,
        title: &str,
        task: Option<&str>,
    ) -> Result<(i64, Option<PathBuf>)> {
        let mut runs = lock(&self.runs);
        let cancelled = runs.get(&parent).context("Parent thread is not running")?;
        if cancelled.load(Ordering::Relaxed) {
            bail!("Parent run cancelled");
        }
        let mut store = lock(&self.store);
        if task.is_none() {
            let parent_thread = store.thread(parent)?;
            let id = store.create_delegated_thread(&parent_thread, title, None)?.id;
            return Ok((id, None));
        }
        ensure_run_capacity(&runs)?;
        // Reload the parent: its run may have switched models since it started.
        let (parent_thread, model) = self.thread_model(&store, parent)?;
        let project = store.project(parent_thread.project)?;
        let child = store.create_delegated_thread(&parent_thread, title, task)?;
        let id = child.id;
        let worktree = create_worktree(Path::new(&project.path), id).and_then(|path| {
            match store.set_thread_worktree_path(id, Some(&path.to_string_lossy())) {
                Ok(()) => Some(path),
                Err(error) => {
                    eprintln!("spawn_thread {id}: cannot record worktree {}: {error:#}", path.display());
                    None
                }
            }
        });
        if worktree.is_none() {
            eprintln!(
                "spawn_thread {id}: no isolated git worktree available; the new thread shares the project directory"
            );
        }
        self.launch_turns(&mut runs, child, model);
        Ok((id, worktree))
    }

    /// One worker owns this thread's run slot for as long as it keeps draining its queue.
    pub(super) fn launch_turns(self: &Arc<Self>, runs: &mut ActiveRuns, mut info: Thread, mut model: Model) {
        let thread = info.id;
        let cancelled = Arc::new(AtomicBool::new(false));
        runs.insert(thread, cancelled.clone());
        let server = self.clone();
        std::thread::spawn(move || loop {
            let result = server.run_turn(&info, &model, &cancelled);
            match server.complete_turn(thread, &cancelled, result) {
                Ok(Some(next)) => (info, model) = next,
                Ok(None) => break,
                Err(error) => {
                    eprintln!("Finishing thread {thread}: {error:#}");
                    break;
                }
            }
        });
    }

    fn complete_turn(
        &self,
        thread: i64,
        cancelled: &AtomicBool,
        result: Result<()>,
    ) -> Result<Option<(Thread, Model)>> {
        // Serialize cancellation, new sends, and handoff so we never lose a queued message or start two workers.
        let mut runs = lock(&self.runs);
        let next = (|| {
            let store = lock(&self.store);
            let mut error = result.err().map(|e| format!("{e:#}"));
            if error.is_none() && cancelled.load(Ordering::Relaxed) {
                error = Some("Run cancelled".into());
            }
            let mut next = None;
            if error.is_none() && store.has_queued(thread)? {
                match self.thread_model(&store, thread) {
                    Ok(model) => next = Some(model),
                    Err(e) => error = Some(format!("Queue paused: {e:#}")),
                }
            }
            store.finish_turn(thread, error.as_deref(), next.is_some())?;
            Ok(next)
        })();
        if !matches!(next, Ok(Some(_))) {
            runs.remove(&thread);
        }
        next
    }
}

#[cfg(test)]
mod tests;
