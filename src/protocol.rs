use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const VERSION: u16 = 4;

/// Thinking levels a thread can ask for, least to most. Each model profile turns a level into its
/// provider's own reasoning setting; models without one get the harness's thinking passes instead.
pub const EFFORTS: [&str; 4] = ["low", "medium", "high", "max"];
pub const DEFAULT_EFFORT: &str = "high";

/// Per-device role assigned by the daemon (from its paired-device record), never asserted by
/// the connecting client. `Full` (the serde default, for peers/records that predate roles) may
/// issue every request; `ReadOnly` may issue only read-only requests (see
/// [`Request::required_role`]). Enforcement point: the daemon must call
/// `ClientInfo::allows` / `Request::is_mutating` before dispatch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DeviceRole {
    /// May issue mutating and read-only requests (default, for backward compatibility).
    #[default]
    Full,
    /// May issue only read-only requests: listing/opening threads, polling for client
    /// queries, listing a directory, and fetching an attachment.
    ReadOnly,
}

impl DeviceRole {
    /// Whether a device with this role may issue a request needing `required`.
    pub fn allows(self, required: DeviceRole) -> bool {
        required == DeviceRole::ReadOnly || self == DeviceRole::Full
    }
    pub fn is_read_only(self) -> bool {
        self == DeviceRole::ReadOnly
    }
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceRole::Full => "full",
            DeviceRole::ReadOnly => "read_only",
        }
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
    /// Sets the model profiles, best first, that a chat moves to when its provider runs out of credits.
    SetFallback {
        order: Vec<String>,
    },
    /// Sets how hard the thread's model thinks: one of `EFFORTS`.
    SetEffort {
        thread: i64,
        effort: String,
    },
    PollClient {
        platform: String,
        capabilities: Vec<String>,
        replies: Vec<ClientReply>,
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
    ClientQueries(Vec<ClientQuery>),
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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientInfo {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub capabilities: Vec<String>,
    /// Daemon-assigned role for this device. Records that predate roles deserialize as `Full`.
    #[serde(default)]
    pub role: DeviceRole,
}

impl ClientInfo {
    /// Whether this device may issue `request`, per [`Request::required_role`].
    pub fn allows(&self, request: &Request) -> bool {
        self.role.allows(request.required_role())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientRequest {
    State,
    Ask { thread: i64, question: String, choices: Vec<String> },
}

impl ClientRequest {
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(match self {
            Self::State => 10,
            Self::Ask { .. } => 600,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientResponse {
    State { platform: String, project: Option<i64>, thread: Option<i64>, view: String },
    Answer(String),
    Error(String),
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
    #[serde(default)]
    pub providers: Vec<Provider>,
    /// The fallback order, best first. Entries missing from `models` have no key and are skipped.
    #[serde(default)]
    pub fallback: Vec<ModelInfo>,
}

impl Request {
    /// Role a device must hold to issue this request. Read-only requests mutate no daemon
    /// state: listing/opening threads, polling for client queries (the transport by which a
    /// client answers daemon-initiated queries; each query itself is capability-checked
    /// separately), listing folders, and fetching an attachment's bytes. Everything else —
    /// creating/deleting projects and threads, sending/cancelling work, changing model,
    /// effort or fallback, resuming/removing queued work, and saving API keys — is mutating
    /// and requires `Full`.
    pub fn required_role(&self) -> DeviceRole {
        match self {
            Request::List
            | Request::Open { .. }
            | Request::PollClient { .. }
            | Request::ListDirectory { .. }
            | Request::GetAttachment { .. } => DeviceRole::ReadOnly,
            Request::CreateProject { .. }
            | Request::DeleteProject { .. }
            | Request::SetKey { .. }
            | Request::CreateThread { .. }
            | Request::Send { .. }
            | Request::Cancel { .. }
            | Request::SetModel { .. }
            | Request::SetFallback { .. }
            | Request::SetEffort { .. }
            | Request::DeleteThread { .. }
            | Request::DeleteThreadsBelow { .. }
            | Request::RemoveQueuedMessage { .. }
            | Request::ResumeQueue { .. } => DeviceRole::Full,
        }
    }

    /// Whether issuing this request changes daemon state (requires a `Full` device).
    pub fn is_mutating(&self) -> bool {
        self.required_role() == DeviceRole::Full
    }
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
pub struct Provider {
    pub name: String,
    pub key_env: String,
    /// "saved" (entered in settings), "environment" (set on the daemon), or "" (no key).
    pub source: String,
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
    pub state: String,
    /// One of `EFFORTS`.
    #[serde(default)]
    pub effort: String,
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
    pub role: String,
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
    pub fn text(role: &str, text: impl Into<String>) -> Self {
        Self { role: role.into(), text: text.into(), ..Self::default() }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn all_requests() -> Vec<(Request, DeviceRole)> {
        use DeviceRole::{Full, ReadOnly};
        vec![
            (Request::List, ReadOnly),
            (Request::CreateProject { name: "p".into(), path: "/tmp".into() }, Full),
            (Request::DeleteProject { project: 1 }, Full),
            (Request::SetKey { key_env: "OPENAI_API_KEY".into(), key: "k".into() }, Full),
            (Request::ListDirectory { path: String::new() }, ReadOnly),
            (Request::CreateThread { project: 1, title: "t".into(), model: "m".into() }, Full),
            (Request::Open { thread: 1 }, ReadOnly),
            (Request::Send { thread: 1, text: "hi".into() }, Full),
            (Request::Cancel { thread: 1 }, Full),
            (Request::SetModel { thread: 1, model: "m".into() }, Full),
            (Request::SetFallback { order: vec!["m".into()] }, Full),
            (Request::SetEffort { thread: 1, effort: "high".into() }, Full),
            (
                Request::PollClient { platform: "test".into(), capabilities: vec![], replies: vec![] },
                ReadOnly,
            ),
            (Request::DeleteThread { thread: 1 }, Full),
            (Request::DeleteThreadsBelow { thread: 1 }, Full),
            (Request::RemoveQueuedMessage { thread: 1, message: 1 }, Full),
            (Request::ResumeQueue { thread: 1 }, Full),
            (Request::GetAttachment { thread: 1, attachment: 1 }, ReadOnly),
        ]
    }

    #[test]
    fn every_request_variant_is_classified() {
        // Exhaustiveness is also enforced by the `match` in `required_role`; this pins the
        // intended role of every variant so a new variant cannot slip in unclassified
        // without being added here.
        for (request, expected) in all_requests() {
            assert_eq!(request.required_role(), expected, "{request:?}");
            assert_eq!(request.is_mutating(), expected == DeviceRole::Full, "{request:?}");
        }
    }

    #[test]
    fn roles_gate_mutations_and_default_to_full() {
        let full = ClientInfo {
            id: "a".into(),
            name: "a".into(),
            platform: "test".into(),
            capabilities: vec![],
            role: DeviceRole::Full,
        };
        let read_only = ClientInfo { role: DeviceRole::ReadOnly, ..full.clone() };
        for (request, expected) in all_requests() {
            assert!(full.allows(&request), "full must allow {request:?}");
            assert_eq!(read_only.allows(&request), expected == DeviceRole::ReadOnly, "{request:?}");
        }
        // Wire format predating roles (no `role` field) deserializes as Full.
        let legacy: ClientInfo =
            serde_json::from_str(r#"{"id":"a","name":"a","platform":"test","capabilities":[]}"#).unwrap();
        assert_eq!(legacy.role, DeviceRole::Full);
        assert!(DeviceRole::Full.allows(DeviceRole::Full));
        assert!(!DeviceRole::ReadOnly.allows(DeviceRole::Full));
        assert!(DeviceRole::ReadOnly.allows(DeviceRole::ReadOnly));
    }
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
