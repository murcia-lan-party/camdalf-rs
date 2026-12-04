//! Tema oscuro y tranquilo para trabajar en directo.

use egui::{Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};

pub const BG: Color32 = Color32::from_rgb(0x10, 0x12, 0x15);
pub const PANEL: Color32 = Color32::from_rgb(0x17, 0x1a, 0x1f);
pub const WIDGET: Color32 = Color32::from_rgb(0x25, 0x29, 0x31);
pub const WIDGET_HOVER: Color32 = Color32::from_rgb(0x30, 0x36, 0x40);
pub const BORDER: Color32 = Color32::from_rgb(0x34, 0x3a, 0x45);
pub const ACCENT: Color32 = Color32::from_rgb(0x2b, 0x7a, 0x8c);
pub const TEXT: Color32 = Color32::from_rgb(0xdc, 0xe1, 0xe8);
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0x95, 0x9d, 0xab);
pub const OK: Color32 = Color32::from_rgb(0x4c, 0xb8, 0x7d);
pub const WARN: Color32 = Color32::from_rgb(0xe3, 0xa7, 0x48);
pub const ERR: Color32 = Color32::from_rgb(0xec, 0x5f, 0x5f);
pub const STOP: Color32 = Color32::from_rgb(0xd9, 0x4b, 0x4b);
pub const PROGRAM: Color32 = Color32::from_rgb(0xe5, 0x2d, 0x2d);
pub const PREVIEW: Color32 = Color32::from_rgb(0x2f, 0xb4, 0x5a);
pub const OVERLAY: Color32 = Color32::from_rgb(0xff, 0xd2, 0x3f);

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|s| {
        s.text_styles = [
            (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(14.0, FontFamily::Proportional)),
            (TextStyle::Heading, FontId::new(17.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
        ]
        .into();
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.slider_width = 150.0;
        let v = &mut s.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = PANEL;
        v.window_fill = PANEL;
        v.extreme_bg_color = Color32::from_rgb(0x0c, 0x0e, 0x11);
        v.faint_bg_color = Color32::from_rgb(0x1c, 0x20, 0x26);
        v.override_text_color = Some(TEXT);
        v.selection.bg_fill = ACCENT;
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.hyperlink_color = Color32::from_rgb(0x7f, 0xc6, 0xd6);
        let r = CornerRadius::same(6);
        for w in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = r;
        }
        v.widgets.inactive.bg_fill = WIDGET;
        v.widgets.inactive.weak_bg_fill = WIDGET;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
        v.widgets.hovered.bg_fill = WIDGET_HOVER;
        v.widgets.hovered.weak_bg_fill = WIDGET_HOVER;
        v.widgets.active.bg_fill = ACCENT;
        v.widgets.active.weak_bg_fill = ACCENT;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x2a, 0x2f, 0x37));
    });
}
