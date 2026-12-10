use crate::protocol::*;
use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// Latest `app_threads` shape (schema v3): renames `cost`, adds `effort` and
/// `worktree_path`, and never exposes retired columns such as `labels`.
/// Schema v4 adds the per-device `role` and drops the 32-byte `psk` length
/// check so PSKs can be stored sealed (longer than the raw key).
const APP_THREADS_VIEW: &str = "CREATE VIEW app_threads AS
    SELECT id,project,title,model,state,cost AS cost_nanousd,effort,worktree_path FROM threads;";

/// Schema v1 shape, before `worktree_path` existed.
const APP_THREADS_VIEW_V1: &str = "CREATE VIEW IF NOT EXISTS app_threads AS
    SELECT id,project,title,model,state,cost AS cost_nanousd,effort FROM threads;";

/// Highest `PRAGMA user_version` this build understands.
const SCHEMA_VERSION: i64 = 4;

const MAX_QUEUED_MESSAGES: usize = 16;

pub const SQL_DEFAULT_BYTES: usize = 8 * 1024;
pub const SQL_MIN_BYTES: usize = 1024;
pub const SQL_MAX_BYTES: usize = 32 * 1024;

/// The daemon database. Saved API keys and device keys are stored as-is —
/// deliberately unencrypted: anyone who can read this file can read them, and
/// no public `app_` view exposes those tables.
pub struct Store(pub Connection);

/// Upgrades `db` to [`SCHEMA_VERSION`] in one transaction, or does nothing when current.
///
/// Ladder (databases predating versioning sit at 0 and take every step, which is
/// what makes each step idempotent on both fresh and legacy files):
/// - v0→1: baseline tables/indexes/views; backfills `threads.effort`.
/// - v1→2: adds nullable `threads.worktree_path` (per-thread git worktree, if any).
/// - v2→3: recreates `app_threads` in its latest shape, hiding retired columns
///   such as `labels` without rewriting thread rows.
/// - v3→4: adds `paired_devices.role` (`full` default; `read_only` devices may
///   not issue mutating requests) and recreates `paired_devices` without the
///   raw-key length check so sealed PSKs fit.
fn migrate(db: &Connection) -> Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        bail!("Database schema version {version} is newer than this build supports ({SCHEMA_VERSION})");
    }
    if version == SCHEMA_VERSION {
        return Ok(());
    }
    let tx = db.unchecked_transaction()?;
    if version < 1 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects (
                id INTEGER PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE);
            CREATE TABLE IF NOT EXISTS threads (
                id INTEGER PRIMARY KEY, project INTEGER NOT NULL REFERENCES projects(id),
                title TEXT NOT NULL, model TEXT NOT NULL,
                state TEXT NOT NULL DEFAULT 'idle', cost INTEGER NOT NULL DEFAULT 0,
                effort TEXT NOT NULL DEFAULT '');
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY, thread INTEGER NOT NULL REFERENCES threads(id), body TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread, id);
            CREATE TABLE IF NOT EXISTS image_attachments (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                 mime_type TEXT NOT NULL, bytes BLOB NOT NULL);
             CREATE INDEX IF NOT EXISTS image_attachments_thread ON image_attachments(thread);
             CREATE TABLE IF NOT EXISTS model_checkpoints (
                thread INTEGER PRIMARY KEY REFERENCES threads(id) ON DELETE CASCADE,
                keep_from INTEGER NOT NULL CHECK(keep_from > 0), text TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS queued_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE, text TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS queued_messages_thread ON queued_messages(thread, id);
            CREATE TABLE IF NOT EXISTS usage (
                id INTEGER PRIMARY KEY, thread INTEGER NOT NULL REFERENCES threads(id), model TEXT NOT NULL,
                tokens TEXT NOT NULL, rates TEXT NOT NULL, at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
            CREATE INDEX IF NOT EXISTS usage_thread ON usage(thread);
            CREATE TABLE IF NOT EXISTS paired_devices (name TEXT PRIMARY KEY, id TEXT NOT NULL UNIQUE, psk BLOB NOT NULL, role TEXT NOT NULL DEFAULT 'full');
            CREATE TABLE IF NOT EXISTS model_catalog (name TEXT PRIMARY KEY, body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS api_keys (env TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS settings (name TEXT PRIMARY KEY, value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS thread_inbox (
                id INTEGER PRIMARY KEY, sender INTEGER NOT NULL REFERENCES threads(id),
                recipient INTEGER NOT NULL REFERENCES threads(id), text TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                delivered_message INTEGER REFERENCES messages(id));
            CREATE INDEX IF NOT EXISTS inbox_recipient ON thread_inbox(recipient, delivered_message, id);",
        )?;
        // Databases made before thinking levels existed lack the column.
        ensure_column(
            &tx,
            "threads",
            "effort",
            "ALTER TABLE threads ADD COLUMN effort TEXT NOT NULL DEFAULT ''",
        )?;
        tx.execute_batch(&format!(
            "CREATE VIEW IF NOT EXISTS app_projects AS SELECT id,name,path FROM projects;
            CREATE VIEW IF NOT EXISTS app_messages AS
                SELECT id,thread,json_extract(body,'$.role') AS role,
                    json_extract(body,'$.text') AS text,json_extract(body,'$.calls') AS calls,
                    json_extract(body,'$.call_id') AS call_id FROM messages;
            CREATE VIEW IF NOT EXISTS app_usage AS SELECT id,thread,model,tokens,rates,at FROM usage;
            CREATE VIEW IF NOT EXISTS app_inbox AS
                SELECT id,sender,recipient,text,created_at,delivered_message FROM thread_inbox;
            {APP_THREADS_VIEW_V1}
            CREATE VIEW IF NOT EXISTS app_schema AS SELECT name,sql FROM sqlite_schema
                WHERE type='view' AND name IN
                    ('app_projects','app_threads','app_messages','app_usage','app_inbox','app_schema');"
        ))?;
    }
    if version < 2 {
        ensure_column(&tx, "threads", "worktree_path", "ALTER TABLE threads ADD COLUMN worktree_path TEXT")?;
    }
    if version < 3 {
        // Hide retired labels in the public view without rewriting existing thread data.
        tx.execute("DROP VIEW IF EXISTS app_threads", [])?;
        tx.execute(APP_THREADS_VIEW, [])?;
    }
    if version < 4 {
        // Device roles, and room for sealed PSKs (the old CHECK pinned length(psk)=32).
        ensure_column(
            &tx,
            "paired_devices",
            "role",
            "ALTER TABLE paired_devices ADD COLUMN role TEXT NOT NULL DEFAULT 'full'",
        )?;
        tx.execute_batch(
            "CREATE TABLE paired_devices_new (
                 name TEXT PRIMARY KEY, id TEXT NOT NULL UNIQUE, psk BLOB NOT NULL,
                 role TEXT NOT NULL DEFAULT 'full');
             INSERT INTO paired_devices_new(name,id,psk,role) SELECT name,id,psk,role FROM paired_devices;
             DROP TABLE paired_devices;
             ALTER TABLE paired_devices_new RENAME TO paired_devices;",
        )?;
    }
    tx.execute(&format!("PRAGMA user_version={SCHEMA_VERSION}"), [])?;
    tx.commit()?;
    Ok(())
}

/// Adds `column` to `table` unless present. `ddl` and both names are fixed literals.
fn ensure_column(db: &Connection, table: &str, column: &str, ddl: &str) -> Result<()> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
        params![table, column],
        |r| r.get(0),
    )?;
    if !exists {
        db.execute(ddl, [])?;
    }
    Ok(())
}

/// Hex-encodes the 32-byte secrets master key for its `settings` row.
/// Decodes the hex master key an encrypted-revision database kept in its
/// `settings` table. Only used by [`unseal_saved_secrets`] during migration.
fn decode_key_hex(encoded: &str) -> Result<[u8; 32]> {
    let mut bytes = Vec::with_capacity(encoded.len() / 2);
    let mut at = 0;
    while at < encoded.len() {
        let pair = encoded.get(at..at + 2).context("Invalid secrets key encoding")?;
        bytes
            .push(u8::from_str_radix(pair, 16).map_err(|_| anyhow::anyhow!("Invalid secrets key encoding"))?);
        at += 2;
    }
    bytes.try_into().map_err(|_| anyhow::anyhow!("Stored secrets key must be 32 bytes"))
}

/// One-time migration for databases written by the short-lived encrypted
/// revision: if a `secrets_key` settings row exists, decrypt every sealed
/// API key and device PSK with it, rewrite them as plaintext, and drop the
/// row (plus any leftover legacy `secrets.key` file). Runs in one transaction
/// at open; a database without the row is untouched. The format below
/// (`AGS1` magic, SHA-256 counter keystream, HMAC-SHA256 tag) mirrors the
/// deleted `secrets` module exactly — it exists only to read those rows.
fn unseal_saved_secrets(db: &Connection, directory: &Path) -> Result<()> {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    fn subkey(master: &[u8; 32], label: &[u8]) -> [u8; 32] {
        let mut hasher = Sha256::new();
        hasher.update(master);
        hasher.update(label);
        hasher.finalize().into()
    }
    fn unseal(master: &[u8; 32], sealed: &[u8]) -> Result<Vec<u8>> {
        const MAGIC: &[u8; 4] = b"AGS1";
        if sealed.len() < 4 + 16 + 32 || &sealed[..4] != MAGIC {
            bail!("Legacy sealed secret has an unrecognized format");
        }
        let (nonce, rest) = sealed[4..].split_at(16);
        let (ciphertext, tag) = rest.split_at(rest.len() - 32);
        // HMAC-SHA256 under the mac subkey, verified before decrypting.
        let mac_key = subkey(master, b"agent-secrets-mac-v1");
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for (i, byte) in mac_key.iter().enumerate() {
            ipad[i] ^= byte;
            opad[i] ^= byte;
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(MAGIC);
        inner.update(nonce);
        inner.update(ciphertext);
        let inner_hash: [u8; 32] = inner.finalize().into();
        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_hash);
        if outer.finalize().as_slice() != tag {
            bail!("Legacy sealed secret failed authentication");
        }
        let enc_key = subkey(master, b"agent-secrets-enc-v1");
        let mut plaintext = ciphertext.to_vec();
        for (block_index, chunk) in plaintext.chunks_mut(32).enumerate() {
            let mut hasher = Sha256::new();
            hasher.update(enc_key);
            hasher.update(nonce);
            hasher.update((block_index as u64).to_be_bytes());
            let block: [u8; 32] = hasher.finalize().into();
            for (byte, key_byte) in chunk.iter_mut().zip(block.iter()) {
                *byte ^= key_byte;
            }
        }
        Ok(plaintext)
    }

    let encoded: Option<String> =
        db.query_row("SELECT value FROM settings WHERE name='secrets_key'", [], |r| r.get(0)).optional()?;
    let Some(encoded) = encoded else {
        return Ok(());
    };
    let master = decode_key_hex(&encoded)?;
    let tx = db.unchecked_transaction()?;
    let mut statement = tx.prepare("SELECT env,value FROM api_keys")?;
    let mut rows = statement.query([])?;
    let mut api_keys = Vec::new();
    while let Some(row) = rows.next()? {
        let env: String = row.get(0)?;
        let value: String = row.get(1)?;
        if let Some(encoded) = value.strip_prefix("sealed:v1:") {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .context("Legacy sealed API key is not valid base64")?;
            let plaintext =
                String::from_utf8(unseal(&master, &bytes)?).context("Legacy sealed API key is not UTF-8")?;
            api_keys.push((env, plaintext));
        }
    }
    drop(rows);
    drop(statement);
    for (env, plaintext) in api_keys {
        tx.execute("UPDATE api_keys SET value=?1 WHERE env=?2", params![plaintext, env])?;
    }
    let mut statement = tx.prepare("SELECT name,psk FROM paired_devices")?;
    let mut rows = statement.query([])?;
    let mut devices = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let psk: Vec<u8> = row.get(1)?;
        // Rows paired before sealing existed are already raw; only `AGS1` blobs unseal.
        if psk.len() >= 4 && &psk[..4] == b"AGS1" {
            devices.push((name, unseal(&master, &psk)?));
        }
    }
    drop(rows);
    drop(statement);
    for (name, psk) in devices {
        tx.execute("UPDATE paired_devices SET psk=?1 WHERE name=?2", params![psk, name])?;
    }
    tx.execute("DELETE FROM settings WHERE name='secrets_key'", [])?;
    tx.commit()?;
    // The encrypted revision's standalone key file is obsolete now.
    let _ = std::fs::remove_file(directory.join("secrets.key"));
    Ok(())
}

impl Store {
    pub fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let db = Connection::open(directory.join("app.sqlite"))?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        migrate(&db)?;
        unseal_saved_secrets(&db, directory)?;
        Ok(Self(db))
    }

    pub fn cached_models(&self) -> Result<Vec<crate::model::Model>> {
        self.0
            .prepare("SELECT body FROM model_catalog ORDER BY name")?
            .query_map([], |row| row.get::<_, String>(0))?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }

    /// Keys saved from settings, as stored (plaintext — see the `Store` doc).
    /// No public `app_` view exposes this table.
    pub fn api_keys(&self) -> Result<std::collections::BTreeMap<String, String>> {
        let mut statement = self.0.prepare("SELECT env,value FROM api_keys")?;
        let mut rows = statement.query([])?;
        let mut keys = std::collections::BTreeMap::new();
        while let Some(row) = rows.next()? {
            let env: String = row.get(0)?;
            let value: String = row.get(1)?;
            keys.insert(env, value);
        }
        Ok(keys)
    }

    /// The fallback order saved from settings, if one was.
    pub fn fallback(&self) -> Result<Option<Vec<String>>> {
        let saved: Option<String> =
            self.0.query_row("SELECT value FROM settings WHERE name='fallback'", [], |r| r.get(0)).ok();
        saved.map(|json| Ok(serde_json::from_str(&json)?)).transpose()
    }

    pub fn set_fallback(&self, order: &[String]) -> Result<()> {
        self.0.execute(
            "INSERT INTO settings(name,value) VALUES ('fallback',?1)
                ON CONFLICT(name) DO UPDATE SET value=excluded.value",
            [serde_json::to_string(order)?],
        )?;
        Ok(())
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

    pub fn cache_models(&mut self, models: &[crate::model::Model]) -> Result<()> {
        let tx = self.0.transaction()?;
        tx.execute("DELETE FROM model_catalog", [])?;
        for model in models {
            tx.execute(
                "INSERT INTO model_catalog(name,body) VALUES (?1,?2)",
                params![model.name, serde_json::to_string(model)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        Ok(self
            .0
            .prepare("SELECT id,name,path FROM projects ORDER BY name")?
            .query_map([], |r| Ok(Project { id: r.get(0)?, name: r.get(1)?, path: r.get(2)? }))?
            .collect::<rusqlite::Result<_>>()?)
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
        let mut statement = self
            .0
            .prepare("SELECT id,project,title,model,state,cost,effort,
                (SELECT COALESCE(sum(json_extract(tokens,'$.unpriced_calls')),0) FROM usage WHERE usage.thread=threads.id),
                worktree_path
                FROM threads ORDER BY id DESC")?;
        let mut rows = statement.query([])?;
        let mut threads = Vec::new();
        while let Some(r) = rows.next()? {
            threads.push(Thread {
                id: r.get(0)?,
                project: r.get(1)?,
                title: r.get(2)?,
                model: r.get(3)?,
                state: r.get(4)?,
                cost_nanousd: r.get(5)?,
                effort: {
                    let effort: String = r.get(6)?;
                    if EFFORTS.contains(&effort.as_str()) {
                        effort
                    } else {
                        DEFAULT_EFFORT.into()
                    }
                },
                unpriced_calls: r.get(7)?,
                worktree_path: r.get(8)?,
            });
        }
        Ok(threads)
    }

    pub fn thread(&self, id: i64) -> Result<Thread> {
        self.threads()?.into_iter().find(|t| t.id == id).context("Thread not found")
    }

    /// Forgets a project and its chats. The folder on disk and the agent's memory are untouched.
    pub fn delete_project(&mut self, project: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        let running: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM threads WHERE project=?1 AND state='running')",
            [project],
            |r| r.get(0),
        )?;
        if running {
            bail!("Stop this project's running chat before deleting the project");
        }
        Self::delete_thread_rows(&tx, "project=?1", &[project])?;
        if tx.execute("DELETE FROM projects WHERE id=?1", [project])? == 0 {
            bail!("Project not found");
        }
        Ok(tx.commit()?)
    }

    /// Permanently removes one thread and its history, without changing its project or other threads.
    pub fn delete_thread(&mut self, thread: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        let state: String = tx
            .query_row("SELECT state FROM threads WHERE id=?1", [thread], |r| r.get(0))
            .optional()?
            .context("Thread not found")?;
        if state == "running" {
            bail!("Stop the thread before deleting it");
        }
        Self::delete_thread_rows(&tx, "id=?1", &[thread])?;
        Ok(tx.commit()?)
    }

    /// Deletes all rows below the anchor in its project (the sidebar lists descending IDs).
    pub fn delete_threads_below(&mut self, anchor: i64) -> Result<()> {
        let tx = self.0.transaction()?;
        let project: i64 = tx
            .query_row("SELECT project FROM threads WHERE id=?1", [anchor], |r| r.get(0))
            .optional()?
            .context("Thread not found")?;
        let predicate = "project=?1 AND id<?2";
        let args = [project, anchor];
        let running: bool = tx.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM threads WHERE {predicate} AND state='running')"),
            args,
            |r| r.get(0),
        )?;
        if running {
            bail!("Stop the running threads below this thread before deleting them");
        }
        Self::delete_thread_rows(&tx, predicate, &args)?;
        Ok(tx.commit()?)
    }

    /// The predicate is fixed SQL from the caller, with any values bound through `args`.
    fn delete_thread_rows(tx: &rusqlite::Transaction<'_>, predicate: &str, args: &[i64]) -> Result<()> {
        let threads = format!("(SELECT id FROM threads WHERE {predicate})");
        for statement in [
            format!("DELETE FROM thread_inbox WHERE sender IN {threads} OR recipient IN {threads}"),
            format!("DELETE FROM usage WHERE thread IN {threads}"),
            format!("DELETE FROM messages WHERE thread IN {threads}"),
            format!("DELETE FROM threads WHERE {predicate}"),
        ] {
            tx.execute(&statement, rusqlite::params_from_iter(args))?;
        }
        Ok(())
    }

    pub fn create_thread(&self, project: i64, title: &str, model: &str) -> Result<i64> {
        if title.trim().is_empty() {
            bail!("Thread title is empty");
        }
        self.0.execute(
            "INSERT INTO threads(project,title,model,effort) VALUES (?1,?2,?3,?4)",
            params![project, title.trim(), model, DEFAULT_EFFORT],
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
        let state = if task.is_some() { "running" } else { "idle" };
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO threads(project,title,model,effort,state) VALUES (?1,?2,?3,?4,?5)",
            params![parent.project, title, parent.model, parent.effort, state],
        )?;
        let id = tx.last_insert_rowid();
        if let Some(task) = task {
            Self::queue_thread_message(&tx, parent.id, id, task)?;
        }
        tx.commit()?;
        Ok(Thread {
            id,
            project: parent.project,
            title: title.into(),
            model: parent.model.clone(),
            effort: parent.effort.clone(),
            state: state.into(),
            ..Thread::default()
        })
    }

    pub fn messages(&self, thread: i64) -> Result<Vec<Message>> {
        let rows = self
            .0
            .prepare("SELECT body FROM messages WHERE thread=?1 ORDER BY id")?
            .query_map([thread], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter().map(|s| Ok(serde_json::from_str(&s)?)).collect()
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

    /// Moves a thread, running or not, to another model; used when its provider runs out of credits.
    pub fn switch_model(&self, thread: i64, model: &str) -> Result<()> {
        self.0.execute("UPDATE threads SET model=?2 WHERE id=?1", params![thread, model])?;
        Ok(())
    }

    pub fn set_effort(&self, thread: i64, effort: &str) -> Result<()> {
        if !EFFORTS.contains(&effort) {
            bail!("Unknown thinking level {effort}");
        }
        if self.0.execute(
            "UPDATE threads SET effort=?2 WHERE id=?1 AND state!='running'",
            params![thread, effort],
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
        Self::append_to(tx, thread, &Message::text("user", text))
    }

    pub fn finish(&self, thread: i64, error: Option<&str>) -> Result<()> {
        self.finish_turn(thread, error, false)
    }

    /// Complete this turn and, if advancing, append the next user turn in the same commit.
    pub fn finish_turn(&self, thread: i64, error: Option<&str>, advance: bool) -> Result<()> {
        // This thread's worker is done writing to the transcript. Read it before taking the write lock.
        let messages = self.messages(thread)?;
        let tx = rusqlite::Transaction::new_unchecked(&self.0, TransactionBehavior::Immediate)?;
        if let Some(last) = messages.iter().rposition(|m| m.role == "assistant" && !m.calls.is_empty()) {
            for call in &messages[last].calls {
                if !messages[last + 1..].iter().any(|m| m.call_id.as_deref() == Some(&call.id)) {
                    let mut message = Message::text(
                        "tool",
                        "Execution interrupted; inspect the workspace before retrying.",
                    );
                    message.call_id = Some(call.id.clone());
                    Self::append_to(&tx, thread, &message)?;
                }
            }
        }
        if let Some(error) = error {
            Self::append_to(&tx, thread, &Message::text("notice", error))?;
        }
        tx.execute(
            "UPDATE threads SET state=?2 WHERE id=?1",
            params![thread, if error.is_some() { "stopped" } else { "idle" }],
        )?;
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

    /// The isolated git worktree recorded for this thread, if one was created for it.
    /// `None` means the thread works in the shared project directory.
    pub fn thread_worktree_path(&self, thread: i64) -> Result<Option<String>> {
        self.0
            .query_row("SELECT worktree_path FROM threads WHERE id=?1", [thread], |r| {
                Ok::<Option<String>, rusqlite::Error>(r.get(0)?)
            })
            .optional()?
            .context("Thread not found")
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

    pub(crate) fn device_key(&self, id: &str) -> Result<Option<crate::wire::Key>> {
        let key: Option<Vec<u8>> = self
            .0
            .query_row("SELECT psk FROM paired_devices WHERE id=?1", [id], |row| row.get(0))
            .optional()?;
        key.map(|key| key.try_into().map_err(|_| anyhow::anyhow!("Invalid stored device key"))).transpose()
    }

    /// The device's name and its daemon-assigned role, from the pairing record.
    /// This — never anything the connecting client asserts — is authoritative
    /// for request gating. Unknown values store as `Full` (legacy rows).
    pub(crate) fn device_identity(&self, id: &str) -> Result<Option<(String, DeviceRole)>> {
        let identity = self
            .0
            .query_row("SELECT name,role FROM paired_devices WHERE id=?1", [id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        Ok(identity.map(|(name, role)| {
            (name, if role == "read_only" { DeviceRole::ReadOnly } else { DeviceRole::Full })
        }))
    }
}

fn pending_inbox(db: &Connection, thread: i64) -> Result<Vec<(i64, Message)>> {
    let pending = db
        .prepare(
            "SELECT id,sender,text,created_at FROM thread_inbox
         WHERE recipient=?1 AND delivered_message IS NULL ORDER BY id LIMIT 32",
        )?
        .query_map([thread], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(pending
        .into_iter()
        .map(|(id, sender, text, at)| {
            (
                id,
                Message::text(
                    "thread",
                    format!(
        "Message #{id} from thread {sender} at {at} UTC (another agent, not the user):\n{text}",
    ),
                ),
            )
        })
        .collect())
}

pub trait AppState {
    fn query(&self, sql: &str, max_bytes: usize) -> Result<Value>;
    fn send_thread_message(&self, sender: i64, recipient: i64, text: &str) -> Result<i64>;
}

impl AppState for Store {
    fn query(&self, sql: &str, max_bytes: usize) -> Result<Value> {
        use rusqlite::hooks::{AuthAction, Authorization};
        const VIEWS: &[&str] =
            &["app_projects", "app_threads", "app_messages", "app_usage", "app_inbox", "app_schema"];
        let db = Connection::open_in_memory()?;
        db.busy_timeout(Duration::from_secs(2))?;
        bound_sql(&db);
        // A detached snapshot prevents CTE names from impersonating trusted views.
        db.execute("ATTACH DATABASE ?1 AS app", [self.0.path().context("App database has no path")?])?;
        db.execute_batch("BEGIN")?;
        for view in VIEWS {
            db.execute_batch(&format!("CREATE TABLE {view} AS SELECT * FROM app.{view}"))?;
        }
        db.execute_batch("COMMIT; DETACH DATABASE app; PRAGMA query_only=ON;")?;
        bound_sql(&db);
        db.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| match ctx.action {
            AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
            AuthAction::Read { table_name, .. } if VIEWS.contains(&table_name) => Authorization::Allow,
            AuthAction::Function { function_name }
                if !function_name.eq_ignore_ascii_case("load_extension") =>
            {
                Authorization::Allow
            }
            _ => Authorization::Deny,
        }));
        sql_result(&db, sql, max_bytes)
    }

    fn send_thread_message(&self, sender: i64, recipient: i64, text: &str) -> Result<i64> {
        Self::queue_thread_message(&self.0, sender, recipient, text)
    }
}

pub trait MemoryStore {
    fn sql(&mut self, statements: &[String], max_bytes: usize) -> Result<Value>;
}

pub struct SqliteMemory(Connection);

impl SqliteMemory {
    pub fn open(path: &Path) -> Result<Self> {
        use rusqlite::{
            hooks::{AuthAction, Authorization},
            limits::Limit,
        };
        let db = Connection::open(path)?;
        // Concurrent runs share this database, so let writers wait for each other.
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.set_limit(Limit::SQLITE_LIMIT_LENGTH, 1024 * 1024);
        db.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 128 * 1024);
        db.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| match ctx.action {
            AuthAction::Attach { .. } | AuthAction::Detach { .. } => Authorization::Deny,
            AuthAction::Function { function_name }
                if function_name.eq_ignore_ascii_case("load_extension") =>
            {
                Authorization::Deny
            }
            AuthAction::Pragma { pragma_name, .. }
                if ![
                    "table_info",
                    "table_xinfo",
                    "table_list",
                    "index_info",
                    "index_list",
                    "foreign_key_list",
                    "integrity_check",
                    "user_version",
                    "foreign_keys",
                ]
                .contains(&pragma_name.to_ascii_lowercase().as_str()) =>
            {
                Authorization::Deny
            }
            _ => Authorization::Allow,
        }));
        Ok(Self(db))
    }
}

impl MemoryStore for SqliteMemory {
    fn sql(&mut self, statements: &[String], max_bytes: usize) -> Result<Value> {
        if statements.is_empty() || statements.len() > 16 {
            bail!("Supply 1–16 SQL statements");
        }
        bound_sql(&self.0);
        let tx = self.0.transaction()?;
        let mut results = Vec::new();
        for sql in statements {
            results.push(sql_result(&tx, sql, max_bytes)?);
        }
        let mut bytes = serde_json::to_vec(&results)?.len();
        for result in results.iter_mut().rev() {
            while bytes > max_bytes {
                let Some(rows) = result.get_mut("rows").and_then(Value::as_array_mut) else {
                    break;
                };
                let Some(row) = rows.pop() else {
                    break;
                };
                bytes -= row.to_string().len() + usize::from(!rows.is_empty());
                if result["truncated"] == false {
                    result["truncated"] = json!(true);
                    // JSON true is one byte shorter than false.
                    bytes -= 1;
                }
            }
        }
        if bytes > max_bytes {
            bail!("SQL result metadata exceeds max_bytes; increase it or select fewer columns with shorter aliases");
        }
        tx.commit()?;
        Ok(json!(results))
    }
}

fn bound_sql(db: &Connection) {
    use rusqlite::limits::Limit;
    db.set_limit(Limit::SQLITE_LIMIT_LENGTH, 1024 * 1024);
    db.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 128 * 1024);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ticks = 0;
    db.progress_handler(
        1000,
        Some(move || {
            ticks += 1;
            ticks > 10_000 || Instant::now() > deadline
        }),
    );
}

fn sql_result(db: &Connection, sql: &str, max_bytes: usize) -> Result<Value> {
    let mut statement = db.prepare(sql)?;
    if statement.expanded_sql().as_deref().map(str::trim) != Some(sql.trim()) {
        bail!("Supply one SQL statement without bind parameters or trailing comments");
    }
    let columns: Vec<_> = statement.column_names().into_iter().map(str::to_owned).collect();
    if columns.is_empty() {
        return Ok(json!({"changed":statement.execute([])?}));
    }
    let mut result = json!({"columns":columns,"rows":[],"truncated":false});
    let mut bytes = result.to_string().len();
    if bytes > max_bytes {
        bail!(
            "SQL column metadata exceeds max_bytes; increase it or select fewer columns with shorter aliases"
        );
    }
    let mut rows = statement.query([])?;
    let mut values = Vec::new();
    let mut truncated = false;
    while let Some(row) = rows.next()? {
        // Drain RETURNING rows even after the response fills so every write completes.
        if truncated || values.len() >= 100 {
            truncated = true;
            continue;
        }
        let mut cells = Vec::new();
        for column in 0..columns.len() {
            use rusqlite::types::ValueRef;
            let value = match row.get_ref(column)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Text(s) => {
                    let text = String::from_utf8_lossy(s);
                    if text.len() > 4096 {
                        json!({"text":&text[..text.floor_char_boundary(4096)],"truncated":true,"bytes":s.len()})
                    } else {
                        json!(text)
                    }
                }
                ValueRef::Blob(s) => json!({"blob_bytes":s.len()}),
            };
            cells.push(value);
        }
        let row_bytes = serde_json::to_vec(&cells)?.len() + usize::from(!values.is_empty());
        if bytes + row_bytes > max_bytes {
            truncated = true;
            continue;
        }
        bytes += row_bytes;
        values.push(cells);
    }
    result["rows"] = json!(values);
    result["truncated"] = json!(truncated);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_response_budget_includes_json_and_preserves_whole_rows() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let sql = "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<20)
            SELECT x,char(10)||char(34)||char(92)||'🦀' AS text FROM n";
        let full = sql_result(&db, sql, SQL_MAX_BYTES)?;
        let full_bytes = full.to_string().len();
        assert_eq!(sql_result(&db, sql, full_bytes)?, full);
        for budget in [64, 128, full_bytes - 1] {
            let result = sql_result(&db, sql, budget)?;
            assert!(result.to_string().len() <= budget);
            assert_eq!(result["truncated"], true);
            let rows = result["rows"].as_array().unwrap();
            assert_eq!(rows, &full["rows"].as_array().unwrap()[..rows.len()]);
        }
        assert!(sql_result(&db, sql, 1).is_err());
        Ok(())
    }

    #[test]
    fn sql_shortened_cells_report_original_bytes_and_keep_utf8_boundaries() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute("CREATE TABLE notes(body TEXT)", [])?;
        let body = format!("a{}", "🦀".repeat(1100));
        db.execute("INSERT INTO notes VALUES (?1)", [&body])?;
        let result = sql_result(&db, "SELECT body FROM notes", SQL_DEFAULT_BYTES)?;
        let cell = &result["rows"][0][0];
        let preview = cell["text"].as_str().unwrap();
        assert_eq!(cell["bytes"], body.len());
        assert_eq!(cell["truncated"], true);
        assert!(preview.len() <= 4096);
        assert!(body.starts_with(preview));
        assert!(!preview.contains('\u{fffd}'));
        assert_eq!(result["truncated"], false);
        Ok(())
    }

    #[test]
    fn memory_budget_covers_the_batch_without_interrupting_returning_writes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
        let result = memory.sql(
            &[
                "CREATE TABLE items(n INTEGER)".into(),
                "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<150)
                    INSERT INTO items SELECT x FROM n RETURNING n,printf('%0100d',n) AS preview"
                    .into(),
                "INSERT INTO items VALUES (151)".into(),
                "SELECT n FROM items WHERE n=151".into(),
            ],
            SQL_MIN_BYTES,
        )?;
        assert!(result.to_string().len() <= SQL_MIN_BYTES);
        assert_eq!(result.as_array().unwrap().len(), 4);
        assert_eq!(result[1]["truncated"], true);
        assert_eq!(result[2]["changed"], 1);
        assert_eq!(
            memory.sql(&["SELECT count(*) FROM items".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
            json!([[151]])
        );
        Ok(())
    }

    #[test]
    fn memory_rolls_back_when_batch_metadata_exceeds_the_budget() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
        let schema = format!("SELECT 1 AS \"{}\" WHERE 0", "x".repeat(600));
        let error = memory
            .sql(
                &[
                    "CREATE TABLE items(n INTEGER)".into(),
                    "INSERT INTO items VALUES (1)".into(),
                    schema.clone(),
                    schema,
                ],
                SQL_MIN_BYTES,
            )
            .unwrap_err();
        assert!(error.to_string().contains("metadata exceeds max_bytes"));
        assert_eq!(
            memory.sql(&["SELECT name FROM sqlite_schema".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
            json!([])
        );
        Ok(())
    }

    #[test]
    fn app_queries_only_expose_public_views_and_cannot_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("project", project.path().to_str().unwrap())?;
        let thread = store.create_thread(1, "task", "test")?;
        let mut message = Message::text("assistant", "public reply");
        message.native = Some(json!({"private_provider_state":"secret"}));
        store.append(thread, &message)?;
        store.0.execute(
            "INSERT INTO paired_devices(name,id,psk) VALUES ('private-device','private-id',zeroblob(32))",
            [],
        )?;
        store.set_api_key("TEST_API_KEY", " secret-key ")?;
        assert_eq!(store.api_keys()?["TEST_API_KEY"], "secret-key");
        store.set_api_key("TEST_API_KEY", "")?;
        assert!(store.api_keys()?.is_empty());
        store.set_api_key("TEST_API_KEY", "secret-key")?;
        assert_eq!(
            store.query(
                "SELECT t.title,p.name FROM app_threads t JOIN app_projects p ON t.project=p.id",
                SQL_DEFAULT_BYTES
            )?["rows"],
            json!([["task", "project"]])
        );
        assert_eq!(
            store.query("SELECT role,text FROM app_messages", SQL_DEFAULT_BYTES)?["rows"],
            json!([["assistant", "public reply"]])
        );
        assert_eq!(store.query("SELECT count(*) FROM app_schema", SQL_DEFAULT_BYTES)?["rows"], json!([[6]]));
        for sql in [
            "SELECT * FROM paired_devices",
            "SELECT * FROM api_keys",
            "SELECT * FROM messages",
            "SELECT * FROM sqlite_schema",
            "SELECT * FROM app_threads UNION ALL SELECT * FROM paired_devices",
            "WITH app_threads AS (SELECT * FROM paired_devices) SELECT * FROM app_threads",
            "SELECT * FROM pragma_table_info('paired_devices')",
            "SELECT load_extension('anything')",
            "PRAGMA writable_schema=ON",
            "ATTACH DATABASE ':memory:' AS other",
            "CREATE TEMP TABLE stolen(x)",
            "DELETE FROM threads",
            "UPDATE threads SET title='changed'",
            "DROP VIEW app_threads",
            "SELECT 1; DELETE FROM threads",
            "SELECT native FROM app_messages",
            "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n) SELECT sum(x) FROM n",
        ] {
            assert!(store.query(sql, SQL_DEFAULT_BYTES).is_err(), "Query should fail: {sql}");
        }
        assert_eq!(store.thread(thread)?.title, "task");
        Ok(())
    }

    #[test]
    fn legacy_thread_labels_are_hidden_without_changing_chat_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("project", dir.path().to_str().unwrap())?;
        let id = store.create_thread(1, "existing chat", "test")?;
        store.append(id, &Message::text("user", "keep this"))?;
        store.0.execute_batch(
            "ALTER TABLE threads ADD COLUMN labels TEXT NOT NULL DEFAULT '[]';
             DROP VIEW app_threads;
             CREATE VIEW app_threads AS
                 SELECT id,project,title,model,labels,state,cost AS cost_nanousd FROM threads;",
        )?;
        store.0.execute("UPDATE threads SET labels=?1 WHERE id=?2", params![r#"["legacy"]"#, id])?;
        // Simulate a file written before versioning existed: the next open must climb the ladder.
        store.0.execute("PRAGMA user_version=0", [])?;
        drop(store);

        let store = Store::open(dir.path())?;
        assert_eq!(store.view(id)?.messages[0].text, "keep this");
        assert_eq!(
            store.query("SELECT title FROM app_threads", SQL_DEFAULT_BYTES)?["rows"],
            json!([["existing chat"]])
        );
        assert!(store.query("SELECT labels FROM app_threads", SQL_DEFAULT_BYTES).is_err());
        assert!(serde_json::to_value(store.thread(id)?)?.get("labels").is_none());
        assert!(store.create_thread(1, "new chat", "test")? > id);
        Ok(())
    }

    #[test]
    fn old_schema_database_migrates_without_losing_data() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        // Seed exactly what a pre-ladder database looked like: no `effort` or
        // `worktree_path` columns, a retired `labels` column exposed by the view,
        // and `user_version` still 0.
        {
            let db = Connection::open(dir.path().join("app.sqlite"))?;
            db.execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE);
                 CREATE TABLE threads (
                     id INTEGER PRIMARY KEY, project INTEGER NOT NULL REFERENCES projects(id),
                     title TEXT NOT NULL, model TEXT NOT NULL,
                     state TEXT NOT NULL DEFAULT 'idle', cost INTEGER NOT NULL DEFAULT 0,
                     labels TEXT NOT NULL DEFAULT '[]');
                 CREATE TABLE messages (
                     id INTEGER PRIMARY KEY, thread INTEGER NOT NULL REFERENCES threads(id), body TEXT NOT NULL);
                 CREATE VIEW app_threads AS
                     SELECT id,project,title,model,labels,state,cost AS cost_nanousd FROM threads;",
            )?;
            db.execute("INSERT INTO projects VALUES (1,'legacy',?1)", [project.path().to_str().unwrap()])?;
            db.execute_batch(
                "INSERT INTO threads VALUES (7,1,'old chat','test','idle',42,'[\"retired\"]');",
            )?;
            // Inline the JSON body the way Store::append writes it.
            db.execute(
                "INSERT INTO messages(thread,body) VALUES (7,?1)",
                [serde_json::to_string(&Message::text("user", "survive the upgrade"))?],
            )?;
        }

        let store = Store::open(dir.path())?;
        let version: i64 = store.0.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        let thread = store.thread(7)?;
        assert_eq!(thread.title, "old chat");
        assert_eq!(thread.cost_nanousd, 42);
        assert_eq!(thread.effort, DEFAULT_EFFORT, "missing effort falls back to the default");
        assert_eq!(store.view(7)?.messages[0].text, "survive the upgrade");
        assert_eq!(store.thread_worktree_path(7)?, None);
        assert_eq!(
            store.query("SELECT title,worktree_path FROM app_threads", SQL_DEFAULT_BYTES)?["rows"],
            json!([["old chat", Value::Null]])
        );
        assert!(store.query("SELECT labels FROM app_threads", SQL_DEFAULT_BYTES).is_err());
        // The upgraded schema is fully writable and reopening is a no-op.
        let fresh = store.create_thread(1, "new chat", "test")?;
        store.set_thread_worktree_path(fresh, Some("/tmp/agent-worktrees/thread-x"))?;
        assert_eq!(store.thread_worktree_path(fresh)?.as_deref(), Some("/tmp/agent-worktrees/thread-x"));
        drop(store);
        let store = Store::open(dir.path())?;
        assert_eq!(store.threads()?.len(), 2);
        let version: i64 = store.0.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        assert_eq!(version, SCHEMA_VERSION);
        Ok(())
    }

    #[test]
    fn api_keys_are_stored_as_is_and_survive_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        {
            let store = Store::open(dir.path())?;
            store.set_api_key("EXAMPLE_API_KEY", "sk-plainGood")?;
            let raw: String =
                store
                    .0
                    .query_row("SELECT value FROM api_keys WHERE env='EXAMPLE_API_KEY'", [], |r| r.get(0))?;
            assert_eq!(raw, "sk-plainGood", "keys are stored unencrypted");
            assert!(
                store.0.query_row("SELECT count(*) FROM settings WHERE name='secrets_key'", [], |r| r
                    .get::<_, i64>(0))?
                    == 0,
                "no master key row is kept"
            );
        }
        assert!(!dir.path().join("secrets.key").exists());
        let store = Store::open(dir.path())?;
        assert_eq!(store.api_keys()?["EXAMPLE_API_KEY"], "sk-plainGood");
        Ok(())
    }

    #[test]
    fn values_sealed_by_the_encrypted_revision_are_unsealed_on_open() -> Result<()> {
        // Fixtures sealed with key [7u8; 32] under the deleted revision's format:
        // "sk-legacyGood" as text, and bytes 1..=32 as a device PSK.
        const SEALED_API_KEY: &str =
            "sealed:v1:QUdTMQABAgMEBQYHCAkKCwwNDg+GiXxGokHXZcY/XusNFJJc9zBBkUnI90C8Y0NawiEibA2pUosCDkQkJ/aweU0=";
        const SEALED_PSK_HEX: &str = "41475331101112131415161718191a1b1c1d1e1f5eec6f80f1b43d0da8db291dbf53b57270a2b90e6802d0902c0ed183a6abedb8b333f232547bb2c534e881150599e72d36fe2ceef23170fd6aa0dd52ff5727a1";
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("secrets.key"), [7u8; 32])?;
        {
            let db = Connection::open(dir.path().join("app.sqlite"))?;
            db.execute_batch("PRAGMA journal_mode=WAL;")?;
            migrate(&db)?;
            db.execute("INSERT INTO settings(name,value) VALUES ('secrets_key',?1)", ["07".repeat(32)])?;
            db.execute("INSERT INTO api_keys(env,value) VALUES ('LEGACY_API_KEY',?1)", [SEALED_API_KEY])?;
            let psk: Vec<u8> = (0..SEALED_PSK_HEX.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&SEALED_PSK_HEX[at..at + 2], 16).unwrap())
                .collect();
            db.execute(
                "INSERT INTO paired_devices(name,id,psk) VALUES ('legacy-device','legacy-id',?1)",
                [psk],
            )?;
        }
        let store = Store::open(dir.path())?;
        assert_eq!(store.api_keys()?["LEGACY_API_KEY"], "sk-legacyGood");
        let raw: String =
            store.0.query_row("SELECT value FROM api_keys WHERE env='LEGACY_API_KEY'", [], |r| r.get(0))?;
        assert_eq!(raw, "sk-legacyGood", "migrated values are rewritten as plaintext");
        let expected_psk: Vec<u8> = (1..=32u8).collect();
        assert_eq!(store.device_key("legacy-id")?.unwrap().as_slice(), expected_psk.as_slice());
        assert!(
            store.0.query_row("SELECT count(*) FROM settings WHERE name='secrets_key'", [], |r| r
                .get::<_, i64>(0))?
                == 0,
            "master key row removed after migration"
        );
        assert!(!dir.path().join("secrets.key").exists(), "legacy key file removed");
        Ok(())
    }

    #[test]
    fn attachments_survive_reopen_and_cascade_in_all_thread_deletion_paths() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("project", project.path().to_str().unwrap())?;
        let mut refs = Vec::new();
        for title in ["single", "bulk", "anchor"] {
            let thread = store.create_thread(1, title, "test")?;
            let mut message = Message::text("tool", "attached");
            let image = AttachmentImage { mime_type: "image/png".into(), bytes: vec![1, 2, 3] };
            store.append_attachment(thread, &mut message, image, "Preview".into())?;
            refs.push((thread, message.attachment.unwrap().id));
        }
        drop(store);
        let mut store = Store::open(dir.path())?;
        for &(thread, id) in &refs {
            let view = store.view(thread)?;
            assert_eq!(view.messages[0].attachment.as_ref().unwrap().id, id);
            assert_eq!(store.attachment(thread, id)?.bytes, [1, 2, 3]);
        }
        assert!(store.query("SELECT bytes FROM image_attachments", SQL_DEFAULT_BYTES).is_err());
        store.delete_thread(refs[0].0)?;
        assert!(store.attachment(refs[0].0, refs[0].1).is_err());
        store.delete_threads_below(refs[2].0)?;
        assert!(store.attachment(refs[1].0, refs[1].1).is_err());
        assert!(store.attachment(refs[2].0, refs[2].1).is_ok());
        store.delete_project(1)?;
        let rows: i64 = store.0.query_row("SELECT count(*) FROM image_attachments", [], |r| r.get(0))?;
        assert_eq!(rows, 0);
        Ok(())
    }

    #[test]
    fn deleting_a_project_removes_its_chats_but_not_its_folder_or_running_work() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (one, two) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let mut store = Store::open(dir.path())?;
        store.create_project("one", one.path().to_str().unwrap())?;
        store.create_project("two", two.path().to_str().unwrap())?;
        let (kept, removed) =
            (store.create_thread(1, "kept", "test")?, store.create_thread(2, "removed", "test")?);
        store.start(removed, "hello")?;
        assert!(store.delete_project(2).is_err(), "a running chat blocks deletion");
        store.finish(removed, None)?;
        store.delete_project(2)?;
        assert_eq!(store.projects()?.iter().map(|p| p.id).collect::<Vec<_>>(), [1]);
        assert_eq!(store.threads()?.iter().map(|t| t.id).collect::<Vec<_>>(), [kept]);
        assert!(two.path().is_dir());
        assert!(store.delete_project(2).is_err());
        Ok(())
    }

    #[test]
    fn deleting_a_thread_removes_only_its_history_and_inbox_references() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        store.create_project("project", project.path().to_str().unwrap())?;
        let removed = store.create_thread(1, "removed", "test")?;
        let kept = store.create_thread(1, "kept", "test")?;
        store.start(removed, "hello")?;
        store.send_thread_message(kept, removed, "inbound")?;
        store.deliver_inbox(removed)?;
        store.send_thread_message(removed, kept, "outbound")?;
        store.record_usage(removed, "test", &Usage { input: 12, ..Usage::default() }, &json!({}))?;
        assert!(store.delete_thread(removed).is_err(), "running threads cannot be deleted");
        assert_eq!(store.messages(removed)?.len(), 2);
        store.finish(removed, None)?;
        store.delete_thread(removed)?;
        assert!(store.delete_thread(removed).is_err());
        assert_eq!(store.threads()?.iter().map(|t| t.id).collect::<Vec<_>>(), [kept]);
        assert_eq!(store.projects()?.len(), 1);
        for view in ["app_messages", "app_usage", "app_inbox"] {
            assert_eq!(
                store.query(&format!("SELECT count(*) FROM {view}"), SQL_DEFAULT_BYTES)?["rows"],
                json!([[0]])
            );
        }
        Ok(())
    }

    #[test]
    fn deleting_below_keeps_the_anchor_newer_threads_and_other_projects() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let other_dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        store.create_project("one", dir.path().to_str().unwrap())?;
        store.create_project("two", other_dir.path().to_str().unwrap())?;
        let oldest = store.create_thread(1, "oldest", "test")?;
        let foreign = store.create_thread(2, "different project", "test")?;
        let older = store.create_thread(1, "older", "test")?;
        let anchor = store.create_thread(1, "anchor", "test")?;
        let newer = store.create_thread(1, "newer", "test")?;
        store.start(anchor, "Keep this conversation")?;
        store.start(older, "Working")?;
        store.send_thread_message(anchor, oldest, "inbound")?;
        store.deliver_inbox(oldest)?;
        store.send_thread_message(older, anchor, "outbound")?;
        // A surviving same-project sender's message stays; a cross-project one is rejected.
        assert!(store.send_thread_message(foreign, anchor, "keep this").is_err());
        store.send_thread_message(newer, anchor, "keep this")?;
        store.record_usage(older, "test", &Usage { input: 12, ..Usage::default() }, &json!({}))?;

        assert!(store.delete_threads_below(anchor).is_err(), "a running target blocks the whole batch");
        assert_eq!(store.threads()?.len(), 5);
        assert_eq!(store.messages(oldest)?.len(), 1);
        assert_eq!(store.messages(older)?.len(), 1);
        store.finish(older, None)?;
        store.delete_threads_below(anchor)?;
        assert_eq!(store.threads()?.iter().map(|t| t.id).collect::<Vec<_>>(), [newer, anchor, foreign]);
        assert_eq!(store.thread(anchor)?.state, "running");
        assert_eq!(store.messages(anchor)?[0].text, "Keep this conversation");
        assert_eq!(store.query("SELECT count(*) FROM app_usage", SQL_DEFAULT_BYTES)?["rows"], json!([[0]]));
        assert_eq!(
            store.query("SELECT text FROM app_inbox", SQL_DEFAULT_BYTES)?["rows"],
            json!([["keep this"]])
        );
        assert!(store.delete_threads_below(oldest).is_err(), "a missing anchor is rejected");
        store.delete_threads_below(anchor)?; // No targets is a harmless no-op.
        assert_eq!(store.threads()?.len(), 3);
        Ok(())
    }

    #[test]
    fn new_chats_are_named_after_their_first_message_only() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        store.create_project("project", project.path().to_str().unwrap())?;
        let chat = store.create_thread(1, "New chat", "test")?;
        let named = store.create_thread(1, "Named", "test")?;
        store.start(chat, "\n  Fix the parser  \nIt drops the last token.")?;
        store.start(named, "Something else")?;
        assert_eq!(store.thread(chat)?.title, "Fix the parser");
        assert_eq!(store.thread(named)?.title, "Named");
        store.finish(chat, None)?;
        store.start(chat, "A second message")?;
        assert_eq!(store.thread(chat)?.title, "Fix the parser");
        Ok(())
    }

    #[test]
    fn queued_messages_are_bounded_per_thread_and_deleted_with_their_thread() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut store = Store::open(dir.path())?;
        store.create_project("project", dir.path().to_str().unwrap())?;
        let first = store.create_thread(1, "first", "test")?;
        let second = store.create_thread(1, "second", "test")?;
        for i in 0..MAX_QUEUED_MESSAGES {
            store.enqueue(first, &format!("message {i}"))?;
        }
        assert!(store.enqueue(first, "one too many").is_err());
        store.enqueue(second, "another thread's message")?;
        let oldest = store.view(first)?.queued[0].id;
        store.remove_queued(first, oldest)?;
        store.enqueue(first, "fits now")?;
        assert_eq!(store.view(first)?.queued[0].text, "message 1");
        assert_eq!(store.view(first)?.queued.last().unwrap().text, "fits now");
        store.delete_thread(first)?;
        assert!(!store.has_queued(first)?);
        assert!(store.has_queued(second)?);
        store.delete_project(1)?;
        assert!(!store.has_queued(second)?);
        Ok(())
    }

    #[test]
    fn thread_inbox_survives_reopening_and_delivers_once_in_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("project", project.path().to_str().unwrap())?;
        let source = store.create_thread(1, "source", "test")?;
        let target = store.create_thread(1, "target", "test")?;
        let first = store.send_thread_message(source, target, "first")?;
        let second = store.send_thread_message(source, target, "second")?;
        assert!(store.send_thread_message(source, target, "").is_err());
        assert!(store.send_thread_message(source, source, "self").is_err());
        assert!(store.send_thread_message(source, 999, "missing").is_err());
        assert!(store.send_thread_message(999, target, "missing sender").is_err());
        // Cross-project delivery is rejected even though both threads exist.
        store.create_project("other", dir.path().to_str().unwrap())?;
        let outsider = store.create_thread(2, "outsider", "test")?;
        assert!(store.send_thread_message(outsider, target, "cross-project").is_err());
        assert!(store.send_thread_message(source, outsider, "cross-project").is_err());
        assert_eq!(store.thread(target)?.state, "idle");
        assert_eq!(store.view(target)?.messages.len(), 2);
        assert!(store.messages(target)?.is_empty());
        assert_eq!(
            store.query(
                "SELECT id FROM app_inbox WHERE delivered_message IS NULL ORDER BY id",
                SQL_DEFAULT_BYTES
            )?["rows"],
            json!([[first], [second]])
        );
        drop(store);
        let mut store = Store::open(dir.path())?;
        let delivered = store.deliver_inbox(target)?;
        assert_eq!(delivered.len(), 2);
        assert_eq!(delivered[0].role, "thread");
        assert!(delivered[0].text.contains(&format!("from thread {source}")));
        assert!(delivered[0].text.ends_with("first"));
        assert!(delivered[1].text.ends_with("second"));
        assert!(store.deliver_inbox(target)?.is_empty());
        assert_eq!(store.view(target)?.messages.len(), 2);
        assert_eq!(
            store
                .query("SELECT count(*) FROM app_inbox WHERE delivered_message IS NULL", SQL_DEFAULT_BYTES)?
                ["rows"],
            json!([[0]])
        );
        Ok(())
    }

    #[test]
    fn memory_starts_empty_and_agent_can_reorganize_it_atomically() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
        assert_eq!(
            memory.sql(&["SELECT name FROM sqlite_schema".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
            json!([])
        );
        memory.sql(
            &["CREATE TABLE notes(body TEXT)".into(), "INSERT INTO notes VALUES ('hello')".into()],
            SQL_DEFAULT_BYTES,
        )?;
        assert!(memory
            .sql(
                &["ALTER TABLE notes RENAME TO facts".into(), "SELECT * FROM missing".into()],
                SQL_DEFAULT_BYTES
            )
            .is_err());
        assert_eq!(
            memory.sql(&["SELECT body FROM notes".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
            json!([["hello"]])
        );
        memory.sql(
            &["ALTER TABLE notes RENAME TO facts".into(), "ALTER TABLE facts ADD COLUMN source TEXT".into()],
            SQL_DEFAULT_BYTES,
        )?;
        assert!(memory.sql(&["ATTACH DATABASE ':memory:' AS other".into()], SQL_DEFAULT_BYTES).is_err());
        assert!(memory.sql(&["PRAGMA writable_schema=ON".into()], SQL_DEFAULT_BYTES).is_err());
        assert!(memory.sql(&["SELECT load_extension('anything')".into()], SQL_DEFAULT_BYTES).is_err());
        assert!(memory.sql(&["SELECT 1; DROP TABLE facts".into()], SQL_DEFAULT_BYTES).is_err());
        assert!(memory
            .sql(
                &["WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n) SELECT sum(x) FROM n"
                    .into()],
                SQL_DEFAULT_BYTES
            )
            .is_err());
        drop(memory);
        assert_eq!(
            SqliteMemory::open(&dir.path().join("memory.sqlite"))?
                .sql(&["SELECT body FROM facts".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
            json!([["hello"]])
        );
        Ok(())
    }
}
