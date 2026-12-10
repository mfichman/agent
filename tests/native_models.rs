#![cfg(feature = "host")]
use ::agent::{
    agent::{self, RunContext, RunLimits},
    connected_clients::ConnectedClients,
    model::{Api, HttpModel, Model, Rates},
    store::{SqliteMemory, Store},
};
use anyhow::{Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{atomic::AtomicBool, Arc, Mutex},
    thread,
    time::Duration,
};

#[test]
fn native_frontier_apis_complete_a_tool_round_trip_without_paid_requests() -> Result<()> {
    for (api, meta) in [(Api::Responses, false), (Api::Gemini, false), (Api::Responses, true)] {
        let gemini = matches!(api, Api::Gemini);
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let endpoint = format!("http://{}/inference", listener.local_addr()?);
        let fixture = thread::spawn(move || -> Result<()> {
            for step in 0..2 {
                let (mut socket, _) = listener.accept()?;
                socket.set_read_timeout(Some(Duration::from_secs(10)))?;
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte)?;
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header)?;
                if meta {
                    assert!(header.to_lowercase().contains("authorization: bearer meta-fixture-key"));
                }
                let size: usize = header
                    .lines()
                    .find_map(|line| {
                        line.to_lowercase().strip_prefix("content-length:").map(str::trim).map(str::to_owned)
                    })
                    .context("Missing content length")?
                    .parse()?;
                let mut bytes = vec![0; size];
                socket.read_exact(&mut bytes)?;
                let request: Value = serde_json::from_slice(&bytes)?;
                assert_eq!(request["store"], false);
                assert_eq!(request["tools"][0]["type"], "function");
                if meta {
                    assert_eq!(request["model"], "muse-wonder-1.0");
                    assert_eq!(request["reasoning"], json!({"effort":"low","summary":"auto"}));
                    assert_eq!(request["include"], json!(["reasoning.encrypted_content"]));
                }
                if step == 1 {
                    let input = request["input"].as_array().unwrap();
                    assert!(input
                        .iter()
                        .any(|item| item[if gemini { "signature" } else { "encrypted_content" }]
                            == "preserve-me"));
                    let result_type = if gemini { "function_result" } else { "function_call_output" };
                    let result = input
                        .iter()
                        .find(|item| item["type"] == result_type && item["call_id"] == "image")
                        .context("No image result")?;
                    let data = if gemini {
                        assert_eq!(result["name"], "view_image");
                        assert_eq!(result["result"][1]["mime_type"], "image/png");
                        result["result"][1]["data"].as_str()
                    } else {
                        assert_eq!(result["output"][1]["type"], "input_image");
                        result["output"][1]["image_url"]
                            .as_str()
                            .and_then(|url| url.strip_prefix("data:image/png;base64,"))
                    }
                    .context("No image payload")?;
                    let image = image::load_from_memory(&STANDARD.decode(data)?)?.to_rgb8();
                    assert_eq!(image.dimensions(), (2, 3));
                    assert_eq!(*image.get_pixel(1, 2), image::Rgb([80, 18, 21]));
                }
                let arguments = json!({"statements":["CREATE TABLE notes(body TEXT)","INSERT INTO notes VALUES ('remembered')"]});
                let response = if gemini {
                    let steps = if step == 0 {
                        json!([
                            {"type":"thought","signature":"preserve-me"},
                            {"type":"function_call","id":"call","name":"memory_sql","arguments":arguments},
                            {"type":"function_call","id":"image","name":"view_image","arguments":{"path":"pixel.png"}}
                        ])
                    } else {
                        json!([{"type":"model_output","content":[{"type":"text","text":"Done"}]}])
                    };
                    json!({"status":if step==0 {"requires_action"} else {"completed"},"steps":steps,
                        "usage":{"total_input_tokens":100,"total_output_tokens":10,"total_thought_tokens":10}})
                } else {
                    let output = if step == 0 {
                        json!([
                            {"type":"reasoning","summary":[],"encrypted_content":"preserve-me"},
                            {"type":"function_call","call_id":"call","name":"memory_sql","arguments":arguments.to_string()},
                            {"type":"function_call","call_id":"image","name":"view_image","arguments":"{\"path\":\"pixel.png\"}"}
                        ])
                    } else {
                        json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done"}]}])
                    };
                    json!({"status":"completed","output":output,"usage":{"input_tokens":100,"output_tokens":20,"output_tokens_details":{"reasoning_tokens":10}}})
                };
                let body = response.to_string();
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body)?;
            }
            Ok(())
        });
        let dir = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        image::RgbImage::from_pixel(2, 3, image::Rgb([80, 18, 21])).save(project.path().join("pixel.png"))?;
        let mut store = Store::open(dir.path())?;
        store.create_project("project", project.path().to_str().unwrap())?;
        let id = store.create_thread(1, "task", "fixture")?;
        // The fixture scripts acting calls only, so the harness's thinking passes are skipped.
        store.set_effort(id, "low")?;
        store.start(id, "Remember a note")?;
        let mut model = Model {
            name: "fixture".into(),
            label: String::new(),
            api,
            endpoint,
            model: "test".into(),
            key_env: String::new(),
            key: None,
            rates: Some(Rates { input: 2_000_000, cached: 100_000, written: 2_500_000, output: 10_000_000 }),
            long_context: None,
            max_output_tokens: None,
            context_tokens: None,
            output_limit_key: String::new(),
            cache_key_field: String::new(),
            thinking: None,
            options: Default::default(),
        };
        if meta {
            let config: ::agent::server::Config = toml::from_str(include_str!("../config.example.toml"))?;
            let profile = config.models.into_iter().find(|m| m.name == "muse").unwrap();
            model = Model { endpoint: model.endpoint, key: Some("meta-fixture-key".into()), ..profile };
        }
        let provider = HttpModel {
            model: model.clone(),
            max_output: 1000,
            effort: "low".into(),
            cache_key: String::new(),
        };
        let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
        agent::run(
            dir.path(),
            id,
            &model,
            &provider,
            &RunLimits { steps: 3, budget_nanousd: 1_000_000_000 },
            RunContext {
                cancelled: &AtomicBool::new(false),
                memory: &mut memory,
                clients: &ConnectedClients::default(),
                fallback: &|_, _| None,
                spawn_thread: None,
                store: Arc::new(Mutex::new(Store::open(dir.path())?)),
            },
        )?;
        store.finish(id, None)?;
        let view = store.view(id)?;
        assert_eq!(view.usage.output, 40);
        assert_eq!(view.usage.reasoning, 20);
        assert_eq!(view.usage.cost_nanousd, if meta { 1_600_000 } else { 800_000 });
        assert_eq!(view.messages.last().unwrap().text, "Done");
        let image_result = view.messages.iter().find(|m| m.call_id.as_deref() == Some("image")).unwrap();
        assert!(image_result.text.contains("pixel.png"));
        assert!(image_result.image.is_none());
        let stored: String = store.0.query_row(
            "SELECT body FROM messages WHERE thread=?1 AND json_extract(body,'$.call_id')='image'",
            [id],
            |row| row.get(0),
        )?;
        assert!(serde_json::from_str::<Value>(&stored)?.get("image").is_none());
        fixture.join().unwrap()?;
    }
    Ok(())
}
