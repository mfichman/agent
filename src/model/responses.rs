//! OpenAI Responses translator (also used by Meta's Responses-compatible API).
use super::{add_thinking, content_text, BuildContext, ParsedCompletion, ProviderTranslator};
use crate::protocol::{Message, ToolCall, Usage};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub struct Translator;

impl ProviderTranslator for Translator {
    fn build(&self, ctx: &BuildContext<'_>) -> Value {
        let tools = crate::tools::definitions();
        let mut input = vec![json!({"role":"developer","content":ctx.system})];
        for message in ctx.messages {
            if let Some(native) = message.native.as_ref().and_then(Value::as_array) {
                input.extend(native.iter().cloned());
            } else if message.role == "tool" {
                let output = match &message.image {
                    Some(image) => json!([
                        {"type":"input_text","text":message.text},
                        {"type":"input_image","image_url":image.data_url(),"detail":"auto"}
                    ]),
                    None => json!(message.text),
                };
                input.push(json!({"type":"function_call_output","call_id":message.call_id,"output":output}));
            } else {
                input.push(json!({"role":if message.role=="thread" {"user"} else {&message.role},"content":message.text}));
            }
        }
        json!({"model":ctx.model.model,"input":input,"store":false,"include":["reasoning.encrypted_content"],"max_output_tokens":ctx.max_output,
            "tools":tools.into_iter().map(|mut tool|{tool["type"]=json!("function");tool["strict"]=json!(false);tool}).collect::<Vec<_>>()})
    }

    fn parse(&self, value: &Value) -> Result<ParsedCompletion> {
        let u = &value["usage"];
        let count = |key: &str| u[key].as_u64().unwrap_or(0);
        let items = value["output"].as_array().context("Provider response has no output items")?;
        let mut message = Message::text("assistant", "");
        message.native = Some(json!(items));
        for item in items {
            match item["type"].as_str() {
                Some("message" | "model_output") => message.text.push_str(&content_text(&item["content"])),
                Some("reasoning" | "thought") => {
                    for part in item["summary"].as_array().into_iter().flatten() {
                        add_thinking(&mut message, part["text"].as_str().unwrap_or(""));
                    }
                }
                Some("function_call") => {
                    let arguments = &item["arguments"];
                    message.calls.push(ToolCall {
                        id: item["call_id"].as_str().context("Missing function call ID")?.into(),
                        name: item["name"].as_str().context("Missing function name")?.into(),
                        arguments: if let Some(text) = arguments.as_str() {
                            serde_json::from_str(text).unwrap_or(json!(text))
                        } else {
                            arguments.clone()
                        },
                    });
                }
                _ => {}
            }
        }
        Ok(ParsedCompletion {
            message,
            usage: Usage {
                input: count("input_tokens"),
                cached: u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                written: u["input_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
                output: count("output_tokens"),
                reasoning: u["output_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
                ..Usage::default()
            },
            truncated: value["status"] == "incomplete",
        })
    }

    fn apply_native_level(&self, body: &mut Value, level: &str) {
        body["reasoning"]["effort"] = json!(level);
        if body["reasoning"]["summary"].is_null() {
            body["reasoning"]["summary"] = json!("auto");
        }
    }

    fn forbid_tools(&self, body: &mut Value) {
        body["tool_choice"] = json!("none");
    }
}
