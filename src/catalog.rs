use crate::model::{authorize, Api, LongContext, Model, Rates};
use anyhow::{bail, Context, Result};
use reqwest::{blocking::Client, Url};
use serde_json::Value;
use std::{collections::HashSet, io::Read, time::Duration};

const PROVIDERS: [(&str, &str); 8] = [
    ("openai", "sol"),
    ("anthropic", "opus"),
    ("google", "carbon"),
    ("deepseek", "deepseek"),
    ("moonshotai", "kimi"),
    ("zai", "glm"),
    ("mistral", "mistral"),
    ("meta", "muse"),
];

pub fn merge(configured: &[Model], cached: Vec<Model>) -> Vec<Model> {
    let mut models = configured.to_vec();
    for model in cached {
        if !models.iter().any(|m| m.name == model.name) {
            models.push(model);
        }
    }
    models
}

/// `key` finds a provider's API key by its environment variable name.
pub fn refresh(
    configured: &[Model],
    previous: &[Model],
    key: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<Model>> {
    let defaults: crate::server::Config = toml::from_str(include_str!("../config.example.toml"))?;
    let sources: Vec<_> = PROVIDERS
        .iter()
        .filter_map(|(provider, profile)| {
            let default = defaults.models.iter().find(|m| m.name == *profile)?;
            let seed = configured
                .iter()
                .find(|m| m.endpoint == default.endpoint && m.api == default.api)
                .unwrap_or(default);
            key(&seed.key_env).map(|key| (*provider, seed, key))
        })
        .collect();
    if sources.is_empty() {
        return Ok(previous.to_vec());
    }
    let http = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    // This public feed fills capability/pricing gaps; credentials never accompany it.
    let metadata = http
        .get("https://models.dev/api.json")
        .send()
        .map_err(anyhow::Error::from)
        .and_then(read_json)
        .unwrap_or_else(|error| {
            eprintln!("Public model metadata: {error:#}");
            Value::Null
        });
    let mut models = previous.to_vec();
    for (provider, seed, key) in sources {
        let listed = match list(&http, &Model { key: Some(key), ..seed.clone() }) {
            Ok(models) => models,
            Err(error) => {
                eprintln!("Model discovery ({provider}): {error:#}; using public metadata");
                let Some(fallback) = metadata[provider]["models"].as_object() else {
                    continue;
                };
                fallback.values().cloned().collect()
            }
        };
        update(&mut models, configured, provider, seed, &listed, &metadata[provider]["models"]);
    }
    Ok(models)
}

fn read_json(response: reqwest::blocking::Response) -> Result<Value> {
    let mut bytes = Vec::new();
    response.error_for_status()?.take(32 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 32 * 1024 * 1024 {
        bail!("Model catalogue exceeds 32 MiB");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

fn list(http: &Client, model: &Model) -> Result<Vec<Value>> {
    let suffix = match model.api {
        Api::Openai => "/chat/completions",
        Api::Responses => "/responses",
        Api::Anthropic => "/messages",
        Api::Gemini => "/interactions",
    };
    let base = model.endpoint.strip_suffix(suffix).context("Cannot determine model-list endpoint")?;
    let mut url = Url::parse(&format!("{base}/models"))?;
    match model.api {
        Api::Anthropic => {
            url.query_pairs_mut().append_pair("limit", "1000");
        }
        Api::Gemini => {
            url.query_pairs_mut().append_pair("pageSize", "1000");
        }
        _ => {}
    }
    let base = url.clone();
    let mut models = Vec::new();
    let mut cursors = HashSet::new();
    for _ in 0..20 {
        let value = read_json(authorize(model, http.get(url.clone()))?.send()?)?;
        models.extend(
            value
                .as_array()
                .or_else(|| value["data"].as_array())
                .or_else(|| value["models"].as_array())
                .context("Provider omitted model list")?
                .iter()
                .cloned(),
        );
        let cursor = value["nextPageToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| ("pageToken", s.to_owned()))
            .or_else(|| {
                (value["has_more"] == true).then(|| {
                    let key = if matches!(model.api, Api::Anthropic) { "after_id" } else { "after" };
                    (
                        key,
                        value["last_id"]
                            .as_str()
                            .or_else(|| models.last()?.get("id")?.as_str())
                            .unwrap_or("")
                            .to_owned(),
                    )
                })
            });
        let Some((key, cursor)) = cursor else {
            return Ok(models);
        };
        if cursor.is_empty() || !cursors.insert(cursor.clone()) {
            bail!("Invalid model-list pagination");
        }
        url = base.clone();
        url.query_pairs_mut().append_pair(key, &cursor);
    }
    bail!("Model list exceeds 20 pages")
}

fn update(
    models: &mut Vec<Model>,
    configured: &[Model],
    provider: &str,
    seed: &Model,
    listed: &[Value],
    metadata: &Value,
) {
    for entry in listed {
        let Some(id) = entry["id"].as_str().or_else(|| entry["name"].as_str()) else {
            continue;
        };
        let id = id.strip_prefix("models/").unwrap_or(id);
        if id.is_empty() || id.len() > 256 || id.to_lowercase().contains("grok") {
            continue;
        }
        let meta = &metadata[id];
        if !tool_model(entry, meta, id) {
            continue;
        }
        let exact =
            configured.iter().find(|m| m.endpoint == seed.endpoint && m.api == seed.api && m.model == id);
        let mut model = exact.unwrap_or(seed).clone();
        if exact.is_none() {
            model.name = format!("{provider}/{id}");
            let name = entry["display_name"]
                .as_str()
                .or_else(|| entry["displayName"].as_str())
                .or_else(|| meta["name"].as_str())
                .unwrap_or(id);
            model.label = format!("{} / {name}", seed.label.split(" / ").next().unwrap_or(provider));
            model.model = id.into();
            model.rates = None;
            model.long_context = None;
            model.max_output_tokens = None;
            // A discovered model does not inherit the seed profile's context
            // window or explicit thinking levels: both are filled from
            // metadata below, or fall back to the per-API defaults and the
            // documented native-level table for this model id.
            model.context_tokens = None;
            model.thinking = None;
            model.options.clear();
        }
        if model.rates.is_none() {
            model.rates = rates(&meta["cost"]);
            model.long_context = meta["cost"]["tiers"].as_array().into_iter().flatten().find_map(|tier| {
                (tier["tier"]["type"] == "context")
                    .then(|| {
                        Some(LongContext { threshold: tier["tier"]["size"].as_u64()?, rates: rates(tier)? })
                    })
                    .flatten()
            });
        }
        if model.context_tokens.is_none() {
            model.context_tokens = meta["limit"]["context"]
                .as_u64()
                .or_else(|| entry["context_length"].as_u64())
                .or_else(|| entry["max_context_length"].as_u64())
                .or_else(|| entry["input_token_limit"].as_u64())
                .filter(|n| *n > 0)
                .and_then(|n| u32::try_from(n).ok());
        }
        model.max_output_tokens = entry["max_output_tokens"]
            .as_u64()
            .or_else(|| entry["max_tokens"].as_u64())
            .or_else(|| entry["outputTokenLimit"].as_u64())
            .or_else(|| meta["limit"]["output"].as_u64())
            .filter(|n| *n > 0)
            .and_then(|n| u32::try_from(n).ok())
            .or(model.max_output_tokens);
        if let Some(old) = models.iter_mut().find(|m| m.name == model.name) {
            *old = model;
        } else {
            models.push(model);
        }
    }
}

fn tool_model(entry: &Value, meta: &Value, id: &str) -> bool {
    for value in [entry, meta] {
        if value["tool_call"] == false
            || value["capabilities"]["function_calling"] == false
            || value["lifecycle"] == "retired"
            || value["archived"] == true
        {
            return false;
        }
        if let Some(kind) = value["type"].as_str() {
            if !["chat", "model", "base", "fine-tuned"].contains(&kind) {
                return false;
            }
        }
        if let Some(output) =
            value["modalities"]["output"].as_array().or_else(|| value["output_modalities"].as_array())
        {
            if !output.iter().any(|v| v == "text") {
                return false;
            }
        }
    }
    if let Some(methods) = entry["supportedGenerationMethods"].as_array() {
        if !methods.iter().any(|m| m == "generateContent" || m == "interactions") {
            return false;
        }
    }
    let id = id.to_lowercase();
    ![
        "embedding",
        "embed-",
        "moderation",
        "image",
        "realtime",
        "audio",
        "transcrib",
        "tts",
        "whisper",
        "-live",
        "ocr",
        "sam-",
    ]
    .iter()
    .any(|kind| id.contains(kind))
}

fn rates(cost: &Value) -> Option<Rates> {
    let price = |key| -> Option<u64> {
        let rate = cost[key].as_f64()? * 1_000_000.0;
        (rate.is_finite() && (0.0..=1e15).contains(&rate)).then(|| rate.round() as u64)
    };
    let input = price("input")?;
    Some(Rates {
        input,
        output: price("output")?,
        cached: price("cache_read").unwrap_or(input),
        written: price("cache_write").unwrap_or(input),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        client::Agent,
        protocol::{Request, Response},
        server::{self, Config, Server},
        store::Store,
        wire::{Identity, RemoteAgent},
    };
    use serde_json::json;
    use std::{io::Write, net::TcpListener};

    #[test]
    fn meta_discovery_keeps_tool_models_and_their_own_limits_prices_and_reasoning() -> Result<()> {
        let config: Config = toml::from_str(include_str!("../config.example.toml"))?;
        let seed = config.models.iter().find(|m| m.name == "muse").unwrap();
        assert!(PROVIDERS.contains(&("meta", "muse")));
        let mut models = config.models.clone();
        let listed = [
            "muse-wonder-1.0",
            "muse-spark-1.3",
            "muse-spark-1.2",
            "muse-spark-1.1",
            "muse-spark-1.3-contributor",
            "muse-ember-1.0",
            "muse-ember-1.1",
            "muse-future",
            "muse-image-1.0",
            "muse-voice-transcribe-1.0",
            "sam-3.1",
        ]
        .map(|id| json!({"id":id,"object":"model","owned_by":"meta"}));
        let metadata = json!({"muse-ember-1.0":{"tool_call":true,"limit":{"output":524288},
        "cost":{"input":0.1,"output":0.5,"cache_read":0.004,"tiers":[
            {"input":0.3,"output":1.5,"cache_read":0.012,"tier":{"type":"context","size":200000}}
        ]}}});
        update(&mut models, &config.models, "meta", seed, &listed, &metadata);
        assert_eq!(models.len(), config.models.len() + 5);
        let model = |name: &str| models.iter().find(|m| m.name == name).unwrap();
        assert_eq!(model("muse").model, "muse-wonder-1.0");
        assert_eq!(model("muse").native_level("max").as_deref(), Some("max"));
        for id in ["muse-spark-1.2", "muse-spark-1.1", "muse-spark-1.3-contributor"] {
            let discovered = model(&format!("meta/{id}"));
            assert_eq!(discovered.endpoint, seed.endpoint);
            assert_eq!(discovered.key_env, "META_API_KEY");
            assert_eq!(discovered.native_level("max").as_deref(), Some("xhigh"));
            assert!(discovered.rates.is_none());
        }
        let ember = model("meta/muse-ember-1.0");
        assert_eq!(ember.rates.as_ref().unwrap().input, 100_000);
        assert_eq!(ember.long_context.as_ref().unwrap().threshold, 200_000);
        assert_eq!(ember.max_output_tokens, Some(524288));
        assert_eq!(ember.native_level("max").as_deref(), Some("max"));
        assert!(model("meta/muse-future").info().label.contains("price unknown"));
        Ok(())
    }

    #[test]
    fn new_models_are_selectable_over_websocket_and_survive_restarting_without_config_edits() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        server::init(directory.path())?;
        let config = Config::load(directory.path())?;
        let seed = &config.models[0];
        let mut models = config.models.clone();
        let metadata = json!({"future-model-9000":{"name":"Future Model","tool_call":true,"modalities":{"output":["text"]},
        "limit":{"output":2048},"cost":{"input":1.25,"output":5,"cache_read":0.125,"tiers":[
            {"input":2.5,"output":7.5,"tier":{"type":"context","size":100000}}
        ]}}});
        update(
            &mut models,
            &config.models,
            "openai",
            seed,
            &[
                json!({"id":"future-model-9000"}),
                json!({"id":"unpriced-new-model"}),
                json!({"id":"grok-future"}),
                json!({"id":"embedding-new"}),
                json!({"id":"non-tool","capabilities":{"function_calling":false}}),
                json!({"id":"retired","lifecycle":"retired"}),
            ],
            &metadata,
        );
        assert_eq!(models.len(), config.models.len() + 2);
        let discovered = models.iter().find(|m| m.name == "openai/future-model-9000").unwrap();
        assert_eq!(discovered.model, "future-model-9000");
        assert_eq!(discovered.max_output_tokens, Some(2048));
        assert!(discovered.options.is_empty());
        assert_eq!(discovered.rates.as_ref().unwrap().input, 1_250_000);
        assert_eq!(discovered.long_context.as_ref().unwrap().threshold, 100000);
        assert!(models.last().unwrap().info().label.contains("price unknown"));
        let mut store = Store::open(directory.path())?;
        store.cache_models(&models)?;
        store.create_project("project", project.path().to_str().unwrap())?;
        store.set_api_key("OPENAI_API_KEY", "test-key")?;
        let thread = store.create_thread(1, "task", "sol")?;
        drop(store);
        let daemon = Server::new(directory.path().into(), Config::load(directory.path())?)?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let profile = directory.path().join("test.client.toml");
        server::pair(
            directory.path(),
            Some("test"),
            &format!("ws://{}/rpc", listener.local_addr()?),
            Some(&profile),
            None,
        )?;
        let worker = std::thread::spawn(move || -> Result<()> {
            for _ in 0..2 {
                daemon.connection(listener.accept()?.0)?;
            }
            Ok(())
        });
        let mut client = RemoteAgent::new(Identity::load(&profile)?)?;
        let Response::Overview(overview) = client.call(&Request::List)? else {
            bail!("Expected model list");
        };
        assert!(overview.models.iter().any(|m| m.name == "openai/future-model-9000"));
        assert!(overview.providers.iter().any(|p| p.key_env == "OPENAI_API_KEY" && p.source == "saved"));
        let Response::Thread(view) =
            client.call(&Request::SetModel { thread, model: "openai/future-model-9000".into() })?
        else {
            bail!("Expected thread");
        };
        assert_eq!(view.thread.model, "openai/future-model-9000");
        worker.join().unwrap()?;
        Ok(())
    }

    #[test]
    fn provider_lists_follow_pagination_for_all_api_formats() -> Result<()> {
        for api in [Api::Openai, Api::Responses, Api::Anthropic, Api::Gemini] {
            let gemini = api == Api::Gemini;
            let anthropic = api == Api::Anthropic;
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let address = listener.local_addr()?;
            let worker = std::thread::spawn(move || -> Result<()> {
                for page in 0..2 {
                    let (mut socket, _) = listener.accept()?;
                    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                    let mut header = Vec::new();
                    while !header.ends_with(b"\r\n\r\n") {
                        let mut byte = [0];
                        socket.read_exact(&mut byte)?;
                        header.push(byte[0]);
                    }
                    let header = String::from_utf8(header)?;
                    assert!(header.starts_with("GET /v1/models"));
                    if page == 1 {
                        assert!(header.contains(if gemini {
                            "pageToken=next"
                        } else if anthropic {
                            "after_id=first"
                        } else {
                            "after=first"
                        }));
                    }
                    let body = if gemini {
                        if page == 0 {
                            json!({"models":[{"name":"models/first"}],"nextPageToken":"next"})
                        } else {
                            json!({"models":[{"name":"models/second"}]})
                        }
                    } else {
                        json!({"data":[{"id":if page==0 {"first"} else {"second"}}],"has_more":page==0,"last_id":"first"})
                    };
                    let body = body.to_string();
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
                }
                Ok(())
            });
            let config: Config = toml::from_str(include_str!("../config.example.toml"))?;
            let mut seed = config.models[0].clone();
            seed.endpoint = format!(
                "http://{address}/v1{}",
                match api {
                    Api::Openai => "/chat/completions",
                    Api::Responses => "/responses",
                    Api::Anthropic => "/messages",
                    Api::Gemini => "/interactions",
                }
            );
            seed.api = api;
            seed.key_env.clear();
            let models = list(&Client::builder().timeout(Duration::from_secs(5)).build()?, &seed)?;
            assert_eq!(models.len(), 2);
            worker.join().unwrap()?;
        }
        assert!(!tool_model(&json!({"supportedGenerationMethods":["embedContent"]}), &Value::Null, "model"));
        assert!(!tool_model(&Value::Null, &json!({"type":"realtime"}), "model"));
        Ok(())
    }
}
