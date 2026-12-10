use crate::protocol::*;
use anyhow::{bail, ensure, Result};
use std::{
    collections::HashMap,
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

/// The daemon as a client sees it: one request, one response.
pub trait Agent: Send {
    fn call(&mut self, request: &Request) -> Result<Response>;
}

/// The clients connected to the daemon, as the agent sees them: it can list them and ask them things.
pub trait Clients: Send + Sync {
    fn list(&self) -> Vec<ClientInfo>;
    /// Sends a query to a client and waits for its answer, a timeout, or cancellation.
    fn query(
        &self,
        client: &str,
        request: ClientRequest,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<ClientResponse>;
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

pub enum Incoming {
    Event(Event),
    Query { id: u64, request: ClientRequest, reply: Sender<ClientResponse> },
    Forget(u64),
}

#[derive(Default)]
pub(crate) struct ClientPoller {
    pending: HashMap<u64, Receiver<ClientResponse>>,
    replies: Vec<ClientReply>,
}

impl ClientPoller {
    pub(crate) fn request(&mut self, platform: &str, capabilities: &[String]) -> Request {
        self.replies.extend(
            self.pending.iter().filter_map(|(&id, reply)| {
                reply.try_recv().ok().map(|response| ClientReply { id, response })
            }),
        );
        Request::PollClient {
            platform: platform.into(),
            capabilities: capabilities.to_vec(),
            replies: self.replies.clone(),
        }
    }

    pub(crate) fn received(&mut self, queries: Vec<ClientQuery>, notify: &impl Fn(Incoming)) {
        // Keep completed replies until a poll succeeds, so reconnecting does not reopen questions.
        self.replies.clear();
        self.pending.retain(|id, _| {
            let active = queries.iter().any(|query| query.id == *id);
            if !active {
                notify(Incoming::Forget(*id));
            }
            active
        });
        for ClientQuery { id, request } in queries {
            self.pending.entry(id).or_insert_with(|| {
                let (reply, receiver) = mpsc::channel();
                notify(Incoming::Query { id, request, reply });
                receiver
            });
        }
    }
}

pub fn spawn(
    connect: impl Fn(&str) -> Result<Box<dyn Agent>> + Send + 'static,
    capabilities: Vec<String>,
    notify: impl Fn(Incoming) + Send + 'static,
) -> Sender<Action> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut session = None;
        let mut selected = None;
        let event = |event| notify(Incoming::Event(event));
        let platform = std::env::consts::OS;
        loop {
            let direct = match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(Action::Connect(profile)) => {
                    let result = (|| {
                        let mut agent = connect(&profile)?;
                        let overview = overview(agent.call(&Request::List)?)?;
                        let mut poller = ClientPoller::default();
                        let queries = client_queries(agent.call(&poller.request(platform, &capabilities))?)?;
                        Ok::<_, anyhow::Error>((agent, poller, overview, queries))
                    })();
                    match result {
                        Ok((agent, mut poller, overview, queries)) => {
                            selected = None;
                            event(Event::Connected);
                            event(Event::Reply(Response::Overview(overview)));
                            poller.received(queries, &notify);
                            session = Some((agent, poller));
                        }
                        Err(error) => event(Event::Error(format!("{error:#}"))),
                    }
                    continue;
                }
                Ok(Action::Request(request)) => Some(request),
                Ok(Action::ClearThread) => {
                    selected = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Timeout) if session.is_none() => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let (requests, direct) = refresh_requests(direct, selected);
            for request in requests {
                let reply = match &mut session {
                    Some((agent, _)) => agent.call(&request),
                    None => Ok(Response::Error("Connect to your agent first".into())),
                };
                if !apply_reply(&mut selected, request, direct, reply, event) {
                    break;
                }
            }
            if let Some((agent, poller)) = &mut session {
                match agent.call(&poller.request(platform, &capabilities)).and_then(client_queries) {
                    Ok(queries) => poller.received(queries, &notify),
                    Err(error) => event(Event::Error(format!("{error:#}"))),
                }
            }
        }
    });
    sender
}

pub(crate) fn overview(reply: Response) -> Result<Overview> {
    match reply {
        Response::Overview(overview) => Ok(overview),
        Response::Error(error) => bail!(error),
        _ => bail!("Expected project list"),
    }
}

pub(crate) fn client_queries(reply: Response) -> Result<Vec<ClientQuery>> {
    match reply {
        Response::ClientQueries(queries) => {
            ensure!(queries.len() <= 16, "Too many client queries");
            Ok(queries)
        }
        Response::Error(error) => bail!(error),
        _ => bail!("Expected client queries"),
    }
}

pub(crate) fn refresh_requests(direct: Option<Request>, selected: Option<i64>) -> (Vec<Request>, bool) {
    match direct {
        Some(request @ Request::GetAttachment { .. }) => (vec![request], true),
        Some(request) => (vec![request, Request::List], true),
        None => {
            let mut requests = vec![Request::List];
            if let Some(thread) = selected {
                requests.push(Request::Open { thread });
            }
            (requests, false)
        }
    }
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
mod tests;
