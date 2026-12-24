//! Desktop UI: pick a recording from the share, run the analysis, browse the
//! ranked candidates and choose/tune the final thumbnail.

use crate::analysis::{self, Analysis, Progress, Settings};
use crate::enhance::EnhanceParams;
use crate::series::{self, SeriesConfig, SeriesStore};
use crate::youtube::{self, Channel, Links, Upload};
use crate::video::{self, VideoEntry, fmt_size, fmt_ts};
use egui::{Color32, ColorImage, RichText, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

const ACCENT: Color32 = Color32::from_rgb(255, 170, 40);

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub source_dir: PathBuf,
    pub output_dir: PathBuf,
    pub share_url: String,
    pub settings: Settings,
    pub enhance: EnhanceParams,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            source_dir: crate::default_source_dir(),
            output_dir: crate::default_output_dir(),
            share_url: "smb://gabriel-desktop.local/Shared".into(),
            settings: Settings::default(),
            enhance: EnhanceParams::default(),
        }
    }
}

enum Msg {
    Videos(Result<Vec<VideoEntry>, String>),
    Progress(Progress),
    AnalysisDone(PathBuf, Result<Analysis, String>),
    Rendered(PathBuf, Result<Rendered, String>),
    Texture(String, ColorImage),
    ThumbTexture(PathBuf, ColorImage),
    YtConnected(Result<(), YtError>),
    YtSynced(Result<(Channel, Vec<Upload>), YtError>),
    YtApplied(PathBuf, Result<String, YtError>),
    YtBatchDone,
}

struct YtError {
    not_connected: bool,
    msg: String,
}

impl From<anyhow::Error> for YtError {
    fn from(e: anyhow::Error) -> Self {
        Self { not_connected: youtube::is_not_connected(&e), msg: e.to_string() }
    }
}

/// Everything needed to push one recording's metadata to YouTube.
struct YtJob {
    recording: PathBuf,
    video_id: String,
    title: String,
    description: String,
    thumbnail: Option<PathBuf>,
}

struct Rendered {
    analysis: Analysis,
    image: ColorImage,
    /// Fitted source frame, cached so the next slider change skips disk + resize
    fitted: (PathBuf, Arc<image::RgbImage>),
}

fn to_color_image(img: &image::RgbImage) -> ColorImage {
    ColorImage::from_rgb([img.width() as usize, img.height() as usize], img.as_raw())
}

/// Recordings that share a name apart from the trailing part number.
struct Group {
    key: String,
    episodes: Vec<(Option<u32>, VideoEntry)>,
}

/// Full-window image preview opened by double-clicking a frame.
struct Viewer {
    title: String,
    /// Texture key of the full-resolution image (loaded on demand)
    full: Option<String>,
    /// Shown while `full` loads
    fallback: Option<String>,
    /// Show the rendered thumbnail texture instead of a file
    thumbnail: bool,
}

struct Job {
    video: PathBuf,
    cancel: Arc<AtomicBool>,
    stage: String,
    done: usize,
    total: usize,
    started: Instant,
}

enum Action {
    Select(PathBuf),
    SelectSeries(String),
    AskClearFrames(Vec<PathBuf>),
    ClearFrames(Vec<PathBuf>),
    CancelClearFrames,
    SaveSeries,
    Copy(String, &'static str),
    YtConnect,
    YtDisconnect,
    YtSync,
    YtApply(Vec<PathBuf>),
    YtLink(String, Option<String>),
    OpenUrl(String),
    OpenViewer(Viewer),
    Analyze,
    Cancel,
    PickCandidate(usize),
    /// Single click on a card; remembers the previous pick so a double-click
    /// (open the viewer) can undo it
    ClickCandidate(usize),
    UndoClickPick,
    UseTimestamp,
    Rerender,
    Refresh,
    Mount,
    ChooseSource,
    ChooseOutput,
    Reveal(PathBuf),
}

pub struct App {
    cfg: Config,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,

    videos: Vec<VideoEntry>,
    videos_error: Option<String>,
    listing: bool,
    analyzed: HashSet<PathBuf>,
    /// Analyzed recordings whose file is gone from the raw folder (deleted after
    /// publishing). Shown read-only from what was saved in the output folder.
    archived: Vec<VideoEntry>,
    /// Bytes of candidate frames per archived recording
    frames_bytes: HashMap<PathBuf, u64>,
    /// Recordings waiting for the user to confirm deleting their frames
    confirm_clear: Option<Vec<PathBuf>>,

    selected: Option<PathBuf>,
    analysis: Option<Analysis>,
    job: Option<Job>,

    textures: HashMap<String, TextureHandle>,
    requested: HashSet<String>,
    thumb: Option<TextureHandle>,
    rendering: bool,
    render_pending: bool,
    fitted: Option<(PathBuf, Arc<image::RgbImage>)>,

    manual_ts: String,
    status: String,

    series: SeriesStore,
    selected_series: Option<String>,
    preview_part: Option<u32>,

    yt_connected: bool,
    yt_channel: Option<Channel>,
    yt_uploads: Vec<Upload>,
    yt_busy: Option<String>,
    yt_links: Links,
    yt_results: HashMap<PathBuf, Result<String, String>>,

    viewer: Option<Viewer>,
    click_pick_undo: Option<usize>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut cfg: Config = cc.storage.and_then(|s| eframe::get_value(s, eframe::APP_KEY)).unwrap_or_default();
        // Saved configs carry the old built-in defaults; move them to the new ones
        if cfg.enhance == EnhanceParams::LEGACY_DEFAULT {
            cfg.enhance = EnhanceParams::default();
        }
        let (tx, rx) = channel();
        let series = SeriesStore::load(&cfg.output_dir);
        let yt_links = Links::load(&cfg.output_dir);
        let mut app = Self {
            cfg,
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            videos: Vec::new(),
            videos_error: None,
            listing: false,
            analyzed: HashSet::new(),
            archived: Vec::new(),
            frames_bytes: HashMap::new(),
            confirm_clear: None,
            selected: None,
            analysis: None,
            job: None,
            textures: HashMap::new(),
            requested: HashSet::new(),
            thumb: None,
            rendering: false,
            render_pending: false,
            fitted: None,
            manual_ts: String::new(),
            status: String::new(),
            series,
            selected_series: None,
            preview_part: None,
            // Known after the first sync, which reads the token file off the UI thread
            yt_connected: false,
            yt_channel: None,
            yt_uploads: Vec::new(),
            yt_busy: None,
            yt_links,
            yt_results: HashMap::new(),
            viewer: None,
            click_pick_undo: None,
        };
        if youtube::client_secret_path().exists() {
            app.yt_sync();
        }
        app.refresh_videos();
        // `--select <path>` opens with a recording selected (handy for scripting/screenshots)
        let args: Vec<String> = std::env::args().collect();
        if let Some(i) = args.iter().position(|a| a == "--select") {
            if let Some(p) = args.get(i + 1) {
                app.select(PathBuf::from(p));
            }
        }
        app
    }

    fn out_dir(&self, video: &Path) -> PathBuf {
        analysis::out_dir(&self.cfg.output_dir, video)
    }

    /// Runs `f` on a background thread and wakes the UI when it posts a message.
    fn spawn(&self, f: impl FnOnce(&Sender<Msg>) + Send + 'static) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            f(&tx);
            ctx.request_repaint();
        });
    }

    fn refresh_videos(&mut self) {
        self.listing = true;
        let dir = self.cfg.source_dir.clone();
        // Listing a network share can block for a while, so never on the UI thread
        self.spawn(move |tx| {
            let _ = tx.send(Msg::Videos(video::list_videos(&dir).map_err(|e| e.to_string())));
        });
    }

    fn update_analyzed(&mut self) {
        self.analyzed = self
            .videos
            .iter()
            .filter(|v| Analysis::exists(&self.out_dir(&v.path)))
            .map(|v| v.path.clone())
            .collect();
    }

    /// Finds analyses whose recording came from the current raw folder but is no
    /// longer in it. Only runs after a successful listing, so an unmounted share
    /// never makes everything look archived.
    fn scan_archived(&mut self) {
        self.archived.clear();
        self.frames_bytes.clear();
        let Ok(entries) = std::fs::read_dir(&self.cfg.output_dir) else { return };
        for e in entries.flatten() {
            let dir = e.path();
            let Ok(a) = Analysis::load(&dir) else { continue };
            let Some(name) = a.video.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
            if a.video.parent() != Some(self.cfg.source_dir.as_path()) || self.videos.iter().any(|v| v.name == name) {
                continue;
            }
            let modified = std::fs::metadata(dir.join(analysis::THUMBNAIL_FILE))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            self.frames_bytes.insert(a.video.clone(), analysis::frames_bytes(&dir));
            self.archived.push(VideoEntry { path: a.video.clone(), name, size: 0, modified });
        }
        self.archived.sort_by(|a, b| b.modified.cmp(&a.modified));
    }

    fn is_archived(&self, video: &Path) -> bool {
        self.archived.iter().any(|v| v.path == video)
    }

    fn clear_frames(&mut self, recs: &[PathBuf]) {
        let mut freed = 0;
        let mut failed = Vec::new();
        for r in recs {
            let dir = self.out_dir(r);
            match analysis::clear_frames(&dir) {
                Ok(()) => {
                    freed += self.frames_bytes.insert(r.clone(), 0).unwrap_or(0);
                    let prefix = dir.to_string_lossy().into_owned();
                    self.textures.retain(|k, _| !k.starts_with(&prefix) || k.contains(analysis::THUMBNAIL_FILE));
                    self.requested.retain(|k| !k.starts_with(&prefix) || k.contains(analysis::THUMBNAIL_FILE));
                }
                Err(e) => failed.push(format!("{}: {e}", r.file_name().unwrap_or_default().to_string_lossy())),
            }
        }
        self.status = if failed.is_empty() {
            format!("Cleared frames of {} recording(s), freed {}", recs.len(), fmt_size(freed))
        } else {
            format!("Could not clear frames: {}", failed.join("; "))
        };
    }

    /// "Clear frames" button with an inline confirmation step.
    fn clear_frames_ui(&self, ui: &mut egui::Ui, recs: Vec<PathBuf>, actions: &mut Vec<Action>) {
        let bytes: u64 = recs.iter().filter_map(|r| self.frames_bytes.get(r)).sum();
        if bytes == 0 {
            ui.label(RichText::new("Candidate frames cleared; only the final thumbnail is kept.").small().weak());
            return;
        }
        if self.confirm_clear.as_ref() == Some(&recs) {
            ui.label(format!("Delete {} of candidate frames? The final thumbnail stays.", fmt_size(bytes)));
            ui.horizontal(|ui| {
                if ui.button(RichText::new("Delete").color(Color32::LIGHT_RED)).clicked() {
                    actions.push(Action::ClearFrames(recs.clone()));
                }
                if ui.button("Cancel").clicked() {
                    actions.push(Action::CancelClearFrames);
                }
            });
        } else if ui
            .button(format!("Clear frames ({})", fmt_size(bytes)))
            .on_hover_text("Delete the candidate frames and keep only the final thumbnail")
            .clicked()
        {
            actions.push(Action::AskClearFrames(recs));
        }
    }

    fn select(&mut self, path: PathBuf) {
        if self.selected.as_ref() == Some(&path) {
            return;
        }
        self.analysis = Analysis::load(&self.out_dir(&path)).ok();
        self.thumb = None;
        self.manual_ts.clear();
        if self.analysis.is_some() {
            self.load_thumb_texture(&path);
        }
        self.selected = Some(path);
    }

    fn load_thumb_texture(&self, video: &Path) {
        let file = self.out_dir(video).join(analysis::THUMBNAIL_FILE);
        let video = video.to_path_buf();
        self.spawn(move |tx| {
            if let Ok(img) = image::open(&file) {
                let img = img.to_rgb8();
                let ci = ColorImage::from_rgb([img.width() as usize, img.height() as usize], img.as_raw());
                let _ = tx.send(Msg::ThumbTexture(video, ci));
            }
        });
    }

    fn request_texture(&mut self, file: &Path) {
        self.request_texture_as(file, file.to_string_lossy().into_owned());
    }

    /// Loads `file` into the texture cache under `key` (use a key that changes
    /// when the file does, e.g. with its mtime, for files that get rewritten).
    fn request_texture_as(&mut self, file: &Path, key: String) {
        if self.textures.contains_key(&key) || !self.requested.insert(key.clone()) {
            return;
        }
        let file = file.to_path_buf();
        self.spawn(move |tx| {
            if let Ok(img) = image::open(&file) {
                let img = img.to_rgb8();
                let ci = ColorImage::from_rgb([img.width() as usize, img.height() as usize], img.as_raw());
                let _ = tx.send(Msg::Texture(key, ci));
            }
        });
    }

    fn start_analysis(&mut self) {
        let Some(video) = self.selected.clone() else { return };
        if self.job.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.job = Some(Job {
            video: video.clone(),
            cancel: cancel.clone(),
            stage: "Starting".into(),
            done: 0,
            total: 0,
            started: Instant::now(),
        });
        self.status.clear();
        let (out, settings, enhance) = (self.cfg.output_dir.clone(), self.cfg.settings.clone(), self.cfg.enhance);
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            let progress_tx = std::sync::Mutex::new(tx.clone());
            let on_progress = |p: Progress| {
                let _ = progress_tx.lock().unwrap().send(Msg::Progress(p));
                ctx.request_repaint();
            };
            let res = analysis::run(&video, &out, &settings, enhance, &cancel, &on_progress);
            let _ = tx.send(Msg::AnalysisDone(video, res.map_err(|e| e.to_string())));
        });
    }

    /// Re-renders the thumbnail for the current analysis state on a worker thread.
    /// If a render is already running, one more is queued with the latest state.
    fn rerender(&mut self) {
        let Some(a) = self.analysis.clone() else { return };
        if self.rendering {
            self.render_pending = true;
            return;
        }
        self.rendering = true;
        let dir = self.out_dir(&a.video);
        let cached = self.fitted.clone();
        self.spawn(move |tx| {
            let res = (|| {
                let frame = analysis::selected_frame_path(&dir, &a)?;
                let fitted = match cached {
                    Some((p, img)) if p == frame => img,
                    _ => Arc::new(analysis::load_fitted(&frame)?),
                };
                let img = analysis::render_fitted(&dir, &fitted, &a.enhance)?;
                a.save(&dir)?;
                Ok::<_, anyhow::Error>(Rendered { image: to_color_image(&img), analysis: a.clone(), fitted: (frame, fitted) })
            })();
            let _ = tx.send(Msg::Rendered(a.video.clone(), res.map_err(|e| e.to_string())));
        });
    }

    fn use_timestamp(&mut self) {
        let Some(t) = video::parse_ts(&self.manual_ts) else {
            self.status = format!("Invalid timestamp: {}", self.manual_ts);
            return;
        };
        let Some(mut a) = self.analysis.clone() else { return };
        if self.rendering {
            self.status = "Wait for the current render to finish".into();
            return;
        }
        self.rendering = true;
        self.status = format!("Grabbing frame at {}", fmt_ts(t));
        let dir = self.out_dir(&a.video);
        let hw = self.cfg.settings.hwaccel;
        self.spawn(move |tx| {
            let res = (|| {
                analysis::add_manual(&mut a, &dir, t, hw)?;
                let frame = analysis::selected_frame_path(&dir, &a)?;
                let fitted = Arc::new(analysis::load_fitted(&frame)?);
                let img = analysis::render_fitted(&dir, &fitted, &a.enhance)?;
                a.save(&dir)?;
                Ok::<_, anyhow::Error>(Rendered { image: to_color_image(&img), analysis: a.clone(), fitted: (frame, fitted) })
            })();
            let _ = tx.send(Msg::Rendered(a.video.clone(), res.map_err(|e| e.to_string())));
        });
    }

    fn mount_share(&mut self) {
        let url = self.cfg.share_url.clone();
        let dir = self.cfg.source_dir.clone();
        self.status = format!("Mounting {url}");
        self.listing = true;
        // Finder handles auth through the Keychain; poll until the folder shows up
        self.spawn(move |tx| {
            let _ = std::process::Command::new("open").arg(&url).status();
            for _ in 0..30 {
                if dir.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            let _ = tx.send(Msg::Videos(video::list_videos(&dir).map_err(|e| e.to_string())));
        });
    }

    fn yt_connect(&mut self) {
        if !youtube::client_secret_path().exists() {
            self.status = format!("OAuth client file not found at {}", youtube::client_secret_path().display());
            return;
        }
        self.yt_busy = Some("Waiting for the browser sign-in".into());
        self.spawn(|tx| {
            let _ = tx.send(Msg::YtConnected(youtube::connect().map_err(YtError::from)));
        });
    }

    fn yt_sync(&mut self) {
        self.yt_busy = Some("Loading channel uploads".into());
        self.spawn(|tx| {
            let res = (|| {
                let ch = youtube::channel()?;
                let uploads = youtube::recent_uploads(&ch, 200)?;
                Ok::<_, anyhow::Error>((ch, uploads))
            })();
            let _ = tx.send(Msg::YtSynced(res.map_err(YtError::from)));
        });
    }

    /// The upload linked to a recording: a manual link wins over the
    /// automatic match by original upload file name.
    fn yt_upload_for(&self, recording_name: &str) -> Option<&Upload> {
        if let Some(id) = self.yt_links.by_file.get(recording_name) {
            return self.yt_uploads.iter().find(|u| &u.id == id);
        }
        youtube::match_upload(&self.yt_uploads, recording_name)
    }

    /// Builds the push job for a recording, or explains why it cannot be pushed.
    fn yt_job_for(&self, recording: &Path) -> Result<YtJob, String> {
        let name = recording.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let upload = self.yt_upload_for(&name).ok_or("not linked to a YouTube video")?;
        let (key, part) = series::parse_name(&name);
        if !self.series.series.contains_key(&key) {
            return Err("set up the series title first".into());
        }
        let cfg = self.series.get_or_default(&key);
        let (title, description) = (cfg.title(part), cfg.description(part));
        let issues = series::validate(&title, &description);
        if !issues.is_empty() {
            return Err(issues.join("; "));
        }
        let thumb = self.out_dir(recording).join(analysis::THUMBNAIL_FILE);
        Ok(YtJob {
            recording: recording.to_path_buf(),
            video_id: upload.id.clone(),
            title,
            description,
            thumbnail: thumb.exists().then_some(thumb),
        })
    }

    fn yt_apply(&mut self, recordings: Vec<PathBuf>) {
        let mut jobs = Vec::new();
        for r in recordings {
            match self.yt_job_for(&r) {
                Ok(j) => jobs.push(j),
                Err(e) => {
                    self.yt_results.insert(r, Err(e));
                }
            }
        }
        if jobs.is_empty() {
            return;
        }
        self.yt_busy = Some(format!("Updating {} video(s) on YouTube", jobs.len()));
        let ctx = self.ctx.clone();
        self.spawn(move |tx| {
            for j in jobs {
                let res = (|| {
                    youtube::update_metadata(&j.video_id, &j.title, &j.description)?;
                    let mut done = "title + description updated".to_string();
                    if let Some(t) = &j.thumbnail {
                        youtube::set_thumbnail(&j.video_id, t)?;
                        done += " + thumbnail";
                    } else {
                        done += " (no thumbnail: analyze the recording first)";
                    }
                    Ok::<_, anyhow::Error>(done)
                })();
                let _ = tx.send(Msg::YtApplied(j.recording, res.map_err(YtError::from)));
                ctx.request_repaint();
            }
            let _ = tx.send(Msg::YtBatchDone);
        });
    }

    fn yt_error(&mut self, e: YtError) {
        if e.not_connected {
            let was_connected = self.yt_connected;
            self.yt_connected = false;
            self.yt_channel = None;
            if !was_connected {
                // Startup check without a stored sign-in: nothing to report
                return;
            }
        }
        self.status = format!("YouTube: {}", e.msg);
    }

    fn handle_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Videos(res) => {
                    self.listing = false;
                    match res {
                        Ok(v) => {
                            self.videos = v;
                            self.videos_error = None;
                            self.update_analyzed();
                            self.scan_archived();
                        }
                        Err(e) => {
                            self.videos.clear();
                            // An unreachable share is not the same as deleted files
                            self.archived.clear();
                            self.videos_error = Some(e);
                        }
                    }
                }
                Msg::Progress(p) => {
                    if let Some(job) = &mut self.job {
                        match p {
                            Progress::Stage(s) => job.stage = s,
                            Progress::Sampled { done, total } => {
                                job.stage = "Sampling frames".into();
                                job.done = done;
                                job.total = total;
                            }
                        }
                    }
                }
                Msg::AnalysisDone(video, res) => {
                    self.job = None;
                    match res {
                        Ok(a) => {
                            self.status = format!(
                                "Analyzed {} frames in {:.0}s",
                                a.sampled, a.elapsed_secs
                            );
                            self.analyzed.insert(video.clone());
                            // Previews are rewritten on every run; drop stale textures
                            self.textures.clear();
                            self.requested.clear();
                            if self.selected.as_ref() == Some(&video) {
                                self.analysis = Some(a);
                                self.load_thumb_texture(&video);
                            }
                        }
                        Err(e) => self.status = format!("Analysis failed: {e}"),
                    }
                }
                Msg::Rendered(video, res) => {
                    self.rendering = false;
                    match res {
                        Ok(r) => {
                            if self.selected.as_ref() == Some(&video) {
                                // The UI state is newer than the render (the user may have moved a
                                // slider or picked another frame meanwhile). Only adopt the render's
                                // state when it added a manual candidate.
                                let grew = self.analysis.as_ref().is_none_or(|cur| cur.candidates.len() < r.analysis.candidates.len());
                                if grew {
                                    self.analysis = Some(r.analysis);
                                }
                                self.thumb = Some(self.ctx.load_texture("thumb", r.image, TextureOptions::LINEAR));
                                self.fitted = Some(r.fitted);
                            }
                            if self.status.starts_with("Grabbing") {
                                self.status.clear();
                            }
                        }
                        Err(e) => self.status = format!("Render failed: {e}"),
                    }
                    if self.render_pending {
                        self.render_pending = false;
                        self.rerender();
                    }
                }
                Msg::Texture(key, img) => {
                    let tex = self.ctx.load_texture(&key, img, TextureOptions::LINEAR);
                    self.textures.insert(key, tex);
                }
                Msg::YtConnected(res) => {
                    self.yt_busy = None;
                    match res {
                        Ok(()) => {
                            self.yt_connected = true;
                            self.yt_sync();
                        }
                        Err(e) => self.yt_error(e),
                    }
                }
                Msg::YtSynced(res) => {
                    self.yt_busy = None;
                    match res {
                        Ok((ch, uploads)) => {
                            self.yt_connected = true;
                            self.status = format!("Loaded {} uploads from {}", uploads.len(), ch.title);
                            self.yt_channel = Some(ch);
                            self.yt_uploads = uploads;
                        }
                        Err(e) => self.yt_error(e),
                    }
                }
                Msg::YtApplied(rec, res) => match res {
                    Ok(msg) => {
                        self.yt_results.insert(rec, Ok(msg));
                    }
                    Err(e) => {
                        self.yt_results.insert(rec, Err(e.msg.clone()));
                        self.yt_error(e);
                    }
                },
                Msg::YtBatchDone => {
                    self.yt_busy = None;
                    // Refresh so "current title on YouTube" reflects the update
                    if self.yt_connected {
                        self.yt_sync();
                    }
                }
                Msg::ThumbTexture(video, img) => {
                    if self.selected.as_ref() == Some(&video) {
                        self.thumb = Some(self.ctx.load_texture("thumb", img, TextureOptions::LINEAR));
                    }
                }
            }
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Select(p) => {
                self.selected_series = None;
                self.select(p);
            }
            Action::AskClearFrames(recs) => self.confirm_clear = Some(recs),
            Action::CancelClearFrames => self.confirm_clear = None,
            Action::ClearFrames(recs) => {
                self.confirm_clear = None;
                self.clear_frames(&recs);
            }
            Action::SelectSeries(key) => {
                self.preview_part = None;
                self.selected_series = Some(key);
            }
            Action::SaveSeries => {
                if let Err(e) = self.series.save(&self.cfg.output_dir) {
                    self.status = format!("Could not save series: {e}");
                }
            }
            Action::YtConnect => self.yt_connect(),
            Action::YtDisconnect => {
                youtube::disconnect();
                self.yt_connected = false;
                self.yt_channel = None;
                self.yt_uploads.clear();
            }
            Action::YtSync => self.yt_sync(),
            Action::YtApply(recs) => self.yt_apply(recs),
            Action::YtLink(file, id) => {
                match id {
                    Some(id) => self.yt_links.by_file.insert(file, id),
                    None => self.yt_links.by_file.remove(&file),
                };
                if let Err(e) = self.yt_links.save(&self.cfg.output_dir) {
                    self.status = format!("Could not save links: {e}");
                }
            }
            Action::OpenViewer(v) => {
                if let Some(key) = &v.full {
                    self.request_texture(Path::new(key));
                }
                self.viewer = Some(v);
            }
            Action::OpenUrl(url) => {
                let _ = std::process::Command::new("open").arg(url).spawn();
            }
            Action::Copy(text, what) => {
                self.ctx.copy_text(text);
                self.status = format!("Copied {what} to the clipboard");
            }
            Action::Analyze => self.start_analysis(),
            Action::Cancel => {
                if let Some(job) = &mut self.job {
                    job.cancel.store(true, Ordering::Relaxed);
                    job.stage = "Cancelling".into();
                }
            }
            Action::ClickCandidate(i) => {
                self.click_pick_undo = self.analysis.as_ref().map(|a| a.selected);
                self.apply(Action::PickCandidate(i));
            }
            Action::UndoClickPick => {
                if let Some(prev) = self.click_pick_undo.take() {
                    self.apply(Action::PickCandidate(prev));
                }
            }
            Action::PickCandidate(i) => {
                if let Some(a) = &mut self.analysis {
                    if i < a.candidates.len() && a.selected != i {
                        a.selected = i;
                        self.rerender();
                    }
                }
            }
            Action::UseTimestamp => self.use_timestamp(),
            Action::Rerender => self.rerender(),
            Action::Refresh => self.refresh_videos(),
            Action::Mount => self.mount_share(),
            Action::ChooseSource => {
                if let Some(d) = rfd::FileDialog::new().set_directory(&self.cfg.source_dir).pick_folder() {
                    self.cfg.source_dir = d;
                    self.refresh_videos();
                }
            }
            Action::ChooseOutput => {
                if let Some(d) = rfd::FileDialog::new().set_directory(&self.cfg.output_dir).pick_folder() {
                    self.cfg.output_dir = d;
                    self.series = SeriesStore::load(&self.cfg.output_dir);
                    self.yt_links = Links::load(&self.cfg.output_dir);
                    self.scan_archived();
                    self.update_analyzed();
                    if let Some(sel) = self.selected.take() {
                        self.select(sel);
                    }
                }
            }
            Action::Reveal(p) => {
                let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
            }
        }
    }

    fn videos_panel(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.add_space(6.0);
        ui.heading("Recordings");
        ui.horizontal(|ui| {
            ui.label(RichText::new(self.cfg.source_dir.to_string_lossy()).small().weak());
        });
        ui.horizontal(|ui| {
            if ui.button("Change folder").clicked() {
                actions.push(Action::ChooseSource);
            }
            if ui.add_enabled(!self.listing, egui::Button::new("Refresh")).clicked() {
                actions.push(Action::Refresh);
            }
            if self.listing {
                ui.spinner();
            }
        });
        ui.separator();
        self.youtube_section(ui, actions);
        ui.separator();

        if let Some(err) = &self.videos_error {
            ui.colored_label(Color32::LIGHT_RED, "Folder not available");
            ui.label(RichText::new(err).small().weak());
            ui.add_space(4.0);
            if ui.add_enabled(!self.listing, egui::Button::new("Mount network share")).clicked() {
                actions.push(Action::Mount);
            }
            ui.label(RichText::new(&self.cfg.share_url).small().weak());
            return;
        }
        if self.videos.is_empty() && !self.listing {
            ui.label("No videos found in this folder.");
        }

        let (archived, active): (Vec<Group>, Vec<Group>) =
            self.groups().into_iter().partition(|g| g.episodes.iter().all(|(_, v)| self.is_archived(&v.path)));
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for g in &active {
                self.group_rows(ui, g, actions);
            }
            if !archived.is_empty() {
                ui.add_space(4.0);
                egui::CollapsingHeader::new(RichText::new(format!("Archived ({})", archived.len())).weak())
                    .id_salt("archived_groups")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.label(RichText::new("Recordings deleted from the raw folder").small().weak());
                        for g in &archived {
                            self.group_rows(ui, g, actions);
                        }
                    });
            }
        });
    }

    fn group_rows(&self, ui: &mut egui::Ui, g: &Group, actions: &mut Vec<Action>) {
        let cfg = self.series.series.get(&g.key);
        let is_sel = self.selected_series.as_ref() == Some(&g.key);
        let finished = cfg.is_some_and(|c| c.final_part.is_some());
        let header = format!(
            "{}  ({}{})",
            series::title_case(&g.key),
            g.episodes.len(),
            if finished { " · finished" } else { "" }
        );
        if ui.selectable_label(is_sel, RichText::new(header).strong()).clicked() {
            actions.push(Action::SelectSeries(g.key.clone()));
        }
        for (part, v) in &g.episodes {
            let selected = self.selected.as_ref() == Some(&v.path) && self.selected_series.is_none();
            let archived = self.is_archived(&v.path);
            let analyzing = self.job.as_ref().is_some_and(|j| j.video == v.path);
            let mark = if analyzing {
                "◌"
            } else if archived || self.analyzed.contains(&v.path) {
                "✔"
            } else {
                "  "
            };
            let label = match part {
                Some(n) => format!("    {mark} Part {n}  ·  {}", v.name),
                None => format!("    {mark} {}", v.name),
            };
            let text = if archived { RichText::new(label).weak() } else { RichText::new(label) };
            let hover = if archived { "Archived: deleted from the raw folder".to_string() } else { fmt_size(v.size) };
            if ui.selectable_label(selected, text).on_hover_text(hover).clicked() {
                actions.push(Action::Select(v.path.clone()));
            }
        }
        ui.add_space(6.0);
    }

    fn youtube_section(&self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("YouTube").strong());
            if let Some(busy) = &self.yt_busy {
                ui.spinner();
                ui.label(RichText::new(busy).small().weak());
            }
        });
        if !self.yt_connected {
            if ui.add_enabled(self.yt_busy.is_none(), egui::Button::new("Connect YouTube")).clicked() {
                actions.push(Action::YtConnect);
            }
            return;
        }
        ui.horizontal(|ui| {
            let name = self.yt_channel.as_ref().map_or("Connected".to_string(), |c| c.title.clone());
            ui.label(RichText::new(format!("▶ {name}")).color(Color32::LIGHT_RED));
            ui.label(RichText::new(format!("{} uploads", self.yt_uploads.len())).small().weak());
        });
        ui.horizontal(|ui| {
            if ui.add_enabled(self.yt_busy.is_none(), egui::Button::new("Sync")).clicked() {
                actions.push(Action::YtSync);
            }
            if ui.small_button("Disconnect").clicked() {
                actions.push(Action::YtDisconnect);
            }
        });
    }

    /// YouTube link status and push button for one recording.
    fn youtube_episode_block(&self, ui: &mut egui::Ui, video: &Path, title: &str, desc: &str, actions: &mut Vec<Action>) {
        if !self.yt_connected {
            ui.label(RichText::new("Connect YouTube (left panel) to update this video on your channel.").small().weak());
            return;
        }
        let name = video.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let manual = self.yt_links.by_file.contains_key(&name);
        match self.yt_upload_for(&name) {
            Some(u) => {
                let up_to_date = u.title == title && u.description.trim() == desc.trim();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("On YouTube:").weak());
                    ui.label(&u.title);
                    ui.label(RichText::new(format!("· {}{}", u.privacy, if manual { " · linked manually" } else { "" })).small().weak());
                    if ui.small_button("Open").clicked() {
                        actions.push(Action::OpenUrl(format!("https://studio.youtube.com/video/{}/edit", u.id)));
                    }
                    if manual && ui.small_button("Unlink").clicked() {
                        actions.push(Action::YtLink(name.clone(), None));
                    }
                });
                ui.horizontal(|ui| {
                    let job = self.yt_job_for(video);
                    let label = if up_to_date { "Re-send to YouTube" } else { "Update on YouTube" };
                    let btn = ui.add_enabled(job.is_ok() && self.yt_busy.is_none(), egui::Button::new(RichText::new(label).strong()));
                    let btn = match &job {
                        Err(e) => btn.on_disabled_hover_text(e),
                        Ok(j) => btn.on_hover_text(if j.thumbnail.is_some() {
                            "Sets title, description and thumbnail"
                        } else {
                            "Sets title and description (no thumbnail yet)"
                        }),
                    };
                    if btn.clicked() {
                        actions.push(Action::YtApply(vec![video.to_path_buf()]));
                    }
                    if up_to_date {
                        ui.label(RichText::new("title and description match").small().color(Color32::LIGHT_GREEN));
                    }
                    if let Some(r) = self.yt_results.get(video) {
                        match r {
                            Ok(m) => ui.label(RichText::new(format!("✔ {m}")).small().color(Color32::LIGHT_GREEN)),
                            Err(e) => ui.colored_label(Color32::LIGHT_RED, e),
                        };
                    }
                });
            }
            None => {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!(
                        "Not found among the last {} uploads (matched by original file name).",
                        self.yt_uploads.len()
                    )).small().weak());
                    egui::ComboBox::from_id_salt("yt_link").selected_text("Link to an upload…").width(260.0).show_ui(ui, |ui| {
                        for u in self.yt_uploads.iter().take(50) {
                            let label = format!(
                                "{} · {}{}",
                                u.title,
                                u.privacy,
                                u.file_name.as_deref().map_or(String::new(), |f| format!(" · {f}"))
                            );
                            if ui.selectable_label(false, label).clicked() {
                                actions.push(Action::YtLink(name.clone(), Some(u.id.clone())));
                            }
                        }
                    });
                });
            }
        }
    }

    /// Groups the listed recordings into series. Series keep the listing order
    /// (most recently modified first); parts are sorted by number.
    fn groups(&self) -> Vec<Group> {
        let mut groups: Vec<Group> = Vec::new();
        for v in self.videos.iter().chain(&self.archived) {
            let (key, part) = series::parse_name(&v.name);
            match groups.iter_mut().find(|g| g.key == key) {
                Some(g) => g.episodes.push((part, v.clone())),
                None => groups.push(Group { key, episodes: vec![(part, v.clone())] }),
            }
        }
        for g in &mut groups {
            g.episodes.sort_by_key(|(p, _)| p.unwrap_or(0));
        }
        groups
    }

    fn series_panel(&mut self, ui: &mut egui::Ui, key: &str, actions: &mut Vec<Action>) {
        let Some(group) = self.groups().into_iter().find(|g| g.key == key) else {
            ui.label("This series has no recordings in the current folder.");
            return;
        };
        if group.episodes.iter().all(|(_, v)| self.is_archived(&v.path)) {
            self.archived_series_panel(ui, key, &group, actions);
            return;
        }
        let parts: Vec<u32> = group.episodes.iter().filter_map(|(p, _)| *p).collect();
        let cfg = self.series.series.entry(key.to_string()).or_insert_with(|| SeriesConfig::new_for(key));
        let before = cfg.clone();

        ui.heading(format!("{}  ·  {} recordings", series::title_case(key), group.episodes.len()));
        ui.label(RichText::new("Every part uses the same title and description; only the part number changes.").weak());
        ui.add_space(8.0);

        egui::Grid::new("series_form").num_columns(2).spacing([16.0, 10.0]).show(ui, |ui| {
            ui.label("Title");
            ui.add(egui::TextEdit::singleline(&mut cfg.title_template)
                .hint_text("Game Name - Parte {n}")
                .desired_width(f32::INFINITY));
            ui.end_row();

            ui.label("Final part");
            ui.horizontal(|ui| {
                let text = cfg.final_part.map_or("Not finished yet".to_string(), |p| format!("Part {p}"));
                egui::ComboBox::from_id_salt("final_part").selected_text(text).show_ui(ui, |ui| {
                    ui.selectable_value(&mut cfg.final_part, None, "Not finished yet");
                    for p in &parts {
                        ui.selectable_value(&mut cfg.final_part, Some(*p), format!("Part {p}"));
                    }
                });
                ui.label("label");
                ui.add(egui::TextEdit::singleline(&mut cfg.final_label).desired_width(90.0));
            });
            ui.end_row();

            ui.label("Description");
            ui.add(egui::TextEdit::multiline(&mut cfg.description_template)
                .hint_text("Shared description. Use {n} for the part number.")
                .desired_rows(10)
                .desired_width(f32::INFINITY));
            ui.end_row();
        });
        ui.label(RichText::new(
            "Placeholders: {n} part number · {final} final label (empty on other parts; if the title has no {final}, \" - FINAL\" is appended on the final part) · {title} rendered title (description only)",
        ).small().weak());

        let cfg = cfg.clone();
        if cfg != before {
            actions.push(Action::SaveSeries);
        }

        ui.add_space(10.0);
        ui.separator();
        ui.label(RichText::new("Titles").strong());
        egui::Grid::new("series_preview").num_columns(4).striped(true).spacing([14.0, 6.0]).show(ui, |ui| {
            for (part, v) in &group.episodes {
                let title = cfg.title(*part);
                let desc = cfg.description(*part);
                let issues = series::validate(&title, &desc);
                ui.label(part.map_or("-".into(), |p| format!("Part {p}")));
                ui.label(RichText::new(&v.name).weak());
                let active = *part == self.preview_part.or(parts.first().copied());
                let t = ui.label(RichText::new(&title).strong());
                if active {
                    t.highlight();
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("{}/{}", title.chars().count(), series::TITLE_MAX)).small().weak());
                    if !issues.is_empty() {
                        ui.colored_label(Color32::LIGHT_RED, issues.join("; "));
                    }
                    if ui.selectable_label(active, "Preview").on_hover_text("Show this part as it will look on YouTube").clicked() {
                        self.preview_part = *part;
                    }
                });
                ui.end_row();
            }
        });

        let part = self.preview_part.or(parts.first().copied());
        let Some((_, video)) = group.episodes.iter().find(|(p, _)| *p == part).or(group.episodes.first()) else {
            return;
        };
        let title = cfg.title(part);
        let desc = cfg.description(part);
        let thumb = self.out_dir(&video.path).join(analysis::THUMBNAIL_FILE);
        // The thumbnail is rewritten on every pick, so key the cache by mtime
        let thumb_key = std::fs::metadata(&thumb)
            .and_then(|m| m.modified())
            .ok()
            .map(|t| format!("{}#{:?}", thumb.display(), t));
        if let Some(k) = &thumb_key {
            self.request_texture_as(&thumb, k.clone());
        }

        ui.add_space(12.0);
        ui.label(RichText::new(format!(
            "Preview{}  ·  {}",
            part.map_or(String::new(), |p| format!(" · Part {p}")),
            video.name
        )).strong());
        egui::Frame::group(ui.style()).inner_margin(12.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                let size = Vec2::new(320.0, 180.0);
                match thumb_key.as_ref().and_then(|k| self.textures.get(k)) {
                    Some(tex) => {
                        ui.add(egui::Image::new((tex.id(), size)).corner_radius(6));
                    }
                    None => {
                        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                        ui.painter().rect_filled(rect, 6, Color32::from_gray(30));
                        let msg = if thumb_key.is_some() { "Loading…" } else { "No thumbnail yet\n(analyze this recording)" };
                        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(13.0), Color32::GRAY);
                    }
                }
                ui.vertical(|ui| {
                    ui.label(RichText::new(&title).strong().size(17.0));
                    ui.add_space(6.0);
                    ui.label(if desc.is_empty() { RichText::new("(no description)").weak() } else { RichText::new(&desc) });
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!(
                        "title {}/{} · description {}/{} chars",
                        title.chars().count(),
                        series::TITLE_MAX,
                        desc.chars().count(),
                        series::DESCRIPTION_MAX
                    )).small().weak());
                });
            });
        });

        if self.yt_connected {
            ui.add_space(8.0);
            let recs: Vec<PathBuf> = group.episodes.iter().map(|(_, v)| v.path.clone()).collect();
            let ready = recs.iter().filter(|r| self.yt_job_for(r).is_ok()).count();
            ui.horizontal(|ui| {
                let btn = ui.add_enabled(
                    ready > 0 && self.yt_busy.is_none(),
                    egui::Button::new(RichText::new(format!("Update {ready} linked part(s) on YouTube")).strong()),
                );
                if btn.clicked() {
                    actions.push(Action::YtApply(recs.clone()));
                }
                ui.label(RichText::new(format!("{} of {} parts are linked to a video", ready, recs.len())).small().weak());
            });
            for r in &recs {
                if let Some(res) = self.yt_results.get(r) {
                    let name = r.file_name().unwrap_or_default().to_string_lossy();
                    match res {
                        Ok(m) => ui.label(RichText::new(format!("✔ {name}: {m}")).small().color(Color32::LIGHT_GREEN)),
                        Err(e) => ui.colored_label(Color32::LIGHT_RED, format!("{name}: {e}")),
                    };
                }
            }
        }
    }

    /// Read-only summary of a series whose recordings were all deleted.
    fn archived_series_panel(&self, ui: &mut egui::Ui, key: &str, group: &Group, actions: &mut Vec<Action>) {
        let cfg = self.series.get_or_default(key);
        ui.heading(format!("{}  ·  {} recordings · archived", series::title_case(key), group.episodes.len()));
        ui.label(RichText::new("The recordings were deleted from the raw folder. Saved thumbnails and titles are kept read-only.").weak());
        ui.add_space(8.0);
        egui::Grid::new("archived_series").num_columns(3).striped(true).spacing([14.0, 6.0]).show(ui, |ui| {
            for (part, v) in &group.episodes {
                ui.label(part.map_or("-".into(), |p| format!("Part {p}")));
                ui.label(RichText::new(cfg.title(*part)).strong());
                let bytes = self.frames_bytes.get(&v.path).copied().unwrap_or(0);
                ui.label(RichText::new(if bytes > 0 { format!("frames {}", fmt_size(bytes)) } else { "frames cleared".into() }).small().weak());
                ui.end_row();
            }
        });
        ui.add_space(10.0);
        let recs: Vec<PathBuf> = group.episodes.iter().map(|(_, v)| v.path.clone()).collect();
        self.clear_frames_ui(ui, recs, actions);
    }

    /// Title/description of the selected recording, rendered from its series.
    fn episode_metadata(&self, video: &Path) -> Option<(String, Option<u32>, String, String)> {
        let name = video.file_name()?.to_string_lossy();
        let (key, part) = series::parse_name(&name);
        let cfg = self.series.get_or_default(&key);
        Some((key, part, cfg.title(part), cfg.description(part)))
    }

    fn thumbnail_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.add_space(6.0);
        ui.heading("Thumbnail");
        let Some(a) = &mut self.analysis else {
            ui.label(RichText::new("Run an analysis to get a thumbnail.").weak());
            return;
        };

        let w = ui.available_width();
        let size = Vec2::new(w, w * 9.0 / 16.0);
        if let Some(tex) = &self.thumb {
            let r = ui.add(egui::Image::new((tex.id(), size)).corner_radius(4).sense(Sense::click()))
                .on_hover_text("Double-click to view large");
            if r.double_clicked() {
                actions.push(Action::OpenViewer(Viewer {
                    title: "Thumbnail (1280x720, as uploaded)".into(),
                    full: None,
                    fallback: None,
                    thumbnail: true,
                }));
            }
        } else {
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            ui.painter().rect_filled(rect, 4, Color32::from_gray(30));
        }
        ui.horizontal(|ui| {
            if let Some(c) = a.candidates.get(a.selected) {
                let src = if c.manual { "manual" } else if a.selected == 0 { "auto (#1)" } else { "picked" };
                ui.label(format!("{} · {}", fmt_ts(c.t), src));
            }
            if self.rendering {
                ui.spinner();
            }
        });

        if let Some(video) = self.selected.clone().filter(|v| self.is_archived(v)) {
            ui.add_space(8.0);
            ui.label(RichText::new("Archived: the recording was deleted from the raw folder, so this episode is read-only.").small().weak());
            ui.add_space(6.0);
            self.clear_frames_ui(ui, vec![video.clone()], actions);
            ui.add_space(8.0);
            if ui.button("Reveal thumbnail in Finder").clicked() {
                actions.push(Action::Reveal(self.out_dir(&video).join(analysis::THUMBNAIL_FILE)));
            }
            return;
        }
        let Some(a) = &mut self.analysis else { return };

        ui.add_space(8.0);
        ui.label(RichText::new("Sanitize").strong());
        // Re-render live on every change; rerender() coalesces bursts into at
        // most one render in flight plus one queued with the latest values.
        let mut changed = false;
        let mut slider = |ui: &mut egui::Ui, v: &mut f32, range: std::ops::RangeInclusive<f32>, label: &str| {
            changed |= ui.add(egui::Slider::new(v, range).text(label)).changed();
        };
        slider(ui, &mut a.enhance.saturation, 0.5..=2.0, "Saturation");
        slider(ui, &mut a.enhance.contrast, 0.5..=2.0, "Contrast");
        slider(ui, &mut a.enhance.sharpen, 0.0..=250.0, "Sharpen %");
        slider(ui, &mut a.enhance.autocontrast_cutoff, 0.0..=5.0, "Auto-levels clip %");
        ui.horizontal(|ui| {
            if ui.button("Reset").clicked() {
                a.enhance = EnhanceParams::default();
                actions.push(Action::Rerender);
            }
            if ui.button("Save as default").on_hover_text("Use these values for new analyses").clicked() {
                self.cfg.enhance = a.enhance;
            }
        });
        if changed {
            actions.push(Action::Rerender);
        }

        ui.add_space(8.0);
        ui.label(RichText::new("Use a specific moment").strong());
        ui.horizontal(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.manual_ts).hint_text("HH:MM:SS").desired_width(90.0));
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.add_enabled(!self.rendering, egui::Button::new("Grab frame")).clicked() || enter {
                actions.push(Action::UseTimestamp);
            }
        });

        ui.add_space(8.0);
        let thumb_path = analysis::out_dir(&self.cfg.output_dir, &a.video).join(analysis::THUMBNAIL_FILE);
        if ui.button("Reveal thumbnail in Finder").clicked() {
            actions.push(Action::Reveal(thumb_path));
        }
    }

    fn main_panel(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        if let Some(key) = self.selected_series.clone() {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.series_panel(ui, &key, actions));
            return;
        }
        let Some(video) = self.selected.clone() else {
            ui.centered_and_justified(|ui| ui.label(RichText::new("Pick a recording on the left").weak()));
            return;
        };
        let name = video.file_name().unwrap_or_default().to_string_lossy().into_owned();
        ui.horizontal(|ui| {
            ui.heading(&name);
            if let Some(a) = &self.analysis {
                ui.label(RichText::new(format!(
                    "{} · {}x{} · {} frames sampled",
                    fmt_ts(a.duration), a.width, a.height, a.sampled
                )).weak());
            }
        });

        let archived = self.is_archived(&video);
        let running_here = self.job.as_ref().is_some_and(|j| j.video == video);
        let busy_elsewhere = self.job.is_some() && !running_here;
        if archived {
            ui.label(RichText::new("Archived · the recording was deleted from the raw folder").weak());
        } else {
            ui.horizontal(|ui| {
                let label = if self.analysis.is_some() { "Re-analyze" } else { "Analyze" };
                if ui.add_enabled(self.job.is_none(), egui::Button::new(RichText::new(label).strong())).clicked() {
                    actions.push(Action::Analyze);
                }
                if running_here && ui.button("Cancel").clicked() {
                    actions.push(Action::Cancel);
                }
                if busy_elsewhere {
                    ui.label(RichText::new("Another video is being analyzed").weak());
                }
            });
        }

        if let Some((key, _part, title, desc)) = self.episode_metadata(&video) {
            ui.add_space(4.0);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&title).strong().size(16.0));
                    if ui.small_button("Copy title").clicked() {
                        actions.push(Action::Copy(title.clone(), "title"));
                    }
                    if ui.small_button("Copy description").clicked() {
                        actions.push(Action::Copy(desc.clone(), "description"));
                    }
                    if !archived && ui.small_button("Edit series").clicked() {
                        actions.push(Action::SelectSeries(key.clone()));
                    }
                });
                let issues = series::validate(&title, &desc);
                if !issues.is_empty() {
                    ui.colored_label(Color32::LIGHT_RED, issues.join("; "));
                }
                if !desc.is_empty() {
                    egui::CollapsingHeader::new("Description").id_salt("ep_desc").show(ui, |ui| ui.label(&desc));
                }
                if !archived {
                    ui.separator();
                    self.youtube_episode_block(ui, &video, &title, &desc, actions);
                }
            });
        }

        if !archived {
            egui::CollapsingHeader::new("Analysis settings").show(ui, |ui| {
                let s = &mut self.cfg.settings;
                egui::Grid::new("settings").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.label("Sample every");
                    ui.add(egui::DragValue::new(&mut s.interval).range(1.0..=120.0).speed(0.5).suffix(" s"));
                    ui.end_row();
                    ui.label("Skip start / end");
                    ui.horizontal(|ui| {
                        ui.add(egui::DragValue::new(&mut s.skip_start).range(0.0..=600.0).suffix(" s"));
                        ui.add(egui::DragValue::new(&mut s.skip_end).range(0.0..=600.0).suffix(" s"));
                    });
                    ui.end_row();
                    ui.label("Min gap between candidates");
                    ui.add(egui::DragValue::new(&mut s.min_gap).range(0.0..=600.0).suffix(" s"));
                    ui.end_row();
                    ui.label("Candidates");
                    ui.add(egui::DragValue::new(&mut s.candidates).range(1..=48));
                    ui.end_row();
                    ui.label("Parallel decoders");
                    ui.add(egui::DragValue::new(&mut s.workers).range(1..=32));
                    ui.end_row();
                    ui.label("Hardware decode");
                    ui.checkbox(&mut s.hwaccel, "VideoToolbox");
                    ui.end_row();
                    ui.label("Output folder");
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(self.cfg.output_dir.to_string_lossy()).small());
                        if ui.small_button("Change").clicked() {
                            actions.push(Action::ChooseOutput);
                        }
                    });
                    ui.end_row();
                });
                if ui.small_button("Restore defaults").clicked() {
                    *s = Settings::default();
                }
            });
        }

        if let Some(job) = self.job.as_ref().filter(|j| j.video == video) {
            ui.add_space(6.0);
            let frac = if job.total > 0 { job.done as f32 / job.total as f32 } else { 0.0 };
            let elapsed = job.started.elapsed().as_secs_f32();
            let eta = if job.done > 0 && job.done < job.total {
                format!(" · ~{:.0}s left", elapsed / job.done as f32 * (job.total - job.done) as f32)
            } else {
                String::new()
            };
            ui.add(egui::ProgressBar::new(frac).text(format!(
                "{} · {}/{} · {:.0}s{}",
                job.stage, job.done, job.total, elapsed, eta
            )));
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        ui.add_space(8.0);
        let Some(a) = &self.analysis else { return };
        let dir = analysis::out_dir(&self.cfg.output_dir, &video);
        if archived && !analysis::has_frames(&dir) {
            ui.label(RichText::new("Candidate frames were cleared. The final thumbnail is on the right.").weak());
            return;
        }
        let files: Vec<PathBuf> = a.candidates.iter().map(|c| dir.join(&c.preview_file)).collect();
        for f in &files {
            self.request_texture(f);
        }
        let Some(a) = &self.analysis else { return };

        // Arrow keys move the selection through the candidates
        let (left, right) = ui.input(|i| (i.key_pressed(egui::Key::ArrowLeft), i.key_pressed(egui::Key::ArrowRight)));
        if !archived && self.viewer.is_none() && !ui.ctx().egui_wants_keyboard_input() {
            if left && a.selected > 0 {
                actions.push(Action::PickCandidate(a.selected - 1));
            }
            if right && a.selected + 1 < a.candidates.len() {
                actions.push(Action::PickCandidate(a.selected + 1));
            }
        }

        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            let spacing = 10.0;
            let avail = ui.available_width();
            let cols = ((avail + spacing) / (240.0 + spacing)).floor().max(1.0) as usize;
            let card_w = (avail - spacing * (cols as f32 - 1.0)) / cols as f32;
            let img_size = Vec2::new(card_w, card_w * 9.0 / 16.0);
            ui.spacing_mut().item_spacing = Vec2::new(spacing, spacing);

            for (row, chunk) in a.candidates.chunks(cols).enumerate() {
                ui.horizontal(|ui| {
                    for (j, c) in chunk.iter().enumerate() {
                        let i = row * cols + j;
                        ui.vertical(|ui| {
                            ui.set_width(card_w);
                            let key = files[i].to_string_lossy();
                            let (rect, resp) = match self.textures.get(key.as_ref()) {
                                Some(tex) => {
                                    let r = ui.add(egui::Image::new((tex.id(), img_size)).corner_radius(4).sense(Sense::click()));
                                    (r.rect, r)
                                }
                                None => {
                                    let (rect, r) = ui.allocate_exact_size(img_size, Sense::click());
                                    ui.painter().rect_filled(rect, 4, Color32::from_gray(30));
                                    (rect, r)
                                }
                            };
                            let is_sel = i == a.selected;
                            if is_sel {
                                ui.painter().rect_stroke(rect, 4, Stroke::new(3.0, ACCENT), StrokeKind::Outside);
                            } else if resp.hovered() {
                                ui.painter().rect_stroke(rect, 4, Stroke::new(1.5, Color32::from_gray(160)), StrokeKind::Outside);
                            }
                            // The second click of a double-click also reports clicked()
                            if !archived && resp.clicked() && !resp.double_clicked() {
                                actions.push(Action::ClickCandidate(i));
                            }
                            if resp.double_clicked() {
                                if !archived {
                                    actions.push(Action::UndoClickPick);
                                }
                                actions.push(Action::OpenViewer(Viewer {
                                    title: format!("#{} · {} · full resolution", i + 1, fmt_ts(c.t)),
                                    full: Some(dir.join(&c.frame_file).to_string_lossy().into_owned()),
                                    fallback: Some(key.to_string()),
                                    thumbnail: false,
                                }));
                            }
                            let tag = if c.manual { "manual".to_string() } else { format!("#{}", i + 1) };
                            let mut text = RichText::new(format!("{tag}  {}", fmt_ts(c.t)));
                            if is_sel {
                                text = text.color(ACCENT).strong();
                            }
                            ui.horizontal(|ui| {
                                ui.label(text);
                                if !c.manual {
                                    ui.label(RichText::new(format!("score {:.2}", c.score)).small().weak());
                                }
                                if i == 0 {
                                    ui.label(RichText::new("AUTO").small().color(Color32::LIGHT_GREEN));
                                }
                            })
                            .response
                            .on_hover_text(c.metrics.as_ref().map_or(String::new(), |m| {
                                format!(
                                    "sharpness {:.0}\ncolorfulness {:.0}\nbrightness {:.0}\ncontrast {:.0}\nui lines {}\nsubtitle glyphs {}",
                                    m.sharpness, m.colorfulness, m.brightness, m.contrast, m.ui_lines, m.subtitle_glyphs
                                )
                            }));
                        });
                    }
                });
            }
        });
    }
}

impl App {
    fn viewer_overlay(&mut self, ctx: &egui::Context) {
        let Some(v) = &self.viewer else { return };
        let tex = if v.thumbnail {
            self.thumb.as_ref()
        } else {
            v.full.as_ref().and_then(|k| self.textures.get(k)).or_else(|| v.fallback.as_ref().and_then(|k| self.textures.get(k)))
        };
        let loading = !v.thumbnail && v.full.as_ref().is_some_and(|k| !self.textures.contains_key(k));
        let title = v.title.clone();
        let screen = ctx.content_rect();
        // On macOS winit can deliver only the key-up for Escape, so accept either
        let mut close = ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.key_released(egui::Key::Escape));

        egui::Area::new(egui::Id::unique("image_viewer"))
            .order(egui::Order::Foreground)
            .fixed_pos(screen.min)
            .show(ctx, |ui| {
                let resp = ui.allocate_rect(screen, Sense::click());
                ui.painter().rect_filled(screen, 0, Color32::from_black_alpha(250));
                if let Some(tex) = tex {
                    // Fit as large as the window allows
                    let area = screen.shrink2(Vec2::new(24.0, 48.0));
                    let tsize = tex.resolution_vec2();
                    let scale = (area.width() / tsize.x).min(area.height() / tsize.y);
                    let rect = egui::Rect::from_center_size(area.center(), tsize * scale);
                    ui.painter().image(
                        tex.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
                let hint = if loading { "  ·  loading full resolution…" } else { "" };
                ui.painter().text(
                    screen.min + Vec2::new(16.0, 14.0),
                    egui::Align2::LEFT_TOP,
                    format!("{title}{hint}"),
                    egui::FontId::proportional(15.0),
                    Color32::WHITE,
                );
                ui.painter().text(
                    egui::pos2(screen.max.x - 16.0, screen.min.y + 14.0),
                    egui::Align2::RIGHT_TOP,
                    "Esc or click to close",
                    egui::FontId::proportional(13.0),
                    Color32::GRAY,
                );
                if resp.clicked() {
                    close = true;
                }
            });
        if loading {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if close {
            self.viewer = None;
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.handle_messages();
        let mut actions = Vec::new();

        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status).small());
            });
        });
        egui::Panel::left("videos").default_size(280.0).show(ui, |ui| {
            self.videos_panel(ui, &mut actions);
        });
        egui::Panel::right("thumbnail").default_size(440.0).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.thumbnail_panel(ui, &mut actions));
        });
        egui::CentralPanel::default_margins().show(ui, |ui| {
            self.main_panel(ui, &mut actions);
        });

        self.viewer_overlay(ui.ctx());

        for a in actions {
            self.apply(a);
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.cfg);
    }
}
