//! Video discovery and frame extraction through ffmpeg/ffprobe.

use anyhow::{Context, Result, bail};
use image::RgbImage;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

pub const VIDEO_EXTS: &[&str] = &["mkv", "mp4", "mov", "m4v", "flv", "ts", "webm"];

#[derive(Clone, Debug)]
pub struct VideoEntry {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub modified: SystemTime,
}

#[derive(Clone, Copy, Debug)]
pub struct VideoInfo {
    pub duration: f64,
    pub width: u32,
    pub height: u32,
}

/// Apps launched from Finder do not inherit the shell PATH, so look in the
/// usual Homebrew locations before falling back to PATH lookup.
pub fn tool(name: &str) -> PathBuf {
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let p = Path::new(dir).join(name);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// Lists video files in `dir`, most recently modified first.
pub fn list_videos(dir: &Path) -> Result<Vec<VideoEntry>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let is_video = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| VIDEO_EXTS.contains(&e.to_ascii_lowercase().as_str()))
            .unwrap_or(false);
        if !is_video {
            continue;
        }
        let meta = entry.metadata()?;
        out.push(VideoEntry {
            name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            size: meta.len(),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            path,
        });
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(out)
}

pub fn probe(path: &Path) -> Result<VideoInfo> {
    let out = Command::new(tool("ffprobe"))
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries",
               "stream=width,height:format=duration", "-of", "json"])
        .arg(path)
        .output()
        .context("failed to run ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        bail!("ffprobe failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let stream = &v["streams"][0];
    let duration = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .context("missing duration")?;
    Ok(VideoInfo {
        duration,
        width: stream["width"].as_u64().context("missing width")? as u32,
        height: stream["height"].as_u64().context("missing height")? as u32,
    })
}

/// Decodes the frame at `t` seconds, scaled to `w`x`h`, as raw RGB over a pipe.
///
/// Input-side seek makes ffmpeg jump to the nearest keyframe and decode forward,
/// so only a small chunk of a huge (possibly networked) file is read.
/// Hardware decode keeps CPU free so many grabs can run in parallel; on failure
/// it retries in software.
pub fn grab_rgb(path: &Path, t: f64, w: u32, h: u32, hwaccel: bool) -> Result<RgbImage> {
    if hwaccel {
        if let Ok(img) = grab_rgb_inner(path, t, w, h, true) {
            return Ok(img);
        }
    }
    grab_rgb_inner(path, t, w, h, false)
}

fn grab_rgb_inner(path: &Path, t: f64, w: u32, h: u32, hwaccel: bool) -> Result<RgbImage> {
    let mut cmd = Command::new(tool("ffmpeg"));
    cmd.args(["-v", "error", "-nostdin"]);
    if hwaccel {
        cmd.args(["-hwaccel", "videotoolbox"]);
    }
    cmd.args(["-ss", &format!("{t:.3}"), "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-an", "-vf", &format!("scale={w}:{h}:flags=area"),
               "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().context("failed to run ffmpeg")?;
    let mut buf = Vec::with_capacity((w * h * 3) as usize);
    child.stdout.take().unwrap().read_to_end(&mut buf)?;
    child.wait()?;
    if buf.len() != (w * h * 3) as usize {
        bail!("ffmpeg returned {} bytes at t={t:.1}", buf.len());
    }
    RgbImage::from_raw(w, h, buf).context("bad frame buffer")
}

pub fn fmt_ts(t: f64) -> String {
    let t = t.max(0.0) as u64;
    format!("{:02}:{:02}:{:02}", t / 3600, t % 3600 / 60, t % 60)
}

/// Parses `HH:MM:SS`, `MM:SS` or plain seconds.
pub fn parse_ts(s: &str) -> Option<f64> {
    let mut secs = 0.0;
    for part in s.trim().split(':') {
        secs = secs * 60.0 + part.trim().parse::<f64>().ok()?;
    }
    Some(secs)
}

pub fn fmt_size(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 1.0 { format!("{gb:.1} GB") } else { format!("{:.0} MB", bytes as f64 / 1e6) }
}
