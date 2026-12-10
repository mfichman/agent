use super::*;
/// A model on a provider that uses `api`.
fn provider(api: Api) -> HttpModel {
    let id = match api {
        Api::Openai => "mistral",
        Api::Anthropic => "anthropic",
        Api::Responses => "deepseek",
        Api::Gemini => "google",
    };
    HttpModel {
        model: Model {
            name: format!("{id}/test"),
            label: String::new(),
            provider: id.into(),
            model: "test".into(),
            rates: Some(Rates { input: 2_000_000, cached: 100_000, written: 2_500_000, output: 10_000_000 }),
            long_context: None,
            max_output_tokens: None,
            context_tokens: None,
            endpoint: None,
        },
        key: None,
        max_output: 100,
        effort: Effort::default(),
        cache_key: "thread-1".into(),
        tools: crate::tools::schema::definitions().into(),
    }
}

#[test]
fn thinking_levels_become_each_providers_own_reasoning_with_summaries() {
    let ask = |api: Api, effort: Effort| {
        let mut model = provider(api);
        model.effort = effort;
        model.body("system", &[Message::text(Role::User, "hi")])
    };
    let claude = ask(Api::Anthropic, Effort::Max);
    assert_eq!(claude["thinking"], json!({"type":"adaptive","display":"summarized"}));
    assert_eq!(claude["output_config"]["effort"], "max");
    assert_eq!(ask(Api::Responses, Effort::Max)["reasoning"], json!({"effort":"xhigh","summary":"auto"}));
    assert_eq!(ask(Api::Responses, Effort::Low)["reasoning"]["effort"], "low");
    assert_eq!(ask(Api::Gemini, Effort::Max)["generation_config"]["thinking_level"], "high");
    // Chat-completion servers take no reasoning setting.
    assert_eq!(ask(Api::Openai, Effort::High)["reasoning_effort"], Value::Null);
    let mut old = provider(Api::Anthropic).model;
    old.model = "claude-haiku-4-5".into();
    assert_eq!(old.native_level(Effort::High), None);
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
        .decode(json!({"choices":[{"message":{"role":"assistant","tool_calls":native_calls}}],"usage":{}}))?
        .message;
    let native_calls: Vec<_> =
        calls.iter().map(|(id, name)| json!({"type":"tool_use","id":id,"name":name,"input":{}})).collect();
    let claude_call = claude.decode(json!({"content":native_calls,"usage":{}}))?.message;
    let mut pic = Message::text(Role::Tool, "Image a.png");
    pic.call_id = Some("pic".into());
    pic.image = Some(crate::protocol::ToolImage { mime_type: "image/png", base64: "cGl4ZWxz".into() });
    let mut text = Message::text(Role::Tool, "Found source");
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
    let mut result = Message::text(Role::Tool, "found");
    result.call_id = Some("a".into());
    let first = vec![Message::text(Role::User, "go")];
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
    let body = claude.body("system", &[Message::text(Role::User, "go"), reply.message]);
    assert_eq!(body["messages"][1]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["messages"][1]["content"][1]["cache_control"], Value::Null);
    // Only OpenAI gets the thread's cache key.
    let mut openai = provider(Api::Responses);
    assert_eq!(openai.body("system", &first)["prompt_cache_key"], Value::Null);
    openai.model.provider = "openai".into();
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
    let history = [Message::text(Role::User, "go"), reply.message];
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
fn saved_standalone_thoughts_replay_as_the_models_own_words() {
    let body = provider(Api::Responses)
        .body("system", &[Message::text(Role::User, "hi"), Message::text(Role::Thought, "plan")]);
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
    let mut reply = Message::text(Role::Tool, "one");
    reply.call_id = Some("call".into());
    let body = responses.body("system", &[result.message, reply]);
    assert_eq!(body["input"][1]["encrypted_content"], "private");
    assert_eq!(body["input"][3]["call_id"], "call");
    assert_eq!(body["tools"][0]["strict"], false);

    let mut gemini = provider(Api::Gemini);
    gemini.effort = Effort::Medium;
    let result=gemini.decode(json!({"status":"requires_action","steps":[
            {"type":"thought","signature":"keep-this"},
            {"type":"function_call","id":"g","name":"memory_sql","arguments":{"statements":["SELECT 1"]}}
        ],"usage":{"total_input_tokens":1000,"total_cached_tokens":800,"total_output_tokens":30,"total_thought_tokens":20}}))?;
    assert_eq!(result.usage.output, 50);
    assert_eq!(result.usage.reasoning, 20);
    assert_eq!(result.usage.cost_nanousd, 980_000);
    let mut reply = Message::text(Role::Tool, "one");
    reply.call_id = Some("g".into());
    let body = gemini.body("system", &[Message::text(Role::User, "query"), result.message, reply]);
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
    let mut tool = Message::text(Role::Tool, "file content");
    tool.call_id = Some("call".into());
    let history = vec![
        Message::text(Role::User, "original requirement"),
        Message::text(Role::Checkpoint, "Historical checkpoint: earlier work report"),
        Message::text(Role::User, "read the file"),
        result.message,
        tool,
    ];
    for api in [Api::Openai, Api::Anthropic, Api::Gemini, Api::Responses] {
        let mut other = provider(api);
        other.model.name = "other/different-model".into();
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
    let thread_message = Message::text(Role::Thread, "Message #1 from thread 2: hello");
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
    let mut result = Message::text(Role::Tool, "ok");
    result.call_id = Some("b".into());
    let body = p.body("system", &[completion.message, result]);
    assert_eq!(body["messages"][1]["content"][0]["tool_use_id"], "b");
    Ok(())
}
