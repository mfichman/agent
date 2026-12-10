//! Google Gemini Interactions.
use super::{add_thinking, arguments, content_text, ApiFormat, Completion};
use crate::protocol::{Message, Role, ToolCall, Usage};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub(super) struct Format;

impl ApiFormat for Format {
    fn build(&self, model: &str, system: &str, messages: &[Message], max_output: u32) -> Value {
        let mut input = Vec::new();
        for message in messages {
            if let Some(native) = message.native.as_ref().and_then(Value::as_array) {
                input.extend(native.iter().cloned());
            } else if message.role == Role::Tool {
                let call =
                    messages.iter().flat_map(|m| &m.calls).find(|c| Some(&c.id) == message.call_id.as_ref());
                let mut result = vec![json!({"type":"text","text":message.text})];
                if let Some(image) = &message.image {
                    result.push(
                        json!({"type":"image","mime_type":image.mime_type,"data":image.base64.as_ref()}),
                    );
                }
                let name = call.map_or("", |c| c.name.as_str());
                input.push(
                    json!({"type":"function_result","name":name,"call_id":message.call_id,"result":result}),
                );
            } else {
                let kind = if message.role == Role::Assistant { "model_output" } else { "user_input" };
                input.push(json!({"type":kind,"content":[{"type":"text","text":message.text}]}));
            }
        }
        let tools = crate::tools::definitions().into_iter().map(|mut tool| {
            tool["type"] = json!("function");
            tool
        });
        json!({"model":model,"system_instruction":system,"input":input,"store":false,
        "generation_config":{"max_output_tokens":max_output},"tools":tools.collect::<Vec<_>>()})
    }

    fn parse(&self, value: &Value) -> Result<Completion> {
        let u = &value["usage"];
        let count = |key: &str| u[key].as_u64().unwrap_or(0);
        let items = value["steps"].as_array().context("Provider response has no output items")?;
        let mut message = Message::text(Role::Assistant, "");
        message.native = Some(json!(items));
        for item in items {
            match item["type"].as_str() {
                Some("message" | "model_output") => message.text.push_str(&content_text(&item["content"])),
                Some("reasoning" | "thought") => {
                    for part in item["summary"].as_array().into_iter().flatten() {
                        add_thinking(&mut message, part["text"].as_str().unwrap_or(""));
                    }
                }
                Some("function_call") => message.calls.push(ToolCall {
                    id: item["id"].as_str().context("Missing function call ID")?.into(),
                    name: item["name"].as_str().context("Missing function name")?.into(),
                    arguments: arguments(&item["arguments"]),
                }),
                _ => {}
            }
        }
        let usage = Usage {
            input: count("total_input_tokens"),
            cached: count("total_cached_tokens"),
            output: count("total_output_tokens") + count("total_thought_tokens"),
            reasoning: count("total_thought_tokens"),
            ..Usage::default()
        };
        Ok(Completion { message, usage, truncated: value["status"] == "incomplete" })
    }

    fn reasoning(&self, body: &mut Value, level: &str) {
        body["generation_config"]["thinking_level"] = json!(level);
    }
}
