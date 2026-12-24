//! Thumbnail "sanitize" step: crop to 16:9, downscale, autocontrast, contrast,
//! saturation and unsharp mask. Mirrors the Pillow pipeline of the prototype.

use image::{RgbImage, imageops};
use serde::{Deserialize, Serialize};

pub const THUMB_W: u32 = 1280;
pub const THUMB_H: u32 = 720;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct EnhanceParams {
    pub saturation: f32,
    pub contrast: f32,
    /// Unsharp mask strength in percent (Pillow semantics).
    pub sharpen: f32,
    /// Percent of darkest/brightest pixels clipped per channel by autocontrast.
    pub autocontrast_cutoff: f32,
}

impl EnhanceParams {
    /// Defaults before sharpen dropped from 90 to 35; used to migrate saved configs.
    pub const LEGACY_DEFAULT: Self = Self { saturation: 1.25, contrast: 1.08, sharpen: 90.0, autocontrast_cutoff: 0.5 };
}

impl Default for EnhanceParams {
    fn default() -> Self {
        Self { saturation: 1.25, contrast: 1.08, sharpen: 35.0, autocontrast_cutoff: 0.5 }
    }
}

/// Runs the color/sharpen steps on a frame already fitted to 1280x720. The UI
/// keeps the fitted frame in memory so slider changes re-render in milliseconds.
pub fn enhance_fitted(fitted: &RgbImage, p: &EnhanceParams) -> RgbImage {
    let mut img = fitted.clone();
    autocontrast(&mut img, p.autocontrast_cutoff);
    contrast(&mut img, p.contrast);
    saturation(&mut img, p.saturation);
    unsharp(&img, 1.6, p.sharpen / 100.0, 2)
}

/// Center-crops to 16:9 and resizes to 1280x720 with Lanczos. Downscaling from
/// the full-resolution source alone adds a lot of perceived sharpness.
pub fn fit_16_9(src: &RgbImage) -> RgbImage {
    let (w, h) = (src.width() as f64, src.height() as f64);
    let target = THUMB_W as f64 / THUMB_H as f64;
    let (cw, ch) = if w / h > target { (h * target, h) } else { (w, w / target) };
    let (x, y) = (((w - cw) / 2.0) as u32, ((h - ch) / 2.0) as u32);
    let cropped = imageops::crop_imm(src, x, y, cw as u32, ch as u32).to_image();
    imageops::resize(&cropped, THUMB_W, THUMB_H, imageops::FilterType::Lanczos3)
}

fn autocontrast(img: &mut RgbImage, cutoff_pct: f32) {
    for c in 0..3 {
        let mut hist = [0u32; 256];
        for p in img.pixels() {
            hist[p[c] as usize] += 1;
        }
        let n: u32 = hist.iter().sum();
        let cut = (n as f32 * cutoff_pct / 100.0) as u32;
        let (mut lo, mut acc) = (0usize, 0u32);
        while lo < 255 && acc + hist[lo] <= cut {
            acc += hist[lo];
            lo += 1;
        }
        let (mut hi, mut acc) = (255usize, 0u32);
        while hi > 0 && acc + hist[hi] <= cut {
            acc += hist[hi];
            hi -= 1;
        }
        if hi <= lo {
            continue;
        }
        let scale = 255.0 / (hi - lo) as f32;
        let lut: Vec<u8> = (0..256)
            .map(|v| ((v as f32 - lo as f32) * scale).round().clamp(0.0, 255.0) as u8)
            .collect();
        for p in img.pixels_mut() {
            p[c] = lut[p[c] as usize];
        }
    }
}

fn luma(p: &[u8]) -> f32 {
    0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32
}

/// Pillow ImageEnhance.Contrast: blend against the mean gray level.
fn contrast(img: &mut RgbImage, factor: f32) {
    let n = (img.width() * img.height()) as f32;
    let mean = (img.pixels().map(|p| luma(&p.0)).sum::<f32>() / n).round();
    for p in img.pixels_mut() {
        for c in 0..3 {
            p[c] = (mean + factor * (p[c] as f32 - mean)).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Pillow ImageEnhance.Color: blend each pixel against its own gray value.
fn saturation(img: &mut RgbImage, factor: f32) {
    for p in img.pixels_mut() {
        let g = luma(&p.0);
        for c in 0..3 {
            p[c] = (g + factor * (p[c] as f32 - g)).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Pillow UnsharpMask: add `amount` of (original - blurred) where the
/// difference exceeds `threshold`.
fn unsharp(img: &RgbImage, sigma: f32, amount: f32, threshold: i32) -> RgbImage {
    let blurred = imageops::blur(img, sigma);
    let mut out = img.clone();
    for (o, b) in out.pixels_mut().zip(blurred.pixels()) {
        for c in 0..3 {
            let diff = o[c] as i32 - b[c] as i32;
            if diff.abs() >= threshold {
                o[c] = (o[c] as f32 + amount * diff as f32).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}
