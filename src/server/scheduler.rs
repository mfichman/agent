//! Run-scheduler extraction: the map of live runs plus the turn lifecycle
//! (`launch_turns` / `complete_turn` / `spawn_thread`) that `Server` delegates to.
//!
//! Lock order throughout the daemon is runs → store → models → fallback → keys.
//! Every lock here is poison-tolerant: a panicked holder must never take the
//! daemon down with it, so guards are recovered instead of unwrapped.

use super::Server;
use crate::{model::Model, protocol::Thread, store::Store};
use anyhow::{bail, Context, Result};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};

pub(crate) const MAX_RUNS: usize = 4;

/// Locks `mutex`, recovering the guard if a previous holder panicked.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub type RunsGuard<'a> = MutexGuard<'a, HashMap<i64, Arc<AtomicBool>>>;

/// Live runs: thread ID → cancellation flag. Holding the guard serializes
/// starting, finishing, cancelling, and deleting runs against each other.
#[derive(Default)]
pub struct RunScheduler {
    runs: Mutex<HashMap<i64, Arc<AtomicBool>>>,
}

#[allow(dead_code)]
impl RunScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn lock(&self) -> RunsGuard<'_> {
        lock(&self.runs)
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_running(&self, thread: i64) -> bool {
        self.lock().contains_key(&thread)
    }

    /// The cancellation flag for `thread`, cloned so callers need not hold the lock.
    pub fn cancelled_flag(&self, thread: i64) -> Option<Arc<AtomicBool>> {
        self.lock().get(&thread).cloned()
    }

    pub fn insert(&self, thread: i64, cancelled: Arc<AtomicBool>) {
        self.lock().insert(thread, cancelled);
    }

    pub fn remove(&self, thread: i64) {
        self.lock().remove(&thread);
    }

    /// Capacity check against an already-held runs guard.
    pub(crate) fn ensure_capacity_locked(active: usize) -> Result<()> {
        if active >= MAX_RUNS {
            bail!("At most four runs may execute at once");
        }
        Ok(())
    }

    pub fn ensure_capacity(&self) -> Result<()> {
        Self::ensure_capacity_locked(self.len())
    }
}

/// The sibling worktree directory for `thread_id` in `project`
/// (e.g. `/repo` → `/repo.agent-worktrees/thread-42`, branch `agent/thread-42`).
fn sibling_worktree_path(project: &Path, thread_id: i64) -> Option<PathBuf> {
    let file_name = project.file_name()?.to_string_lossy();
    let parent = project.parent()?;
    Some(parent.join(format!("{file_name}.agent-worktrees")).join(format!("thread-{thread_id}")))
}

/// Creates an isolated git worktree for a spawned thread, or returns `None`
/// (caller falls back to the shared project directory) when the project is not
/// a git work tree, the destination already exists, or `git worktree add` fails.
fn create_worktree(project: &Path, thread_id: i64) -> Option<PathBuf> {
    let git = |args: &[&std::ffi::OsStr]| Command::new("git").arg("-C").arg(project).args(args).output();
    let inside =
        git(&[std::ffi::OsStr::new("rev-parse"), std::ffi::OsStr::new("--is-inside-work-tree")]).ok()?;
    if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
        return None;
    }
    let destination = sibling_worktree_path(project, thread_id)?;
    if destination.exists() {
        return None;
    }
    fs::create_dir_all(destination.parent()?).ok()?;
    let branch = format!("agent/thread-{thread_id}");
    let added_new = git(&[
        std::ffi::OsStr::new("worktree"),
        std::ffi::OsStr::new("add"),
        std::ffi::OsStr::new("-b"),
        std::ffi::OsStr::new(&branch),
        destination.as_os_str(),
    ]);
    let added = match added_new {
        Ok(output) if output.status.success() => Some(()),
        // A leftover branch from an earlier attempt can be checked out as-is.
        _ => git(&[
            std::ffi::OsStr::new("worktree"),
            std::ffi::OsStr::new("add"),
            destination.as_os_str(),
            std::ffi::OsStr::new(&branch),
        ])
        .ok()
        .filter(|output| output.status.success())
        .map(|_| ()),
    };
    if added.is_some() && destination.is_dir() {
        Some(destination)
    } else {
        let _ = fs::remove_dir_all(&destination);
        None
    }
}

impl Server {
    /// The daemon's one shared store. Guard order: after the runs guard, before models.
    pub(crate) fn lock_store(&self) -> MutexGuard<'_, Store> {
        lock(&self.store)
    }

    /// Spawns a thread and returns only its ID (the worktree-reporting form
    /// below is what production paths call; tests use this simpler shape).
    #[cfg(test)]
    pub(crate) fn spawn_thread(
        self: &Arc<Self>,
        parent: i64,
        title: &str,
        task: Option<&str>,
    ) -> Result<i64> {
        Ok(self.spawn_thread_with_worktree(parent, title, task)?.0)
    }

    /// Spawns a thread, reporting the isolated worktree when one was
    /// created for a started child. Without one the child shares the project directory.
    pub(crate) fn spawn_thread_with_worktree(
        self: &Arc<Self>,
        parent: i64,
        title: &str,
        task: Option<&str>,
    ) -> Result<(i64, Option<PathBuf>)> {
        let mut runs = self.scheduler.lock();
        let cancelled = runs.get(&parent).cloned().context("Parent thread is not running")?;
        if cancelled.load(Ordering::Relaxed) {
            bail!("Parent run cancelled");
        }
        let mut store = self.lock_store();
        if task.is_none() {
            let parent_thread = store.thread(parent)?;
            let id = store.create_delegated_thread(&parent_thread, title, None)?.id;
            return Ok((id, None));
        }
        RunScheduler::ensure_capacity_locked(runs.len())?;
        // Reload the parent: its run may have switched models since it started.
        let (parent_thread, model) = self.thread_model(&store, parent)?;
        let child = store.create_delegated_thread(&parent_thread, title, task)?;
        let id = child.id;
        let project_path = store
            .projects()?
            .into_iter()
            .find(|project| project.id == parent_thread.project)
            .map(|project| PathBuf::from(project.path));
        let worktree = project_path.as_deref().and_then(|path| create_worktree(path, id)).and_then(|path| {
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
    pub(crate) fn launch_turns(
        self: &Arc<Self>,
        runs: &mut RunsGuard<'_>,
        mut info: Thread,
        mut model: Model,
    ) {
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

    pub(crate) fn complete_turn(
        &self,
        thread: i64,
        cancelled: &AtomicBool,
        result: Result<()>,
    ) -> Result<Option<(Thread, Model)>> {
        // Serialize cancellation, new sends, and handoff so we never lose a queued message or start two workers.
        let mut runs = self.scheduler.lock();
        let next = (|| {
            let store = self.lock_store();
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
mod tests {
    use super::*;

    #[test]
    fn capacity_is_four_runs() {
        assert!(RunScheduler::ensure_capacity_locked(MAX_RUNS - 1).is_ok());
        assert!(RunScheduler::ensure_capacity_locked(MAX_RUNS).is_err());
        let scheduler = RunScheduler::new();
        for id in 0..MAX_RUNS as i64 {
            scheduler.insert(id, Arc::new(AtomicBool::new(false)));
        }
        assert!(scheduler.ensure_capacity().is_err());
        scheduler.remove(0);
        assert!(scheduler.ensure_capacity().is_ok());
        assert!(scheduler.is_running(1));
        assert!(!scheduler.is_running(0));
    }

    #[test]
    fn cancelled_flags_are_shared_with_the_map() {
        let scheduler = RunScheduler::new();
        let flag = Arc::new(AtomicBool::new(false));
        scheduler.insert(7, flag.clone());
        flag.store(true, Ordering::Relaxed);
        assert!(scheduler.cancelled_flag(7).unwrap().load(Ordering::Relaxed));
        assert!(scheduler.cancelled_flag(8).is_none());
    }

    #[test]
    fn worktree_paths_sit_beside_the_project() {
        let project = Path::new("/tmp/example/repo");
        assert_eq!(
            sibling_worktree_path(project, 42).unwrap(),
            Path::new("/tmp/example/repo.agent-worktrees/thread-42")
        );
        assert!(sibling_worktree_path(Path::new("/"), 1).is_none());
    }

    #[test]
    fn worktrees_are_created_in_git_repos_and_skipped_outside_them() -> Result<()> {
        let project = tempfile::tempdir()?;
        assert!(create_worktree(project.path(), 1).is_none(), "not a git repository yet");
        let run = |args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(project.path()).args(args).output()?;
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
            Ok::<(), anyhow::Error>(())
        };
        run(&["init"])?;
        run(&["config", "user.email", "test@example.com"])?;
        run(&["config", "user.name", "Test"])?;
        fs::write(project.path().join("file.txt"), "hello")?;
        run(&["add", "."])?;
        run(&["commit", "-m", "initial"])?;
        let worktree = create_worktree(project.path(), 9).expect("worktree created in a git repo");
        assert!(worktree.join("file.txt").is_file());
        assert!(create_worktree(project.path(), 9).is_none(), "second attempt finds the destination taken");
        Ok(())
    }
}
