//! Pure workbench state helpers extracted from `ui.rs`: overview selection,
//! thread activity dots, labels/formatting, and tool-group folding. Everything
//! here depends only on protocol types, so it stays testable without GPUI.

use crate::protocol::{Effort, Message, Overview, Request, Role, Thread, ThreadState};

use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ThreadDot {
    Working,
    Unread,
}

/// Tracks runs observed during this desktop session, including in other project tabs.
#[derive(Default)]
pub(super) struct ThreadActivity(HashMap<i64, ThreadDot>);

impl ThreadActivity {
    pub(super) fn observe(&mut self, id: i64, running: bool, transcript_visible: bool) {
        if running {
            self.0.insert(id, ThreadDot::Working);
        } else if transcript_visible {
            // An overview can report completion before the final transcript arrives.
            self.0.remove(&id);
        } else if self.dot(id) == Some(ThreadDot::Working) {
            self.0.insert(id, ThreadDot::Unread);
        }
    }

    pub(super) fn refresh(&mut self, threads: &[Thread]) {
        self.0.retain(|id, _| threads.iter().any(|thread| thread.id == *id));
        for thread in threads {
            self.observe(thread.id, thread.state == ThreadState::Running, false);
        }
    }

    pub(super) fn dot(&self, id: i64) -> Option<ThreadDot> {
        self.0.get(&id).copied()
    }
}

/// Keep the active tab if it still exists; otherwise start where the newest chat is.
pub(super) fn active_project(overview: &Overview, active: Option<i64>) -> Option<i64> {
    active
        .filter(|id| overview.projects.iter().any(|project| project.id == *id))
        .or_else(|| overview.threads.first().map(|thread| thread.project))
        .or_else(|| overview.projects.first().map(|project| project.id))
}

/// Restore the last chat visited in this tab, falling back to its newest chat.
pub(super) fn project_chat(overview: &Overview, project: i64, last_chat: Option<i64>) -> Option<i64> {
    let mut chats = overview.threads.iter().filter(|thread| thread.project == project);
    chats.clone().find(|thread| Some(thread.id) == last_chat).or_else(|| chats.next()).map(|thread| thread.id)
}

/// The daemon's build stamp for Settings, e.g. `Version 0.1.0 · commit <sha>`.
/// Falls back to this client's own build for any part the daemon did not report
/// (a daemon that predates reporting, or the offline preview), and omits the
/// commit when neither side knows one.
pub(super) fn version_stamp(overview: &Overview) -> String {
    let version = if overview.app_version.is_empty() { crate::APP_VERSION } else { &overview.app_version };
    let commit = if overview.commit_sha.is_empty() { crate::COMMIT_SHA } else { &overview.commit_sha };
    if commit == "unknown" {
        format!("Version {version}")
    } else {
        format!("Version {version} · commit {commit}")
    }
}

/// How a thinking level reads in the composer.
pub(super) fn effort_label(effort: Effort) -> &'static str {
    ["Low thinking", "Medium thinking", "High thinking", "Max thinking"][effort as usize]
}

/// 1234567 -> "1,234,567"
pub(super) fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

pub(super) fn cost(nanousd: u64, unpriced: u64) -> String {
    format!("${:.4}{}", nanousd as f64 / 1e9, if unpriced > 0 { " + unknown" } else { "" })
}

/// The first tool-bearing message and call count for each finished turn with tool activity.
pub(super) fn completed_tool_groups(
    messages: &[Message],
    running: bool,
) -> impl Iterator<Item = (usize, usize)> + '_ {
    let end = if running {
        messages.iter().rposition(|message| message.role == Role::User).unwrap_or(0)
    } else {
        messages.len()
    };
    messages[..end]
        .chunk_by(|_, next| next.role != Role::User)
        .scan(0, |offset, turn| {
            let start = *offset;
            *offset += turn.len();
            Some((start, turn))
        })
        .filter_map(|(start, turn)| {
            let first = turn.iter().position(|message| !message.calls.is_empty())?;
            let count = turn[first..].iter().map(|message| message.calls.len()).sum();
            Some((start + first, count))
        })
}

#[derive(Clone, Copy)]
pub(super) enum DeleteTarget {
    Project(i64),
    Thread(i64),
    ThreadsBelow(i64),
}

impl DeleteTarget {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::ThreadsBelow(_) => "Delete below",
            _ => "Delete",
        }
    }

    pub(super) fn request(self) -> Request {
        match self {
            Self::Project(project) => Request::DeleteProject { project },
            Self::Thread(thread) => Request::DeleteThread { thread },
            Self::ThreadsBelow(thread) => Request::DeleteThreadsBelow { thread },
        }
    }

    /// The confirmation dialog's title and text, or `None` when there is nothing to delete
    /// or a thread it would delete is running.
    pub(super) fn confirmation(self, overview: &Overview) -> Option<(&'static str, String)> {
        let count = |threads: Vec<&Thread>| {
            let idle = threads.iter().all(|t| t.state != ThreadState::Running);
            idle.then(|| {
                if threads.len() == 1 {
                    "1 thread".to_string()
                } else {
                    format!("{} threads", threads.len())
                }
            })
        };
        match self {
            Self::Project(id) => {
                let project = overview.projects.iter().find(|p| p.id == id)?;
                let threads = count(overview.threads.iter().filter(|t| t.project == id).collect())?;
                let text = format!(
                    "Delete {} and its {threads}? The folder and the agent's memory are kept.",
                    project.name
                );
                Some(("Delete project?", text))
            }
            Self::Thread(id) => {
                let thread =
                    overview.threads.iter().find(|t| t.id == id && t.state != ThreadState::Running)?;
                let text =
                    format!("Delete “{}” and its conversation history? This can’t be undone.", thread.title);
                Some(("Delete thread?", text))
            }
            Self::ThreadsBelow(id) => {
                let (anchor, below) = overview.threads_below(id)?;
                let below: Vec<_> = below.collect();
                if below.is_empty() {
                    return None;
                }
                let threads = count(below)?;
                let text = format!(
                    "Delete {threads} below “{}”? This can’t be undone. The thread you chose will be kept.",
                    anchor.title
                );
                Some(("Delete threads below?", text))
            }
        }
    }
}

#[cfg(test)]
mod tests;
