use super::*;
use std::thread;
use std::time::Duration;

fn info(id: &str) -> ClientInfo {
    ClientInfo {
        id: id.into(),
        name: id.into(),
        platform: "test".into(),
        capabilities: vec![Capability::State, Capability::Ask],
    }
}

/// Subscribes a client and returns its generation and pushed-event receiver.
fn subscribe(
    clients: &ConnectedClients,
    info: ClientInfo,
) -> (u64, mpsc::Receiver<ServerEvent>, Vec<ClientQuery>) {
    let (sender, receiver) = mpsc::sync_channel(16);
    let (generation, snapshot) = clients.subscribe(info, sender).unwrap();
    (generation, receiver, snapshot)
}

/// The next pushed query. Skips change notifications; no client polling is involved.
fn next_query(receiver: &mpsc::Receiver<ServerEvent>) -> ClientQuery {
    loop {
        match receiver.recv_timeout(Duration::from_secs(2)).expect("Query was not pushed") {
            ServerEvent::Query(query) => return query,
            ServerEvent::Changed => {}
            other => panic!("Expected a pushed query, got {other:?}"),
        }
    }
}

#[test]
fn replies_are_bound_to_the_client_that_received_the_query() -> Result<()> {
    let clients = Arc::new(ConnectedClients::default());
    let (_gen_a, events_a, _) = subscribe(&clients, info("a"));
    let (_gen_b, events_b, _) = subscribe(&clients, info("b"));
    let ask = ClientRequest::Ask { thread: 3, question: "Language?".into(), choices: vec![] };
    let worker = {
        let clients = clients.clone();
        thread::spawn(move || clients.query("a", ask, &CancelToken::new()))
    };
    // The daemon pushes the query to a's stream without a being asked again;
    // b is pushed nothing and cannot answer it.
    let query = next_query(&events_a);
    assert!(matches!(events_b.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout)));
    let reply = |text: &str| ClientReply { id: query.id, response: ClientResponse::Answer(text.into()) };
    assert!(clients.reply("b", reply("wrong device")).is_err());
    assert!(!worker.is_finished());
    clients.reply("a", reply("Rust"))?;
    assert!(matches!(worker.join().unwrap()?, ClientResponse::Answer(answer) if answer == "Rust"));
    assert!(clients.reply("a", reply("again")).is_err());
    clients.broadcast_changed();
    assert!(matches!(events_a.recv_timeout(Duration::from_secs(2)), Ok(ServerEvent::Changed)));
    assert!(matches!(events_b.recv_timeout(Duration::from_secs(2)), Ok(ServerEvent::Changed)));
    Ok(())
}

#[test]
fn cancellation_and_disconnect_remove_pending_requests() -> Result<()> {
    let clients = Arc::new(ConnectedClients::default());
    let (_gen, events, _) = subscribe(&clients, info("a"));
    let cancelled = Arc::new(CancelToken::new());
    let worker = {
        let (clients, cancelled) = (clients.clone(), cancelled.clone());
        thread::spawn(move || clients.query("a", ClientRequest::State, &cancelled))
    };
    next_query(&events);
    cancelled.cancel();
    assert!(worker.join().unwrap().unwrap_err().to_string().contains("cancelled"));

    let (generation, events, _) = subscribe(&clients, info("a"));
    let worker = {
        let clients = clients.clone();
        thread::spawn(move || clients.query("a", ClientRequest::State, &CancelToken::new()))
    };
    next_query(&events);
    clients.disconnect("a", generation);
    assert!(worker.join().unwrap().unwrap_err().to_string().contains("disconnected"));
    assert!(clients.list().is_empty());
    assert!(clients.query("a", ClientRequest::State, &CancelToken::new()).is_err());
    Ok(())
}

#[test]
fn capabilities_response_types_and_replacement_are_checked() -> Result<()> {
    let clients = Arc::new(ConnectedClients::default());
    let mut state_only = info("a");
    state_only.capabilities = vec![Capability::State];
    let (_gen, events, _) = subscribe(&clients, state_only.clone());
    let ask = ClientRequest::Ask { thread: 1, question: "?".into(), choices: vec![] };
    assert!(clients.query("a", ask, &CancelToken::new()).is_err());
    let worker = {
        let clients = clients.clone();
        thread::spawn(move || clients.query("a", ClientRequest::State, &CancelToken::new()))
    };
    let query = next_query(&events);
    clients
        .reply("a", ClientReply { id: query.id, response: ClientResponse::Answer("wrong type".into()) })?;
    assert!(worker.join().unwrap().unwrap_err().to_string().contains("wrong response kind"));

    // A fresh stream for the same device replaces the old one and snapshots
    // still-pending queries; disconnecting the stale generation is a no-op.
    let (stale, _events, _) = subscribe(&clients, info("b"));
    let worker = {
        let clients = clients.clone();
        thread::spawn(move || clients.query("b", ClientRequest::State, &CancelToken::new()))
    };
    let pending = next_query(&_events);
    let (fresh, _new_events, snapshot) = subscribe(&clients, info("b"));
    assert_eq!(snapshot.iter().map(|q| q.id).collect::<Vec<_>>(), [pending.id]);
    assert!(matches!(_events.recv_timeout(Duration::from_secs(2)), Ok(ServerEvent::Replaced)));
    clients.disconnect("b", stale);
    assert_eq!(clients.list().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    clients.reply(
        "b",
        ClientReply {
            id: pending.id,
            response: ClientResponse::State {
                platform: "test".into(),
                project: None,
                thread: None,
                view: "threads".into(),
            },
        },
    )?;
    assert!(worker.join().unwrap().is_ok());
    clients.disconnect("b", fresh);
    assert_eq!(clients.list().iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a"]);
    Ok(())
}

#[test]
fn command_approvals_reach_every_approver_and_close_after_the_first_answer() -> Result<()> {
    let clients = Arc::new(ConnectedClients::default());
    let approver = |id| {
        let mut client = info(id);
        client.capabilities.push(Capability::ApproveRun);
        client
    };
    let (generation, first, _) = subscribe(&clients, approver("first"));
    let (_, second, _) = subscribe(&clients, approver("second"));
    let (_, observer, _) = subscribe(&clients, info("observer"));
    let cancelled = Arc::new(CancelToken::new());
    let start_approval = || {
        let (clients, cancelled) = (clients.clone(), cancelled.clone());
        thread::spawn(move || {
            let command = RunCommand {
                directory: ".".into(),
                program: "git".into(),
                args: vec!["status".into()],
                timeout_secs: 5,
            };
            clients.approve_run(1, command, "test".into(), &cancelled)
        })
    };
    let worker = start_approval();
    let id = next_query(&first).id;
    assert_eq!(next_query(&second).id, id);
    assert!(matches!(observer.try_recv(), Err(mpsc::TryRecvError::Empty)));
    clients.disconnect("first", generation);
    let (_, late, snapshot) = subscribe(&clients, approver("late"));
    assert_eq!(snapshot.iter().map(|query| query.id).collect::<Vec<_>>(), [id]);
    let reply = |approved| ClientReply { id, response: ClientResponse::RunApproval { approved } };
    assert!(clients.reply("observer", reply(true)).is_err());
    assert!(clients
        .reply("second", ClientReply { id, response: ClientResponse::Answer(String::new()) })
        .is_err());
    clients.reply("second", reply(false))?;
    assert!(!worker.join().unwrap()?);
    assert!(clients.reply("late", reply(true)).is_err());
    let dismissed = |events: &mpsc::Receiver<ServerEvent>| {
        assert!(
            matches!(events.recv_timeout(Duration::from_secs(2)), Ok(ServerEvent::Snapshot(queries)) if queries.is_empty())
        );
    };
    dismissed(&second);
    dismissed(&late);

    let worker = start_approval();
    assert_eq!(next_query(&second).id, next_query(&late).id);
    cancelled.cancel();
    assert!(worker.join().unwrap().unwrap_err().to_string().contains("cancelled"));
    dismissed(&second);
    dismissed(&late);
    Ok(())
}
