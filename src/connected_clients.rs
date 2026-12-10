//! Clients that poll the daemon, and the queries the agent sends them. A client picks up its
//! queries when it polls and answers them in a later poll; there is no listener on the client.
use crate::protocol::*;
use anyhow::{bail, Context, Result};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A client that has not polled for this long is gone.
const LEASE: Duration = Duration::from_secs(10);

pub struct ConnectedClients {
    sessions: Mutex<HashMap<String, Session>>,
    next_id: AtomicU64,
}

struct Session {
    info: ClientInfo,
    seen: Instant,
    pending: BTreeMap<u64, (ClientQuery, mpsc::Sender<ClientResponse>)>,
}

impl Session {
    /// Only workbenches that can approve commands see approval requests.
    fn visible(&self, query: &ClientQuery) -> bool {
        !matches!(query.request, ClientRequest::ApproveRun { .. })
            || self.info.capabilities.iter().any(|cap| cap == RUN_APPROVAL_CAPABILITY)
    }
}

impl Default for ConnectedClients {
    fn default() -> Self {
        // IDs that differ across restarts keep a client from mistaking a new query for an old one.
        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
        Self { sessions: Mutex::default(), next_id: AtomicU64::new(start) }
    }
}

impl ConnectedClients {
    /// Records a client's poll and its replies, and returns the queries waiting for it.
    pub fn poll(&self, info: ClientInfo, replies: Vec<ClientReply>) -> Result<Vec<ClientQuery>> {
        if info.platform.len() > 64
            || info.capabilities.len() > 16
            || info.capabilities.iter().any(|s| s.len() > 64)
            || replies.len() > 16
        {
            bail!("Invalid client poll");
        }
        let mut sessions = crate::lock(&self.sessions);
        sessions.retain(|_, session| session.seen.elapsed() < LEASE || !session.pending.is_empty());
        let session = sessions.entry(info.id.clone()).or_insert_with(|| Session {
            info: info.clone(),
            seen: Instant::now(),
            pending: BTreeMap::new(),
        });
        session.info = info;
        session.seen = Instant::now();
        for reply in replies {
            if session.pending.get(&reply.id).is_some_and(|(query, _)| session.visible(query)) {
                let (_, sender) = session.pending.remove(&reply.id).unwrap();
                let _ = sender.send(reply.response);
            }
        }
        let queries = session.pending.values().map(|(query, _)| query);
        Ok(queries.filter(|query| session.visible(query)).cloned().collect())
    }
}

impl crate::client::Clients for ConnectedClients {
    fn list(&self) -> Vec<ClientInfo> {
        let sessions = crate::lock(&self.sessions);
        let mut infos: Vec<_> =
            sessions.values().filter(|s| s.seen.elapsed() < LEASE).map(|s| s.info.clone()).collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        infos
    }

    fn query(&self, client: &str, request: ClientRequest, cancelled: &AtomicBool) -> Result<ClientResponse> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (sender, reply) = mpsc::channel();
        {
            let mut sessions = crate::lock(&self.sessions);
            let session = sessions.get_mut(client).filter(|s| s.seen.elapsed() < LEASE);
            let session = session.context("Client not connected")?;
            let capability = match request {
                ClientRequest::State => "state",
                ClientRequest::Ask { .. } => "ask",
                ClientRequest::ApproveRun { .. } => RUN_APPROVAL_CAPABILITY,
            };
            if !session.info.capabilities.iter().any(|s| s == capability) {
                bail!("Client does not support {capability}");
            }
            if session.pending.len() >= 16 {
                bail!("Client already has 16 pending queries");
            }
            session.pending.insert(id, (ClientQuery { id, request: request.clone() }, sender));
        }
        let online = || crate::lock(&self.sessions).get(client).is_some_and(|s| s.seen.elapsed() < LEASE);
        let deadline = Instant::now() + request.timeout();
        let response = loop {
            if cancelled.load(Ordering::Relaxed) {
                break Err(anyhow::anyhow!("Client query cancelled"));
            }
            if !online() {
                break Err(anyhow::anyhow!("Client disconnected"));
            }
            if Instant::now() >= deadline {
                break Err(anyhow::anyhow!("Client query timed out"));
            }
            match reply.recv_timeout(Duration::from_millis(100)) {
                Ok(ClientResponse::Error(error)) => break Err(anyhow::anyhow!(error)),
                Ok(response) => break Ok(response),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => break Err(error.into()),
            }
        };
        if let Some(session) = crate::lock(&self.sessions).get_mut(client) {
            session.pending.remove(&id);
        }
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
