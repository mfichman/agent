//! Workbench clients connected over a persistent server-push stream, and the queries
//! the agent sends them. Device queries belong to one stream. Command approvals go
//! to every capable stream and remain pending when a device reconnects. Clients
//! answer on separate authenticated requests tied to their device and the query ID.
use crate::protocol::*;
use crate::CancelToken;
use anyhow::{bail, ensure, Context, Result};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// At most this many queries may be pending for one client.
const MAX_PENDING: usize = 16;

pub struct ConnectedClients {
    state: Mutex<State>,
    next_id: AtomicU64,
    next_generation: AtomicU64,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Session>,
    approvals: BTreeMap<u64, (ClientQuery, mpsc::Sender<bool>)>,
}

struct Session {
    info: ClientInfo,
    generation: u64,
    stream: Option<mpsc::SyncSender<ServerEvent>>,
    pending: BTreeMap<u64, (ClientQuery, mpsc::Sender<ClientResponse>)>,
}

impl Session {
    fn can_approve(&self) -> bool {
        self.info.capabilities.contains(&Capability::ApproveRun)
    }

    fn snapshot(&self, approvals: impl Iterator<Item = ClientQuery>) -> Vec<ClientQuery> {
        let mut queries: Vec<_> = self.pending.values().map(|(query, _)| query.clone()).collect();
        if self.can_approve() {
            queries.extend(approvals);
        }
        queries.sort_by_key(|query| query.id);
        queries
    }
}

impl State {
    fn notify_approvers(&mut self, new_query: Option<&ClientQuery>) {
        let approvals = &self.approvals;
        self.sessions.retain(|_, session| {
            // A stalled stream must reconnect and take a snapshot rather than miss an approval.
            !session.can_approve()
                || session.stream.as_ref().is_some_and(|stream| {
                    let event = match new_query {
                        Some(query) => ServerEvent::Query(query.clone()),
                        None => ServerEvent::Snapshot(
                            session.snapshot(approvals.values().map(|(q, _)| q.clone())),
                        ),
                    };
                    stream.try_send(event).is_ok()
                })
        });
    }

    fn finish_approval(&mut self, id: u64) -> Option<mpsc::Sender<bool>> {
        let (_, reply) = self.approvals.remove(&id)?;
        self.notify_approvers(None);
        Some(reply)
    }
}

impl Default for ConnectedClients {
    fn default() -> Self {
        // IDs that differ across restarts keep a client from mistaking a new query for an old one.
        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        Self { state: Mutex::default(), next_id: AtomicU64::new(start), next_generation: AtomicU64::new(1) }
    }
}

impl ConnectedClients {
    /// Registers a client's stream and returns its generation plus the pending queries
    /// visible to it. A previous stream for the same device is told it was replaced.
    pub fn subscribe(
        &self,
        info: ClientInfo,
        stream: mpsc::SyncSender<ServerEvent>,
    ) -> Result<(u64, Vec<ClientQuery>)> {
        if info.platform.len() > 64 || info.capabilities.len() > 16 {
            bail!("Invalid client subscription");
        }
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        let (snapshot, replaced) = {
            let mut state = crate::lock(&self.state);
            let State { sessions, approvals } = &mut *state;
            let session = sessions.entry(info.id.clone()).or_insert_with(|| Session {
                info: info.clone(),
                generation,
                stream: None,
                pending: BTreeMap::new(),
            });
            let replaced = session.stream.take();
            session.info = info;
            session.generation = generation;
            session.stream = Some(stream);
            let snapshot = session.snapshot(approvals.values().map(|(query, _)| query.clone()));
            (snapshot, replaced)
        };
        if let Some(replaced) = replaced {
            let _ = replaced.try_send(ServerEvent::Replaced);
        }
        Ok((generation, snapshot))
    }

    /// Ends a session whose stream closed. Dropping the pending reply senders fails
    /// their waiting queries promptly. A stale generation (replaced stream) is a no-op.
    pub fn disconnect(&self, client: &str, generation: u64) {
        let mut state = crate::lock(&self.state);
        let sessions = &mut state.sessions;
        if sessions.get(client).is_some_and(|session| session.generation == generation) {
            sessions.remove(client);
        }
    }

    /// Pushes a change notification to every connected stream. Full channels drop the
    /// event: changes coalesce, and the next successful push still carries fresh state.
    pub fn broadcast_changed(&self) {
        let streams: Vec<_> = {
            let state = crate::lock(&self.state);
            state.sessions.values().filter_map(|session| session.stream.clone()).collect()
        };
        for stream in streams {
            let _ = stream.try_send(ServerEvent::Changed);
        }
    }

    /// Delivers a reply from the targeted device or the first eligible approver.
    pub fn reply(&self, client: &str, reply: ClientReply) -> Result<()> {
        let sender = {
            let mut state = crate::lock(&self.state);
            let State { sessions, approvals } = &mut *state;
            let session = sessions.get_mut(client).context("Client not connected")?;
            if approvals.contains_key(&reply.id) {
                ensure!(session.can_approve(), "Client does not support command approval");
                let ClientResponse::RunApproval { approved } = reply.response else {
                    bail!("Client returned the wrong response kind");
                };
                let sender = state.finish_approval(reply.id).context("Unknown or expired client query")?;
                let _ = sender.send(approved);
                return Ok(());
            }
            session.pending.remove(&reply.id).context("Unknown or expired client query")?.1
        };
        let _ = sender.send(reply.response);
        Ok(())
    }

    pub fn list(&self) -> Vec<ClientInfo> {
        let state = crate::lock(&self.state);
        let mut infos: Vec<_> =
            state.sessions.values().filter(|s| s.stream.is_some()).map(|s| s.info.clone()).collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        infos
    }

    fn remove_pending(&self, client: &str, id: u64) {
        if let Some(session) = crate::lock(&self.state).sessions.get_mut(client) {
            session.pending.remove(&id);
        }
    }

    pub fn approve_run(
        self: &Arc<Self>,
        thread: i64,
        command: RunCommand,
        reason: String,
        cancelled: &CancelToken,
    ) -> Result<bool> {
        let request = ClientRequest::ApproveRun { thread, command, reason };
        let timeout = request.timeout();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, reply) = mpsc::channel();
        {
            let mut state = crate::lock(&self.state);
            ensure!(
                state.sessions.values().any(Session::can_approve),
                "Command requires approval, but no approval-capable workbench is connected"
            );
            ensure!(state.approvals.len() < MAX_PENDING, "Too many commands awaiting approval");
            let query = ClientQuery { id, request };
            state.approvals.insert(id, (query.clone(), sender));
            state.notify_approvers(Some(&query));
        }

        let (wake_id, wake) = cancelled.subscribe();
        let clients = self.clone();
        std::thread::spawn(move || {
            if wake.recv().is_ok() {
                crate::lock(&clients.state).finish_approval(id);
            }
        });
        let result = reply.recv_timeout(timeout);
        cancelled.unsubscribe(wake_id);
        crate::lock(&self.state).finish_approval(id);
        match result {
            Ok(approved) => Ok(approved),
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("Command approval timed out"),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Command approval cancelled"),
        }
    }

    pub fn query(
        self: &Arc<Self>,
        client: &str,
        request: ClientRequest,
        cancelled: &CancelToken,
    ) -> Result<ClientResponse> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, reply) = mpsc::channel();
        let stream = {
            let mut state = crate::lock(&self.state);
            let sessions = &mut state.sessions;
            let session =
                sessions.get_mut(client).filter(|s| s.stream.is_some()).context("Client not connected")?;
            let capability = match request {
                ClientRequest::State => Capability::State,
                ClientRequest::Ask { .. } => Capability::Ask,
                ClientRequest::ApproveRun { .. } => bail!("Command approval must go to all approvers"),
            };
            if !session.info.capabilities.contains(&capability) {
                bail!("Client does not support {capability:?}");
            }
            if session.pending.len() >= MAX_PENDING {
                bail!("Client already has {MAX_PENDING} pending queries");
            }
            session.pending.insert(id, (ClientQuery { id, request: request.clone() }, sender));
            session.stream.clone().unwrap()
        };
        // Cancellation arrives on the token's channel; the watcher drops this query's
        // reply sender, which wakes the wait below immediately. Disconnect does the
        // same by clearing the session. Neither needs periodic checking.
        let (wake_id, wake) = cancelled.subscribe();
        let watcher_clients = self.clone();
        let watcher_client = client.to_string();
        std::thread::spawn(move || {
            if wake.recv().is_ok() {
                watcher_clients.remove_pending(&watcher_client, id);
            }
        });
        let deadline = Instant::now() + request.timeout();
        let pushed = stream.send(ServerEvent::Query(ClientQuery { id, request: request.clone() }));
        let response = if pushed.is_err() {
            Err(anyhow::anyhow!("Client disconnected"))
        } else {
            match reply.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(ClientResponse::Error(error)) => Err(anyhow::anyhow!(error)),
                Ok(response) => Ok(response),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(anyhow::anyhow!("Client query timed out")),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if cancelled.is_cancelled() {
                        Err(anyhow::anyhow!("Client query cancelled"))
                    } else {
                        Err(anyhow::anyhow!("Client disconnected"))
                    }
                }
            }
        };
        cancelled.unsubscribe(wake_id);
        self.remove_pending(client, id);
        let response = response?;
        if !matches!(
            (&request, &response),
            (ClientRequest::State, ClientResponse::State { .. })
                | (ClientRequest::Ask { .. }, ClientResponse::Answer(_))
        ) {
            bail!("Client returned the wrong response kind");
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
