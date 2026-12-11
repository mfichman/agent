//! The conversation column: messages, thoughts, tool runs, and image attachments.
use super::*;

impl Workbench {
    pub(super) fn conversation(
        &self,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mobile = mobile_layout(window);
        // Messages and composer share one reading column, at most 760px wide.
        let column = |content: gpui::Div| content.w_full().max_w(px(760.)).mx_auto().px_4();
        let messages = self.current.as_ref().map(|view| view.messages.as_slice()).unwrap_or_default();
        let transcript = if messages.is_empty() {
            let hint = if self.project.is_none() {
                "Click Add project above to get started."
            } else if self.overview.models.is_empty() {
                "Add an API key in Settings to choose a model."
            } else if self.current.is_none() && self.project_is_empty() {
                "Send a message to start the first thread in this project."
            } else if self.current.is_none() {
                "Select a chat in the sidebar or click + to start one."
            } else {
                "Describe a change, ask about the code, or paste an error."
            };
            column(v_flex())
                .pt(window.viewport_size().height / 5.)
                .gap_2()
                .child(div().text_size(px(22.)).font_weight(semibold()).child(if self.opening {
                    "Opening chat"
                } else {
                    "What should we work on?"
                }))
                .child(div().text_color(p.muted).child(hint))
        } else {
            column(v_flex()).py_7().gap(px(22.)).children(self.message_rows(messages, mobile, p, cx))
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                div()
                    .id("transcript")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.transcript)
                    .child(transcript)
                    .children(self.queue_panel(p, mobile, cx).map(column)),
            )
            .child(
                column(v_flex())
                    .pb_2p5()
                    .gap_2()
                    .children(self.question_panel(p, mobile, cx))
                    .child(self.composer_box(p, window, cx))
                    .child(self.status_line(p)),
            )
    }

    pub(super) fn message_rows(
        &self,
        messages: &[Message],
        mobile: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let results: HashMap<_, _> =
            messages.iter().filter_map(|m| m.call_id.as_ref().map(|id| (id, &m.text))).collect();
        let mut groups = completed_tool_groups(messages, self.running()).peekable();
        let mut hide_tools = false;
        let mut rows = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            if message.role == Role::Tool {
                if let (Some(attachment), Some(view)) = (&message.attachment, &self.current) {
                    rows.push(self.attachment_row(view.thread.id, attachment, p, cx));
                }
                continue;
            }
            if message.role == Role::User {
                hide_tools = false;
            }
            if message.role == Role::Thought {
                rows.push(self.thought_row(index, &message.text, mobile, p, cx));
                continue;
            }
            // A summary of the model's own reasoning shows the same way, before what it wrote.
            if !message.thinking.is_empty() {
                rows.push(self.thought_row(index, &message.thinking, mobile, p, cx));
            }
            if !message.text.is_empty() {
                rows.push(match message.role {
                    Role::User => h_flex()
                        .justify_end()
                        .child(
                            div()
                                .max_w(relative(0.8))
                                .px_3p5()
                                .py_2p5()
                                .rounded(px(16.))
                                .bg(p.raised)
                                .border_1()
                                .border_color(p.line)
                                .text_size(px(16.))
                                .child(message.text.clone()),
                        )
                        .into_any_element(),
                    Role::Notice | Role::Fallback => v_flex()
                        .gap_1()
                        .text_color(p.muted)
                        .child(div().text_size(px(12.)).font_weight(semibold()).child(
                            if message.role == Role::Notice { "Run stopped" } else { "Switched model" },
                        ))
                        .child(message.text.clone())
                        .into_any_element(),
                    role => v_flex()
                        .gap_1p5()
                        .when(role != Role::Assistant, |m| {
                            m.child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(semibold())
                                    .text_color(p.muted)
                                    .child("Another thread"),
                            )
                        })
                        .child(TextView::markdown(("message", index), message.text.clone()).selectable(true))
                        .into_any_element(),
                });
            }
            if let Some((_, count)) = groups.next_if(|&(first, _)| first == index) {
                let (open, summary) = self.disclosure(Disclosure::ToolGroup(index), mobile, p, cx);
                let label = format!("{count} tool {}", if count == 1 { "run" } else { "runs" });
                rows.push(summary.child(div().text_size(px(13.)).child(label)).into_any_element());
                hide_tools = !open;
            }
            // On expansion, put each call back where it originally appeared in the conversation.
            if !hide_tools {
                for call in &message.calls {
                    rows.push(self.tool_row(call, results.get(&call.id).map(|t| t.as_str()), mobile, p, cx));
                }
            }
        }
        rows
    }

    pub(super) fn attachment_row(
        &self,
        thread: i64,
        attachment: &AttachmentRef,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let id = attachment.id;
        let preview = self.image_previews.get(&id);
        let placeholder =
            |text: String, color| div().text_sm().text_color(color).child(text).into_any_element();
        let content = match preview {
            Some(ImagePreview::Ready(image)) => gpui::img(image.clone())
                .id(("attachment-image", id as usize))
                .size_full()
                .with_loading(|| div().child("Decoding image…").into_any_element())
                .with_fallback(|| div().child("Could not display this image").into_any_element())
                .into_any_element(),
            Some(ImagePreview::Failed(error)) => placeholder(error.clone(), p.danger),
            Some(ImagePreview::Loading) => placeholder("Loading image…".into(), p.muted),
            None => div().into_any_element(),
        };
        v_flex()
            .gap_2()
            .p_3()
            .rounded(px(8.))
            .border_1()
            .border_color(p.line)
            .child(div().truncate().text_sm().text_color(p.muted).child(attachment.label.clone()))
            .child(
                div()
                    .relative()
                    .flex()
                    .justify_center()
                    .items_center()
                    .w_full()
                    .h(px(340.))
                    .bg(p.raised)
                    .child(content)
                    .when(preview.is_none() && self.can_load_images(), |slot| {
                        let workbench = cx.weak_entity();
                        slot.child(
                            canvas(
                                |_, _, _| (),
                                move |bounds, (), window, cx| {
                                    // The scroll clip is final at paint time, including scroll-to-bottom.
                                    let clip =
                                        window.content_mask().bounds.intersect(&visible_bounds(window));
                                    if clip.size.width > px(0.)
                                        && clip.size.height > px(0.)
                                        && bounds.intersects(&clip)
                                    {
                                        window.defer(cx, move |_, cx| {
                                            let _ = workbench.update(cx, |this, cx| {
                                                this.load_visible_attachment(thread, id, cx);
                                            });
                                        });
                                    }
                                },
                            )
                            .absolute()
                            .inset_0(),
                        )
                    }),
            )
            .into_any_element()
    }

    pub(super) fn disclosure(
        &self,
        section: Disclosure,
        mobile: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> (bool, gpui::Stateful<gpui::Div>) {
        let open = self.expanded.contains(&section);
        let id: gpui::ElementId = match &section {
            Disclosure::ToolGroup(index) => ("tool-group", *index).into(),
            Disclosure::Thought(index) => ("thought", *index).into(),
            Disclosure::Tool(id) => SharedString::from(format!("tool-{id}")).into(),
        };
        let summary = h_flex()
            .id(id)
            .h(px(if mobile { 32. } else { 24. }))
            .gap_2()
            .cursor_pointer()
            .text_color(p.muted)
            .hover(|row| row.text_color(p.ink))
            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.expanded.remove(&section) {
                    this.expanded.insert(section.clone());
                }
                cx.notify();
            }));
        (open, summary)
    }

    /// A collapsed thought from a model or a saved conversation: one line that
    /// opens to show it.
    pub(super) fn thought_row(
        &self,
        index: usize,
        text: &str,
        mobile: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (open, summary) = self.disclosure(Disclosure::Thought(index), mobile, p, cx);
        v_flex()
            .gap_1p5()
            .child(summary.child(div().text_size(px(13.)).child("Thought")))
            .when(open, |row| {
                row.child(
                    div().pl_5().border_l_2().border_color(p.line).text_color(p.muted).child(
                        TextView::markdown(("thought-text", index), text.to_string()).selectable(true),
                    ),
                )
            })
            .into_any_element()
    }

    pub(super) fn tool_row(
        &self,
        call: &ToolCall,
        result: Option<&str>,
        mobile: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (status, color) = match result {
            Some(text) if text.starts_with("Error:") => ("failed", p.danger),
            Some(_) => ("completed", p.muted),
            None => ("running", p.signal),
        };
        let mono = cx.theme().mono_font_family.clone();
        let (open, summary) = self.disclosure(Disclosure::Tool(call.id.clone()), mobile, p, cx);
        let summary = summary
            .child(div().font_family(mono.clone()).text_size(px(13.)).child(call.name.clone()))
            .child(div().text_size(px(12.)).text_color(color).child(status));
        v_flex()
            .gap_1p5()
            .child(summary)
            .when(open, |row| {
                let details = format!(
                    "Input\n{}\n\nOutput\n{}",
                    serde_json::to_string_pretty(&call.arguments).unwrap_or_default(),
                    result.unwrap_or("Waiting for result…")
                );
                row.child(
                    div()
                        .p_3()
                        .rounded(px(8.))
                        .bg(p.rail)
                        .border_1()
                        .border_color(p.line)
                        .font_family(mono)
                        .text_size(px(12.))
                        .text_color(p.muted)
                        .child(details),
                )
            })
            .into_any_element()
    }
}
