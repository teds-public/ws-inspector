//! The app's dark theme: palette, rounding, spacing and text sizes.

use eframe::egui::{
    self, Color32, CornerRadius, FontFamily, FontId, Margin, Shadow, Stroke, TextStyle, Theme, Vec2,
};

pub const BG: Color32 = Color32::from_rgb(20, 22, 27);
pub const SURFACE: Color32 = Color32::from_rgb(27, 30, 37);
pub const SURFACE_HIGH: Color32 = Color32::from_rgb(36, 40, 49);
pub const BORDER: Color32 = Color32::from_rgb(44, 49, 60);
pub const SUNKEN: Color32 = Color32::from_rgb(15, 17, 21);
pub const TEXT: Color32 = Color32::from_rgb(222, 227, 236);
pub const TEXT_DIM: Color32 = Color32::from_rgb(160, 168, 182);
pub const ACCENT: Color32 = Color32::from_rgb(110, 145, 255);
pub const ACCENT_FILL: Color32 = Color32::from_rgb(64, 98, 210);

const RADIUS: u8 = 6;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(Theme::Dark);
    ctx.style_mut_of(Theme::Dark, |style| {
        style.text_styles = [
            (
                TextStyle::Small,
                FontId::new(11.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(13.5, FontFamily::Proportional),
            ),
            (
                TextStyle::Heading,
                FontId::new(18.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(12.5, FontFamily::Monospace),
            ),
        ]
        .into();

        let s = &mut style.spacing;
        s.item_spacing = Vec2::new(8.0, 6.0);
        s.button_padding = Vec2::new(10.0, 4.0);
        s.interact_size.y = 24.0;
        s.window_margin = Margin::same(12);
        s.menu_margin = Margin::same(6);
        s.slider_width = 180.0;

        let v = &mut style.visuals;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        let shadow = Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: Color32::from_black_alpha(110),
        };
        v.window_shadow = shadow;
        v.popup_shadow = shadow;
        v.extreme_bg_color = SUNKEN;
        v.faint_bg_color = Color32::from_rgb(24, 27, 33);
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = Color32::from_rgb(46, 66, 120);
        v.selection.stroke = Stroke::new(1.0, Color32::from_rgb(180, 200, 255));
        v.slider_trailing_fill = true;

        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_DIM);

        w.inactive.bg_fill = SURFACE_HIGH;
        w.inactive.weak_bg_fill = SURFACE_HIGH;
        w.inactive.bg_stroke = Stroke::NONE;
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);

        w.hovered.bg_fill = Color32::from_rgb(46, 52, 64);
        w.hovered.weak_bg_fill = Color32::from_rgb(46, 52, 64);
        w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(70, 80, 100));
        w.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.hovered.expansion = 0.0;

        w.active.bg_fill = Color32::from_rgb(56, 64, 80);
        w.active.weak_bg_fill = Color32::from_rgb(56, 64, 80);
        w.active.bg_stroke = Stroke::new(1.0, ACCENT);
        w.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.active.expansion = 0.0;

        w.open.bg_fill = SURFACE_HIGH;
        w.open.weak_bg_fill = SURFACE_HIGH;
        w.open.bg_stroke = Stroke::new(1.0, BORDER);
        w.open.fg_stroke = Stroke::new(1.0, TEXT);

        for wv in [
            &mut w.noninteractive,
            &mut w.inactive,
            &mut w.hovered,
            &mut w.active,
            &mut w.open,
        ] {
            wv.corner_radius = CornerRadius::same(RADIUS);
        }
    });
}

/// Frame for the toolbar and status bar: a raised strip.
pub fn bar_frame(margin: Margin) -> egui::Frame {
    egui::Frame::new().fill(SURFACE).inner_margin(margin)
}

/// Frame for the left sidebar.
pub fn side_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .inner_margin(Margin::same(10))
}

/// Frame for the main content area.
pub fn central_frame() -> egui::Frame {
    egui::Frame::new().fill(BG).inner_margin(Margin::same(12))
}

/// A rounded card used for grouped content.
pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(14))
}
