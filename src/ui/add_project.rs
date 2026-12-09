use super::*;
use gpui_component::dialog::DialogFooter;

pub(super) struct ProjectDraft {
    name: String,
    path: String,
}

impl ProjectDraft {
    pub(super) fn from_folder(path: &str) -> Self {
        // Strip trailing separators except on drive roots and filesystem roots.
        let trimmed = path.trim_end_matches(['/', '\\']);
        let path = if trimmed.is_empty() || trimmed.ends_with(':') { path } else { trimmed };
        let name = path.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or(path);
        Self { name: name.into(), path: path.into() }
    }

    pub(super) fn confirm(self, window: &mut Window, cx: &mut Context<Workbench>) {
        let workbench = cx.weak_entity();
        let form = cx.new(|cx| ProjectForm::new(workbench, self, window, cx));
        let name = form.read(cx).name.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("Add project").width(px(520.)).centered().child(form.clone())
        });
        name.update(cx, |state, cx| state.focus(window, cx));
    }
}

struct ProjectForm {
    workbench: gpui::WeakEntity<Workbench>,
    name: Entity<InputState>,
    path: Entity<InputState>,
    finished: bool,
    _subscriptions: [Subscription; 2],
}

impl ProjectForm {
    fn new(
        workbench: gpui::WeakEntity<Workbench>,
        draft: ProjectDraft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut field = |placeholder, value| {
            cx.new(|cx| {
                let mut state = InputState::new(window, cx).placeholder(placeholder);
                state.set_value(value, window, cx);
                state
            })
        };
        let name = field("Project name", draft.name);
        let path = field("Folder on the agent's computer", draft.path);
        let subscriptions =
            [cx.observe(&name, |_, _, cx| cx.notify()), cx.observe(&path, |_, _, cx| cx.notify())];
        Self { workbench, name, path, finished: false, _subscriptions: subscriptions }
    }

    fn can_submit(&self, cx: &App) -> bool {
        !self.finished
            && !self.name.read(cx).value().trim().is_empty()
            && !self.path.read(cx).value().trim().is_empty()
    }

    fn close(&mut self, window: &mut Window, cx: &mut App) {
        self.finished = true;
        window.close_dialog(cx);
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_submit(cx) {
            return;
        }
        let name = self.name.read(cx).value().trim().to_string();
        let path = self.path.read(cx).value().trim().to_string();
        self.close(window, cx);
        let _ = self.workbench.update(cx, |this, cx| this.request(Request::CreateProject { name, path }, cx));
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.finished {
            return;
        }
        let draft = ProjectDraft {
            name: self.name.read(cx).value().to_string(),
            path: self.path.read(cx).value().to_string(),
        };
        self.close(window, cx);
        let _ = self.workbench.update(cx, |workbench, cx| {
            workbench.project_to_resume = Some(draft);
            workbench.choose_folder(window, cx);
        });
    }
}

impl Render for ProjectForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let browse = Button::new("browse-project-folder")
            .icon(IconName::FolderOpen)
            .ghost()
            .tooltip("Choose another folder")
            .accessibility_label("Choose another folder")
            .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx)));
        let cancel = Button::new("cancel-project")
            .label("Cancel")
            .ghost()
            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx)));
        let add = Button::new("add-project")
            .label("Add project")
            .primary()
            .disabled(!self.can_submit(cx))
            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx)));
        let field_label = |label| div().text_sm().font_weight(semibold()).child(label);
        let name_label = "Project name";
        let path_label = "Folder on the agent's computer";
        let path = Input::new(&self.path).aria_label(path_label);
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(field_label(name_label))
                    .child(Input::new(&self.name).aria_label(name_label)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(field_label(path_label))
                    .child(h_flex().gap_1().child(div().flex_1().min_w_0().child(path)).child(browse)),
            )
            .child(DialogFooter::new().mt_2().child(cancel).child(add))
    }
}

#[cfg(test)]
mod tests {
    use super::ProjectDraft;

    #[test]
    fn folder_defaults_work_for_windows_and_unix_paths() {
        for (folder, name, path) in [
            (r"D:\Code\agent\", "agent", r"D:\Code\agent"),
            ("/home/user/my project/", "my project", "/home/user/my project"),
            (r"D:\", "D:", r"D:\"),
            ("/", "/", "/"),
        ] {
            let draft = ProjectDraft::from_folder(folder);
            assert_eq!(draft.name, name);
            assert_eq!(draft.path, path);
        }
    }
}
