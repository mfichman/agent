//! Below the transcript: command approvals, questions, the queue, the composer, and status.
use super::*;

impl Workbench {
    pub(super) fn run_approval_panel(
        &self,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let request = self.run_approvals.front()?;
        let id = request.id;
        let origin = self
            .overview
            .threads
            .iter()
            .find(|thread| thread.id == request.thread)
            .map_or_else(|| format!("Thread {}", request.thread), |thread| thread.title.clone());
        let command = &request.command;
        let details = format!(
            "Executable  {:?}\nDirectory   {:?}\nTimeout     {} s\nArguments   {:?}",
            command.program, command.directory, command.timeout_secs, command.args
        );
        let mobile = mobile_layout(window);
        let deny = Button::new(("deny-run", id))
            .label("Deny")
            .outline()
            .when(!mobile, |button| button.small())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.decide_run(id, false, cx)));
        let approve = Button::new(("approve-run", id))
            .label("Run once")
            .primary()
            .when(!mobile, |button| button.small())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.decide_run(id, true, cx)));
        Some(
            div().flex_none().border_t_1().border_color(p.signal).bg(p.raised).px_4().py_3().child(
                v_flex()
                    .mx_auto()
                    .w_full()
                    .max_w(px(740.))
                    .gap_2()
                    .child(div().font_weight(semibold()).child("Approve command"))
                    .child(div().text_size(px(12.)).text_color(p.muted).truncate().child(origin))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(semibold())
                            .text_color(p.signal)
                            .child(request.reason.clone()),
                    )
                    .child(
                        div()
                            .id(("run-command", id))
                            .max_h((visible_bounds(window).size.height * 0.28).min(px(180.)))
                            .overflow_y_scroll()
                            .rounded(px(8.))
                            .bg(p.rail)
                            .p_2()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_size(px(12.))
                            .child(details),
                    )
                    .child(h_flex().justify_end().gap_2().child(deny).child(approve)),
            ),
        )
    }

    pub(super) fn question_panel(
        &self,
        p: &Palette,
        mobile: bool,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let question = self.questions.front()?;
        let answer = self.answer.read(cx).value();
        let choices: Vec<_> = question
            .choices
            .iter()
            .enumerate()
            .map(|(index, choice)| {
                let value = choice.clone();
                h_flex()
                    .id(("choice", index))
                    .h(px(if mobile { 40. } else { 32. }))
                    .px_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(p.line)
                    .cursor_pointer()
                    .hover(|row| row.bg(p.hover).border_color(p.signal))
                    .text_size(px(13.))
                    .child(div().truncate().child(choice.clone()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.answer(ClientResponse::Answer(value.clone()), window, cx)
                    }))
            })
            .collect();
        let dismiss = Button::new("dismiss")
            .label("Dismiss")
            .outline()
            .when(!mobile, |button| button.small())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                this.answer(ClientResponse::Error("User dismissed the question".into()), window, cx)
            }));
        let submit = Button::new("answer")
            .label("Answer")
            .primary()
            .when(!mobile, |button| button.small())
            .disabled(answer.trim().is_empty())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let answer = this.answer.read(cx).value().to_string();
                this.answer(ClientResponse::Answer(answer), window, cx)
            }));
        Some(
            v_flex()
                .p_3p5()
                .gap_2p5()
                .rounded(px(14.))
                .bg(p.raised)
                .border_1()
                .border_color(p.signal)
                .child(div().text_size(px(12.)).font_weight(semibold()).text_color(p.signal).child(
                    match self.overview.threads.iter().find(|t| t.id == question.thread) {
                        Some(thread) if Some(thread.id) != self.current.as_ref().map(|v| v.thread.id) => {
                            format!("Question from {}", thread.title)
                        }
                        _ => "The agent is asking".into(),
                    },
                ))
                .child(question.text.clone())
                .children(choices)
                .child(Input::new(&self.answer).when(!mobile, |input| input.small()))
                .child(h_flex().gap_2().justify_end().child(dismiss).child(submit)),
        )
    }

    pub(super) fn queue_panel(&self, p: &Palette, mobile: bool, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let view = self.current.as_ref().filter(|view| !view.queued.is_empty())?;
        let thread = view.thread.id;
        let running = self.running();
        let title = if running { "Queued messages" } else { "Queue paused" };
        let resume = Button::new("resume-queue")
            .label("Resume queue")
            .outline()
            .xsmall()
            .when(mobile, |button| button.small())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.status = "Ready".into();
                this.request(Request::ResumeQueue { thread }, cx);
            }));
        Some(
            v_flex().gap_1().pb_4().child(
                v_flex()
                    .px_3()
                    .py_2()
                    .rounded(px(12.))
                    .border_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(semibold())
                                    .text_color(p.muted)
                                    .child(format!("{title} ({})", view.queued.len())),
                            )
                            .when(!running, |header| header.child(resume)),
                    )
                    .children(view.queued.iter().map(|message| {
                        let id = message.id;
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(message.text.trim().lines().next().unwrap_or("").to_string()),
                            )
                            .child(
                                Button::new(format!("remove-queued-{id}"))
                                    .icon(IconName::Close)
                                    .tooltip("Remove queued message")
                                    .ghost()
                                    .xsmall()
                                    .when(mobile, |button| button.small())
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.status = "Ready".into();
                                        this.request(
                                            Request::RemoveQueuedMessage { thread, message: id },
                                            cx,
                                        );
                                    })),
                            )
                    })),
            ),
        )
    }

    pub(super) fn composer_box(
        &self,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mobile = mobile_layout(window);
        let running = self.running();
        let empty = self.composer.read(cx).value().trim().is_empty();
        let can_compose = self.can_compose();
        let can_send = can_compose && !empty && !self.sending;
        let queueing = running || self.current.as_ref().is_some_and(|v| !v.queued.is_empty());
        let send = Button::new("send")
            .icon(IconName::ArrowUp)
            .tooltip(if queueing { "Queue message" } else { "Send" })
            .disabled(!can_send)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.send(window, cx)));
        let stop = Button::new("stop").icon(IconName::Square).tooltip("Stop and pause queue").on_click(
            cx.listener(|this, _: &ClickEvent, _, cx| {
                if let Some(thread) = this.current.as_ref().map(|v| v.thread.id) {
                    this.request(Request::Cancel { thread }, cx);
                }
            }),
        );
        let models = Select::new(&self.models)
            .when(!mobile, |select| select.small())
            .placeholder("Model")
            .disabled(running || self.opening || self.overview.projects.is_empty());
        let efforts = Select::new(&self.efforts)
            .when(!mobile, |select| select.small())
            .disabled(running || self.opening || self.current.is_none());
        let radius = px(16.);
        let composer = v_flex()
            .overflow_hidden()
            .p_3()
            .pl_3p5()
            .gap_2p5()
            .rounded(radius)
            .bg(p.raised)
            .border_1()
            .border_color(p.line)
            .child(
                Textarea::new(&self.composer)
                    .appearance(false)
                    .when(mobile, |input| {
                        input.max_h((visible_bounds(window).size.height - px(176.)).clamp(px(40.), px(160.)))
                    })
                    .disabled(!can_compose),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .when(mobile, |field| field.flex_1().min_w_0())
                            .when(!mobile, |field| field.w(px(260.)))
                            .child(models),
                    )
                    .child(div().w(px(if mobile { 120. } else { 170. })).child(efforts))
                    .when(!mobile, |row| row.child(div().flex_1()))
                    .when(running, |row| {
                        row.child(stop.outline().rounded(px(15.)).when(!mobile, |b| b.small()))
                    })
                    .child(send.primary().rounded(px(15.)).when(!mobile, |b| b.small())),
            );
        // Overlay the sweep outside the composer's overflow mask so it can cover the border itself.
        div().relative().child(composer).when(running, |frame| frame.child(composer_sweep(radius, p.signal)))
    }

    pub(super) fn status_line(&self, p: &Palette) -> impl IntoElement {
        let running = self.running();
        let usage = self.current.as_ref().map(|view| {
            let usage = &view.usage;
            let tokens = grouped(usage.input + usage.output);
            format!("{} for {tokens} tokens", cost(usage.cost_nanousd, usage.unpriced_calls))
        });
        h_flex()
            .h(px(16.))
            .px_1()
            .gap_3()
            .text_size(px(12.))
            .text_color(p.muted)
            .child(div().flex_1().truncate().when(running, |text| text.text_color(p.signal)).child(
                if running && self.status == "Ready" { "Working".to_string() } else { self.status.clone() },
            ))
            .children(usage)
    }
}

/// Reveal a moving slice of the rounded outline, including both top corner arcs.
fn composer_sweep(radius: Pixels, color: Hsla) -> impl IntoElement {
    div().absolute().inset_0().with_animation(
        "sweep",
        Animation::new(Duration::from_millis(1600)).repeat(),
        move |sweep, t| {
            sweep.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, (), window, _| {
                        let radius = Corners::from(radius).clamp_radii_for_quad_size(bounds.size);
                        let width = bounds.size.width;
                        let sweep_width = width * 0.33;
                        let left = (width + sweep_width) * t - sweep_width;
                        let start = left.max(px(0.));
                        let end = (left + sweep_width).min(width);
                        if end > start {
                            let clip = Bounds::new(
                                bounds.origin + point(start, px(0.)),
                                size(end - start, radius.top_left),
                            );
                            window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                                window.paint_quad(
                                    outline(bounds, color, Default::default())
                                        .corner_radii(radius)
                                        .border_widths(px(2.)),
                                );
                            });
                        }
                    },
                )
                .size_full(),
            )
        },
    )
}
