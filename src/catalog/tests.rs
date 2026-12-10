use super::*;
use crate::protocol::Effort;
use serde_json::json;
use std::{
    io::{Read, Write},
    net::TcpListener,
};

fn provider(id: &str) -> &'static ProviderConfig {
    PROVIDERS.iter().find(|p| p.id == id).unwrap()
}

#[test]
fn discovery_keeps_tool_models_with_their_limits_prices_and_reasoning() {
    let metadata = json!({"muse-ember-1.0":{"name":"Muse Ember","tool_call":true,"limit":{"output":524288},
    "cost":{"input":0.1,"output":0.5,"cache_read":0.004,"tiers":[
        {"input":0.3,"output":1.5,"cache_read":0.012,"tier":{"type":"context","size":200000}}
    ]}}});
    let meta = provider("meta");
    let found = |id: &str| discovered(meta, &json!({"id":id,"object":"model"}), &metadata);
    let ember = found("muse-ember-1.0").unwrap();
    assert_eq!(ember.name, "meta/muse-ember-1.0");
    assert_eq!(ember.label, "Meta / Muse Ember");
    assert_eq!(ember.rates.as_ref().unwrap().input, 100_000);
    assert_eq!(ember.long_context.as_ref().unwrap().threshold, 200_000);
    assert_eq!(ember.max_output_tokens, Some(524288));
    assert_eq!(ember.native_level(Effort::Max).as_deref(), Some("max"));
    let spark = found("muse-spark-1.2").unwrap();
    assert_eq!(spark.native_level(Effort::Max).as_deref(), Some("xhigh"));
    assert!(spark.info().label.contains("price unknown"));
    for skipped in ["muse-image-1.0", "muse-voice-transcribe-1.0", "sam-3.1", "grok-4", "text-embedding-3"] {
        assert!(found(skipped).is_none(), "{skipped}");
    }
    let openai = provider("openai");
    assert!(discovered(openai, &json!({"id":"x","capabilities":{"function_calling":false}}), &Value::Null)
        .is_none());
    assert!(discovered(openai, &json!({"id":"x","lifecycle":"retired"}), &Value::Null).is_none());
    assert!(!tool_model(&json!({"supportedGenerationMethods":["embedContent"]}), &Value::Null, "model"));
    assert!(!tool_model(&Value::Null, &json!({"type":"realtime"}), "model"));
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
                    let cursor = if gemini {
                        "pageToken=next"
                    } else if anthropic {
                        "after_id=first"
                    } else {
                        "after=first"
                    };
                    assert!(header.contains(cursor));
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
        let path = match api {
            Api::Openai => "/chat/completions",
            Api::Responses => "/responses",
            Api::Anthropic => "/messages",
            Api::Gemini => "/interactions",
        };
        let endpoint: &'static str = Box::leak(format!("http://{address}/v1{path}").into_boxed_str());
        let provider = ProviderConfig { id: "test", name: "Test", api, endpoint, key_env: "TEST_API_KEY" };
        let models = list(&Client::builder().timeout(Duration::from_secs(5)).build()?, &provider, "key")?;
        assert_eq!(models.len(), 2);
        worker.join().unwrap()?;
    }
    Ok(())
}
