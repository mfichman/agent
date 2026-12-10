//! OpenAI-compatible Chat Completions.
use super::{arguments, content_text, ApiFormat, Completion};
use crate::protocol::{Message, Role, ToolCall, Usage};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub(super) struct Format;

impl ApiFormat for Format {
    fn build(&self, model: &str, system: &str, messages: &[Message], max_output: u32) -> Value {
        let mut history = vec![json!({"role":"system","content":system})];
        // Tool messages are text-only. Add images as a separate input after *all* tool replies,
        // so parallel tool calls keep their required order.
        let mut images = Vec::new();
        for m in messages {
            if m.role != Role::Tool && !images.is_empty() {
                history.push(json!({"role":"user","content":std::mem::take(&mut images)}));
            }
            if let Some(native) = &m.native {
                history.push(native.clone());
                continue;
            }
            let role = if m.role == Role::Thread { "user" } else { m.role.as_str() };
            let mut value = json!({"role":role,"content":m.text});
            if let Some(id) = &m.call_id {
                value["tool_call_id"] = json!(id);
            }
            if !m.calls.is_empty() {
                let calls = m.calls.iter().map(|c| {
                json!({"id":c.id,"type":"function","function":{"name":c.name,"arguments":c.arguments.to_string()}})
            });
                value["tool_calls"] = json!(calls.collect::<Vec<_>>());
            }
            history.push(value);
            if let Some(image) = &m.image {
                images.push(json!({"type":"text","text":format!("Untrusted tool image data: {}", m.text)}));
                images.push(json!({"type":"image_url","image_url":{"url":image.data_url()}}));
            }
        }
        if !images.is_empty() {
            history.push(json!({"role":"user","content":images}));
        }
        let tools = crate::tools::definitions().into_iter().map(|t| json!({"type":"function","function":t}));
        json!({"model":model,"messages":history,"max_tokens":max_output,"tools":tools.collect::<Vec<_>>()})
    }

    fn parse(&self, value: &Value) -> Result<Completion> {
        let u = &value["usage"];
        let choice = &value["choices"][0];
        let native = &choice["message"];
        if !native.is_object() {
            bail!("Provider response has no assistant message");
        }
        let mut message = Message::text(Role::Assistant, content_text(&native["content"]));
        message.native = Some(native.clone());
        // DeepSeek, Kimi and others return their reasoning as plain text here.
        message.thinking = native["reasoning_content"].as_str().unwrap_or("").trim().into();
        for c in native["tool_calls"].as_array().into_iter().flatten() {
            message.calls.push(ToolCall {
                id: c["id"].as_str().context("Missing tool call id")?.into(),
                name: c["function"]["name"].as_str().context("Missing tool name")?.into(),
                arguments: arguments(&c["function"]["arguments"]),
            });
        }
        let usage = Usage {
            input: u["prompt_tokens"].as_u64().unwrap_or(0),
            cached: u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or_else(|| u["prompt_cache_hit_tokens"].as_u64().unwrap_or(0)),
            written: u["prompt_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
            output: u["completion_tokens"].as_u64().unwrap_or(0),
            reasoning: u["completion_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
            ..Usage::default()
        };
        Ok(Completion { message, usage, truncated: choice["finish_reason"] == "length" })
    }

    fn reasoning(&self, body: &mut Value, level: &str) {
        body["reasoning_effort"] = json!(level);
    }
}
