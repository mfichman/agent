use gpui::{px, rgb, App, Hsla, Window};
use gpui_component::{ActiveTheme, Theme};

/// Neutral surfaces follow the OS theme. Amber (`signal`) is reserved for "the agent is working or needs you".
pub(super) struct Palette {
    pub(super) canvas: Hsla,
    pub(super) rail: Hsla,
    pub(super) raised: Hsla,
    pub(super) hover: Hsla,
    pub(super) line: Hsla,
    pub(super) ink: Hsla,
    pub(super) muted: Hsla,
    pub(super) signal: Hsla,
    pub(super) unread: Hsla,
    pub(super) danger: Hsla,
}

pub(super) fn palette(cx: &App) -> Palette {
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
pub(super) fn apply_theme(window: Option<&mut Window>, cx: &mut App) {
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

