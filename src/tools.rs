use crate::{
    connected_clients::ConnectedClients,
    lock,
    protocol::{AttachmentImage, ToolCall, ToolImage},
    protocol::{Capability, ClientRequest, ClientResponse, RunCommand},
    store::{SqliteMemory, Store, SQL_DEFAULT_BYTES, SQL_MAX_BYTES, SQL_MIN_BYTES},
    CancelToken,
};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

mod fs;
mod image;
mod network;
mod policy;
mod process;
pub mod schema;

/// Create a sibling thread in the caller's project, optionally starting it on a handoff.
/// Returns the new thread ID and its isolated worktree path, when one was created.
pub type SpawnThread<'a> = dyn Fn(&str, Option<&str>) -> Result<(i64, Option<PathBuf>)> + 'a;

pub struct Tools<'a> {
    pub root: &'a Path,
    pub memory: &'a mut SqliteMemory,
    pub app: &'a Mutex<Store>,
    pub thread: i64,
    pub cancelled: &'a CancelToken,
    pub clients: &'a Arc<ConnectedClients>,
    pub spawn_thread: Option<&'a SpawnThread<'a>>,
}

pub struct ToolOutput {
    pub text: String,
    pub image: Option<ToolImage>,
    pub attachment: Option<(AttachmentImage, String)>,
}

impl Tools<'_> {
    pub fn call(&mut self, call: &ToolCall) -> Result<ToolOutput> {
        if self.cancelled.is_cancelled() {
            bail!("Cancelled");
        }
        let a = &call.arguments;
        let result = match call.name.as_str() {
            "web_search" => network::web_search(text(a, "query")?, a.get("count"))?,
            "view_image" => {
                let relative = text(a, "path")?;
                let (_, canonical) = self.checked_path(relative, false)?;
                return image::view(&canonical, relative);
            }
            "attach_image" => {
                let relative = text(a, "path")?;
                let (_, canonical) = self.checked_path(relative, false)?;
                let caption = a.get("caption").map(|_| text(a, "caption")).transpose()?;
                return image::attach(&canonical, relative, caption);
            }
            "clients" => serde_json::to_string(&self.clients.list())?,
            "client_query" => {
                let request = match text(a, "kind")? {
                    "state" => ClientRequest::State,
                    "ask" => {
                        let question = text(a, "question")?.trim().to_string();
                        let choices =
                            if a.get("choices").is_some() { strings(a, "choices")? } else { vec![] };
                        if question.is_empty()
                            || question.len() > 4000
                            || choices.len() > 12
                            || choices.iter().any(|s| s.len() > 256)
                        {
                            bail!(
                                "Use a question of 1â€“4000 bytes and at most 12 choices of 256 bytes each"
                            );
                        }
                        ClientRequest::Ask { thread: self.thread, question, choices }
                    }
                    _ => bail!("Client query kind must be state or ask"),
                };
                serde_json::to_string(&self.clients.query(text(a, "client_id")?, request, self.cancelled)?)?
            }
            "memory_sql" | "app_sql" => {
                let budget = max_bytes(a, SQL_DEFAULT_BYTES, SQL_MIN_BYTES, SQL_MAX_BYTES)?;
                let result = if call.name == "memory_sql" {
                    self.memory.sql(&strings(a, "statements")?, budget)?
                } else {
                    lock(self.app).query(text(a, "sql")?, budget)?
                };
                return Ok(ToolOutput { text: result.to_string(), image: None, attachment: None });
            }
            "send_thread_message" => {
                let recipient = a["thread_id"].as_i64().context("Missing integer: thread_id")?;
                json!({"message_id":lock(self.app).send_thread_message(self.thread,recipient,text(a,"text")?)?,
                    "sender":self.thread,"recipient":recipient,"state":"queued"})
                .to_string()
            }
            "spawn_thread" => {
                let spawn = self.spawn_thread.context("Spawning requires a direct user turn")?;
                let title = text(a, "title")?;
                let task = a.get("task").map(|_| text(a, "task")).transpose()?;
                let (id, worktree) = spawn(title, task)?;
                json!({"thread_id":id,"started":task.is_some(),
                    "worktree_path":worktree.as_ref().map(|path| path.to_string_lossy().into_owned()),
                    "shared_directory":task.is_some() && worktree.is_none()})
                .to_string()
            }
            "read_file" => return self.read_file(a),
            "list_files" | "search" => self.list_or_search(call.name == "search", a)?,
            "edit_file" => self.edit_file(a)?,
            "run" => bail!("Run commands require review"),
            _ => bail!("Unknown tool: {}", call.name),
        };
        Ok(ToolOutput { text: clip(&result, 32 * 1024), image: None, attachment: None })
    }

    pub(crate) fn call_run(
        &self,
        call: &ToolCall,
        review: impl FnOnce(&RunCommand) -> Result<bool>,
    ) -> Result<ToolOutput> {
        let args = &call.arguments;
        let command = RunCommand {
            directory: self.root.to_str().context("Working directory is not valid UTF-8")?.into(),
            program: text(args, "program")?.into(),
            args: strings(args, "args")?,
            timeout_secs: args["timeout_secs"].as_u64().unwrap_or(60).clamp(1, 300),
        };
        // The deterministic policy runs first: clearly safe commands need neither
        // the model review nor a prompt, and destructive ones always prompt (a
        // learned approval or a SAFE review cannot override them, and approving
        // one is never learned).
        let tier = policy::classify(self.root, &command);
        let allowed = match tier {
            policy::Tier::Safe => true,
            policy::Tier::Ask(_) => false,
            // Learned approvals are checked before the review so a remembered
            // command costs no model call; the review's SAFE path learns nothing.
            policy::Tier::Review => {
                // Bound first so the store lock is released before the review
                // (which locks the store itself to record its usage).
                let learned = lock(self.app).is_command_approved(&command)?;
                learned || review(&command)?
            }
        };
        if !allowed {
            if self.cancelled.is_cancelled() {
                bail!("Run cancelled");
            }
            let client = self
                .clients
                .list()
                .into_iter()
                .find(|client| client.capabilities.contains(&Capability::ApproveRun))
                .context("Command requires approval, but no approval-capable workbench is connected")?;
            let reason = match tier {
                policy::Tier::Ask(reason) => reason.to_string(),
                _ => "Model review did not auto-approve it".to_string(),
            };
            let request = ClientRequest::ApproveRun { thread: self.thread, command: command.clone(), reason };
            let response = self.clients.query(&client.id, request, self.cancelled)?;
            if !matches!(response, ClientResponse::RunApproval { approved: true }) {
                bail!("User denied the command");
            }
            if matches!(tier, policy::Tier::Review) {
                lock(self.app).record_command_approval(&command)?;
            }
        }
        if self.cancelled.is_cancelled() {
            bail!("Run cancelled");
        }
        let result =
            process::run(self.root, &command.program, &command.args, command.timeout_secs, self.cancelled)?;
        Ok(ToolOutput { text: clip(&result, 32 * 1024), image: None, attachment: None })
    }

    fn path(&self, relative: &str, create: bool) -> Result<PathBuf> {
        Ok(self.checked_path(relative, create)?.0)
    }

    fn checked_path(&self, relative: &str, create: bool) -> Result<(PathBuf, PathBuf)> {
        let relative = Path::new(relative);
        if relative.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
            bail!("Use a relative project path without '..'");
        }
        let path = self.root.join(relative);
        let checked = if create && !path.exists() {
            path.parent().context("Missing parent")?.canonicalize()?
        } else {
            path.canonicalize()?
        };
        if !checked.starts_with(self.root) {
            bail!("Path leaves the project");
        }
        Ok((path, checked))
    }
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key].as_str().with_context(|| format!("Missing string: {key}"))
}
fn strings(value: &Value, key: &str) -> Result<Vec<String>> {
    value[key]
        .as_array()
        .with_context(|| format!("Missing array: {key}"))?
        .iter()
        .map(|v| Ok(v.as_str().context("Expected string array")?.to_owned()))
        .collect()
}

fn max_bytes(arguments: &Value, default: usize, min: usize, max: usize) -> Result<usize> {
    let Some(value) = arguments.get("max_bytes") else {
        return Ok(default);
    };
    value
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (min..=max).contains(n))
        .with_context(|| format!("max_bytes must be an integer from {min} to {max}"))
}

pub fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated]", &text[..end])
}

#[cfg(test)]
mod tests;
