//! ds640-scan: a page accumulator for the Brother DS-640.
//!
//! Insert sheets, they are scanned automatically and collected; rotate,
//! reorder and delete pages, then export them as one PDF (original quality
//! or re-encoded, with a live before/after preview).

mod crop;
mod export;
mod pdf;
mod reduce;
mod theme;
mod worker;
mod zoom;

use brother_ds640::{FixedArea, LongPaper, ScanSettings};
use crop::{Crop, Mask};
use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{self, Color32, Key, Modifiers, Pos2, Rect, Sense, Stroke, Vec2};
use std::path::PathBuf;
use std::sync::Arc;
use worker::{Cmd, Event, Status};
use zoom::Zoom;

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let mut args = std::env::args_os().skip(1);
    let input = if args.next().as_deref() == Some(std::ffi::OsStr::new("--reduce-pdf")) {
        let path = match args.next() {
            Some(path) => std::path::absolute(path).ok(),
            None => match rfd::FileDialog::new().add_filter("PDF", &["pdf"]).pick_file() {
                Some(path) => Some(path),
                None => return Ok(()),
            },
        };
        match path.ok_or_else(|| "Select one local PDF".to_owned()).and_then(reduce::Document::open) {
            Ok(input) => Some(input),
            Err(error) => {
                eprintln!("{error}");
                rfd::MessageDialog::new().set_title("Reduce Image Size").set_description(error)
                    .set_level(rfd::MessageLevel::Error).show();
                return Ok(());
            }
        }
    } else { None };
    let title = input.as_ref().map_or_else(|| "ds640-scan".into(), |(doc, _)|
        format!("Reduce Image Size — {}", doc.path.display()));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_app_id("ds640-scan")
            .with_inner_size([1100.0, 780.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native("ds640-scan", options, Box::new(move |cc| Ok(Box::new(App::new(&cc.egui_ctx, input)))))
}

struct Page {
    /// Unique within the run (caches and background results refer to it).
    id: u64,
    jpeg: Arc<[u8]>,
    width: u32,
    height: u32,
    dpi: u32,
    /// Clockwise degrees, multiple of 90.
    rotation: u16,
    /// Non-destructive crop (the scan itself is kept); `None`: whole scan.
    crop: Option<Crop>,
    /// Bumped on every crop change (export caches key on it).
    crop_rev: u64,
    texture: egui::TextureHandle,
    /// Copy in the unsaved-pages journal; removed once the page is saved or deleted.
    journal: Option<PathBuf>,
}

impl Page {
    fn src(&self) -> export::Src {
        export::Src {
            id: self.id,
            rev: self.crop_rev,
            jpeg: self.jpeg.clone(),
            dpi: self.dpi,
            width: self.view_crop().out_size().0,
            crop: self.crop,
        }
    }

    /// The crop, or the whole scan.
    fn view_crop(&self) -> Crop {
        self.crop.unwrap_or_else(|| Crop::full(self.width, self.height))
    }

    fn img_size(&self) -> (f32, f32) {
        (self.width as f32, self.height as f32)
    }

    fn set_crop(&mut self, crop: Option<Crop>) {
        if self.crop != crop {
            self.crop = crop;
            self.crop_rev += 1;
        }
    }

    /// Size in pixels of `size` as displayed (after rotation).
    fn shown(&self, size: Vec2) -> Vec2 {
        if self.rotation % 180 == 90 { Vec2::new(size.y, size.x) } else { size }
    }

    /// Width in image pixels as displayed (cropped, rotated).
    fn shown_width(&self) -> u32 {
        self.shown(self.view_crop().size).x.round() as u32
    }

    /// Aspect ratio (w/h) as displayed (cropped, rotated).
    fn aspect(&self) -> f32 {
        let s = self.shown(self.view_crop().size);
        s.x / s.y
    }

    /// Aspect ratio of the whole scan as displayed (crop editing).
    fn full_aspect(&self) -> f32 {
        let s = self.shown(Vec2::new(self.width as f32, self.height as f32));
        s.x / s.y
    }
}

/// What a drag in the crop editor does (decided when it starts).
#[derive(Clone, Copy, PartialEq)]
enum CropDrag {
    Move,
    /// Corner index (top-left, top-right, bottom-right, bottom-left).
    Corner(usize),
    Pan,
}

/// Maps between scan pixels and the screen for a page drawn into `rect`
/// with a clockwise rotation (multiple of 90°).
struct PageXf {
    rect: Rect,
    w: f32,
    h: f32,
    q: u16,
}

impl PageXf {
    fn new(rect: Rect, (w, h): (f32, f32), rotation: u16) -> Self {
        Self { rect, w, h, q: rotation / 90 % 4 }
    }

    fn to_screen(&self, p: Pos2) -> Pos2 {
        let (u, v) = (p.x / self.w, p.y / self.h);
        let (x, y) = match self.q {
            0 => (u, v),
            1 => (1.0 - v, u),
            2 => (1.0 - u, 1.0 - v),
            _ => (v, 1.0 - u),
        };
        self.rect.min + Vec2::new(x * self.rect.width(), y * self.rect.height())
    }

    fn to_image(&self, s: Pos2) -> Pos2 {
        let x = (s.x - self.rect.min.x) / self.rect.width();
        let y = (s.y - self.rect.min.y) / self.rect.height();
        let (u, v) = match self.q {
            0 => (x, y),
            1 => (y, 1.0 - x),
            2 => (1.0 - x, 1.0 - y),
            _ => (1.0 - y, x),
        };
        Pos2::new(u * self.w, v * self.h)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum View {
    Scan,
    Export,
}

/// Plan request identity: goal plus the pages (id, crop rev) it was computed for.
type PlanKey = (export::Goal, Vec<(u64, u64)>);

/// State of the export view.
struct ExportUi {
    /// Embed the scanner's JPEGs unchanged.
    original: bool,
    use_target: bool,
    target_mb: f32,
    dpi: u32,
    quality: u8,
    /// Divider position: left of it the original, right the export.
    split: f32,
    zoom: Zoom,
    /// Last plan sent, and a changed key waiting for its debounce.
    sent: Option<PlanKey>,
    pending: Option<(PlanKey, f64)>,
    generation: u64,
    plan: Option<export::Plan>,
    plan_error: Option<String>,
    progress: Option<(usize, usize)>,
    /// Re-encoded preview of one page: (page id, crop rev, params, texture, bytes).
    preview: Option<(u64, u64, export::Params, egui::TextureHandle, usize)>,
    saving: bool,
}

impl ExportUi {
    fn new() -> Self {
        Self {
            original: false,
            use_target: false,
            target_mb: 1.0,
            dpi: 200,
            quality: 75,
            split: 0.25,
            zoom: Zoom::default(),
            sent: None,
            pending: None,
            generation: 0,
            plan: None,
            plan_error: None,
            progress: None,
            preview: None,
            saving: false,
        }
    }

    fn goal(&self) -> Option<export::Goal> {
        if self.original {
            None
        } else if self.use_target {
            Some(export::Goal::Target((self.target_mb as f64 * 1e6) as u64))
        } else {
            Some(export::Goal::Manual(export::Params { dpi: self.dpi, quality: self.quality }))
        }
    }

    /// Whether `plan` belongs to the current goal (not an older request).
    fn plan_current(&self, ids: &[(u64, u64)]) -> bool {
        self.plan_error.is_none() && self.plan.is_some() && self.sent.as_ref().is_some_and(|(g, i)| Some(*g) == self.goal() && i == ids)
            && self.progress.is_none()
    }

    /// Re-encoding parameters for the preview and the save; `None` for
    /// original quality or while the target search has no result yet.
    fn params(&self) -> Option<export::Params> {
        match self.goal()? {
            export::Goal::Manual(p) => Some(p),
            export::Goal::Target(_) => self.plan.as_ref().map(|p| p.params),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Confirm {
    Clear,
    Quit,
}

struct App {
    document: Option<reduce::Document>,
    cmds: Sender<Cmd>,
    events: Receiver<Event>,
    status: Status,
    pages: Vec<Page>,
    selected: Option<usize>,
    /// Pages changed since the last save.
    dirty: bool,
    auto: bool,
    dpi: u32,
    long_paper: bool,
    brightness: u8,
    contrast: u8,
    notice: Option<(String, bool)>,
    save_dir: Option<PathBuf>,
    confirm: Option<Confirm>,
    quitting: bool,
    texture_counter: u64,
    /// Prefix of this run's backup files.
    session: String,
    /// Page being dragged in the strip, and where it would be dropped.
    drag: Option<(usize, usize)>,
    view: View,
    next_id: u64,
    /// Full-resolution texture of one page (for zooming).
    fullres: Option<(u64, egui::TextureHandle)>,
    /// Last preview request sent: (page id, crop rev, params, with original).
    requested: Option<(u64, u64, Option<export::Params>, bool)>,
    preview_tx: Sender<export::PreviewReq>,
    preview_rx: Receiver<export::PreviewRes>,
    planner: export::Planner,
    export: ExportUi,
    scan_zoom: Zoom,
    /// Page the scan view's zoom belongs to (reset on page change).
    scan_zoom_page: Option<(u64, u16, bool)>,
    /// The scan view shows the whole scan with the crop rectangle to edit.
    crop_edit: bool,
    crop_drag: Option<CropDrag>,
}

impl App {
    fn new(ctx: &egui::Context, input: Option<(reduce::Document, Vec<worker::ScannedPage>)>) -> Self {
        theme::apply(ctx);
        let auto = true;
        let (preview_tx, preview_rx) = export::spawn_preview(ctx.clone());
        let mut app = Self {
            document: input.as_ref().map(|(doc, _)| doc.clone()),
            cmds: crossbeam_channel::unbounded().0,
            events: crossbeam_channel::unbounded().1,
            status: Status::Absent,
            pages: Vec::new(),
            selected: None,
            dirty: false,
            auto,
            dpi: 300,
            long_paper: false,
            brightness: 50,
            contrast: 50,
            notice: None,
            save_dir: dirs_documents(),
            confirm: None,
            quitting: false,
            texture_counter: 0,
            session: chrono::Local::now().format("%Y%m%d-%H%M%S").to_string(),
            drag: None,
            view: View::Scan,
            next_id: 0,
            fullres: None,
            requested: None,
            preview_tx,
            preview_rx,
            planner: export::spawn_planner(ctx.clone(), input.as_ref().map(|(doc, _)| doc.clone())),
            export: ExportUi::new(),
            scan_zoom: Zoom::default(),
            scan_zoom_page: None,
            crop_edit: false,
            crop_drag: None,
        };
        if let Some((doc, images)) = input {
            app.save_dir = doc.path.parent().map(PathBuf::from);
            for image in images {
                app.add_page(ctx, image, false);
            }
            app.selected = Some(0);
            app.dirty = false;
            app.view = View::Export;
            return app;
        }
        let (cmds, events) = worker::spawn(ctx.clone(), app.settings(), auto);
        app.cmds = cmds;
        app.events = events;
        app.restore_journal(ctx);
        app
    }

    fn settings(&self) -> ScanSettings {
        let mut s = ScanSettings::new()
            .resolution(self.dpi)
            .brightness(self.brightness)
            .contrast(self.contrast);
        if self.long_paper {
            s = s.long_paper(LongPaper::MAX);
        } else if self.dpi > 300 {
            // Auto size + deskew only goes up to 300 dpi.
            s = s.fixed_area(FixedArea::MAX);
        }
        s
    }

    fn push_settings(&self) {
        let _ = self.cmds.send(Cmd::Settings(self.settings()));
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                Event::Status(s) => self.status = s,
                Event::Notice(msg) => self.notice = Some((msg, true)),
                Event::Page(p) => self.add_page(ctx, p, true),
            }
        }
        while let Ok(res) = self.preview_rx.try_recv() {
            if !self.pages.iter().any(|p| p.id == res.page_id) {
                continue;
            }
            if let Some(img) = res.original {
                let tex = ctx.load_texture(format!("full-{}", res.page_id), img, sharp_texture());
                self.fullres = Some((res.page_id, tex));
            }
            if let Some((params, rev, img, bytes)) = res.encoded {
                let tex = ctx.load_texture(format!("enc-{}", res.page_id), img, sharp_texture());
                self.export.preview = Some((res.page_id, rev, params, tex, bytes));
            }
        }
        while let Ok(ev) = self.planner.events.try_recv() {
            let ex = &mut self.export;
            match ev {
                export::PlanEvent::Progress { generation, done, total } if generation == ex.generation => {
                    ex.progress = Some((done, total));
                }
                export::PlanEvent::Progress { .. } => {}
                export::PlanEvent::Planned { generation, result } if generation == ex.generation => {
                    ex.progress = None;
                    match result {
                        Ok(plan) => {
                            ex.plan = Some(plan);
                            ex.plan_error = None;
                        }
                        Err(err) => {
                            ex.plan = None;
                            ex.plan_error = Some(err);
                        }
                    }
                }
                export::PlanEvent::Planned { .. } => {}
                export::PlanEvent::Saved { path, page_ids, bytes } => {
                    ex.saving = false;
                    let ids: Vec<u64> = self.pages.iter().map(|p| p.id).collect();
                    if ids == page_ids {
                        self.dirty = false;
                        self.journal_forget_all();
                    }
                    self.save_dir = path.parent().map(PathBuf::from);
                    self.notice = Some((
                        format!("Saved {} to {}", human_bytes(bytes), path.display()),
                        false,
                    ));
                    if self.document.is_none() { self.view = View::Scan; }
                }
                export::PlanEvent::SaveFailed(err) => {
                    ex.saving = false;
                    self.notice = Some((err, true));
                }
            }
        }
    }

    /// Asks the preview thread for what the current view lacks: the
    /// full-resolution original and, in the export view, the re-encoded page.
    fn request_preview(&mut self) {
        let Some(page) = self.selected.and_then(|i| self.pages.get(i)) else { return };
        let want_original = self.fullres.as_ref().is_none_or(|(id, _)| *id != page.id);
        let params = if self.view == View::Export { self.export.params() } else { None };
        let have_encoded = params.is_none()
            || self.export.preview.as_ref().is_some_and(|(id, rev, p, _, _)| {
                *id == page.id && *rev == page.crop_rev && Some(*p) == params
            });
        if !want_original && have_encoded {
            self.requested = None;
            return;
        }
        let key = (page.id, page.crop_rev, params, want_original);
        if self.requested != Some(key) {
            self.requested = Some(key);
            let _ = self.preview_tx.send(export::PreviewReq { page: page.src(), want_original, params });
        }
    }

    /// Keeps the plan (exact total, target search) in sync with the export
    /// settings, debounced so dragging a slider doesn't flood the thread.
    fn update_plan(&mut self, ctx: &egui::Context) {
        let ids: Vec<(u64, u64)> = self.pages.iter().map(|p| (p.id, p.crop_rev)).collect();
        let Some(goal) = self.export.goal() else { return };
        let key: PlanKey = (goal, ids);
        if self.export.sent.as_ref() == Some(&key) {
            self.export.pending = None;
            return;
        }
        let now = ctx.input(|i| i.time);
        match &self.export.pending {
            Some((k, t)) if *k == key => {
                if now - t < 0.25 {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
            }
            _ => {
                self.export.pending = Some((key, now));
                ctx.request_repaint_after(std::time::Duration::from_millis(300));
                return;
            }
        }
        let generation = self.planner.next_generation();
        self.export.generation = generation;
        self.export.progress = Some((0, self.pages.len()));
        self.export.plan_error = None;
        let _ = self.planner.jobs.send(export::PlanJob::Plan {
            generation,
            pages: self.pages.iter().map(Page::src).collect(),
            goal,
        });
        self.export.sent = Some(key);
        self.export.pending = None;
    }

    /// Adds a scanned (or restored) page. `journal`: write it to the journal.
    fn add_page(&mut self, ctx: &egui::Context, p: worker::ScannedPage, journal: bool) {
        self.texture_counter += 1;
        let texture = ctx.load_texture(
            format!("page-{}", self.texture_counter),
            p.preview,
            egui::TextureOptions::LINEAR,
        );
        self.next_id += 1;
        // Fixed-area scans (> 300 dpi) of a stack: a new page starts with the
        // previous page's crop and rotation, if it has the same width and resolution.
        let inherit = self
            .pages
            .last()
            .filter(|l| p.dpi > 300 && l.dpi == p.dpi && l.width == p.width && l.crop.is_some());
        let (crop, rotation) = inherit.map_or((None, 0), |l| (l.crop, l.rotation));
        self.pages.push(Page {
            id: self.next_id,
            jpeg: p.jpeg,
            width: p.width,
            height: p.height,
            dpi: p.dpi,
            rotation,
            crop,
            crop_rev: 0,
            texture,
            journal: p.journal,
        });
        self.selected = Some(self.pages.len() - 1);
        self.dirty = true;
        if journal {
            self.journal_write(self.pages.len() - 1);
        }
        self.notice = None;
    }

    /// Writes a freshly scanned page to the unsaved-pages journal, so a crash
    /// never loses scans. Journal files are removed again on save, delete,
    /// clear and discard; leftovers are restored on the next start.
    fn journal_write(&mut self, i: usize) {
        let Some(dir) = journal_dir() else { return };
        self.texture_counter += 1;
        let page = &self.pages[i];
        let path = dir.join(format!("{}-{:04}-{}dpi.jpg", self.session, self.texture_counter, page.dpi));
        match std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &page.jpeg)) {
            Ok(()) => self.pages[i].journal = Some(path),
            Err(err) => log::warn!("journal write for page {} failed: {err}", i + 1),
        }
    }

    /// Removes the journal files of all current pages (after save or discard).
    fn journal_forget_all(&mut self) {
        for p in &mut self.pages {
            if let Some(path) = p.journal.take() {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn clear_pages(&mut self) {
        self.journal_forget_all();
        self.pages.clear();
        self.selected = None;
        self.dirty = false;
    }

    /// Loads journal files left by a crashed session.
    fn restore_journal(&mut self, ctx: &egui::Context) {
        let Some(dir) = journal_dir() else { return };
        let Ok(entries) = std::fs::read_dir(&dir) else { return };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "jpg"))
            .collect();
        files.sort();
        let mut restored = 0;
        for path in files {
            let dpi = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.rsplit('-').next())
                .and_then(|s| s.strip_suffix("dpi"))
                .and_then(|s| s.parse().ok())
                .unwrap_or(300);
            match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|jpeg| {
                worker::prepare(jpeg, dpi).map_err(|e| e.to_string())
            }) {
                Ok(mut page) => {
                    page.journal = Some(path);
                    self.add_page(ctx, page, false);
                    restored += 1;
                }
                Err(err) => log::warn!("cannot restore {}: {err}", path.display()),
            }
        }
        if restored > 0 {
            self.notice = Some((format!("Restored {restored} unsaved pages from an earlier session"), false));
        }
    }

    fn rotate(&mut self, delta: u16) {
        if let Some(p) = self.selected.and_then(|i| self.pages.get_mut(i)) {
            p.rotation = (p.rotation + delta) % 360;
            self.dirty = true;
        }
    }

    fn delete_selected(&mut self) {
        if let Some(i) = self.selected.filter(|&i| i < self.pages.len()) {
            if let Some(path) = self.pages.remove(i).journal {
                let _ = std::fs::remove_file(path);
            }
            self.dirty = !self.pages.is_empty() || self.dirty;
            self.selected = if self.pages.is_empty() { None } else { Some(i.min(self.pages.len() - 1)) };
        }
    }

    fn move_page(&mut self, from: usize, to: usize) {
        if from < self.pages.len() && to < self.pages.len() && from != to {
            let page = self.pages.remove(from);
            self.pages.insert(to, page);
            self.selected = Some(to);
            self.dirty = true;
        }
    }

    /// Opens the export view (the way to save).
    fn open_export(&mut self) {
        if !self.pages.is_empty() {
            self.view = View::Export;
        }
    }

    fn can_save(&self) -> bool {
        if self.pages.is_empty() || self.export.saving {
            return false;
        }
        if matches!(self.export.goal(), Some(export::Goal::Target(_))) {
            let ids: Vec<_> = self.pages.iter().map(|p| (p.id, p.crop_rev)).collect();
            return self.export.plan_current(&ids);
        }
        true
    }

    /// Asks for a file name and saves with the export settings (background).
    fn save(&mut self) {
        if !self.can_save() {
            return;
        }
        let params = self.export.params();
        let name = self.document.as_ref().map_or_else(
            || chrono::Local::now().format("scan-%Y-%m-%d-%H%M.pdf").to_string(),
            |doc| format!("{}-reduced.pdf", doc.path.file_stem().unwrap_or_default().to_string_lossy()),
        );
        let mut dialog = rfd::FileDialog::new()
            .set_title("Save PDF as")
            .add_filter("PDF", &["pdf"])
            .set_file_name(&name);
        if let Some(dir) = &self.save_dir {
            dialog = dialog.set_directory(dir);
        }
        let Some(mut path) = dialog.save_file() else { return };
        if path.extension().is_none() {
            path.set_extension("pdf");
        }
        self.export.saving = true;
        let _ = self.planner.jobs.send(export::PlanJob::Save {
            pages: self.pages.iter().map(Page::src).collect(),
            rotations: self.pages.iter().map(|p| p.rotation).collect(),
            params: if self.export.original { None } else { params },
            path,
        });
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.confirm.is_some() || ctx.egui_wants_keyboard_input() {
            return;
        }
        let n = self.pages.len();
        let pressed = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        if pressed(Modifiers::COMMAND, Key::S) {
            match self.view {
                View::Scan => self.open_export(),
                View::Export => self.save(),
            }
        }
        if self.document.is_some() {
            if pressed(Modifiers::NONE, Key::Escape) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            if let Some(i) = self.selected {
                if pressed(Modifiers::NONE, Key::ArrowUp) {
                    self.selected = Some(i.saturating_sub(1));
                } else if pressed(Modifiers::NONE, Key::ArrowDown) {
                    self.selected = Some((i + 1).min(n - 1));
                }
            }
            return;
        }
        if self.view == View::Export && pressed(Modifiers::NONE, Key::Escape) {
            self.view = View::Scan;
        }
        if self.view == View::Scan && self.selected.is_some() {
            if pressed(Modifiers::NONE, Key::C) {
                self.crop_edit = !self.crop_edit;
            }
            if self.crop_edit && pressed(Modifiers::NONE, Key::Escape) {
                self.crop_edit = false;
            }
            if self.crop_edit {
                let step = [
                    (Modifiers::NONE, Key::OpenBracket, -0.1),
                    (Modifiers::NONE, Key::CloseBracket, 0.1),
                    (Modifiers::SHIFT, Key::OpenBracket, -1.0),
                    (Modifiers::SHIFT, Key::CloseBracket, 1.0),
                ]
                .into_iter()
                .filter(|&(m, k, _)| pressed(m, k))
                .map(|(_, _, d)| d)
                .sum::<f32>();
                if step != 0.0
                    && let Some(p) = self.selected.and_then(|i| self.pages.get_mut(i))
                    && let Some(mut c) = p.crop
                {
                    c.angle = (c.angle + step).clamp(-20.0, 20.0);
                    p.set_crop(Some(c));
                    self.dirty = true;
                }
            }
        }
        if pressed(Modifiers::NONE, Key::Space) {
            let _ = self.cmds.send(Cmd::ScanNow);
        }
        if pressed(Modifiers::NONE, Key::Delete) || pressed(Modifiers::NONE, Key::Backspace) {
            self.delete_selected();
        }
        if pressed(Modifiers::SHIFT, Key::R) {
            self.rotate(270);
        }
        if pressed(Modifiers::NONE, Key::R) {
            self.rotate(90);
        }
        if let Some(i) = self.selected {
            if pressed(Modifiers::ALT, Key::ArrowUp) && i > 0 {
                self.move_page(i, i - 1);
            } else if pressed(Modifiers::ALT, Key::ArrowDown) && i + 1 < n {
                self.move_page(i, i + 1);
            } else if pressed(Modifiers::NONE, Key::ArrowUp) {
                self.selected = Some(i.saturating_sub(1));
            } else if pressed(Modifiers::NONE, Key::ArrowDown) {
                self.selected = Some((i + 1).min(n.saturating_sub(1)));
            }
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            status_lamp(ui, &self.status);
            ui.separator();

            if ui
                .toggle_value(&mut self.auto, "AUTO")
                .on_hover_text("Scan automatically when a sheet is inserted")
                .changed()
            {
                let _ = self.cmds.send(Cmd::Auto(self.auto));
            }
            let can_scan = matches!(self.status, Status::Ready { .. });
            if ui
                .add_enabled(can_scan, egui::Button::new("SCAN NOW"))
                .on_hover_text("Scan the sheet in the feeder (Space)")
                .clicked()
            {
                let _ = self.cmds.send(Cmd::ScanNow);
            }
            ui.separator();

            let mut changed = false;
            egui::ComboBox::from_id_salt("dpi")
                .selected_text(format!("{} dpi", self.dpi))
                .width(90.0)
                .show_ui(ui, |ui| {
                    for (dpi, note) in [(100, ""), (150, ""), (200, ""), (300, ""), (400, "  fixed area"), (600, "  fixed area")] {
                        let enabled = !(self.long_paper && dpi > 300);
                        let r = ui.add_enabled(
                            enabled,
                            egui::Button::selectable(self.dpi == dpi, format!("{dpi} dpi{note}")),
                        );
                        if r.clicked() {
                            self.dpi = dpi;
                            changed = true;
                        }
                    }
                })
                .response
                .on_hover_text(
                    "100-300: auto size + hardware deskew. 400/600: fixed area (full feeder width, \
                     14 in), no auto crop/deskew: crop and straighten in the app (C).",
                );
            if ui
                .checkbox(&mut self.long_paper, "long paper")
                .on_hover_text("Documents longer than 14 in (receipts), up to 1.83 m. Max 300 dpi, no deskew.")
                .changed()
            {
                if self.long_paper && self.dpi > 300 {
                    self.dpi = 300;
                }
                changed = true;
            }
            ui.menu_button("adjust", |ui| {
                ui.set_min_width(220.0);
                changed |= ui.add(egui::Slider::new(&mut self.brightness, 0..=100).text("brightness")).changed();
                changed |= ui.add(egui::Slider::new(&mut self.contrast, 0..=100).text("contrast")).changed();
                if ui.button("reset").clicked() {
                    self.brightness = 50;
                    self.contrast = 50;
                    changed = true;
                }
            });
            if changed {
                self.push_settings();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save = egui::Button::new(
                    egui::RichText::new(format!("SAVE PDF ({})", self.pages.len())).color(Color32::BLACK).strong(),
                )
                .fill(theme::ACCENT);
                if ui.add_enabled(!self.pages.is_empty(), save).on_hover_text("Export / save as PDF (Ctrl+S)").clicked() {
                    self.open_export();
                }
                if ui.add_enabled(!self.pages.is_empty(), egui::Button::new("clear")).clicked() {
                    if self.dirty {
                        self.confirm = Some(Confirm::Clear);
                    } else {
                        self.clear_pages();
                    }
                }
            });
        });
    }

    fn page_strip(&mut self, ui: &mut egui::Ui) {
        const THUMB_W: f32 = 150.0;
        let mut clicked = None;
        let mut drop: Option<(usize, usize)> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(6.0);
            let mut rects = Vec::with_capacity(self.pages.len());
            for (i, page) in self.pages.iter().enumerate() {
                let h = (THUMB_W / page.aspect()).min(THUMB_W * 2.0);
                let (rect, resp) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), h + 22.0), Sense::click_and_drag());
                rects.push(rect);
                let selected = self.selected == Some(i);
                let img_rect = Rect::from_center_size(
                    Pos2::new(rect.center().x, rect.top() + h / 2.0),
                    Vec2::new(h * page.aspect(), h),
                );
                paint_crop(ui.painter(), &page.texture, img_rect, &page.view_crop(), page.img_size(), page.rotation);
                let stroke = if selected {
                    Stroke::new(2.0, theme::ACCENT)
                } else if resp.hovered() {
                    Stroke::new(1.0, theme::FG_DIM)
                } else {
                    Stroke::new(1.0, theme::LINE)
                };
                ui.painter().rect_stroke(img_rect.expand(2.0), 0.0, stroke, egui::StrokeKind::Outside);
                ui.painter().text(
                    Pos2::new(rect.center().x, rect.bottom() - 9.0),
                    egui::Align2::CENTER_CENTER,
                    format!("{:02}", i + 1),
                    egui::FontId::monospace(12.0),
                    if selected { theme::ACCENT } else { theme::FG_DIM },
                );
                if resp.clicked() || resp.drag_started() {
                    clicked = Some(i);
                }
                if self.document.is_none() && resp.drag_started() {
                    self.drag = Some((i, i));
                }
                if resp.drag_stopped() {
                    drop = self.drag.take();
                }
            }
            // While dragging: find the target slot under the pointer.
            if let (Some((from, _)), Some(pointer)) = (self.drag, ui.ctx().pointer_interact_pos()) {
                let target = rects
                    .iter()
                    .position(|r| pointer.y < r.center().y)
                    .unwrap_or(rects.len());
                // Slot index -> resulting position after removal of `from`.
                let to = if target > from { target - 1 } else { target };
                self.drag = Some((from, to.min(self.pages.len().saturating_sub(1))));
                let y = rects.get(target).map_or_else(|| rects.last().map_or(0.0, |r| r.bottom()), |r| r.top() - 2.0);
                let x = ui.max_rect().x_range();
                ui.painter().hline(x, y, Stroke::new(3.0, theme::ACCENT));
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
            if self.pages.is_empty() {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| ui.label(egui::RichText::new("no pages").color(theme::FG_DIM)));
            }
        });
        if let Some(i) = clicked {
            self.selected = Some(i);
        }
        if let Some((from, to)) = drop {
            self.move_page(from, to);
        }
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        let Some(i) = self.selected.filter(|&i| i < self.pages.len()) else {
            self.empty_hint(ui);
            return;
        };
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("PAGE {}/{}", i + 1, self.pages.len())).color(theme::ACCENT).strong());
            let p = &self.pages[i];
            let mm = |px: u32| px as f32 / p.dpi as f32 * 25.4;
            ui.label(
                egui::RichText::new(format!(
                    "{}×{} px · {:.0}×{:.0} mm · {} dpi · {} KiB",
                    p.width,
                    p.height,
                    mm(p.width),
                    mm(p.height),
                    p.dpi,
                    p.jpeg.len() / 1024
                ))
                .color(theme::FG_DIM)
                .monospace(),
            );
            if p.dpi > 300 && p.crop.is_none() && !self.crop_edit {
                ui.label(egui::RichText::new("full feeder width: crop with C").color(theme::ACCENT));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("delete").on_hover_text("Del").clicked() {
                    self.delete_selected();
                }
                if ui.add_enabled(i + 1 < self.pages.len(), egui::Button::new("down")).on_hover_text("Move down (Alt+Down)").clicked() {
                    self.move_page(i, i + 1);
                }
                if ui.add_enabled(i > 0, egui::Button::new("up")).on_hover_text("Move up (Alt+Up)").clicked() {
                    self.move_page(i, i - 1);
                }
                let label = if self.crop_edit { egui::RichText::new("crop").color(theme::ACCENT) } else { "crop".into() };
                if ui.add(egui::Button::selectable(self.crop_edit, label)).on_hover_text("Crop and straighten (C)").clicked() {
                    self.crop_edit = !self.crop_edit;
                }
                if ui.button("rot cw").on_hover_text("Rotate clockwise (R)").clicked() {
                    self.rotate(90);
                }
                if ui.button("rot ccw").on_hover_text("Rotate counter-clockwise (Shift+R)").clicked() {
                    self.rotate(270);
                }
            });
        });
        if self.crop_edit {
            self.crop_bar(ui, i);
        }
        ui.add_space(4.0);
        let Some(page) = self.selected.and_then(|i| self.pages.get(i)) else { return };
        let editing = self.crop_edit;
        if self.scan_zoom_page != Some((page.id, page.rotation, editing)) {
            self.scan_zoom_page = Some((page.id, page.rotation, editing));
            self.scan_zoom.fit();
        }
        let view = ui.available_rect_before_wrap();
        let resp = ui.allocate_rect(view, Sense::click_and_drag());
        let aspect = if editing { page.full_aspect() } else { page.aspect() };
        let rect = self.scan_zoom.update(ui, view.shrink(8.0), &resp, aspect, !editing);
        let texture = match &self.fullres {
            Some((id, tex)) if *id == page.id => tex.clone(),
            _ => page.texture.clone(),
        };
        let painter = ui.painter_at(view);
        let ppp = ui.ctx().pixels_per_point();
        if editing {
            let shown_w = page.shown(Vec2::new(page.width as f32, page.height as f32)).x;
            self.crop_editor(ui, &painter, &resp, rect, &texture);
            if self.scan_zoom.zoom != 1.0 {
                zoom_badge(&painter, view, Zoom::scale(rect, shown_w, ppp));
            }
        } else {
            paint_crop(&painter, &texture, rect, &page.view_crop(), page.img_size(), page.rotation);
            painter.rect_stroke(rect, 0.0, Stroke::new(1.0, theme::LINE), egui::StrokeKind::Outside);
            if self.scan_zoom.zoom != 1.0 {
                zoom_badge(&painter, view, Zoom::scale(rect, page.shown_width() as f32, ppp));
            }
        }
    }

    /// Mask choice, orientation, angle for the selected page.
    fn crop_bar(&mut self, ui: &mut egui::Ui, i: usize) {
        let page = &mut self.pages[i];
        let mut crop = page.crop;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("CROP").color(theme::ACCENT).monospace().strong());
            let current = crop.map(|c| c.mask);
            if ui.add(egui::Button::selectable(current.is_none(), "none")).on_hover_text("Whole scan").clicked() {
                crop = None;
            }
            for mask in Mask::ALL {
                let tip = match mask.size_mm() {
                    Some((w, h)) => format!("{w}×{h} mm: fixed size, drag to place"),
                    None => "Any rectangle: drag inside to move, corners to resize".to_owned(),
                };
                if ui.add(egui::Button::selectable(current == Some(mask), mask.label())).on_hover_text(tip).clicked() {
                    crop = Some(with_mask(crop, mask, page.width, page.height, page.dpi));
                }
            }
            ui.separator();
            if let Some(c) = crop.as_mut() {
                if c.mask != Mask::Free && ui.button("turn").on_hover_text("Portrait / landscape").clicked() {
                    c.landscape = !c.landscape;
                    c.apply_mask(page.dpi);
                }
                ui.label("angle");
                ui.add(egui::DragValue::new(&mut c.angle).range(-20.0..=20.0).speed(0.02).fixed_decimals(2).suffix("°"))
                    .on_hover_text("Straighten: [ and ] (Shift: 1°)");
                ui.add(egui::Slider::new(&mut c.angle, -5.0..=5.0).show_value(false));
                if ui.small_button("0°").clicked() {
                    c.angle = 0.0;
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("done").on_hover_text("C / Esc").clicked() {
                    self.crop_edit = false;
                }
                if let Some(c) = crop {
                    let mm = |px: f32| px / page.dpi as f32 * 25.4;
                    ui.label(
                        egui::RichText::new(format!("{:.0}×{:.0} mm", mm(c.size.x), mm(c.size.y)))
                            .monospace()
                            .color(theme::FG_DIM),
                    );
                }
            });
        });
        if crop != page.crop {
            page.set_crop(crop);
            self.dirty = true;
        }
    }

    /// The whole scan, dimmed outside the crop; drag inside the crop moves
    /// it, its corners resize it (free mask), elsewhere pans.
    fn crop_editor(&mut self, ui: &egui::Ui, painter: &egui::Painter, resp: &egui::Response, rect: Rect, texture: &egui::TextureHandle) {
        let Some(i) = self.selected.filter(|&i| i < self.pages.len()) else { return };
        let page = &self.pages[i];
        let xf = PageXf::new(rect, page.img_size(), page.rotation);
        paint_page(painter, texture, rect, page.rotation);
        let Some(mut crop) = page.crop else {
            painter.rect_stroke(rect, 0.0, Stroke::new(1.0, theme::LINE), egui::StrokeKind::Outside);
            // No crop yet: plain pan.
            if resp.dragged() {
                self.scan_zoom.pan += resp.drag_delta();
            }
            return;
        };
        // Dim everything, then repaint the crop at full brightness.
        painter.rect_filled(rect, 0.0, Color32::from_black_alpha(150));
        let (w, h) = page.img_size();
        let corners = crop.corners();
        let screen = corners.map(|p| xf.to_screen(p));
        paint_quad(painter, texture, screen, corners.map(|p| Pos2::new(p.x / w, p.y / h)), Color32::WHITE);
        painter.add(egui::Shape::closed_line(screen.to_vec(), Stroke::new(1.5, theme::ACCENT)));
        let free = crop.mask == Mask::Free;
        if free {
            for c in screen {
                painter.rect_filled(Rect::from_center_size(c, Vec2::splat(9.0)), 0.0, theme::ACCENT);
            }
        }

        if resp.drag_started() {
            let origin = ui.input(|i| i.pointer.press_origin()).or(resp.interact_pointer_pos());
            self.crop_drag = origin.map(|o| {
                if let Some(k) = screen.iter().position(|c| free && c.distance(o) < 12.0) {
                    return CropDrag::Corner(k);
                }
                let l = crop.to_local(xf.to_image(o));
                if l.x.abs() <= crop.size.x / 2.0 && l.y.abs() <= crop.size.y / 2.0 {
                    CropDrag::Move
                } else {
                    CropDrag::Pan
                }
            });
        }
        if let (Some(mode), Some(pos)) = (self.crop_drag, resp.interact_pointer_pos()) {
            if resp.dragged() {
                match mode {
                    CropDrag::Pan => self.scan_zoom.pan += resp.drag_delta(),
                    CropDrag::Move => {
                        crop.center += xf.to_image(pos) - xf.to_image(pos - resp.drag_delta());
                    }
                    CropDrag::Corner(k) => {
                        let signs = [Vec2::new(-1.0, -1.0), Vec2::new(1.0, -1.0), Vec2::new(1.0, 1.0), Vec2::new(-1.0, 1.0)];
                        let opposite = -signs[k] * crop.size / 2.0;
                        let l = crop.to_local(xf.to_image(pos));
                        let min = page.dpi as f32 * 0.4; // 10 mm
                        let size = (l - opposite).abs().max(Vec2::splat(min));
                        let new_corner = opposite + signs[k] * size;
                        crop.center = crop.to_image((opposite + new_corner) / 2.0);
                        crop.size = size;
                    }
                }
            }
            let cursor = match mode {
                CropDrag::Move => egui::CursorIcon::Grabbing,
                CropDrag::Corner(_) => egui::CursorIcon::Crosshair,
                CropDrag::Pan => egui::CursorIcon::AllScroll,
            };
            ui.ctx().set_cursor_icon(cursor);
        } else if let Some(hover) = resp.hover_pos() {
            let l = crop.to_local(xf.to_image(hover));
            if free && screen.iter().any(|c| c.distance(hover) < 12.0) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
            } else if l.x.abs() <= crop.size.x / 2.0 && l.y.abs() <= crop.size.y / 2.0 {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
            }
        }
        if resp.drag_stopped() {
            self.crop_drag = None;
        }
        if Some(crop) != self.pages[i].crop {
            self.pages[i].set_crop(Some(crop));
            self.dirty = true;
        }
    }

    fn empty_hint(&self, ui: &mut egui::Ui) {
        ui.centered_and_justified(|ui| {
            let text = match &self.status {
                Status::Absent => "Scanner not found.\nSwitch it on (it turns itself off when idle) or plug it in.",
                Status::NoPermission => "No permission to open the scanner.\nSee the udev rule in the README.",
                Status::Busy => "The scanner is in use by another program.",
                Status::Failed(_) => "The scanner reported an error (see the status line).",
                _ if self.auto => "Insert a sheet, face down, against the LEFT guide.\nIt is scanned automatically.",
                _ => "Insert a sheet against the left guide, then press SCAN NOW (Space).",
            };
            ui.label(egui::RichText::new(text).size(16.0).color(theme::FG_DIM));
        });
    }

    fn status_line(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some((msg, warn)) = &self.notice {
                let color = if *warn { theme::WARN } else { theme::FG };
                ui.label(egui::RichText::new(msg).color(color));
                if ui.small_button("×").clicked() {
                    self.notice = None;
                }
            } else if let Status::Failed(err) = &self.status {
                ui.label(egui::RichText::new(err).color(theme::WARN));
            } else {
                ui.label(
                    egui::RichText::new(match self.view {
                        View::Scan if self.crop_edit => "drag inside the frame to move · corners resize (free) · [ ] straighten (Shift: 1°) · wheel zoom · C / Esc done",
                        View::Scan => "Space scan · R / Shift+R rotate · C crop · Del delete · Alt+Up/Down move · drag to reorder · wheel zoom · Ctrl+S export",
                        View::Export if self.document.is_some() => "drag divider to compare · wheel zoom · drag pan · Ctrl+S save copy · Esc close",
                        View::Export => "drag the orange divider to compare · wheel zoom · drag pan · double-click fit · Ctrl+S save · Esc back",
                    })
                        .color(theme::FG_DIM),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.dirty {
                    ui.label(egui::RichText::new("unsaved").color(theme::ACCENT));
                }
            });
        });
    }

    fn export_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if self.document.is_some() {
                ui.label(egui::RichText::new("REDUCE IMAGE SIZE").color(theme::ACCENT).strong().monospace());
                ui.label(format!("{} images", self.pages.len()));
            } else {
                if ui.button("< back").on_hover_text("Back to scanning (Esc)").clicked() {
                    self.view = View::Scan;
                }
                ui.separator();
                ui.label(egui::RichText::new("EXPORT").color(theme::ACCENT).strong().monospace());
                ui.label(egui::RichText::new(format!("{} pages", self.pages.len())).color(theme::FG_DIM));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.export.saving { "SAVING…".to_owned() } else { "SAVE PDF…".to_owned() };
                let save = egui::Button::new(egui::RichText::new(label).color(Color32::BLACK).strong()).fill(theme::ACCENT);
                if ui.add_enabled(self.can_save(), save).on_hover_text("Ctrl+S").clicked() {
                    self.save();
                }
            });
        });
    }

    fn export_settings(&mut self, ui: &mut egui::Ui) {
        let ids: Vec<(u64, u64)> = self.pages.iter().map(|p| (p.id, p.crop_rev)).collect();
        let any_crop = self.pages.iter().any(|p| p.crop.is_some());
        let original_total: u64 =
            self.pages.iter().map(|p| p.jpeg.len() as u64).sum::<u64>() + export::pdf_overhead(self.pages.len());
        let original_total = self.document.as_ref().map_or(original_total, |doc| doc.data.len() as u64);
        let ex = &mut self.export;
        let heading = |ui: &mut egui::Ui, t: &str| {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(t).color(theme::ACCENT).monospace().strong());
        };

        heading(ui, "QUALITY");
        if self.document.is_none() {
            ui.checkbox(&mut ex.original, "original quality")
            .on_hover_text("Embed the scanner's JPEGs byte for byte: no re-encoding, no loss.");
        } else {
            ui.label("Applies to all listed images. Save to a new file.");
        }
        if ex.original && any_crop {
            ui.label(
                egui::RichText::new(
                    "Crops are applied by clipping in the PDF: the whole scan stays in the file \
                     (also what is cropped away), and the size does not shrink.",
                )
                .small()
                .color(theme::WARN),
            );
        }
        ui.add_enabled_ui(!ex.original, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.radio_value(&mut ex.use_target, false, "resolution + quality");
            });
            ui.radio_value(&mut ex.use_target, true, "target size");
            ui.add_space(6.0);
            if ex.use_target {
                ui.horizontal(|ui| {
                    ui.label("total ≤");
                    ui.add(egui::DragValue::new(&mut ex.target_mb).range(0.05..=200.0).speed(0.02).fixed_decimals(2).suffix(" MB"));
                });
                ui.label(
                    egui::RichText::new("Highest resolution at which quality ≥ 50 fits, then the best quality.")
                        .small()
                        .color(theme::FG_DIM),
                );
            } else {
                ui.horizontal(|ui| {
                    ui.label("resolution");
                    egui::ComboBox::from_id_salt("export-dpi")
                        .selected_text(format!("{} dpi", ex.dpi))
                        .show_ui(ui, |ui| {
                            for dpi in export::DPIS {
                                ui.selectable_value(&mut ex.dpi, dpi, format!("{dpi} dpi"));
                            }
                        });
                });
                ui.horizontal(|ui| {
                    ui.label("quality");
                    ui.add(egui::Slider::new(&mut ex.quality, 20..=95));
                });
            }
        });

        heading(ui, if self.document.is_some() { "PDF SIZE · ESTIMATE" } else { "SIZE" });
        let mono = |t: String| egui::RichText::new(t).monospace();
        let current = ex.plan_current(&ids);
        egui::Grid::new("sizes").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
            ui.label("original");
            ui.label(mono(human_bytes(original_total)));
            ui.end_row();
            ui.label("export");
            if ex.original {
                ui.label(mono(human_bytes(original_total)));
            } else if let Some(plan) = ex.plan.as_ref() {
                let color = if !current {
                    theme::FG_DIM
                } else if !plan.fits {
                    theme::WARN
                } else {
                    theme::FG
                };
                ui.label(mono(human_bytes(plan.total)).color(color).strong());
            } else {
                ui.label(mono("…".into()).color(theme::FG_DIM));
            }
            ui.end_row();
            if !ex.original
                && let Some(plan) = ex.plan.as_ref()
            {
                ui.label("ratio");
                ui.label(mono(format!("{:.0} %", plan.total as f64 / original_total.max(1) as f64 * 100.0)));
                ui.end_row();
                if ex.use_target {
                    ui.label("chosen");
                    ui.label(mono(format!("{} dpi · q {}", plan.params.dpi, plan.params.quality)));
                    ui.end_row();
                }
            }
        });
        if let Some((done, total)) = ex.progress {
            let what = if ex.use_target { "searching" } else { "encoding" };
            ui.add(egui::ProgressBar::new(done as f32 / total.max(1) as f32).text(format!("{what} {done}/{total}")));
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        }
        if let Some(plan) = ex.plan.as_ref().filter(|p| current && !p.fits && ex.use_target) {
            ui.label(
                egui::RichText::new(format!(
                    "Target not reachable: smallest is {} at {} dpi, q {}.",
                    human_bytes(plan.total),
                    plan.params.dpi,
                    plan.params.quality
                ))
                .color(theme::WARN),
            );
        }
        if let Some(err) = &ex.plan_error {
            ui.label(egui::RichText::new(err).color(theme::WARN));
        }

        heading(ui, if self.document.is_some() { "THIS IMAGE" } else { "THIS PAGE" });
        if let Some(i) = self.selected.filter(|&i| i < self.pages.len()) {
            let p = &self.pages[i];
            let ex = &self.export;
            egui::Grid::new("page-sizes").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                ui.label("original");
                ui.label(mono(format!("{} · {} dpi", human_bytes(self.document.as_ref().map_or(p.jpeg.len() as u64, |doc| doc.sizes[i])), p.dpi)));
                ui.end_row();
                if let Some(params) = ex.params().filter(|_| !ex.original) {
                    ui.label("export");
                    let size = ex
                        .plan
                        .as_ref()
                        .filter(|pl| pl.params == params && current)
                        .and_then(|pl| pl.sizes.get(i).copied())
                        .or_else(|| {
                            ex.preview
                                .as_ref()
                                .filter(|(id, rev, pp, _, _)| *id == p.id && *rev == p.crop_rev && *pp == params)
                                .map(|(_, _, _, _, b)| *b as u64)
                        });
                    ui.label(mono(format!(
                        "{} · {} dpi q{}",
                        size.map_or("…".into(), human_bytes),
                        params.dpi,
                        params.quality
                    )));
                    ui.end_row();
                }
            });
        }
    }

    /// Before/after comparison: original left of the divider, the
    /// re-encoded export right of it, sharing one zoom and pan.
    fn compare(&mut self, ui: &mut egui::Ui) {
        let Some(i) = self.selected.filter(|&i| i < self.pages.len()) else {
            self.selected = (!self.pages.is_empty()).then_some(0);
            return;
        };
        let ppp = ui.ctx().pixels_per_point();
        let full = ui.available_rect_before_wrap();
        let tool_h = 26.0;
        let view = Rect::from_min_max(Pos2::new(full.left(), full.top() + tool_h), full.max);
        let page = &self.pages[i];
        let aspect = page.aspect();
        let shown_w = page.shown_width() as f32;

        // Toolbar.
        let mut tool = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_min_size(full.min, Vec2::new(full.width(), tool_h))));
        tool.horizontal(|ui| {
            ui.label(egui::RichText::new(format!("{} {}/{}", if self.document.is_some() { "IMAGE" } else { "PAGE" }, i + 1, self.pages.len())).color(theme::ACCENT).strong());
            if ui.button("fit").on_hover_text("Double-click the page").clicked() {
                self.export.zoom.fit();
            }
            if ui.button("1:1").on_hover_text("One source pixel per screen pixel").clicked() {
                self.export.zoom.one_to_one(view.shrink(8.0), aspect, shown_w, ppp);
            }
            if ui.button("2:1").clicked() {
                self.export.zoom.one_to_one(view.shrink(8.0), aspect, shown_w, ppp);
                self.export.zoom.zoom *= 2.0;
            }
        });

        let resp = ui.allocate_rect(view, Sense::click_and_drag());
        let x = view.left() + self.export.split * view.width();
        let split_on = !self.export.original;
        if split_on {
            let handle = Rect::from_x_y_ranges(x - 6.0..=x + 6.0, view.y_range());
            let h = ui.interact(handle, ui.scope_id().with("divider"), Sense::drag());
            if h.hovered() || h.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            if h.dragged()
                && let Some(p) = h.interact_pointer_pos()
            {
                self.export.split = ((p.x - view.left()) / view.width()).clamp(0.0, 1.0);
            }
        }
        let rect = self.export.zoom.update(ui, view.shrink(8.0), &resp, aspect, true);
        let x = view.left() + self.export.split * view.width();
        let page = &self.pages[i];
        let painter = ui.painter_at(view);
        let original = match &self.fullres {
            Some((id, tex)) if *id == page.id => tex,
            _ => &page.texture,
        };
        let params = self.export.params();
        // The encoded preview for this page; an older one (other params) is
        // shown dimmed by the label until the new one arrives.
        let encoded = self.export.preview.as_ref().filter(|(id, ..)| *id == page.id);
        let fresh = encoded.is_some_and(|(_, rev, p, ..)| *rev == page.crop_rev && Some(*p) == params);
        let crop = page.view_crop();

        if split_on {
            let left = Rect::from_x_y_ranges(view.left()..=x, view.y_range());
            let right = Rect::from_x_y_ranges(x..=view.right(), view.y_range());
            paint_crop(&painter.with_clip_rect(left), original, rect, &crop, page.img_size(), page.rotation);
            // The export is already cropped; an outdated one (other crop) is not shown.
            match encoded.filter(|(_, rev, ..)| *rev == page.crop_rev) {
                Some((_, _, _, t, _)) => paint_page(&painter.with_clip_rect(right), t, rect, page.rotation),
                None => paint_crop(&painter.with_clip_rect(right), original, rect, &crop, page.img_size(), page.rotation),
            }
        } else {
            paint_crop(&painter, original, rect, &crop, page.img_size(), page.rotation);
        }
        painter.rect_stroke(rect, 0.0, Stroke::new(1.0, theme::LINE), egui::StrokeKind::Outside);

        let tag = |pos: Pos2, align: egui::Align2, text: String, color: Color32| {
            let galley = painter.layout_no_wrap(text, egui::FontId::monospace(12.0), color);
            let r = align.anchor_size(pos, galley.size()).expand2(Vec2::new(6.0, 3.0));
            painter.rect_filled(r, 0.0, theme::BAR.gamma_multiply(0.9));
            painter.galley(r.min + Vec2::new(6.0, 3.0), galley, color);
        };
        let top = view.top() + 8.0;
        let orig_text = format!("ORIGINAL · {} dpi · {}", page.dpi, human_bytes(page.jpeg.len() as u64));
        if split_on {
            painter.vline(x, view.y_range(), Stroke::new(2.0, theme::ACCENT));
            let grip = Rect::from_center_size(Pos2::new(x, view.center().y), Vec2::new(10.0, 36.0));
            painter.rect_filled(grip, 0.0, theme::ACCENT);
            tag(Pos2::new(x - 8.0, top), egui::Align2::RIGHT_TOP, orig_text, theme::FG);
            let enc_text = match (encoded, params) {
                (Some((_, _, p, _, b)), _) if fresh => format!("EXPORT · {} dpi q{} · {}", p.dpi, p.quality, human_bytes(*b as u64)),
                (_, Some(p)) => format!("EXPORT · {} dpi q{} · rendering…", p.dpi, p.quality),
                (_, None) => "EXPORT · searching…".to_owned(),
            };
            tag(Pos2::new(x + 8.0, top), egui::Align2::LEFT_TOP, enc_text, if fresh { theme::ACCENT } else { theme::FG_DIM });
            if !fresh {
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
            }
        } else {
            tag(Pos2::new(view.left() + 8.0, top), egui::Align2::LEFT_TOP, orig_text + " · embedded unchanged", theme::FG);
        }
        zoom_badge(&painter, view, Zoom::scale(rect, shown_w, ppp));
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(kind) = self.confirm else { return };
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.set_width(340.0);
            let what = match kind {
                Confirm::Clear => "Discard all pages?",
                Confirm::Quit => "Quit without saving?",
            };
            ui.label(egui::RichText::new(what).strong().size(16.0));
            ui.label(format!("{} unsaved pages will be lost.", self.pages.len()));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("export first").clicked() {
                    answer = Some(1);
                }
                if ui.button(egui::RichText::new("discard").color(theme::WARN)).clicked() {
                    answer = Some(2);
                }
                if ui.button("cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    answer = Some(0);
                }
            });
        });
        match answer {
            Some(1) => {
                self.confirm = None;
                self.open_export();
            }
            Some(2) => {
                self.confirm = None;
                self.clear_pages();
                if kind == Confirm::Quit {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Some(_) => self.confirm = None,
            None => {}
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_events(&ctx);
        self.shortcuts(&ctx);

        if self.document.is_some() && self.export.saving && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if ctx.input(|i| i.viewport().close_requested()) && self.dirty && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Confirm::Quit);
        }

        if self.view == View::Export && self.pages.is_empty() {
            self.view = View::Scan;
        }
        if self.view == View::Export {
            self.update_plan(&ctx);
        }
        self.request_preview();

        egui::Panel::top("top").frame(theme::bar_frame()).show(ui, |ui| match self.view {
            View::Scan => self.top_bar(ui),
            View::Export => self.export_bar(ui),
        });
        egui::Panel::bottom("status")
            .frame(theme::bar_frame())
            .show(ui, |ui| self.status_line(ui));
        egui::Panel::left("pages")
            .resizable(true)
            .default_size(190.0)
            .frame(theme::strip_frame())
            .show(ui, |ui| self.page_strip(ui));
        if self.view == View::Export {
            egui::Panel::right("export-settings")
                .resizable(false)
                .exact_size(280.0)
                .frame(theme::strip_frame().inner_margin(egui::Margin::same(12)))
                .show(ui, |ui| self.export_settings(ui));
            egui::CentralPanel::default_margins().show(ui, |ui| self.compare(ui));
        } else {
            egui::CentralPanel::default_margins().show(ui, |ui| self.preview(ui));
        }

        self.confirm_dialog(&ctx);
        if matches!(self.status, Status::Scanning) {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

/// The crop after choosing `mask`. Keeps the position (and angle) of an
/// existing crop; a new fixed mask starts at the top of the scan
/// (the leading edge), centred; a new free crop covers the scan.
fn with_mask(old: Option<Crop>, mask: Mask, width: u32, height: u32, dpi: u32) -> Crop {
    let full = Crop::full(width, height);
    let mut c = old.unwrap_or(full);
    c.mask = mask;
    if mask == Mask::Free {
        return c;
    }
    c.apply_mask(dpi);
    if old.is_none() {
        // Leading edge of the paper is at the top of the scan.
        c.center = Pos2::new(width as f32 / 2.0, c.size.y / 2.0);
    }
    c
}

/// Paints a textured quad.
fn paint_quad(painter: &egui::Painter, texture: &egui::TextureHandle, pos: [Pos2; 4], uv: [Pos2; 4], tint: Color32) {
    let mut mesh = egui::Mesh::with_texture(texture.id());
    for (pos, uv) in pos.into_iter().zip(uv) {
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color: tint });
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paints the `crop` of a scan (`img` = scan size in pixels, the texture
/// may be smaller) into `rect`, rotated clockwise by `rotation` degrees.
fn paint_crop(
    painter: &egui::Painter,
    texture: &egui::TextureHandle,
    rect: Rect,
    crop: &Crop,
    (w, h): (f32, f32),
    rotation: u16,
) {
    let corners = [rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom()];
    let cc = crop.corners().map(|p| Pos2::new(p.x / w, p.y / h));
    let q = usize::from(rotation / 90 % 4);
    let uv = std::array::from_fn(|k| cc[(k + 4 - q) % 4]);
    paint_quad(painter, texture, corners, uv, Color32::WHITE);
}

/// Paints a whole texture into `rect`, rotated clockwise by `rotation` degrees.
fn paint_page(painter: &egui::Painter, texture: &egui::TextureHandle, rect: Rect, rotation: u16) {
    paint_crop(painter, texture, rect, &Crop::full(1, 1), (1.0, 1.0), rotation);
}

fn status_lamp(ui: &mut egui::Ui, status: &Status) {
    let t = ui.input(|i| i.time);
    let blink = (t * 4.0).sin() > 0.0;
    let (color, text) = match status {
        Status::Absent => (theme::FG_DIM, "SCANNER OFF".to_owned()),
        Status::NoPermission => (theme::WARN, "NO PERMISSION".to_owned()),
        Status::Busy => (theme::WARN, "BUSY (OTHER PROGRAM)".to_owned()),
        Status::Ready { paper: false } => (theme::OK, "READY".to_owned()),
        Status::Ready { paper: true } => (theme::ACCENT, "SHEET IN FEEDER".to_owned()),
        Status::Scanning => (if blink { theme::ACCENT } else { theme::LINE }, "SCANNING".to_owned()),
        Status::Failed(_) => (theme::WARN, "ERROR".to_owned()),
    };
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, color);
    ui.label(egui::RichText::new(text).monospace().strong().color(color));
}

/// `$XDG_STATE_HOME/ds640-scan/unsaved` (default `~/.local/state/...`).
fn journal_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("ds640-scan/unsaved"))
}

fn dirs_documents() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let docs = home.join("Documents");
    Some(if docs.is_dir() { docs } else { home })
}

/// Nearest-neighbour when zoomed in (shows real pixels and JPEG artifacts),
/// mipmapped linear when zoomed out.
fn sharp_texture() -> egui::TextureOptions {
    egui::TextureOptions {
        magnification: egui::TextureFilter::Nearest,
        minification: egui::TextureFilter::Linear,
        mipmap_mode: Some(egui::TextureFilter::Linear),
        ..egui::TextureOptions::LINEAR
    }
}

/// Zoom level in the bottom-right corner: screen pixels per scan pixel.
fn zoom_badge(painter: &egui::Painter, view: Rect, scale: f32) {
    let text = if scale >= 1.0 { format!("{scale:.1}:1") } else { format!("1:{:.1}", 1.0 / scale) };
    let galley = painter.layout_no_wrap(text, egui::FontId::monospace(12.0), theme::FG_DIM);
    let r = egui::Align2::RIGHT_BOTTOM
        .anchor_size(view.right_bottom() - Vec2::splat(8.0), galley.size())
        .expand2(Vec2::new(6.0, 3.0));
    painter.rect_filled(r, 0.0, theme::BAR.gamma_multiply(0.9));
    painter.galley(r.min + Vec2::new(6.0, 3.0), galley, theme::FG_DIM);
}

fn human_bytes(b: u64) -> String {
    match b {
        b if b >= 1_000_000 => format!("{:.2} MB", b as f64 / 1e6),
        b if b >= 1_000 => format!("{:.0} KB", b as f64 / 1e3),
        b => format!("{b} B"),
    }
}
