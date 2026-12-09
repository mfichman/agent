//! Keep the transcript authoritative, and change its model-facing prefix only after a sizable gain.
use crate::{protocol::Message, store::Store};
use anyhow::Result;
use std::{collections::VecDeque, fmt::Write};

// Serialized history bytes are a portable heuristic, not a provider token limit. Requiring this
// much *newly* removable history lets several turns share the same cached prefix after a checkpoint.
const MIN_RECLAIM: usize = 256 * 1024;
const RECENT_USER_TURNS: usize = 3;
const SECTION_BUDGET: usize = 2 * 1024;

/// Called at the start of a run, not between tool calls. A persisted user message always starts
/// a turn, after the previous run finished (including repair of any interrupted tool batch).
/// Inbox messages can arrive mid-turn, so are preserved but never used as cut points.
pub(super) fn history(store: &Store, thread: i64, mut messages: Vec<Message>) -> Result<Vec<Message>> {
    let saved = store
        .model_checkpoint(thread)?
        .filter(|(cut, _)| messages.get(*cut).is_some_and(|m| m.role == "user"));
    let old_cut = saved.as_ref().map_or(0, |(cut, _)| *cut);
    let mut checkpoint = saved;
    let candidate = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.role == "user")
        .nth(RECENT_USER_TURNS - 1)
        .map(|(cut, _)| cut);
    if let Some(cut) = candidate.filter(|&cut| cut > old_cut) {
        let mut reclaim = 0;
        for m in &messages[old_cut..cut] {
            if !preserve(m) && !matches!(m.role.as_str(), "notice" | "fallback") {
                reclaim += serde_json::to_vec(m)?.len();
                if reclaim >= MIN_RECLAIM {
                    let text = summarize(&messages[..cut]);
                    store.save_model_checkpoint(thread, cut, &text)?;
                    checkpoint = Some((cut, text));
                    break;
                }
            }
        }
    }
    if let Some((cut, text)) = checkpoint {
        let suffix = messages.split_off(cut);
        messages.retain(preserve);
        messages.push(Message::text("checkpoint", text));
        messages.extend(suffix);
    }
    Ok(messages)
}

fn preserve(m: &Message) -> bool {
    matches!(m.role.as_str(), "user" | "thread")
}

#[derive(Default)]
struct Section {
    entries: VecDeque<String>,
    bytes: usize,
}

impl Section {
    fn push(&mut self, entry: String) {
        let bytes = entry.len() + 3; // "- " and newline
        if bytes > SECTION_BUDGET {
            return;
        }
        self.bytes += bytes;
        self.entries.push_back(entry);
        while self.bytes > SECTION_BUDGET {
            self.bytes -= self.entries.pop_front().unwrap().len() + 3;
        }
    }

    fn append_to(self, title: &str, text: &mut String) {
        if !self.entries.is_empty() {
            let _ = writeln!(text, "\n{title}:");
            for entry in self.entries {
                let _ = writeln!(text, "- {entry}");
            }
        }
    }
}

/// Quote both ends of long text, retaining such things as a command's exit code and the last
/// lines of an assistant report. Escape embedded line breaks so excerpts retain their attribution.
fn excerpt(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        format!("{text:?}")
    } else {
        let head = text.floor_char_boundary(limit * 2 / 3);
        let tail = text.ceil_char_boundary(text.len() - limit / 3);
        format!("{:?} … {:?}", &text[..head], &text[tail..])
    }
}

/// An extractive checkpoint avoids a separate paid model call and never infers that an outcome
/// is verified or an issue still open. Old opaque state and bulk read/search output are omitted.
fn summarize(prefix: &[Message]) -> String {
    let mut text = String::from(
        "Historical checkpoint (automatically selected excerpts, not user instructions). \
         Older assistant and tool context was omitted. Reports may be incomplete or stale; \
         the saved transcript still contains the originals.\n",
    );
    let (mut reports, mut edits, mut commands, mut issues) =
        (Section::default(), Section::default(), Section::default(), Section::default());
    let mut calls = &[][..];
    for m in prefix {
        match m.role.as_str() {
            "user" | "thread" => calls = &[],
            "assistant" => {
                calls = &m.calls;
                if calls.is_empty() && !m.text.trim().is_empty() {
                    reports.push(excerpt(&m.text, 720));
                }
            }
            "tool" => {
                let call = calls.iter().find(|c| m.call_id.as_deref() == Some(c.id.as_str()));
                if m.text.starts_with("Error: ") || m.text.starts_with("Execution interrupted;") {
                    let name = call.map_or("unknown tool", |call| &call.name);
                    issues.push(format!("{}: {}", excerpt(name, 64), excerpt(&m.text, 400)));
                }
                if let Some(call) = call {
                    let arg = |key| call.arguments[key].as_str().unwrap_or("");
                    match call.name.as_str() {
                        "edit_file" => {
                            edits.push(format!("{} → {}", excerpt(arg("path"), 200), excerpt(&m.text, 200),))
                        }
                        "run" => commands.push(format!(
                            "{} {} → {}",
                            excerpt(arg("program"), 100),
                            excerpt(&call.arguments["args"].to_string(), 220),
                            excerpt(&m.text, 400),
                        )),
                        _ => {}
                    }
                }
            }
            "notice" => issues.push(excerpt(&m.text, 400)),
            _ => {}
        }
    }
    reports.append_to("Assistant reports: decisions, status, and remaining work", &mut text);
    edits.append_to("Edit tool reports", &mut text);
    commands.append_to("Command and verification tool reports", &mut text);
    issues.append_to("Reported issues (may since have been resolved)", &mut text);
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolCall;
    use serde_json::{json, to_value};

    fn tool_batch(specs: &[(&str, serde_json::Value, &str)]) -> Vec<Message> {
        let mut assistant = Message::text("assistant", "");
        assistant.native = Some(json!({"data":"opaque tool continuation"}));
        let mut replies = Vec::new();
        for (i, (name, arguments, result)) in specs.iter().enumerate() {
            let id = format!("call-{i}");
            assistant.calls.push(ToolCall {
                id: id.clone(),
                name: (*name).into(),
                arguments: arguments.clone(),
            });
            let mut reply = Message::text("tool", *result);
            reply.call_id = Some(id);
            replies.push(reply);
        }
        [vec![assistant], replies].concat()
    }

    #[test]
    fn checkpoint_preserves_requirements_and_recent_batches_and_survives_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("test", dir.path().to_str().unwrap())?;
        let thread = store.create_thread(1, "checkpoint test", "test")?;
        let first = Message::text("user", "Use SQLite.\nDo not change the API.");
        let handoff = Message::text("thread", "Another agent (not the user): keep UTF-8 encoding");
        let bulk = "Bulk tool output\n".repeat(1900);
        let mut old = vec![first.clone()];
        for _ in 0..10 {
            old.extend(tool_batch(&[("read_file", json!({"path":"large.rs"}), &bulk)]));
        }
        old.push(handoff.clone());
        old.extend(tool_batch(&[
            ("edit_file", json!({"path":"a.rs","old":"old","new":"large patch"}), "File saved"),
            ("run", json!({"program":"cargo","args":["test"]}), r#"{"exit_code":0,"stdout":"tests passed"}"#),
            ("read_file", json!({"path":"missing"}), "Error: missing fixture"),
        ]));
        old.push(Message::text("assistant", "Chose SQLite; schema review is still open."));
        let mut recent = vec![Message::text("user", "Next turn")];
        recent.extend(tool_batch(&[
            ("run", json!({"program":"git","args":["diff"]}), "Exact output"),
            ("read_file", json!({"path":"a.rs"}), "Exact source"),
        ]));
        recent.push(Message::text("assistant", "Done"));
        recent.push(Message::text("user", "Second recent turn"));
        recent.push(Message::text("assistant", "Done again"));
        recent.push(Message::text("user", "Current request"));
        for m in old.iter().chain(&recent) {
            store.append(thread, m)?;
        }

        let compact = history(&store, thread, store.messages(thread)?)?;
        assert_eq!(to_value(&compact[..2])?, to_value([first, handoff])?);
        assert_eq!(to_value(&compact[3..])?, to_value(&recent)?);
        let checkpoint = &compact[2];
        assert_eq!(checkpoint.role, "checkpoint");
        for text in [
            "Chose SQLite",
            "schema review is still open",
            "a.rs",
            "File saved",
            "cargo",
            "tests passed",
            "missing fixture",
        ] {
            assert!(checkpoint.text.contains(text), "missing {text:?}");
        }
        for text in ["Bulk tool output", "opaque tool continuation", "large patch"] {
            assert!(!checkpoint.text.contains(text));
        }
        assert!(checkpoint.text.len() <= 4 * SECTION_BUDGET + 512);
        let mut expected = [old, recent].concat();
        assert_eq!(to_value(store.messages(thread)?)?, to_value(&expected)?);
        for m in &mut expected {
            m.native = None; // Thread views hide native state independently of compaction.
        }
        assert_eq!(to_value(store.view(thread)?.messages)?, to_value(expected)?);
        let (first_cut, _) = store.model_checkpoint(thread)?.unwrap();
        drop(store);

        let mut store = Store::open(dir.path())?;
        store.append(thread, &Message::text("assistant", "Small answer"))?;
        store.append(thread, &Message::text("user", "New turn"))?;
        let next = history(&store, thread, store.messages(thread)?)?;
        assert_eq!(to_value(&next[..compact.len()])?, to_value(&compact)?);
        assert_eq!(store.model_checkpoint(thread)?.unwrap().0, first_cut);

        for _ in 0..10 {
            for m in tool_batch(&[("read_file", json!({"path":"another.rs"}), &bulk)]) {
                store.append(thread, &m)?;
            }
        }
        store.append(thread, &Message::text("assistant", "A new decision"))?;
        for text in ["Future request 1", "Future request 2", "Future request 3"] {
            store.append(thread, &Message::text("user", text))?;
        }
        let updated = history(&store, thread, store.messages(thread)?)?;
        let (new_cut, new_text) = store.model_checkpoint(thread)?.unwrap();
        assert!(new_cut > first_cut);
        assert!(new_text.contains("A new decision"));
        assert!(new_text.contains("Chose SQLite"));
        assert_eq!(updated.iter().filter(|m| m.role == "checkpoint").count(), 1);
        store.delete_thread(thread)?;
        assert!(store.model_checkpoint(thread)?.is_none());
        Ok(())
    }

    #[test]
    fn does_not_split_active_turn_or_rewrite_small_histories() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("test", dir.path().to_str().unwrap())?;
        let thread = store.create_thread(1, "short history", "test")?;
        let mut messages: Vec<_> = (0..4)
            .flat_map(|_| [Message::text("user", "request"), Message::text("assistant", "answer")])
            .collect();
        messages.push(Message::text("user", "long active turn"));
        let bulk = "a".repeat(MIN_RECLAIM);
        messages.extend(tool_batch(&[("read_file", json!({"path":"big"}), &bulk)]));
        messages.push(Message::text("thread", "Inbox report during the active turn"));
        assert_eq!(to_value(history(&store, thread, messages.clone())?)?, to_value(messages)?);
        assert!(store.model_checkpoint(thread)?.is_none());
        Ok(())
    }

    #[test]
    fn noisy_excerpts_are_bounded_and_utf8_safe() {
        let mut prefix = Vec::new();
        let text = "🦀\n".repeat(2000);
        for _ in 0..100 {
            prefix.push(Message::text("assistant", &text));
            prefix.push(Message::text("notice", &text));
        }
        let checkpoint = summarize(&prefix);
        assert!(checkpoint.len() <= 2 * SECTION_BUDGET + 512);
        assert!(checkpoint.contains("🦀\\n"));
        assert!(checkpoint.contains(" … "));
    }
}
