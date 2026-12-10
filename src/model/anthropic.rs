//! Anthropic Messages.
use super::{add_thinking, ApiFormat, Completion};
use crate::protocol::{Message, Role, ToolCall, Usage};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub(super) struct Format;

impl ApiFormat for Format {
    fn build(&self, model: &str, system: &str, messages: &[Message], max_output: u32) -> Value {
        let mut history: Vec<Value> = Vec::new();
        for m in messages {
            let (role, content) = if m.role == Role::Tool {
                let content = match &m.image {
                    Some(image) => json!([
                        {"type":"text","text":m.text},
                        {"type":"image","source":{"type":"base64","media_type":image.mime_type,"data":image.base64.as_ref()}}
                    ]),
                    None => json!(m.text),
                };
                ("user", json!([{"type":"tool_result","tool_use_id":m.call_id,"content":content}]))
            } else if let Some(native) = &m.native {
                (m.role.as_str(), native.clone())
            } else {
                let role = if m.role == Role::Thread { "user" } else { m.role.as_str() };
                (role, json!([{"type":"text","text":m.text}]))
            };
            // Consecutive turns from the same role merge into one message.
            if let Some(last) = history.last_mut().filter(|v| v["role"] == role) {
                last["content"].as_array_mut().unwrap().extend(content.as_array().unwrap().iter().cloned());
            } else {
                history.push(json!({"role":role,"content":content}));
            }
        }
        // Claude caches only what a request marks: the system prompt, which every request
        // shares, and the end of the conversation, which the next request starts with.
        let cache = json!({"type":"ephemeral"});
        let blocks = history.last_mut().and_then(|m| m["content"].as_array_mut());
        let last = blocks.and_then(|blocks| {
            blocks
                .iter_mut()
                .rev()
                .find(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        });
        if let Some(block) = last {
            block["cache_control"] = cache.clone();
        }
        let system = json!([{"type":"text","text":system,"cache_control":cache}]);
        let tools = crate::tools::definitions()
            .into_iter()
            .map(|t| json!({"name":t["name"],"description":t["description"],"input_schema":t["parameters"]}));
        json!({"model":model,"system":system,"messages":history,"max_tokens":max_output,"tools":tools.collect::<Vec<_>>()})
    }

    fn parse(&self, value: &Value) -> Result<Completion> {
        let u = &value["usage"];
        let count = |key: &str| u[key].as_u64().unwrap_or(0);
        let content = value["content"].as_array().context("Provider response has no content")?;
        let mut message = Message::text(Role::Assistant, "");
        message.native = Some(json!(content));
        for block in content {
            match block["type"].as_str() {
                Some("text") => message.text.push_str(block["text"].as_str().unwrap_or("")),
                Some("thinking") => add_thinking(&mut message, block["thinking"].as_str().unwrap_or("")),
                Some("tool_use") => message.calls.push(ToolCall {
                    id: block["id"].as_str().context("Missing tool id")?.into(),
                    name: block["name"].as_str().context("Missing tool name")?.into(),
                    arguments: block["input"].clone(),
                }),
                _ => {}
            }
        }
        let (cached, written) = (count("cache_read_input_tokens"), count("cache_creation_input_tokens"));
        let usage = Usage {
            input: count("input_tokens") + cached + written,
            cached,
            written,
            output: count("output_tokens"),
            ..Usage::default()
        };
        Ok(Completion { message, usage, truncated: value["stop_reason"] == "max_tokens" })
    }

    fn reasoning(&self, body: &mut Value, level: &str) {
        body["thinking"] = json!({"type":"adaptive","display":"summarized"});
        body["output_config"]["effort"] = json!(level);
    }
}
