//! Per-frame quality metrics. All functions expect a 1280x720 RGB frame.

use image::{GrayImage, RgbImage, imageops};
use imageproc::region_labelling::{Connectivity, connected_components};
use serde::{Deserialize, Serialize};

pub const SCORE_W: u32 = 1280;
pub const SCORE_H: u32 = 720;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Metrics {
    pub sharpness: f64,
    pub colorfulness: f64,
    pub brightness: f64,
    pub contrast: f64,
    pub entropy: f64,
    /// Long perfectly horizontal/vertical edges; high on menus and inventories.
    pub ui_lines: u32,
    /// Outlined glyphs sharing one text row in the lower screen; high with subtitles.
    pub subtitle_glyphs: u32,
    #[serde(skip)]
    pub dhash: u64,
    #[serde(skip)]
    pub hue_hist: Vec<f32>,
}

pub fn to_gray(img: &RgbImage) -> GrayImage {
    // Same weights as OpenCV / ITU-R BT.601
    GrayImage::from_fn(img.width(), img.height(), |x, y| {
        let p = img.get_pixel(x, y).0;
        image::Luma([(0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32).round() as u8])
    })
}

pub fn compute(img: &RgbImage) -> Metrics {
    let gray = to_gray(img);
    let (brightness, contrast) = mean_std(gray.as_raw());
    Metrics {
        sharpness: laplacian_variance(&gray),
        colorfulness: colorfulness(img),
        brightness,
        contrast,
        entropy: entropy(&gray),
        ui_lines: axis_aligned_lines(&gray),
        subtitle_glyphs: subtitle_glyphs(img),
        dhash: dhash(&gray),
        hue_hist: hue_sat_hist(img),
    }
}

fn mean_std(px: &[u8]) -> (f64, f64) {
    let n = px.len() as f64;
    let mean = px.iter().map(|&v| v as f64).sum::<f64>() / n;
    let var = px.iter().map(|&v| (v as f64 - mean).powi(2)).sum::<f64>() / n;
    (mean, var.sqrt())
}

fn laplacian_variance(g: &GrayImage) -> f64 {
    let (w, h) = (g.width() as usize, g.height() as usize);
    let p = g.as_raw();
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut n = 0.0f64;
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let i = y * w + x;
            let lap = p[i - w] as f64 + p[i + w] as f64 + p[i - 1] as f64 + p[i + 1] as f64 - 4.0 * p[i] as f64;
            sum += lap;
            sum_sq += lap * lap;
            n += 1.0;
        }
    }
    let mean = sum / n;
    sum_sq / n - mean * mean
}

/// Hasler and Suesstrunk colorfulness metric.
fn colorfulness(img: &RgbImage) -> f64 {
    let n = (img.width() * img.height()) as f64;
    let (mut srg, mut syb, mut srg2, mut syb2) = (0.0, 0.0, 0.0, 0.0);
    for p in img.pixels() {
        let (r, g, b) = (p[0] as f64, p[1] as f64, p[2] as f64);
        let rg = r - g;
        let yb = 0.5 * (r + g) - b;
        srg += rg;
        syb += yb;
        srg2 += rg * rg;
        syb2 += yb * yb;
    }
    let (mrg, myb) = (srg / n, syb / n);
    let std_rg = (srg2 / n - mrg * mrg).max(0.0).sqrt();
    let std_yb = (syb2 / n - myb * myb).max(0.0).sqrt();
    (std_rg.powi(2) + std_yb.powi(2)).sqrt() + 0.3 * (mrg.powi(2) + myb.powi(2)).sqrt()
}

fn entropy(g: &GrayImage) -> f64 {
    let mut hist = [0u32; 64];
    for &v in g.as_raw() {
        hist[(v >> 2) as usize] += 1;
    }
    let n = g.as_raw().len() as f64;
    hist.iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Counts edge runs of at least 120px along a row or column, allowing gaps of
/// up to 3px. Panels and list rows in menus produce many of these; 3D gameplay
/// rarely does. Rows/columns are scanned in pairs so a line that wanders by 1px
/// still counts, and pairs advance by 2 so each line is counted once.
/// Calibrated: inventory menu ~20, gameplay 0-9.
fn axis_aligned_lines(g: &GrayImage) -> u32 {
    const MIN_LEN: usize = 120;
    const MAX_GAP: usize = 3;
    let edges = imageproc::edges::canny(g, 50.0, 150.0);
    let (w, h) = (edges.width() as usize, edges.height() as usize);
    let e = edges.as_raw();

    let count_runs = |len: usize, at: &dyn Fn(usize) -> bool| -> u32 {
        let mut count = 0;
        let mut start: Option<usize> = None;
        let mut last = 0usize;
        for i in 0..len {
            if at(i) {
                match start {
                    Some(_) if i - last <= MAX_GAP + 1 => {}
                    Some(s) => {
                        if last - s + 1 >= MIN_LEN {
                            count += 1;
                        }
                        start = Some(i);
                    }
                    None => start = Some(i),
                }
                last = i;
            }
        }
        if let Some(s) = start {
            if last - s + 1 >= MIN_LEN {
                count += 1;
            }
        }
        count
    };

    let mut total = 0;
    for y in (0..h).step_by(2) {
        let y2 = (y + 1).min(h - 1);
        total += count_runs(w, &|x| e[y * w + x] > 0 || e[y2 * w + x] > 0);
    }
    for x in (0..w).step_by(2) {
        let x2 = (x + 1).min(w - 1);
        total += count_runs(h, &|y| e[y * w + x] > 0 || e[y * w + x2] > 0);
    }
    total
}

/// Largest number of glyph-like blobs sharing one text row in the subtitle band.
///
/// Subtitles are bright, unsaturated, small blobs with a dark outline/shadow,
/// lined up horizontally in the lower part of the screen. The outline check is
/// what separates text from bright texture such as lit gravel.
/// Clean frames score 0-3; subtitles score 14+.
fn subtitle_glyphs(img: &RgbImage) -> u32 {
    let (w, h) = (img.width(), img.height());
    let (x0, x1) = ((w as f32 * 0.05) as u32, (w as f32 * 0.95) as u32);
    let (y0, y1) = ((h as f32 * 0.65) as u32, (h as f32 * 0.95) as u32);
    let band = imageops::crop_imm(img, x0, y0, x1 - x0, y1 - y0).to_image();
    let (bw, bh) = (band.width() as usize, band.height() as usize);

    let mut val = vec![0u8; bw * bh];
    let mut mask = GrayImage::new(bw as u32, bh as u32);
    for (i, p) in band.pixels().enumerate() {
        let max = p[0].max(p[1]).max(p[2]);
        let min = p[0].min(p[1]).min(p[2]);
        let sat = if max == 0 { 0 } else { (max as u32 - min as u32) * 255 / max as u32 };
        val[i] = max;
        if max > 200 && sat < 50 {
            mask.as_mut()[i] = 255;
        }
    }

    let labels = connected_components(&mask, Connectivity::Eight, image::Luma([0u8]));
    let lab = labels.as_raw();
    let n_labels = lab.iter().copied().max().unwrap_or(0) as usize;
    if n_labels == 0 {
        return 0;
    }

    // Bounding box, area and centroid per label
    let mut minx = vec![usize::MAX; n_labels + 1];
    let mut maxx = vec![0usize; n_labels + 1];
    let mut miny = vec![usize::MAX; n_labels + 1];
    let mut maxy = vec![0usize; n_labels + 1];
    let mut area = vec![0usize; n_labels + 1];
    let mut sumy = vec![0usize; n_labels + 1];
    for y in 0..bh {
        for x in 0..bw {
            let l = lab[y * bw + x] as usize;
            if l == 0 {
                continue;
            }
            minx[l] = minx[l].min(x);
            maxx[l] = maxx[l].max(x);
            miny[l] = miny[l].min(y);
            maxy[l] = maxy[l].max(y);
            area[l] += 1;
            sumy[l] += y;
        }
    }

    let mut rows: Vec<f64> = Vec::new();
    let mut ring: Vec<u8> = Vec::new();
    for l in 1..=n_labels {
        if area[l] == 0 {
            continue;
        }
        let gw = maxx[l] - minx[l] + 1;
        let gh = maxy[l] - miny[l] + 1;
        if !(4..=30).contains(&gh) || !(2..=30).contains(&gw) || area[l] < 4 {
            continue;
        }
        let (rx0, ry0) = (minx[l].saturating_sub(2), miny[l].saturating_sub(2));
        let (rx1, ry1) = ((maxx[l] + 3).min(bw), (maxy[l] + 3).min(bh));
        ring.clear();
        for y in ry0..ry1 {
            for x in rx0..rx1 {
                if lab[y * bw + x] as usize != l {
                    ring.push(val[y * bw + x]);
                }
            }
        }
        if ring.is_empty() {
            continue;
        }
        ring.sort_unstable();
        let p10 = ring[ring.len() / 10];
        if p10 < 70 {
            rows.push(sumy[l] as f64 / area[l] as f64);
        }
    }
    rows.iter()
        .map(|&y| rows.iter().filter(|&&o| (o - y).abs() < 4.0).count() as u32)
        .max()
        .unwrap_or(0)
}

/// 64-bit difference hash for near-duplicate detection.
fn dhash(g: &GrayImage) -> u64 {
    let small = imageops::resize(g, 9, 8, imageops::FilterType::Triangle);
    let mut bits = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            bits <<= 1;
            if small.get_pixel(x + 1, y)[0] > small.get_pixel(x, y)[0] {
                bits |= 1;
            }
        }
    }
    bits
}

/// L2-normalized 16x8 hue/saturation histogram (OpenCV HSV ranges).
fn hue_sat_hist(img: &RgbImage) -> Vec<f32> {
    let mut hist = vec![0f32; 16 * 8];
    for p in img.pixels() {
        let (r, g, b) = (p[0] as f32, p[1] as f32, p[2] as f32);
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let d = max - min;
        let s = if max == 0.0 { 0.0 } else { d / max * 255.0 };
        let mut hdeg = if d == 0.0 {
            0.0
        } else if max == r {
            60.0 * ((g - b) / d)
        } else if max == g {
            60.0 * ((b - r) / d) + 120.0
        } else {
            60.0 * ((r - g) / d) + 240.0
        };
        if hdeg < 0.0 {
            hdeg += 360.0;
        }
        let hb = ((hdeg / 2.0) / 180.0 * 16.0).min(15.0) as usize;
        let sb = (s / 256.0 * 8.0).min(7.0) as usize;
        hist[hb * 8 + sb] += 1.0;
    }
    let norm = hist.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-9);
    hist.iter_mut().for_each(|v| *v /= norm);
    hist
}

/// Pearson correlation between two histograms (OpenCV HISTCMP_CORREL).
pub fn hist_correlation(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len() as f64;
    let ma = a.iter().map(|&v| v as f64).sum::<f64>() / n;
    let mb = b.iter().map(|&v| v as f64).sum::<f64>() / n;
    let (mut num, mut da, mut db) = (0.0, 0.0, 0.0);
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (x as f64 - ma, y as f64 - mb);
        num += x * y;
        da += x * x;
        db += y * y;
    }
    num / (da * db).sqrt().max(1e-12)
}
