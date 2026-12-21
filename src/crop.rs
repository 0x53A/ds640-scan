//! Per-page crop: a rectangle in the scan's pixel coordinates, optionally
//! rotated (fine deskew). Non-destructive: the scanner's JPEG stays the
//! source, the crop is applied at display time (texture coordinates), when
//! re-encoding (pixel warp) and, for original quality, in the PDF (the full
//! JPEG is embedded and placed/clipped, so nothing is re-encoded).

use eframe::egui::{Pos2, Vec2, vec2};

/// Paper masks. Fixed masks have the paper's physical size (only movable
/// and rotatable); `Free` can also be resized.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mask {
    A4,
    A5,
    Letter,
    Free,
}

impl Mask {
    pub const ALL: [Mask; 4] = [Mask::A4, Mask::A5, Mask::Letter, Mask::Free];

    pub fn label(self) -> &'static str {
        match self {
            Mask::A4 => "A4",
            Mask::A5 => "A5",
            Mask::Letter => "Letter",
            Mask::Free => "free",
        }
    }

    /// Portrait size in mm.
    pub fn size_mm(self) -> Option<(f32, f32)> {
        match self {
            Mask::A4 => Some((210.0, 297.0)),
            Mask::A5 => Some((148.0, 210.0)),
            Mask::Letter => Some((215.9, 279.4)),
            Mask::Free => None,
        }
    }
}

/// A crop rectangle in source pixels (y down).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Crop {
    pub mask: Mask,
    /// Fixed masks: long side along the scan's x axis. In scan coordinates,
    /// so the mask sticks to the paper when the page is rotated.
    pub landscape: bool,
    pub center: Pos2,
    /// Width/height along the rectangle's own axes.
    pub size: Vec2,
    /// Clockwise degrees (on screen, y down) of the rectangle relative to the scan.
    pub angle: f32,
}

impl Crop {
    /// The whole image, no rotation.
    pub fn full(width: u32, height: u32) -> Self {
        let size = vec2(width as f32, height as f32);
        Crop { mask: Mask::Free, landscape: false, center: (size / 2.0).to_pos2(), size, angle: 0.0 }
    }

    /// Source pixel of a point given in the rectangle's local frame
    /// (origin at the centre, axes along the rectangle).
    pub fn to_image(self, local: Vec2) -> Pos2 {
        let (s, c) = self.angle.to_radians().sin_cos();
        self.center + vec2(c * local.x - s * local.y, s * local.x + c * local.y)
    }

    /// Inverse of [`Crop::to_image`].
    pub fn to_local(self, p: Pos2) -> Vec2 {
        let (s, c) = self.angle.to_radians().sin_cos();
        let d = p - self.center;
        vec2(c * d.x + s * d.y, -s * d.x + c * d.y)
    }

    /// Corners in source pixels: top-left, top-right, bottom-right, bottom-left
    /// (of the cropped output, before display rotation).
    pub fn corners(&self) -> [Pos2; 4] {
        let h = self.size / 2.0;
        [vec2(-h.x, -h.y), vec2(h.x, -h.y), vec2(h.x, h.y), vec2(-h.x, h.y)].map(|l| self.to_image(l))
    }

    /// Output size in pixels.
    pub fn out_size(&self) -> (u32, u32) {
        (self.size.x.round().max(1.0) as u32, self.size.y.round().max(1.0) as u32)
    }

    /// Recomputes the size of a fixed mask for `dpi`.
    pub fn apply_mask(&mut self, dpi: u32) {
        let Some((w, h)) = self.mask.size_mm() else { return };
        let px = |mm: f32| mm / 25.4 * dpi as f32;
        self.size = if self.landscape { vec2(px(h), px(w)) } else { vec2(px(w), px(h)) };
    }

    pub fn is_axis_aligned(&self) -> bool {
        self.angle.abs() < 1e-4
    }
}

/// Cuts the crop out of `img` (bilinear when rotated; integer copy when
/// axis-aligned on whole pixels). Outside the scan is white.
pub fn apply(img: &image::RgbImage, crop: &Crop) -> image::RgbImage {
    let (w, h) = crop.out_size();
    let (iw, ih) = (img.width() as i64, img.height() as i64);
    let white = image::Rgb([255u8, 255, 255]);
    if crop.is_axis_aligned() {
        let x0 = (crop.center.x - w as f32 / 2.0).round() as i64;
        let y0 = (crop.center.y - h as f32 / 2.0).round() as i64;
        return image::RgbImage::from_fn(w, h, |x, y| {
            let (sx, sy) = (x0 + x as i64, y0 + y as i64);
            if sx >= 0 && sy >= 0 && sx < iw && sy < ih { *img.get_pixel(sx as u32, sy as u32) } else { white }
        });
    }
    let (s, c) = crop.angle.to_radians().sin_cos();
    let half = vec2(w as f32, h as f32) / 2.0;
    let raw = img.as_raw();
    let px = |x: i64, y: i64, k: usize| -> f32 {
        if x >= 0 && y >= 0 && x < iw && y < ih { raw[((y * iw + x) * 3) as usize + k] as f32 } else { 255.0 }
    };
    let mut out = image::RgbImage::new(w, h);
    let rows: Vec<(u32, &mut [u8])> = out.as_mut().chunks_mut(w as usize * 3).enumerate().map(|(y, r)| (y as u32, r)).collect();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let per = rows.len().div_ceil(threads).max(1);
    let mut rows = rows;
    std::thread::scope(|scope| {
        while !rows.is_empty() {
            let chunk: Vec<(u32, &mut [u8])> = rows.drain(..per.min(rows.len())).collect();
            scope.spawn(move || {
                for (y, row) in chunk {
                    let ly = y as f32 + 0.5 - half.y;
                    for x in 0..w {
                        let lx = x as f32 + 0.5 - half.x;
                        // Source position (pixel centres at +0.5).
                        let sx = crop.center.x + c * lx - s * ly - 0.5;
                        let sy = crop.center.y + s * lx + c * ly - 0.5;
                        let (fx, fy) = (sx.floor(), sy.floor());
                        let (ax, ay) = (sx - fx, sy - fy);
                        let (x0, y0) = (fx as i64, fy as i64);
                        for k in 0..3 {
                            let top = px(x0, y0, k) * (1.0 - ax) + px(x0 + 1, y0, k) * ax;
                            let bot = px(x0, y0 + 1, k) * (1.0 - ax) + px(x0 + 1, y0 + 1, k) * ax;
                            row[x as usize * 3 + k] = (top * (1.0 - ay) + bot * ay).round() as u8;
                        }
                    }
                }
            });
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_roundtrip_and_corners() {
        let c = Crop { mask: Mask::Free, landscape: false, center: Pos2::new(100.0, 50.0), size: vec2(40.0, 20.0), angle: 90.0 };
        let p = Pos2::new(113.0, 41.0);
        let back = c.to_image(c.to_local(p));
        assert!((back - p).length() < 1e-3);
        // Rotated 90° clockwise: the top-left corner moves to the top right.
        let tl = c.corners()[0];
        assert!((tl - Pos2::new(110.0, 30.0)).length() < 1e-3, "{tl:?}");
    }

    #[test]
    fn axis_aligned_crop_copies_pixels() {
        let img = image::RgbImage::from_fn(10, 10, |x, y| image::Rgb([x as u8, y as u8, 0]));
        let c = Crop { mask: Mask::Free, landscape: false, center: Pos2::new(5.0, 4.0), size: vec2(4.0, 2.0), angle: 0.0 };
        let out = apply(&img, &c);
        assert_eq!(out.dimensions(), (4, 2));
        assert_eq!(out.get_pixel(0, 0).0, [3, 3, 0]);
        // Tiny rotation: the bilinear path gives (almost) the same.
        let r = apply(&img, &Crop { angle: 0.001, ..c });
        assert_eq!(r.get_pixel(1, 1).0[0].abs_diff(4), 0);
    }

    #[test]
    fn fixed_mask_size() {
        let mut c = Crop::full(5100, 8400);
        c.mask = Mask::A4;
        c.apply_mask(600);
        assert!((c.size.x - 4960.6).abs() < 1.0 && (c.size.y - 7015.7).abs() < 1.0);
        c.landscape = true;
        c.apply_mask(600);
        assert!(c.size.x > c.size.y);
    }
}
