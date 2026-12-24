//! Analysis pipeline (sample, score, pick, extract) and on-disk persistence.

use crate::enhance::{self, EnhanceParams};
use crate::scoring::{self, Metrics, SCORE_H, SCORE_W};
use crate::select::{self, Scored};
use crate::video::{self, VideoInfo};
use anyhow::{Context, Result, bail};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder, RgbImage, imageops};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub const PREVIEW_W: u32 = 480;
pub const PREVIEW_H: u32 = 270;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub interval: f64,
    pub skip_start: f64,
    pub skip_end: f64,
    pub min_gap: f64,
    pub candidates: usize,
    pub workers: usize,
    pub hwaccel: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { interval: 10.0, skip_start: 5.0, skip_end: 30.0, min_gap: 30.0, candidates: 12, workers: 8, hwaccel: true }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Candidate {
    pub t: f64,
    pub score: f64,
    pub metrics: Option<Metrics>,
    /// Picked by the user via timestamp rather than by the ranking.
    pub manual: bool,
    pub frame_file: String,
    pub preview_file: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Analysis {
    pub video: PathBuf,
    pub duration: f64,
    pub width: u32,
    pub height: u32,
    pub sampled: usize,
    pub elapsed_secs: f64,
    pub candidates: Vec<Candidate>,
    pub selected: usize,
    pub enhance: EnhanceParams,
}

pub enum Progress {
    Stage(String),
    Sampled { done: usize, total: usize },
}

pub fn out_dir(root: &Path, video: &Path) -> PathBuf {
    root.join(video.file_stem().unwrap_or_default())
}

pub const THUMBNAIL_FILE: &str = "thumbnail.jpg";

/// Candidate frames (full-res PNGs and grid previews) of an analysis. Safe to
/// delete once the episode is published: the final thumbnail stays.
const FRAME_DIRS: [&str; 2] = ["frames", "previews"];

pub fn has_frames(dir: &Path) -> bool {
    FRAME_DIRS.iter().any(|d| dir.join(d).is_dir())
}

/// Bytes used by the candidate frames of an analysis.
pub fn frames_bytes(dir: &Path) -> u64 {
    FRAME_DIRS
        .iter()
        .filter_map(|d| fs::read_dir(dir.join(d)).ok())
        .flatten()
        .filter_map(|e| e.ok()?.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Deletes the candidate frames, keeping analysis.json and the thumbnail.
pub fn clear_frames(dir: &Path) -> Result<()> {
    for d in FRAME_DIRS {
        match fs::remove_dir_all(dir.join(d)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    Ok(())
}
const ANALYSIS_FILE: &str = "analysis.json";

impl Analysis {
    pub fn load(dir: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&fs::read(dir.join(ANALYSIS_FILE))?)?)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        fs::write(dir.join(ANALYSIS_FILE), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn exists(dir: &Path) -> bool {
        dir.join(ANALYSIS_FILE).exists()
    }
}

pub fn run(
    video_path: &Path,
    out_root: &Path,
    settings: &Settings,
    enhance_params: EnhanceParams,
    cancel: &AtomicBool,
    on_progress: &(dyn Fn(Progress) + Sync),
) -> Result<Analysis> {
    let started = std::time::Instant::now();
    on_progress(Progress::Stage("Probing video".into()));
    let info = video::probe(video_path)?;

    let end = (info.duration - settings.skip_end).max(settings.skip_start + 1.0);
    let mut times = Vec::new();
    let mut t = settings.skip_start;
    while t < end {
        times.push(t);
        t += settings.interval.max(1.0);
    }
    let total = times.len();
    on_progress(Progress::Sampled { done: 0, total });

    // Sample and score frames in parallel
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let results: Mutex<Vec<Scored>> = Mutex::new(Vec::with_capacity(total));
    std::thread::scope(|s| {
        for _ in 0..settings.workers.max(1) {
            s.spawn(|| {
                loop {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(&t) = times.get(i) else { return };
                    if let Ok(img) = video::grab_rgb(video_path, t, SCORE_W, SCORE_H, settings.hwaccel) {
                        let metrics = scoring::compute(&img);
                        results.lock().unwrap().push(Scored { t, metrics, score: 0.0 });
                    }
                    let d = done.fetch_add(1, Ordering::Relaxed) + 1;
                    on_progress(Progress::Sampled { done: d, total });
                }
            });
        }
    });
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }

    let mut frames = results.into_inner().unwrap();
    if frames.is_empty() {
        bail!("could not decode any frame");
    }
    frames.sort_by(|a, b| a.t.total_cmp(&b.t));
    select::combine(&mut frames);
    let picks = select::pick_diverse(&frames, settings.candidates, settings.min_gap);

    on_progress(Progress::Stage("Extracting full-resolution candidates".into()));
    let dir = out_dir(out_root, video_path);
    let _ = fs::remove_dir_all(dir.join("frames"));
    let _ = fs::remove_dir_all(dir.join("previews"));
    fs::create_dir_all(dir.join("frames"))?;
    fs::create_dir_all(dir.join("previews"))?;

    let candidates: Mutex<Vec<(usize, Candidate)>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..settings.workers.max(1).min(picks.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(p) = picks.get(i) else { return };
                    if let Ok(c) = extract_candidate(video_path, &dir, &info, p.t, settings.hwaccel) {
                        let c = Candidate { score: p.score, metrics: Some(p.metrics.clone()), ..c };
                        candidates.lock().unwrap().push((i, c));
                    }
                }
            });
        }
    });
    let mut candidates = candidates.into_inner().unwrap();
    candidates.sort_by_key(|(i, _)| *i);
    let candidates: Vec<Candidate> = candidates.into_iter().map(|(_, c)| c).collect();
    if candidates.is_empty() {
        bail!("could not extract candidate frames");
    }

    let mut analysis = Analysis {
        video: video_path.to_path_buf(),
        duration: info.duration,
        width: info.width,
        height: info.height,
        sampled: frames.len(),
        elapsed_secs: 0.0,
        candidates,
        selected: 0,
        enhance: enhance_params,
    };

    on_progress(Progress::Stage("Rendering thumbnail".into()));
    render_thumbnail(&dir, &analysis)?;
    analysis.elapsed_secs = started.elapsed().as_secs_f64();
    analysis.save(&dir)?;
    Ok(analysis)
}

/// Grabs the frame at `t` at the source resolution and stores it (lossless)
/// plus a small preview for the UI grid.
pub fn extract_candidate(video_path: &Path, dir: &Path, info: &VideoInfo, t: f64, hw: bool) -> Result<Candidate> {
    let img = video::grab_rgb(video_path, t, info.width, info.height, hw)?;
    let stem = format!("{:08}", (t * 1000.0) as u64);
    let frame_file = format!("frames/{stem}.png");
    let preview_file = format!("previews/{stem}.jpg");

    let f = BufWriter::new(fs::File::create(dir.join(&frame_file))?);
    PngEncoder::new_with_quality(f, CompressionType::Fast, FilterType::Sub)
        .write_image(img.as_raw(), img.width(), img.height(), ExtendedColorType::Rgb8)?;

    let preview = imageops::resize(&img, PREVIEW_W, PREVIEW_H, imageops::FilterType::Triangle);
    save_jpeg(&preview, &dir.join(&preview_file), 85)?;

    Ok(Candidate { t, score: 0.0, metrics: None, manual: false, frame_file, preview_file })
}

/// Adds a user-chosen timestamp as a candidate and selects it.
pub fn add_manual(analysis: &mut Analysis, dir: &Path, t: f64, hw: bool) -> Result<()> {
    if t < 0.0 || t > analysis.duration {
        bail!("timestamp {} is outside the video", video::fmt_ts(t));
    }
    let info = VideoInfo { duration: analysis.duration, width: analysis.width, height: analysis.height };
    fs::create_dir_all(dir.join("frames"))?;
    fs::create_dir_all(dir.join("previews"))?;
    let mut c = extract_candidate(&analysis.video, dir, &info, t, hw)?;
    c.manual = true;
    analysis.candidates.push(c);
    analysis.selected = analysis.candidates.len() - 1;
    Ok(())
}

pub fn render_thumbnail(dir: &Path, analysis: &Analysis) -> Result<RgbImage> {
    let fitted = load_fitted(&selected_frame_path(dir, analysis)?)?;
    render_fitted(dir, &fitted, &analysis.enhance)
}

pub fn selected_frame_path(dir: &Path, analysis: &Analysis) -> Result<PathBuf> {
    let c = analysis.candidates.get(analysis.selected).context("no candidate selected")?;
    Ok(dir.join(&c.frame_file))
}

/// Loads a full-resolution candidate frame and fits it to the thumbnail size.
pub fn load_fitted(frame: &Path) -> Result<RgbImage> {
    let src = image::open(frame).with_context(|| format!("cannot open {}", frame.display()))?.to_rgb8();
    Ok(enhance::fit_16_9(&src))
}

/// Applies the sanitize step to an already fitted frame and writes thumbnail.jpg.
pub fn render_fitted(dir: &Path, fitted: &RgbImage, params: &EnhanceParams) -> Result<RgbImage> {
    let thumb = enhance::enhance_fitted(fitted, params);
    save_jpeg(&thumb, &dir.join(THUMBNAIL_FILE), 92)?;
    Ok(thumb)
}

fn save_jpeg(img: &RgbImage, path: &Path, quality: u8) -> Result<()> {
    let f = BufWriter::new(fs::File::create(path)?);
    JpegEncoder::new_with_quality(f, quality)
        .write_image(img.as_raw(), img.width(), img.height(), ExtendedColorType::Rgb8)?;
    Ok(())
}
