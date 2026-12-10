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
mod tests {
    use super::*;
    use crate::protocol::{Project, ToolCall};

    fn tool_batch(names: &[&str]) -> Message {
        let mut message = Message::text("assistant", "");
        message.calls = names
            .iter()
            .map(|name| ToolCall { id: (*name).into(), name: (*name).into(), arguments: Default::default() })
            .collect();
        message
    }

    #[test]
    fn tool_runs_fold_per_turn_only_after_it_ends() {
        let messages = [
            Message::text("user", "Inspect the project"),
            tool_batch(&["list_files", "search"]),
            Message::text("tool", "Search results"),
            Message::text("assistant", "I'll read the UI code next."),
            tool_batch(&["read_file"]),
            Message::text("assistant", "Here's what I found."),
            Message::text("user", "Thanks"),
            Message::text("assistant", "You're welcome."),
            Message::text("user", "Make the change"),
            tool_batch(&["edit_file"]),
            Message::text("thread", "An update from another chat"),
            tool_batch(&["run"]),
        ];
        assert_eq!(completed_tool_groups(&messages, true).collect::<Vec<_>>(), [(1, 3)]);
        assert_eq!(completed_tool_groups(&messages, false).collect::<Vec<_>>(), [(1, 3), (9, 2)]);
    }

    #[test]
    fn completed_background_runs_stay_unread_until_their_transcript_is_shown() {
        let mut activity = ThreadActivity::default();
        let mut threads = [
            Thread { id: 1, project: 1, state: "running".into(), ..Thread::default() },
            Thread { id: 2, project: 2, state: "idle".into(), ..Thread::default() },
        ];
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Working));
        assert_eq!(activity.dot(2), None);

        threads[0].state = "idle".into();
        activity.refresh(&threads);
        activity.observe(2, false, true); // Looking at a different transcript.
        activity.observe(1, false, false); // Refreshing while Settings or another window is in front.
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Unread));
        activity.observe(1, false, true);
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), None);

        // A send acknowledged before a poll can still produce an unread completion.
        activity.observe(1, true, false);
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Unread));
        threads[0].state = "running".into();
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Working));
        activity.observe(1, false, true); // The final transcript is already in view.
        assert_eq!(activity.dot(1), None);
        activity.refresh(&threads);
        activity.refresh(&threads[1..]);
        assert_eq!(activity.dot(1), None);
    }

    #[test]
    fn project_tabs_restore_their_own_chat_and_handle_removal() {
        let mut overview = Overview {
            projects: (1..=3)
                .map(|id| Project { id, name: format!("Project {id}"), path: String::new() })
                .collect(),
            threads: [(30, 2), (20, 1), (10, 1)]
                .map(|(id, project)| Thread { id, project, ..Thread::default() })
                .to_vec(),
            ..Overview::default()
        };
        assert_eq!(active_project(&overview, None), Some(2));
        assert_eq!(active_project(&overview, Some(3)), Some(3));
        assert_eq!(project_chat(&overview, 3, None), None);
        assert_eq!(project_chat(&overview, 1, None), Some(20));
        assert_eq!(project_chat(&overview, 1, Some(10)), Some(10));
        assert_eq!(project_chat(&overview, 1, Some(30)), Some(20));

        overview.projects.retain(|p| p.id != 2);
        overview.threads.retain(|t| t.project != 2 && t.id != 10);
        assert_eq!(active_project(&overview, Some(2)), Some(1));
        assert_eq!(project_chat(&overview, 1, Some(10)), Some(20));
        assert_eq!(active_project(&Overview::default(), Some(1)), None);
    }

    #[test]
    fn token_counts_are_grouped_by_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1_234_567), "1,234,567");
    }

    #[test]
    fn labels_and_cost_format_the_composer_strings() {
        assert_eq!(effort_label("low"), "Low thinking");
        assert_eq!(effort_label("medium"), "Medium thinking");
        assert_eq!(effort_label("max"), "Max thinking");
        assert_eq!(effort_label("high"), "High thinking");
        assert_eq!(effort_label(""), "High thinking");
        assert_eq!(cost(0, 0), "$0.0000");
        assert_eq!(cost(1_500_000, 0), "$0.0015");
        assert_eq!(cost(1_500_000, 2), "$0.0015 + unknown");
    }
}
