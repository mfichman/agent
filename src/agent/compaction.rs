//! Keep the transcript authoritative, and change its model-facing prefix only after a sizable gain.
use crate::{
    protocol::{Message, Role},
    store::Store,
};
use anyhow::Result;
use std::{borrow::Cow, collections::VecDeque, fmt::Write};

// Serialized history bytes are a portable heuristic, not a provider token limit. Requiring this
// much *newly* removable history lets several turns share the same cached prefix after a checkpoint.
const MIN_RECLAIM: usize = 256 * 1024;
const RECENT_USER_TURNS: usize = 3;
const SECTION_BUDGET: usize = 2 * 1024;

/// Save checkpoints at turn boundaries to keep tool exchanges intact.
/// Inbox messages may arrive mid-turn and cannot serve as boundaries.
pub(super) fn history(
    store: &Store,
    thread: i64,
    mut messages: Vec<Message>,
    context_tokens: u32,
    last_input_tokens: Option<u64>,
) -> Result<Vec<Message>> {
    let total_tokens = estimated_tokens(&messages);
    let saved = store
        .model_checkpoint(thread)?
        .filter(|(cut, _)| messages.get(*cut).is_some_and(|m| m.role == Role::User));
    let old_cut = saved.as_ref().map_or(0, |(cut, _)| *cut);
    let mut checkpoint = saved;
    let candidate = messages
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, m)| m.role == Role::User)
        .nth(RECENT_USER_TURNS - 1)
        .map(|(cut, _)| cut);
    if let Some(cut) = candidate.filter(|&cut| cut > old_cut) {
        let mut reclaim = 0;
        let mut reclaim_tokens = 0u64;
        for m in &messages[old_cut..cut] {
            if !preserve(m) && !matches!(m.role, Role::Notice | Role::Fallback) {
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
        messages.push(Message::text(Role::Checkpoint, text));
        messages.extend(suffix);
    }
    Ok(messages)
}

/// Conservative token estimate for one serialized message: ~3 bytes per
/// token (code and non-English text tokenize denser than the usual
/// 4-chars-per-token rule of thumb) plus a small per-message overhead for
/// role/tool-call framing the serialized form already includes. Erring
/// high only means checkpointing a little early.
pub(super) fn tokens_for_bytes(len: usize) -> u64 {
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

fn token_trigger(total: u64, reclaim: u64, context_tokens: u32, last_input: Option<u64>) -> bool {
    let budget = u64::from(context_tokens);
    // The provider's last reported input is a floor for the estimate.
    let effective = total.max(last_input.unwrap_or(0));
    budget > 0 && effective >= (budget * 7).div_ceil(10) && reclaim >= min_token_reclaim(budget)
}

/// Fit each request independently, including a fallback to a smaller model. Cut only before
/// complete exchanges, and keep this compaction out of the transcript and durable checkpoint.
pub(super) fn request<'a>(
    messages: &'a [Message],
    budget: u32,
    overhead: u64,
    previous: Option<(u64, u64)>,
) -> (Cow<'a, [Message]>, u64) {
    let estimate = |messages: &[Message]| overhead + estimated_tokens(messages);
    let adjusted = |estimated: u64| {
        previous.map_or(estimated, |(before, input)| {
            estimated.max(input.saturating_add(estimated).saturating_sub(before))
        })
    };
    let target = u64::from(budget) * 7 / 10;
    let original = estimate(messages);
    let mut prompt = Cow::Borrowed(messages);
    if budget == 0 || adjusted(original) <= target {
        return (prompt, original);
    }

    let keep = messages
        .iter()
        .rposition(|message| {
            message.role == Role::User || (message.role == Role::Assistant && !message.calls.is_empty())
        })
        .unwrap_or(0);
    let (prefix, suffix) = messages.split_at(keep);
    if prefix.iter().any(|message| !preserve(message) && message.role != Role::Checkpoint) {
        let compact = prefix
            .iter()
            .filter(|m| preserve(m) || m.role == Role::Checkpoint)
            .cloned()
            .chain(std::iter::once(Message::text(Role::Checkpoint, summarize(prefix))))
            .chain(suffix.iter().cloned())
            .collect::<Vec<_>>();
        if estimate(&compact) < original {
            prompt = Cow::Owned(compact);
        }
    }

    // A fresh result can fill the window on its own. Keep the result and its call ID so the
    // provider can still continue the exchange, and let the model request smaller reads.
    let excess = adjusted(estimate(&prompt)).saturating_sub(target).saturating_mul(3);
    if excess > 0 {
        let bytes: u64 = prompt.iter().filter(|m| m.role == Role::Tool).map(|m| m.text.len() as u64).sum();
        let remaining = bytes.saturating_sub(excess);
        if prompt.iter().any(|m| m.role == Role::Tool && m.text.len() > 1024) {
            for message in prompt.to_mut().iter_mut().filter(|m| m.role == Role::Tool) {
                let limit = ((message.text.len() as u64 * remaining / bytes).max(1024)) as usize;
                if message.text.len() > limit {
                    message.text = format!(
                        "Tool result excerpt. Request a smaller read if needed.\n{}",
                        excerpt(&message.text, limit)
                    );
                }
            }
        }
    }
    let estimated = estimate(&prompt);
    (prompt, estimated)
}

fn preserve(m: &Message) -> bool {
    matches!(m.role, Role::User | Role::Thread)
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
        match m.role {
            Role::User | Role::Thread => calls = &[],
            Role::Assistant => {
                calls = &m.calls;
                if calls.is_empty() && !m.text.trim().is_empty() {
                    reports.push(excerpt(&m.text, 720));
                }
            }
            Role::Tool => {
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
            Role::Notice => issues.push(excerpt(&m.text, 400)),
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
mod tests;
