use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const VERSION: u16 = 7;

#[rustfmt::skip] #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role { #[default] User, Assistant, Tool, Thought, Checkpoint, Notice, Fallback, Thread }
#[rustfmt::skip] #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThreadState { #[default] Idle, Running, Stopped }
#[rustfmt::skip] #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort { Low, Medium, #[default] High, Max }
#[rustfmt::skip] #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderSource { #[serde(rename = "")] #[default] None, Saved, Environment }
#[rustfmt::skip] #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability { State, Ask, ApproveRun }
impl Role {
    pub fn as_str(self) -> &'static str {
        ["user", "assistant", "tool", "thought", "checkpoint", "notice", "fallback", "thread"][self as usize]
    }
}
impl ThreadState {
    pub const ALL: [Self; 3] = [Self::Idle, Self::Running, Self::Stopped];
    pub fn as_str(self) -> &'static str {
        ["idle", "running", "stopped"][self as usize]
    }
    pub fn parse(s: &str) -> Self {
        Self::ALL.iter().find(|state| state.as_str() == s).copied().unwrap_or_default()
    }
}
impl Effort {
    pub const ALL: [Self; 4] = [Self::Low, Self::Medium, Self::High, Self::Max];
    pub fn as_str(self) -> &'static str {
        ["low", "medium", "high", "max"][self as usize]
    }
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().find(|effort| effort.as_str() == s).copied()
    }
}

#[derive(Serialize, Deserialize)]
pub struct Packet<T> {
    pub version: u16,
    pub body: T,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    List,
    CreateProject {
        name: String,
        path: String,
    },
    DeleteProject {
        project: i64,
    },
    /// Saves a provider's API key on the daemon; a blank key removes the saved one.
    SetKey {
        key_env: String,
        key: String,
    },
    /// Lists the folders inside `path` on the daemon's computer; a blank path means the home folder.
    ListDirectory {
        path: String,
    },
    CreateThread {
        project: i64,
        title: String,
        model: String,
    },
    Open {
        thread: i64,
    },
    Send {
        thread: i64,
        text: String,
    },
    Cancel {
        thread: i64,
    },
    SetModel {
        thread: i64,
        model: String,
    },
    SetEffort {
        thread: i64,
        effort: Effort,
    },
    /// Opens the persistent server-push stream for a workbench client. Only valid
    /// as the first message on a connection; the daemon then pushes `ServerEvent`s
    /// on it instead of replying once. Presence is this connection being live.
    Subscribe {
        platform: String,
        capabilities: Vec<Capability>,
    },
    /// Answers a `ClientQuery` pushed on the stream, as its own authenticated
    /// one-shot request bound to the sending device and the query id.
    ReplyQuery {
        reply: ClientReply,
    },
    DeleteThread {
        thread: i64,
    },
    /// Deletes the older threads in this thread's project, keeping the thread itself.
    DeleteThreadsBelow {
        thread: i64,
    },
    RemoveQueuedMessage {
        thread: i64,
        message: i64,
    },
    ResumeQueue {
        thread: i64,
    },
    /// Fetch one image's bytes. Thread views carry only the attachment metadata.
    GetAttachment {
        thread: i64,
        attachment: i64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Response {
    Overview(Overview),
    Thread(ThreadView),
    Ok,
    Error(String),
    Directory(Directory),
    Attachment(AttachmentImage),
}

/// Folders inside one folder on the daemon's computer, for choosing a project folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Directory {
    /// The folder listed, ending with `separator`.
    pub path: String,
    pub separator: String,
    pub folders: Vec<String>,
}

/// Pushed daemon-to-client on a subscribed stream (protocol v7).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerEvent {
    /// Daemon state changed; clients refresh with List/Open on this, not on a timer.
    Changed,
    /// Full pending-query snapshot on subscription or approval settlement.
    /// Clients forget absent queries and show the ones listed here.
    Snapshot(Vec<ClientQuery>),
    /// One new client query, capability-filtered by the daemon.
    Query(ClientQuery),
    /// Another stream for this device replaced this one; close terminally.
    Replaced,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientInfo {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub capabilities: Vec<Capability>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientRequest {
    State,
    Ask { thread: i64, question: String, choices: Vec<String> },
    ApproveRun { thread: i64, command: RunCommand, reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunCommand {
    pub directory: String,
    pub program: String,
    pub args: Vec<String>,
    pub timeout_secs: u64,
}

impl ClientRequest {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            Self::State => 10,
            Self::Ask { .. } | Self::ApproveRun { .. } => 600,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientResponse {
    State { platform: String, project: Option<i64>, thread: Option<i64>, view: String },
    Answer(String),
    Error(String),
    RunApproval { approved: bool },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientQuery {
    pub id: u64,
    pub request: ClientRequest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientReply {
    pub id: u64,
    pub response: ClientResponse,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Overview {
    pub models: Vec<ModelInfo>,
    pub projects: Vec<Project>,
    pub threads: Vec<Thread>,
    pub providers: Vec<ProviderStatus>,
    /// The daemon's package version. Empty when the daemon did not report one.
    #[serde(default)]
    pub app_version: String,
    /// The commit the daemon was built from. Empty when the daemon did not report one.
    #[serde(default)]
    pub commit_sha: String,
}

impl Overview {
    /// The anchor and the threads after it in the sidebar's project-filtered order.
    pub fn threads_below(&self, anchor: i64) -> Option<(&Thread, impl Iterator<Item = &Thread>)> {
        let mut threads = self.threads.iter();
        let anchor = threads.find(|thread| thread.id == anchor)?;
        Some((anchor, threads.filter(move |thread| thread.project == anchor.project)))
    }
}

/// A model provider and where its key comes from. The key itself never leaves the daemon.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub name: String,
    pub key_env: String,
    pub source: ProviderSource,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub name: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Thread {
    pub id: i64,
    pub project: i64,
    pub title: String,
    pub model: String,
    pub state: ThreadState,
    #[serde(default)]
    pub effort: Effort,
    /// Isolated git worktree this thread works in, when one was created for it;
    /// absent means it shares the project directory.
    #[serde(default)]
    pub worktree_path: Option<String>,
    pub cost_nanousd: u64,
    #[serde(default)]
    pub unpriced_calls: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThreadView {
    pub thread: Thread,
    pub messages: Vec<Message>,
    pub usage: Usage,
    /// Pending user turns, oldest first; these aren't part of the model's transcript yet.
    #[serde(default)]
    pub queued: Vec<QueuedMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: i64,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub text: String,
    #[serde(default)]
    pub calls: Vec<ToolCall>,
    pub call_id: Option<String>,
    pub native: Option<Value>,
    /// A readable summary of the model's own reasoning for this message, when the provider gives one.
    #[serde(default)]
    pub thinking: String,
    /// A durable image reference. Bytes are fetched separately by interested clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment: Option<AttachmentRef>,
    /// In-flight tool data, never written to the transcript or sent to clients.
    #[serde(skip)]
    pub image: Option<ToolImage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub id: i64,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AttachmentImage {
    pub mime_type: String,
    #[serde(with = "serde_bytes")]
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct ToolImage {
    pub mime_type: &'static str,
    pub base64: std::sync::Arc<str>,
}

impl ToolImage {
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime_type, self.base64)
    }
}

impl Message {
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self { role, text: text.into(), ..Self::default() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub written: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cost_nanousd: u64,
    #[serde(default)]
    pub unpriced_calls: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Self) {
        self.input += other.input;
        self.cached += other.cached;
        self.written += other.written;
        self.output += other.output;
        self.reasoning += other.reasoning;
        self.cost_nanousd += other.cost_nanousd;
        self.unpriced_calls += other.unpriced_calls;
    }
}
