//! The full-window Settings page: provider API keys.
use super::*;

impl Workbench {
    pub(super) fn settings(&self, p: &Palette, mobile: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.overview.providers.iter().filter_map(|provider| {
            let field = self.keys.get(&provider.key_env)?.clone();
            let key_env = provider.key_env.clone();
            let status = match provider.source {
                ProviderSource::Saved => "Key saved".to_string(),
                ProviderSource::Environment => format!("Using {} from the environment", provider.key_env),
                ProviderSource::None => "No key".to_string(),
            };
            let color = if provider.source == ProviderSource::None { p.muted } else { p.ink };
            let save = Button::new(SharedString::from(format!("save-{key_env}")))
                .label(if provider.source == ProviderSource::None { "Save" } else { "Replace" })
                .primary()
                .when(!mobile, |button| button.small())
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
            let remove = (provider.source == ProviderSource::Saved).then(|| {
                let name = provider.name.clone();
                Button::new(SharedString::from(format!("remove-{key_env}")))
                    .label("Remove")
                    .ghost()
                    .when(!mobile, |button| button.small())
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
                                    .text_color(color)
                                    .when(provider.source != ProviderSource::None, |row| {
                                        row.child(div().size(px(6.)).rounded_full().bg(p.ink))
                                    })
                                    .child(div().truncate().child(status)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&field).mask_toggle().when(mobile, |input| input.large()),
                                ),
                            )
                            .child(h_flex().flex_none().gap_1().child(save).children(remove)),
                    ),
            )
        });
        let close = Button::new("close-settings")
            .icon(IconName::Close)
            .ghost()
            .when(!mobile, |button| button.small())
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
                        .child(div().text_size(px(17.)).font_weight(semibold()).child("Model providers"))
                        .child(div().text_color(p.muted).text_size(px(13.)).pb_2().child(
                            "Keys are stored on the agent's computer and sent only to their provider. \
                             Chats offer models from providers that have a key.",
                        ))
                        .children(rows)
                        .child(
                            div().pt_3().text_size(px(12.)).text_color(p.muted).child(self.status.clone()),
                        )
                        .child(
                            div().pt_2().text_size(px(12.)).text_color(p.muted).child(version_stamp(&self.overview)),
                        ),
                ),
            )
    }
}
