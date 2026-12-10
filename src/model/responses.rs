//! OpenAI Responses, also used by DeepSeek and Meta.
use super::{add_thinking, arguments, content_text, ApiFormat, Completion};
use crate::protocol::{Message, Role, ToolCall, Usage};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub(super) struct Format;

impl ApiFormat for Format {
    fn build(&self, model: &str, system: &str, messages: &[Message], max_output: u32) -> Value {
        let mut input = vec![json!({"role":"developer","content":system})];
        for message in messages {
            if let Some(native) = message.native.as_ref().and_then(Value::as_array) {
                input.extend(native.iter().cloned());
            } else if message.role == Role::Tool {
                let output = match &message.image {
                    Some(image) => json!([
                        {"type":"input_text","text":message.text},
                        {"type":"input_image","image_url":image.data_url(),"detail":"auto"}
                    ]),
                    None => json!(message.text),
                };
                input.push(json!({"type":"function_call_output","call_id":message.call_id,"output":output}));
            } else {
                let role = if message.role == Role::Thread { "user" } else { message.role.as_str() };
                input.push(json!({"role":role,"content":message.text}));
            }
        }
        let tools = crate::tools::definitions().into_iter().map(|mut tool| {
            tool["type"] = json!("function");
            tool["strict"] = json!(false);
            tool
        });
        json!({"model":model,"input":input,"store":false,"include":["reasoning.encrypted_content"],
        "max_output_tokens":max_output,"tools":tools.collect::<Vec<_>>()})
    }

    fn parse(&self, value: &Value) -> Result<Completion> {
        let u = &value["usage"];
        let items = value["output"].as_array().context("Provider response has no output items")?;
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
                    id: item["call_id"].as_str().context("Missing function call ID")?.into(),
                    name: item["name"].as_str().context("Missing function name")?.into(),
                    arguments: arguments(&item["arguments"]),
                }),
                _ => {}
            }
        }
        let usage = Usage {
            input: u["input_tokens"].as_u64().unwrap_or(0),
            cached: u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
            written: u["input_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
            output: u["output_tokens"].as_u64().unwrap_or(0),
            reasoning: u["output_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
            ..Usage::default()
        };
        Ok(Completion { message, usage, truncated: value["status"] == "incomplete" })
    }

    fn reasoning(&self, body: &mut Value, level: &str) {
        body["reasoning"] = json!({"effort":level,"summary":"auto"});
    }
}
