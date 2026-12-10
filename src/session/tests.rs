use super::*;
#[test]
fn completed_replies_survive_a_failed_poll_without_repeating_the_query() -> Result<()> {
    let (send, receive) = mpsc::channel();
    let notify = |message| {
        let _ = send.send(message);
    };
    let mut poller = ClientPoller::default();
    poller.received(vec![ClientQuery { id: 7, request: ClientRequest::State }], &notify);
    let Incoming::Query { id: 7, reply, .. } = receive.try_recv()? else {
        bail!("Expected state query");
    };
    reply.send(ClientResponse::State {
        platform: "test".into(),
        project: None,
        thread: None,
        view: "threads".into(),
    })?;

    // A failed request never calls received, so its reply is sent on the next poll.
    for _ in 0..2 {
        let Request::PollClient { replies, .. } = poller.request("test", &[]) else {
            bail!("Expected poll");
        };
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].id, 7);
    }
    poller.received(vec![], &notify);
    assert!(matches!(receive.try_recv()?, Incoming::Forget(7)));
    assert!(poller.replies.is_empty());
    assert!(poller.pending.is_empty());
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
    let (send, receive) = mpsc::channel();
    let client = spawn(
        |_| Ok(Box::new(Fake::default())),
        vec![],
        move |message| {
            if let Incoming::Event(event) = message {
                let _ = send.send(event);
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
