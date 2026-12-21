//! Export: re-encoding pages for a smaller PDF, live preview, target-size
//! search and saving. Runs on two background threads:
//!
//! * the *preview* thread decodes/re-encodes the one page being looked at
//!   (requests are coalesced, only the newest one is processed);
//! * the *plan* thread encodes all pages to get the exact total size, runs
//!   the target-size search and writes the PDF. A newer plan cancels an
//!   older one (generation counter).
//!
//! The scanner's JPEG is always the source: nothing is encoded twice.
//! "Original quality" embeds the scanner's JPEGs byte for byte.

use crate::crop::{self, Crop};
use crate::pdf;
use crossbeam_channel::{Receiver, Sender};
use eframe::egui;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Resolutions offered for export (and tried, top-down, by the target search).
pub const DPIS: [u32; 8] = [600, 400, 300, 200, 150, 120, 100, 75];
/// Highest JPEG quality the target search uses (above, files grow fast for no visible gain).
const Q_MAX: u8 = 92;
/// Lowest quality the target search accepts before dropping the resolution.
const Q_FLOOR: u8 = 50;
/// Lowest quality at all (last resort at the lowest resolution).
const Q_MIN: u8 = 20;

/// One source page.
#[derive(Clone)]
pub struct Src {
    pub id: u64,
    /// Changes whenever the crop changes (cache key).
    pub rev: u64,
    pub jpeg: Arc<[u8]>,
    pub dpi: u32,
    /// Width after cropping, in source pixels.
    pub width: u32,
    pub crop: Option<Crop>,
}

impl Src {
    /// Applies the crop to the decoded scan.
    pub fn cut(&self, img: image::RgbImage) -> image::RgbImage {
        match &self.crop {
            Some(c) => crop::apply(&img, c),
            None => img,
        }
    }

    fn key(&self, p: Params) -> CacheKey {
        (self.id, self.rev, p)
    }
}

/// Resolution and JPEG quality of a re-encoded export.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Params {
    pub dpi: u32,
    pub quality: u8,
}

/// What the plan thread is asked for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Goal {
    Manual(Params),
    /// Total PDF size in bytes.
    Target(u64),
}

pub struct Encoded {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Effective resolution (keeps the physical page size exact).
    pub dpi: f32,
}

pub fn decode(jpeg: &[u8]) -> Result<image::RgbImage, String> {
    image::load_from_memory(jpeg)
        .map(|i| i.into_rgb8())
        .map_err(|e| e.to_string())
}

/// Downscales to `dpi` (Lanczos3). Never upscales.
pub fn resize(img: &image::RgbImage, src_dpi: u32, dpi: u32) -> image::RgbImage {
    if dpi >= src_dpi {
        return img.clone();
    }
    let s = dpi as f64 / src_dpi as f64;
    let w = ((img.width() as f64 * s).round() as u32).max(1);
    let h = ((img.height() as f64 * s).round() as u32).max(1);
    let src = image::DynamicImage::ImageRgb8(img.clone());
    let mut dst = image::DynamicImage::ImageRgb8(image::RgbImage::new(w, h));
    fast_image_resize::Resizer::new()
        .resize(&src, &mut dst, None)
        .expect("resizing an RGB8 image");
    dst.into_rgb8()
}

/// JPEG, 4:2:0, optimized Huffman tables.
pub fn encode(img: &image::RgbImage, quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut out, quality);
    enc.set_sampling_factor(jpeg_encoder::SamplingFactor::R_4_2_0);
    enc.set_optimized_huffman_tables(true);
    enc.encode(img.as_raw(), img.width() as u16, img.height() as u16, jpeg_encoder::ColorType::Rgb)
        .expect("encoding JPEG");
    out
}

fn encoded(src: &Src, img: &image::RgbImage, quality: u8) -> Encoded {
    Encoded {
        jpeg: encode(img, quality),
        width: img.width(),
        height: img.height(),
        dpi: src.dpi as f32 * img.width() as f32 / src.width.max(1) as f32,
    }
}

/// Longest texture side the preview uploads (GPU limits; long-paper scans
/// are 21600 px tall).
const MAX_TEXTURE: u32 = 8192;

/// For display: downscaled if a side exceeds [`MAX_TEXTURE`].
pub fn to_color_image(img: &image::RgbImage) -> egui::ColorImage {
    let long = img.width().max(img.height());
    if long > MAX_TEXTURE {
        let s = MAX_TEXTURE as f64 / long as f64;
        let w = ((img.width() as f64 * s) as u32).max(1);
        let h = ((img.height() as f64 * s) as u32).max(1);
        let small = image::imageops::resize(img, w, h, image::imageops::FilterType::Triangle);
        return egui::ColorImage::from_rgb([w as usize, h as usize], small.as_raw());
    }
    egui::ColorImage::from_rgb([img.width() as usize, img.height() as usize], img.as_raw())
}

/// Approximate PDF overhead per page and per file (objects, xref).
pub fn pdf_overhead(pages: usize) -> u64 {
    400 + 350 * pages as u64
}

// ---------------------------------------------------------------- preview

pub struct PreviewReq {
    pub page: Src,
    /// Also send the full-resolution original.
    pub want_original: bool,
    /// Re-encode with these; `None`: original only.
    pub params: Option<Params>,
}

pub struct PreviewRes {
    pub page_id: u64,
    pub original: Option<egui::ColorImage>,
    /// Re-encoded and decoded again, so the preview shows the real artifacts.
    /// (params, crop rev, image, bytes).
    pub encoded: Option<(Params, u64, egui::ColorImage, usize)>,
}

pub fn spawn_preview(ctx: egui::Context) -> (Sender<PreviewReq>, Receiver<PreviewRes>) {
    let (req_tx, req_rx) = crossbeam_channel::unbounded::<PreviewReq>();
    let (res_tx, res_rx) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("export-preview".into())
        .spawn(move || {
            let mut decoded: Option<(u64, image::RgbImage)> = None;
            // Cropped and resized: (page id, crop rev, dpi, image).
            let mut resized: Option<(u64, u64, u32, image::RgbImage)> = None;
            while let Ok(mut req) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    // Keep an original request alive if a newer one for the same page drops it.
                    let keep = req.want_original && newer.page.id == req.page.id;
                    req = PreviewReq { want_original: newer.want_original || keep, ..newer };
                }
                let id = req.page.id;
                if decoded.as_ref().is_none_or(|(d, _)| *d != id) {
                    match decode(&req.page.jpeg) {
                        Ok(img) => decoded = Some((id, img)),
                        Err(err) => {
                            log::warn!("preview: cannot decode page: {err}");
                            continue;
                        }
                    }
                    resized = None;
                }
                let img = &decoded.as_ref().expect("decoded above").1;
                let original = req.want_original.then(|| to_color_image(img));
                let rev = req.page.rev;
                let encoded = req.params.map(|p| {
                    if resized.as_ref().is_none_or(|(rid, rrev, rdpi, _)| *rid != id || *rrev != rev || *rdpi != p.dpi) {
                        let cut = req.page.cut(img.clone());
                        resized = Some((id, rev, p.dpi, resize(&cut, req.page.dpi, p.dpi)));
                    }
                    let small = &resized.as_ref().expect("resized above").3;
                    let jpeg = encode(small, p.quality);
                    let back = decode(&jpeg).unwrap_or_else(|_| small.clone());
                    (p, rev, to_color_image(&back), jpeg.len())
                });
                if res_tx.send(PreviewRes { page_id: id, original, encoded }).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
        })
        .expect("spawning the preview thread");
    (req_tx, res_rx)
}

// ---------------------------------------------------------------- plan / save

pub enum PlanJob {
    Plan { generation: u64, pages: Vec<Src>, goal: Goal },
    /// `params: None` = original quality (crops are placed/clipped in the
    /// PDF). Rotations per page, same order.
    Save { pages: Vec<Src>, rotations: Vec<u16>, params: Option<Params>, path: PathBuf },
}

pub enum PlanEvent {
    Progress { generation: u64, done: usize, total: usize },
    Planned { generation: u64, result: Result<Plan, String> },
    Saved { path: PathBuf, page_ids: Vec<u64>, bytes: u64 },
    SaveFailed(String),
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub params: Params,
    /// Bytes per page, same order as the request.
    pub sizes: Vec<u64>,
    /// Estimated PDF size.
    pub total: u64,
    /// Target mode: whether the target was met.
    pub fits: bool,
}

pub struct Planner {
    pub jobs: Sender<PlanJob>,
    pub events: Receiver<PlanEvent>,
    generation: Arc<AtomicU64>,
}

impl Planner {
    /// Sets the newest generation (cancels older plans) and returns it.
    pub fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }
}

type CacheKey = (u64, u64, Params);
type Cache = HashMap<CacheKey, Arc<Encoded>>;

pub fn spawn_planner(ctx: egui::Context, document: Option<crate::reduce::Document>) -> Planner {
    let (job_tx, job_rx) = crossbeam_channel::unbounded::<PlanJob>();
    let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
    let generation = Arc::new(AtomicU64::new(0));
    let current = generation.clone();
    std::thread::Builder::new()
        .name("export-plan".into())
        .spawn(move || {
            // Encodings of the last plan, reused by the save.
            let mut cache = Cache::new();
            let send = |ev| {
                let _ = ev_tx.send(ev);
                ctx.request_repaint();
            };
            while let Ok(job) = job_rx.recv() {
                match job {
                    PlanJob::Plan { generation, pages, goal } => {
                        let stale = || current.load(Ordering::SeqCst) != generation;
                        if stale() {
                            continue;
                        }
                        let progress = |done, total| send(PlanEvent::Progress { generation, done, total });
                        let overhead = document.as_ref().map_or_else(|| pdf_overhead(pages.len()), |doc|
                            (doc.data.len() as u64).saturating_sub(doc.sizes.iter().sum()));
                        let result = match goal {
                            Goal::Manual(p) => plan_manual(&pages, p, overhead, &mut cache, &stale, &progress),
                            Goal::Target(bytes) => plan_target(&pages, bytes, overhead, &mut cache, &stale, &progress),
                        };
                        // `None`: superseded by a newer plan.
                        if let Some(result) = result {
                            send(PlanEvent::Planned { generation, result });
                        }
                    }
                    PlanJob::Save { pages, rotations, params, path } => {
                        send(match save(&pages, &rotations, params, &path, &cache, document.as_ref()) {
                            Ok(bytes) => PlanEvent::Saved {
                                path,
                                page_ids: pages.iter().map(|p| p.id).collect(),
                                bytes,
                            },
                            Err(err) => PlanEvent::SaveFailed(format!("Could not save {}: {err}", path.display())),
                        });
                    }
                }
            }
        })
        .expect("spawning the plan thread");
    Planner { jobs: job_tx, events: ev_rx, generation }
}

/// Maps `f` over `items` on all cores. `None` if `stale()` turned true.
fn par_map<T: Sync, R: Send>(
    items: &[T],
    f: impl Fn(&T) -> R + Sync,
    stale: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize) + Sync),
) -> Option<Vec<R>> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: std::sync::Mutex<Vec<Option<R>>> =
        std::sync::Mutex::new(std::iter::repeat_with(|| None).take(items.len()).collect());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    if stale() {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::SeqCst);
                    let Some(item) = items.get(i) else { return };
                    let r = f(item);
                    results.lock().expect("results lock")[i] = Some(r);
                    progress(done.fetch_add(1, Ordering::SeqCst) + 1);
                }
            });
        }
    });
    if stale() {
        return None;
    }
    results.into_inner().expect("results lock").into_iter().collect()
}

fn total_of(overhead: u64, sizes: &[u64]) -> u64 {
    sizes.iter().sum::<u64>() + overhead
}

fn sizes_of(encs: &[Encoded]) -> Vec<u64> {
    encs.iter().map(|e| e.jpeg.len() as u64).collect()
}

fn encode_page(src: &Src, p: Params) -> Result<Encoded, String> {
    let img = src.cut(decode(&src.jpeg)?);
    Ok(encoded(src, &resize(&img, src.dpi, p.dpi), p.quality))
}

fn plan_manual(
    pages: &[Src],
    p: Params,
    overhead: u64,
    cache: &mut Cache,
    stale: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Option<Result<Plan, String>> {
    let n = pages.len();
    let work: Vec<(&Src, Option<Arc<Encoded>>)> =
        pages.iter().map(|s| (s, cache.get(&s.key(p)).cloned())).collect();
    let encs = par_map(
        &work,
        |(src, known)| match known {
            Some(e) => Ok(e.clone()),
            None => encode_page(src, p).map(Arc::new),
        },
        stale,
        &|d| progress(d, n),
    )?;
    let encs: Result<Vec<Arc<Encoded>>, String> = encs.into_iter().collect();
    Some(encs.map(|encs| {
        cache.retain(|(_, _, cp), _| *cp == p);
        let sizes: Vec<u64> = encs.iter().map(|e| e.jpeg.len() as u64).collect();
        for (src, e) in pages.iter().zip(encs) {
            cache.insert(src.key(p), e);
        }
        Plan { params: p, total: total_of(overhead, &sizes), sizes, fits: true }
    }))
}

/// Highest resolution (top-down through [`DPIS`]) at which some quality
/// ≥ [`Q_FLOOR`] fits, then the highest such quality (binary search). At
/// the lowest resolution, qualities down to [`Q_MIN`] are allowed.
fn plan_target(
    pages: &[Src],
    target: u64,
    overhead: u64,
    cache: &mut Cache,
    stale: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Option<Result<Plan, String>> {
    let n = pages.len();
    let max_dpi = pages.iter().map(|p| p.dpi).max().unwrap_or(300).max(75);
    let dpis: Vec<u32> = DPIS.iter().copied().filter(|&d| d <= max_dpi).collect();
    let decoded = par_map(pages, |s| decode(&s.jpeg).map(|img| s.cut(img)), stale, &|d| progress(d, n))?;
    let decoded: Vec<image::RgbImage> = match decoded.into_iter().collect() {
        Ok(d) => d,
        Err(e) => return Some(Err(e)),
    };
    let mut best: Option<(Params, Vec<Encoded>)> = None;
    for (k, &dpi) in dpis.iter().enumerate() {
        let last = k + 1 == dpis.len();
        let pairs: Vec<(&Src, &image::RgbImage)> = pages.iter().zip(&decoded).collect();
        let small = par_map(&pairs, |(s, img)| resize(img, s.dpi, dpi), stale, &|_| {})?;
        let pairs: Vec<(&Src, &image::RgbImage)> = pages.iter().zip(&small).collect();
        let try_q = |q: u8| par_map(&pairs, |(s, img)| encoded(s, img, q), stale, &|_| {});
        let floor = if last { Q_MIN } else { Q_FLOOR };
        // Binary search the highest q in [floor, Q_MAX] that fits.
        let (mut lo, mut hi) = (floor, Q_MAX);
        let mut found: Option<(u8, Vec<Encoded>)> = None;
        let mut smallest: Option<(u8, Vec<Encoded>)> = None;
        while lo <= hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let encs = try_q(mid)?;
            if total_of(overhead, &sizes_of(&encs)) <= target {
                found = Some((mid, encs));
                lo = mid + 1;
            } else {
                if smallest.as_ref().is_none_or(|(sq, _)| mid < *sq) {
                    smallest = Some((mid, encs));
                }
                if mid == floor {
                    break;
                }
                hi = mid - 1;
            }
        }
        if let Some((q, encs)) = found {
            best = Some((Params { dpi, quality: q }, encs));
            break;
        }
        if last {
            // Nothing fits: the smallest result tried.
            let (q, encs) = match smallest {
                Some(s) => s,
                None => (floor, try_q(floor)?),
            };
            best = Some((Params { dpi, quality: q }, encs));
        }
    }
    let (params, encs) = best?;
    let sizes = sizes_of(&encs);
    let total = total_of(overhead, &sizes);
    cache.clear();
    for (src, e) in pages.iter().zip(encs) {
        cache.insert(src.key(params), Arc::new(e));
    }
    Some(Ok(Plan { params, sizes, total, fits: total <= target }))
}

fn save(pages: &[Src], rotations: &[u16], params: Option<Params>, path: &Path, cache: &Cache, document: Option<&crate::reduce::Document>) -> Result<u64, String> {
    let encs: Vec<Option<Arc<Encoded>>> = match params {
        None => vec![None; pages.len()],
        Some(p) => {
            let encs = par_map(
                pages,
                |s| match cache.get(&s.key(p)) {
                    Some(e) => Ok(e.clone()),
                    None => encode_page(s, p).map(Arc::new),
                },
                &|| false,
                &|_| {},
            )
            .expect("not cancellable");
            encs.into_iter().map(|e| e.map(Some)).collect::<Result<_, String>>()?
        }
    };
    if let Some(doc) = document {
        use std::io::Write;
        let bytes = doc.process(Some(&encs))?;
        let mut file = std::fs::File::create_new(path).map_err(|e| format!("Choose a new file name. {e}"))?;
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        return Ok(bytes.len() as u64);
    }
    let mut pdf_pages = Vec::with_capacity(pages.len());
    for (i, s) in pages.iter().enumerate() {
        pdf_pages.push(match &encs[i] {
            Some(e) => pdf::PdfPage {
                jpeg: &e.jpeg,
                width: e.width,
                height: e.height,
                dpi: e.dpi,
                rotation: rotations[i],
                crop: None,
            },
            None => {
                let (width, height) =
                    image::ImageReader::with_format(std::io::Cursor::new(&s.jpeg[..]), image::ImageFormat::Jpeg)
                        .into_dimensions()
                        .map_err(|e| e.to_string())?;
                pdf::PdfPage { jpeg: &s.jpeg, width, height, dpi: s.dpi as f32, rotation: rotations[i], crop: s.crop }
            }
        });
    }
    let bytes = pdf::write(&pdf_pages);
    std::fs::write(path, &bytes).map_err(|e| e.to_string())?;
    Ok(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(id: u64) -> Src {
        // Noisy image so the JPEG size depends on quality and resolution.
        let img = image::RgbImage::from_fn(600, 800, |x, y| {
            let v = ((x * 7919 + y * 104_729) ^ (x * y)) as u8;
            image::Rgb([v, v.wrapping_mul(3), 255 - v])
        });
        Src { id, rev: 0, jpeg: encode(&img, 95).into(), dpi: 300, width: 600, crop: None }
    }

    #[test]
    fn resize_keeps_physical_size() {
        let s = src(1);
        let e = encode_page(&s, Params { dpi: 150, quality: 75 }).unwrap();
        assert_eq!((e.width, e.height), (300, 400));
        assert!((e.dpi - 150.0).abs() < 0.01);
    }

    #[test]
    fn target_search_meets_target() {
        let pages = vec![src(1), src(2)];
        let mut cache = Cache::new();
        let full = plan_manual(&pages, Params { dpi: 300, quality: 92 }, pdf_overhead(pages.len()), &mut cache, &|| false, &|_, _| {})
            .unwrap()
            .unwrap();
        let target = full.total / 3;
        let plan = plan_target(&pages, target, pdf_overhead(pages.len()), &mut cache, &|| false, &|_, _| {}).unwrap().unwrap();
        assert!(plan.fits, "{plan:?} target {target}");
        assert!(plan.total <= target);
        assert!(plan.params.dpi < 300 || plan.params.quality < 92);
    }
}

#[cfg(test)]
mod crop_tests {
    use super::*;

    #[test]
    fn cropped_export_has_crop_size() {
        let img = image::RgbImage::from_pixel(600, 800, image::Rgb([90, 120, 200]));
        let mut c = Crop::full(600, 800);
        c.size = egui::vec2(300.0, 200.0);
        c.angle = 2.0;
        let s = Src { id: 1, rev: 1, jpeg: encode(&img, 95).into(), dpi: 300, width: 300, crop: Some(c) };
        let e = encode_page(&s, Params { dpi: 150, quality: 75 }).unwrap();
        assert_eq!((e.width, e.height), (150, 100));
        assert!((e.dpi - 150.0).abs() < 0.01);
    }
}

#[test]
#[ignore = "requires PyMuPDF and the mixed PDF fixture from tests/reducer.py"]
fn reduce_mixed_pdf() {
    let path = PathBuf::from(std::env::var_os("REDUCER_FIXTURE").unwrap());
    let (doc, images) = crate::reduce::Document::open(path.clone()).unwrap();
    assert_eq!(images.len(), 2);
    let sources: Vec<_> = images.into_iter().enumerate().map(|(i, image)| {
        assert_eq!(image.dpi, 300);
        Src { id: i as u64, rev: 0, jpeg: image.jpeg, width: image.width, dpi: image.dpi, crop: None }
    }).collect();
    let reduce = |dest: &Path| save(&sources, &[], Some(Params { dpi: 200, quality: 75 }), dest, &Cache::new(), Some(&doc));
    assert!(reduce(&path).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), &*doc.data);
    assert!(reduce(&path.with_extension("reduced.pdf")).unwrap() < doc.data.len() as u64);
}
