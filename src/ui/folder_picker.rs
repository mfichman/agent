//! A folder picker in the style of Zed's: type a path and the folders inside it are listed and
//! narrowed as you type. The daemon lists the folders, so this browses the agent's computer,
//! wherever that is. Tab or a click opens a folder; Enter chooses it; Escape cancels.
use super::{palette, Palette};
use crate::protocol::Directory;
use gpui::{
    div, prelude::*, px, Context, Entity, EventEmitter, MouseButton, ScrollHandle, SharedString,
    Subscription, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp},
    v_flex, Disableable, Icon, IconName, Sizable,
};

pub enum PickerEvent {
    /// List this folder; the reply comes back through `show`.
    List(String),
    Chosen(String),
    Dismissed,
}

pub struct FolderPicker {
    query: Entity<InputState>,
    /// The folder whose listing is wanted, as typed, ending with a separator.
    requested: String,
    listing: Option<Directory>,
    error: Option<String>,
    selected: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<PickerEvent> for FolderPicker {}

impl FolderPicker {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Folder on the agent's computer"));
        let subscription =
            cx.subscribe_in(&query, window, |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => this.changed(cx),
                InputEvent::PressEnter { .. } => this.confirm(cx),
                _ => {}
            });
        Self {
            query,
            requested: String::new(),
            listing: None,
            error: None,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        }
    }

    /// Starts over in the home folder.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.requested.clear();
        self.listing = None;
        self.error = None;
        self.selected = 0;
        self.query.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        cx.emit(PickerEvent::List(String::new()));
    }

    pub fn show(&mut self, listing: Directory, window: &mut Window, cx: &mut Context<Self>) {
        // The first listing is the home folder, which also fills in the empty query.
        if self.requested.is_empty() && self.query.read(cx).value().is_empty() {
            self.requested = listing.path.clone();
            self.query.update(cx, |state, cx| state.set_value(listing.path.clone(), window, cx));
        }
        if same_folder(&listing.path, &self.requested) {
            self.listing = Some(listing);
            self.error = None;
            self.selected = 0;
            cx.notify();
        }
    }

    pub fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }

    /// Splits the query into the folder typed so far (with its separator) and the name being typed.
    fn parts(&self, cx: &App) -> (String, String) {
        let query = self.query.read(cx).value().to_string();
        match query.rfind(['/', '\\']) {
            Some(end) => (query[..=end].to_string(), query[end + 1..].to_string()),
            None => (String::new(), query),
        }
    }

    /// Folders in the listed folder whose names match what is being typed, prefix matches first.
    fn matches(&self, cx: &App) -> Vec<String> {
        let (folder, typed) = self.parts(cx);
        let Some(listing) = self.listing.as_ref().filter(|l| same_folder(&l.path, &folder)) else {
            return Vec::new();
        };
        let typed = typed.to_lowercase();
        let (mut starts, mut contains) = (Vec::new(), Vec::new());
        for name in &listing.folders {
            let lower = name.to_lowercase();
            if lower.starts_with(&typed) {
                starts.push(name.clone());
            } else if lower.contains(&typed) {
                contains.push(name.clone());
            }
        }
        starts.extend(contains);
        starts
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        let (folder, _) = self.parts(cx);
        if !folder.is_empty() && !same_folder(&folder, &self.requested) {
            self.requested = folder.clone();
            self.error = None;
            cx.emit(PickerEvent::List(folder));
        }
        self.select(0, cx);
    }

    fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected = index;
        self.scroll.scroll_to_item(index);
        cx.notify();
    }

    fn open_folder(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (folder, _) = self.parts(cx);
        let separator = self.listing.as_ref().map_or("/", |l| l.separator.as_str());
        let path = format!("{folder}{name}{separator}");
        self.query.update(cx, |state, cx| state.set_value(path, window, cx));
        self.changed(cx);
    }

    /// Chooses the highlighted folder, or the typed folder itself when no name is being typed.
    fn confirm(&mut self, cx: &mut Context<Self>) {
        let (folder, typed) = self.parts(cx);
        let path = if typed.is_empty() {
            folder
        } else if let Some(name) = self.matches(cx).get(self.selected) {
            format!("{folder}{name}")
        } else {
            return;
        };
        if !path.is_empty() {
            cx.emit(PickerEvent::Chosen(path));
        }
    }
}

/// Paths name the same folder when they differ only in trailing separators.
fn same_folder(a: &str, b: &str) -> bool {
    a.trim_end_matches(['/', '\\']) == b.trim_end_matches(['/', '\\'])
}

use gpui::App;

impl Render for FolderPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p: Palette = palette(cx);
        let matches = self.matches(cx);
        let (_, typed) = self.parts(cx);
        let count = matches.len();
        let rows = matches.into_iter().enumerate().map(|(index, name)| {
            let selected = index == self.selected;
            let open = SharedString::from(name.clone());
            h_flex()
                .id(("folder", index))
                .h(px(30.))
                .px_2p5()
                .gap_2()
                .rounded(px(6.))
                .cursor_pointer()
                .when(selected, |row| row.bg(p.hover))
                .hover(|row| row.bg(p.hover))
                .child(Icon::new(IconName::Folder).xsmall().text_color(p.muted))
                .child(div().flex_1().min_w_0().truncate().child(name))
                .on_click(cx.listener(move |this, _, window, cx| this.open_folder(&open, window, cx)))
        });
        let empty = if let Some(error) = &self.error {
            Some(error.clone())
        } else if self.listing.is_none() {
            Some("Loading folders".into())
        } else if count == 0 {
            Some(if typed.is_empty() { "No folders inside" } else { "No matching folders" }.into())
        } else {
            None
        };
        let choose = Button::new("choose-folder")
            .label(if typed.is_empty() { "Select this folder" } else { "Select highlighted folder" })
            .primary()
            .small()
            .disabled(!typed.is_empty() && count == 0)
            .on_click(cx.listener(|this, _, _, cx| this.confirm(cx)));
        let cancel = Button::new("cancel-folder")
            .label("Cancel")
            .ghost()
            .small()
            .on_click(cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Dismissed)));
        v_flex()
            .w(px(560.))
            .max_w_full()
            .p_2()
            .gap_1()
            .rounded(px(12.))
            .bg(p.raised)
            .border_1()
            .border_color(p.line)
            .shadow_lg()
            // Clicks inside the picker don't reach the backdrop, which closes it.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // The query field binds these keys for editing; here they move through the list instead.
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                cx.stop_propagation();
                let count = this.matches(cx).len();
                if count > 0 {
                    this.select((this.selected + 1) % count, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                cx.stop_propagation();
                let count = this.matches(cx).len();
                if count > 0 {
                    this.select((this.selected + count - 1) % count, cx);
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                cx.stop_propagation();
                if let Some(name) = this.matches(cx).get(this.selected).cloned() {
                    this.open_folder(&name, window, cx);
                }
            }))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.stop_propagation();
                cx.emit(PickerEvent::Dismissed);
            }))
            .child(Input::new(&self.query))
            .child(
                div()
                    .id("folders")
                    .max_h(px(330.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .children(empty.map(|text| {
                        div().px_2p5().py_2().text_size(px(13.)).text_color(p.muted).child(text)
                    })),
            )
            .child(
                h_flex()
                    .pt_1()
                    .pl_2p5()
                    .gap_2()
                    .border_t_1()
                    .border_color(p.line)
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(p.muted)
                            .child("Tab opens a folder, Enter selects it"),
                    )
                    .child(cancel)
                    .child(choose),
            )
    }
}
