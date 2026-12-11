//! Opens the real desktop window against an in-process fake `Agent`, so the UI can be tried
//! without a daemon, keys or model calls: `cargo run --example ui_preview`.
//! Pass `running` to show a run in progress, `unread` for a background completion, or
//! `question` or `approval` to show a pending client request.
use ::agent::{protocol::*, session::Agent, ui};
use anyhow::Result;
use serde_json::json;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

fn info(name: &str, label: &str) -> ModelInfo {
    ModelInfo { name: name.into(), label: label.into() }
}

fn provider(name: &str, key_env: &str, source: ProviderSource) -> ProviderStatus {
    ProviderStatus { name: name.into(), key_env: key_env.into(), source }
}

struct Fake {
    overview: Overview,
    messages: HashMap<i64, Vec<Message>>,
    queued: HashMap<i64, Vec<QueuedMessage>>,
    next_queued_id: i64,
    finish_at: Option<Instant>,
}

impl Fake {
    fn new(mode: &str) -> Self {
        let running = mode == "running";
        let unread = mode == "unread";
        let thread = |id, title: &str, state: ThreadState| Thread {
            id,
            project: if id < 5 { 1 } else { 2 },
            title: title.into(),
            model: "anthropic/claude-opus-5-5".into(),
            effort: if id == 1 { Effort::Max } else { Effort::default() },
            state,
            ..Thread::default()
        };
        let mut inspect = Message::text(
            Role::Assistant,
            "I'll inspect the database, then give it the smallest useful structure.",
        );
        inspect.thinking = "The user wants memory to start empty. First check what the database holds now, then propose the smallest schema and let the agent extend it."
            .into();
        inspect.calls.push(ToolCall {
            id: "schema".into(),
            name: "memory_sql".into(),
            arguments: json!({"statements": ["SELECT name, sql FROM sqlite_schema"]}),
        });
        let mut result = Message::text(Role::Tool, "{\"rows\": []}");
        result.call_id = Some("schema".into());
        let mut messages = vec![
            Message::text(Role::User, "Start memory as an empty SQLite database. Let the agent decide how to organize it, including its own tables and indexes."),
            inspect,
            result,
            Message::text(Role::Assistant, "The database starts with **no tables**. I can create and change its schema with `memory_sql`:\n\n```sql\nCREATE TABLE notes(topic TEXT PRIMARY KEY, body TEXT);\n```\n\n- Memory is shared by every thread in every project.\n- Conversation history and usage stay in the separate application database."),
            Message::text(Role::User, "Now add a model selector for each thread."),
        ];
        if running {
            let mut working = Message::text(Role::Assistant, "");
            working.calls.push(ToolCall {
                id: "search".into(),
                name: "search".into(),
                arguments: json!({"pattern": "fn choose_model", "path": "src"}),
            });
            messages.push(working);
        }
        Self {
            overview: Overview {
                app_version: ::agent::APP_VERSION.into(),
                commit_sha: ::agent::COMMIT_SHA.into(),
                models: vec![
                    info("anthropic/claude-opus-5-5", "Anthropic / Claude Opus 5.5"),
                    info("anthropic/claude-sonnet-5-5", "Anthropic / Claude Sonnet 5.5"),
                ],
                providers: vec![
                    provider("OpenAI", "OPENAI_API_KEY", ProviderSource::None),
                    provider("Anthropic", "ANTHROPIC_API_KEY", ProviderSource::Saved),
                    provider("Google", "GEMINI_API_KEY", ProviderSource::None),
                ],
                projects: vec![
                    Project { id: 1, name: "agent".into(), path: "D:/Code/agent".into() },
                    Project { id: 2, name: "website".into(), path: "D:/Code/Website".into() },
                ],
                threads: vec![
                    thread(
                        1,
                        "Agent-owned memory",
                        if running { ThreadState::Running } else { ThreadState::Idle },
                    ),
                    thread(
                        2,
                        "Automatic model discovery",
                        if unread { ThreadState::Running } else { ThreadState::Idle },
                    ),
                    thread(3, "Native iOS client", ThreadState::Idle),
                    thread(4, "Why does the TLS handshake fail on Linux?", ThreadState::Idle),
                    thread(5, "Move the blog to static pages", ThreadState::Idle),
                    thread(6, "Fix the broken RSS feed", ThreadState::Idle),
                ],
            },
            messages: HashMap::from([(1, messages)]),
            queued: HashMap::new(),
            next_queued_id: 1,
            finish_at: unread.then(|| Instant::now() + Duration::from_millis(1400)),
        }
    }

    fn view(&self, id: i64) -> Response {
        let Some(thread) = self.overview.threads.iter().find(|t| t.id == id).cloned() else {
            return Response::Error("Chat not found".into());
        };
        let messages = self.messages.get(&id).cloned().unwrap_or_default();
        let usage = if id == 1 {
            Usage { input: 2_140, output: 80, cost_nanousd: 1_200_000, ..Usage::default() }
        } else {
            Usage::default()
        };
        let queued = self.queued.get(&id).cloned().unwrap_or_default();
        Response::Thread(ThreadView { thread, messages, usage, queued })
    }
}

impl Agent for Fake {
    fn call(&mut self, request: &Request) -> Result<Response> {
        if self.finish_at.is_some_and(|at| Instant::now() >= at) {
            self.finish_at = None;
            if let Some(thread) = self.overview.threads.iter_mut().find(|t| t.id == 2) {
                thread.state = ThreadState::Idle;
                self.messages.insert(2, vec![Message::text(Role::Assistant, "Model discovery is done.")]);
            }
        }
        Ok(match request {
            Request::List => Response::Overview(self.overview.clone()),
            Request::Open { thread } => self.view(*thread),
            Request::CreateProject { name, path } => {
                let id = self.overview.projects.iter().map(|p| p.id).max().unwrap_or(0) + 1;
                self.overview.projects.push(Project { id, name: name.clone(), path: path.clone() });
                self.overview.projects.sort_by(|a, b| a.name.cmp(&b.name));
                Response::Ok
            }
            Request::DeleteProject { project } => {
                if self
                    .overview
                    .threads
                    .iter()
                    .any(|t| t.project == *project && t.state == ThreadState::Running)
                {
                    return Ok(Response::Error("Stop the running chat before deleting this project".into()));
                }
                self.overview.projects.retain(|p| p.id != *project);
                self.overview.threads.retain(|t| {
                    if t.project == *project {
                        self.messages.remove(&t.id);
                        self.queued.remove(&t.id);
                        false
                    } else {
                        true
                    }
                });
                Response::Ok
            }
            Request::CreateThread { project, title, model } => {
                let id = self.overview.threads.iter().map(|t| t.id).max().unwrap_or(0) + 1;
                self.overview.threads.insert(
                    0,
                    Thread {
                        id,
                        project: *project,
                        title: title.clone(),
                        model: model.clone(),
                        effort: Effort::default(),
                        state: ThreadState::Idle,
                        ..Thread::default()
                    },
                );
                self.view(id)
            }
            Request::DeleteThread { thread } => {
                if self.overview.threads.iter().any(|t| t.id == *thread && t.state == ThreadState::Running) {
                    return Ok(Response::Error("Stop the thread before deleting it".into()));
                }
                self.overview.threads.retain(|t| t.id != *thread);
                self.messages.remove(thread);
                self.queued.remove(thread);
                Response::Ok
            }
            Request::DeleteThreadsBelow { thread } => {
                let Some((_, below)) = self.overview.threads_below(*thread) else {
                    return Ok(Response::Error("Thread not found".into()));
                };
                let mut ids = std::collections::HashSet::new();
                for thread in below {
                    if thread.state == ThreadState::Running {
                        return Ok(Response::Error(
                            "Stop the running threads below before deleting them".into(),
                        ));
                    }
                    ids.insert(thread.id);
                }
                self.overview.threads.retain(|t| !ids.contains(&t.id));
                self.messages.retain(|id, _| !ids.contains(id));
                self.queued.retain(|id, _| !ids.contains(id));
                Response::Ok
            }
            Request::PollClient { .. } => Response::ClientQueries(Vec::new()),
            Request::ListDirectory { path } => {
                let (path, folders): (&str, &[&str]) = match path.as_str() {
                    "" | r"D:\Code\" => (
                        r"D:\Code\",
                        &[
                            "agent",
                            "blog",
                            "game-engine-c",
                            "game-engine-rust",
                            "minigl",
                            "voxel-renderer",
                            "Website",
                        ],
                    ),
                    _ => (path.as_str(), &["docs", "src", "tests"]),
                };
                Response::Directory(Directory {
                    path: path.into(),
                    separator: "\\".into(),
                    folders: folders.iter().map(|f| f.to_string()).collect(),
                })
            }
            Request::SetEffort { thread, effort } => {
                if let Some(t) = self.overview.threads.iter_mut().find(|t| t.id == *thread) {
                    t.effort = *effort;
                }
                self.view(*thread)
            }
            Request::SetKey { key_env, key } => {
                for provider in &mut self.overview.providers {
                    if provider.key_env == *key_env {
                        provider.source =
                            if key.is_empty() { ProviderSource::None } else { ProviderSource::Saved };
                    }
                }
                Response::Ok
            }
            Request::Send { thread, text } => {
                let queued = self.queued.entry(*thread).or_default();
                if self.overview.threads.iter().any(|t| t.id == *thread && t.state == ThreadState::Running)
                    || !queued.is_empty()
                {
                    queued.push(QueuedMessage { id: self.next_queued_id, text: text.clone() });
                    self.next_queued_id += 1;
                } else {
                    let messages = self.messages.entry(*thread).or_default();
                    messages.push(Message::text(Role::User, text.clone()));
                    messages.push(Message::text(Role::Assistant, "This preview has no model behind it."));
                }
                Response::Ok
            }
            Request::Cancel { thread } => {
                if let Some(t) = self.overview.threads.iter_mut().find(|t| t.id == *thread) {
                    t.state = ThreadState::Stopped;
                }
                Response::Ok
            }
            Request::RemoveQueuedMessage { thread, message } => {
                self.queued.entry(*thread).or_default().retain(|m| m.id != *message);
                Response::Ok
            }
            Request::ResumeQueue { thread } => {
                let messages = self.messages.entry(*thread).or_default();
                for queued in self.queued.remove(thread).unwrap_or_default() {
                    messages.push(Message::text(Role::User, queued.text));
                    messages.push(Message::text(Role::Assistant, "This preview has no model behind it."));
                }
                if let Some(t) = self.overview.threads.iter_mut().find(|t| t.id == *thread) {
                    t.state = ThreadState::Idle;
                }
                Response::Ok
            }
            _ => Response::Ok,
        })
    }
}

struct Prompting(Fake, Option<ClientRequest>);

impl Agent for Prompting {
    fn call(&mut self, request: &Request) -> Result<Response> {
        if let Request::PollClient { replies, .. } = request {
            if !replies.is_empty() {
                self.1 = None;
            }
            if let Some(request) = &self.1 {
                return Ok(Response::ClientQueries(vec![ClientQuery { id: 1, request: request.clone() }]));
            }
        }
        self.0.call(request)
    }
}

fn main() -> Result<()> {
    let mode = std::env::args().nth(1).unwrap_or_default();
    ui::run("preview".into(), move |_| {
        let request = match mode.as_str() {
            "question" => Some(ClientRequest::Ask {
                thread: 1,
                question: "Should I keep the existing memory schema or reorganize it?".into(),
                choices: vec!["Keep it".into(), "Reorganize".into()],
            }),
            "approval" => Some(ClientRequest::ApproveRun {
                thread: 1,
                reason: "Model review did not auto-approve it".into(),
                command: RunCommand {
                    directory: "D:/Code/agent".into(),
                    program: "cargo".into(),
                    args: vec!["test".into(), "--locked".into(), "--features".into(), "host".into()],
                    timeout_secs: 60,
                },
            }),
            _ => None,
        };
        Ok(Box::new(Prompting(Fake::new(&mode), request)))
    })
}
