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
#[allow(dead_code)] // retained for tests and byte-only callers; runs use history_with_budget
pub(super) fn history(store: &Store, thread: i64, messages: Vec<Message>) -> Result<Vec<Message>> {
    history_with_budget(store, thread, messages, None, None)
}

/// [`history`] with a token-aware trigger in addition to the byte threshold.
///
/// A checkpoint is taken when the removable prefix either reclaims at
/// least [`MIN_RECLAIM`] serialized bytes (the original heuristic, kept so
/// several turns share one cached prefix) or the estimated context has
/// grown to roughly 70% of `context_tokens` while the removable prefix is
/// worth reclaiming ([`min_token_reclaim`]). Token estimates are
/// conservative (serialized bytes / 3, plus per-message overhead) and are
/// anchored upward by `last_input_tokens` — the input count the provider
/// reported for the previous request — when the caller knows it, since a
/// provider's count beats any local estimate.
pub(super) fn history_with_budget(
    store: &Store,
    thread: i64,
    mut messages: Vec<Message>,
    context_tokens: Option<u32>,
    last_input_tokens: Option<u64>,
) -> Result<Vec<Message>> {
    let total_tokens = estimated_tokens(&messages);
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
        let mut reclaim_tokens = 0u64;
        for m in &messages[old_cut..cut] {
            if !preserve(m) && !matches!(m.role.as_str(), "notice" | "fallback") {
                let len = serde_json::to_vec(m)?.len();
                reclaim += len;
                reclaim_tokens += tokens_for_bytes(len);
                if reclaim >= MIN_RECLAIM
                    || token_trigger(total_tokens, reclaim_tokens, context_tokens, last_input_tokens)
                {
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

/// Conservative token estimate for one serialized message: ~3 bytes per
/// token (code and non-English text tokenize denser than the usual
/// 4-chars-per-token rule of thumb) plus a small per-message overhead for
/// role/tool-call framing the serialized form already includes. Erring
/// high only means checkpointing a little early.
fn tokens_for_bytes(len: usize) -> u64 {
    len as u64 / 3 + 16
}

pub(super) fn estimated_tokens(messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|m| tokens_for_bytes(serde_json::to_vec(m).map(|v| v.len()).unwrap_or(m.text.len())))
        .sum()
}

/// Smallest removable prefix (in estimated tokens) worth a checkpoint when
/// the token trigger fires: an eighth of the window, clamped so tiny
/// windows still need a real gain and huge ones do not wait forever.
fn min_token_reclaim(budget: u64) -> u64 {
    (budget / 8).clamp(1024, 32 * 1024)
}

fn token_trigger(total: u64, reclaim: u64, context_tokens: Option<u32>, last_input: Option<u64>) -> bool {
    let Some(budget) = context_tokens.filter(|b| *b > 0) else {
        return false;
    };
    let budget = u64::from(budget);
    // The provider's last reported input is a floor for the estimate.
    let effective = total.max(last_input.unwrap_or(0));
    effective * 10 >= budget * 7 && reclaim >= min_token_reclaim(budget)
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
    fn token_trigger_uses_budget_anchor_and_minimum_reclaim() {
        // 70% of 3000 = 2100; minimum reclaim is clamped to 1024.
        assert!(token_trigger(2200, 1500, Some(3000), None));
        assert!(!token_trigger(2000, 1500, Some(3000), None));
        // A worthless sliver is not checkpointed even near the limit.
        assert!(!token_trigger(2900, 100, Some(3000), None));
        // The provider's reported input anchors the estimate upward.
        assert!(token_trigger(100, 1500, Some(3000), Some(2900)));
        assert!(!token_trigger(100, 1500, Some(3000), None));
        // No budget: the token trigger never fires (bytes still can).
        assert!(!token_trigger(u64::MAX, u64::MAX, None, Some(u64::MAX)));
        assert_eq!(min_token_reclaim(1_000_000), 32 * 1024);
        assert_eq!(min_token_reclaim(4000), 1024);
        // Estimates are in the right ballpark and grow with the text.
        let small = estimated_tokens(&[Message::text("user", "hello")]);
        let large = estimated_tokens(&[Message::text("user", &"a".repeat(3000))]);
        assert!(small < large && large > 900 && large < 1200, "{small} {large}");
    }

    #[test]
    fn token_budget_triggers_a_checkpoint_below_the_byte_threshold() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path())?;
        store.create_project("test", dir.path().to_str().unwrap())?;
        let bulk = "bulk tool output ".repeat(250); // ~4.5 KiB per reply: far under MIN_RECLAIM
        let mut messages = vec![Message::text("user", "Original requirement")];
        for _ in 0..2 {
            messages.extend(tool_batch(&[("read_file", json!({"path":"big.rs"}), &bulk)]));
        }
        messages.push(Message::text("assistant", "An old decision worth keeping."));
        messages.push(Message::text("user", "Turn two"));
        messages.push(Message::text("assistant", "Done"));
        messages.push(Message::text("user", "Turn three"));
        messages.push(Message::text("assistant", "Done again"));
        messages.push(Message::text("user", "Current request"));

        // Byte-only: no checkpoint at this size.
        let byte_thread = store.create_thread(1, "byte only", "test")?;
        for m in &messages {
            store.append(byte_thread, m)?;
        }
        let byte_result = history(&store, byte_thread, messages.clone())?;
        assert_eq!(to_value(&byte_result)?, to_value(&messages)?);
        assert!(store.model_checkpoint(byte_thread)?.is_none());

        // With a 3000-token budget the same history compacts: the estimate
        // is ~70%+ of the window and the prefix is worth reclaiming.
        let token_thread = store.create_thread(1, "token aware", "test")?;
        for m in &messages {
            store.append(token_thread, m)?;
        }
        let compact = history_with_budget(&store, token_thread, messages.clone(), Some(3000), None)?;
        let checkpoint = compact.iter().find(|m| m.role == "checkpoint").expect("token checkpoint");
        assert!(checkpoint.text.contains("An old decision worth keeping."));
        assert!(compact.iter().any(|m| m.text == "Original requirement"));
        assert_eq!(compact.last().unwrap().text, "Current request");
        assert!(store.model_checkpoint(token_thread)?.is_some());

        // A generous budget leaves the same history alone.
        let roomy = store.create_thread(1, "roomy", "test")?;
        for m in &messages {
            store.append(roomy, m)?;
        }
        let untouched = history_with_budget(&store, roomy, messages.clone(), Some(1_000_000), None)?;
        assert_eq!(to_value(&untouched)?, to_value(&messages)?);
        assert!(store.model_checkpoint(roomy)?.is_none());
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
