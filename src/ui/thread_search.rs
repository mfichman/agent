use super::*;

// Inset of the text inside the query field, result buttons, and empty state.
const SEARCH_INSET: Pixels = px(10.);

impl Workbench {
    pub(super) fn open_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(project) = self.project else { return };
        let workbench = cx.entity();
        let results = cx.new(|cx| ThreadSearch::new(project, &workbench, window, cx));
        let query = results.read(cx).query.clone();
        window.open_dialog(cx, move |dialog, _, _| {
            dialog.title("Search threads").width(px(520.)).child(results.clone())
        });
        query.update(cx, |state, cx| state.focus(window, cx));
    }
}

struct ThreadSearch {
    project: i64,
    workbench: gpui::WeakEntity<Workbench>,
    query: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

impl ThreadSearch {
    fn new(project: i64, workbench: &Entity<Workbench>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let query = cx.new(|cx| InputState::new(window, cx).placeholder("Search by title"));
        let subscriptions = [
            cx.subscribe_in(&query, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let first = this.matches(cx).first().map(|thread| thread.id);
                    if let Some(id) = first {
                        this.open(id, window, cx);
                    }
                }
                cx.notify();
            }),
            cx.observe(workbench, |_, _, cx| cx.notify()),
        ];
        Self { project, workbench: workbench.downgrade(), query, _subscriptions: subscriptions }
    }

    fn matches<'a>(&self, cx: &'a App) -> Vec<&'a Thread> {
        let Some(workbench) = self.workbench.upgrade() else { return Vec::new() };
        let workbench = workbench.read(cx);
        if workbench.project != Some(self.project) {
            return Vec::new();
        }
        let query = self.query.read(cx).value().trim().to_lowercase();
        workbench
            .overview
            .threads
            .iter()
            .filter(|t| t.project == self.project && matches_query(t, &query))
            .collect()
    }

    fn open(&self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        if self.workbench.update(cx, |workbench, cx| workbench.visit_thread(id, cx)).unwrap_or(false) {
            window.close_dialog(cx);
        }
    }
}

/// The caller normalizes the query once, rather than for each thread.
fn matches_query(thread: &Thread, query: &str) -> bool {
    thread.title.to_lowercase().contains(query)
}

impl Render for ThreadSearch {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette(cx);
        let matches = self.matches(cx);
        let empty = matches.is_empty().then(|| {
            let text = if self.query.read(cx).value().trim().is_empty() {
                "No threads yet"
            } else {
                "No matching threads"
            };
            div().px(SEARCH_INSET).py_2().text_size(px(13.)).text_color(p.muted).child(text)
        });
        let rows = matches
            .into_iter()
            .map(|thread| {
                let id = thread.id;
                Button::new(("search-result", id as u64))
                    .ghost()
                    .w_full()
                    .px(SEARCH_INSET)
                    .accessibility_label(thread.title.clone())
                    .child(div().flex_1().min_w_0().text_left().truncate().child(thread.title.clone()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.open(id, window, cx)))
            })
            .collect::<Vec<_>>();
        // Let the control outlines extend past the heading's inset so that the
        // heading, query text, and results all share the same left edge.
        v_flex()
            .mx(-SEARCH_INSET)
            .pt_3()
            .gap_2()
            .child(Input::new(&self.query).pl(SEARCH_INSET - px(1.)).text_left().cleanable(true))
            .child(
                div()
                    .id("search-results")
                    .max_h((window.viewport_size().height * 0.5).min(px(340.)))
                    .overflow_y_scroll()
                    .child(v_flex().gap_0p5().children(rows).children(empty)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_matches_titles_case_insensitively() {
        let thread = Thread { title: "Fix Parser".into(), model: "rust".into(), ..Thread::default() };
        assert!(matches_query(&thread, ""));
        assert!(matches_query(&thread, "parser"));
        assert!(!matches_query(&thread, "rust"));
        assert!(!matches_query(&thread, "typescript"));
    }
}
