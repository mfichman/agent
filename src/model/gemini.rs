//! Google Gemini Interactions translator.
use super::{add_thinking, content_text, BuildContext, ParsedCompletion, ProviderTranslator};
use crate::protocol::{Message, ToolCall, Usage};
use anyhow::{Context, Result};
use serde_json::{json, Value};

pub struct Translator;

impl ProviderTranslator for Translator {
    fn build(&self, ctx: &BuildContext<'_>) -> Value {
        let tools = crate::tools::definitions();
        let mut input = Vec::new();
        for message in ctx.messages {
            if let Some(native) = message.native.as_ref().and_then(Value::as_array) {
                input.extend(native.iter().cloned());
            } else if message.role == "tool" {
                let name = ctx
                    .messages
                    .iter()
                    .flat_map(|m| &m.calls)
                    .find(|c| Some(&c.id) == message.call_id.as_ref())
                    .map(|c| c.name.as_str())
                    .unwrap_or("");
                let mut result = vec![json!({"type":"text","text":message.text})];
                if let Some(image) = &message.image {
                    result.push(
                        json!({"type":"image","mime_type":image.mime_type,"data":image.base64.as_ref()}),
                    );
                }
                input.push(
                    json!({"type":"function_result","name":name,"call_id":message.call_id,"result":result}),
                );
            } else {
                input.push(json!({"type":if message.role=="assistant" {"model_output"} else {"user_input"},"content":[{"type":"text","text":message.text}]}));
            }
        }
        json!({"model":ctx.model.model,"system_instruction":ctx.system,"input":input,"store":false,
            "generation_config":{"max_output_tokens":ctx.max_output},
            "tools":tools.into_iter().map(|mut tool|{tool["type"]=json!("function");tool}).collect::<Vec<_>>()})
    }

    fn parse(&self, value: &Value) -> Result<ParsedCompletion> {
        let u = &value["usage"];
        let count = |key: &str| u[key].as_u64().unwrap_or(0);
        let items = value["steps"].as_array().context("Provider response has no output items")?;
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
                        id: item["id"].as_str().context("Missing function call ID")?.into(),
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
                input: count("total_input_tokens"),
                cached: count("total_cached_tokens"),
                output: count("total_output_tokens") + count("total_thought_tokens"),
                reasoning: count("total_thought_tokens"),
                ..Usage::default()
            },
            truncated: value["status"] == "incomplete",
        })
    }

    fn apply_native_level(&self, body: &mut Value, level: &str) {
        body["generation_config"]["thinking_level"] = json!(level);
    }

    fn forbid_tools(&self, _body: &mut Value) {
        // The Gemini interactions API has no tool-choice switch; the agent
        // ignores calls made while thinking.
    }
}
