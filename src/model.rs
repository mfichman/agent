mod anthropic;
mod gemini;
mod openai;
mod responses;

use crate::protocol::{Effort, Message, ModelInfo, Role, Usage};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashSet, io::Read, time::Duration};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Api {
    Openai,
    Anthropic,
    Responses,
    Gemini,
}

/// A model provider: where its API lives and which variable holds its key.
pub struct ProviderConfig {
    /// The provider's name in models.dev metadata and in model names such as `openai/gpt-6.2-sol`.
    pub id: &'static str,
    pub name: &'static str,
    pub api: Api,
    pub endpoint: &'static str,
    pub key_env: &'static str,
}

#[rustfmt::skip]
pub const PROVIDERS: [ProviderConfig; 8] = [
    p("openai",     "OpenAI",    Api::Responses, "OPENAI_API_KEY",    "https://api.openai.com/v1/responses"),
    p("anthropic",  "Anthropic", Api::Anthropic, "ANTHROPIC_API_KEY", "https://api.anthropic.com/v1/messages"),
    p("google",     "Google",    Api::Gemini,    "GEMINI_API_KEY",    "https://generativelanguage.googleapis.com/v1beta/interactions"),
    p("deepseek",   "DeepSeek",  Api::Responses, "DEEPSEEK_API_KEY",  "https://api.deepseek.com/responses"),
    p("moonshotai", "Moonshot",  Api::Openai,    "MOONSHOT_API_KEY",  "https://api.moonshot.ai/v1/chat/completions"),
    p("zai",        "Z.ai",      Api::Openai,    "ZAI_API_KEY",       "https://api.z.ai/api/paas/v4/chat/completions"),
    p("mistral",    "Mistral",   Api::Openai,    "MISTRAL_API_KEY",   "https://api.mistral.ai/v1/chat/completions"),
    p("meta",       "Meta",      Api::Responses, "META_API_KEY",      "https://api.meta.ai/v1/responses"),
];

const fn p(
    id: &'static str,
    name: &'static str,
    api: Api,
    key_env: &'static str,
    endpoint: &'static str,
) -> ProviderConfig {
    ProviderConfig { id, name, api, endpoint, key_env }
}

/// A discovered model. Its name is `provider/model-id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Model {
    pub name: String,
    pub label: String,
    pub provider: String,
    pub model: String,
    pub rates: Option<Rates>,
    pub long_context: Option<LongContext>,
    pub max_output_tokens: Option<u32>,
    /// Total context window in tokens; `None` uses a conservative per-API default.
    pub context_tokens: Option<u32>,
    /// Replaces the provider's endpoint. Discovery never sets it; tests use it for a local fake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LongContext {
    pub threshold: u64,
    pub rates: Rates,
}

impl Model {
    pub fn provider(&self) -> &'static ProviderConfig {
        PROVIDERS.iter().find(|p| p.id == self.provider).expect("Model has a known provider")

    }

    pub fn rates_for(&self, usage: &Usage) -> Option<&Rates> {
        let long = self.long_context.as_ref().filter(|long| usage.input > long.threshold);
        long.map(|long| &long.rates).or(self.rates.as_ref())
    }

    pub fn info(&self) -> ModelInfo {
        let unknown = if self.rates.is_none() { " (price unknown)" } else { "" };
        ModelInfo { name: self.name.clone(), label: format!("{}{unknown}", self.label) }
    }

    /// Context window for compaction, deliberately below the largest advertised windows.
    pub fn context_budget(&self) -> u32 {
        self.context_tokens.unwrap_or(match self.provider().api {
            Api::Openai => 128_000,
            Api::Anthropic => 200_000,
            Api::Responses => 256_000,
            Api::Gemini => 1_000_000,
        })
    }

    /// The provider's reasoning setting for a thinking level. Levels pass through unchanged
    /// except `max`, which becomes the provider's top setting; `None` means no control.
    pub fn native_level(&self, effort: Effort) -> Option<String> {
        let top = match self.provider().api {
            // Adaptive thinking arrived with Claude 4.6; older models take no levels.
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
            Api::Openai => return None,
        };
        Some(if effort == Effort::Max { top } else { effort.as_str() }.into())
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

/// One provider API's request and reply format, implemented once per API in `model::*`.
/// `HttpModel` does everything the APIs share: history, caching, HTTP, errors, and pricing.
trait ApiFormat: Sync {
    fn build(&self, model: &str, system: &str, messages: &[Message], tools: &[Value], max: u32) -> Value;
    fn parse(&self, value: &Value) -> Result<Completion>;
    /// Sets the API's own reasoning setting for a native thinking level.
    fn reasoning(&self, body: &mut Value, level: &str);
}

impl Api {
    fn format(&self) -> &'static dyn ApiFormat {
        match self {
            Api::Openai => &openai::Format,
            Api::Anthropic => &anthropic::Format,
            Api::Responses => &responses::Format,
            Api::Gemini => &gemini::Format,
        }
    }
}

pub struct Completion {
    pub message: Message,
    pub usage: Usage,
    pub truncated: bool,
}

pub trait ModelProvider {
    fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion>;

    fn review(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        self.complete(system, messages)
    }
}

/// Retains the prompt format for conversations with old standalone thoughts.
const AFTER_THOUGHT: &str = "(The message above is your own thinking, not a reply to the user. Continue.)";

pub struct HttpModel {
    pub model: Model,
    /// The provider's API key, when one is set.
    pub key: Option<String>,
    pub max_output: u32,
    pub effort: Effort,
    /// Names the conversation for the provider's cache, such as `thread-12`.
    pub cache_key: String,
    pub tools: std::sync::Arc<[Value]>,
}

impl HttpModel {
    /// Rewrites history this model cannot replay natively, such as another model's tool calls.
    fn history(&self, messages: &[Message]) -> Vec<Message> {
        let mut calls = HashSet::new();
        messages
            .iter()
            .filter(|m| !matches!(m.role, Role::Notice | Role::Fallback))
            .flat_map(|message| match message.role {
                Role::Thought => vec![
                    Message::text(Role::Assistant, message.text.clone()),
                    Message::text(Role::User, AFTER_THOUGHT),
                ],
                // Historical excerpts are assistant-side context, never a user or system turn.
                Role::Checkpoint => vec![Message::text(Role::Assistant, &message.text)],
                _ => vec![message.clone()],
            })
            .map(|mut message| {
                message.native = message
                    .native
                    .as_ref()
                    .filter(|native| native["model"] == self.model.name)
                    .map(|native| native["data"].clone());
                // Another model's reasoning cannot be replayed, but its summary can, as notes.
                if message.native.is_none() && !message.thinking.is_empty() {
                    message.text =
                        format!("(My reasoning, summarized: {})\n\n{}", message.thinking, message.text);
                }
                message.thinking.clear();
                if message.role == Role::Assistant {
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
                let known_call = message.call_id.as_ref().is_some_and(|id| calls.contains(id));
                if message.role == Role::Tool && !known_call {
                    message.role = Role::Assistant;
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
        let max = self.model.max_output_tokens.unwrap_or(self.max_output).min(self.max_output);
        let (api, model) = (self.model.provider().api, &self.model.model);
        let mut body = api.format().build(model, system, &messages, &self.tools, max);
        // Routes this chat's requests to a server that already holds its cache.
        if self.model.provider == "openai" && !self.cache_key.is_empty() {
            body["prompt_cache_key"] = json!(self.cache_key);
        }
        if let Some(level) = self.model.native_level(self.effort) {
            api.format().reasoning(&mut body, &level);
        }
        body
    }

    fn post(&self, body: &Value, timeout: Duration) -> Result<Completion> {
        let provider = self.model.provider();
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout)
            .build()?;
        let key = self.key.as_deref().with_context(|| format!("Add a {} key in Settings", provider.name))?;
        let endpoint = self.model.endpoint.as_deref().unwrap_or(provider.endpoint);
        let response = authorize(provider, client.post(endpoint).json(body), key).send()?;
        let status = response.status();
        let retry_after = response.headers().get(reqwest::header::RETRY_AFTER).and_then(|v| v.to_str().ok());
        let retry_after = retry_after.and_then(|v| v.trim().parse().ok()).map(Duration::from_secs);
        let mut bytes = Vec::new();
        response.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if !status.is_success() {
            return Err(
                ProviderError::new(status.as_u16(), &String::from_utf8_lossy(&bytes), retry_after).into()
            );
        }
        if bytes.len() > 8 * 1024 * 1024 {
            bail!("Provider response exceeds 8 MiB");
        }
        self.decode(serde_json::from_slice(&bytes)?)
    }

    /// Reads a provider's reply and prices it.
    fn decode(&self, value: Value) -> Result<Completion> {
        if !value["usage"].is_object() {
            bail!("Provider omitted usage; this request's cost is unknown");
        }
        let mut completion = self.model.provider().api.format().parse(&value)?;
        let message = &mut completion.message;
        message.native = message.native.take().map(|data| json!({"model":self.model.name,"data":data}));
        match self.model.rates_for(&completion.usage) {
            Some(rates) => completion.usage.cost_nanousd = rates.cost(&completion.usage)?,
            None => completion.usage.unpriced_calls = 1,
        }
        Ok(completion)
    }
}

impl ModelProvider for HttpModel {
    fn complete(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        self.post(&self.body(system, messages), Duration::from_secs(600))
    }

    /// A short, tool-free call at low effort, for reviewing commands.
    fn review(&self, system: &str, messages: &[Message]) -> Result<Completion> {
        let reviewer = Self {
            model: self.model.clone(),
            key: self.key.clone(),
            max_output: self.max_output.min(1024),
            effort: Effort::Low,
            cache_key: String::new(),
            tools: self.tools.clone(),
        };
        let mut body = reviewer.body(system, messages);
        if let Some(fields) = body.as_object_mut() {
            for field in ["tools", "tool_choice"] {
                fields.remove(field);
            }
        }
        reviewer.post(&body, Duration::from_secs(30))
    }
}

pub(crate) fn authorize(
    provider: &ProviderConfig,
    request: reqwest::blocking::RequestBuilder,
    key: &str,
) -> reqwest::blocking::RequestBuilder {
    match provider.api {
        Api::Openai | Api::Responses => request.bearer_auth(key),
        Api::Anthropic => request.header("x-api-key", key).header("anthropic-version", "2023-06-01"),
        Api::Gemini => request.header("x-goog-api-key", key),
    }
}

/// An unsuccessful provider response.
#[derive(Clone, Debug)]
pub struct ProviderError {
    pub status: u16,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl ProviderError {
    fn new(status: u16, body: &str, retry_after: Option<Duration>) -> Self {
        let fields: Value = serde_json::from_str(body).unwrap_or_default();
        let fields = if fields["error"].is_object() { &fields["error"] } else { &fields };
        let message = fields["message"].as_str().or(fields["detail"].as_str()).map_or_else(
            || {
                let end = body.floor_char_boundary(300.min(body.len()));
                format!("{}{}", &body[..end], if end < body.len() { "\n[truncated]" } else { "" })
            },
            str::to_owned,
        );
        Self { status, message, retry_after }
    }

    /// Rate limits and server trouble are worth retrying; an empty account is not.
    pub fn is_retryable(&self) -> bool {
        let text = self.message.to_lowercase();
        let out_of_credits = ["quota", "credit", "billing", "balance"].iter().any(|word| text.contains(word));
        matches!(self.status, 408 | 425 | 429 | 500..) && !out_of_credits
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Provider {}: {}", self.status, self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Parses a tool call's arguments, which providers send as a JSON string or an object.
fn arguments(value: &Value) -> Value {
    match value.as_str() {
        Some(text) => serde_json::from_str(text).unwrap_or(json!(text)),
        None => value.clone(),
    }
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
mod tests;
