use super::*;
use crate::{
    connected_clients::ConnectedClients,
    model::Rates,
    protocol::{
        Capability, ClientInfo, ClientReply, ClientRequest, ClientResponse, Effort, Role, ServerEvent,
        ThreadState, ToolCall, Usage,
    },
    store::{SqliteMemory, SQL_DEFAULT_BYTES},
};
use serde_json::json;
use std::sync::{Arc, Mutex};

struct Script(Mutex<usize>);

/// A second connection to the same tempdir database, as the daemon's shared store.
fn shared_store(dir: &Path) -> Result<Mutex<Store>> {
    Ok(Mutex::new(Store::open(dir)?))
}

fn test_model() -> Model {
    Model {
        name: "fake".into(),
        label: String::new(),
        provider: "openai".into(),
        model: "fake".into(),
        rates: Some(Rates { input: 1, cached: 1, written: 1, output: 1 }),
        long_context: None,
        max_output_tokens: None,
        context_tokens: None,
        endpoint: None,
    }
}
impl ModelProvider for Script {
    fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        assert!(system.contains("EMPTY SQLite"));
        let mut step = self.0.lock().unwrap();
        let mut message = Message::text(Role::Assistant, "");
        match *step {
            0 => {
                message.calls = vec![
                    ToolCall {
                        id: "m".into(),
                        name: "memory_sql".into(),
                        arguments: json!({"statements":["CREATE TABLE facts(body TEXT)","INSERT INTO facts VALUES ('use Rust')"]}),
                    },
                    ToolCall {
                        id: "f".into(),
                        name: "edit_file".into(),
                        arguments: json!({"path":"answer.txt","old":"","new":"42"}),
                    },
                ]
            }
            1 => {
                assert!(messages.iter().any(|m| m.call_id.as_deref() == Some("m")));
                message.calls = vec![ToolCall {
                    id: "v".into(),
                    name: "read_file".into(),
                    arguments: json!({"path":"answer.txt"}),
                }];
            }
            _ => {
                assert!(messages.last().unwrap().text.contains("42"));
                message.text = "Created and verified answer.txt".into();
            }
        }
        *step += 1;
        Ok(Completion {
            message,
            usage: Usage { input: 100, output: 10, cost_nanousd: 500_000, ..Usage::default() },
            truncated: false,
        })
    }
}

#[test]
fn run_edits_files_organizes_memory_and_accounts_for_each_model_call() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    store.create_project("test", project.path().to_str().unwrap())?;
    let id = store.create_thread(1, "task", "fake")?;
    store.start(id, "Create answer.txt")?;
    let model = test_model();
    let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
    run(
        id,
        &model,
        &Script(Mutex::new(0)),
        &RunLimits { steps: 4, budget_nanousd: 10_000_000 },
        RunContext {
            cancelled: &CancelToken::new(),
            memory: &mut memory,
            clients: &Arc::new(crate::connected_clients::ConnectedClients::default()),
            spawn_thread: None,
            store: &shared_store(dir.path())?,
        },
    )?;
    store.finish(id, None)?;
    let view = store.view(id)?;
    assert_eq!(view.usage.input, 300);
    assert_eq!(view.usage.cost_nanousd, 1_500_000);
    assert_eq!(view.thread.cost_nanousd, 1_500_000);
    assert_eq!(view.thread.state, ThreadState::Idle);
    assert_eq!(std::fs::read_to_string(project.path().join("answer.txt"))?, "42");
    let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
    assert_eq!(
        memory.sql(&["SELECT body FROM facts".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
        json!([["use Rust"]])
    );
    assert!(store.query("SELECT * FROM facts", SQL_DEFAULT_BYTES).is_err());
    let next = store.create_thread(1, "another task", "fake")?;
    assert!(store.messages(next)?.is_empty());
    Ok(())
}

#[test]
fn run_review_executes_only_safe_or_approved_commands() -> Result<()> {
    struct RunScript;

    impl ModelProvider for RunScript {
        fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion> {
            let mut message = Message::text(Role::Assistant, "Finished");
            if messages.len() == 1 {
                message.text = "This text must stay out of the review".into();
                for name in ["automatic", "approved", "denied", "guarded"] {
                    let (program, args) = if cfg!(windows) {
                        (
                            "powershell",
                            vec![
                                "-NoProfile".into(),
                                "-Command".into(),
                                if name == "guarded" {
                                    "Set-Content guarded ok".to_string()
                                } else {
                                    format!("${name} = 7; ${name}")
                                },
                            ],
                        )
                    } else {
                        (
                            "sh",
                            vec![
                                "-c".into(),
                                if name == "guarded" {
                                    "printf ok > guarded".to_string()
                                } else {
                                    format!("{name}=7; printf %s ${name}")
                                },
                            ],
                        )
                    };
                    message.calls.push(ToolCall {
                        id: name.into(),
                        name: "run".into(),
                        arguments: json!({"program": program, "args": args, "timeout_secs": 5}),
                    });
                }
            } else {
                assert!(system.contains("You are a coding agent"));
                assert!(messages.iter().any(|m| m.text.contains("User denied the command")));
            }
            Ok(Completion { message, usage: Usage::default(), truncated: false })
        }

        fn review(&self, system: &str, messages: &[Message]) -> Result<Completion> {
            assert!(system.contains("SAFE or ASK"));
            assert_eq!(messages.len(), 1);
            let input: serde_json::Value = serde_json::from_str(&messages[0].text)?;
            assert_eq!(input["user_request"], "Write test markers.");
            assert_eq!(input["command"]["timeout_secs"], 5);
            let args = input["command"]["args"].to_string();
            let verdict = if args.contains("automatic") {
                "SAFE"
            } else if args.contains("approved") {
                "ASK"
            } else if args.contains("guarded") {
                // Would auto-approve, but the classifier must preempt the review
                // and prompt for this destructive write instead.
                "SAFE"
            } else {
                bail!("Review unavailable");
            };
            Ok(Completion {
                message: Message::text(Role::Assistant, verdict),
                usage: Usage { input: 1, ..Usage::default() },
                truncated: false,
            })
        }
    }

    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    store.create_project("review test", project.path().to_str().unwrap())?;
    let thread = store.create_thread(1, "test", "fake")?;
    store.start(thread, "Write test markers.")?;
    let store = Mutex::new(store);
    let clients = Arc::new(ConnectedClients::default());
    let approver = ClientInfo {
        id: "workbench".into(),
        name: "Workbench".into(),
        platform: "test".into(),
        capabilities: vec![Capability::ApproveRun],
    };
    let (pushed_tx, pushed) = std::sync::mpsc::sync_channel(16);
    clients.subscribe(approver.clone(), pushed_tx)?;
    std::thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| {
            run(
                thread,
                &test_model(),
                &RunScript,
                &RunLimits { steps: 2, budget_nanousd: u64::MAX },
                RunContext {
                    cancelled: &CancelToken::new(),
                    memory: &mut SqliteMemory::open(&dir.path().join("memory.sqlite"))?,
                    clients: &clients,
                    spawn_thread: None,
                    store: &store,
                },
            )
        });
        for (name, approved) in [("approved", true), ("denied", false), ("guarded", true)] {
            let query = loop {
                let event = pushed.recv_timeout(Duration::from_secs(10)).expect("Missing approval");
                if let ServerEvent::Query(query) = event {
                    if matches!(&query.request, ClientRequest::ApproveRun { command, .. }
                            if command.args.last().is_some_and(|arg| arg.contains(name)))
                    {
                        break query;
                    }
                }
            };
            // "automatic" already ran without a prompt: its review said SAFE.
            assert!(!project.path().join("denied").exists());
            let reply = ClientReply { id: query.id, response: ClientResponse::RunApproval { approved } };
            assert!(clients.reply("other", reply.clone()).is_err());
            assert!(!worker.is_finished());
            clients.reply("workbench", reply)?;
        }
        worker.join().unwrap()
    })?;
    assert!(project.path().join("guarded").is_file());
    assert!(!project.path().join("denied").exists());
    // Only the automatic (SAFE) and approved (ASK) reviews were billed; the
    // denied review failed and the guarded write never reached the review.
    assert_eq!(lock(&store).view(thread)?.usage.input, 2);
    Ok(())
}

#[test]
fn rate_limited_and_transient_errors_are_retried_within_budget_and_cancellation() -> Result<()> {
    use std::time::Duration;

    fn classified(status: u16, retry_after: Duration) -> ProviderError {
        ProviderError { status, message: "slow down".into(), retry_after: Some(retry_after) }
    }

    /// Fails the first `failures` calls with `error`, then acts like `Script`.
    struct Flaky {
        failures: Mutex<usize>,
        error: ProviderError,
        script: Script,
        on_fail: Option<fn()>,
    }
    impl ModelProvider for Flaky {
        fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion> {
            {
                let mut failures = self.failures.lock().unwrap();
                if *failures > 0 {
                    *failures -= 1;
                    if let Some(on_fail) = self.on_fail {
                        on_fail();
                    }
                    return Err(self.error.clone().into());
                }
            }
            self.script.complete(system, messages)
        }
    }

    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    store.create_project("test", project.path().to_str().unwrap())?;
    let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
    let mut run_with = |provider: &dyn ModelProvider, cancelled: &CancelToken| -> Result<()> {
        let id = store.create_thread(1, "task", "fake")?;
        store.start(id, "Create answer.txt")?;
        run(
            id,
            &test_model(),
            provider,
            &RunLimits { steps: 4, budget_nanousd: 10_000_000 },
            RunContext {
                cancelled,
                memory: &mut memory,
                clients: &Arc::new(crate::connected_clients::ConnectedClients::default()),
                spawn_thread: None,
                store: &shared_store(dir.path())?,
            },
        )
    };

    // Two rate-limit failures (zero suggested delay), then success.
    let flaky = Flaky {
        failures: Mutex::new(2),
        error: classified(429, Duration::ZERO),
        script: Script(Mutex::new(0)),
        on_fail: None,
    };
    run_with(&flaky, &CancelToken::new())?;
    assert_eq!(*flaky.script.0.lock().unwrap(), 3);

    // A provider that stays down fails after three tries.
    let down = Flaky {
        failures: Mutex::new(usize::MAX),
        error: classified(503, Duration::ZERO),
        script: Script(Mutex::new(0)),
        on_fail: None,
    };
    let error = format!("{:#}", run_with(&down, &CancelToken::new()).unwrap_err());
    assert!(error.contains("slow down"), "{error}");
    assert_eq!(*down.script.0.lock().unwrap(), 0);

    // Cancellation during the backoff wait aborts instead of retrying,
    // even with a 30s server-suggested delay.
    static CANCELLED: std::sync::LazyLock<crate::CancelToken> =
        std::sync::LazyLock::new(crate::CancelToken::new);
    let cancelling = Flaky {
        failures: Mutex::new(usize::MAX),
        error: classified(429, Duration::from_secs(30)),
        script: Script(Mutex::new(0)),
        on_fail: Some(|| CANCELLED.cancel()),
    };
    let error = format!("{:#}", run_with(&cancelling, &CANCELLED).unwrap_err());
    assert!(error.contains("Run cancelled"), "{error}");
    Ok(())
}

#[test]
fn out_of_credits_errors_are_not_retried() {
    let error =
        ProviderError { status: 400, message: "Your credit balance is too low".into(), retry_after: None };
    assert!(!error.is_retryable());
    let error = ProviderError { status: 429, message: "Insufficient quota".into(), retry_after: None };
    assert!(!error.is_retryable());
}

#[test]
fn running_threads_receive_inbox_messages_at_the_next_model_call() -> Result<()> {
    struct DuringCall {
        store: Store,
        script: Script,
        sender: i64,
        recipient: i64,
    }
    impl ModelProvider for DuringCall {
        fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion> {
            match *self.script.0.lock().unwrap() {
                0 => {
                    self.store.send_thread_message(self.sender, self.recipient, "mid-run message")?;
                }
                1 => assert!(messages
                    .iter()
                    .any(|m| m.role == Role::Thread && m.text.ends_with("mid-run message"))),
                _ => {}
            }
            self.script.complete(system, messages)
        }
    }
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    store.create_project("project", project.path().to_str().unwrap())?;
    let sender = store.create_thread(1, "sender", "fake")?;
    let recipient = store.create_thread(1, "recipient", "fake")?;
    store.set_effort(recipient, Effort::Low)?;
    store.start(recipient, "work")?;
    let provider =
        DuringCall { store: Store::open(dir.path())?, script: Script(Mutex::new(0)), sender, recipient };
    let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
    run(
        recipient,
        &test_model(),
        &provider,
        &RunLimits { steps: 4, budget_nanousd: 10_000_000 },
        RunContext {
            cancelled: &CancelToken::new(),
            memory: &mut memory,
            clients: &Arc::new(crate::connected_clients::ConnectedClients::default()),
            spawn_thread: None,
            store: &shared_store(dir.path())?,
        },
    )?;
    assert_eq!(store.messages(recipient)?.iter().filter(|m| m.role == Role::Thread).count(), 1);
    assert!(store.deliver_inbox(recipient)?.is_empty());
    Ok(())
}

#[test]
fn interrupted_tool_batches_are_repaired_for_the_next_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let mut store = Store::open(dir.path())?;
    store.create_project("test", project.path().to_str().unwrap())?;
    let id = store.create_thread(1, "task", "fake")?;
    store.start(id, "work")?;
    let mut message = Message::text(Role::Assistant, "");
    message.calls = vec![ToolCall { id: "pending".into(), name: "run".into(), arguments: json!({}) }];
    store.append(id, &message)?;
    store.finish(id, Some("Stopped"))?;
    let messages = store.messages(id)?;
    assert_eq!(messages[2].call_id.as_deref(), Some("pending"));
    store.start(id, "Continue")?;
    assert_eq!(store.thread(id)?.state, ThreadState::Running);
    assert!(store.start(id, "Duplicate").is_err());
    Ok(())
}
