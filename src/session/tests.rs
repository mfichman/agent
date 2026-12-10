use super::*;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn tracker_shows_each_query_once_and_forgets_it_on_snapshot() -> Result<()> {
    let (send, receive) = mpsc::channel();
    let notify = |message| {
        let _ = send.send(message);
    };
    let (answers, answered) = mpsc::channel::<ClientReply>();
    let answer: Arc<dyn Fn(ClientReply) + Send + Sync> = Arc::new(move |reply| {
        let _ = answers.send(reply);
    });
    let mut tracker = ClientTracker::new(answer);
    let query = || ClientQuery { id: 7, request: ClientRequest::State };
    tracker.query(query(), &notify);
    // A repeated push of the same query does not reopen it.
    tracker.query(query(), &notify);
    let Incoming::Query { id: 7, reply, .. } = receive.recv()? else {
        bail!("Expected state query");
    };
    assert!(receive.try_recv().is_err());
    reply.send(ClientResponse::State {
        platform: "test".into(),
        project: None,
        thread: None,
        view: "threads".into(),
    });
    let sent = answered.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(sent.id, 7);
    assert!(matches!(sent.response, ClientResponse::State { .. }));
    // A snapshot that omits the query settles it.
    tracker.snapshot(vec![], &notify);
    assert!(matches!(receive.recv()?, Incoming::Forget(7)));
    tracker.forget_all(&notify);
    assert!(receive.try_recv().is_err());
    Ok(())
}

struct FakeSource(std::sync::mpsc::Receiver<ServerEvent>);

impl EventSource for FakeSource {
    fn next_event(&mut self) -> Option<ServerEvent> {
        self.0.recv().ok()
    }
}

#[test]
fn client_refreshes_on_pushed_changes_without_any_timer() -> Result<()> {
    struct Fake {
        deleted: bool,
        events: Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<ServerEvent>>>>,
        replies: Sender<ClientReply>,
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
                Request::ReplyQuery { reply } => {
                    let _ = self.replies.send(reply.clone());
                    Ok(Response::Ok)
                }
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

        fn subscribe(
            &mut self,
            _platform: &str,
            _capabilities: &[Capability],
        ) -> Result<Box<dyn EventSource>> {
            let rx = self.events.lock().unwrap().take().context("stream taken")?;
            Ok(Box::new(FakeSource(rx)))
        }
    }
    use anyhow::Context;
    let (push, pushed) = mpsc::channel::<ServerEvent>();
    let pushed = Arc::new(std::sync::Mutex::new(Some(pushed)));
    let (reply_log, reply_seen) = mpsc::channel::<ClientReply>();
    let (events_tx, receive) = mpsc::channel();
    let (queries_tx, queries) = mpsc::channel::<(u64, QueryReply)>();
    let (forget_tx, forgets) = mpsc::channel::<u64>();
    let client = spawn(
        move |_| {
            Ok(Box::new(Fake { deleted: false, events: pushed.clone(), replies: reply_log.clone() })
                as Box<dyn Agent>)
        },
        vec![],
        move |message| match message {
            Incoming::Event(event) => {
                let _ = events_tx.send(event);
            }
            Incoming::Query { id, reply, .. } => {
                let _ = queries_tx.send((id, reply));
            }
            Incoming::Forget(id) => {
                let _ = forget_tx.send(id);
            }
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
    // A pushed change — with no further action and no timer — refreshes the
    // overview and the selected thread.
    push.send(ServerEvent::Changed)?;
    assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(_))));
    assert!(
        matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Thread(view)) if view.thread.id == 7)
    );
    // A pushed query reaches the workbench once; answering it forwards an
    // authenticated reply request for the same id.
    push.send(ServerEvent::Query(ClientQuery {
        id: 42,
        request: ClientRequest::Ask { thread: 7, question: "Language?".into(), choices: vec![] },
    }))?;
    let (id, reply) = queries.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(id, 42);
    reply.send(ClientResponse::Answer("Rust".into()));
    let sent = reply_seen.recv_timeout(Duration::from_secs(2))?;
    assert_eq!(sent.id, 42);
    assert!(matches!(sent.response, ClientResponse::Answer(answer) if answer == "Rust"));
    client.send(Action::Request(Request::DeleteThreadsBelow { thread: 9 }))?;
    assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Ok)));
    assert!(
        matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(view)) if view.threads.len() == 1)
    );
    // Thread 7 vanished from that refreshed list, so a later pushed change
    // lists only and never tries to reopen it.
    push.send(ServerEvent::Changed)?;
    assert!(
        matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Reply(Response::Overview(view)) if view.threads.len() == 1)
    );
    assert!(matches!(receive.recv_timeout(Duration::from_millis(150)), Err(mpsc::RecvTimeoutError::Timeout)));
    // A snapshot omitting the answered query forgets it.
    push.send(ServerEvent::Snapshot(vec![]))?;
    assert_eq!(forgets.recv_timeout(Duration::from_secs(2))?, 42);
    client.send(Action::Request(Request::Open { thread: 8 }))?;
    assert!(matches!(receive.recv_timeout(Duration::from_secs(2))?, Event::Opened(Err(_))));
    Ok(())
}
