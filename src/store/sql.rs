//! The agent's own SQL: read-only `app_sql` snapshots of the app's public views, its memory
//! database, and the time and size bounds every result fits within.
use super::Store;
use anyhow::{bail, Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// The agent's persistent memory, which it organizes with its own SQL.
pub trait MemoryStore {
    /// Runs a batch of statements in one transaction.
    fn sql(&mut self, statements: &[String], max_bytes: usize) -> Result<Value>;
}

/// What the agent may read and do in the app's own state.
pub trait AppState {
    /// One read-only query over the public `app_` views.
    fn query(&self, sql: &str, max_bytes: usize) -> Result<Value>;
    /// Queues a message for another thread in the same project and returns its message ID.
    fn send_thread_message(&self, sender: i64, recipient: i64, text: &str) -> Result<i64>;
}

impl AppState for Mutex<Store> {
    fn query(&self, sql: &str, max_bytes: usize) -> Result<Value> {
        crate::lock(self).query(sql, max_bytes)
    }

    fn send_thread_message(&self, sender: i64, recipient: i64, text: &str) -> Result<i64> {
        crate::lock(self).send_thread_message(sender, recipient, text)
    }
}

impl Store {
    /// Runs the agent's read-only `app_sql` query against a snapshot of the public views.
    pub fn query(&self, sql: &str, max_bytes: usize) -> Result<Value> {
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

pub(super) fn sql_result(db: &Connection, sql: &str, max_bytes: usize) -> Result<Value> {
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
