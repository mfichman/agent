#![cfg(feature = "host")]
mod common;
use ::agent::{
    protocol::*,
    server::{Config, Server},
    session::Agent,
    store::{SqliteMemory, Store, SQL_DEFAULT_BYTES},
};
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

fn http_request(socket: &mut TcpStream) -> Result<Value> {
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut bytes = Vec::new();
    let header = loop {
        let mut byte = [0];
        socket.read_exact(&mut byte)?;
        bytes.push(byte[0]);
        if bytes.ends_with(b"\r\n\r\n") {
            break String::from_utf8(bytes.clone())?;
        }
        if bytes.len() > 16 * 1024 {
            bail!("Oversized HTTP fixture header");
        }
    };
    let length: usize = header
        .lines()
        .find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(str::trim).map(str::to_string))
        .unwrap()
        .parse()?;
    let mut body = vec![0; length];
    socket.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

fn http_completion(socket: &mut TcpStream, message: Value) -> Result<()> {
    let body = json!({
        "choices": [{"message": message, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10}
    })
    .to_string();
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    Ok(())
}

fn accept_completion(api: &TcpListener) -> Result<(TcpStream, Value)> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match api.accept() {
            Ok((mut socket, _)) => {
                socket.set_nonblocking(false)?;
                let request = http_request(&mut socket)?;
                return Ok((socket, request));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => bail!("Expected a model request: {e}"),
        }
    }
}

fn open(server: &Arc<Server>, thread: i64) -> Result<ThreadView> {
    match server.handle(Request::Open { thread })? {
        Response::Thread(view) => Ok(view),
        _ => bail!("Expected thread"),
    }
}

fn user_turns(request: &Value) -> Vec<&str> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "user")
        .map(|m| m["content"].as_str().unwrap())
        .collect()
}

fn wait_for_thread(mut call: impl FnMut(Request) -> Result<Response>, id: i64) -> Result<ThreadView> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let Response::Thread(view) = call(Request::Open { thread: id })? else {
            bail!("Expected thread");
        };
        if view.thread.state != ThreadState::Running {
            assert_eq!(view.thread.state, ThreadState::Idle, "{:?}", view.messages);
            return Ok(view);
        }
        if Instant::now() > deadline {
            bail!("Task timed out");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn remote_client_runs_a_task_and_retrieves_durable_results_without_paid_apis() -> Result<()> {
    let api = TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}/chat/completions", api.local_addr()?);
    let fixture = thread::spawn(move || -> Result<()> {
        for step in 0..3 {
            let (mut socket, _) = api.accept()?;
            let request = http_request(&mut socket)?;
            assert!(request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["function"]["name"] == "memory_sql"));
            let message = if step == 0 {
                json!({"role":"assistant","content":null,"tool_calls":[
                    {"id":"memory","type":"function","function":{"name":"memory_sql","arguments":json!({"statements":["CREATE TABLE decisions(body TEXT)","INSERT INTO decisions VALUES ('keep it small')"]}).to_string()}},
                    {"id":"file","type":"function","function":{"name":"edit_file","arguments":json!({"path":"result.txt","old":"","new":"verified"}).to_string()}},
                    {"id":"picture","type":"function","function":{"name":"attach_image","arguments":json!({"path":"pixel.png","caption":"Result preview"}).to_string()}},
                    {"id":"state","type":"function","function":{"name":"app_sql","arguments":json!({"sql":"SELECT title FROM app_threads WHERE id=2"}).to_string()}},
                    {"id":"send","type":"function","function":{"name":"send_thread_message","arguments":json!({"thread_id":2,"text":"The result is verified."}).to_string()}}
                ]})
            } else if step == 1 {
                assert!(request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["tool_call_id"] == "memory"));
                let result = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["tool_call_id"] == "state")
                    .unwrap();
                let attached = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["tool_call_id"] == "picture")
                    .unwrap();
                assert!(attached["content"].as_str().unwrap().starts_with("Attached to the thread:"));
                let state: Value = serde_json::from_str(result["content"].as_str().unwrap())?;
                assert_eq!(state["rows"], json!([["recipient"]]));
                let result = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["tool_call_id"] == "send")
                    .unwrap();
                let receipt: Value = serde_json::from_str(result["content"].as_str().unwrap())?;
                assert_eq!(receipt["sender"], 1);
                assert_eq!(receipt["recipient"], 2);
                json!({"role":"assistant","content":"Created result.txt and organized memory."})
            } else {
                let inbox: Vec<_> = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|m| {
                        m["content"].as_str().is_some_and(|text| text.contains("Message #1 from thread 1"))
                    })
                    .collect();
                assert_eq!(inbox.len(), 1);
                assert_eq!(inbox[0]["role"], "user");
                assert!(inbox[0]["content"].as_str().unwrap().contains("The result is verified."));
                json!({"role":"assistant","content":"Received the message from the other thread."})
            };
            http_completion(&mut socket, message)?;
        }
        Ok(())
    });
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let tls = common::init(dir.path(), &[listener.local_addr()?])?;
    common::fake_model(dir.path(), &endpoint)?;
    let config = Config::load(dir.path())?;
    image::RgbImage::from_pixel(8, 6, image::Rgb([12, 34, 56])).save(project.path().join("pixel.png"))?;
    assert_eq!(config.max_steps, 100);
    let mut client = common::pair(dir.path(), "integration", &tls)?;
    let serving = common::serve(Server::new(dir.path().into(), config)?, listener)?;
    assert!(matches!(
        client.call(&Request::CreateProject {
            name: "test".into(),
            path: project.path().to_str().unwrap().into()
        })?,
        Response::Ok
    ));
    let Response::Thread(view) =
        client.call(&Request::CreateThread { project: 1, title: "task".into(), model: "fake".into() })?
    else {
        bail!("Expected new thread");
    };
    let id = view.thread.id;
    let Response::Thread(recipient) = client.call(&Request::CreateThread {
        project: 1,
        title: "recipient".into(),
        model: "fake".into(),
    })?
    else {
        bail!("Expected recipient thread");
    };
    assert!(matches!(
        client
            .call(&Request::Send { thread: id, text: "Create a result and remember the decision".into() })?,
        Response::Ok
    ));
    let view = wait_for_thread(|request| client.call(&request), id)?;
    assert_eq!(view.usage.input, 200);
    assert_eq!(view.usage.output, 20);
    assert_eq!(view.usage.cost_nanousd, 600_000);
    let picture = view.messages.iter().find(|m| m.call_id.as_deref() == Some("picture")).unwrap();
    let metadata = serde_json::to_value(picture)?;
    let attachment = picture.attachment.as_ref().unwrap().id;
    assert_eq!(metadata["attachment"], json!({"id": attachment, "label": "Result preview"}));
    assert!(metadata.get("image").is_none());
    // The source is not needed after the snapshot has been attached.
    std::fs::remove_file(project.path().join("pixel.png"))?;
    assert!(matches!(
        client.call(&Request::GetAttachment { thread: recipient.thread.id, attachment })?,
        Response::Error(_)
    ));
    let Response::Attachment(image) = client.call(&Request::GetAttachment { thread: id, attachment })? else {
        bail!("Expected image attachment");
    };
    assert_eq!(image.mime_type, "image/png");
    let pixels = image::load_from_memory(&image.bytes)?.into_rgb8();
    assert_eq!(pixels.dimensions(), (8, 6));
    assert_eq!(pixels.get_pixel(0, 0).0, [12, 34, 56]);
    let Response::Thread(inbox) = client.call(&Request::Open { thread: recipient.thread.id })? else {
        bail!("Expected recipient inbox");
    };
    assert_eq!(inbox.thread.state, ThreadState::Idle);
    assert_eq!(inbox.messages.len(), 1);
    assert_eq!(inbox.messages[0].role, Role::Thread);
    assert!(matches!(
        client.call(&Request::Send { thread: recipient.thread.id, text: "Read your inbox".into() })?,
        Response::Ok
    ));
    let received = wait_for_thread(|request| client.call(&request), recipient.thread.id)?;
    assert_eq!(received.messages.iter().filter(|m| m.role == Role::Thread).count(), 1);
    assert_eq!(received.usage.input, 100);
    assert_eq!(std::fs::read_to_string(project.path().join("result.txt"))?, "verified");
    assert_eq!(
        SqliteMemory::open(&dir.path().join("memory.sqlite"))?
            .sql(&["SELECT body FROM decisions".into()], SQL_DEFAULT_BYTES)?[0]["rows"],
        json!([["keep it small"]])
    );
    assert!(matches!(client.call(&Request::DeleteThread { thread: id })?, Response::Ok));
    assert!(matches!(client.call(&Request::GetAttachment { thread: id, attachment })?, Response::Error(_)));
    let Response::Overview(remaining) = client.call(&Request::List)? else {
        bail!("Expected project overview");
    };
    assert_eq!(remaining.projects.len(), 1);
    assert_eq!(remaining.threads.iter().map(|t| t.id).collect::<Vec<_>>(), [recipient.thread.id]);
    // The delivered copy stays in the surviving thread's transcript.
    let Response::Thread(kept) = client.call(&Request::Open { thread: recipient.thread.id })? else {
        bail!("Expected recipient thread to survive deletion");
    };
    assert_eq!(kept.messages.iter().filter(|m| m.role == Role::Thread).count(), 1);
    let Response::Thread(anchor) =
        client.call(&Request::CreateThread { project: 1, title: "keep".into(), model: "fake".into() })?
    else {
        bail!("Expected new thread");
    };
    let thread = anchor.thread.id;
    assert!(matches!(client.call(&Request::DeleteThreadsBelow { thread })?, Response::Ok));
    let Response::Overview(remaining) = client.call(&Request::List)? else {
        bail!("Expected project overview");
    };
    assert_eq!(remaining.threads.iter().map(|t| t.id).collect::<Vec<_>>(), [thread]);
    drop(serving);
    fixture.join().unwrap()?;
    Ok(())
}

#[test]
fn agent_spawns_an_idle_thread_and_an_independent_run_with_an_attributed_handoff() -> Result<()> {
    let api = TcpListener::bind("127.0.0.1:0")?;
    api.set_nonblocking(true)?;
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    common::init(dir.path(), &["127.0.0.1:0".parse()?])?;
    common::fake_model(dir.path(), &format!("http://{}/chat/completions", api.local_addr()?))?;
    let config = Config::load(dir.path())?;
    let server = Server::new(dir.path().into(), config)?;
    server.handle(Request::CreateProject {
        name: "test".into(),
        path: project.path().to_str().unwrap().into(),
    })?;
    let Response::Thread(parent) =
        server.handle(Request::CreateThread { project: 1, title: "parent".into(), model: "fake".into() })?
    else {
        bail!("Expected parent thread");
    };
    let parent = parent.thread.id;
    server.handle(Request::SetEffort { thread: parent, effort: Effort::Low })?;
    let user = "Start a thread to review the project and create seven idle threads";
    server.handle(Request::Send { thread: parent, text: user.into() })?;
    let tool = |id, arguments: Value| json!({"id":id,"type":"function","function":{"name":"spawn_thread","arguments":arguments.to_string()}});
    let (mut socket, request) = accept_completion(&api)?;
    assert_eq!(user_turns(&request), [user]);
    assert!(request["tools"].as_array().unwrap().iter().any(|t| t["function"]["name"] == "spawn_thread"));
    http_completion(
        &mut socket,
        json!({"role":"assistant","content":null,"tool_calls":[
            tool("idle", json!({"title":"Notes"})),
            tool("active", json!({"title":"Review", "task":"Review the project"})),
            tool("second-idle", json!({"title":"More notes"})),
            tool("third-idle", json!({"title":"Extra notes 1"})),
            tool("fourth-idle", json!({"title":"Extra notes 2"})),
            tool("fifth-idle", json!({"title":"Extra notes 3"})),
            tool("sixth-idle", json!({"title":"Extra notes 4"})),
            tool("seventh-idle", json!({"title":"Extra notes 5"})),
            tool("over-limit", json!({"title":"One too many"})),
        ]}),
    )?;

    // The parent and the delegated run can reach the provider in either order.
    let handoff = "Review the project";
    let mut worker_socket = None;
    let mut receipts = None;
    for _ in 0..2 {
        let (mut socket, request) = accept_completion(&api)?;
        if user_turns(&request) == [user] {
            let result = |id: &str| {
                let message =
                    request["messages"].as_array().unwrap().iter().find(|m| m["tool_call_id"] == id);
                message.unwrap()["content"].as_str().unwrap()
            };
            assert_eq!(result("over-limit"), "Error: At most 8 threads may be spawned per user turn");
            receipts = Some((
                serde_json::from_str::<Value>(result("idle"))?,
                serde_json::from_str::<Value>(result("active"))?,
            ));
            http_completion(&mut socket, json!({"role":"assistant","content":"Created eight threads"}))?;
        } else {
            let turns = user_turns(&request);
            assert_eq!(turns.len(), 1);
            assert!(turns[0].contains(&format!("from thread {parent}")) && turns[0].ends_with(handoff));
            worker_socket = Some(socket);
        }
    }
    wait_for_thread(|request| server.handle(request), parent)?;
    let (idle, active) = receipts.expect("Expected receipts in the parent's model request");
    assert_eq!(idle["started"], false);
    assert_eq!(active["started"], true);
    let idle = idle["thread_id"].as_i64().unwrap();
    let active = active["thread_id"].as_i64().unwrap();
    assert_eq!(open(&server, active)?.thread.state, ThreadState::Running);
    assert_eq!(open(&server, idle)?.thread.state, ThreadState::Idle);
    assert!(open(&server, idle)?.messages.is_empty());
    http_completion(
        &mut worker_socket.expect("Expected a request from the delegated run"),
        json!({"role":"assistant","content":null,"tool_calls":[tool("recursive", json!({"title":"Not allowed"}))]}),
    )?;
    let (mut socket, request) = accept_completion(&api)?;
    let result = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(result["tool_call_id"], "recursive");
    assert_eq!(result["content"], "Error: Spawning requires a direct user turn");
    http_completion(&mut socket, json!({"role":"assistant","content":"Review finished"}))?;

    let view = wait_for_thread(|request| server.handle(request), active)?;
    assert_eq!(view.messages[0].role, Role::Thread);
    assert!(view.messages[0].text.ends_with(handoff));
    assert!(!view.messages.iter().any(|m| m.role == Role::User));
    assert_eq!(view.messages.last().unwrap().text, "Review finished");
    let Response::Overview(overview) = server.handle(Request::List)? else {
        bail!("Expected overview");
    };
    assert_eq!(overview.threads.len(), 9);
    for (id, title) in [(idle, "Notes"), (active, "Review")] {
        let info = overview.threads.iter().find(|t| t.id == id).unwrap();
        assert_eq!(info.title, title);
        assert_eq!(info.project, 1);
        assert_eq!(info.model, "fake");
        assert_eq!(info.effort, Effort::Low);
    }
    Ok(())
}

#[test]
fn same_project_threads_can_run_concurrently_up_to_the_daemon_limit() -> Result<()> {
    let api = TcpListener::bind("127.0.0.1:0")?;
    api.set_nonblocking(true)?;
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    common::init(dir.path(), &["127.0.0.1:0".parse()?])?;
    common::fake_model(dir.path(), &format!("http://{}/chat/completions", api.local_addr()?))?;
    let config = Config::load(dir.path())?;
    let server = Server::new(dir.path().into(), config)?;
    server.handle(Request::CreateProject {
        name: "test".into(),
        path: project.path().to_str().unwrap().into(),
    })?;
    let mut threads = Vec::new();
    for i in 1..=9 {
        let Response::Thread(view) = server.handle(Request::CreateThread {
            project: 1,
            title: format!("Chat {i}"),
            model: "fake".into(),
        })?
        else {
            bail!("Expected new thread");
        };
        let id = view.thread.id;
        server.handle(Request::SetEffort { thread: id, effort: Effort::Low })?;
        threads.push(id);
    }
    let send = |thread| server.handle(Request::Send { thread, text: "Run the task".into() });
    let first = threads[0];
    assert!(matches!(send(first)?, Response::Ok));
    for &id in &threads[1..8] {
        assert!(matches!(send(id)?, Response::Ok));
    }
    let follow_up = |text: &str| server.handle(Request::Send { thread: first, text: text.into() });
    assert!(follow_up("   ").is_err());
    assert!(follow_up(&"x".repeat(65537)).is_err());
    for text in ["Second question", "Remove this", "Third question"] {
        assert!(matches!(follow_up(text)?, Response::Ok), "can queue even at the run limit");
    }
    let view = open(&server, first)?;
    assert_eq!(
        view.queued.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
        ["Second question", "Remove this", "Third question"]
    );
    assert_eq!(view.messages.len(), 1);
    let message = view.queued[1].id;
    assert!(server.handle(Request::RemoveQueuedMessage { thread: threads[1], message }).is_err());
    server.handle(Request::RemoveQueuedMessage { thread: first, message })?;
    assert_eq!(send(threads[8]).unwrap_err().to_string(), "At most eight runs may execute at once");

    // All eight original runs must reach the provider without any of the follow-ups.
    let mut sockets = Vec::new();
    for _ in 0..8 {
        let (socket, request) = accept_completion(&api)?;
        assert_eq!(user_turns(&request), ["Run the task"]);
        sockets.push(socket);
    }
    assert_eq!(api.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    for mut socket in sockets {
        http_completion(&mut socket, json!({"role": "assistant", "content": "Done"}))?;
    }

    let (mut socket, request) = accept_completion(&api)?;
    assert_eq!(user_turns(&request), ["Run the task", "Second question"]);
    let view = open(&server, first)?;
    assert_eq!(view.thread.state, ThreadState::Running);
    assert_eq!(view.messages.last().unwrap().text, "Second question");
    assert_eq!(view.queued.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["Third question"]);
    http_completion(&mut socket, json!({"role": "assistant", "content": "Second answer"}))?;

    let (mut socket, request) = accept_completion(&api)?;
    assert_eq!(user_turns(&request), ["Run the task", "Second question", "Third question"]);
    http_completion(&mut socket, json!({"role": "assistant", "content": "Third answer"}))?;
    let view = wait_for_thread(|request| server.handle(request), first)?;
    assert!(view.queued.is_empty());
    assert_eq!(view.messages.last().unwrap().text, "Third answer");
    for &id in &threads[1..8] {
        let view = wait_for_thread(|request| server.handle(request), id)?;
        assert_eq!(view.messages.last().unwrap().text, "Done");
    }
    Ok(())
}

#[test]
fn cancelled_run_pauses_its_queue_until_explicit_resume_even_after_restart() -> Result<()> {
    let api = TcpListener::bind("127.0.0.1:0")?;
    api.set_nonblocking(true)?;
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    common::init(dir.path(), &["127.0.0.1:0".parse()?])?;
    common::fake_model(dir.path(), &format!("http://{}/chat/completions", api.local_addr()?))?;
    let config = Config::load(dir.path())?;
    let server = Server::new(dir.path().into(), config.clone())?;
    server.handle(Request::CreateProject {
        name: "test".into(),
        path: project.path().to_str().unwrap().into(),
    })?;
    let Response::Thread(view) =
        server.handle(Request::CreateThread { project: 1, title: "task".into(), model: "fake".into() })?
    else {
        bail!("Expected thread")
    };
    let thread = view.thread.id;
    server.handle(Request::SetEffort { thread, effort: Effort::Low })?;
    server.handle(Request::Send { thread, text: "Initial task".into() })?;
    let (mut socket, request) = accept_completion(&api)?;
    assert_eq!(user_turns(&request), ["Initial task"]);
    server.handle(Request::Send { thread, text: "Saved follow-up".into() })?;
    server.handle(Request::Cancel { thread })?;
    http_completion(&mut socket, json!({"role": "assistant", "content": "Cancelled answer"}))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let view = open(&server, thread)?;
        if view.thread.state != ThreadState::Running {
            assert_eq!(view.thread.state, ThreadState::Stopped);
            assert_eq!(view.queued.len(), 1);
            assert_eq!(view.queued[0].text, "Saved follow-up");
            assert!(!view.messages.iter().any(|m| m.text == "Saved follow-up"));
            break;
        }
        assert!(Instant::now() < deadline, "Cancellation timed out");
        thread::sleep(Duration::from_millis(20));
    }
    drop(server);
    let server = Server::new(dir.path().into(), config)?;
    server.handle(Request::Send { thread, text: "Later follow-up".into() })?;
    let paused = open(&server, thread)?;
    assert_eq!(paused.thread.state, ThreadState::Stopped);
    assert_eq!(paused.queued.len(), 2);
    server.handle(Request::ResumeQueue { thread })?;
    for expected in
        [vec!["Initial task", "Saved follow-up"], vec!["Initial task", "Saved follow-up", "Later follow-up"]]
    {
        let (mut socket, request) = accept_completion(&api)?;
        assert_eq!(user_turns(&request), expected);
        http_completion(&mut socket, json!({"role": "assistant", "content": "Resumed"}))?;
    }
    let view = wait_for_thread(|request| server.handle(request), thread)?;
    assert!(view.queued.is_empty());
    Ok(())
}

#[test]
fn restart_resumes_a_running_thread_and_then_its_queue() -> Result<()> {
    let api = TcpListener::bind("127.0.0.1:0")?;
    api.set_nonblocking(true)?;
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    common::init(dir.path(), &["127.0.0.1:0".parse()?])?;
    common::fake_model(dir.path(), &format!("http://{}/chat/completions", api.local_addr()?))?;
    let config = Config::load(dir.path())?;

    // Seed the transcript a killed daemon would leave: a turn still `running`, its latest
    // tool call never answered, and a follow-up queued behind it.
    let thread = {
        let mut store = Store::open(dir.path())?;
        store.create_project("test", project.path().to_str().unwrap())?;
        let id = store.create_thread(1, "task", "fake")?;
        store.set_effort(id, Effort::Low)?;
        store.start(id, "Initial task")?;
        let mut message = Message::text(Role::Assistant, "");
        message.calls = vec![ToolCall {
            id: "pending".into(),
            name: "read_file".into(),
            arguments: json!({"path": "notes.txt"}),
        }];
        store.append(id, &message)?;
        store.enqueue(id, "Saved follow-up")?;
        id
    };

    // Constructing the daemon again (the restart) resumes the thread on its own.
    let server = Server::new(dir.path().into(), config)?;
    let (mut socket, request) = accept_completion(&api)?;
    assert_eq!(user_turns(&request), ["Initial task"], "queued follow-up must wait for the resumed turn");
    let body = request.to_string();
    assert!(body.contains("Execution interrupted"), "dangling call answered as interrupted: {body}");
    assert!(body.contains("read_file"), "{body}");
    http_completion(&mut socket, json!({"role": "assistant", "content": "Resumed answer"}))?;

    let (mut socket, request) = accept_completion(&api)?;
    assert_eq!(user_turns(&request), ["Initial task", "Saved follow-up"]);
    http_completion(&mut socket, json!({"role": "assistant", "content": "Follow-up answer"}))?;

    let view = wait_for_thread(|request| server.handle(request), thread)?;
    assert!(view.queued.is_empty());
    assert!(view.messages.iter().any(|m| m.text.contains("Resuming it")));
    assert_eq!(view.messages.last().unwrap().text, "Follow-up answer");
    Ok(())
}
