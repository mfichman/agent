//! The desktop and browser workbench, built with GPUI (Zed's UI framework) and gpui-component.
//!
use crate::{
    client::{Action, Event, Incoming},
    protocol::*,
};
use futures::{channel::mpsc::UnboundedReceiver, StreamExt};
#[cfg(not(target_arch = "wasm32"))]
use {
    crate::client::{self, Agent},
    anyhow::Result,
};
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod web;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
pub use web::run as run_web;
mod chrome;
mod composer;
mod project_dialog;
mod settings;
mod state;
mod transcript;

use state::{
    active_project, completed_tool_groups, cost, effort_label, grouped, project_chat, ThreadActivity,
    ThreadDot,
};

use gpui::{
    canvas, div, linear_color_stop, linear_gradient, outline, point, prelude::*, px, relative, rgb, size,
    Anchor, Animation, AnimationExt, App, Axis, Bounds, ClickEvent, ContentMask, Context, Corners,
    DragMoveEvent, Entity, Hsla, Pixels, ScrollHandle, SharedString, Subscription, Window, WindowOptions,
};
#[cfg(not(target_arch = "wasm32"))]
use gpui::{TitlebarOptions, WindowBounds};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState, Textarea, TextareaState},
    menu::{ContextMenuExt, DropdownMenu, PopupMenuItem},
    resizable::resize_handle,
    select::{Select, SelectEvent, SelectItem, SelectState},
    tab::{Tab, TabBar},
    text::TextView,
    v_flex, ActiveTheme, Disableable, Icon, IconName, Root, Sizable, Theme, TitleBar, WindowExt,
};
use project_dialog::{ProjectDialog, ProjectDialogEvent};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{mpsc, Arc},
    time::Duration,
};

const APP_TITLE: &str = "Clipmaxxer 9000";
const DEFAULT_SIDEBAR_WIDTH: Pixels = px(248.);

fn mobile_layout(window: &Window) -> bool {
    cfg!(target_arch = "wasm32") && window.viewport_size().width < px(768.)
}

/// The area above any keyboard and inside the safe areas, in window coordinates.
fn visible_bounds(window: &Window) -> Bounds<Pixels> {
    #[allow(unused_mut)]
    let mut visible = window.fully_visible_bounds();
    #[cfg(all(feature = "web", target_arch = "wasm32"))]
    {
        let overcount = px(web::bottom_inset_overcount(f32::from(window.viewport_size().height)));
        let bottom = (visible.bottom() + overcount).min(window.visual_viewport_bounds().bottom());
        visible.size.height = (bottom - visible.origin.y).max(px(0.));
    }
    visible
}

fn clamp_sidebar_width(width: Pixels, content_width: Pixels) -> Pixels {
    // Preserve room for the composer and its controls, even at minimum window size.
    let max_width = (content_width - px(320.)).clamp(px(0.), px(480.));
    width.clamp(px(152.).min(max_width), max_width)
}

struct ResizeSidebar;

impl Render for ResizeSidebar {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div() // The divider itself moves; no drag preview is needed.
    }
}

/// Neutral surfaces follow the OS theme. Amber (`signal`) is reserved for "the agent is working or needs you".
struct Palette {
    canvas: Hsla,
    rail: Hsla,
    raised: Hsla,
    hover: Hsla,
    line: Hsla,
    ink: Hsla,
    muted: Hsla,
    signal: Hsla,
    unread: Hsla,
    danger: Hsla,
}

fn palette(cx: &App) -> Palette {
    let dark = cx.theme().is_dark();
    let pick = |dark_color: u32, light_color: u32| -> Hsla {
        rgb(if dark { dark_color } else { light_color }).into()
    };
    Palette {
        canvas: pick(0x17191c, 0xf6f6f4),
        rail: pick(0x111315, 0xecece8),
        raised: pick(0x22252a, 0xffffff),
        hover: pick(0x2a2d33, 0xe4e4df),
        line: pick(0x2c3036, 0xdadad4),
        ink: pick(0xe8e6e1, 0x1c1d1f),
        muted: pick(0x8f9399, 0x676a70),
        signal: pick(0xe8a33d, 0xa86a0f),
        unread: pick(0x58c77d, 0x237b40),
        danger: pick(0xe5675c, 0xb3372c),
    }
}

/// Follows the OS light/dark setting and paints gpui-component's widgets with our palette.
fn apply_theme(window: Option<&mut Window>, cx: &mut App) {
    Theme::sync_system_appearance(window, cx);
    let p = palette(cx);
    Theme::update(cx, |theme| {
        #[cfg(target_arch = "wasm32")]
        {
            theme.font_family = "IBM Plex Sans".into();
            theme.mono_font_family = "Lilex".into();
        }
        theme.font_size = px(17.);
        theme.background = p.canvas;
        theme.foreground = p.ink;
        theme.muted = p.raised;
        theme.muted_foreground = p.muted;
        theme.border = p.line;
        theme.input = p.line;
        theme.ring = p.muted;
        theme.caret = p.ink;
        theme.selection = p.signal.opacity(0.35);
        theme.primary = p.ink;
        theme.primary_hover = p.ink.opacity(0.85);
        theme.primary_active = p.ink.opacity(0.75);
        theme.primary_foreground = p.canvas;
        theme.button_primary = p.ink;
        theme.button_primary_hover = p.ink.opacity(0.85);
        theme.button_primary_active = p.ink.opacity(0.75);
        theme.button_primary_foreground = p.canvas;
        theme.secondary = p.raised;
        theme.secondary_hover = p.hover;
        theme.secondary_foreground = p.ink;
        theme.accent = p.hover;
        theme.accent_foreground = p.ink;
        theme.popover = p.raised;
        theme.popover_foreground = p.ink;
        theme.list_hover = p.hover;
        theme.list_active = p.hover;
        theme.list_active_border = p.line;
        theme.sidebar = p.rail;
        theme.tab_bar = p.rail;
        theme.tab_active = p.canvas;
        theme.tab_foreground = p.muted;
        theme.tab_active_foreground = p.ink;
        theme.radius = px(8.);
    });
}

/// One entry of a dropdown: the value sent to the daemon and the label shown to the user.
#[derive(Clone)]
struct Choice {
    value: String,
    title: SharedString,
}

impl SelectItem for Choice {
    type Value = String;
    fn title(&self) -> SharedString {
        self.title.clone()
    }
    fn value(&self) -> &String {
        &self.value
    }
}

type Picker = Entity<SelectState<Vec<Choice>>>;

#[derive(Clone, Copy)]
enum DeleteTarget {
    Project(i64),
    Thread(i64),
    ThreadsBelow(i64),
}

impl DeleteTarget {
    fn label(self) -> &'static str {
        match self {
            Self::ThreadsBelow(_) => "Delete below",
            _ => "Delete",
        }
    }

    fn request(self) -> Request {
        match self {
            Self::Project(project) => Request::DeleteProject { project },
            Self::Thread(thread) => Request::DeleteThread { thread },
            Self::ThreadsBelow(thread) => Request::DeleteThreadsBelow { thread },
        }
    }

    /// The confirmation dialog's title and text, or `None` when there is nothing to delete
    /// or a thread it would delete is running.
    fn confirmation(self, overview: &Overview) -> Option<(&'static str, String)> {
        let count = |threads: Vec<&Thread>| {
            let idle = threads.iter().all(|t| t.state != "running");
            idle.then(|| {
                if threads.len() == 1 {
                    "1 thread".to_string()
                } else {
                    format!("{} threads", threads.len())
                }
            })
        };
        match self {
            Self::Project(id) => {
                let project = overview.projects.iter().find(|p| p.id == id)?;
                let threads = count(overview.threads.iter().filter(|t| t.project == id).collect())?;
                let text = format!(
                    "Delete {} and its {threads}? The folder and the agent's memory are kept.",
                    project.name
                );
                Some(("Delete project?", text))
            }
            Self::Thread(id) => {
                let thread = overview.threads.iter().find(|t| t.id == id && t.state != "running")?;
                let text =
                    format!("Delete “{}” and its conversation history? This can’t be undone.", thread.title);
                Some(("Delete thread?", text))
            }
            Self::ThreadsBelow(id) => {
                let (anchor, below) = overview.threads_below(id)?;
                let below: Vec<_> = below.collect();
                if below.is_empty() {
                    return None;
                }
                let threads = count(below)?;
                let text = format!(
                    "Delete {threads} below “{}”? This can’t be undone. The thread you chose will be kept.",
                    anchor.title
                );
                Some(("Delete threads below?", text))
            }
        }
    }
}

struct Question {
    id: u64,
    thread: i64,
    text: String,
    choices: Vec<String>,
    reply: mpsc::Sender<ClientResponse>,
}

struct RunApproval {
    id: u64,
    thread: i64,
    command: RunCommand,
    reply: mpsc::Sender<ClientResponse>,
}

fn workbench_capabilities() -> Vec<String> {
    vec!["state".into(), "ask".into(), RUN_APPROVAL_CAPABILITY.into()]
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Disclosure {
    ToolGroup(usize),
    Thought(usize),
    Tool(String),
}

enum ImagePreview {
    Loading,
    Ready(Arc<gpui::Image>),
    Failed(String),
}

struct Workbench {
    actions: Box<dyn Fn(Action)>,
    connected: bool,
    status: String,
    sending: bool,
    opening: bool,
    /// The text submitted to a project's first thread, waiting for its ID.
    first_message: Option<String>,
    overview: Overview,
    thread_activity: ThreadActivity,
    project: Option<i64>,
    sidebar_width: Pixels,
    mobile_sidebar_open: bool,
    last_chat: HashMap<i64, i64>,
    drafts: HashMap<i64, String>,
    current: Option<ThreadView>,
    expanded: HashSet<Disclosure>,
    image_previews: HashMap<i64, ImagePreview>,
    questions: VecDeque<Question>,
    run_approvals: VecDeque<RunApproval>,
    show_settings: bool,
    settings_toggle: gpui::FocusHandle,
    adding_project: bool,
    project_dialog: Entity<ProjectDialog>,
    project_return_focus: Option<gpui::WeakFocusHandle>,
    /// One masked key field per provider, by the provider's key variable name.
    keys: HashMap<String, Entity<InputState>>,
    transcript: ScrollHandle,
    profile: Entity<TextareaState>,
    composer: Entity<TextareaState>,
    answer: Entity<InputState>,
    models: Picker,
    efforts: Picker,
    _subscriptions: Vec<Subscription>,
}

impl Workbench {
    fn new(
        profile: String,
        actions: Box<dyn Fn(Action)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let line = |placeholder: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let composer = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 10)
                .submit_on_enter(true)
                .placeholder("Ask for a change, a review, or an explanation")
        });
        let profile = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx).rows(10).placeholder("Device profile");
            state.set_value(profile, window, cx);
            state
        });
        let models = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let levels = EFFORTS
            .into_iter()
            .map(|value| Choice { value: value.into(), title: effort_label(value).into() });
        let efforts = cx.new(|cx| SelectState::new(levels.collect(), None, window, cx));
        let project_dialog = cx.new(|cx| ProjectDialog::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&composer, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.send(window, cx);
                }
            }),
            cx.subscribe_in(&project_dialog, window, |this, _, event: &ProjectDialogEvent, window, cx| {
                this.project_dialog_event(event, window, cx)
            }),
            cx.subscribe_in(&models, window, |this, _, event: &SelectEvent<Vec<Choice>>, _, cx| {
                let SelectEvent::Confirm(Some(model)) = event else { return };
                if let Some(view) = &this.current {
                    if view.thread.model != *model && view.thread.state != "running" {
                        let thread = view.thread.id;
                        this.request(Request::SetModel { thread, model: model.clone() }, cx);
                    }
                }
            }),
            cx.subscribe_in(&efforts, window, |this, _, event: &SelectEvent<Vec<Choice>>, _, cx| {
                let SelectEvent::Confirm(Some(effort)) = event else { return };
                if let Some(view) = &this.current {
                    if view.thread.effort != *effort && view.thread.state != "running" {
                        let thread = view.thread.id;
                        this.request(Request::SetEffort { thread, effort: effort.clone() }, cx);
                    }
                }
            }),
        ];
        Self {
            actions,
            connected: false,
            status: String::new(),
            sending: false,
            opening: false,
            first_message: None,
            overview: Overview::default(),
            thread_activity: ThreadActivity::default(),
            project: None,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            mobile_sidebar_open: false,
            last_chat: HashMap::new(),
            drafts: HashMap::new(),
            current: None,
            expanded: HashSet::new(),
            image_previews: HashMap::new(),
            questions: VecDeque::new(),
            run_approvals: VecDeque::new(),
            // Snapshots of the settings page start there.
            show_settings: cfg!(feature = "snapshot")
                && std::env::var_os("AGENT_UI_SNAPSHOT_SETTINGS").is_some(),
            settings_toggle: cx.focus_handle(),
            adding_project: false,
            project_dialog,
            project_return_focus: None,
            keys: HashMap::new(),
            transcript: ScrollHandle::new(),
            profile,
            composer,
            answer: line("Or write your own answer", window, cx),
            models,
            efforts,
            _subscriptions: subscriptions,
        }
    }

    // ----- Talking to the daemon -----

    fn request(&mut self, request: Request, cx: &mut Context<Self>) {
        (self.actions)(Action::Request(request));
        cx.notify();
    }

    fn running(&self) -> bool {
        self.current.as_ref().is_some_and(|view| view.thread.state == "running")
    }

    fn create_chat_request(&self, cx: &App) -> Option<Request> {
        let project = self.project?;
        let models = &self.overview.models;
        let selected = self.models.read(cx).selected_value();
        let model = models.iter().find(|m| selected == Some(&m.name)).or_else(|| models.first())?;
        Some(Request::CreateThread { project, title: "New chat".into(), model: model.name.clone() })
    }

    fn project_is_empty(&self) -> bool {
        self.project.is_some_and(|id| project_chat(&self.overview, id, None).is_none())
    }

    fn can_compose(&self) -> bool {
        !self.opening
            && (self.current.is_some() || (self.project_is_empty() && !self.overview.models.is_empty()))
    }

    fn navigating(&self) -> bool {
        self.opening || self.sending
    }

    fn open_chat(&mut self, request: Request, cx: &mut Context<Self>) {
        if !self.navigating() {
            self.mobile_sidebar_open = false;
            self.opening = true;
            self.request(request, cx);
        }
    }

    fn new_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = self.create_chat_request(cx) {
            self.open_chat(request, cx);
        }
    }

    fn visit_thread(&mut self, thread: i64, cx: &mut Context<Self>) -> bool {
        if self.navigating()
            || !self.overview.threads.iter().any(|t| t.id == thread && Some(t.project) == self.project)
        {
            return false;
        }
        self.open_chat(Request::Open { thread }, cx);
        true
    }

    fn select_project(&mut self, project: Option<i64>, window: &mut Window, cx: &mut Context<Self>) {
        if self.project != project {
            if let Some(id) = self.project {
                let draft = self.composer.read(cx).value().to_string();
                if draft.is_empty() {
                    self.drafts.remove(&id);
                } else {
                    self.drafts.insert(id, draft);
                }
            }
            self.project = project;
            self.current = None;
            self.clear_image_previews(cx);
            let draft = project.and_then(|id| self.drafts.remove(&id)).unwrap_or_default();
            self.composer.update(cx, |state, cx| state.set_value(draft, window, cx));
            select(&self.models, None, window, cx);
            select(&self.efforts, None, window, cx);
        }
        if self.current.is_none() {
            let chat =
                project.and_then(|id| project_chat(&self.overview, id, self.last_chat.get(&id).copied()));
            if let Some(thread) = chat {
                self.open_chat(Request::Open { thread }, cx);
            } else {
                (self.actions)(Action::ClearThread);
            }
        }
        cx.notify();
    }

    fn add_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.project_return_focus = window.focused(cx).map(|handle| handle.downgrade());
        self.adding_project = true;
        self.project_dialog.update(cx, |dialog, cx| dialog.open(window, cx));
        cx.notify();
    }

    fn close_project_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.adding_project = false;
        if let Some(handle) = self.project_return_focus.take().and_then(|handle| handle.upgrade()) {
            window.focus(&handle, cx);
        } else {
            window.blur(cx);
        }
        cx.notify();
    }

    fn project_dialog_event(
        &mut self,
        event: &ProjectDialogEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.adding_project {
            return;
        }
        match event {
            ProjectDialogEvent::List(path) => self.request(Request::ListDirectory { path: path.clone() }, cx),
            ProjectDialogEvent::Submit { name, path } => {
                self.close_project_dialog(window, cx);
                self.request(Request::CreateProject { name: name.clone(), path: path.clone() }, cx);
            }
            ProjectDialogEvent::Cancel => self.close_project_dialog(window, cx),
        }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending || !self.can_compose() {
            return;
        }
        let text = self.composer.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        if let Some(view) = &self.current {
            self.send_to_thread(view.thread.id, text, cx);
        } else if let Some(request) = self.create_chat_request(cx) {
            self.first_message = Some(text);
            self.status = "Opening chat".into();
            self.open_chat(request, cx);
        }
        self.composer.update(cx, |state, cx| state.focus(window, cx));
    }

    fn send_to_thread(&mut self, thread: i64, text: String, cx: &mut Context<Self>) {
        self.sending = true;
        self.status = if self.running() || self.current.as_ref().is_some_and(|v| !v.queued.is_empty()) {
            "Queuing"
        } else {
            "Sending"
        }
        .into();
        self.request(Request::Send { thread, text }, cx);
    }

    fn answer(&mut self, response: ClientResponse, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(question) = self.questions.pop_front() {
            let _ = question.reply.send(response);
        }
        self.reset_answer(window, cx);
    }

    fn reset_answer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.answer.update(cx, |state, cx| state.set_value("", window, cx));
        cx.notify();
    }

    fn decide_run(&mut self, id: u64, approved: bool, cx: &mut Context<Self>) {
        if let Some(request) = self.run_approvals.pop_front_if(|request| request.id == id) {
            let _ = request.reply.send(ClientResponse::RunApproval { approved });
            cx.notify();
        }
    }

    // ----- Applying what arrives from the worker -----

    fn receive(&mut self, incoming: Incoming, window: &mut Window, cx: &mut Context<Self>) {
        match incoming {
            Incoming::Event(event) => self.apply(event, window, cx),
            Incoming::Query { request: ClientRequest::State, reply, .. } => {
                let _ = reply.send(ClientResponse::State {
                    platform: if cfg!(target_arch = "wasm32") { "web" } else { std::env::consts::OS }.into(),
                    project: self.project,
                    thread: self.current.as_ref().map(|view| view.thread.id),
                    view: if self.show_settings { "settings" } else { "conversation" }.into(),
                });
            }
            Incoming::Query { id, request: ClientRequest::Ask { thread, question, choices }, reply } => {
                self.questions.push_back(Question { id, thread, text: question, choices, reply });
                if self.questions.len() == 1 {
                    self.reset_answer(window, cx);
                }
            }
            Incoming::Query { id, request: ClientRequest::ApproveRun { thread, command }, reply } => {
                self.run_approvals.push_back(RunApproval { id, thread, command, reply });
            }
            Incoming::Forget(id) => {
                self.run_approvals.retain(|request| request.id != id);
                let was_first = self.questions.front().is_some_and(|q| q.id == id);
                self.questions.retain(|question| question.id != id);
                if was_first {
                    self.reset_answer(window, cx);
                }
            }
        }
        cx.notify();
    }

    fn apply(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::Connected => {
                self.clear_image_previews(cx);
                self.questions.clear();
                self.run_approvals.clear();
                self.reset_answer(window, cx);
                self.connected = true;
                self.profile.update(cx, |state, cx| state.set_value("", window, cx));
                self.thread_activity = ThreadActivity::default();
                self.status = "Ready".into();
            }
            Event::Sent { thread, text } => {
                // A short run can finish before the first overview poll sees it working.
                if self.current.as_ref().is_some_and(|view| {
                    view.thread.id == thread && (view.thread.state == "running" || view.queued.is_empty())
                }) {
                    self.thread_activity.observe(thread, true, false);
                }
                if self.current.as_ref().is_some_and(|view| view.thread.id == thread)
                    && self.composer.read(cx).value().trim() == text
                {
                    self.composer.update(cx, |state, cx| state.set_value("", window, cx));
                }
                self.sending = false;
                self.status = "Ready".into();
            }
            Event::Opened(result) => {
                self.opening = false;
                let first_message = self.first_message.take();
                match result {
                    Ok(view) if Some(view.thread.project) == self.project => {
                        let thread = view.thread.id;
                        self.last_chat.insert(view.thread.project, thread);
                        self.apply_thread(view, window, cx);
                        if let Some(text) = first_message {
                            self.send_to_thread(thread, text, cx);
                        } else {
                            self.status = "Ready".into();
                        }
                    }
                    Ok(_) => {}
                    Err(error) => self.status = error,
                }
            }
            Event::Error(error) | Event::Reply(Response::Error(error)) => {
                self.sending = false;
                if self.adding_project {
                    let shown = error.clone();
                    self.project_dialog.update(cx, |dialog, cx| dialog.failed(shown, cx));
                }
                self.status = error;
            }
            Event::Reply(Response::Overview(next)) => self.apply_overview(next, window, cx),
            Event::Reply(Response::Thread(view)) => {
                // A refresh queued before switching tabs must not change the active chat.
                if self.current.as_ref().is_some_and(|old| old.thread.id == view.thread.id) {
                    self.apply_thread(view, window, cx);
                }
            }
            Event::Reply(Response::Directory(listing)) => {
                if self.adding_project {
                    self.project_dialog.update(cx, |dialog, cx| dialog.show(listing, window, cx));
                }
            }
            Event::Attachment { id, result } => {
                if let Some(preview @ ImagePreview::Loading) = self.image_previews.get_mut(&id) {
                    *preview = match result {
                        Ok(image) => match image.mime_type.as_str() {
                            mime @ ("image/png" | "image/jpeg") => {
                                let format = if mime == "image/png" {
                                    gpui::ImageFormat::Png
                                } else {
                                    gpui::ImageFormat::Jpeg
                                };
                                let image = Arc::new(gpui::Image::from_bytes(format, image.bytes));
                                image.claim_asset(cx);
                                ImagePreview::Ready(image)
                            }
                            _ => ImagePreview::Failed("Unsupported image format".into()),
                        },
                        Err(error) => ImagePreview::Failed(error),
                    };
                }
            }
            Event::Reply(Response::Ok | Response::ClientQueries(_) | Response::Attachment(_)) => {}
        }
    }

    fn apply_overview(&mut self, next: Overview, window: &mut Window, cx: &mut Context<Self>) {
        if self.overview.models != next.models {
            let items =
                next.models.iter().map(|m| Choice { value: m.name.clone(), title: m.label.clone().into() });
            self.models.update(cx, |state, cx| state.set_items(items.collect(), window, cx));
        }
        for provider in &next.providers {
            if !self.keys.contains_key(&provider.key_env) {
                let field = cx.new(|cx| {
                    InputState::new(window, cx).masked(true).placeholder(format!("{} API key", provider.name))
                });
                self.keys.insert(provider.key_env.clone(), field);
            }
        }
        self.thread_activity.refresh(&next.threads);
        self.overview = next;
        if !self.navigating() {
            let project = active_project(&self.overview, self.project);
            let chat_removed = self
                .current
                .as_ref()
                .is_some_and(|view| !self.overview.threads.iter().any(|t| t.id == view.thread.id));
            if chat_removed {
                self.clear_image_previews(cx);
                self.current = None;
            }
            if project != self.project || chat_removed {
                self.select_project(project, window, cx);
            }
        }
        self.last_chat.retain(|id, _| self.overview.projects.iter().any(|p| p.id == *id));
        self.drafts.retain(|id, _| self.overview.projects.iter().any(|p| p.id == *id));
    }

    fn clear_image_previews(&mut self, cx: &mut Context<Self>) {
        for (_, preview) in self.image_previews.drain() {
            if let ImagePreview::Ready(image) = preview {
                image.release_asset(cx);
            }
        }
    }

    fn can_load_images(&self) -> bool {
        !self.opening && !self.show_settings && !self.adding_project && !self.mobile_sidebar_open
    }

    fn load_visible_attachment(&mut self, thread: i64, id: i64, cx: &mut Context<Self>) {
        if self.can_load_images()
            && self.current.as_ref().is_some_and(|view| view.thread.id == thread)
            && !self.image_previews.contains_key(&id)
        {
            self.image_previews.insert(id, ImagePreview::Loading);
            self.request(Request::GetAttachment { thread, attachment: id }, cx);
        }
    }

    fn apply_thread(&mut self, view: ThreadView, window: &mut Window, cx: &mut Context<Self>) {
        let switched = self.current.as_ref().map(|old| old.thread.id) != Some(view.thread.id);
        if switched {
            self.clear_image_previews(cx);
            self.expanded.clear();
        }
        let previous = self.current.as_ref();
        if self.models.read(cx).selected_value() != Some(&view.thread.model) {
            select(&self.models, Some(view.thread.model.clone()), window, cx);
        }
        if self.efforts.read(cx).selected_value() != Some(&view.thread.effort) {
            select(&self.efforts, Some(view.thread.effort.clone()), window, cx);
        }
        if switched
            || previous.is_some_and(|old| {
                old.messages.len() != view.messages.len() || old.queued.len() < view.queued.len()
            })
        {
            self.transcript.scroll_to_bottom();
        }
        self.thread_activity.observe(
            view.thread.id,
            view.thread.state == "running",
            window.is_window_active() && !self.show_settings && !self.adding_project && !self.opening,
        );
        self.current = Some(view);
    }
}

fn select(picker: &Picker, value: Option<String>, window: &mut Window, cx: &mut App) {
    picker.update(cx, |state, cx| match value {
        Some(value) => state.set_selected_value(&value, window, cx),
        None => state.set_selected_index(None, window, cx),
    });
}

// ----- Rendering -----

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !mobile_layout(window) {
            self.mobile_sidebar_open = false;
        }
        let p = palette(cx);
        let body = if self.connected && self.show_settings {
            self.settings(&p, cx).into_any_element()
        } else if self.connected {
            self.chat_panes(&p, window, cx).into_any_element()
        } else {
            self.connect_screen(&p, cx).into_any_element()
        };
        // Keep the folder picker scrim below the title bar so window controls remain available.
        let content = div().relative().flex_1().min_h_0().child(body).when(self.adding_project, |content| {
            content.child(
                div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(gpui::hsla(0., 0., 0., 0.35))
                    .flex()
                    .justify_center()
                    .items_start()
                    .p_3()
                    .pt(px(if mobile_layout(window) { 12. } else { 56. }))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| this.close_project_dialog(window, cx)),
                    )
                    .child(self.project_dialog.clone()),
            )
        });
        let workbench = v_flex()
            .size_full()
            .when(cfg!(target_arch = "wasm32"), |content| {
                let visible = visible_bounds(window);
                content
                    .absolute()
                    .left(visible.origin.x)
                    .top(visible.origin.y)
                    .w(visible.size.width)
                    .h(visible.size.height)
            })
            .bg(p.canvas)
            .text_color(p.ink)
            .text_sm()
            .child(self.title_bar(&p, window, cx))
            .child(content)
            .children(self.run_approval_panel(&p, window, cx));
        // Paint the safe areas outside the visible bounds, such as behind the home indicator.
        div().size_full().bg(p.canvas).child(workbench)
    }
}

fn semibold() -> gpui::FontWeight {
    gpui::FontWeight::SEMIBOLD
}

/// Opens the window and runs until it closes. `connect` is the only place a concrete `Agent` is chosen.
#[cfg(not(target_arch = "wasm32"))]
pub fn run(profile: String, connect: impl Fn(&str) -> Result<Box<dyn Agent>> + Send + 'static) -> Result<()> {
    let (inbox, incoming) = futures::channel::mpsc::unbounded();
    let actions = client::spawn(connect, workbench_capabilities(), move |message| {
        let _ = inbox.unbounded_send(message);
    });
    if !profile.trim().is_empty() {
        actions.send(Action::Connect(profile.clone()))?;
    }
    run_workbench(
        gpui_platform::application(),
        profile,
        Box::new(move |action| {
            let _ = actions.send(action);
        }),
        incoming,
    );
    Ok(())
}

fn run_workbench(
    application: gpui::Application,
    profile: String,
    actions: Box<dyn Fn(Action)>,
    mut incoming: UnboundedReceiver<Incoming>,
) {
    #[cfg(not(target_arch = "wasm32"))]
    let assets = gpui_kit_assets::Assets;
    #[cfg(target_arch = "wasm32")]
    let assets = {
        // Embed the same component icons as desktop. The WASM default asset source would fetch
        // them over HTTP at runtime; this app does not depend on a CDN or external assets.
        macro_rules! embed {
            ($($name:ident => $path:literal,)*) => { gpui_kit_assets::icon_assets!(WebAssets, [$($name),*]); };
        }
        gpui_kit_assets::__component_icon_names!(embed);
        WebAssets
    };
    application.with_assets(assets).run(move |cx: &mut App| {
        #[cfg(all(feature = "web", target_arch = "wasm32"))]
        if let Err(error) = web::load_fonts(cx) {
            web::startup_event("agent-error", &format!("Could not load browser fonts: {error:#}"));
            web_sys::console::error_1(&format!("Could not load browser fonts: {error:#}").into());
            return;
        }
        gpui_component::init(cx);
        apply_theme(None, cx);
        #[cfg(target_arch = "wasm32")]
        let options = WindowOptions { titlebar: None, ..WindowOptions::default() };
        #[cfg(not(target_arch = "wasm32"))]
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1120.), px(800.)),
                cx,
            ))),
            window_min_size: Some(size(px(560.), px(480.))),
            titlebar: Some(TitlebarOptions {
                title: Some(APP_TITLE.into()),
                ..TitleBar::title_bar_options()
            }),
            #[cfg(target_os = "linux")]
            window_decorations: Some(gpui::WindowDecorations::Client),
            #[cfg(target_os = "linux")]
            window_background: gpui::WindowBackgroundAppearance::Transparent,
            ..TitleBar::window_options()
        };
        let opened = cx.open_window(options, |window, cx| {
            #[cfg(all(feature = "web", target_arch = "wasm32"))]
            window.on_next_frame(|_, _| web::startup_event("agent-ready", ""));
            let view = cx.new(|cx| {
                let connecting = !profile.trim().is_empty();
                let mut workbench = Workbench::new(profile, actions, window, cx);
                workbench.status = if connecting {
                    "Connecting".into()
                } else {
                    "Paste a device profile or pairing link to connect.".into()
                };
                cx.observe_window_appearance(window, |_, window, cx| apply_theme(Some(window), cx)).detach();
                cx.spawn_in(window, async move |this, cx| {
                    while let Some(item) = incoming.next().await {
                        if this.update_in(cx, |this, window, cx| this.receive(item, window, cx)).is_err() {
                            break;
                        }
                    }
                })
                .detach();
                workbench
            });
            cx.new(|cx| Root::new(view, window, cx))
        });
        cx.spawn(async move |cx| match opened.await {
            Err(error) => {
                #[cfg(all(feature = "web", target_arch = "wasm32"))]
                web::startup_event("agent-error", &format!("Could not start the browser display: {error:#}"));
                eprintln!("Could not open the window: {error:#}");
                cx.update(|cx| cx.quit());
            }
            #[cfg(feature = "snapshot")]
            Ok(window) => snapshot(window, cx).await,
            #[cfg(not(feature = "snapshot"))]
            Ok(_) => {}
        })
        .detach();
    });
}

/// Saves what the window draws to `$AGENT_UI_SNAPSHOT` once it has settled, then quits.
#[cfg(feature = "snapshot")]
async fn snapshot(window: gpui::WindowHandle<Root>, cx: &mut gpui::AsyncApp) {
    let Ok(path) = std::env::var("AGENT_UI_SNAPSHOT") else { return };
    let _ = window.update(cx, |_, window, _| window.resize(size(px(1120.), px(800.))));
    cx.background_executor().timer(std::time::Duration::from_secs(3)).await;
    let saved =
        window.update(cx, |_, window, _| window.render_to_image()).and_then(|image| Ok(image?.save(&path)?));
    if let Err(error) = saved {
        eprintln!("Could not save {path}: {error:#}");
    }
    cx.update(|cx| cx.quit());
}

#[cfg(test)]
mod tests;
