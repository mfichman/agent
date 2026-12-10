use crate::protocol::*;
use anyhow::{bail, Result};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    time::{Duration, Instant},
};

pub trait Agent: Send {
    fn call(&mut self, request: &Request) -> Result<Response>;
}

pub trait Client: Send + Sync {
    fn query(&self, request: &ClientRequest, cancelled: &AtomicBool) -> Result<ClientResponse>;
    /// Role this client presents when polling. Defaults to `Full` for existing clients;
    /// the daemon's paired-device record is authoritative, so a client cannot escalate by
    /// returning `Full` here (the server assigns the stored role to `ClientInfo`).
    fn role(&self) -> DeviceRole {
        DeviceRole::Full
    }
    fn capabilities(&self) -> Vec<String> {
        vec!["state".into(), "ask".into()]
    }
}

pub trait Clients: Send + Sync {
    fn list(&self) -> Result<Vec<ClientInfo>>;
    fn get(&self, id: &str) -> Result<Arc<dyn Client>>;
}

pub fn wait_for_reply(
    reply: Receiver<ClientResponse>,
    cancelled: &AtomicBool,
    timeout: Duration,
    online: impl Fn() -> bool,
) -> Result<ClientResponse> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancelled.load(Ordering::Relaxed) {
            bail!("Client query cancelled");
        }
        if !online() {
            bail!("Client disconnected");
        }
        if Instant::now() >= deadline {
            bail!("Client query timed out");
        }
        match reply.recv_timeout(Duration::from_millis(100)) {
            Ok(ClientResponse::Error(error)) => bail!(error),
            Ok(response) => return Ok(response),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

#[derive(Default)]
pub struct ClientPoller {
    running: HashMap<u64, Arc<AtomicBool>>,
    completed: Option<(Sender<ClientReply>, Receiver<ClientReply>)>,
    replies: Vec<ClientReply>,
}

impl ClientPoller {
    pub fn poll(&mut self, agent: &mut dyn Agent, client: &Arc<dyn Client>) -> Result<()> {
        let (sender, receiver) = self.completed.get_or_insert_with(mpsc::channel);
        self.replies.extend(receiver.try_iter());
        let response = agent.call(&Request::PollClient {
            platform: std::env::consts::OS.into(),
            capabilities: client.capabilities(),
            replies: self.replies.clone(),
        })?;
        let queries = match response {
            Response::ClientQueries(queries) => queries,
            Response::Error(error) => bail!(error),
            _ => bail!("Expected client queries"),
        };
        self.replies.clear();
        if queries.len() > 16 {
            bail!("Too many client queries");
        }
        self.running.retain(|id, cancelled| {
            let active = queries.iter().any(|query| query.id == *id);
            if !active {
                cancelled.store(true, Ordering::Relaxed);
            }
            active
        });
        for query in queries {
            if self.running.contains_key(&query.id) {
                continue;
            }
            let cancelled = Arc::new(AtomicBool::new(false));
            self.running.insert(query.id, cancelled.clone());
            let (client, sender) = (client.clone(), sender.clone());
            std::thread::spawn(move || {
                let response = client
                    .query(&query.request, &cancelled)
                    .unwrap_or_else(|error| ClientResponse::Error(format!("{error:#}")));
                let _ = sender.send(ClientReply { id: query.id, response });
            });
        }
        Ok(())
    }
}

impl Drop for ClientPoller {
    fn drop(&mut self) {
        for cancelled in self.running.values() {
            cancelled.store(true, Ordering::Relaxed);
        }
    }
}

pub enum Action {
    Connect(String),
    Request(Request),
    ClearThread,
}

// Events pass one at a time through a channel, so a large reply needs no box.
#[allow(clippy::large_enum_variant)]
pub enum Event {
    Connected,
    Sent {
        thread: i64,
        text: String,
    },
    /// A user-requested open or creation, as distinct from a periodic thread refresh.
    Opened(Result<ThreadView, String>),
    Attachment {
        id: i64,
        result: Result<crate::protocol::AttachmentImage, String>,
    },
    Reply(Response),
    Error(String),
}

pub fn spawn(
    connect: impl Fn(&str) -> Result<Box<dyn Agent>> + Send + 'static,
    client: Arc<dyn Client>,
    notify: impl Fn(Event) + Send + 'static,
) -> Sender<Action> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut agent: Option<Box<dyn Agent>> = None;
        let mut selected = None;
        let mut poller = ClientPoller::default();
        loop {
            let (requests, direct) = match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(Action::Connect(profile)) => {
                    match connect(&profile) {
                        Ok(mut candidate) => match candidate.call(&Request::List) {
                            Ok(Response::Overview(overview)) => {
                                poller = ClientPoller::default();
                                if let Err(error) = poller.poll(candidate.as_mut(), &client) {
                                    notify(Event::Error(format!("{error:#}")));
                                    continue;
                                }
                                agent = Some(candidate);
                                selected = None;
                                notify(Event::Connected);
                                notify(Event::Reply(Response::Overview(overview)));
                            }
                            Ok(Response::Error(error)) => notify(Event::Error(error)),
                            Ok(_) => notify(Event::Error("Expected project list".into())),
                            Err(error) => notify(Event::Error(format!("{error:#}"))),
                        },
                        Err(error) => notify(Event::Error(format!("{error:#}"))),
                    }
                    continue;
                }
                Ok(Action::Request(request @ Request::GetAttachment { .. })) => (vec![request], true),
                Ok(Action::Request(request)) => (vec![request, Request::List], true),
                Ok(Action::ClearThread) => {
                    selected = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if agent.is_none() {
                        continue;
                    }
                    let mut requests = vec![Request::List];
                    if let Some(thread) = selected {
                        requests.push(Request::Open { thread });
                    }
                    (requests, false)
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            for request in requests {
                let reply = match &mut agent {
                    Some(agent) => agent.call(&request),
                    None => Ok(Response::Error("Connect to your agent first".into())),
                };
                if !apply_reply(&mut selected, request, direct, reply, &notify) {
                    break;
                }
            }
            if let Some(agent) = &mut agent {
                if let Err(error) = poller.poll(agent.as_mut(), &client) {
                    notify(Event::Error(format!("{error:#}")));
                }
            }
        }
    });
    sender
}

/// Maps an RPC reply into UI events and keeps the selected thread in sync on every client.
pub(crate) fn apply_reply(
    selected: &mut Option<i64>,
    request: Request,
    direct: bool,
    reply: Result<Response>,
    notify: impl Fn(Event),
) -> bool {
    let received = reply.is_ok();
    if let Request::GetAttachment { attachment: id, .. } = request {
        let result = match reply {
            Ok(Response::Attachment(image)) => Ok(image),
            Ok(Response::Error(error)) => Err(error),
            Ok(_) => Err("Expected an image attachment".into()),
            Err(error) => Err(format!("{error:#}")),
        };
        notify(Event::Attachment { id, result });
        return received;
    }
    if direct && matches!(request, Request::Open { .. } | Request::CreateThread { .. }) {
        let opened = match reply {
            Ok(Response::Thread(view)) => {
                *selected = Some(view.thread.id);
                Ok(view)
            }
            Ok(Response::Error(error)) => Err(error),
            Ok(_) => Err("Expected a chat".into()),
            Err(error) => Err(format!("{error:#}")),
        };
        notify(Event::Opened(opened));
        return received;
    }
    match reply {
        Ok(Response::Error(error)) => {
            if matches!(request, Request::Open { thread } if *selected == Some(thread)) {
                *selected = None;
            }
            notify(Event::Error(error));
        }
        Ok(reply) => {
            if let Response::Overview(overview) = &reply {
                if selected.is_some_and(|id| !overview.threads.iter().any(|thread| thread.id == id)) {
                    *selected = None;
                }
            }
            if matches!(reply, Response::Ok) {
                match request {
                    Request::Send { thread, text } => notify(Event::Sent { thread, text }),
                    Request::DeleteThread { thread } if *selected == Some(thread) => *selected = None,
                    _ => {}
                }
            }
            notify(Event::Reply(reply));
        }
        Err(error) => notify(Event::Error(format!("{error:#}"))),
    }
    received
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completed_replies_survive_a_failed_poll_without_repeating_the_query() -> Result<()> {
        struct Local(AtomicBool);
        impl Client for Local {
            fn query(&self, _: &ClientRequest, _: &AtomicBool) -> Result<ClientResponse> {
                assert!(!self.0.swap(true, Ordering::Relaxed), "Query executed twice");
                Ok(ClientResponse::State {
                    platform: "test".into(),
                    project: None,
                    thread: None,
                    view: "threads".into(),
                })
            }
        }
        struct Remote {
            failed: bool,
        }
        impl Agent for Remote {
            fn call(&mut self, request: &Request) -> Result<Response> {
                let Request::PollClient { replies, .. } = request else {
                    bail!("Expected poll");
                };
                if replies.is_empty() {
                    return Ok(Response::ClientQueries(vec![ClientQuery {
                        id: 7,
                        request: ClientRequest::State,
                    }]));
                }
                assert_eq!(replies.len(), 1);
                assert_eq!(replies[0].id, 7);
                if !self.failed {
                    self.failed = true;
                    bail!("Connection interrupted");
                }
                Ok(Response::ClientQueries(vec![]))
            }
        }
        let local: Arc<dyn Client> = Arc::new(Local(AtomicBool::new(false)));
        let mut remote = Remote { failed: false };
        let mut poller = ClientPoller::default();
        let deadline = Instant::now() + Duration::from_secs(2);
        while poller.poll(&mut remote, &local).is_ok() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(poller.replies.len(), 1);
        poller.poll(&mut remote, &local)?;
        assert!(poller.replies.is_empty());
        assert!(poller.running.is_empty());
        Ok(())
    }

    #[test]
    fn client_uses_an_injected_agent_without_sockets() -> Result<()> {
        #[derive(Default)]
        struct Fake {
            deleted: bool,
        }
        impl Agent for Fake {
            fn call(&mut self, request: &Request) -> Result<Response> {
                match request {
                    Request::List => Ok(Response::Overview(Overview {
                        threads: [9, 7]
                            .into_iter()
                            .filter(|&id| id == 9 || !self.deleted)
                            .map(|id| Thread { id, project: 1, ..Thread::default() })
                            .collect(),
                        ..Overview::default()
                    })),
                    Request::DeleteThreadsBelow { thread: 9 } => {
                        self.deleted = true;
                        Ok(Response::Ok)
                    }
                    Request::PollClient { .. } => Ok(Response::ClientQueries(vec![])),
                    Request::Open { thread: 7 } if !self.deleted => Ok(Response::Thread(ThreadView {
                        thread: Thread { id: 7, project: 1, ..Thread::default() },
                        messages: Vec::new(),
                        usage: Usage::default(),
                        queued: Vec::new(),
                    })),
                    Request::Open { .. } => Ok(Response::Error("Chat not found".into())),
                    _ => Ok(Response::Ok),
                }
            }
        }
        struct Local;
        impl Client for Local {
            fn query(&self, _: &ClientRequest, _: &AtomicBool) -> Result<ClientResponse> {
                bail!("No query expected");
            }
        }
        let (send, receive) = mpsc::channel();
        let client = spawn(
            |_| Ok(Box::new(Fake::default())),
            Arc::new(Local),
            move |e| {
                let _ = send.send(e);
            },
        );
        client.send(Action::Connect("test".into()))?;
        assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Connected));
        assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(_))));
        client.send(Action::Request(Request::Open { thread: 7 }))?;
        assert!(
            matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Opened(Ok(view)) if view.thread.id == 7)
        );
        assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(_))));
        assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(_))));
        assert!(
            matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Thread(view)) if view.thread.id == 7)
        );
        client.send(Action::Request(Request::DeleteThreadsBelow { thread: 9 }))?;
        assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Ok)));
        // Once the refreshed list omits thread 7, later polls only list and never try to reopen it.
        for _ in 0..3 {
            assert!(
                matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(view)) if view.threads.len() == 1)
            );
        }
        client.send(Action::Request(Request::Open { thread: 8 }))?;
        assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Opened(Err(_))));
        Ok(())
    }
}
