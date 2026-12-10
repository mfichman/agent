//! OpenAI-compatible Chat Completions translator.
use super::{content_text, BuildContext, ParsedCompletion, ProviderTranslator};
use crate::protocol::{Message, ToolCall, Usage};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub struct Translator;

impl ProviderTranslator for Translator {
    fn build(&self, ctx: &BuildContext<'_>) -> Value {
        let tools = crate::tools::definitions();
        let mut history = vec![json!({"role":"system","content":ctx.system})];
        // Chat Completions tool messages are text-only. Add images as a separate input
        // after *all* tool replies, so parallel tool calls keep their required order.
        let mut images = Vec::new();
        for m in ctx.messages {
            if m.role != "tool" && !images.is_empty() {
                history.push(json!({"role":"user","content":std::mem::take(&mut images)}));
            }
            if let Some(native) = &m.native {
                history.push(native.clone());
                continue;
            }
            let role = if m.role == "thread" { "user" } else { &m.role };
            let mut value = json!({"role":role,"content":m.text});
            if let Some(id) = &m.call_id {
                value["tool_call_id"] = json!(id);
            }
            if !m.calls.is_empty() {
                value["tool_calls"] = json!(m
                    .calls
                    .iter()
                    .map(|c| json!({"id":c.id,"type":"function",
                    "function":{"name":c.name,"arguments":c.arguments.to_string()}}))
                    .collect::<Vec<_>>());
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
        let mut body = json!({"model":ctx.model.model,"messages":history,
            "tools":tools.into_iter().map(|t|json!({"type":"function","function":t})).collect::<Vec<_>>()});
        body[&ctx.model.output_limit_key] = json!(ctx.max_output);
        body
    }

    fn parse(&self, value: &Value) -> Result<ParsedCompletion> {
        let u = &value["usage"];
        let count = |key: &str| u[key].as_u64().unwrap_or(0);
        let choice = &value["choices"][0];
        let native = &choice["message"];
        if !native.is_object() {
            bail!("Provider response has no assistant message");
        }
        let mut message = Message::text("assistant", content_text(&native["content"]));
        message.native = Some(native.clone());
        // DeepSeek, Kimi and others return their reasoning as plain text here.
        message.thinking = native["reasoning_content"].as_str().unwrap_or("").trim().into();
        if let Some(calls) = native["tool_calls"].as_array() {
            for c in calls {
                let f = &c["function"];
                let arguments = f["arguments"].as_str().unwrap_or("{}");
                message.calls.push(ToolCall {
                    id: c["id"].as_str().context("Missing tool call id")?.into(),
                    name: f["name"].as_str().context("Missing tool name")?.into(),
                    arguments: serde_json::from_str(arguments).unwrap_or(json!(arguments)),
                });
            }
        }
        Ok(ParsedCompletion {
            message,
            usage: Usage {
                input: count("prompt_tokens"),
                cached: u["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or_else(|| count("prompt_cache_hit_tokens")),
                written: u["prompt_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
                output: count("completion_tokens"),
                reasoning: u["completion_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
                ..Usage::default()
            },
            truncated: choice["finish_reason"] == "length",
        })
    }

    fn apply_native_level(&self, body: &mut Value, level: &str) {
        body["reasoning_effort"] = json!(level);
    }

    fn forbid_tools(&self, body: &mut Value) {
        body["tool_choice"] = json!("none");
    }
}
