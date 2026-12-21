//! Writes pages to a PDF. JPEGs are embedded unchanged (DCTDecode): either
//! the scanner's own (original quality) or the export's re-encoded ones.
//! Rotation is the page's `/Rotate` attribute. A crop (original quality)
//! is done by placing the whole image so the crop rectangle fills the page;
//! the media box clips the rest. Nothing is re-encoded.

use crate::crop::Crop;
use eframe::egui::Pos2;
use pdf_writer::{Content, Filter, Finish, Name, Pdf, Rect, Ref};

pub struct PdfPage<'a> {
    pub jpeg: &'a [u8],
    pub width: u32,
    pub height: u32,
    /// Pixels per inch; sets the physical page size.
    pub dpi: f32,
    /// Clockwise, multiple of 90.
    pub rotation: u16,
    /// Crop in image pixels; `None`: the whole image.
    pub crop: Option<Crop>,
}

/// Page size in pt and the image transform (`cm`) for a page.
fn placement(p: &PdfPage<'_>) -> (f32, f32, [f32; 6]) {
    let k = 72.0 / p.dpi.max(1.0);
    let Some(crop) = p.crop else {
        let (w, h) = (p.width as f32 * k, p.height as f32 * k);
        return (w, h, [w, 0.0, 0.0, h, 0.0, 0.0]);
    };
    let (w, h) = (crop.size.x * k, crop.size.y * k);
    // Image space (s, t) in the unit square, t up -> source pixel -> crop
    // frame -> page (pt, y up, origin bottom-left of the crop).
    let to_page = |s: f32, t: f32| {
        let px = Pos2::new(s * p.width as f32, (1.0 - t) * p.height as f32);
        let l = crop.to_local(px);
        ((l.x + crop.size.x / 2.0) * k, (crop.size.y / 2.0 - l.y) * k)
    };
    let (e, f) = to_page(0.0, 0.0);
    let (ax, ay) = to_page(1.0, 0.0);
    let (cx, cy) = to_page(0.0, 1.0);
    (w, h, [ax - e, ay - f, cx - e, cy - f, e, f])
}

pub fn write(pages: &[PdfPage<'_>]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    let catalog = Ref::new(1);
    let tree = Ref::new(2);
    let page_ref = |i: usize| Ref::new(3 + 3 * i as i32);
    let image_ref = |i: usize| Ref::new(4 + 3 * i as i32);
    let content_ref = |i: usize| Ref::new(5 + 3 * i as i32);
    let name = Name(b"Im0");

    pdf.catalog(catalog).pages(tree);
    pdf.pages(tree).kids((0..pages.len()).map(page_ref)).count(pages.len() as i32);

    for (i, p) in pages.iter().enumerate() {
        let (w, h, matrix) = placement(p);

        let mut page = pdf.page(page_ref(i));
        page.media_box(Rect::new(0.0, 0.0, w, h));
        page.parent(tree);
        page.contents(content_ref(i));
        if p.rotation % 360 != 0 {
            page.rotate(i32::from(p.rotation % 360));
        }
        page.resources().x_objects().pair(name, image_ref(i));
        page.finish();

        let mut image = pdf.image_xobject(image_ref(i), p.jpeg);
        image.filter(Filter::DctDecode);
        image.width(p.width as i32);
        image.height(p.height as i32);
        image.color_space().device_rgb();
        image.bits_per_component(8);
        image.finish();

        let mut content = Content::new();
        content.save_state();
        content.transform(matrix);
        content.x_object(name);
        content.restore_state();
        pdf.stream(content_ref(i), &content.finish());
    }
    pdf.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_pages_with_rotation() {
        let img = image::RgbImage::from_pixel(30, 60, image::Rgb([200, 100, 50]));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg).encode_image(&img).unwrap();
        let pages = [
            PdfPage { jpeg: &jpeg, width: 30, height: 60, dpi: 300.0, rotation: 0, crop: None },
            PdfPage { jpeg: &jpeg, width: 30, height: 60, dpi: 300.0, rotation: 90, crop: None },
        ];
        let out = write(&pages);
        let text = String::from_utf8_lossy(&out);
        assert!(out.starts_with(b"%PDF-"));
        assert!(text.contains("/Count 2"));
        assert!(text.contains("/Rotate 90"));
        assert!(text.contains("/DCTDecode"));
        // 30 px at 300 DPI = 7.2 pt.
        assert!(text.contains("7.2"));
    }

    #[test]
    fn crop_placement() {
        use eframe::egui::vec2;
        let page = |crop| PdfPage { jpeg: &[], width: 300, height: 600, dpi: 72.0, rotation: 0, crop };
        // Axis-aligned crop of x 100..200, y 50..250: page 100x200 pt, image
        // shifted left by 100 and down so that y=250 lands on the bottom edge.
        let c = Crop { mask: crate::crop::Mask::Free, landscape: false, center: Pos2::new(150.0, 150.0), size: vec2(100.0, 200.0), angle: 0.0 };
        let (w, h, m) = placement(&page(Some(c)));
        assert_eq!((w, h), (100.0, 200.0));
        let close = |a: [f32; 6], b: [f32; 6]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3);
        assert!(close(m, [300.0, 0.0, 0.0, 600.0, -100.0, -350.0]), "{m:?}");
        // No crop: the image fills the page.
        assert!(close(placement(&page(None)).2, [300.0, 0.0, 0.0, 600.0, 0.0, 0.0]));
    }
}
