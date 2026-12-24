mod analysis;
mod app;
mod enhance;
mod scoring;
mod select;
mod series;
mod video;
mod youtube;

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

pub fn default_source_dir() -> PathBuf {
    PathBuf::from("/Volumes/Shared/Videos/Raw")
}

pub fn default_output_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join("Movies").join("episode-studio")
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        // Headless helpers, handy for tuning the scoring without the UI
        Some("score") => {
            for p in &args[2..] {
                let img = image::open(p)?.to_rgb8();
                let img = image::imageops::resize(&img, scoring::SCORE_W, scoring::SCORE_H, image::imageops::FilterType::Triangle);
                let m = scoring::compute(&img);
                println!("{p}: sharp={:.0} color={:.0} bright={:.0} contrast={:.0} entropy={:.2} ui_lines={} subs={}",
                         m.sharpness, m.colorfulness, m.brightness, m.contrast, m.entropy, m.ui_lines, m.subtitle_glyphs);
            }
            Ok(())
        }
        Some("analyze") => {
            let video = PathBuf::from(args.get(2).expect("usage: analyze VIDEO"));
            let cancel = AtomicBool::new(false);
            let a = analysis::run(&video, &default_output_dir(), &analysis::Settings::default(),
                                  enhance::EnhanceParams::default(), &cancel, &|p| {
                if let analysis::Progress::Stage(s) = p { eprintln!("{s}") }
            })?;
            for (i, c) in a.candidates.iter().enumerate() {
                let m = c.metrics.as_ref().unwrap();
                println!("#{} {} score={:.2} sharp={:.0} color={:.0} bright={:.0} ui={} subs={}", i + 1,
                         video::fmt_ts(c.t), c.score, m.sharpness, m.colorfulness, m.brightness, m.ui_lines, m.subtitle_glyphs);
            }
            println!("{} frames in {:.1}s -> {}", a.sampled, a.elapsed_secs,
                     analysis::out_dir(&default_output_dir(), &video).display());
            Ok(())
        }
        _ => {
            let options = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_title("Episode Studio")
                    .with_inner_size([1560.0, 960.0])
                    .with_min_inner_size([1000.0, 640.0]),
                ..Default::default()
            };
            eframe::run_native("Episode Studio", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
                .map_err(|e| anyhow::anyhow!("{e}"))
        }
    }
}
