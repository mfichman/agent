use super::*;
use crate::protocol::ToolCall;
use serde_json::{json, to_value};

fn tool_batch(specs: &[(&str, serde_json::Value, &str)]) -> Vec<Message> {
    let mut assistant = Message::text(Role::Assistant, "");
    assistant.native = Some(json!({"data":"opaque tool continuation"}));
    let mut replies = Vec::new();
    for (i, (name, arguments, result)) in specs.iter().enumerate() {
        let id = format!("call-{i}");
        assistant.calls.push(ToolCall { id: id.clone(), name: (*name).into(), arguments: arguments.clone() });
        let mut reply = Message::text(Role::Tool, *result);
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
    let first = Message::text(Role::User, "Use SQLite.\nDo not change the API.");
    let handoff = Message::text(Role::Thread, "Another agent (not the user): keep UTF-8 encoding");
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
    old.push(Message::text(Role::Assistant, "Chose SQLite; schema review is still open."));
    let mut recent = vec![Message::text(Role::User, "Next turn")];
    recent.extend(tool_batch(&[
        ("run", json!({"program":"git","args":["diff"]}), "Exact output"),
        ("read_file", json!({"path":"a.rs"}), "Exact source"),
    ]));
    recent.push(Message::text(Role::Assistant, "Done"));
    recent.push(Message::text(Role::User, "Second recent turn"));
    recent.push(Message::text(Role::Assistant, "Done again"));
    recent.push(Message::text(Role::User, "Current request"));
    for m in old.iter().chain(&recent) {
        store.append(thread, m)?;
    }

    let compact = history(&store, thread, store.messages(thread)?, 0, None)?;
    assert_eq!(to_value(&compact[..2])?, to_value([first, handoff])?);
    assert_eq!(to_value(&compact[3..])?, to_value(&recent)?);
    let checkpoint = &compact[2];
    assert_eq!(checkpoint.role, Role::Checkpoint);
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
    store.append(thread, &Message::text(Role::Assistant, "Small answer"))?;
    store.append(thread, &Message::text(Role::User, "New turn"))?;
    let next = history(&store, thread, store.messages(thread)?, 0, None)?;
    assert_eq!(to_value(&next[..compact.len()])?, to_value(&compact)?);
    assert_eq!(store.model_checkpoint(thread)?.unwrap().0, first_cut);

    for _ in 0..10 {
        for m in tool_batch(&[("read_file", json!({"path":"another.rs"}), &bulk)]) {
            store.append(thread, &m)?;
        }
    }
    store.append(thread, &Message::text(Role::Assistant, "A new decision"))?;
    for text in ["Future request 1", "Future request 2", "Future request 3"] {
        store.append(thread, &Message::text(Role::User, text))?;
    }
    let updated = history(&store, thread, store.messages(thread)?, 0, None)?;
    let (new_cut, new_text) = store.model_checkpoint(thread)?.unwrap();
    assert!(new_cut > first_cut);
    assert!(new_text.contains("A new decision"));
    assert!(new_text.contains("Chose SQLite"));
    assert_eq!(updated.iter().filter(|m| m.role == Role::Checkpoint).count(), 1);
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
        .flat_map(|_| [Message::text(Role::User, "request"), Message::text(Role::Assistant, "answer")])
        .collect();
    messages.push(Message::text(Role::User, "long active turn"));
    let bulk = "a".repeat(MIN_RECLAIM);
    messages.extend(tool_batch(&[("read_file", json!({"path":"big"}), &bulk)]));
    messages.push(Message::text(Role::Thread, "Inbox report during the active turn"));
    assert_eq!(to_value(history(&store, thread, messages.clone(), 0, None)?)?, to_value(messages)?);
    assert!(store.model_checkpoint(thread)?.is_none());
    Ok(())
}

#[test]
fn token_trigger_uses_budget_anchor_and_minimum_reclaim() {
    // 70% of 3000 = 2100; minimum reclaim is clamped to 1024.
    assert!(token_trigger(2200, 1500, 3000, None));
    assert!(!token_trigger(2000, 1500, 3000, None));
    // A worthless sliver is not checkpointed even near the limit.
    assert!(!token_trigger(2900, 100, 3000, None));
    // The provider's reported input anchors the estimate upward.
    assert!(token_trigger(100, 1500, 3000, Some(2900)));
    assert!(!token_trigger(100, 1500, 3000, None));
    // No budget: the token trigger never fires (bytes still can).
    assert!(!token_trigger(u64::MAX, u64::MAX, 0, Some(u64::MAX)));
    assert_eq!(min_token_reclaim(1_000_000), 32 * 1024);
    assert_eq!(min_token_reclaim(4000), 1024);
    // Estimates are in the right ballpark and grow with the text.
    let small = estimated_tokens(&[Message::text(Role::User, "hello")]);
    let large = estimated_tokens(&[Message::text(Role::User, "a".repeat(3000))]);
    assert!(small < large && large > 900 && large < 1200, "{small} {large}");
}

#[test]
fn token_budget_triggers_a_checkpoint_below_the_byte_threshold() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path())?;
    store.create_project("test", dir.path().to_str().unwrap())?;
    let bulk = "bulk tool output ".repeat(250); // ~4.5 KiB per reply: far under MIN_RECLAIM
    let mut messages = vec![Message::text(Role::User, "Original requirement")];
    for _ in 0..2 {
        messages.extend(tool_batch(&[("read_file", json!({"path":"big.rs"}), &bulk)]));
    }
    messages.push(Message::text(Role::Assistant, "An old decision worth keeping."));
    messages.push(Message::text(Role::User, "Turn two"));
    messages.push(Message::text(Role::Assistant, "Done"));
    messages.push(Message::text(Role::User, "Turn three"));
    messages.push(Message::text(Role::Assistant, "Done again"));
    messages.push(Message::text(Role::User, "Current request"));

    // Byte-only: no checkpoint at this size.
    let byte_thread = store.create_thread(1, "byte only", "test")?;
    for m in &messages {
        store.append(byte_thread, m)?;
    }
    let byte_result = history(&store, byte_thread, messages.clone(), 0, None)?;
    assert_eq!(to_value(&byte_result)?, to_value(&messages)?);
    assert!(store.model_checkpoint(byte_thread)?.is_none());

    // With a 3000-token budget the same history compacts: the estimate
    // is ~70%+ of the window and the prefix is worth reclaiming.
    let token_thread = store.create_thread(1, "token aware", "test")?;
    for m in &messages {
        store.append(token_thread, m)?;
    }
    let compact = history(&store, token_thread, messages.clone(), 3000, None)?;
    let checkpoint = compact.iter().find(|m| m.role == Role::Checkpoint).expect("token checkpoint");
    assert!(checkpoint.text.contains("An old decision worth keeping."));
    assert!(compact.iter().any(|m| m.text == "Original requirement"));
    assert_eq!(compact.last().unwrap().text, "Current request");
    assert!(store.model_checkpoint(token_thread)?.is_some());

    // A generous budget leaves the same history alone.
    let roomy = store.create_thread(1, "roomy", "test")?;
    for m in &messages {
        store.append(roomy, m)?;
    }
    let untouched = history(&store, roomy, messages.clone(), 1_000_000, None)?;
    assert_eq!(to_value(&untouched)?, to_value(&messages)?);
    assert!(store.model_checkpoint(roomy)?.is_none());
    Ok(())
}

#[test]
fn request_uses_measured_input_and_keeps_the_latest_tool_exchange() {
    let mut messages = vec![Message::text(Role::User, "Keep the public API")];
    messages.extend(tool_batch(&[("read_file", json!({}), &"old output ".repeat(220))]));
    messages.extend(tool_batch(&[("read_file", json!({}), "Recent output")]));
    let earlier_estimate = estimated_tokens(&messages[..3]);
    let (roomy, _) = request(&messages, 4000, 0, None);
    assert!(matches!(roomy, Cow::Borrowed(_)));
    let (compact, _) = request(&messages, 4000, 0, Some((earlier_estimate, 2800)));
    assert_eq!(compact[0].text, "Keep the public API");
    assert_eq!(compact[1].role, Role::Checkpoint);
    assert_eq!(compact[2].calls[0].id, "call-0");
    assert_eq!(compact[3].call_id.as_deref(), Some("call-0"));
    assert_eq!(compact[3].text, "Recent output");
    assert_eq!(messages.len(), 5);

    let latest = &mut messages.last_mut().unwrap().text;
    *latest = "🦀 large result ".repeat(2000);
    let (compact, _) = request(&messages, 4000, 0, None);
    let latest = compact.last().unwrap();
    assert_eq!(latest.call_id.as_deref(), Some("call-0"));
    assert!(latest.text.starts_with("Tool result excerpt"));
    assert!(latest.text.len() < messages.last().unwrap().text.len());
}

#[test]
fn noisy_excerpts_are_bounded_and_utf8_safe() {
    let mut prefix = Vec::new();
    let text = "🦀\n".repeat(2000);
    for _ in 0..100 {
        prefix.push(Message::text(Role::Assistant, &text));
        prefix.push(Message::text(Role::Notice, &text));
    }
    let checkpoint = summarize(&prefix);
    assert!(checkpoint.len() <= 2 * SECTION_BUDGET + 512);
    assert!(checkpoint.contains("🦀\\n"));
    assert!(checkpoint.contains(" … "));
}
