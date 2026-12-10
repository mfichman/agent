//! Workbench clients connected over a persistent server-push stream, and the queries
//! the agent sends them. The daemon pushes each query on the client's stream as it is
//! created; the client answers on a separate authenticated one-shot request bound to
//! its device and the query id. Presence is a live stream: disconnecting removes the
//! session (and fails its pending queries) instead of a poll lease expiring.
use crate::protocol::*;
use crate::CancelToken;
use anyhow::{bail, Context, Result};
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
    sessions: Mutex<HashMap<String, Session>>,
    next_id: AtomicU64,
    next_generation: AtomicU64,
}

struct Session {
    info: ClientInfo,
    generation: u64,
    stream: Option<mpsc::SyncSender<ServerEvent>>,
    pending: BTreeMap<u64, (ClientQuery, mpsc::Sender<ClientResponse>)>,
}

impl Session {
    /// Only workbenches that can approve commands see approval requests.
    fn visible(&self, query: &ClientQuery) -> bool {
        !matches!(query.request, ClientRequest::ApproveRun { .. })
            || self.info.capabilities.contains(&Capability::ApproveRun)
    }
}

impl Default for ConnectedClients {
    fn default() -> Self {
        // IDs that differ across restarts keep a client from mistaking a new query for an old one.
        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        Self {
            sessions: Mutex::default(),
            next_id: AtomicU64::new(start),
            next_generation: AtomicU64::new(1),
        }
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
            let mut sessions = crate::lock(&self.sessions);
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
            let snapshot = session
                .pending
                .values()
                .map(|(query, _)| query)
                .filter(|query| session.visible(query))
                .cloned()
                .collect();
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
        let mut sessions = crate::lock(&self.sessions);
        if sessions.get(client).is_some_and(|session| session.generation == generation) {
            sessions.remove(client);
        }
    }

    /// Pushes a change notification to every connected stream. Full channels drop the
    /// event: changes coalesce, and the next successful push still carries fresh state.
    pub fn broadcast_changed(&self) {
        let streams: Vec<_> = {
            let sessions = crate::lock(&self.sessions);
            sessions.values().filter_map(|session| session.stream.clone()).collect()
        };
        for stream in streams {
            let _ = stream.try_send(ServerEvent::Changed);
        }
    }

    /// Delivers a reply from the device that received the query. Replies from any
    /// other device, for unknown queries, or hidden by capability are rejected.
    pub fn reply(&self, client: &str, reply: ClientReply) -> Result<()> {
        let sender = {
            let mut sessions = crate::lock(&self.sessions);
            let session = sessions.get_mut(client).context("Client not connected")?;
            match session.pending.get(&reply.id) {
                Some((query, _)) if session.visible(query) => session.pending.remove(&reply.id).unwrap().1,
                _ => bail!("Unknown or expired client query"),
            }
        };
        let _ = sender.send(reply.response);
        Ok(())
    }

    pub fn list(&self) -> Vec<ClientInfo> {
        let sessions = crate::lock(&self.sessions);
        let mut infos: Vec<_> =
            sessions.values().filter(|s| s.stream.is_some()).map(|s| s.info.clone()).collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        infos
    }

    fn remove_pending(&self, client: &str, id: u64) {
        if let Some(session) = crate::lock(&self.sessions).get_mut(client) {
            session.pending.remove(&id);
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
            let mut sessions = crate::lock(&self.sessions);
            let session =
                sessions.get_mut(client).filter(|s| s.stream.is_some()).context("Client not connected")?;
            let capability = match request {
                ClientRequest::State => Capability::State,
                ClientRequest::Ask { .. } => Capability::Ask,
                ClientRequest::ApproveRun { .. } => Capability::ApproveRun,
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
                | (ClientRequest::ApproveRun { .. }, ClientResponse::RunApproval { .. })
        ) {
            bail!("Client returned the wrong response kind");
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests;
