//! Run slots and queue handoff, owning the run lock (taken before the store lock).

use super::{Config, Settings};
use crate::agent::{self, RunContext, RunLimits};
use crate::{
    lock,
    model::Model,
    protocol::{Effort, Thread, ThreadState},
};
use anyhow::{bail, Context, Result};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub(super) type ActiveRuns = HashMap<i64, Arc<AtomicBool>>;

pub(super) fn ensure_run_capacity(runs: &ActiveRuns) -> Result<()> {
    if runs.len() >= 8 {
        bail!("At most eight runs may execute at once");
    }
    Ok(())
}

pub(super) struct Scheduler {
    pub(super) runs: Mutex<ActiveRuns>,
    pub(super) store: Arc<Mutex<crate::store::Store>>,
    pub(super) settings: Arc<Settings>,
    pub(super) clients: Arc<crate::connected_clients::ConnectedClients>,
    pub(super) config: Config,
    pub(super) directory: PathBuf,
}

const MAX_SPAWNED_THREADS_PER_TURN: usize = 8;

fn create_worktree(project: &Path, thread_id: i64) -> Option<PathBuf> {
    let project = fs::canonicalize(project).ok()?;
    let repository = crate::workspace::repository_root(&project).ok()?;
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

impl Scheduler {
    pub(super) fn spawn_thread(
        self: &Arc<Self>,
        parent: i64,
        title: &str,
        task: Option<&str>,
    ) -> Result<(i64, Option<PathBuf>)> {
        let (mut runs, mut store) = (lock(&self.runs), lock(&self.store));
        let cancelled = runs.get(&parent).context("Parent thread is not running")?;
        if cancelled.load(Ordering::Relaxed) {
            bail!("Parent run cancelled");
        }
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
        let scheduler = self.clone();
        std::thread::spawn(move || loop {
            let result = scheduler.run_turn(&info, &model, &cancelled);
            match scheduler.complete_turn(thread, &cancelled, result) {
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
        let (mut runs, store) = (lock(&self.runs), lock(&self.store));
        let next = (|| {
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

    fn thread_model(&self, store: &crate::store::Store, thread: i64) -> Result<(Thread, Model)> {
        let info = store.thread(thread)?;
        let Some(model) = self.settings.model(&info.model) else {
            bail!("This chat's model is unavailable; choose another");
        };
        Ok((info, model))
    }

    fn run_turn(self: &Arc<Self>, info: &Thread, model: &Model, cancelled: &AtomicBool) -> Result<()> {
        let provider = crate::model::HttpModel {
            model: model.clone(),
            key: self.settings.key(model.provider().key_env),
            max_output: self.config.max_output_tokens,
            effort: info.effort,
            cache_key: format!("thread-{}", info.id),
            tools: crate::tools::schema::definitions().into(),
        };
        let limits =
            RunLimits { steps: self.config.max_steps, budget_nanousd: self.config.run_budget_nanousd };
        let mut memory = crate::store::SqliteMemory::open(&self.directory.join("memory.sqlite"))?;
        let spawned = std::cell::Cell::new(0);
        let spawn_thread = |title: &str, task: Option<&str>| {
            if spawned.get() >= MAX_SPAWNED_THREADS_PER_TURN {
                bail!("At most {MAX_SPAWNED_THREADS_PER_TURN} threads may be spawned per user turn");
            }
            let spawned_thread = self.spawn_thread(info.id, title, task)?;
            spawned.set(spawned.get() + 1);
            Ok(spawned_thread)
        };
        agent::run(
            info.id,
            model,
            &provider,
            &limits,
            RunContext {
                cancelled,
                memory: &mut memory,
                clients: &self.clients,
                spawn_thread: Some(&spawn_thread),
                store: &self.store,
            },
        )
    }

    /// Relaunches runs a stopped daemon left in `running`, continuing their transcripts in
    /// place; queued messages follow once the resumed turn succeeds (see `complete_turn`).
    /// A thread that cannot resume is finished as stopped instead, so it is never stranded
    /// `running` with no worker and its queue stays put for `ResumeQueue`. Threads already
    /// stopped (cancelled or failed) are left alone.
    pub(super) fn resume_interrupted(self: &Arc<Self>) {
        let interrupted: Vec<i64> = match lock(&self.store).threads() {
            Ok(threads) => threads
                .into_iter()
                .filter(|thread| thread.state == ThreadState::Running)
                .map(|thread| thread.id)
                .collect(),
            Err(error) => {
                eprintln!("Listing threads to resume after restart: {error:#}");
                return;
            }
        };
        for thread in interrupted {
            let (mut runs, store) = (lock(&self.runs), lock(&self.store));
            if runs.contains_key(&thread) {
                continue;
            }
            let failure = match ensure_run_capacity(&runs) {
                Err(error) => Some(error),
                Ok(()) => match self.thread_model(&store, thread) {
                    Ok((info, model)) => match store.prepare_resume(thread) {
                        Ok(()) => {
                            self.launch_turns(&mut runs, info, model);
                            None
                        }
                        Err(error) => Some(error),
                    },
                    Err(error) => Some(error),
                },
            };
            if let Some(error) = failure {
                eprintln!("Resuming thread {thread} after restart: {error:#}");
                let message = format!(
                    "Daemon restarted during this run, but it could not be resumed: {error:#}. \
                     Check the workspace before continuing; queued messages are kept."
                );
                if let Err(error) = store.finish(thread, Some(&message)) {
                    eprintln!("Finishing unresumed thread {thread}: {error:#}");
                }
            }
        }
    }

    pub(super) fn send(self: &Arc<Self>, thread: i64, text: &str) -> Result<()> {
        let (mut runs, mut store) = (lock(&self.runs), lock(&self.store));
        if runs.contains_key(&thread) || store.has_queued(thread)? {
            return store.enqueue(thread, text);
        }
        ensure_run_capacity(&runs)?;
        let (info, model) = self.thread_model(&store, thread)?;
        store.start(thread, text)?;
        self.launch_turns(&mut runs, info, model);
        Ok(())
    }
    pub(super) fn resume_queue(self: &Arc<Self>, thread: i64) -> Result<()> {
        let (mut runs, mut store) = (lock(&self.runs), lock(&self.store));
        if !runs.contains_key(&thread) && store.has_queued(thread)? {
            ensure_run_capacity(&runs)?;
            let (info, model) = self.thread_model(&store, thread)?;
            store.start_next(thread)?;
            self.launch_turns(&mut runs, info, model);
        }
        Ok(())
    }
    pub(super) fn set_model(&self, thread: i64, model: &str) -> Result<crate::protocol::ThreadView> {
        let (_runs, store) = (lock(&self.runs), lock(&self.store));
        if self.settings.model(model).is_none() {
            bail!("Unknown model, or its provider has no key");
        }
        store.set_model(thread, model).and_then(|()| store.view(thread))
    }
    pub(super) fn set_effort(&self, thread: i64, effort: &Effort) -> Result<crate::protocol::ThreadView> {
        let (_runs, store) = (lock(&self.runs), lock(&self.store));
        store.set_effort(thread, *effort).and_then(|()| store.view(thread))
    }
    pub(super) fn cancel(&self, thread: i64) -> Result<()> {
        if let Some(cancel) = lock(&self.runs).get(&thread) {
            cancel.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
    pub(super) fn delete_project(&self, project: i64) -> Result<()> {
        let (_runs, mut store) = (lock(&self.runs), lock(&self.store));
        store.delete_project(project)
    }
    pub(super) fn delete_thread(&self, thread: i64) -> Result<()> {
        let (runs, mut store) = (lock(&self.runs), lock(&self.store));
        if runs.contains_key(&thread) {
            bail!("Stop the thread before deleting it");
        }
        store.delete_thread(thread)
    }
    pub(super) fn delete_threads_below(&self, thread: i64) -> Result<()> {
        let (_runs, mut store) = (lock(&self.runs), lock(&self.store));
        store.delete_threads_below(thread)
    }
    pub(super) fn remove_queued(&self, thread: i64, message: i64) -> Result<()> {
        let (_runs, store) = (lock(&self.runs), lock(&self.store));
        store.remove_queued(thread, message)
    }
}

#[cfg(test)]
mod tests;
