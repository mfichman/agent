use super::{sql::sql_result, *};
use serde_json::json;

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
    let mut message = Message::text(Role::Assistant, "public reply");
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
fn api_keys_are_stored_as_is_and_survive_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    {
        let store = Store::open(dir.path())?;
        store.set_api_key("EXAMPLE_API_KEY", "sk-plainGood")?;
        let raw: String =
            store.0.query_row("SELECT value FROM api_keys WHERE env='EXAMPLE_API_KEY'", [], |r| r.get(0))?;
        assert_eq!(raw, "sk-plainGood", "keys are stored unencrypted");
    }
    let store = Store::open(dir.path())?;
    assert_eq!(store.api_keys()?["EXAMPLE_API_KEY"], "sk-plainGood");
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
        let mut message = Message::text(Role::Tool, "attached");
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
    assert_eq!(store.thread(anchor)?.state, ThreadState::Running);
    assert_eq!(store.messages(anchor)?[0].text, "Keep this conversation");
    assert_eq!(store.query("SELECT count(*) FROM app_usage", SQL_DEFAULT_BYTES)?["rows"], json!([[0]]));
    assert_eq!(store.query("SELECT text FROM app_inbox", SQL_DEFAULT_BYTES)?["rows"], json!([["keep this"]]));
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
fn prepare_resume_repairs_an_interrupted_turn_without_stopping_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    store.create_project("project", dir.path().to_str().unwrap())?;
    let id = store.create_thread(1, "task", "test")?;
    store.start(id, "work")?;
    let mut message = Message::text(Role::Assistant, "");
    message.calls = vec![
        ToolCall { id: "done".into(), name: "read_file".into(), arguments: json!({}) },
        ToolCall { id: "pending".into(), name: "run".into(), arguments: json!({}) },
    ];
    store.append(id, &message)?;
    let mut reply = Message::text(Role::Tool, "file content");
    reply.call_id = Some("done".into());
    store.append(id, &reply)?;

    store.prepare_resume(id)?;
    assert_eq!(store.thread(id)?.state, ThreadState::Running);
    let messages = store.messages(id)?;
    assert_eq!(messages.len(), 5);
    assert_eq!(messages[3].call_id.as_deref(), Some("pending"));
    assert!(messages[3].text.starts_with("Execution interrupted;"));
    assert_eq!(messages[4].role, Role::Notice);
    assert!(messages[4].text.contains("Resuming it"));

    // Repairing again adds no second interrupted reply for the same call.
    store.prepare_resume(id)?;
    let messages = store.messages(id)?;
    assert_eq!(messages.iter().filter(|m| m.call_id.as_deref() == Some("pending")).count(), 1);

    store.finish(id, None)?;
    assert!(store.prepare_resume(id).is_err(), "only a still-running turn can be prepared for resume");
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
    assert_eq!(store.thread(target)?.state, ThreadState::Idle);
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
    assert_eq!(delivered[0].role, Role::Thread);
    assert!(delivered[0].text.contains(&format!("from thread {source}")));
    assert!(delivered[0].text.ends_with("first"));
    assert!(delivered[1].text.ends_with("second"));
    assert!(store.deliver_inbox(target)?.is_empty());
    assert_eq!(store.view(target)?.messages.len(), 2);
    assert_eq!(
        store.query("SELECT count(*) FROM app_inbox WHERE delivered_message IS NULL", SQL_DEFAULT_BYTES)?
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
        .sql(&["ALTER TABLE notes RENAME TO facts".into(), "SELECT * FROM missing".into()], SQL_DEFAULT_BYTES)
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
            &["WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM n) SELECT sum(x) FROM n".into()],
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

#[test]
fn only_the_exact_key_matches() -> Result<()> {
    let identity = crate::wire::Identity::generate("wss://agent.example/rpc")?;
    let key = identity.key_bytes();
    assert!(key_matches(&key, &identity.key));
    let other = crate::wire::Identity::generate("wss://agent.example/rpc")?;
    assert!(!key_matches(&key, &other.key));
    assert!(!key_matches(&key, &identity.key[1..]));
    assert!(!key_matches(&key, ""));
    Ok(())
}
#[test]
fn approved_commands_match_after_normalization_and_survive_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let command = |directory: &str, program: &str, args: &[&str], timeout_secs: u64| RunCommand {
        directory: directory.into(),
        program: program.into(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        timeout_secs,
    };
    let approved =
        command("  /work/project ", " powershell ", &["-Command", "  Set-Content   'first'  ok "], 60);
    {
        let store = Store::open(dir.path())?;
        assert!(!store.is_command_approved(&approved)?);
        store.record_command_approval(&approved)?;
        store.record_command_approval(&approved)?;
        // Exact after trim/collapse; timeout is not part of command identity.
        assert!(store.is_command_approved(&command(
            "/work/project",
            "powershell",
            &["-Command", "Set-Content 'first' ok"],
            300
        ))?);
        // Differing only inside single quotes.
        assert!(store.is_command_approved(&command(
            "/work/project",
            "powershell",
            &["-Command", "Set-Content 'second' ok"],
            5
        ))?);
        // Differing only inside double quotes.
        let double_quoted = command("/work/project", "sh", &["-c", "printf \"hi there\" > out"], 5);
        store.record_command_approval(&double_quoted)?;
        assert!(store.is_command_approved(&command(
            "/work/project",
            "sh",
            &["-c", "printf \"bye\" > out"],
            5
        ))?);
        // Differences outside quotes, in program/directory, extra args, or quote marks do not match.
        for different in [
            command("/work/project", "powershell", &["-Command", "Set-Content 'first' nope"], 5),
            command("/work/project", "pwsh", &["-Command", "Set-Content 'first' ok"], 5),
            command("/work/other", "powershell", &["-Command", "Set-Content 'first' ok"], 5),
            command("/work/project", "powershell", &["-Command", "Set-Content 'first' ok", "--extra"], 5),
            command("/work/project", "powershell", &["-Command", "Set-Content \"first\" ok"], 5),
        ] {
            assert!(!store.is_command_approved(&different)?, "{} {:?}", different.program, different.args);
        }
        // Learned commands are daemon-internal: no app_sql view exposes them.
        assert!(store.query("SELECT * FROM approved_commands", SQL_DEFAULT_BYTES).is_err());
    }
    let store = Store::open(dir.path())?;
    assert!(store.is_command_approved(&approved)?);
    Ok(())
}
