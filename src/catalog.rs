//! Model discovery: provider model lists plus public models.dev capability and price metadata.
use crate::model::{authorize, Api, LongContext, Model, ProviderConfig, Rates, PROVIDERS};
use anyhow::{bail, Context, Result};
use reqwest::{blocking::Client, Url};
use serde_json::Value;
use std::{collections::HashSet, io::Read, time::Duration};

/// Lists the models of every provider with a key. Providers without a key, or whose
/// discovery fails, keep their `previous` models. `key` finds a key by its variable name.
pub fn refresh(previous: &[Model], key: &dyn Fn(&str) -> Option<String>) -> Result<Vec<Model>> {
    let sources: Vec<_> = PROVIDERS.iter().filter_map(|p| Some((p, key(p.key_env)?))).collect();
    if sources.is_empty() {
        return Ok(previous.to_vec());
    }
    let http = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    // This public feed fills capability and pricing gaps; credentials never accompany it.
    let metadata =
        http.get("https://models.dev/api.json").send().map_err(anyhow::Error::from).and_then(read_json);
    let metadata = metadata.unwrap_or_else(|error| {
        eprintln!("Public model metadata: {error:#}");
        Value::Null
    });
    let mut models = previous.to_vec();
    for (provider, key) in sources {
        let meta = &metadata[provider.id]["models"];
        let listed = match list(&http, provider, &key) {
            Ok(models) => models,
            Err(error) => {
                eprintln!("Model discovery ({}): {error:#}; using public metadata", provider.id);
                let Some(fallback) = meta.as_object() else { continue };
                fallback.values().cloned().collect()
            }
        };
        models.retain(|m| m.provider != provider.id);
        models.extend(listed.iter().filter_map(|entry| discovered(provider, entry, meta)));
    }
    models.sort_by(|a, b| a.name.cmp(&b.name));
    models.dedup_by(|a, b| a.name == b.name);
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

fn list(http: &Client, provider: &ProviderConfig, key: &str) -> Result<Vec<Value>> {
    let base = provider.endpoint.rsplit_once('/').context("Cannot determine model-list endpoint")?.0;
    let base = base.strip_suffix("/chat").unwrap_or(base);
    let mut url = Url::parse(&format!("{base}/models"))?;
    match provider.api {
        Api::Anthropic => drop(url.query_pairs_mut().append_pair("limit", "1000")),
        Api::Gemini => drop(url.query_pairs_mut().append_pair("pageSize", "1000")),
        _ => {}
    }
    let base = url.clone();
    let mut models = Vec::new();
    let mut cursors = HashSet::new();
    for _ in 0..20 {
        let value = read_json(authorize(provider, http.get(url.clone()), key).send()?)?;
        let page = value.as_array().or(value["data"].as_array()).or(value["models"].as_array());
        models.extend(page.context("Provider omitted model list")?.iter().cloned());
        let cursor = value["nextPageToken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| ("pageToken", s.to_owned()))
            .or_else(|| {
                (value["has_more"] == true).then(|| {
                    let key = if provider.api == Api::Anthropic { "after_id" } else { "after" };
                    let last = value["last_id"].as_str().or_else(|| models.last()?.get("id")?.as_str());
                    (key, last.unwrap_or("").to_owned())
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

/// A model from a provider's list, if it can chat with tools.
fn discovered(provider: &ProviderConfig, entry: &Value, metadata: &Value) -> Option<Model> {
    let id = entry["id"].as_str().or_else(|| entry["name"].as_str())?;
    let id = id.strip_prefix("models/").unwrap_or(id);
    let meta = &metadata[id];
    if id.is_empty() || id.len() > 256 || id.to_lowercase().contains("grok") || !tool_model(entry, meta, id) {
        return None;
    }
    let label = entry["display_name"].as_str().or(entry["displayName"].as_str()).or(meta["name"].as_str());
    let limit = |value: Option<u64>| value.filter(|n| *n > 0).and_then(|n| u32::try_from(n).ok());
    let tiers = meta["cost"]["tiers"].as_array().into_iter().flatten();
    Some(Model {
        name: format!("{}/{id}", provider.id),
        label: format!("{} / {}", provider.name, label.unwrap_or(id)),
        provider: provider.id.into(),
        model: id.into(),
        rates: rates(&meta["cost"]),
        long_context: tiers.filter(|tier| tier["tier"]["type"] == "context").find_map(|tier| {
            Some(LongContext { threshold: tier["tier"]["size"].as_u64()?, rates: rates(tier)? })
        }),
        context_tokens: limit(
            meta["limit"]["context"]
                .as_u64()
                .or(entry["context_length"].as_u64())
                .or(entry["max_context_length"].as_u64())
                .or(entry["input_token_limit"].as_u64()),
        ),
        max_output_tokens: limit(
            entry["max_output_tokens"]
                .as_u64()
                .or(entry["max_tokens"].as_u64())
                .or(entry["outputTokenLimit"].as_u64())
                .or(meta["limit"]["output"].as_u64()),
        ),
        endpoint: None,
    })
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
mod tests;
