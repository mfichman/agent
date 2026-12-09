#![cfg(feature = "host")]
use ::agent::{
    client::{self, Action, Client, Clients, Event},
    protocol::*,
    server::{self, Config, Server},
    store::{SqliteMemory, Store},
    tools::Tools,
    wire::{Identity, RemoteAgent},
};
use anyhow::{bail, Context, Result};
use serde_json::json;
use std::{
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

struct TestClient {
    observed: mpsc::Sender<ClientRequest>,
    answer: Mutex<Option<mpsc::Receiver<ClientResponse>>>,
}

impl Client for TestClient {
    fn query(&self, request: &ClientRequest, cancelled: &AtomicBool) -> Result<ClientResponse> {
        self.observed.send(request.clone())?;
        match request {
            ClientRequest::State => Ok(ClientResponse::State {
                platform: "test".into(),
                project: Some(1),
                thread: Some(1),
                view: "conversation".into(),
            }),
            ClientRequest::Ask { .. } => client::wait_for_reply(
                self.answer.lock().unwrap().take().context("Only one question expected")?,
                cancelled,
                Duration::from_secs(10),
                || true,
            ),
        }
    }
}

#[test]
fn agent_queries_client_state_and_user_answers_over_authenticated_sockets() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = tempfile::tempdir()?;
    server::init(dir.path())?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let profile = dir.path().join("client.toml");
    server::pair(
        dir.path(),
        Some("desktop"),
        &format!("ws://{}/rpc", listener.local_addr()?),
        Some(&profile),
        None,
    )?;
    let server = Server::new(dir.path().into(), Config::load(dir.path())?)?;
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = stopped.clone();
    let daemon = server.clone();
    let worker = thread::spawn(move || -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((socket, _)) => daemon.connection(socket)?,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    });
    let identity = Identity::load(&profile)?;
    let (observed, queries) = mpsc::channel();
    let (answer, answers) = mpsc::channel();
    let (events, receive) = mpsc::channel();
    let actions = client::spawn(
        move |_| Ok(Box::new(RemoteAgent::new(identity.clone())?)),
        Arc::new(TestClient { observed, answer: Mutex::new(Some(answers)) }),
        move |event| {
            let _ = events.send(event);
        },
    );
    actions.send(Action::Connect("test".into()))?;
    assert!(matches!(receive.recv_timeout(Duration::from_secs(3))?, Event::Connected));
    assert!(matches!(receive.recv_timeout(Duration::from_secs(3))?, Event::Reply(Response::Overview(_))));
    let infos = server.clients.list()?;
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].name, "desktop");
    let id = infos[0].id.clone();
    let store = Store::open(dir.path())?;
    store.create_project("test", project.path().to_str().unwrap())?;
    let origin = store.create_thread(1, "origin", "sol")?;
    let root = project.path().canonicalize()?;
    let mut memory = SqliteMemory::open(&dir.path().join("memory.sqlite"))?;
    let cancelled = AtomicBool::new(false);
    let mut tools = Tools {
        root: &root,
        memory: &mut memory,
        app: &store,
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
    assert!(matches!(queries.recv_timeout(Duration::from_secs(2))?, ClientRequest::State));
    let (daemon, directory, root) = (server.clone(), dir.path().to_path_buf(), root.clone());
    let question = thread::spawn(move || -> Result<ClientResponse> {
        let store = Store::open(&directory)?;
        let mut memory = SqliteMemory::open(&directory.join("memory.sqlite"))?;
        let mut tools = Tools {
            root: &root,
            memory: &mut memory,
            app: &store,
            thread: origin,
            cancelled: &AtomicBool::new(false),
            clients: &daemon.clients,
            spawn_thread: None,
        };
        let result=tools.call(&ToolCall {id:"question".into(),name:"client_query".into(),arguments:json!({"client_id":id,"kind":"ask","thread":999,"question":"Which language?","choices":["Rust","C"]})})?;
        Ok(serde_json::from_str(&result.text)?)
    });
    let ClientRequest::Ask { thread, question: text, choices } =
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
    answer.send(ClientResponse::Answer("Rust".into()))?;
    assert!(matches!(question.join().unwrap()?,ClientResponse::Answer(text) if text=="Rust"));
    drop(actions);
    stopped.store(true, Ordering::Relaxed);
    worker.join().unwrap()?;
    Ok(())
}
