#![cfg(feature = "host")]
mod common;
use ::agent::{
    protocol::*,
    server::{Config, Server},
    session::{self, Action, Event, Incoming},
    store::{SqliteMemory, Store},
    tools::Tools,
    CancelToken,
};
use anyhow::{bail, Result};
use serde_json::json;
use std::{
    net::TcpListener,
    sync::{mpsc, Mutex},
    thread,
    time::Duration,
};

#[test]
fn agent_queries_client_state_and_user_answers_over_authenticated_sockets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let tls = common::init(dir.path(), &[listener.local_addr()?])?;
    let agent = Mutex::new(Some(common::pair(dir.path(), "desktop", &tls)?));
    let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
    let serving = common::serve(server.clone(), listener)?;
    let (observed, queries) = mpsc::channel();
    let (events, receive) = mpsc::channel();
    let actions = session::spawn(
        move |_| Ok(Box::new(agent.lock().unwrap().take().unwrap())),
        vec![Capability::State, Capability::Ask],
        move |message| match message {
            Incoming::Event(event) => {
                let _ = events.send(event);
            }
            Incoming::Query { request, reply, .. } => {
                if matches!(request, ClientRequest::State) {
                    reply.send(ClientResponse::State {
                        platform: "test".into(),
                        project: Some(1),
                        thread: Some(1),
                        view: "conversation".into(),
                    });
                }
                let _ = observed.send((request, reply));
            }
            Incoming::Forget(_) => {}
        },
    );
    actions.send(Action::Connect("test".into()))?;
    assert!(matches!(receive.recv_timeout(Duration::from_secs(3))?, Event::Connected));
    assert!(matches!(receive.recv_timeout(Duration::from_secs(3))?, Event::Reply(Response::Overview(_))));
    let infos = server.clients.list();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "desktop");
    let id = infos[0].id.clone();
    let store = Store::open(dir.path())?;
    // A mutation through the daemon pushes a change to the connected client,
    // which refreshes its overview with no action or timer on the client side.
    let created = server.handle(Request::CreateProject {
        name: "test".into(),
        path: project.path().to_str().unwrap().into(),
    })?;
    assert!(matches!(created, Response::Ok));
    loop {
        match receive.recv_timeout(Duration::from_secs(5))? {
            Event::Reply(Response::Overview(overview)) if !overview.projects.is_empty() => break,
            Event::Error(error) => bail!(error),
            _ => {}
        }
    }
    let origin = store.create_thread(1, "origin", "fake")?;
    let root = project.path().canonicalize()?;
    let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
    let cancelled = CancelToken::new();
    let mut tools = Tools {
        root: &root,
        memory: &mut memory,
        app: &std::sync::Mutex::new(store),
        thread: origin,
        cancelled: &cancelled,
        clients: &server.clients,
        spawn_thread: None,
    };
    let response: ClientResponse = serde_json::from_str(
        &tools
            .call(&ToolCall {
                id: "state".into(),
                name: "client_query".into(),
                arguments: json!({"client_id":id,"kind":"state"}),
            })?
            .text,
    )?;
    assert!(matches!(response, ClientResponse::State { project: Some(1), thread: Some(1), .. }));
    assert!(matches!(queries.recv_timeout(Duration::from_secs(2))?.0, ClientRequest::State));
    let (daemon, directory, root) = (server.clone(), dir.path().to_path_buf(), root.clone());
    let question = thread::spawn(move || -> Result<ClientResponse> {
        let store = Store::open(&directory)?;
        let mut memory = SqliteMemory::open(&directory.join("memory.sqlite"))?;
        let mut tools = Tools {
            root: &root,
            memory: &mut memory,
            app: &std::sync::Mutex::new(store),
            thread: origin,
            cancelled: &CancelToken::new(),
            clients: &daemon.clients,
            spawn_thread: None,
        };
        let result=tools.call(&ToolCall {id:"question".into(),name:"client_query".into(),arguments:json!({"client_id":id,"kind":"ask","thread":999,"question":"Which language?","choices":["Rust","C"]})})?;
        Ok(serde_json::from_str(&result.text)?)
    });
    let (ClientRequest::Ask { thread, question: text, choices }, answer) =
        queries.recv_timeout(Duration::from_secs(5))?
    else {
        bail!("Expected user question");
    };
    assert_eq!(thread, origin);
    assert_eq!(text, "Which language?");
    assert_eq!(choices, vec!["Rust", "C"]);
    while receive.try_recv().is_ok() {}
    actions.send(Action::Request(Request::Cancel { thread: origin }))?;
    loop {
        match receive.recv_timeout(Duration::from_secs(3))? {
            Event::Reply(Response::Ok) => break,
            Event::Error(error) => bail!(error),
            _ => {}
        }
    }
    answer.send(ClientResponse::Answer("Rust".into()));
    assert!(matches!(question.join().unwrap()?,ClientResponse::Answer(text) if text=="Rust"));
    drop(actions);
    drop(serving);
    Ok(())
}
