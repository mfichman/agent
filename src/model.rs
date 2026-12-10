mod anthropic;
mod errors;
mod gemini;
mod openai;
mod responses;

pub use errors::{
    backoff_jitter_seed, classify_provider_error, out_of_credits, parse_retry_after_text, provider_message,
    retry_backoff, OutOfCredits, ProviderError, ProviderErrorKind, MAX_PROVIDER_ATTEMPTS,
};

use crate::protocol::{Message, ModelInfo, Usage, EFFORTS};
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
    /// Total context window in tokens, for token-aware compaction. `None`
    /// falls back to the conservative per-API default in
    /// [`Model::context_budget`]; set it explicitly for models whose window
    /// differs (long-context tiers, smaller hosted variants, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u32>,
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

    /// Context window used for token-aware compaction: the profile's
    /// explicit `context_tokens` when set, otherwise a conservative
    /// per-API default (deliberately below the largest advertised windows,
    /// so compaction triggers before a provider rejects a request).
    pub fn context_budget(&self) -> u32 {
        self.context_tokens.unwrap_or(match self.api {
            Api::Openai => 128_000,
            Api::Anthropic => 200_000,
            Api::Responses => 256_000,
            Api::Gemini => 1_000_000,
        })
    }

    /// The provider's own reasoning setting for a thinking level. `None` means this model has no
    /// reasoning control, so the harness does the thinking.
    ///
    /// An explicit `thinking` map in the profile wins outright (a level it
    /// omits means "no native control at that level"). Otherwise the
    /// documented default table below applies; every non-`max` effort is
    /// passed through unchanged and only the top level is translated:
    ///
    /// | API | Models | `max` becomes | Notes |
    /// |---|---|---|---|
    /// | Anthropic | Claude 4.6+ (not `-4-0`/`-4-1`/`-4-5`, not `claude-3*`, not `*-4-2025*`) | `max` | Adaptive thinking; older models take no levels. |
    /// | Responses | `muse-wonder-*`, `muse-ember-*`, exactly `muse-spark-1.3` | `max` | Meta's top tier. |
    /// | Responses | everything else | `xhigh` | OpenAI-style effort scale. |
    /// | Gemini | everything | `high` | |
    /// | OpenAI (chat) | everything | — | No reasoning control; profiles opt in via `thinking`. |
    ///
    /// Prefer explicit `thinking` data in profiles (see the Muse profiles
    /// in `config.example.toml`); this table is only the fallback for
    /// discovered models and profiles that omit it.
    pub fn native_level(&self, effort: &str) -> Option<String> {
        if !EFFORTS.contains(&effort) {
            return None;
        }
        if let Some(names) = &self.thinking {
            return names.get(effort).cloned();
        }
        // Default table: `Some(top)` = native control with `max` mapped to
        // `top`; `None` = no native control at any level.
        let top = match self.api {
            Api::Anthropic => {
                // Adaptive thinking arrived with Claude 4.6; older models take neither it nor these levels.
                if ["claude-3", "-4-0", "-4-1", "-4-5", "-4-2025"].iter().any(|old| self.model.contains(old))
                {
                    return None;
                }
                Some("max")
            }
            Api::Responses => Some(
                if self.model.starts_with("muse-wonder-")
                    || self.model.starts_with("muse-ember-")
                    || self.model == "muse-spark-1.3"
                {
                    "max"
                } else {
                    "xhigh"
                },
            ),
            Api::Gemini => Some("high"),
            // Chat-completion servers mostly lack a reasoning control; profiles opt in with `thinking`.
            Api::Openai => None,
        }?;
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

/// Everything a per-API translator needs to build one request body.
/// `messages` are already history-transformed by [`HttpModel::history`].
pub(crate) struct BuildContext<'a> {
    pub model: &'a Model,
    pub system: &'a str,
    pub messages: &'a [Message],
    pub max_output: u32,
}

/// A parsed provider response before pricing: parsing is per-API, costing
/// (in [`HttpModel::decode`]) is shared.
pub(crate) struct ParsedCompletion {
    pub message: Message,
    pub usage: Usage,
    pub truncated: bool,
}

/// Per-API request-building/response-parsing, one implementation per API
/// format in the `model::*` submodules. `HttpModel` owns the shared parts
/// (history transform, options/cache-key/reasoning application, HTTP,
/// error classification, pricing) and dispatches through this trait.
pub(crate) trait ProviderTranslator {
    fn build(&self, ctx: &BuildContext<'_>) -> Value;
    fn parse(&self, value: &Value) -> Result<ParsedCompletion>;
    /// The provider's own reasoning setting for a native level.
    fn apply_native_level(&self, body: &mut Value, level: &str);
    /// Forbid tool calls (harness thinking passes); APIs without a switch
    /// leave the body untouched.
    fn forbid_tools(&self, body: &mut Value);
}

fn translator(api: &Api) -> &'static dyn ProviderTranslator {
    match api {
        Api::Openai => &openai::Translator,
        Api::Anthropic => &anthropic::Translator,
        Api::Responses => &responses::Translator,
        Api::Gemini => &gemini::Translator,
    }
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
        let max_output = self.model.max_output_tokens.unwrap_or(self.max_output).min(self.max_output);
        let ctx = BuildContext { model: &self.model, system, messages: &messages, max_output };
        let mut body = translator(&self.model.api).build(&ctx);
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
        // The thread's level wins over any reasoning setting in `options`.
        if let Some(level) = self.model.native_level(&self.effort) {
            translator(&self.model.api).apply_native_level(&mut body, &level);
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
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut bytes = Vec::new();
        response.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
        if !status.is_success() {
            let body = String::from_utf8_lossy(&bytes);
            // Structured classification first (status + provider error
            // fields, Retry-After from header or body); keyword matching
            // inside the classifier is only a last-resort fallback.
            return Err(classify_provider_error(status.as_u16(), &body, retry_after.as_deref()).into());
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
        let ParsedCompletion { mut message, mut usage, truncated } =
            translator(&self.model.api).parse(&value)?;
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
        translator(&self.model.api).forbid_tools(&mut body);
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
                context_tokens: None,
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
