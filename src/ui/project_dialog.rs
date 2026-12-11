use super::{mobile_layout, palette, semibold};
use crate::protocol::Directory;
use gpui::{
    div, prelude::*, px, App, Context, Entity, EventEmitter, MouseButton, ScrollHandle, Subscription, Window,
};
use gpui_component::{
    button::{Button, ButtonVariants},
    h_flex,
    input::{Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp},
    v_flex, Disableable, Icon, IconName, Sizable,
};

pub(super) enum ProjectDialogEvent {
    List(String),
    Submit { name: String, path: String },
    Cancel,
}

pub(super) struct ProjectDialog {
    query: Entity<InputState>,
    name: Entity<InputState>,
    /// The folder whose listing is wanted, as typed, ending with a separator.
    requested: String,
    listing: Option<Directory>,
    error: Option<String>,
    selected: usize,
    scroll: ScrollHandle,
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<ProjectDialogEvent> for ProjectDialog {}

impl ProjectDialog {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Path on the agent's computer"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Defaults to the folder name"));
        let subscriptions = [
            cx.subscribe_in(&query, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.changed(cx),
                InputEvent::PressEnter { .. } => this.choose_folder(window, cx),
                _ => {}
            }),
            cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit(cx);
                }
            }),
        ];
        Self {
            query,
            name,
            requested: String::new(),
            listing: None,
            error: None,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    /// Starts over in the home folder.
    pub fn open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.requested.clear();
        self.listing = None;
        self.error = None;
        self.selected = 0;
        self.name.update(cx, |state, cx| state.set_value("", window, cx));
        self.query.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        cx.emit(ProjectDialogEvent::List(String::new()));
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
            cx.emit(ProjectDialogEvent::List(folder));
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

    fn choose_folder(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (folder, typed) = self.parts(cx);
        if !typed.is_empty() {
            if let Some(name) = self.matches(cx).get(self.selected) {
                let path = format!("{folder}{name}");
                self.query.update(cx, |state, cx| state.set_value(path, window, cx));
            }
        }
        self.name.update(cx, |state, cx| state.focus(window, cx));
    }

    fn submit(&self, cx: &mut Context<Self>) {
        let path = self.query.read(cx).value();
        let path = path.trim();
        if path.is_empty() {
            return;
        }
        let name = self.name.read(cx).value();
        let (name, path) = project_name_and_path(name.trim(), path);
        cx.emit(ProjectDialogEvent::Submit { name: name.into(), path: path.into() });
    }
}

fn project_name_and_path<'a>(name: &'a str, path: &'a str) -> (&'a str, &'a str) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let path = if trimmed.is_empty() || trimmed.ends_with(':') { path } else { trimmed };
    let default_name = path.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(path);
    (if name.is_empty() { default_name } else { name }, path)
}

/// Paths name the same folder when they differ only in trailing separators.
fn same_folder(a: &str, b: &str) -> bool {
    a.trim_end_matches(['/', '\\']) == b.trim_end_matches(['/', '\\'])
}

impl Render for ProjectDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mobile = mobile_layout(window);
        let p = palette(cx);
        let matches = self.matches(cx);
        let (_, typed) = self.parts(cx);
        let count = matches.len();
        let rows = matches.into_iter().enumerate().map(|(index, name)| {
            let selected = index == self.selected;
            let open = name.clone();
            h_flex()
                .id(("folder", index))
                .h(px(if mobile { 38. } else { 30. }))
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
        let add = Button::new("add-project")
            .label("Add project")
            .primary()
            .when(!mobile, |button| button.small())
            .disabled(self.query.read(cx).value().trim().is_empty())
            .on_click(cx.listener(|this, _, _, cx| this.submit(cx)));
        let cancel = Button::new("cancel-project")
            .label("Cancel")
            .ghost()
            .when(!mobile, |button| button.small())
            .on_click(cx.listener(|_, _, _, cx| cx.emit(ProjectDialogEvent::Cancel)));
        v_flex()
            .id("project-dialog")
            .w(px(560.))
            .max_w_full()
            .max_h_full()
            .p_3()
            .gap_2()
            .rounded(px(12.))
            .bg(p.raised)
            .border_1()
            .border_color(p.line)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.stop_propagation();
                cx.emit(ProjectDialogEvent::Cancel);
            }))
            .child(div().font_weight(semibold()).child("Add project"))
            .child(
                div()
                    .id("project-folder-field")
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
                        if let Some(name) = this.matches(cx).get(this.selected) {
                            this.open_folder(name, window, cx);
                        } else {
                            this.name.update(cx, |state, cx| state.focus(window, cx));
                        }
                    }))
                    .child(
                        Input::new(&self.query)
                            .aria_label("Project folder")
                            .when(mobile, |input| input.large()),
                    ),
            )
            .child(
                div()
                    .id("folders")
                    .min_h_0()
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .children(empty.map(|text| {
                        div().px_2p5().py_2().text_size(px(13.)).text_color(p.muted).child(text)
                    })),
            )
            .child(Input::new(&self.name).aria_label("Project name").when(mobile, |input| input.large()))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(p.muted)
                            .child("Tab opens a folder, Enter selects it"),
                    )
                    .child(cancel)
                    .child(add),
            )
    }
}

#[cfg(test)]
mod tests;
