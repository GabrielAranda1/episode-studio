//! Combines per-frame metrics into a ranking and picks diverse candidates.

use crate::scoring::{Metrics, hist_correlation};

#[derive(Clone, Debug)]
pub struct Scored {
    pub t: f64,
    pub metrics: Metrics,
    pub score: f64,
}

fn rank_pct(values: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..values.len()).collect();
    idx.sort_by(|&a, &b| values[a].total_cmp(&values[b]));
    let mut out = vec![0.0; values.len()];
    let denom = (values.len().saturating_sub(1)).max(1) as f64;
    for (rank, &i) in idx.iter().enumerate() {
        out[i] = rank as f64 / denom;
    }
    out
}

pub fn combine(frames: &mut [Scored]) {
    let sharp = rank_pct(&frames.iter().map(|f| f.metrics.sharpness).collect::<Vec<_>>());
    let color = rank_pct(&frames.iter().map(|f| f.metrics.colorfulness).collect::<Vec<_>>());
    let contr = rank_pct(&frames.iter().map(|f| f.metrics.contrast).collect::<Vec<_>>());
    for (i, f) in frames.iter_mut().enumerate() {
        let m = &f.metrics;
        let mut score = 0.30 * sharp[i] + 0.45 * color[i] + 0.25 * contr[i];
        // Only near-black (fades, loading) is ruled out; dim cutscenes are often
        // great thumbnails once autocontrast lifts them.
        if m.brightness < 15.0 || m.brightness > 215.0 {
            score *= 0.2;
        } else if m.brightness < 35.0 {
            score *= 0.85;
        }
        if m.entropy < 4.0 {
            score *= 0.3;
        }
        if m.ui_lines >= UI_LINES_MENU {
            score *= 0.1;
        } else if m.ui_lines >= UI_LINES_MAYBE {
            score *= 0.6;
        }
        if m.subtitle_glyphs >= 10 {
            score *= 0.25;
        }
        f.score = score;
    }
}

pub const UI_LINES_MENU: u32 = 16;
pub const UI_LINES_MAYBE: u32 = 12;

pub fn pick_diverse(frames: &[Scored], k: usize, min_gap: f64) -> Vec<Scored> {
    let mut sorted: Vec<&Scored> = frames.iter().collect();
    sorted.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut chosen: Vec<Scored> = Vec::new();
    for f in sorted {
        let dup = chosen.iter().any(|c| {
            (f.t - c.t).abs() < min_gap
                || (f.metrics.dhash ^ c.metrics.dhash).count_ones() < 10
                || hist_correlation(&f.metrics.hue_hist, &c.metrics.hue_hist) > 0.95
        });
        if !dup {
            chosen.push(f.clone());
            if chosen.len() == k {
                break;
            }
        }
    }
    chosen
}
