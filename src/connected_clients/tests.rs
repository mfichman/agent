use super::*;
use crate::client::Clients;
use std::thread;

fn info(id: &str) -> ClientInfo {
    ClientInfo {
        id: id.into(),
        name: id.into(),
        platform: "test".into(),
        capabilities: vec!["state".into(), "ask".into()],
    }
}

fn pending(clients: &ConnectedClients, info: ClientInfo) -> Vec<ClientQuery> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let queries = clients.poll(info.clone(), vec![]).unwrap();
        if !queries.is_empty() {
            return queries;
        }
        assert!(Instant::now() < deadline, "Query was not queued");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn replies_are_bound_to_the_client_that_received_the_query() -> Result<()> {
    let clients = ConnectedClients::default();
    clients.poll(info("a"), vec![])?;
    clients.poll(info("b"), vec![])?;
    thread::scope(|scope| -> Result<()> {
        let ask = ClientRequest::Ask { thread: 3, question: "Language?".into(), choices: vec![] };
        let worker = scope.spawn(|| clients.query("a", ask, &AtomicBool::new(false)));
        let query = pending(&clients, info("a")).remove(0);
        let reply = |text: &str| ClientReply { id: query.id, response: ClientResponse::Answer(text.into()) };
        clients.poll(info("b"), vec![reply("wrong device")])?;
        assert!(!worker.is_finished());
        clients.poll(info("a"), vec![reply("Rust")])?;
        assert!(matches!(worker.join().unwrap()?, ClientResponse::Answer(answer) if answer == "Rust"));
        Ok(())
    })?;
    assert!(clients.poll(info("a"), vec![])?.is_empty());
    Ok(())
}

#[test]
fn cancellation_and_disconnect_remove_pending_requests() -> Result<()> {
    let clients = ConnectedClients::default();
    clients.poll(info("a"), vec![])?;
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        let worker = scope.spawn(|| clients.query("a", ClientRequest::State, &cancelled));
        pending(&clients, info("a"));
        cancelled.store(true, Ordering::Relaxed);
        assert!(worker.join().unwrap().is_err());
    });
    assert!(clients.poll(info("a"), vec![])?.is_empty());
    clients.sessions.lock().unwrap().get_mut("a").unwrap().seen = Instant::now() - LEASE;
    assert!(clients.list().is_empty());
    assert!(clients.query("a", ClientRequest::State, &AtomicBool::new(false)).is_err());
    Ok(())
}

#[test]
fn capabilities_and_response_types_are_checked() -> Result<()> {
    let clients = ConnectedClients::default();
    let mut state_only = info("a");
    state_only.capabilities = vec!["state".into()];
    clients.poll(state_only.clone(), vec![])?;
    let ask = ClientRequest::Ask { thread: 1, question: "?".into(), choices: vec![] };
    assert!(clients.query("a", ask, &AtomicBool::new(false)).is_err());
    thread::scope(|scope| -> Result<()> {
        let worker = scope.spawn(|| clients.query("a", ClientRequest::State, &AtomicBool::new(false)));
        let query = pending(&clients, state_only.clone()).remove(0);
        let reply = ClientReply { id: query.id, response: ClientResponse::Answer("wrong type".into()) };
        clients.poll(state_only, vec![reply])?;
        assert!(worker.join().unwrap().is_err());
        Ok(())
    })
}
