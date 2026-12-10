use crate::{
    client::{self, Client, Clients},
    protocol::*,
};
use anyhow::{bail, Context, Result};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Default)]
pub struct ConnectedClients(Mutex<HashMap<String, Arc<RemoteClient>>>);

struct RemoteClient {
    state: Mutex<Session>,
    next_id: AtomicU64,
}

struct Session {
    info: ClientInfo,
    seen: Instant,
    pending: BTreeMap<u64, (ClientQuery, mpsc::Sender<ClientResponse>)>,
}

const LEASE: Duration = Duration::from_secs(10);

impl ConnectedClients {
    /// The daemon-assigned role of a connected device, if it is currently connected.
    pub fn role(&self, id: &str) -> Result<DeviceRole> {
        let clients = self.0.lock().map_err(|_| anyhow::anyhow!("Client registry lock poisoned"))?;
        let client = clients.get(id).context("Client not connected")?;
        let state = client.state.lock().map_err(|_| anyhow::anyhow!("Client session lock poisoned"))?;
        if state.seen.elapsed() >= LEASE {
            bail!("Client disconnected");
        }
        Ok(state.info.role)
    }

    /// Whether a connected device may issue `request` under its assigned role. Unknown or
    /// disconnected devices may issue nothing.
    pub fn allows(&self, id: &str, request: &Request) -> bool {
        self.role(id).is_ok_and(|role| role.allows(request.required_role()))
    }

    pub fn poll(&self, info: ClientInfo, replies: Vec<ClientReply>) -> Result<Vec<ClientQuery>> {
        if info.platform.len() > 64
            || info.capabilities.len() > 16
            || info.capabilities.iter().any(|s| s.len() > 64)
            || replies.len() > 16
        {
            bail!("Invalid client poll");
        }
        let mut clients = self.0.lock().map_err(|_| anyhow::anyhow!("Client registry lock poisoned"))?;
        clients.retain(|_, client| {
            client.state.lock().is_ok_and(|state| state.seen.elapsed() < LEASE || !state.pending.is_empty())
        });
        let client = clients
            .entry(info.id.clone())
            .or_insert_with(|| {
                Arc::new(RemoteClient {
                    state: Mutex::new(Session {
                        info: info.clone(),
                        seen: Instant::now(),
                        pending: BTreeMap::new(),
                    }),
                    next_id: AtomicU64::new(
                        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64,
                    ),
                })
            })
            .clone();
        drop(clients);
        let mut state = client.state.lock().map_err(|_| anyhow::anyhow!("Client session lock poisoned"))?;
        state.info = info;
        state.seen = Instant::now();
        for reply in replies {
            if let Some((_, sender)) = state.pending.remove(&reply.id) {
                let _ = sender.send(reply.response);
            }
        }
        Ok(state.pending.values().map(|(query, _)| query.clone()).collect())
    }
}

impl Clients for ConnectedClients {
    fn list(&self) -> Result<Vec<ClientInfo>> {
        let clients = self.0.lock().map_err(|_| anyhow::anyhow!("Client registry lock poisoned"))?;
        let mut infos = Vec::new();
        for client in clients.values() {
            let state = client.state.lock().map_err(|_| anyhow::anyhow!("Client session lock poisoned"))?;
            if state.seen.elapsed() < LEASE {
                infos.push(state.info.clone());
            }
        }
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(infos)
    }

    fn get(&self, id: &str) -> Result<Arc<dyn Client>> {
        let clients = self.0.lock().map_err(|_| anyhow::anyhow!("Client registry lock poisoned"))?;
        let client = clients.get(id).context("Client not connected")?;
        if client.state.lock().map_err(|_| anyhow::anyhow!("Client session lock poisoned"))?.seen.elapsed()
            >= LEASE
        {
            bail!("Client disconnected");
        }
        Ok(client.clone())
    }
}

impl Client for RemoteClient {
    fn query(&self, request: &ClientRequest, cancelled: &AtomicBool) -> Result<ClientResponse> {
        let (sender, receiver) = mpsc::channel();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut state = self.state.lock().map_err(|_| anyhow::anyhow!("Client session lock poisoned"))?;
            if state.seen.elapsed() >= LEASE {
                bail!("Client disconnected");
            }
            let capability = match request {
                ClientRequest::State => "state",
                ClientRequest::Ask { .. } => "ask",
            };
            if !state.info.capabilities.iter().any(|s| s == capability) {
                bail!("Client does not support {capability}");
            }
            if state.pending.len() >= 16 {
                bail!("Client already has 16 pending queries");
            }
            state.pending.insert(id, (ClientQuery { id, request: request.clone() }, sender));
        }
        let result = client::wait_for_reply(receiver, cancelled, request.timeout(), || {
            self.state.lock().is_ok_and(|state| state.seen.elapsed() < LEASE)
        });
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(&id);
        }
        let response = result?;
        if !matches!(
            (request, &response),
            (ClientRequest::State, ClientResponse::State { .. })
                | (ClientRequest::Ask { .. }, ClientResponse::Answer(_))
        ) {
            bail!("Client returned the wrong response kind");
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn info(id: &str) -> ClientInfo {
        ClientInfo {
            id: id.into(),
            name: id.into(),
            platform: "test".into(),
            capabilities: vec!["state".into(), "ask".into()],
            role: DeviceRole::Full,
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
        let client = clients.get("a")?;
        let (done, result) = mpsc::channel();
        let worker = thread::spawn(move || {
            let response = client.query(
                &ClientRequest::Ask { thread: 3, question: "Language?".into(), choices: vec![] },
                &AtomicBool::new(false),
            );
            let _ = done.send(response);
        });
        let query = pending(&clients, info("a")).remove(0);
        clients.poll(
            info("b"),
            vec![ClientReply { id: query.id, response: ClientResponse::Answer("wrong device".into()) }],
        )?;
        assert!(matches!(result.try_recv(), Err(mpsc::TryRecvError::Empty)));
        clients.poll(
            info("a"),
            vec![ClientReply { id: query.id, response: ClientResponse::Answer("Rust".into()) }],
        )?;
        assert!(
            matches!(result.recv_timeout(Duration::from_secs(2))??,ClientResponse::Answer(answer) if answer=="Rust")
        );
        worker.join().unwrap();
        assert!(clients.poll(info("a"), vec![])?.is_empty());
        Ok(())
    }

    #[test]
    fn cancellation_and_disconnect_remove_pending_requests() -> Result<()> {
        let clients = ConnectedClients::default();
        clients.poll(info("a"), vec![])?;
        let client = clients.get("a")?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = cancelled.clone();
        let worker = thread::spawn(move || client.query(&ClientRequest::State, &cancel));
        pending(&clients, info("a"));
        cancelled.store(true, Ordering::Relaxed);
        assert!(worker.join().unwrap().is_err());
        assert!(clients.poll(info("a"), vec![])?.is_empty());
        let client = clients.0.lock().unwrap()["a"].clone();
        client.state.lock().unwrap().seen = Instant::now() - LEASE;
        assert!(clients.list()?.is_empty());
        assert!(clients.get("a").is_err());
        assert!(client.query(&ClientRequest::State, &AtomicBool::new(false)).is_err());
        Ok(())
    }

    #[test]
    fn device_roles_gate_requests() -> Result<()> {
        let clients = ConnectedClients::default();
        let mut read_only = info("ro");
        read_only.role = DeviceRole::ReadOnly;
        clients.poll(read_only, vec![])?;
        assert_eq!(clients.role("ro")?, DeviceRole::ReadOnly);
        // Read-only requests are allowed; mutating ones (incl. saving API keys) are not.
        assert!(clients.allows("ro", &Request::List));
        assert!(clients.allows("ro", &Request::Open { thread: 1 }));
        assert!(clients.allows("ro", &Request::GetAttachment { thread: 1, attachment: 1 }));
        assert!(!clients.allows("ro", &Request::Send { thread: 1, text: "hi".into() }));
        assert!(!clients.allows("ro", &Request::SetKey { key_env: "OPENAI_API_KEY".into(), key: "x".into() }));
        assert!(!clients.allows("ro", &Request::DeleteThread { thread: 1 }));
        assert!(!clients.allows("unknown", &Request::List));
        assert!(clients.role("unknown").is_err());
        Ok(())
    }

    #[test]
    fn capabilities_and_response_types_are_checked() -> Result<()> {
        let clients = ConnectedClients::default();
        let mut state_only = info("a");
        state_only.capabilities = vec!["state".into()];
        clients.poll(state_only.clone(), vec![])?;
        let client = clients.get("a")?;
        assert!(client
            .query(
                &ClientRequest::Ask { thread: 1, question: "?".into(), choices: vec![] },
                &AtomicBool::new(false)
            )
            .is_err());
        let worker = thread::spawn(move || client.query(&ClientRequest::State, &AtomicBool::new(false)));
        let query = pending(&clients, state_only.clone()).remove(0);
        clients.poll(
            state_only,
            vec![ClientReply { id: query.id, response: ClientResponse::Answer("wrong type".into()) }],
        )?;
        assert!(worker.join().unwrap().is_err());
        Ok(())
    }
}
