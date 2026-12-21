//! Scanner thread: owns the USB device, polls the paper sensor, scans, and
//! reports to the UI over channels. Survives the scanner being switched off
//! or unplugged (it reopens it when it comes back).

use brother_ds640::{Error, ScanSettings, Scanner};
use eframe::egui;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the paper sensor is polled.
const POLL: Duration = Duration::from_millis(400);
/// How long the sensor must see paper before an automatic scan starts
/// (a hand-fed sheet trips it while still being pushed in).
const SETTLE: Duration = Duration::from_millis(900);
/// Retry interval while no scanner can be opened.
const REOPEN: Duration = Duration::from_secs(1);
/// Longest side of the preview image sent to the UI.
const PREVIEW_MAX: u32 = 1400;

pub enum Cmd {
    Settings(ScanSettings),
    /// Scan automatically when a sheet is inserted.
    Auto(bool),
    /// Scan whatever is in the feeder now.
    ScanNow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Not on the bus: unplugged or switched off (it powers off when idle).
    Absent,
    NoPermission,
    Busy,
    Ready { paper: bool },
    Scanning,
    Failed(String),
}

pub struct ScannedPage {
    pub jpeg: Arc<[u8]>,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub preview: egui::ColorImage,
    /// Set by the UI once the page is in the unsaved-pages journal.
    pub journal: Option<std::path::PathBuf>,
}

pub enum Event {
    Status(Status),
    Page(ScannedPage),
    /// A non-fatal problem worth telling the user (e.g. paper not fed).
    Notice(String),
}

pub fn spawn(ctx: egui::Context, settings: ScanSettings, auto: bool) -> (Sender<Cmd>, Receiver<Event>) {
    let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
    let (ev_tx, ev_rx) = crossbeam_channel::unbounded();
    std::thread::Builder::new()
        .name("scanner".into())
        .spawn(move || Worker::new(ctx, ev_tx, settings, auto).run(cmd_rx))
        .expect("spawning the scanner thread");
    (cmd_tx, ev_rx)
}

struct Worker {
    ctx: egui::Context,
    events: Sender<Event>,
    settings: ScanSettings,
    auto: bool,
    scan_now: bool,
    status: Option<Status>,
    /// When the sensor started seeing the current sheet.
    paper_since: Option<Instant>,
    /// After a scan attempt, wait for the feeder to be empty before scanning
    /// automatically again (an unfed sheet must not be retried in a loop).
    need_release: bool,
}

impl Worker {
    fn new(ctx: egui::Context, events: Sender<Event>, settings: ScanSettings, auto: bool) -> Self {
        Self {
            ctx,
            events,
            settings,
            auto,
            scan_now: false,
            status: None,
            paper_since: None,
            need_release: false,
        }
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
        self.ctx.request_repaint();
    }

    fn set_status(&mut self, status: Status) {
        if self.status.as_ref() != Some(&status) {
            self.status = Some(status.clone());
            self.send(Event::Status(status));
        }
    }

    /// Applies one command. Returns false when the UI is gone.
    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Settings(s) => self.settings = s,
            Cmd::Auto(on) => {
                self.auto = on;
                // A sheet already sitting in the slot counts as freshly inserted.
                self.need_release = false;
            }
            Cmd::ScanNow => self.scan_now = true,
        }
    }

    /// Waits up to `timeout` for commands. Returns false if the UI hung up.
    fn wait(&mut self, cmds: &Receiver<Cmd>, timeout: Duration) -> bool {
        match cmds.recv_timeout(timeout) {
            Ok(cmd) => self.handle(cmd),
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
        while let Ok(cmd) = cmds.try_recv() {
            self.handle(cmd);
        }
        true
    }

    fn run(mut self, cmds: Receiver<Cmd>) {
        let mut scanner: Option<Scanner> = None;
        loop {
            let Some(dev) = scanner.as_ref() else {
                match Scanner::open_first() {
                    Ok(s) => {
                        log::info!("scanner opened");
                        scanner = Some(s);
                        self.paper_since = None;
                        continue;
                    }
                    Err(err) => {
                        self.scan_now = false;
                        self.set_status(status_of(&err));
                        if !self.wait(&cmds, REOPEN) {
                            return;
                        }
                        continue;
                    }
                }
            };

            match dev.is_paper_loaded() {
                Ok(paper) => {
                    self.set_status(Status::Ready { paper });
                    if !paper {
                        self.paper_since = None;
                        self.need_release = false;
                    } else if self.paper_since.is_none() {
                        self.paper_since = Some(Instant::now());
                    }
                    let settled = self.paper_since.is_some_and(|t| t.elapsed() >= SETTLE);
                    let auto = self.auto && settled && !self.need_release;
                    if self.scan_now || auto {
                        self.scan_now = false;
                        if self.scan(dev).is_err_and(|e| e.is_disconnect()) {
                            scanner = None;
                        }
                        self.need_release = true;
                        self.paper_since = None;
                        continue;
                    }
                }
                Err(err) => {
                    log::warn!("paper sensor: {err}");
                    if err.is_disconnect() {
                        scanner = None;
                    } else {
                        self.set_status(Status::Failed(err.to_string()));
                    }
                }
            }
            if !self.wait(&cmds, POLL) {
                return;
            }
        }
    }

    fn scan(&mut self, dev: &Scanner) -> Result<(), Error> {
        self.set_status(Status::Scanning);
        let settings = self.settings;
        let pages = match dev.scan(&settings) {
            Ok(pages) => pages,
            Err(err) => {
                log::warn!("scan: {err}");
                let msg = match &err {
                    // A misfeed can also end the stream after a 2-byte status.
                    Error::NoFeed(_) | Error::StreamStalled { bytes: 0..=2, .. } => {
                        "The paper was not fed. Push it in further, against the left guide.".into()
                    }
                    e => format!("Scan failed: {e}"),
                };
                self.send(Event::Notice(msg));
                return Err(err);
            }
        };
        for mut page in pages {
            if let Err(err) = page.repair() {
                self.send(Event::Notice(format!("Could not decode a scanned page: {err}")));
                continue;
            }
            match prepare(page.into_jpeg(), settings.resolution_dpi) {
                Ok(p) => self.send(Event::Page(p)),
                Err(err) => self.send(Event::Notice(format!("Could not decode a scanned page: {err}"))),
            }
        }
        Ok(())
    }
}

pub fn prepare(jpeg: Vec<u8>, dpi: u32) -> Result<ScannedPage, image::ImageError> {
    let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)?;
    let (width, height) = (img.width(), img.height());
    let thumb = img.thumbnail(PREVIEW_MAX, PREVIEW_MAX).into_rgb8();
    let preview = egui::ColorImage::from_rgb(
        [thumb.width() as usize, thumb.height() as usize],
        thumb.as_raw(),
    );
    Ok(ScannedPage { jpeg: jpeg.into(), width, height, dpi, preview, journal: None })
}

fn status_of(err: &Error) -> Status {
    match err {
        Error::NotFound => Status::Absent,
        Error::Access => Status::NoPermission,
        Error::Busy => Status::Busy,
        e if e.is_disconnect() => Status::Absent,
        e => Status::Failed(e.to_string()),
    }
}
