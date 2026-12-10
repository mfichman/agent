use super::*;

#[cfg(feature = "snapshot")]
#[test]
fn image_previews_fetch_only_when_scrolled_into_view() {
    struct AttachmentList(Entity<Workbench>);
    impl Render for AttachmentList {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.0.update(cx, |this, cx| {
                let p = palette(cx);
                div()
                    .id("preview-scroll")
                    .w_full()
                    .h(px(180.))
                    .overflow_y_scroll()
                    .track_scroll(&this.transcript)
                    .children([1, 2].map(|id| {
                        this.attachment_row(10, &AttachmentRef { id, label: format!("Image {id}") }, &p, cx)
                    }))
            })
        }
    }

    let mut app = gpui::TestAppContext::single();
    app.update(gpui_component::init);
    let (actions, requests) = mpsc::channel();
    let window = app.add_window(|window, cx| {
        AttachmentList(cx.new(|cx| {
            let mut workbench = Workbench::new(
                String::new(),
                Box::new(move |action| actions.send(action).unwrap()),
                window,
                cx,
            );
            workbench.current = Some(ThreadView {
                thread: Thread { id: 10, ..Thread::default() },
                messages: vec![],
                usage: Usage::default(),
                queued: vec![],
            });
            workbench
        }))
    });
    let draw = |app: &mut gpui::TestAppContext| {
        app.update(|cx| cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx)).unwrap());
    };
    draw(&mut app);
    assert!(matches!(
        requests.try_recv(),
        Ok(Action::Request(Request::GetAttachment { thread: 10, attachment: 1 }))
    ));
    assert!(requests.try_recv().is_err(), "the second image is offscreen");

    window.update(&mut app, |list, _, cx| list.0.read(cx).transcript.scroll_to_bottom()).unwrap();
    draw(&mut app);
    assert!(matches!(
        requests.try_recv(),
        Ok(Action::Request(Request::GetAttachment { thread: 10, attachment: 2 }))
    ));
    draw(&mut app);
    assert!(requests.try_recv().is_err(), "repainting must not duplicate in-flight requests");
}

#[cfg(feature = "snapshot")]
#[test]
fn first_message_creates_a_thread_and_survives_request_failures() {
    let mut app = gpui::TestAppContext::single();
    app.update(gpui_component::init);
    let window = app.add_window(|_, _| gpui::Empty);
    let (actions, requests) = mpsc::channel();
    window
        .update(&mut app, |_, window, cx| {
            let workbench = cx.new(|cx| {
                Workbench::new(
                    String::new(),
                    Box::new(move |action| actions.send(action).unwrap()),
                    window,
                    cx,
                )
            });
            workbench.update(cx, |this, cx| {
                let mut overview = Overview {
                    projects: vec![Project { id: 1, name: "Empty project".into(), path: String::new() }],
                    threads: vec![Thread { id: 2, project: 2, ..Thread::default() }],
                    ..Overview::default()
                };
                // Another project has a thread; select the one with no threads.
                this.overview = overview.clone();
                this.select_project(Some(1), window, cx);
                assert!(matches!(requests.try_recv(), Ok(Action::ClearThread)));
                assert!(!this.can_compose());
                overview.models = vec![
                    ModelInfo { name: "default".into(), label: "Default".into() },
                    ModelInfo { name: "chosen".into(), label: "Chosen".into() },
                ];
                this.apply_overview(overview, window, cx);
                assert!(this.can_compose());
                this.send(window, cx); // Blank input must not create a thread.
                assert!(requests.try_recv().is_err());
                select(&this.models, Some("chosen".into()), window, cx);
                let draft = "  Fix this  ";
                this.composer.update(cx, |state, cx| state.set_value(draft, window, cx));

                for attempt in 0..2 {
                    this.send(window, cx);
                    this.send(window, cx); // No duplicate creation while waiting for the reply.
                    assert!(matches!(requests.try_recv(), Ok(Action::Request(Request::CreateThread {
                            project: 1, model, ..
                        })) if model == "chosen"));
                    assert!(requests.try_recv().is_err());
                    if attempt == 0 {
                        this.apply(Event::Opened(Err("Could not create thread".into())), window, cx);
                        assert_eq!(this.composer.read(cx).value(), draft);
                        assert!(this.can_compose());
                    }
                }

                let view = ThreadView {
                    thread: Thread { id: 3, project: 1, model: "chosen".into(), ..Thread::default() },
                    messages: vec![],
                    usage: Usage::default(),
                    queued: vec![],
                };
                this.apply(Event::Opened(Ok(view)), window, cx);
                assert!(matches!(requests.try_recv(), Ok(Action::Request(Request::Send {
                        thread: 3, text
                    })) if text == "Fix this"));
                this.apply(Event::Error("Could not send".into()), window, cx);
                assert_eq!(this.composer.read(cx).value(), draft);
                this.send(window, cx); // Retry in the new thread, without creating another one.
                assert!(matches!(requests.try_recv(), Ok(Action::Request(Request::Send {
                        thread: 3, text
                    })) if text == "Fix this"));
                this.apply(Event::Sent { thread: 3, text: "Fix this".into() }, window, cx);
                assert!(this.composer.read(cx).value().is_empty());
                assert!(requests.try_recv().is_err());
            });
        })
        .unwrap();
}

#[test]
fn delete_below_counts_only_rows_below_in_the_same_project() {
    let mut overview = Overview {
        threads: [
            (4, 1, ThreadState::Idle),
            (3, 1, ThreadState::Running),
            (2, 2, ThreadState::Running),
            (1, 1, ThreadState::Idle),
        ]
        .map(|(id, project, state)| Thread {
            id,
            project,
            state,
            title: format!("Thread {id}"),
            ..Thread::default()
        })
        .to_vec(),
        ..Overview::default()
    };
    assert!(DeleteTarget::ThreadsBelow(4).confirmation(&overview).is_none()); // Running target.
    assert!(DeleteTarget::ThreadsBelow(1).confirmation(&overview).is_none()); // Last row.
    let (_, description) = DeleteTarget::ThreadsBelow(3).confirmation(&overview).unwrap();
    assert!(description.starts_with("Delete 1 thread below “Thread 3”?"));
    overview.threads[1].state = ThreadState::Idle;
    let (_, description) = DeleteTarget::ThreadsBelow(4).confirmation(&overview).unwrap();
    assert!(description.starts_with("Delete 2 threads below “Thread 4”?"));
}

#[test]
fn sidebar_resize_leaves_room_for_the_conversation() {
    assert_eq!(clamp_sidebar_width(DEFAULT_SIDEBAR_WIDTH, px(1120.)), DEFAULT_SIDEBAR_WIDTH);
    assert_eq!(clamp_sidebar_width(px(40.), px(1120.)), px(152.));
    assert_eq!(clamp_sidebar_width(px(700.), px(1120.)), px(480.));
    assert_eq!(clamp_sidebar_width(px(400.), px(560.)), px(240.));
    assert_eq!(clamp_sidebar_width(px(400.), px(320.)), px(0.));
}
