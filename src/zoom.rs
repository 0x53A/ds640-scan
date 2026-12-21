//! Zoomable, pannable page view shared by the scan preview and the export
//! comparison: mouse wheel zooms at the cursor, drag pans, double-click fits.

use eframe::egui::{self, Rect, Response, Vec2};

#[derive(Clone, Copy)]
pub struct Zoom {
    /// 1.0 = page fits the view.
    pub zoom: f32,
    /// Offset of the page centre from the view centre, in points.
    pub pan: Vec2,
}

impl Default for Zoom {
    fn default() -> Self {
        Self { zoom: 1.0, pan: Vec2::ZERO }
    }
}

impl Zoom {
    pub fn fit(&mut self) {
        *self = Self::default();
    }

    /// Size of the page when it fits into `view`.
    fn fit_size(view: Rect, aspect: f32) -> Vec2 {
        if view.width() / view.height() > aspect {
            Vec2::new(view.height() * aspect, view.height())
        } else {
            Vec2::new(view.width(), view.width() / aspect)
        }
    }

    /// Zoom so one image pixel is one physical screen pixel.
    pub fn one_to_one(&mut self, view: Rect, aspect: f32, image_px_wide: f32, pixels_per_point: f32) {
        let fit = Self::fit_size(view, aspect);
        self.zoom = image_px_wide / (fit.x * pixels_per_point);
        self.pan = Vec2::ZERO;
    }

    /// Screen pixels per image pixel (for display), given the page rect.
    pub fn scale(page: Rect, image_px_wide: f32, pixels_per_point: f32) -> f32 {
        page.width() * pixels_per_point / image_px_wide
    }

    /// Applies wheel / pinch / drag / double-click from `resp` (covering
    /// `view`) and returns where the page is drawn.
    pub fn update(&mut self, ui: &egui::Ui, view: Rect, resp: &Response, aspect: f32, pan_enabled: bool) -> Rect {
        if resp.double_clicked() {
            self.fit();
        }
        if resp.hovered() {
            let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta()));
            let factor = (scroll * 0.002).exp() * pinch;
            if (factor - 1.0).abs() > 1e-4 {
                let new_zoom = (self.zoom * factor).clamp(0.25, 60.0);
                let f = new_zoom / self.zoom;
                if let Some(c) = resp.hover_pos() {
                    // Keep the point under the cursor in place.
                    let p = c - view.center() - self.pan;
                    self.pan = c - view.center() - p * f;
                }
                self.zoom = new_zoom;
            }
        }
        if pan_enabled && resp.dragged() {
            self.pan += resp.drag_delta();
        }
        let size = Self::fit_size(view, aspect) * self.zoom;
        // Keep at least a corner of the page in view.
        let max = (size + view.size()) / 2.0 - Vec2::splat(40.0);
        self.pan = self.pan.clamp(-max.max(Vec2::ZERO), max.max(Vec2::ZERO));
        Rect::from_center_size(view.center() + self.pan, size)
    }
}
