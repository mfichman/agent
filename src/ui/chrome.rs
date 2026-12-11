//! The window around the conversation: title bar, project tabs, chat sidebar, and delete menus.
use super::*;

/// Which edges of the title bar have window controls to separate from app content.
fn title_bar_dividers(window: &Window) -> (bool, bool) {
    let windowed = !window.is_fullscreen();
    (windowed && cfg!(target_os = "macos"), windowed && cfg!(target_os = "windows"))
}

fn title_bar_divider(p: &Palette) -> gpui::Div {
    div().w(px(1.)).h(px(18.)).flex_none().bg(p.line)
}

impl Workbench {
    pub(super) fn title_bar(&self, p: &Palette, window: &Window, cx: &mut Context<Self>) -> TitleBar {
        let (start_divider, end_divider) = title_bar_dividers(window);
        let mobile = mobile_layout(window);
        let bar = TitleBar::new()
            .h(px(36.))
            .when(mobile, |bar| bar.h(px(44.)))
            .window_controls(!cfg!(target_arch = "wasm32") && !window.is_fullscreen())
            .when(cfg!(target_os = "macos") && window.is_fullscreen(), |bar| bar.pl_3())
            .border_color(p.line);
        let brand = h_flex()
            .min_w_0()
            .gap_2p5()
            .when(start_divider, |brand| brand.pl_2().child(title_bar_divider(p)))
            .when(mobile && self.connected && !self.show_settings, |brand| {
                let label = if self.mobile_sidebar_open { "Close chats" } else { "Open chats" };
                brand.child(
                    Button::new("toggle-mobile-sidebar")
                        .icon(if self.mobile_sidebar_open { IconName::Close } else { IconName::Menu })
                        .ghost()
                        .size(px(44.))
                        .tooltip(label)
                        .accessibility_label(label)
                        .disabled(self.adding_project)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.mobile_sidebar_open = !this.mobile_sidebar_open;
                            cx.notify();
                        })),
                )
            })
            .child(
                gpui::svg()
                    .data(include_bytes!("../../assets/icon.svg"))
                    .size(px(24.))
                    .flex_none()
                    .text_color(p.ink),
            )
            .child(div().flex_none().text_size(px(12.)).font_weight(semibold()).child(APP_TITLE))
            .when(self.running(), |brand| {
                brand.child(
                    h_flex()
                        .flex_none()
                        .pl_2()
                        .gap_1p5()
                        .text_size(px(12.))
                        .text_color(p.signal)
                        .child(div().size(px(5.)).rounded_full().bg(p.signal))
                        .child("Working"),
                )
            });
        // Solid on mobile, to match the status bar color index.html gives iOS.
        let bar = if mobile {
            bar.bg(p.rail)
        } else {
            bar.bg(linear_gradient(90., linear_color_stop(p.rail, 0.), linear_color_stop(p.canvas, 1.)))
        };
        bar.child(brand).when(self.connected, |bar| bar.child(self.title_actions(p, end_divider, mobile, cx)))
    }

    pub(super) fn title_actions(
        &self,
        p: &Palette,
        end_divider: bool,
        mobile: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let control = |id, icon, label| {
            Button::new(id)
                .icon(icon)
                .ghost()
                .when(!mobile, |button| button.small())
                .tooltip(label)
                .accessibility_label(label)
        };
        let workbench = cx.weak_entity();
        let thread_disabled = self.project.is_none() || self.navigating() || self.overview.models.is_empty();
        let add = control("create", IconName::Plus, "Create")
            .disabled(self.adding_project || self.show_settings)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let project_view = workbench.clone();
                let thread_view = workbench.clone();
                menu.item(PopupMenuItem::new("New project").on_click(move |_, window, cx| {
                    let view = project_view.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = view.update(cx, |this, cx| this.add_project(window, cx));
                    });
                }))
                .item(PopupMenuItem::new("New thread").disabled(thread_disabled).on_click(
                    move |_, _, cx| {
                        let _ = thread_view.update(cx, |this, cx| this.new_chat(cx));
                    },
                ))
            });
        let settings = control("settings", IconName::Settings, "Settings")
            .disabled(self.adding_project)
            .toggled(self.show_settings)
            .when(self.show_settings, |button| button.bg(p.hover))
            .track_focus(&self.settings_toggle)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_settings(window, cx)));
        h_flex()
            .flex_none()
            .h_full()
            // Hide the title bar's drag hitbox behind these controls so Windows sends client clicks.
            .occlude()
            .gap_1()
            .pr_2()
            .child(add)
            .child(settings)
            .when(end_divider, |actions| actions.child(title_bar_divider(p).ml_1()))
    }

    pub(super) fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mobile_sidebar_open = false;
        self.show_settings = !self.show_settings;
        window.focus(&self.settings_toggle, cx);
        cx.notify();
    }

    pub(super) fn connect_screen(
        &self,
        p: &Palette,
        mobile: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let connect =
            Button::new("connect").label("Connect").primary().when(mobile, |button| button.large()).on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| {
                    let profile = this.profile.read(cx).value().to_string();
                    (this.actions)(Action::Connect(profile));
                    this.status = "Connecting".into();
                    cx.notify();
                }),
            );
        v_flex().size_full().items_center().justify_center().p_6().child(
            v_flex()
                .w_full()
                .max_w(px(520.))
                .gap_3()
                .child(div().text_size(px(22.)).font_weight(semibold()).child("Connect to your agent"))
                .child(
                    div()
                        .text_color(p.muted)
                        .child("Paste the device profile that agent pair created for this device."),
                )
                .child(Textarea::new(&self.profile).h(px(220.)))
                .child(
                    h_flex()
                        .gap_3()
                        .child(
                            div().flex_1().text_size(px(12.)).text_color(p.muted).child(self.status.clone()),
                        )
                        .child(connect),
                ),
        )
    }

    pub(super) fn delete_item(
        &self,
        target: DeleteTarget,
        workbench: gpui::WeakEntity<Self>,
    ) -> PopupMenuItem {
        PopupMenuItem::new(target.label())
            .icon(Icon::new(IconName::Close).size(px(18.)))
            .danger()
            .disabled(self.navigating() || target.confirmation(&self.overview).is_none())
            .on_click(move |_, window, cx| {
                let workbench = workbench.clone();
                // Let the menu close and restore focus before opening the confirmation dialog.
                window.defer(cx, move |window, cx| {
                    let _ = workbench.update(cx, |this, cx| this.confirm_delete(target, window, cx));
                });
            })
    }

    pub(super) fn confirm_delete(&self, target: DeleteTarget, window: &mut Window, cx: &mut Context<Self>) {
        if self.navigating() {
            return;
        }
        let Some((title, description)) = target.confirmation(&self.overview) else { return };
        let workbench = cx.weak_entity();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let workbench = workbench.clone();
            alert
                .confirm()
                .title(title)
                .description(description.clone())
                .ok_text(target.label())
                .ok_variant(gpui_component::button::ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    let _ = workbench.update(cx, |this, cx| {
                        if !this.navigating() && target.confirmation(&this.overview).is_some() {
                            this.request(target.request(), cx);
                        }
                    });
                    true
                })
        });
    }

    pub(super) fn chat_panes(
        &self,
        p: &Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let conversation = v_flex()
            .h_full()
            .flex_1()
            .min_w_0()
            .child(self.project_tabs(p, mobile_layout(window), cx))
            .child(self.conversation(p, window, cx));
        if mobile_layout(window) {
            let drawer_width = px(280.).min((window.viewport_size().width - px(48.)).max(px(0.)));
            return div()
                .relative()
                .size_full()
                .child(conversation)
                .when(self.mobile_sidebar_open, |content| {
                    content
                        .child(
                            div()
                                .id("mobile-sidebar-backdrop")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .bg(gpui::hsla(0., 0., 0., 0.45))
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.mobile_sidebar_open = false;
                                        cx.notify();
                                    }),
                                ),
                        )
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left_0()
                                .w(drawer_width)
                                .occlude()
                                .border_r_1()
                                .border_color(p.line)
                                .child(self.sidebar(drawer_width, p, true, cx)),
                        )
                })
                .into_any_element();
        }
        let sidebar_width = clamp_sidebar_width(self.sidebar_width, window.viewport_size().width);
        h_flex()
            .relative()
            .size_full()
            .child(self.sidebar(sidebar_width, p, false, cx))
            .child(conversation)
            // Put the divider on the conversation's first pixel, where the first selected
            // tab already draws its left edge. That way the two lines don't sit side by side.
            .child(
                div().absolute().top_0().bottom_0().left(sidebar_width).w_0().child(
                    resize_handle("sidebar-divider", Axis::Horizontal)
                        .on_drag(ResizeSidebar, |_, _, _, cx| cx.new(|_| ResizeSidebar)),
                ),
            )
            .on_drag_move(cx.listener(|this, drag: &DragMoveEvent<ResizeSidebar>, _, cx| {
                let width = drag.event.position.x - drag.bounds.origin.x;
                this.sidebar_width = clamp_sidebar_width(width, drag.bounds.size.width);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn project_tabs(&self, p: &Palette, mobile: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.overview.projects.iter().position(|project| Some(project.id) == self.project);
        let projects: Vec<_> = self.overview.projects.iter().map(|project| project.id).collect();
        let workbench = cx.weak_entity();
        let tab_height = px(if mobile { 38. } else { 32. });
        let marker_width = px(10.);
        // Tab adds a 1px border, a 4px gap and 12px of label padding. Center the 6px
        // dot between the outer edge and the label, relative to the prefix's own start.
        let dot_left = (px(1. + 4. + 12.) + marker_width) / 2. - px(1. + 3.);
        TabBar::new("projects")
            .h(tab_height)
            .w_full()
            .flex_none()
            .when(!self.overview.projects.is_empty(), |tabs| tabs.menu(true).pr_2())
            .max_width(px(192.))
            .context_menu(move |index, menu, _, cx| {
                if let (Some(&id), Some(view)) = (projects.get(index), workbench.upgrade()) {
                    return menu
                        .item(view.read(cx).delete_item(DeleteTarget::Project(id), workbench.clone()));
                }
                menu
            })
            .when(self.overview.projects.is_empty(), |tabs| {
                tabs.prefix(div().px_3().text_size(px(13.)).child("No projects yet"))
            })
            .when_some(active, |tabs, index| tabs.selected_index(index))
            .children(self.overview.projects.iter().enumerate().map(|(index, project)| {
                let id = project.id;
                let working =
                    self.overview.threads.iter().any(|t| {
                        t.project == id && self.thread_activity.dot(t.id) == Some(ThreadDot::Working)
                    });
                let start_slot = h_flex().relative().w(marker_width).h(tab_height).when(working, |slot| {
                    slot.child(
                        div()
                            .absolute()
                            .left(dot_left)
                            .top((tab_height - px(6.)) / 2.)
                            .size(px(6.))
                            .rounded_full()
                            .bg(p.signal),
                    )
                });
                // The selected tab already draws both of its edges. Continue the dividers across
                // the inactive tabs without drawing a second line beside the selected one.
                let divider = active != Some(index) && active != Some(index + 1);
                let end_slot = div().relative().w(marker_width).h(tab_height).when(divider, |slot| {
                    slot.child(div().absolute().right_0().top_0().bottom(px(1.)).w(px(1.)).bg(p.line))
                });
                Tab::new()
                    .label(project.name.clone())
                    .aria_label(if working {
                        format!("{} (working)", project.name)
                    } else {
                        project.name.clone()
                    })
                    .disabled(self.navigating())
                    // Balance the status slot so the label stays centered with or without a dot.
                    .prefix(start_slot)
                    .suffix(end_slot)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        if !this.navigating() && this.overview.projects.iter().any(|project| project.id == id)
                        {
                            this.select_project(Some(id), window, cx);
                        }
                    }))
            }))
    }

    pub(super) fn sidebar(
        &self,
        width: Pixels,
        p: &Palette,
        mobile: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.current.as_ref().map(|view| view.thread.id);
        let workbench = cx.weak_entity();
        let mut rows = self.overview.threads.iter().filter(|t| Some(t.project) == self.project).peekable();
        let empty =
            rows.peek().is_none().then(|| {
                div().px_1p5().py_1().text_size(px(12.)).text_color(p.muted).child(
                    if self.project.is_none() { "Add a project to get started" } else { "No threads yet" },
                )
            });
        let rows = rows
            .map(|thread| {
                let id = thread.id;
                let active = selected == Some(id);
                let status = match self.thread_activity.dot(id) {
                    Some(ThreadDot::Working) => Some((p.signal, "Working")),
                    Some(ThreadDot::Unread) => Some((p.unread, "Unread completion")),
                    None => None,
                };
                let workbench = workbench.clone();
                h_flex()
                    .id(("thread", id as u64))
                    .when_some(status, |row, (_, label)| {
                        row.aria_label(format!("{} ({label})", thread.title))
                    })
                    .h(px(if mobile { 38. } else { 30. }))
                    .pl(px(6.))
                    .pr_2p5()
                    .gap_1()
                    .rounded(px(7.))
                    .cursor_pointer()
                    .when(active, |row| row.bg(p.raised).border_1().border_color(p.line))
                    .when(!active, |row| row.hover(|row| row.bg(p.hover)))
                    // Reserve space for the status dot so titles stay aligned.
                    .child(
                        h_flex()
                            .w(px(16.))
                            .flex_none()
                            .justify_center()
                            .when_some(status, |gutter, (color, _)| {
                                gutter.child(div().size(px(6.)).rounded_full().bg(color))
                            }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(14.))
                            .when(active, |text| text.font_weight(semibold()))
                            .child(thread.title.clone()),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.visit_thread(id, cx);
                    }))
                    .context_menu(move |menu, _, cx| {
                        if let Some(view) = workbench.upgrade() {
                            let view = view.read(cx);
                            return menu
                                .item(view.delete_item(DeleteTarget::Thread(id), workbench.clone()))
                                .item(view.delete_item(DeleteTarget::ThreadsBelow(id), workbench.clone()));
                        }
                        menu
                    })
            })
            .collect::<Vec<_>>();
        v_flex().w(width).h_full().flex_none().bg(p.rail).p_3().gap_2().child(
            div()
                .id("threads")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .child(v_flex().gap_0p5().children(rows).children(empty)),
        )
    }
}
