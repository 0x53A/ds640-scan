//! Look: dark, square corners, signal-orange accent. See DESIGN.md.

use eframe::egui::{self, Color32, CornerRadius, Stroke};

pub const ACCENT: Color32 = Color32::from_rgb(255, 95, 31);
pub const WARN: Color32 = Color32::from_rgb(230, 52, 52);
pub const OK: Color32 = Color32::from_rgb(120, 200, 110);
pub const BG: Color32 = Color32::from_rgb(22, 22, 22);
pub const BAR: Color32 = Color32::from_rgb(14, 14, 14);
pub const FG: Color32 = Color32::from_rgb(220, 218, 214);
pub const FG_DIM: Color32 = Color32::from_rgb(128, 126, 122);
pub const LINE: Color32 = Color32::from_rgb(58, 58, 58);

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        let v = &mut style.visuals;
        v.window_corner_radius = CornerRadius::ZERO;
        v.menu_corner_radius = CornerRadius::ZERO;
        v.window_shadow = egui::Shadow::NONE;
        v.popup_shadow = egui::Shadow::NONE;
        v.panel_fill = BG;
        v.window_fill = BAR;
        v.window_stroke = Stroke::new(1.0, ACCENT);
        v.selection.bg_fill = ACCENT.gamma_multiply(0.6);
        v.selection.stroke = Stroke::new(1.0, Color32::BLACK);
        v.hyperlink_color = ACCENT;
        v.override_text_color = Some(FG);
        for w in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = CornerRadius::ZERO;
            w.expansion = 0.0;
        }
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, LINE);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
    });
}

pub fn bar_frame() -> egui::Frame {
    egui::Frame::new().fill(BAR).inner_margin(egui::Margin::symmetric(10, 7))
}

pub fn strip_frame() -> egui::Frame {
    egui::Frame::new().fill(BAR).inner_margin(egui::Margin::symmetric(6, 0)).stroke(Stroke::new(1.0, LINE))
}
