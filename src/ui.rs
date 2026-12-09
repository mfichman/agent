//! The desktop and browser workbench, built with GPUI (Zed's UI framework) and gpui-component.
//!
//! The window talks to the daemon only through `client::spawn`, which owns an `Agent`. Replies and
//! client queries arrive on one channel and are applied to `Workbench` on the UI thread.
use crate::{
    client::{Action, Event},
    protocol::*,
};
use futures::{channel::mpsc::UnboundedReceiver, StreamExt};
#[cfg(not(target_arch = "wasm32"))]
use {
    crate::client::{self, Agent, Client},
    anyhow::Result,
    futures::channel::mpsc::UnboundedSender,
    std::sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod web;
#[cfg(all(feature = "web", target_arch = "wasm32"))]
pub use web::run as run_web;
mod add_project;
mod folder_picker;
mod thread_search;

use add_project::ProjectDraft;
use folder_picker::{FolderPicker, PickerEvent};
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

    fn confirmation(self, overview: &Overview) -> Option<(&'static str, String)> {
        match self {
            Self::Project(id) => {
                let project = overview.projects.iter().find(|p| p.id == id)?;
                let mut count = 0;
                for thread in overview.threads.iter().filter(|t| t.project == id) {
                    if thread.state == "running" {
                        return None;
                    }
                    count += 1;
                }
                let threads = if count == 1 { "1 thread".into() } else { format!("{count} threads") };
                Some((
                    "Delete project?",
                    format!(
                        "Delete {} and its {threads}? The folder and the agent's memory are kept.",
                        project.name
                    ),
                ))
            }
            Self::Thread(id) => {
                let thread = overview.threads.iter().find(|t| t.id == id && t.state != "running")?;
                Some((
                    "Delete thread?",
                    format!("Delete “{}” and its conversation history? This can’t be undone.", thread.title),
                ))
            }
            Self::ThreadsBelow(id) => {
                let (anchor, below) = overview.threads_below(id)?;
                let mut count = 0;
                for thread in below {
                    if thread.state == "running" {
                        return None;
                    }
                    count += 1;
                }
                if count == 0 {
                    return None;
                }
                let threads = if count == 1 { "1 thread".into() } else { format!("{count} threads") };
                Some((
                    "Delete threads below?",
                    format!(
                        "Delete {threads} below “{}”? This can’t be undone. The thread you chose will be kept.",
                        anchor.title
                    ),
                ))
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

/// Everything the background worker and `NativeClient` send to the UI thread.
enum Incoming {
    Event(Event),
    Query { id: u64, request: ClientRequest, reply: mpsc::Sender<ClientResponse> },
    Forget(u64),
}

/// Answers the agent's client queries by asking the UI thread, then waits on a plain channel.
#[cfg(not(target_arch = "wasm32"))]
struct NativeClient {
    inbox: UnboundedSender<Incoming>,
    next_id: AtomicU64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Client for NativeClient {
    fn query(&self, request: &ClientRequest, cancelled: &AtomicBool) -> Result<ClientResponse> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply, receiver) = mpsc::channel();
        self.inbox.unbounded_send(Incoming::Query { id, request: request.clone(), reply })?;
        let result = client::wait_for_reply(receiver, cancelled, request.timeout(), || true);
        let _ = self.inbox.unbounded_send(Incoming::Forget(id));
        result
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadDot {
    Working,
    Unread,
}

/// Tracks runs observed during this desktop session, including in other project tabs.
#[derive(Default)]
struct ThreadActivity(HashMap<i64, ThreadDot>);

impl ThreadActivity {
    fn observe(&mut self, id: i64, running: bool, transcript_visible: bool) {
        if running {
            self.0.insert(id, ThreadDot::Working);
        } else if transcript_visible {
            // An overview can report completion before the final transcript arrives.
            self.0.remove(&id);
        } else if self.dot(id) == Some(ThreadDot::Working) {
            self.0.insert(id, ThreadDot::Unread);
        }
    }

    fn refresh(&mut self, threads: &[Thread]) {
        self.0.retain(|id, _| threads.iter().any(|thread| thread.id == *id));
        for thread in threads {
            self.observe(thread.id, thread.state == "running", false);
        }
    }

    fn dot(&self, id: i64) -> Option<ThreadDot> {
        self.0.get(&id).copied()
    }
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
    expanded: HashSet<String>,
    expanded_tool_groups: HashSet<usize>,
    image_previews: HashMap<i64, ImagePreview>,
    questions: VecDeque<Question>,
    show_settings: bool,
    settings_toggle: gpui::FocusHandle,
    picking: bool,
    folder_picker: Entity<FolderPicker>,
    picker_return_focus: Option<gpui::WeakFocusHandle>,
    /// Restore the confirmation draft if choosing another folder is cancelled.
    project_to_resume: Option<ProjectDraft>,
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
        let folder_picker = cx.new(|cx| FolderPicker::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&composer, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.send(window, cx);
                }
            }),
            cx.subscribe_in(&folder_picker, window, |this, _, event: &PickerEvent, window, cx| {
                this.picked(event, window, cx)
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
            expanded_tool_groups: HashSet::new(),
            image_previews: HashMap::new(),
            questions: VecDeque::new(),
            // Snapshots of the settings page start there.
            show_settings: cfg!(feature = "snapshot")
                && std::env::var_os("AGENT_UI_SNAPSHOT_SETTINGS").is_some(),
            settings_toggle: cx.focus_handle(),
            picking: false,
            folder_picker,
            picker_return_focus: None,
            project_to_resume: None,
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

    /// Opens the folder picker, which browses folders on the agent's computer.
    fn choose_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker_return_focus = window.focused(cx).map(|handle| handle.downgrade());
        self.picking = true;
        self.folder_picker.update(cx, |picker, cx| picker.open(window, cx));
        cx.notify();
    }

    fn close_folder_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picking = false;
        if let Some(handle) = self.picker_return_focus.take().and_then(|handle| handle.upgrade()) {
            window.focus(&handle, cx);
        } else {
            window.blur(cx);
        }
        cx.notify();
    }

    fn picked(&mut self, event: &PickerEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.picking {
            return;
        }
        match event {
            PickerEvent::List(path) => self.request(Request::ListDirectory { path: path.clone() }, cx),
            PickerEvent::Chosen(path) => {
                self.close_folder_picker(window, cx);
                self.project_to_resume = None;
                ProjectDraft::from_folder(path).confirm(window, cx);
            }
            PickerEvent::Dismissed => {
                self.close_folder_picker(window, cx);
                if let Some(draft) = self.project_to_resume.take() {
                    draft.confirm(window, cx);
                }
            }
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
            Incoming::Forget(id) => {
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
                if self.picking {
                    let shown = error.clone();
                    self.folder_picker.update(cx, |picker, cx| picker.failed(shown, cx));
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
                if self.picking {
                    self.folder_picker.update(cx, |picker, cx| picker.show(listing, window, cx));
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
        !self.opening && !self.show_settings && !self.picking && !self.mobile_sidebar_open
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
            self.expanded_tool_groups.clear();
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
            window.is_window_active() && !self.show_settings && !self.picking && !self.opening,
        );
        self.current = Some(view);
    }
}

/// Keep the active tab if it still exists; otherwise start where the newest chat is.
fn active_project(overview: &Overview, active: Option<i64>) -> Option<i64> {
    active
        .filter(|id| overview.projects.iter().any(|project| project.id == *id))
        .or_else(|| overview.threads.first().map(|thread| thread.project))
        .or_else(|| overview.projects.first().map(|project| project.id))
}

/// Restore the last chat visited in this tab, falling back to its newest chat.
fn project_chat(overview: &Overview, project: i64, last_chat: Option<i64>) -> Option<i64> {
    let mut chats = overview.threads.iter().filter(|thread| thread.project == project);
    chats.clone().find(|thread| Some(thread.id) == last_chat).or_else(|| chats.next()).map(|thread| thread.id)
}

fn select(picker: &Picker, value: Option<String>, window: &mut Window, cx: &mut App) {
    picker.update(cx, |state, cx| match value {
        Some(value) => state.set_selected_value(&value, window, cx),
        None => state.set_selected_index(None, window, cx),
    });
}

/// How a thinking level reads in the composer.
fn effort_label(effort: &str) -> &'static str {
    match effort {
        "low" => "Low thinking",
        "medium" => "Medium thinking",
        "max" => "Max thinking",
        _ => "High thinking",
    }
}

/// 1234567 -> "1,234,567"
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn cost(nanousd: u64, unpriced: u64) -> String {
    format!("${:.4}{}", nanousd as f64 / 1e9, if unpriced > 0 { " + unknown" } else { "" })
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
        let content = div().relative().flex_1().min_h_0().child(body).when(self.picking, |content| {
            content.child(
                div()
                    .absolute()
                    .inset_0()
                    .occlude()
                    .bg(gpui::hsla(0., 0., 0., 0.35))
                    .flex()
                    .justify_center()
                    .items_start()
                    .pt(px(72.))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| this.picked(&PickerEvent::Dismissed, window, cx)),
                    )
                    .child(self.folder_picker.clone()),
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
            .child(content);
        // Paint the safe areas outside the visible bounds, such as behind the home indicator.
        div().size_full().bg(p.canvas).child(workbench)
    }
}

fn semibold() -> gpui::FontWeight {
    gpui::FontWeight::SEMIBOLD
}

/// Which edges of the title bar have window controls to separate from app content.
fn title_bar_dividers(window: &Window, _cx: &App) -> (bool, bool) {
    if window.is_fullscreen() {
        return (false, false);
    }
    #[cfg(target_os = "linux")]
    {
        if !matches!(window.window_decorations(), gpui::Decorations::Client { .. }) {
            return (false, false);
        }
        let layout = _cx.button_layout().unwrap_or_else(gpui::WindowButtonLayout::linux_default);
        let supported = window.window_controls();
        let has_controls = |buttons: [Option<gpui::WindowButton>; gpui::MAX_BUTTONS_PER_SIDE]| {
            buttons.into_iter().flatten().any(|button| match button {
                gpui::WindowButton::Minimize => supported.minimize,
                gpui::WindowButton::Maximize => supported.maximize,
                gpui::WindowButton::Close => true,
            })
        };
        (has_controls(layout.left), has_controls(layout.right))
    }
    #[cfg(not(target_os = "linux"))]
    {
        (cfg!(target_os = "macos"), cfg!(target_os = "windows"))
    }
}

fn title_bar_divider(p: &Palette) -> gpui::Div {
    div().w(px(1.)).h(px(18.)).flex_none().bg(p.line)
}

impl Workbench {
    fn title_bar(&self, p: &Palette, window: &Window, cx: &mut Context<Self>) -> TitleBar {
        let (start_divider, end_divider) = title_bar_dividers(window, cx);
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
                        .size(px(40.))
                        .tooltip(label)
                        .accessibility_label(label)
                        .disabled(self.picking)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.mobile_sidebar_open = !this.mobile_sidebar_open;
                            cx.notify();
                        })),
                )
            })
            .child(
                gpui::svg()
                    .data(include_bytes!("../assets/icon.svg"))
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
        bar.child(brand).when(self.connected, |bar| bar.child(self.title_actions(p, end_divider, cx)))
    }

    fn title_actions(&self, p: &Palette, end_divider: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let control = |id, icon, label| {
            Button::new(id).icon(icon).ghost().small().tooltip(label).accessibility_label(label)
        };
        let workbench = cx.weak_entity();
        let thread_disabled = self.project.is_none() || self.navigating() || self.overview.models.is_empty();
        let add = control("create", IconName::Plus, "Create")
            .disabled(self.picking || self.show_settings)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                let project_view = workbench.clone();
                let thread_view = workbench.clone();
                menu.item(PopupMenuItem::new("New project").on_click(move |_, window, cx| {
                    let view = project_view.clone();
                    window.defer(cx, move |window, cx| {
                        let _ = view.update(cx, |this, cx| this.choose_folder(window, cx));
                    });
                }))
                .item(PopupMenuItem::new("New thread").disabled(thread_disabled).on_click(
                    move |_, _, cx| {
                        let _ = thread_view.update(cx, |this, cx| this.new_chat(cx));
                    },
                ))
            });
        let search = control("search", IconName::Search, "Search threads")
            .disabled(self.picking || self.show_settings || self.project.is_none() || self.navigating())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_search(window, cx)));
        let settings = control("settings", IconName::Settings, "Settings")
            .disabled(self.picking)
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
            .child(search)
            .child(settings)
            .when(end_divider, |actions| actions.child(title_bar_divider(p).ml_1()))
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mobile_sidebar_open = false;
        self.show_settings = !self.show_settings;
        window.focus(&self.settings_toggle, cx);
        cx.notify();
    }

    fn connect_screen(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let connect = Button::new("connect").label("Connect").primary().on_click(cx.listener(
            |this, _: &ClickEvent, _, cx| {
                let profile = this.profile.read(cx).value().to_string();
                (this.actions)(Action::Connect(profile));
                this.status = "Connecting".into();
                cx.notify();
            },
        ));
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

    fn delete_item(&self, target: DeleteTarget, workbench: gpui::WeakEntity<Self>) -> PopupMenuItem {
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

    fn confirm_delete(&self, target: DeleteTarget, window: &mut Window, cx: &mut Context<Self>) {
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

    fn chat_panes(&self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let conversation = v_flex()
            .h_full()
            .flex_1()
            .min_w_0()
            .child(self.project_tabs(p, cx))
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
                                .child(self.sidebar(drawer_width, p, cx)),
                        )
                })
                .into_any_element();
        }
        let sidebar_width = clamp_sidebar_width(self.sidebar_width, window.viewport_size().width);
        h_flex()
            .relative()
            .size_full()
            .child(self.sidebar(sidebar_width, p, cx))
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

    fn project_tabs(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.overview.projects.iter().position(|project| Some(project.id) == self.project);
        let projects: Vec<_> = self.overview.projects.iter().map(|project| project.id).collect();
        let workbench = cx.weak_entity();
        let tab_height = px(32.);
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

    fn sidebar(&self, width: Pixels, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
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
                    .h(px(30.))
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

    fn settings(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.overview.providers.iter().filter_map(|provider| {
            let field = self.keys.get(&provider.key_env)?.clone();
            let key_env = provider.key_env.clone();
            let status = match provider.source.as_str() {
                "saved" => "Key saved".to_string(),
                "environment" => format!("Using {} from the agent's environment", provider.key_env),
                _ => "No key".to_string(),
            };
            let save = Button::new(SharedString::from(format!("save-{key_env}")))
                .label(if provider.source.is_empty() { "Save" } else { "Replace" })
                .primary()
                .small()
                .disabled(field.read(cx).value().trim().is_empty())
                .on_click(cx.listener({
                    let (field, key_env, name) = (field.clone(), key_env.clone(), provider.name.clone());
                    move |this, _: &ClickEvent, window, cx| {
                        let key = field.read(cx).value().trim().to_string();
                        field.update(cx, |state, cx| state.set_value("", window, cx));
                        this.status = format!("Saved the {name} key");
                        this.request(Request::SetKey { key_env: key_env.clone(), key }, cx);
                    }
                }));
            let remove = (provider.source == "saved").then(|| {
                let name = provider.name.clone();
                Button::new(SharedString::from(format!("remove-{key_env}")))
                    .label("Remove")
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.status = format!("Removed the {name} key");
                        this.request(Request::SetKey { key_env: key_env.clone(), key: String::new() }, cx);
                    }))
            });
            Some(
                v_flex()
                    .gap_2()
                    .py_3()
                    .border_b_1()
                    .border_color(p.line)
                    .child(
                        h_flex()
                            .gap_3()
                            .child(div().font_weight(semibold()).child(provider.name.clone()))
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .min_w_0()
                                    .text_size(px(12.))
                                    .text_color(if provider.source.is_empty() { p.muted } else { p.ink })
                                    .when(!provider.source.is_empty(), |row| {
                                        row.child(div().size(px(6.)).rounded_full().bg(p.ink))
                                    })
                                    .child(div().truncate().child(status)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().min_w_0().child(Input::new(&field).mask_toggle()))
                            .child(h_flex().flex_none().gap_1().child(save).children(remove)),
                    ),
            )
        });
        let close = Button::new("close-settings")
            .icon(IconName::Close)
            .ghost()
            .small()
            .tooltip("Close settings")
            .accessibility_label("Close settings")
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_settings(window, cx)));
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .h(px(44.))
                    .flex_none()
                    .px_6()
                    .justify_between()
                    .border_b_1()
                    .border_color(p.line)
                    .child(div().text_size(px(15.)).font_weight(semibold()).child("Settings"))
                    .child(close),
            )
            .child(
                div().id("settings").flex_1().min_h_0().overflow_y_scroll().child(
                    v_flex()
                        .px_6()
                        .pt_5()
                        .pb_7()
                        .gap_1()
                        .when(cfg!(target_arch = "wasm32"), |settings| {
                            settings
                                .child(div().text_size(px(17.)).font_weight(semibold()).child("Device connection"))
                                .child(div().text_color(p.muted).text_size(px(13.)).pb_5().child(
                                    "This browser saves its device key in website data and reconnects automatically. \
                                     Keep website data to stay paired. To revoke access, run agent revoke data NAME \
                                     on the agent's computer, using the device name printed by agent pair.",
                                ))
                        })
                        .child(div().text_size(px(17.)).font_weight(semibold()).child("Model providers"))
                        .child(div().text_color(p.muted).text_size(px(13.)).pb_2().child(
                            "Keys are stored on the agent's computer and sent only to their provider. \
                             Chats offer models from providers that have a key.",
                        ))
                        .children(rows)
                        .child(self.fallback_settings(p, cx))
                        .child(
                            div().pt_3().text_size(px(12.)).text_color(p.muted).child(self.status.clone()),
                        ),
                ),
            )
    }

    /// The fallback order: numbered models with buttons to move and remove them, then the
    /// models with keys that are not in it yet.
    fn fallback_settings(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let order = &self.overview.fallback;
        let last = order.len().saturating_sub(1);
        let button = |id: String, icon: IconName, tooltip: &'static str| {
            Button::new(SharedString::from(id)).icon(icon).ghost().xsmall().tooltip(tooltip)
        };
        let ordered = order.iter().enumerate().map(|(index, model)| {
            let usable = self.overview.models.iter().any(|m| m.name == model.name);
            h_flex()
                .h(px(36.))
                .gap_2()
                .border_b_1()
                .border_color(p.line)
                .child(div().w(px(24.)).flex_none().text_color(p.muted).child(format!("{}.", index + 1)))
                .child(div().flex_1().min_w_0().truncate().child(model.label.clone()))
                .when(!usable, |row| row.child(div().text_size(px(12.)).text_color(p.muted).child("No key")))
                .child(
                    button(format!("up-{index}"), IconName::ArrowUp, "Move up")
                        .disabled(index == 0)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.change_fallback(cx, |order| order.swap(index - 1, index))
                        })),
                )
                .child(
                    button(format!("down-{index}"), IconName::ArrowDown, "Move down")
                        .disabled(index == last)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.change_fallback(cx, |order| order.swap(index, index + 1))
                        })),
                )
                .child(button(format!("drop-{index}"), IconName::Close, "Remove from the order").on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.change_fallback(cx, |order| {
                            order.remove(index);
                        })
                    }),
                ))
        });
        let unused: Vec<_> = self
            .overview
            .models
            .iter()
            .filter(|m| !order.iter().any(|o| o.name == m.name))
            .cloned()
            .collect();
        let addable = unused.iter().enumerate().map(|(index, model)| {
            let added = model.clone();
            h_flex()
                .h(px(36.))
                .gap_2()
                .border_b_1()
                .border_color(p.line)
                .child(div().flex_1().min_w_0().truncate().text_color(p.muted).child(model.label.clone()))
                .child(Button::new(("add-fallback", index)).label("Add").ghost().xsmall().on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let added = added.clone();
                        this.change_fallback(cx, move |order| order.push(added))
                    }),
                ))
        });
        v_flex()
            .pt_8()
            .gap_1()
            .child(div().text_size(px(17.)).font_weight(semibold()).child("Fallback order"))
            .child(div().text_color(p.muted).text_size(px(13.)).pb_2().child(
                "When a chat's provider runs out of credits, the chat moves to the next model below \
                 from a provider that has a key and credit. After the last, it starts again at the top.",
            ))
            .children(ordered)
            .when(order.is_empty(), |list| {
                list.child(
                    div()
                        .py_2()
                        .text_color(p.muted)
                        .child("No fallback: a chat stops when its credits run out."),
                )
            })
            .when(!unused.is_empty(), |list| {
                list.child(
                    div().pt_5().pb_1().font_weight(semibold()).text_size(px(13.)).child("Not in the order"),
                )
            })
            .children(addable)
    }

    /// Changes the fallback order here at once, and on the daemon.
    fn change_fallback(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Vec<ModelInfo>)) {
        change(&mut self.overview.fallback);
        let order = self.overview.fallback.iter().map(|m| m.name.clone()).collect();
        self.status = "Saved the fallback order".into();
        self.request(Request::SetFallback { order }, cx);
        cx.notify();
    }

    fn conversation(&self, p: &Palette, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            column(v_flex()).py_7().gap(px(22.)).children(self.message_rows(messages, p, cx))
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
                    .children(self.queue_panel(p, cx).map(column)),
            )
            .child(
                column(v_flex())
                    .pb_2p5()
                    .gap_2()
                    .children(self.question_panel(p, cx))
                    .child(self.composer_box(p, window, cx))
                    .child(self.status_line(p)),
            )
    }

    fn message_rows(
        &self,
        messages: &[Message],
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let results: HashMap<_, _> =
            messages.iter().filter_map(|m| m.call_id.as_ref().map(|id| (id, &m.text))).collect();
        let mut groups = completed_tool_groups(messages, self.running()).peekable();
        let mut hide_tools = false;
        let mut rows = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            if message.role == "tool" {
                if let (Some(attachment), Some(view)) = (&message.attachment, &self.current) {
                    rows.push(self.attachment_row(view.thread.id, attachment, p, cx));
                }
                continue;
            }
            if message.role == "user" {
                hide_tools = false;
            }
            if message.role == "thought" {
                rows.push(self.thought_row(index, &message.text, p, cx));
                continue;
            }
            // A summary of the model's own reasoning shows the same way, before what it wrote.
            if !message.thinking.is_empty() {
                rows.push(self.thought_row(index, &message.thinking, p, cx));
            }
            if !message.text.is_empty() {
                rows.push(match message.role.as_str() {
                    "user" => h_flex()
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
                    "notice" | "fallback" => {
                        v_flex()
                            .gap_1()
                            .text_color(p.muted)
                            .child(div().text_size(px(12.)).font_weight(semibold()).child(
                                if message.role == "fallback" { "Switched model" } else { "Run stopped" },
                            ))
                            .child(message.text.clone())
                            .into_any_element()
                    }
                    role => v_flex()
                        .gap_1p5()
                        .when(role != "assistant", |m| {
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
                let open = self.expanded_tool_groups.contains(&index);
                rows.push(self.tool_group_row(index, count, open, p, cx));
                hide_tools = !open;
            }
            // On expansion, put each call back where it originally appeared in the conversation.
            if !hide_tools {
                for call in &message.calls {
                    rows.push(self.tool_row(call, results.get(&call.id).map(|t| t.as_str()), p, cx));
                }
            }
        }
        rows
    }

    fn attachment_row(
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

    fn tool_group_row(
        &self,
        first: usize,
        count: usize,
        open: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        h_flex()
            .id(("tool-group", first))
            .h(px(24.))
            .gap_2()
            .cursor_pointer()
            .text_color(p.muted)
            .hover(|row| row.text_color(p.ink))
            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
            .child(
                div()
                    .text_size(px(13.))
                    .child(format!("{count} tool {}", if count == 1 { "run" } else { "runs" })),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.expanded_tool_groups.remove(&first) {
                    this.expanded_tool_groups.insert(first);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    /// A thought, from the harness's thinking passes or the model's own reasoning: one line that
    /// opens to show it.
    fn thought_row(&self, index: usize, text: &str, p: &Palette, cx: &mut Context<Self>) -> gpui::AnyElement {
        let key = format!("thought-{index}");
        let open = self.expanded.contains(&key);
        let summary = h_flex()
            .id(("thought", index))
            .h(px(24.))
            .gap_2()
            .cursor_pointer()
            .text_color(p.muted)
            .hover(|row| row.text_color(p.ink))
            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
            .child(div().text_size(px(13.)).child("Thought"))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.expanded.remove(&key) {
                    this.expanded.insert(key.clone());
                }
                cx.notify();
            }));
        v_flex()
            .gap_1p5()
            .child(summary)
            .when(open, |row| {
                row.child(
                    div().pl_5().border_l_2().border_color(p.line).text_color(p.muted).child(
                        TextView::markdown(("thought-text", index), text.to_string()).selectable(true),
                    ),
                )
            })
            .into_any_element()
    }

    fn tool_row(
        &self,
        call: &ToolCall,
        result: Option<&str>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let (status, color) = match result {
            Some(text) if text.starts_with("Error:") => ("failed", p.danger),
            Some(_) => ("completed", p.muted),
            None => ("running", p.signal),
        };
        let open = self.expanded.contains(&call.id);
        let id = call.id.clone();
        let mono = cx.theme().mono_font_family.clone();
        let summary = h_flex()
            .id(SharedString::from(format!("tool-{}", call.id)))
            .h(px(24.))
            .gap_2()
            .cursor_pointer()
            .text_color(p.muted)
            .hover(|row| row.text_color(p.ink))
            .child(Icon::new(if open { IconName::ChevronDown } else { IconName::ChevronRight }).xsmall())
            .child(div().font_family(mono.clone()).text_size(px(13.)).child(call.name.clone()))
            .child(div().text_size(px(12.)).text_color(color).child(status))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.expanded.remove(&id) {
                    this.expanded.insert(id.clone());
                }
                cx.notify();
            }));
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

    fn question_panel(&self, p: &Palette, cx: &mut Context<Self>) -> Option<impl IntoElement> {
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
                    .h(px(32.))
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
        let dismiss = Button::new("dismiss").label("Dismiss").outline().small().on_click(cx.listener(
            |this, _: &ClickEvent, window, cx| {
                this.answer(ClientResponse::Error("User dismissed the question".into()), window, cx)
            },
        ));
        let submit = Button::new("answer")
            .label("Answer")
            .primary()
            .small()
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
                .child(Input::new(&self.answer).small())
                .child(h_flex().gap_2().justify_end().child(dismiss).child(submit)),
        )
    }

    fn queue_panel(&self, p: &Palette, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let view = self.current.as_ref().filter(|view| !view.queued.is_empty())?;
        let thread = view.thread.id;
        let running = self.running();
        let title = if running { "Queued messages" } else { "Queue paused" };
        let resume = Button::new("resume-queue").label("Resume queue").outline().xsmall().on_click(
            cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.status = "Ready".into();
                this.request(Request::ResumeQueue { thread }, cx);
            }),
        );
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

    fn composer_box(&self, p: &Palette, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            .small()
            .placeholder("Model")
            .disabled(running || self.opening || self.overview.projects.is_empty());
        let efforts =
            Select::new(&self.efforts).small().disabled(running || self.opening || self.current.is_none());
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
                    .child(div().w(px(if mobile { 110. } else { 170. })).child(efforts))
                    .when(!mobile, |row| row.child(div().flex_1()))
                    .when(running, |row| row.child(stop.outline().rounded(px(15.)).small()))
                    .child(send.primary().rounded(px(15.)).small()),
            );
        // Overlay the sweep outside the composer's overflow mask so it can cover the border itself.
        div().relative().child(composer).when(running, |frame| frame.child(composer_sweep(radius, p.signal)))
    }

    fn status_line(&self, p: &Palette) -> impl IntoElement {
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

/// The first tool-bearing message and call count for each finished turn with tool activity.
fn completed_tool_groups(messages: &[Message], running: bool) -> impl Iterator<Item = (usize, usize)> + '_ {
    let end = if running {
        messages.iter().rposition(|message| message.role == "user").unwrap_or(0)
    } else {
        messages.len()
    };
    messages[..end]
        .chunk_by(|_, next| next.role != "user")
        .scan(0, |offset, turn| {
            let start = *offset;
            *offset += turn.len();
            Some((start, turn))
        })
        .filter_map(|(start, turn)| {
            let first = turn.iter().position(|message| !message.calls.is_empty())?;
            let count = turn[first..].iter().map(|message| message.calls.len()).sum();
            Some((start + first, count))
        })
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

/// Opens the window and runs until it closes. `connect` is the only place a concrete `Agent` is chosen.
#[cfg(not(target_arch = "wasm32"))]
pub fn run(profile: String, connect: impl Fn(&str) -> Result<Box<dyn Agent>> + Send + 'static) -> Result<()> {
    let (inbox, incoming) = futures::channel::mpsc::unbounded();
    let local = Arc::new(NativeClient { inbox: inbox.clone(), next_id: AtomicU64::new(1) });
    let actions = client::spawn(connect, local, move |event| {
        let _ = inbox.unbounded_send(Incoming::Event(event));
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
                #[cfg(target_os = "linux")]
                cx.observe_button_layout_changed(window, |_, _, cx| cx.notify()).detach();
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
mod tests {
    use super::*;

    fn tool_batch(names: &[&str]) -> Message {
        let mut message = Message::text("assistant", "");
        message.calls = names
            .iter()
            .map(|name| ToolCall { id: (*name).into(), name: (*name).into(), arguments: Default::default() })
            .collect();
        message
    }

    #[test]
    fn tool_runs_fold_per_turn_only_after_it_ends() {
        let messages = [
            Message::text("user", "Inspect the project"),
            tool_batch(&["list_files", "search"]),
            Message::text("tool", "Search results"),
            Message::text("assistant", "I'll read the UI code next."),
            tool_batch(&["read_file"]),
            Message::text("assistant", "Here's what I found."),
            Message::text("user", "Thanks"),
            Message::text("assistant", "You're welcome."),
            Message::text("user", "Make the change"),
            tool_batch(&["edit_file"]),
            Message::text("thread", "An update from another chat"),
            tool_batch(&["run"]),
        ];
        assert_eq!(completed_tool_groups(&messages, true).collect::<Vec<_>>(), [(1, 3)]);
        assert_eq!(completed_tool_groups(&messages, false).collect::<Vec<_>>(), [(1, 3), (9, 2)]);
    }

    #[test]
    fn completed_background_runs_stay_unread_until_their_transcript_is_shown() {
        let mut activity = ThreadActivity::default();
        let mut threads = [
            Thread { id: 1, project: 1, state: "running".into(), ..Thread::default() },
            Thread { id: 2, project: 2, state: "idle".into(), ..Thread::default() },
        ];
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Working));
        assert_eq!(activity.dot(2), None);

        threads[0].state = "idle".into();
        activity.refresh(&threads);
        activity.observe(2, false, true); // Looking at a different transcript.
        activity.observe(1, false, false); // Refreshing while Settings or another window is in front.
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Unread));
        activity.observe(1, false, true);
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), None);

        // A send acknowledged before a poll can still produce an unread completion.
        activity.observe(1, true, false);
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Unread));
        threads[0].state = "running".into();
        activity.refresh(&threads);
        assert_eq!(activity.dot(1), Some(ThreadDot::Working));
        activity.observe(1, false, true); // The final transcript is already in view.
        assert_eq!(activity.dot(1), None);
        activity.refresh(&threads);
        activity.refresh(&threads[1..]);
        assert_eq!(activity.dot(1), None);
    }

    #[test]
    fn project_tabs_restore_their_own_chat_and_handle_removal() {
        let mut overview = Overview {
            projects: (1..=3)
                .map(|id| Project { id, name: format!("Project {id}"), path: String::new() })
                .collect(),
            threads: [(30, 2), (20, 1), (10, 1)]
                .map(|(id, project)| Thread { id, project, ..Thread::default() })
                .to_vec(),
            ..Overview::default()
        };
        assert_eq!(active_project(&overview, None), Some(2));
        assert_eq!(active_project(&overview, Some(3)), Some(3));
        assert_eq!(project_chat(&overview, 3, None), None);
        assert_eq!(project_chat(&overview, 1, None), Some(20));
        assert_eq!(project_chat(&overview, 1, Some(10)), Some(10));
        assert_eq!(project_chat(&overview, 1, Some(30)), Some(20));

        overview.projects.retain(|p| p.id != 2);
        overview.threads.retain(|t| t.project != 2 && t.id != 10);
        assert_eq!(active_project(&overview, Some(2)), Some(1));
        assert_eq!(project_chat(&overview, 1, Some(10)), Some(20));
        assert_eq!(active_project(&Overview::default(), Some(1)), None);
    }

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
                            this.attachment_row(
                                10,
                                &AttachmentRef { id, label: format!("Image {id}") },
                                &p,
                                cx,
                            )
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
            app.update(|cx| {
                cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx)).unwrap()
            });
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
            threads: [(4, 1, "idle"), (3, 1, "running"), (2, 2, "running"), (1, 1, "idle")]
                .map(|(id, project, state)| Thread {
                    id,
                    project,
                    state: state.into(),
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
        overview.threads[1].state = "idle".into();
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

    #[test]
    fn token_counts_are_grouped_by_thousands() {
        assert_eq!(super::grouped(0), "0");
        assert_eq!(super::grouped(999), "999");
        assert_eq!(super::grouped(1_234_567), "1,234,567");
    }
}
