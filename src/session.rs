use crate::protocol::*;
use anyhow::{bail, Result};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        mpsc::{self, Sender},
        Arc,
    },
};

/// The daemon as a client sees it: one-shot requests, plus a push stream.
pub trait Agent: Send {
    fn call(&mut self, request: &Request) -> Result<Response>;
    /// Opens the server-push event stream. Default: this agent cannot stream.
    fn subscribe(&mut self, _platform: &str, _capabilities: &[Capability]) -> Result<Box<dyn EventSource>> {
        bail!("This client cannot subscribe to daemon events")
    }
}

/// A blocking source of pushed daemon events. `None` is terminal (the stream was
/// replaced by a newer one for this device); transient drops are reconnected
/// inside the source and resynchronised with a fresh snapshot.
pub trait EventSource: Send {
    fn next_event(&mut self) -> Option<ServerEvent>;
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
    /// A user-requested open or creation, as distinct from a change-driven refresh.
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
    Query { id: u64, request: ClientRequest, reply: QueryReply },
    Forget(u64),
}

/// Answers one pushed query. Sending routes back through the owning session (or
/// browser worker), which forwards it to the daemon as an authenticated reply
/// for this device and query id. No polling of completed replies.
#[derive(Clone)]
pub struct QueryReply {
    answer: Arc<dyn Fn(ClientResponse) + Send + Sync>,
}

impl QueryReply {
    pub fn send(&self, response: ClientResponse) {
        (self.answer)(response);
    }
}

/// Tracks queries shown to the workbench so each is shown once, and forgotten
/// when a (re)subscription snapshot no longer lists it or the stream closes.
pub(crate) struct ClientTracker {
    pending: HashSet<u64>,
    answer: Arc<dyn Fn(ClientReply) + Send + Sync>,
}

impl ClientTracker {
    pub(crate) fn new(answer: Arc<dyn Fn(ClientReply) + Send + Sync>) -> Self {
        Self { pending: HashSet::new(), answer }
    }

    pub(crate) fn query(&mut self, query: ClientQuery, notify: &impl Fn(Incoming)) {
        if !self.pending.insert(query.id) {
            return;
        }
        let answer = self.answer.clone();
        let id = query.id;
        let reply = QueryReply { answer: Arc::new(move |response| answer(ClientReply { id, response })) };
        notify(Incoming::Query { id, request: query.request, reply });
    }

    /// Reconciles with the daemon's pending set on (re)subscribe: forgets settled
    /// queries without reopening them, shows any still pending.
    pub(crate) fn snapshot(&mut self, queries: Vec<ClientQuery>, notify: &impl Fn(Incoming)) {
        let active: HashSet<u64> = queries.iter().map(|query| query.id).collect();
        let stale: Vec<u64> = self.pending.iter().filter(|id| !active.contains(id)).copied().collect();
        for id in stale {
            self.pending.remove(&id);
            notify(Incoming::Forget(id));
        }
        for query in queries {
            self.query(query, notify);
        }
    }

    pub(crate) fn forget_all(&mut self, notify: &impl Fn(Incoming)) {
        for id in self.pending.drain().collect::<Vec<_>>() {
            notify(Incoming::Forget(id));
        }
    }
}

enum Internal {
    Action(Action),
    Server(u64, ServerEvent),
    StreamClosed(u64),
    Reply(ClientReply),
}

pub fn spawn(
    connect: impl Fn(&str) -> Result<Box<dyn Agent>> + Send + 'static,
    capabilities: Vec<Capability>,
    notify: impl Fn(Incoming) + Send + Sync + 'static,
) -> Sender<Action> {
    let (actions_tx, actions_rx) = mpsc::channel::<Action>();
    let (tx, rx) = mpsc::channel::<Internal>();
    // Bridge the public handle into the session channel; the stream reader and
    // query answers join the same channel, so the session blocks on one receiver
    // and wakes for actions, pushes, and answers alike. No timer.
    let bridge_tx = tx.clone();
    std::thread::spawn(move || {
        for action in actions_rx {
            if bridge_tx.send(Internal::Action(action)).is_err() {
                break;
            }
        }
    });
    let notify: Arc<dyn Fn(Incoming) + Send + Sync> = Arc::new(notify);
    std::thread::spawn(move || {
        let mut session: Option<(Box<dyn Agent>, ClientTracker)> = None;
        let mut selected = None;
        let mut generation: u64 = 0;
        let mut buffered: VecDeque<Internal> = VecDeque::new();
        let platform = std::env::consts::OS;
        loop {
            let message = match buffered.pop_front() {
                Some(message) => message,
                None => match rx.recv() {
                    Ok(message) => message,
                    Err(_) => break,
                },
            };
            match message {
                Internal::Action(Action::Connect(profile)) => {
                    generation += 1;
                    let gen = generation;
                    let result = (|| {
                        let mut agent = connect(&profile)?;
                        let overview = overview(agent.call(&Request::List)?)?;
                        let answer = {
                            let tx = tx.clone();
                            Arc::new(move |reply: ClientReply| {
                                let _ = tx.send(Internal::Reply(reply));
                            }) as Arc<dyn Fn(ClientReply) + Send + Sync>
                        };
                        let tracker = ClientTracker::new(answer);
                        let mut source = agent.subscribe(platform, &capabilities)?;
                        let reader_tx = tx.clone();
                        std::thread::spawn(move || {
                            while let Some(event) = source.next_event() {
                                if reader_tx.send(Internal::Server(gen, event)).is_err() {
                                    break;
                                }
                            }
                            let _ = reader_tx.send(Internal::StreamClosed(gen));
                        });
                        Ok::<_, anyhow::Error>((agent, tracker, overview))
                    })();
                    match result {
                        Ok((agent, tracker, overview)) => {
                            selected = None;
                            notify(Incoming::Event(Event::Connected));
                            notify(Incoming::Event(Event::Reply(Response::Overview(overview))));
                            session = Some((agent, tracker));
                        }
                        Err(error) => notify(Incoming::Event(Event::Error(format!("{error:#}")))),
                    }
                }
                Internal::Action(Action::ClearThread) => selected = None,
                Internal::Action(Action::Request(request)) => {
                    let (requests, direct) = refresh_requests(Some(request), selected);
                    for request in requests {
                        let reply = match &mut session {
                            Some((agent, _)) => agent.call(&request),
                            None => Ok(Response::Error("Connect to your agent first".into())),
                        };
                        if !apply_reply(&mut selected, request, direct, reply, |event| {
                            notify(Incoming::Event(event));
                        }) {
                            break;
                        }
                    }
                }
                Internal::Reply(reply) => {
                    if let Some((agent, _)) = &mut session {
                        let result =
                            agent.call(&Request::ReplyQuery { reply }).and_then(|response| match response {
                                Response::Ok => Ok(()),
                                Response::Error(error) => bail!(error),
                                _ => bail!("Expected acknowledgement"),
                            });
                        if let Err(error) = result {
                            notify(Incoming::Event(Event::Error(format!("{error:#}"))));
                        }
                    }
                }
                Internal::Server(gen, ServerEvent::Changed) if gen == generation => {
                    // Collapse a burst of changes already queued into one refresh;
                    // anything else keeps its place in line.
                    loop {
                        match rx.try_recv() {
                            Ok(Internal::Server(queued_gen, ServerEvent::Changed)) if queued_gen == gen => {}
                            Ok(message) => buffered.push_back(message),
                            Err(_) => break,
                        }
                    }
                    if session.is_some() {
                        let (requests, direct) = refresh_requests(None, selected);
                        for request in requests {
                            let reply = match &mut session {
                                Some((agent, _)) => agent.call(&request),
                                None => Ok(Response::Error("Connect to your agent first".into())),
                            };
                            if !apply_reply(&mut selected, request, direct, reply, |event| {
                                notify(Incoming::Event(event));
                            }) {
                                break;
                            }
                        }
                    }
                }
                Internal::Server(gen, ServerEvent::Query(query)) if gen == generation => {
                    if let Some((_, tracker)) = &mut session {
                        tracker.query(query, &|message| notify(message));
                    }
                }
                Internal::Server(gen, ServerEvent::Snapshot(queries)) if gen == generation => {
                    if let Some((_, tracker)) = &mut session {
                        tracker.snapshot(queries, &|message| notify(message));
                    }
                }
                Internal::Server(_, ServerEvent::Replaced) => {}
                Internal::Server(_, _) => {}
                Internal::StreamClosed(gen) if gen == generation => {
                    if let Some((_, tracker)) = &mut session {
                        tracker.forget_all(&|message| notify(message));
                    }
                    notify(Incoming::Event(Event::Error(
                        "Event stream closed; reconnect to receive live updates".into(),
                    )));
                }
                Internal::StreamClosed(_) => {}
            }
        }
    });
    actions_tx
}

pub(crate) fn overview(reply: Response) -> Result<Overview> {
    match reply {
        Response::Overview(overview) => Ok(overview),
        Response::Error(error) => bail!(error),
        _ => bail!("Expected project list"),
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
