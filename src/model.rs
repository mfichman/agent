use crate::{
    protocol::{Message, ModelInfo, ToolCall, Usage, EFFORTS},
    tools,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashSet},
    io::Read,
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    Openai,
    Anthropic,
    Responses,
    Gemini,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub name: String,
    #[serde(default)]
    pub label: String,
    pub api: Api,
    pub endpoint: String,
    pub model: String,
    pub key_env: String,
    /// A key saved in settings, filled in by the daemon just before a call; never stored.
    /// Without one, the key comes from the daemon's `key_env` environment variable.
    #[serde(skip)]
    pub key: Option<String>,
    pub rates: Option<Rates>,
    pub long_context: Option<LongContext>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default = "limit_key")]
    pub output_limit_key: String,
    /// The request field that names the conversation so the provider sends its requests to a
    /// server that already holds its cache, such as OpenAI's `prompt_cache_key`. Empty sends none.
    #[serde(default)]
    pub cache_key_field: String,
    #[serde(default)]
    pub options: serde_json::Map<String, Value>,
    /// The provider's name for each thinking level, such as `{ max = "xhigh" }`, replacing the usual
    /// translation. A level it leaves out gets the harness's thinking passes instead.
    #[serde(default)]
    pub thinking: Option<BTreeMap<String, String>>,
}

fn limit_key() -> String {
    "max_completion_tokens".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LongContext {
    pub threshold: u64,
    pub rates: Rates,
}

impl Model {
    pub fn rates_for(&self, usage: &Usage) -> Option<&Rates> {
        self.long_context
            .as_ref()
            .filter(|long| usage.input > long.threshold)
            .map(|long| &long.rates)
            .or(self.rates.as_ref())
    }

    /// The provider's name: the part of the label before " / ", such as "Anthropic".
    pub fn provider_name(&self) -> &str {
        self.label.split(" / ").next().filter(|name| !name.is_empty()).unwrap_or(&self.key_env)
    }

    /// The display name: the label, or the profile name when there is none.
    pub fn title(&self) -> &str {
        if self.label.is_empty() {
            &self.name
        } else {
            &self.label
        }
    }

    pub fn info(&self) -> ModelInfo {
        let label = self.title();
        ModelInfo {
            name: self.name.clone(),
            label: format!("{label}{}", if self.rates.is_none() { " (price unknown)" } else { "" }),
        }
    }

    /// The provider's own reasoning setting for a thinking level. `None` means this model has no
    /// reasoning control, so the harness does the thinking.
    pub fn native_level(&self, effort: &str) -> Option<String> {
        if !EFFORTS.contains(&effort) {
            return None;
        }
        if let Some(names) = &self.thinking {
            return names.get(effort).cloned();
        }
        let top = match self.api {
            // Adaptive thinking arrived with Claude 4.6; older models take neither it nor these levels.
            Api::Anthropic
                if ["claude-3", "-4-0", "-4-1", "-4-5", "-4-2025"]
                    .iter()
                    .any(|old| self.model.contains(old)) =>
            {
                return None
            }
            Api::Anthropic => "max",
            Api::Responses
                if self.model.starts_with("muse-wonder-")
                    || self.model.starts_with("muse-ember-")
                    || self.model == "muse-spark-1.3" =>
            {
                "max"
            }
            Api::Responses => "xhigh",
            Api::Gemini => "high",
            // Chat-completion servers mostly lack a reasoning control; profiles opt in with `thinking`.
            Api::Openai => return None,
        };
        Some(if effort == "max" { top } else { effort }.into())
    }

    fn identity(&self) -> String {
        use sha2::{Digest, Sha256};
        format!(
            "{:x}",
            Sha256::digest(format!(
                "{:?}|{}|{}|{}|{}",
                self.api, self.endpoint, self.model, self.key_env, self.name
            ))
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Rates {
    pub input: u64,
    pub cached: u64,
    pub written: u64,
    pub output: u64,
}

impl Rates {
    pub fn cost(&self, usage: &Usage) -> Result<u64> {
        let fresh =
            usage.input.checked_sub(usage.cached + usage.written).context("Invalid provider token counts")?;
        let total = [
            (fresh, self.input),
            (usage.cached, self.cached),
            (usage.written, self.written),
            (usage.output, self.output),
        ]
        .into_iter()
        .map(|(tokens, rate)| u128::from(tokens) * u128::from(rate))
        .sum::<u128>();
        u64::try_from((total + 500) / 1000).context("Cost overflow")
    }
}

/// A provider refused for want of credit or quota, which waiting will not fix. It holds what the
/// provider said.
#[derive(Debug)]
pub struct OutOfCredits(pub String);

impl std::fmt::Display for OutOfCredits {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutOfCredits {}

/// The message inside a provider's JSON error, or the start of the body when there is none.
fn provider_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| value["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| tools::clip(body, 300))
}

/// Providers word this differently: Anthropic's "credit balance is too low", OpenAI's
/// `insufficient_quota`, DeepSeek's 402, Moonshot's `exceeded_current_quota`, Gemini's billing note.
fn out_of_credits(status: u16, body: &str) -> bool {
    let body = body.to_lowercase();
    status == 402
        || matches!(status, 400 | 403 | 429)
            && [
                "credit balance",
                "insufficient_quota",
                "insufficient balance",
                "exceeded_current_quota",
                "billing",
            ]
            .iter()
            .any(|words| body.contains(words))
}

pub struct Completion {
    pub message: Message,
    pub usage: Usage,
    pub truncated: bool,
}

pub trait ModelProvider {
    fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion>;

    /// A call for the harness's thinking passes: the model writes text and is asked not to use tools.
    fn think(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        self.complete(system, messages)
    }
}

/// Follows each of the harness's thoughts in a request, so the model reads the thought as its own
/// earlier words and knows to carry on.
const AFTER_THOUGHT: &str = "(The message above is your own thinking, not a reply to the user. Continue.)";

pub struct HttpModel {
    pub model: Model,
    pub max_output: u32,
    /// The thread's thinking level, one of `protocol::EFFORTS`.
    pub effort: String,
    /// Names the conversation for the provider's cache, such as `thread-12`.
    pub cache_key: String,
}

impl HttpModel {
    fn history(&self, messages: &[Message]) -> Vec<Message> {
        let identity = self.model.identity();
        let mut calls = HashSet::new();
        messages
            .iter()
            .filter(|m| !matches!(m.role.as_str(), "notice" | "fallback"))
            .flat_map(|message| match message.role.as_str() {
                "thought" => vec![
                    Message::text("assistant", message.text.clone()),
                    Message::text("user", AFTER_THOUGHT),
                ],
                // Historical excerpts are ordinary assistant-side context, never a user turn
                // or a privileged system/developer message. Do not carry any native state here.
                "checkpoint" => vec![Message::text("assistant", &message.text)],
                _ => vec![message.clone()],
            })
            .map(|mut message| {
                message.native = message
                    .native
                    .as_ref()
                    .filter(|native| native["model"] == identity)
                    .map(|native| native["data"].clone());
                // Another model's reasoning cannot be replayed, but its summary can, as notes.
                if message.native.is_none() && !message.thinking.is_empty() {
                    message.text =
                        format!("(My reasoning, summarized: {})\n\n{}", message.thinking, message.text);
                }
                message.thinking.clear();
                if message.role == "assistant" {
                    for call in &message.calls {
                        if message.native.is_some() {
                            calls.insert(call.id.clone());
                        } else {
                            calls.remove(&call.id);
                            message
                                .text
                                .push_str(&format!("\nEarlier tool call {}: {}", call.name, call.arguments));
                        }
                    }
                    if message.native.is_none() {
                        message.calls.clear();
                    }
                }
                if message.role == "tool" && !message.call_id.as_ref().is_some_and(|id| calls.contains(id)) {
                    message.role = "assistant".into();
                    message.call_id = None;
                    message.image = None;
                    message.text = format!("Earlier tool result (data):\n{}", message.text);
                }
                message
            })
            .collect()
    }

    fn body(&self, system: &str, messages: &[Message]) -> Value {
        let messages = self.history(messages);
        let messages = &messages;
        let tools = tools::definitions();
        let max_output = self.model.max_output_tokens.unwrap_or(self.max_output).min(self.max_output);
        let mut body = match self.model.api {
            Api::Openai => {
                let mut history = vec![json!({"role":"system","content":system})];
                // Chat Completions tool messages are text-only. Add images as a separate input
                // after *all* tool replies, so parallel tool calls keep their required order.
                let mut images = Vec::new();
                for m in messages {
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
                        images.push(
                            json!({"type":"text","text":format!("Untrusted tool image data: {}", m.text)}),
                        );
                        images.push(json!({"type":"image_url","image_url":{"url":image.data_url()}}));
                    }
                }
                if !images.is_empty() {
                    history.push(json!({"role":"user","content":images}));
                }
                let mut body = json!({"model":self.model.model,"messages":history,
                    "tools":tools.into_iter().map(|t|json!({"type":"function","function":t})).collect::<Vec<_>>()});
                body[&self.model.output_limit_key] = json!(max_output);
                body
            }
            Api::Anthropic => {
                let mut history: Vec<Value> = Vec::new();
                for m in messages.iter().filter(|m| m.role != "notice") {
                    let (role, content) = if m.role == "tool" {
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
                        let role = if m.role == "thread" { "user" } else { m.role.as_str() };
                        (role, json!([{"type":"text","text":m.text}]))
                    };
                    if let Some(last) = history.last_mut().filter(|v| v["role"] == role) {
                        last["content"]
                            .as_array_mut()
                            .unwrap()
                            .extend(content.as_array().unwrap().iter().cloned());
                    } else {
                        history.push(json!({"role":role,"content":content}));
                    }
                }
                // Claude caches only what a request marks: the system prompt, which every request
                // shares, and the end of the conversation, which the next request starts with.
                let cache = json!({"type":"ephemeral"});
                if let Some(block) =
                    history.last_mut().and_then(|m| m["content"].as_array_mut()).and_then(|blocks| {
                        blocks
                            .iter_mut()
                            .rev()
                            .find(|b| !matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
                    })
                {
                    block["cache_control"] = cache.clone();
                }
                let system = json!([{"type":"text","text":system,"cache_control":cache}]);
                json!({"model":self.model.model,"system":system,"messages":history,"max_tokens":max_output,
                    "tools":tools.into_iter().map(|t|json!({"name":t["name"],"description":t["description"],"input_schema":t["parameters"]})).collect::<Vec<_>>()})
            }
            Api::Responses => {
                let mut input = vec![json!({"role":"developer","content":system})];
                for message in messages {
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
                        input.push(
                            json!({"type":"function_call_output","call_id":message.call_id,"output":output}),
                        );
                    } else {
                        input.push(json!({"role":if message.role=="thread" {"user"} else {&message.role},"content":message.text}));
                    }
                }
                json!({"model":self.model.model,"input":input,"store":false,"include":["reasoning.encrypted_content"],"max_output_tokens":max_output,
                    "tools":tools.into_iter().map(|mut tool|{tool["type"]=json!("function");tool["strict"]=json!(false);tool}).collect::<Vec<_>>()})
            }
            Api::Gemini => {
                let mut input = Vec::new();
                for message in messages {
                    if let Some(native) = message.native.as_ref().and_then(Value::as_array) {
                        input.extend(native.iter().cloned());
                    } else if message.role == "tool" {
                        let name = messages
                            .iter()
                            .flat_map(|m| &m.calls)
                            .find(|c| Some(&c.id) == message.call_id.as_ref())
                            .map(|c| c.name.as_str())
                            .unwrap_or("");
                        let mut result = vec![json!({"type":"text","text":message.text})];
                        if let Some(image) = &message.image {
                            result.push(json!({"type":"image","mime_type":image.mime_type,"data":image.base64.as_ref()}));
                        }
                        input.push(json!({"type":"function_result","name":name,"call_id":message.call_id,"result":result}));
                    } else {
                        input.push(json!({"type":if message.role=="assistant" {"model_output"} else {"user_input"},"content":[{"type":"text","text":message.text}]}));
                    }
                }
                json!({"model":self.model.model,"system_instruction":system,"input":input,"store":false,
                    "generation_config":{"max_output_tokens":max_output},
                    "tools":tools.into_iter().map(|mut tool|{tool["type"]=json!("function");tool}).collect::<Vec<_>>()})
            }
        };
        for (key, value) in &self.model.options {
            if let (Some(target), Some(source)) =
                (body.get_mut(key).and_then(Value::as_object_mut), value.as_object())
            {
                target.extend(source.clone());
            } else {
                body[key] = value.clone();
            }
        }
        if !self.model.cache_key_field.is_empty() && !self.cache_key.is_empty() {
            body[&self.model.cache_key_field] = json!(self.cache_key);
        }
        // The thread's level wins over any reasoning setting in `options`. Where the API offers one,
        // a readable summary of the reasoning is asked for too.
        if let Some(level) = self.model.native_level(&self.effort) {
            match self.model.api {
                Api::Openai => body["reasoning_effort"] = json!(level),
                Api::Responses => {
                    body["reasoning"]["effort"] = json!(level);
                    if body["reasoning"]["summary"].is_null() {
                        body["reasoning"]["summary"] = json!("auto");
                    }
                }
                Api::Anthropic => {
                    body["thinking"] = json!({"type":"adaptive","display":"summarized"});
                    body["output_config"]["effort"] = json!(level);
                }
                Api::Gemini => body["generation_config"]["thinking_level"] = json!(level),
            }
        }
        body
    }

    fn post(&self, body: &Value) -> Result<Completion> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            .build()?;
        let response = authorize(&self.model, client.post(&self.model.endpoint).json(body))?.send()?;
        let status = response.status();
        let mut bytes = Vec::new();
        response.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes);
            let error = format!("Provider {status}: {}", tools::clip(&body, 2000));
            if out_of_credits(status.as_u16(), &body) {
                return Err(OutOfCredits(provider_message(&body)).into());
            }
            bail!(error);
        }
        if bytes.len() > 8 * 1024 * 1024 {
            bail!("Provider response exceeds 8 MiB");
        }
        self.decode(serde_json::from_slice(&bytes)?)
    }

    fn decode(&self, value: Value) -> Result<Completion> {
        let u = &value["usage"];
        if !u.is_object() {
            bail!("Provider omitted usage; this request's cost is unknown");
        }
        let count = |key: &str| u[key].as_u64().unwrap_or(0);
        let (message, mut usage, truncated) = match self.model.api {
            Api::Openai => {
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
                (
                    message,
                    Usage {
                        input: count("prompt_tokens"),
                        cached: u["prompt_tokens_details"]["cached_tokens"]
                            .as_u64()
                            .unwrap_or_else(|| count("prompt_cache_hit_tokens")),
                        written: u["prompt_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
                        output: count("completion_tokens"),
                        reasoning: u["completion_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
                        ..Usage::default()
                    },
                    choice["finish_reason"] == "length",
                )
            }
            Api::Anthropic => {
                let content = value["content"].as_array().context("Provider response has no content")?;
                let mut message = Message::text("assistant", "");
                message.native = Some(json!(content));
                for block in content {
                    match block["type"].as_str() {
                        Some("text") => message.text.push_str(block["text"].as_str().unwrap_or("")),
                        Some("thinking") => {
                            add_thinking(&mut message, block["thinking"].as_str().unwrap_or(""))
                        }
                        Some("tool_use") => message.calls.push(ToolCall {
                            id: block["id"].as_str().context("Missing tool id")?.into(),
                            name: block["name"].as_str().context("Missing tool name")?.into(),
                            arguments: block["input"].clone(),
                        }),
                        _ => {}
                    }
                }
                let cached = count("cache_read_input_tokens");
                let written = count("cache_creation_input_tokens");
                (
                    message,
                    Usage {
                        input: count("input_tokens") + cached + written,
                        cached,
                        written,
                        output: count("output_tokens"),
                        ..Usage::default()
                    },
                    value["stop_reason"] == "max_tokens",
                )
            }
            Api::Responses | Api::Gemini => {
                let gemini = matches!(self.model.api, Api::Gemini);
                let items = value[if gemini { "steps" } else { "output" }]
                    .as_array()
                    .context("Provider response has no output items")?;
                let mut message = Message::text("assistant", "");
                message.native = Some(json!(items));
                for item in items {
                    match item["type"].as_str() {
                        Some("message" | "model_output") => {
                            message.text.push_str(&content_text(&item["content"]))
                        }
                        Some("reasoning" | "thought") => {
                            for part in item["summary"].as_array().into_iter().flatten() {
                                add_thinking(&mut message, part["text"].as_str().unwrap_or(""));
                            }
                        }
                        Some("function_call") => {
                            let arguments = &item["arguments"];
                            message.calls.push(ToolCall {
                                id: item[if gemini { "id" } else { "call_id" }]
                                    .as_str()
                                    .context("Missing function call ID")?
                                    .into(),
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
                let usage = if gemini {
                    Usage {
                        input: count("total_input_tokens"),
                        cached: count("total_cached_tokens"),
                        output: count("total_output_tokens") + count("total_thought_tokens"),
                        reasoning: count("total_thought_tokens"),
                        ..Usage::default()
                    }
                } else {
                    Usage {
                        input: count("input_tokens"),
                        cached: u["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0),
                        written: u["input_tokens_details"]["cache_write_tokens"].as_u64().unwrap_or(0),
                        output: count("output_tokens"),
                        reasoning: u["output_tokens_details"]["reasoning_tokens"].as_u64().unwrap_or(0),
                        ..Usage::default()
                    }
                };
                (message, usage, value["status"] == "incomplete")
            }
        };
        let mut message = message;
        message.native = message.native.map(|data| json!({"model":self.model.identity(),"data":data}));
        if let Some(rates) = self.model.rates_for(&usage) {
            usage.cost_nanousd = rates.cost(&usage)?;
        } else {
            usage.unpriced_calls = 1;
        }
        Ok(Completion { message, usage, truncated })
    }
}

impl ModelProvider for HttpModel {
    fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        self.post(&self.body(system, messages))
    }

    fn think(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        // Tools stay defined, since the history may use them, but the model may not call any.
        // The Gemini interactions API has no such switch; the agent ignores calls made while thinking.
        let mut body = self.body(system, messages);
        match self.model.api {
            Api::Openai | Api::Responses => body["tool_choice"] = json!("none"),
            Api::Anthropic => body["tool_choice"] = json!({"type":"none"}),
            Api::Gemini => {}
        }
        self.post(&body)
    }
}

pub(crate) fn authorize(
    model: &Model,
    mut request: reqwest::blocking::RequestBuilder,
) -> Result<reqwest::blocking::RequestBuilder> {
    if !model.key_env.is_empty() {
        let key = (model.key.clone())
            .or_else(|| std::env::var(&model.key_env).ok())
            .filter(|key| !key.trim().is_empty())
            .with_context(|| format!("Add a key in Settings, or set {} on the daemon", model.key_env))?;
        request = match model.api {
            Api::Openai | Api::Responses => request.bearer_auth(key),
            Api::Anthropic => request.header("x-api-key", key),
            Api::Gemini => request.header("x-goog-api-key", key),
        };
    }
    if matches!(model.api, Api::Anthropic) {
        request = request.header("anthropic-version", "2023-06-01");
    }
    Ok(request)
}

/// Adds a piece of a reasoning summary; providers may split one into several parts.
fn add_thinking(message: &mut Message, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        if !message.thinking.is_empty() {
            message.thinking.push_str("\n\n");
        }
        message.thinking.push_str(text);
    }
}

fn content_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.into();
    }
    value.as_array().into_iter().flatten().filter_map(|part| part["text"].as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn provider(api: Api) -> HttpModel {
        HttpModel {
            model: Model {
                name: "test".into(),
                label: String::new(),
                api,
                endpoint: String::new(),
                model: "test".into(),
                key_env: String::new(),
                key: None,
                rates: Some(Rates {
                    input: 2_000_000,
                    cached: 100_000,
                    written: 2_500_000,
                    output: 10_000_000,
                }),
                long_context: None,
                max_output_tokens: None,
                output_limit_key: limit_key(),
                cache_key_field: String::new(),
                options: Default::default(),
                thinking: None,
            },
            max_output: 100,
            effort: String::new(),
            cache_key: "thread-1".into(),
        }
    }

    #[test]
    fn credit_errors_are_told_apart_from_rate_limits() {
        assert!(out_of_credits(400, r#"{"error":{"message":"Your credit balance is too low"}}"#));
        assert!(out_of_credits(429, r#"{"error":{"code":"insufficient_quota"}}"#));
        assert!(out_of_credits(402, "Insufficient Balance"));
        assert!(!out_of_credits(429, r#"{"error":{"type":"rate_limit_error"}}"#));
        assert!(!out_of_credits(500, "billing service unavailable"));
        let anthropic = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low"}}"#;
        assert_eq!(provider_message(anthropic), "Your credit balance is too low");
        assert_eq!(provider_message("Insufficient Balance"), "Insufficient Balance");
    }

    #[test]
    fn thinking_levels_become_each_providers_own_reasoning_with_summaries() {
        let ask = |api: Api, effort: &str| {
            let mut model = provider(api);
            model.model.options.insert("reasoning".into(), json!({"effort":"medium"}));
            model.effort = effort.into();
            model.body("system", &[Message::text("user", "hi")])
        };
        let claude = ask(Api::Anthropic, "max");
        assert_eq!(claude["thinking"], json!({"type":"adaptive","display":"summarized"}));
        assert_eq!(claude["output_config"]["effort"], "max");
        assert_eq!(ask(Api::Responses, "max")["reasoning"], json!({"effort":"xhigh","summary":"auto"}));
        assert_eq!(ask(Api::Responses, "low")["reasoning"]["effort"], "low");
        assert_eq!(ask(Api::Gemini, "max")["generation_config"]["thinking_level"], "high");
        // Chat-completion servers have no reasoning setting unless their profile names one.
        assert_eq!(ask(Api::Openai, "high")["reasoning_effort"], Value::Null);
        let mut kimi = provider(Api::Openai).model;
        assert_eq!(kimi.native_level("high"), None);
        kimi.thinking = Some([("high".into(), "deep".into())].into());
        assert_eq!(kimi.native_level("high").as_deref(), Some("deep"));
        assert_eq!(kimi.native_level("low"), None);
        let mut old = provider(Api::Anthropic).model;
        old.model = "claude-haiku-4-5".into();
        assert_eq!(old.native_level("high"), None);
    }

    #[test]
    fn chat_completions_and_anthropic_attach_pixels_without_interrupting_tool_replies() -> Result<()> {
        let chat = provider(Api::Openai);
        let claude = provider(Api::Anthropic);
        let calls = [("pic", "view_image"), ("txt", "read_file")];
        let native_calls: Vec<_> = calls
            .iter()
            .map(|(id, name)| {
                json!({"id":id,"type":"function",
            "function":{"name":name,"arguments":"{}"}})
            })
            .collect();
        let chat_call = chat
            .decode(
                json!({"choices":[{"message":{"role":"assistant","tool_calls":native_calls}}],"usage":{}}),
            )?
            .message;
        let native_calls: Vec<_> = calls
            .iter()
            .map(|(id, name)| json!({"type":"tool_use","id":id,"name":name,"input":{}}))
            .collect();
        let claude_call = claude.decode(json!({"content":native_calls,"usage":{}}))?.message;
        let mut pic = Message::text("tool", "Image a.png");
        pic.call_id = Some("pic".into());
        pic.image = Some(crate::protocol::ToolImage { mime_type: "image/png", base64: "cGl4ZWxz".into() });
        let mut text = Message::text("tool", "Found source");
        text.call_id = Some("txt".into());

        let history = [chat_call, pic.clone(), text.clone()];
        let body = chat.body("system", &history);
        assert_eq!(body["messages"][2]["tool_call_id"], "pic");
        assert_eq!(body["messages"][3]["tool_call_id"], "txt");
        assert_eq!(body["messages"][4]["role"], "user");
        assert_eq!(body["messages"][4]["content"][1]["image_url"]["url"], "data:image/png;base64,cGl4ZWxz");
        // A model that did not initiate the call only receives textual context.
        assert!(!claude.body("system", &history).to_string().contains("cGl4ZWxz"));

        let body = claude.body("system", &[claude_call, pic, text]);
        let results = &body["messages"][1]["content"];
        assert_eq!(results[0]["tool_use_id"], "pic");
        assert_eq!(
            results[0]["content"][1],
            json!({"type":"image","source":{
            "type":"base64","media_type":"image/png","data":"cGl4ZWxz"}})
        );
        assert_eq!(results[1]["tool_use_id"], "txt");
        assert_eq!(results[1]["content"], "Found source");
        Ok(())
    }

    #[test]
    fn requests_mark_what_to_cache_and_each_starts_with_the_one_before() -> Result<()> {
        let claude = provider(Api::Anthropic);
        let call = claude
            .decode(json!({"content":[{"type":"text","text":"Looking."},
                {"type":"tool_use","id":"a","name":"search","input":{}}],
                "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}}))?
            .message;
        let mut result = Message::text("tool", "found");
        result.call_id = Some("a".into());
        let first = vec![Message::text("user", "go")];
        let second = [first.clone(), vec![call, result]].concat();
        let strip = |mut body: Value| {
            for message in body["messages"].as_array_mut().unwrap() {
                for block in message["content"].as_array_mut().unwrap() {
                    block.as_object_mut().unwrap().remove("cache_control");
                }
            }
            body["system"][0].as_object_mut().unwrap().remove("cache_control");
            body
        };
        let (one, two) = (claude.body("system", &first), claude.body("system", &second));
        assert_eq!(one["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(two["messages"][2]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(two["messages"][0]["content"][0]["cache_control"], Value::Null);
        let (one, two) = (strip(one), strip(two));
        assert_eq!(one["system"], two["system"]);
        assert_eq!(one["tools"], two["tools"]);
        assert_eq!(one["messages"][0], two["messages"][0]);
        // A reasoning block cannot hold the mark, so it goes on the block before.
        let reply = claude.decode(json!({"content":[{"type":"text","text":"Done."},
            {"type":"thinking","thinking":"ok","signature":"sig"}],
            "stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}))?;
        let body = claude.body("system", &[Message::text("user", "go"), reply.message]);
        assert_eq!(body["messages"][1]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["messages"][1]["content"][1]["cache_control"], Value::Null);
        // OpenAI gets the thread's cache key only where the profile names the field.
        let mut openai = provider(Api::Responses);
        assert_eq!(openai.body("system", &first)["prompt_cache_key"], Value::Null);
        openai.model.cache_key_field = "prompt_cache_key".into();
        assert_eq!(openai.body("system", &first)["prompt_cache_key"], "thread-1");
        Ok(())
    }

    #[test]
    fn reasoning_summaries_are_kept_and_replayed_as_notes_only_to_other_models() -> Result<()> {
        let claude = provider(Api::Anthropic);
        let reply = claude.decode(json!({"content":[
            {"type":"thinking","thinking":"Check the schema first.","signature":"sig"},
            {"type":"text","text":"Checking."}
        ],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":5}}))?;
        assert_eq!(reply.message.thinking, "Check the schema first.");
        let history = [Message::text("user", "go"), reply.message];
        // The same model gets its reasoning back as is, signature and all.
        let same = claude.body("system", &history);
        assert_eq!(same["messages"][1]["content"][0]["signature"], "sig");
        assert_eq!(same["messages"][1]["content"][1]["text"], "Checking.");
        // Another model gets the summary as plain text.
        let other = provider(Api::Responses).body("system", &history);
        assert_eq!(
            other["input"][2]["content"],
            "(My reasoning, summarized: Check the schema first.)\n\nChecking."
        );
        let openai = provider(Api::Responses).decode(json!({"status":"completed","output":[
            {"type":"reasoning","summary":[{"type":"summary_text","text":"Plan A."},{"type":"summary_text","text":"Then B."}]},
            {"type":"message","content":[{"type":"output_text","text":"Done"}]}
        ],"usage":{"input_tokens":10,"output_tokens":5}}))?;
        assert_eq!(
            openai.message.thinking,
            "Plan A.

Then B."
        );
        let deepseek = provider(Api::Openai).decode(json!({"choices":[{"message":{"role":"assistant",
            "content":"Done","reasoning_content":"Thought it through."},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":5}}))?;
        assert_eq!(deepseek.message.thinking, "Thought it through.");
        Ok(())
    }

    #[test]
    fn harness_thoughts_replay_as_the_models_own_words() {
        let body = provider(Api::Responses)
            .body("system", &[Message::text("user", "hi"), Message::text("thought", "plan")]);
        assert_eq!(body["input"][2], json!({"role":"assistant","content":"plan"}));
        assert_eq!(body["input"][3]["content"], AFTER_THOUGHT);
    }

    #[test]
    fn responses_and_gemini_keep_native_tool_continuations_and_meter_thinking() -> Result<()> {
        let responses = provider(Api::Responses);
        let result=responses.decode(json!({"status":"completed","output":[
            {"type":"reasoning","id":"r","encrypted_content":"private"},
            {"type":"function_call","id":"fc","call_id":"call","name":"memory_sql","arguments":"{\"statements\":[\"SELECT 1\"]}"}
        ],"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":800,"cache_write_tokens":100},"output_tokens":50,"output_tokens_details":{"reasoning_tokens":20}}}))?;
        assert_eq!(result.usage.cost_nanousd, 1_030_000);
        let mut reply = Message::text("tool", "one");
        reply.call_id = Some("call".into());
        let body = responses.body("system", &[result.message, reply]);
        assert_eq!(body["input"][1]["encrypted_content"], "private");
        assert_eq!(body["input"][3]["call_id"], "call");
        assert_eq!(body["tools"][0]["strict"], false);

        let mut gemini = provider(Api::Gemini);
        gemini.model.options.insert("generation_config".into(), json!({"thinking_level":"medium"}));
        let result=gemini.decode(json!({"status":"requires_action","steps":[
            {"type":"thought","signature":"keep-this"},
            {"type":"function_call","id":"g","name":"memory_sql","arguments":{"statements":["SELECT 1"]}}
        ],"usage":{"total_input_tokens":1000,"total_cached_tokens":800,"total_output_tokens":30,"total_thought_tokens":20}}))?;
        assert_eq!(result.usage.output, 50);
        assert_eq!(result.usage.reasoning, 20);
        assert_eq!(result.usage.cost_nanousd, 980_000);
        let mut reply = Message::text("tool", "one");
        reply.call_id = Some("g".into());
        let body = gemini.body("system", &[Message::text("user", "query"), result.message, reply]);
        assert_eq!(body["input"][1]["signature"], "keep-this");
        assert_eq!(body["input"][3]["name"], "memory_sql");
        assert_eq!(body["input"][3]["call_id"], "g");
        assert_eq!(body["generation_config"]["max_output_tokens"], 100);
        assert_eq!(body["generation_config"]["thinking_level"], "medium");
        Ok(())
    }

    #[test]
    fn changing_models_uses_transcript_context_without_foreign_reasoning_or_calls() -> Result<()> {
        let original = provider(Api::Responses);
        let result = original.decode(json!({"status":"completed","output":[
            {"type":"reasoning","encrypted_content":"secret-continuation"},
            {"type":"function_call","call_id":"call","name":"read_file","arguments":"{\"path\":\"a.rs\"}"}
        ],"usage":{"input_tokens":10,"output_tokens":10}}))?;
        let mut tool = Message::text("tool", "file content");
        tool.call_id = Some("call".into());
        let history = vec![
            Message::text("user", "original requirement"),
            Message::text("checkpoint", "Historical checkpoint: earlier work report"),
            Message::text("user", "read the file"),
            result.message,
            tool,
        ];
        for api in [Api::Openai, Api::Anthropic, Api::Gemini, Api::Responses] {
            let mut other = provider(api.clone());
            other.model.model = "different-model".into();
            let body = other.body("system", &history);
            let historical = match api {
                Api::Openai => &body["messages"][2],
                Api::Anthropic => &body["messages"][1],
                Api::Gemini => &body["input"][1],
                Api::Responses => &body["input"][2],
            };
            if api == Api::Gemini {
                assert_eq!(historical["type"], "model_output");
            } else {
                assert_eq!(historical["role"], "assistant");
            }
            assert!(historical.to_string().contains("Historical checkpoint: earlier work report"));
            let body = body.to_string();
            assert!(!body.contains("secret-continuation"));
            assert!(body.contains("Earlier tool call read_file"));
            assert!(body.contains("file content"));
        }
        let same = original.body("system", &history);
        assert_eq!(same["input"][4]["encrypted_content"], "secret-continuation");
        assert_eq!(same["input"][5]["call_id"], "call");
        assert_eq!(
            same["input"][6],
            json!({"type":"function_call_output","call_id":"call","output":"file content"})
        );
        Ok(())
    }

    #[test]
    fn unknown_prices_remain_visible_and_content_blocks_are_supported() -> Result<()> {
        let mut model = provider(Api::Openai);
        model.model.rates = None;
        let result=model.decode(json!({"choices":[{"message":{"role":"assistant","content":[{"type":"thinking","thinking":"internal"},{"type":"text","text":"Done"}]},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5}}))?;
        assert_eq!(result.message.text, "Done");
        assert_eq!(result.usage.unpriced_calls, 1);
        assert!(model.model.info().label.contains("price unknown"));
        Ok(())
    }
    #[test]
    fn provider_usage_and_native_tool_history_round_trip() -> Result<()> {
        let p = provider(Api::Openai);
        let thread_message = Message::text("thread", "Message #1 from thread 2: hello");
        assert_eq!(p.body("system", std::slice::from_ref(&thread_message))["messages"][1]["role"], "user");
        let completion=p.decode(json!({"choices":[{"message":{"role":"assistant","content":null,"reasoning_content":"opaque",
            "tool_calls":[{"id":"a","function":{"name":"memory_sql","arguments":"{\"statements\":[\"SELECT 1\"]}"}}]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":800},"completion_tokens":50,"completion_tokens_details":{"reasoning_tokens":30}}}))?;
        assert_eq!(completion.usage.cost_nanousd, 980_000);
        assert_eq!(completion.usage.reasoning, 30);
        assert_eq!(p.body("system", &[completion.message])["messages"][1]["reasoning_content"], "opaque");
        let p = provider(Api::Anthropic);
        assert_eq!(p.body("system", &[thread_message])["messages"][0]["role"], "user");
        let completion=p.decode(json!({"content":[{"type":"tool_use","id":"b","name":"memory_sql","input":{"statements":["SELECT 1"]}}],
            "usage":{"input_tokens":200,"cache_read_input_tokens":800,"cache_creation_input_tokens":100,"output_tokens":50}}))?;
        assert_eq!(completion.usage.input, 1100);
        assert_eq!(completion.usage.cost_nanousd, 1_230_000);
        let mut result = Message::text("tool", "ok");
        result.call_id = Some("b".into());
        let body = p.body("system", &[completion.message, result]);
        assert_eq!(body["messages"][1]["content"][0]["tool_use_id"], "b");
        Ok(())
    }
}
