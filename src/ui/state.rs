//! Pure workbench state helpers extracted from `ui.rs`: overview selection,
//! thread activity dots, labels/formatting, and tool-group folding. Everything
//! here depends only on protocol types, so it stays testable without GPUI.

use crate::protocol::{Message, Overview, Thread};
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
            self.observe(thread.id, thread.state == "running", false);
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

/// How a thinking level reads in the composer.
pub(super) fn effort_label(effort: &str) -> &'static str {
    match effort {
        "low" => "Low thinking",
        "medium" => "Medium thinking",
        "max" => "Max thinking",
        _ => "High thinking",
    }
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
        messages.iter().rposition(|message| message.role == "user").unwrap_or(0)
    } else {
        messages.len()
    };
    messages[..end]
        .chunk_by(|_, next| next.role != "user")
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

#[cfg(test)]
mod tests;
