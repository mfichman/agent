use crate::protocol::*;
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use std::{path::Path, sync::mpsc, time::Duration};

mod sql;
pub use sql::SqliteMemory;

const MAX_QUEUED_MESSAGES: usize = 16;
const SELECT_THREAD: &str = "SELECT id,project,title,model,state,cost,effort,
    (SELECT COALESCE(sum(json_extract(tokens,'$.unpriced_calls')),0) FROM usage WHERE usage.thread=threads.id),
    worktree_path FROM threads";

pub const SQL_DEFAULT_BYTES: usize = 8 * 1024;
pub const SQL_MIN_BYTES: usize = 1024;
pub const SQL_MAX_BYTES: usize = 32 * 1024;

/// Tables, and the read-only `app_` views the agent can query with `app_sql`.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE);
CREATE TABLE IF NOT EXISTS threads (
    id INTEGER PRIMARY KEY, project INTEGER NOT NULL REFERENCES projects(id),
    title TEXT NOT NULL, model TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'idle',
    cost INTEGER NOT NULL DEFAULT 0, effort TEXT NOT NULL DEFAULT '', worktree_path TEXT);
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY, thread INTEGER NOT NULL REFERENCES threads(id), body TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread, id);
CREATE TABLE IF NOT EXISTS image_attachments (
    id INTEGER PRIMARY KEY AUTOINCREMENT, thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    mime_type TEXT NOT NULL, bytes BLOB NOT NULL);
CREATE INDEX IF NOT EXISTS image_attachments_thread ON image_attachments(thread);
CREATE TABLE IF NOT EXISTS model_checkpoints (
    thread INTEGER PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
    keep_from INTEGER NOT NULL CHECK(keep_from > 0), text TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS queued_messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT, thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    text TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS queued_messages_thread ON queued_messages(thread, id);
CREATE TABLE IF NOT EXISTS usage (
    id INTEGER PRIMARY KEY, thread INTEGER NOT NULL REFERENCES threads(id), model TEXT NOT NULL,
    tokens TEXT NOT NULL, rates TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
CREATE INDEX IF NOT EXISTS usage_thread ON usage(thread);
CREATE TABLE IF NOT EXISTS paired_devices (name TEXT PRIMARY KEY, id TEXT NOT NULL UNIQUE, psk BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS approved_commands (normalized TEXT PRIMARY KEY, pattern TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS approved_commands_pattern ON approved_commands(pattern);
CREATE TABLE IF NOT EXISTS model_catalog (name TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS api_keys (env TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS thread_inbox (
    id INTEGER PRIMARY KEY, sender INTEGER NOT NULL REFERENCES threads(id),
    recipient INTEGER NOT NULL REFERENCES threads(id), text TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP, delivered_message INTEGER REFERENCES messages(id));
CREATE INDEX IF NOT EXISTS inbox_recipient ON thread_inbox(recipient, delivered_message, id);
CREATE VIEW IF NOT EXISTS app_projects AS SELECT id,name,path FROM projects;
CREATE VIEW IF NOT EXISTS app_threads AS
    SELECT id,project,title,model,state,cost AS cost_nanousd,effort,worktree_path FROM threads;
CREATE VIEW IF NOT EXISTS app_messages AS
    SELECT id,thread,json_extract(body,'$.role') AS role, json_extract(body,'$.text') AS text,
        json_extract(body,'$.calls') AS calls, json_extract(body,'$.call_id') AS call_id FROM messages;
CREATE VIEW IF NOT EXISTS app_usage AS SELECT id,thread,model,tokens,rates,at FROM usage;
CREATE VIEW IF NOT EXISTS app_inbox AS SELECT id,sender,recipient,text,created_at,delivered_message FROM thread_inbox;
CREATE VIEW IF NOT EXISTS app_schema AS SELECT name,sql FROM sqlite_schema
    WHERE type='view' AND name IN ('app_projects','app_threads','app_messages','app_usage','app_inbox','app_schema');
";

/// The daemon database. Saved API keys and device keys are stored as-is: anyone who can
/// read this file can read them. No `app_` view exposes those tables.
pub struct Store(Connection);

impl Store {
    pub fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let db = Connection::open(directory.join("app.sqlite"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        db.execute_batch(SCHEMA)?;
        Ok(Self(db))
    }

    /// Notifies on every commit to this connection (explicit transactions and
    /// autocommit writes alike), so the server can push one coalesced change
    /// event instead of clients polling. The sender must never block: it is an
    /// unbounded channel drained by the server's hub thread.
    pub fn set_commit_notifier(&mut self, notifier: mpsc::Sender<()>) {
        self.0.commit_hook(Some(move || {
            let _ = notifier.send(());
            false
        }));
    }

    /// Discovered model bodies from the last refresh.
    pub fn cached_model_bodies(&self) -> Result<Vec<String>> {
        let mut statement = self.0.prepare("SELECT body FROM model_catalog ORDER BY name")?;
        let bodies =
            statement.query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<_>>()?;
        Ok(bodies)
    }

    pub fn api_keys(&self) -> Result<std::collections::BTreeMap<String, String>> {
        let mut statement = self.0.prepare("SELECT env,value FROM api_keys")?;
        let keys = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(keys)
    }

    /// Saves a key, or forgets it when `value` is blank.
    pub fn set_api_key(&self, env: &str, value: &str) -> Result<()> {
        if value.trim().is_empty() {
            self.0.execute("DELETE FROM api_keys WHERE env=?1", [env])?;
        } else {
            self.0.execute(
                "INSERT INTO api_keys(env,value) VALUES (?1,?2) ON CONFLICT(env) DO UPDATE SET value=excluded.value",
                params![env, value.trim()],
            )?;
        }
        Ok(())
    }

    pub fn cache_model_bodies(&self, bodies: &[String]) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute("DELETE FROM model_catalog", [])?;
        for body in bodies {
            tx.execute("INSERT INTO model_catalog(name,body) VALUES (json_extract(?1,'$.name'),?1)", [body])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        let mut statement = self.0.prepare("SELECT id,name,path FROM projects ORDER BY name")?;
        let projects = statement.query_map([], Self::read_project)?.collect::<rusqlite::Result<_>>()?;
        Ok(projects)
    }

    pub(crate) fn project(&self, id: i64) -> Result<Project> {
        self.0
            .query_row("SELECT id,name,path FROM projects WHERE id=?1", [id], Self::read_project)
            .optional()?
            .context("Project not found")
    }

    fn read_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
        Ok(Project { id: row.get(0)?, name: row.get(1)?, path: row.get(2)? })
    }

    pub fn create_project(&self, name: &str, path: &str) -> Result<()> {
        if name.trim().is_empty() {
            bail!("Project name is empty");
        }
        let path = std::fs::canonicalize(path).context("Project directory does not exist")?;
        if !path.is_dir() {
            bail!("Project path must be a directory");
        }
        self.0.execute(
            "INSERT INTO projects(name,path) VALUES (?1,?2)",
            params![name.trim(), path.to_string_lossy()],
        )?;
        Ok(())
    }

    pub fn threads(&self) -> Result<Vec<Thread>> {
        let mut statement = self.0.prepare(&format!("{SELECT_THREAD} ORDER BY id DESC"))?;
        let threads = statement.query_map([], Self::read_thread)?.collect::<rusqlite::Result<_>>()?;
        Ok(threads)
    }

    pub fn thread(&self, id: i64) -> Result<Thread> {
        self.0
            .query_row(&format!("{SELECT_THREAD} WHERE id=?1"), [id], Self::read_thread)
            .optional()?
            .context("Thread not found")
    }

    fn read_thread(row: &rusqlite::Row<'_>) -> rusqlite::Result<Thread> {
        let effort: String = row.get(6)?;
        Ok(Thread {
            id: row.get(0)?,
            project: row.get(1)?,
            title: row.get(2)?,
            model: row.get(3)?,
            state: ThreadState::parse(&row.get::<_, String>(4)?),
            cost_nanousd: row.get(5)?,
            effort: Effort::parse(&effort).unwrap_or_default(),
            unpriced_calls: row.get(7)?,
            worktree_path: row.get(8)?,
        })
    }

    /// Forgets a project and its chats. The folder on disk and the agent's memory are untouched.
    pub fn delete_project(&mut self, project: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        Self::delete_threads(&tx, "project=?1", &[project], "Stop this project's running chat first")?;
        if tx.execute("DELETE FROM projects WHERE id=?1", [project])? == 0 {
            bail!("Project not found");
        }
        Ok(tx.commit()?)
    }

    /// Permanently removes one thread and its history, without changing its project or other threads.
    pub fn delete_thread(&mut self, thread: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        thread_project(&tx, thread)?;
        Self::delete_threads(&tx, "id=?1", &[thread], "Stop the thread before deleting it")?;
        Ok(tx.commit()?)
    }

    /// Deletes all rows below the anchor in its project (the sidebar lists descending IDs).
    pub fn delete_threads_below(&mut self, anchor: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        let project = thread_project(&tx, anchor)?;
        let message = "Stop the running threads below this thread before deleting them";
        Self::delete_threads(&tx, "project=?1 AND id<?2", &[project, anchor], message)?;
        Ok(tx.commit()?)
    }

    /// Deletes the threads matching `predicate`, fixed SQL with its values bound through `args`,
    /// unless one is running.
    fn delete_threads(
        tx: &rusqlite::Transaction<'_>,
        predicate: &str,
        args: &[i64],
        running: &str,
    ) -> Result<()> {
        let args = rusqlite::params_from_iter(args);
        let threads = format!("(SELECT id FROM threads WHERE {predicate})");
        let busy = format!("SELECT EXISTS(SELECT 1 FROM threads WHERE {predicate} AND state='running')");
        if tx.query_row(&busy, args.clone(), |r| r.get(0))? {
            bail!("{running}");
        }
        for statement in [
            format!("DELETE FROM thread_inbox WHERE sender IN {threads} OR recipient IN {threads}"),
            format!("DELETE FROM usage WHERE thread IN {threads}"),
            format!("DELETE FROM messages WHERE thread IN {threads}"),
            format!("DELETE FROM threads WHERE {predicate}"),
        ] {
            tx.execute(&statement, args.clone())?;
        }
        Ok(())
    }

    pub fn create_thread(&self, project: i64, title: &str, model: &str) -> Result<i64> {
        if title.trim().is_empty() {
            bail!("Thread title is empty");
        }
        self.0.execute(
            "INSERT INTO threads(project,title,model,effort) VALUES (?1,?2,?3,?4)",
            params![project, title.trim(), model, Effort::default().as_str()],
        )?;
        Ok(self.0.last_insert_rowid())
    }

    /// Persist the new thread and any initial handoff together, before a worker can see it.
    pub(crate) fn create_delegated_thread(
        &mut self,
        parent: &Thread,
        title: &str,
        task: Option<&str>,
    ) -> Result<Thread> {
        let title = title.trim();
        if title.is_empty() || title.len() > 256 {
            bail!("Thread title must contain 1–256 bytes after trimming");
        }
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO threads(project,title,model,effort,state) VALUES (?1,?2,?3,?4,?5)",
            params![
                parent.project,
                title,
                parent.model,
                parent.effort.as_str(),
                if task.is_some() { ThreadState::Running.as_str() } else { ThreadState::Idle.as_str() }
            ],
        )?;
        let id = tx.last_insert_rowid();
        if let Some(task) = task {
            Self::queue_thread_message(&tx, parent.id, id, task)?;
        }
        tx.commit()?;
        self.thread(id)
    }

    pub fn messages(&self, thread: i64) -> Result<Vec<Message>> {
        self.0
            .prepare("SELECT body FROM messages WHERE thread=?1 ORDER BY id")?
            .query_map([thread], |r| r.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }

    /// The offset is into this thread's append-only transcript, ordered by message ID.
    /// Checkpoints are only for model requests, not thread views or public app SQL.
    pub(crate) fn model_checkpoint(&self, thread: i64) -> Result<Option<(usize, String)>> {
        Ok(self
            .0
            .query_row("SELECT keep_from,text FROM model_checkpoints WHERE thread=?1", [thread], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?)
    }

    pub(crate) fn save_model_checkpoint(&self, thread: i64, keep_from: usize, text: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO model_checkpoints(thread,keep_from,text) VALUES (?1,?2,?3)
             ON CONFLICT(thread) DO UPDATE SET keep_from=excluded.keep_from,text=excluded.text",
            params![thread, keep_from, text],
        )?;
        Ok(())
    }

    pub fn set_model(&self, thread: i64, model: &str) -> Result<()> {
        if self
            .0
            .execute("UPDATE threads SET model=?2 WHERE id=?1 AND state!='running'", params![thread, model])?
            != 1
        {
            bail!("Stop the thread before changing models, and check that it exists");
        }
        Ok(())
    }

    pub fn set_effort(&self, thread: i64, effort: Effort) -> Result<()> {
        if self.0.execute(
            "UPDATE threads SET effort=?2 WHERE id=?1 AND state!='running'",
            params![thread, effort.as_str()],
        )? != 1
        {
            bail!("Stop the thread before changing its thinking level, and check that it exists");
        }
        Ok(())
    }

    pub fn append(&self, thread: i64, message: &Message) -> Result<()> {
        Self::append_to(&self.0, thread, message)
    }

    /// The attachment and its transcript reference either both commit or neither does.
    pub(crate) fn append_attachment(
        &self,
        thread: i64,
        message: &mut Message,
        image: AttachmentImage,
        label: String,
    ) -> Result<()> {
        let tx = self.0.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO image_attachments(thread,mime_type,bytes) VALUES (?1,?2,?3)",
            params![thread, image.mime_type, image.bytes],
        )?;
        message.attachment = Some(AttachmentRef { id: tx.last_insert_rowid(), label });
        Self::append_to(&tx, thread, message)?;
        Ok(tx.commit()?)
    }

    pub fn attachment(&self, thread: i64, attachment: i64) -> Result<AttachmentImage> {
        self.0
            .query_row(
                "SELECT mime_type,bytes FROM image_attachments WHERE id=?1 AND thread=?2",
                params![attachment, thread],
                |r| Ok(AttachmentImage { mime_type: r.get(0)?, bytes: r.get(1)? }),
            )
            .optional()?
            .context("Image attachment not found")
    }

    fn append_to(db: &Connection, thread: i64, message: &Message) -> Result<()> {
        db.execute(
            "INSERT INTO messages(thread,body) VALUES (?1,?2)",
            params![thread, serde_json::to_string(message)?],
        )?;
        Ok(())
    }

    pub fn deliver_inbox(&mut self, thread: i64) -> Result<Vec<Message>> {
        let tx = self.0.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let pending = pending_inbox(&tx, thread)?;
        let mut delivered = Vec::new();
        for (id, message) in pending {
            tx.execute(
                "INSERT INTO messages(thread,body) VALUES (?1,?2)",
                params![thread, serde_json::to_string(&message)?],
            )?;
            tx.execute(
                "UPDATE thread_inbox SET delivered_message=?2 WHERE id=?1",
                params![id, tx.last_insert_rowid()],
            )?;
            delivered.push(message);
        }
        tx.commit()?;
        Ok(delivered)
    }

    fn validate_message(text: &str) -> Result<()> {
        if text.trim().is_empty() || text.len() > 64 * 1024 {
            bail!("Message must contain 1–65536 bytes");
        }
        Ok(())
    }

    pub fn enqueue(&self, thread: i64, text: &str) -> Result<()> {
        Self::validate_message(text)?;
        let inserted = self.0.execute(
            "INSERT INTO queued_messages(thread,text) SELECT ?1,?2
             WHERE (SELECT count(*) FROM queued_messages WHERE thread=?1) < ?3",
            params![thread, text, MAX_QUEUED_MESSAGES],
        )?;
        if inserted == 0 {
            bail!("This thread already has {MAX_QUEUED_MESSAGES} queued messages");
        }
        Ok(())
    }

    pub fn has_queued(&self, thread: i64) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM queued_messages WHERE thread=?1)",
            [thread],
            |r| r.get(0),
        )?)
    }

    pub fn remove_queued(&self, thread: i64, message: i64) -> Result<()> {
        if self
            .0
            .execute("DELETE FROM queued_messages WHERE thread=?1 AND id=?2", params![thread, message])?
            == 0
        {
            bail!("Message is no longer queued in this thread");
        }
        Ok(())
    }

    pub fn start(&mut self, thread: i64, text: &str) -> Result<()> {
        Self::validate_message(text)?;
        let tx = self.0.transaction()?;
        Self::start_turn(&tx, thread, text)?;
        Ok(tx.commit()?)
    }

    pub fn start_next(&mut self, thread: i64) -> Result<()> {
        let tx = self.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::promote_queued(&tx, thread)?;
        Ok(tx.commit()?)
    }

    fn promote_queued(tx: &rusqlite::Transaction<'_>, thread: i64) -> Result<()> {
        let (id, text): (i64, String) = tx
            .query_row(
                "SELECT id,text FROM queued_messages WHERE thread=?1 ORDER BY id LIMIT 1",
                [thread],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .context("No queued messages")?;
        Self::start_turn(tx, thread, &text)?;
        tx.execute("DELETE FROM queued_messages WHERE id=?1", [id])?;
        Ok(())
    }

    fn start_turn(tx: &rusqlite::Transaction<'_>, thread: i64, text: &str) -> Result<()> {
        if tx.execute("UPDATE threads SET state='running' WHERE id=?1 AND state!='running'", [thread])? != 1 {
            bail!("Thread is already running or does not exist");
        }
        // A chat started from "+ New chat" is named after its first line, like other chat apps.
        let title: String = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .chars()
            .take(64)
            .collect();
        tx.execute(
            "UPDATE threads SET title=?2 WHERE id=?1 AND title='New chat' AND NOT EXISTS(SELECT 1 FROM messages WHERE thread=?1)",
            params![thread, title],
        )?;
        Self::append_to(tx, thread, &Message::text(Role::User, text))
    }

    /// Repairs a turn a stopped daemon left `running`, so a fresh worker can resume it in
    /// place: calls whose replies were never recorded get interrupted replies, a notice
    /// records the restart, and the thread stays `running` for the relaunch.
    pub fn prepare_resume(&self, thread: i64) -> Result<()> {
        // No worker owns this thread yet. Read the transcript before taking the write lock.
        let messages = self.messages(thread)?;
        let tx = rusqlite::Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        if tx.execute("UPDATE threads SET state='running' WHERE id=?1 AND state='running'", [thread])? != 1 {
            bail!("Thread is not running after the daemon stopped, or does not exist");
        }
        Self::append_missing_tool_replies(&tx, thread, &messages)?;
        Self::append_to(
            &tx,
            thread,
            &Message::text(
                Role::Notice,
                "Daemon restarted during this run. Resuming it; check the workspace before continuing.",
            ),
        )?;
        Ok(tx.commit()?)
    }

    /// Appends an interrupted reply for every call in the latest tool batch with no reply
    /// yet, so the next model request sees a complete exchange instead of re-running them.
    fn append_missing_tool_replies(db: &Connection, thread: i64, messages: &[Message]) -> Result<()> {
        if let Some(last) = messages.iter().rposition(|m| m.role == Role::Assistant && !m.calls.is_empty()) {
            for call in &messages[last].calls {
                if !messages[last + 1..].iter().any(|m| m.call_id.as_deref() == Some(&call.id)) {
                    let mut message = Message::text(
                        Role::Tool,
                        "Execution interrupted; inspect the workspace before retrying.",
                    );
                    message.call_id = Some(call.id.clone());
                    Self::append_to(db, thread, &message)?;
                }
            }
        }
        Ok(())
    }

    pub fn finish(&self, thread: i64, error: Option<&str>) -> Result<()> {
        self.finish_turn(thread, error, false)
    }

    /// Complete this turn and, if advancing, append the next user turn in the same commit.
    pub fn finish_turn(&self, thread: i64, error: Option<&str>, advance: bool) -> Result<()> {
        // This thread's worker is done writing to the transcript. Read it before taking the write lock.
        let messages = self.messages(thread)?;
        let tx = rusqlite::Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        Self::append_missing_tool_replies(&tx, thread, &messages)?;
        if let Some(error) = error {
            Self::append_to(&tx, thread, &Message::text(Role::Notice, error))?;
        }
        let state = if error.is_some() { ThreadState::Stopped } else { ThreadState::Idle };
        tx.execute("UPDATE threads SET state=?2 WHERE id=?1", params![thread, state.as_str()])?;
        if advance && error.is_none() {
            Self::promote_queued(&tx, thread)?;
        }
        Ok(tx.commit()?)
    }

    pub fn record_usage(&mut self, thread: i64, model: &str, usage: &Usage, rates: &Value) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO usage(thread,model,tokens,rates) VALUES (?1,?2,?3,?4)",
            params![thread, model, serde_json::to_string(usage)?, serde_json::to_string(rates)?],
        )?;
        tx.execute("UPDATE threads SET cost=cost+?2 WHERE id=?1", params![thread, usage.cost_nanousd])?;
        tx.commit()?;
        Ok(())
    }

    /// Whether the user previously approved this command, exactly (after normalization) or
    /// with the same quote-stripped pattern; see `normalized_command`.
    pub fn is_command_approved(&self, command: &RunCommand) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM approved_commands WHERE normalized=?1 OR pattern=?2)",
            params![normalized_command(command, false), normalized_command(command, true)],
            |row| row.get(0),
        )?)
    }

    /// Remember a command the user just approved, so it need not prompt again. Denials are
    /// never recorded (callers only record after an approval).
    pub fn record_command_approval(&self, command: &RunCommand) -> Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO approved_commands(normalized,pattern) VALUES (?1,?2)",
            params![normalized_command(command, false), normalized_command(command, true)],
        )?;
        Ok(())
    }

    pub(crate) fn last_input_tokens(&self, thread: i64, model: &str) -> Result<Option<u64>> {
        Ok(self.0.query_row(
            "SELECT json_extract(tokens,'$.input') FROM usage WHERE thread=?1 AND model=?2 ORDER BY id DESC LIMIT 1",
            params![thread, model], |row| row.get(0),
        ).optional()?.flatten())
    }

    pub fn view(&self, thread: i64) -> Result<ThreadView> {
        // A queued message moving into the transcript must appear in exactly one of the lists.
        let tx = self.0.unchecked_transaction()?;
        let mut usage = Usage::default();
        for row in tx
            .prepare("SELECT tokens FROM usage WHERE thread=?1")?
            .query_map([thread], |r| r.get::<_, String>(0))?
        {
            usage.add(&serde_json::from_str(&row?)?);
        }
        let mut messages = self.messages(thread)?;
        messages.extend(pending_inbox(&tx, thread)?.into_iter().map(|(_, message)| message));
        for message in &mut messages {
            message.native = None;
        }
        let queued = tx
            .prepare("SELECT id,text FROM queued_messages WHERE thread=?1 ORDER BY id")?
            .query_map([thread], |r| Ok(QueuedMessage { id: r.get(0)?, text: r.get(1)? }))?
            .collect::<rusqlite::Result<_>>()?;
        let view = ThreadView { thread: self.thread(thread)?, messages, usage, queued };
        tx.commit()?;
        Ok(view)
    }

    /// Records (or clears, with `None`) this thread's isolated git worktree.
    pub fn set_thread_worktree_path(&self, thread: i64, worktree_path: Option<&str>) -> Result<()> {
        if self
            .0
            .execute("UPDATE threads SET worktree_path=?2 WHERE id=?1", params![thread, worktree_path])?
            != 1
        {
            bail!("Thread not found");
        }
        Ok(())
    }

    pub fn send_thread_message(&self, sender: i64, recipient: i64, text: &str) -> Result<i64> {
        Self::queue_thread_message(&self.0, sender, recipient, text)
    }

    fn queue_thread_message(db: &Connection, sender: i64, recipient: i64, text: &str) -> Result<i64> {
        if sender == recipient {
            bail!("Choose another thread");
        }
        if text.trim().is_empty() || text.len() > 16 * 1024 {
            bail!("Thread message must contain 1–16384 bytes");
        }
        let project_of = |thread: i64| -> Result<i64> {
            db.query_row("SELECT project FROM threads WHERE id=?1", [thread], |r| r.get(0))
                .optional()?
                .context("Thread not found")
        };
        if project_of(sender)? != project_of(recipient)? {
            bail!("Threads belong to different projects; messages cannot cross projects");
        }
        db.execute(
            "INSERT INTO thread_inbox(sender,recipient,text) VALUES (?1,?2,?3)",
            params![sender, recipient, text],
        )?;
        Ok(db.last_insert_rowid())
    }

    /// The name of the paired device with this ID, if `key` is its key.
    pub(crate) fn device(&self, id: &str, key: &str) -> Result<Option<String>> {
        let device: Option<(String, Vec<u8>)> = self
            .0
            .query_row("SELECT name,psk FROM paired_devices WHERE id=?1", [id], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()?;
        Ok(device.filter(|(_, psk)| key_matches(psk, key)).map(|(name, _)| name))
    }

    /// Pairs a device under this name, unless the name is taken.
    pub(crate) fn add_device(db: &Connection, name: &str, device_id: &str, key: &[u8]) -> Result<bool> {
        let inserted = db.execute(
            "INSERT INTO paired_devices(name,id,psk) VALUES (?1,?2,?3) ON CONFLICT(name) DO NOTHING",
            params![name, device_id, key],
        )?;
        Ok(inserted != 0)
    }

    pub fn revoke_device(&self, name: &str) -> Result<bool> {
        Ok(self.0.execute("DELETE FROM paired_devices WHERE name=?1", [name])? != 0)
    }

    pub fn local_desktop(&self) -> Result<(String, Vec<u8>)> {
        self.device_named("local-desktop")
    }

    pub(crate) fn device_named(&self, name: &str) -> Result<(String, Vec<u8>)> {
        Ok(self.0.query_row("SELECT id,psk FROM paired_devices WHERE name=?1", [name], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?)
    }

    pub fn transaction(&mut self) -> Result<rusqlite::Transaction<'_>> {
        Ok(self.0.transaction()?)
    }
}

/// Whether `given` is the base64 form of `key`, taking the same time wherever they differ.
pub(crate) fn key_matches(key: &[u8], given: &str) -> bool {
    let key = BASE64.encode(key);
    key.len() == given.len() && key.bytes().zip(given.bytes()).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0
}

/// v1 command identity for learned approvals: directory, program, and args (not
/// `timeout_secs`, which does not change what runs), JSON-encoded to keep field
/// boundaries. Whitespace is trimmed and collapsed in each field. With `strip_quoted`,
/// the contents of single/double-quoted spans are dropped (the quote marks remain, so
/// `'x'` and `"x"` do not match, and an escaped quote does not end a span); the
/// directory is never quote-stripped. This is intentionally permissive: a whole shell
/// script passed as one quoted argument collapses to its outer pattern.
fn normalized_command(command: &RunCommand, strip_quoted: bool) -> String {
    let part = |text: &str, strip: bool| -> String {
        let stripped;
        let text = if strip {
            stripped = strip_quoted_contents(text);
            &stripped
        } else {
            text
        };
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let args: Vec<String> = command.args.iter().map(|arg| part(arg, strip_quoted)).collect();
    serde_json::json!([part(&command.directory, false), part(&command.program, strip_quoted), args])
        .to_string()
}

/// Drops the contents of single/double-quoted spans, keeping the quote marks. A
/// backslash escapes the next character (it cannot end a span). An unterminated
/// quote strips the rest of the string.
fn strip_quoted_contents(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in text.chars() {
        if escaped {
            escaped = false;
            if quote.is_none() {
                out.push(c);
            }
        } else if c == '\\' {
            escaped = true;
            if quote.is_none() {
                out.push(c);
            }
        } else if quote == Some(c) {
            quote = None;
            out.push(c);
        } else if quote.is_none() {
            out.push(c);
            if c == '\'' || c == '"' {
                quote = Some(c);
            }
        }
    }
    out
}

/// The thread's project, or an error if there is no such thread.
fn thread_project(db: &Connection, thread: i64) -> Result<i64> {
    let project =
        db.query_row("SELECT project FROM threads WHERE id=?1", [thread], |r| r.get(0)).optional()?;
    project.context("Thread not found")
}

fn pending_inbox(db: &Connection, thread: i64) -> Result<Vec<(i64, Message)>> {
    let mut statement = db.prepare(
        "SELECT id,sender,text,created_at FROM thread_inbox
         WHERE recipient=?1 AND delivered_message IS NULL ORDER BY id LIMIT 32",
    )?;
    let rows = statement.query_map([thread], |r| {
        let (id, sender, text, at): (i64, i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
        let text =
            format!("Message #{id} from thread {sender} at {at} UTC (another agent, not the user):\n{text}");
        Ok((id, Message::text(Role::Thread, text)))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests;
