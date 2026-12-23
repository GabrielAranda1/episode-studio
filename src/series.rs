//! Groups recordings into series by file name and renders per-part titles and
//! descriptions from a shared template.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// YouTube limits, checked so problems show up before any upload/edit.
pub const TITLE_MAX: usize = 100;
pub const DESCRIPTION_MAX: usize = 5000;

/// Splits a file name into a series key and a part number.
///
/// `samurai1.mkv`, `Samurai 2.mkv`, `samurai_part 3.mkv` and `samurai - ep4.mkv`
/// all map to key `samurai`. Names without a trailing number form a
/// single-video series (part `None`).
pub fn parse_name(file_name: &str) -> (String, Option<u32>) {
    let stem = Path::new(file_name).file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    let trimmed = stem.trim_end();
    let digits_start = trimmed.rfind(|c: char| !c.is_ascii_digit()).map_or(0, |i| i + 1);
    let digits = &trimmed[digits_start..];
    let Ok(part) = digits.parse::<u32>() else {
        return (normalize(stem), None);
    };

    let mut base = trimmed[..digits_start].trim_end_matches(is_sep).to_string();
    // Drop a trailing "part"/"parte"/"ep"/"episode"/"#" marker
    let lower = base.to_lowercase();
    for marker in ["parte", "part", "episode", "ep", "#"] {
        if lower.ends_with(marker) {
            let cut = base.len() - marker.len();
            let before = &base[..cut];
            // Only strip whole words (or "#"), so "deep" does not lose its "ep"
            if marker == "#" || before.is_empty() || before.ends_with(is_sep) {
                base = before.trim_end_matches(is_sep).to_string();
            }
            break;
        }
    }
    if base.is_empty() {
        return (normalize(stem), None);
    }
    (normalize(&base), Some(part))
}

fn is_sep(c: char) -> bool {
    c.is_whitespace() || matches!(c, '_' | '-' | '.' | '#')
}

fn normalize(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c == '_')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SeriesConfig {
    /// Title for every part. Placeholders: {n} part number, {final} final label.
    pub title_template: String,
    /// Description for every part. Placeholders: {n}, {title}, {final}.
    pub description_template: String,
    /// Text that marks the last part, e.g. "FINAL".
    pub final_label: String,
    /// Which part is the last one, once the series is finished.
    pub final_part: Option<u32>,
}

impl SeriesConfig {
    pub fn new_for(key: &str) -> Self {
        Self { title_template: format!("{} - Parte {{n}}", title_case(key)), ..Default::default() }
    }

    /// Renders the title of `part`. On the final part, `{final}` becomes the
    /// final label; if the template has no `{final}`, " - <label>" is appended.
    pub fn title(&self, part: Option<u32>) -> String {
        let is_final = part.is_some() && part == self.final_part;
        let mut t = self.title_template.clone();
        if is_final && !t.contains("{final}") && !self.final_label.trim().is_empty() {
            t = format!("{} - {}", t.trim_end(), self.final_label.trim());
        }
        let t = fill(&t, part, is_final, &self.final_label, "");
        tidy(&t)
    }

    pub fn description(&self, part: Option<u32>) -> String {
        let is_final = part.is_some() && part == self.final_part;
        let title = self.title(part);
        fill(&self.description_template, part, is_final, &self.final_label, &title).trim().to_string()
    }
}

impl Default for SeriesConfig {
    fn default() -> Self {
        Self {
            title_template: "{n}".into(),
            description_template: String::new(),
            final_label: "FINAL".into(),
            final_part: None,
        }
    }
}

fn fill(template: &str, part: Option<u32>, is_final: bool, final_label: &str, title: &str) -> String {
    template
        .replace("{n}", &part.map_or(String::new(), |p| p.to_string()))
        .replace("{final}", if is_final { final_label.trim() } else { "" })
        .replace("{title}", title)
}

/// Collapses whitespace and drops separators left dangling by an empty placeholder,
/// e.g. "Game - Parte 3 - " or "Game () Parte 3".
fn tidy(s: &str) -> String {
    let mut out = s.split_whitespace().collect::<Vec<_>>().join(" ");
    for empty in ["()", "[]", "{}"] {
        out = out.replace(empty, "");
    }
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    out.trim_matches(|c: char| c.is_whitespace() || matches!(c, '-' | '|' | ':' | ',' | '·'))
        .to_string()
}

pub fn title_case(s: &str) -> String {
    s.split(' ')
        .map(|w| {
            let mut c = w.chars();
            c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + c.as_str())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Problems YouTube would reject or that look like template mistakes.
pub fn validate(title: &str, description: &str) -> Vec<String> {
    let mut issues = Vec::new();
    let tlen = title.chars().count();
    if title.trim().is_empty() {
        issues.push("title is empty".into());
    }
    if tlen > TITLE_MAX {
        issues.push(format!("title has {tlen} chars (max {TITLE_MAX})"));
    }
    let dlen = description.chars().count();
    if dlen > DESCRIPTION_MAX {
        issues.push(format!("description has {dlen} chars (max {DESCRIPTION_MAX})"));
    }
    if title.contains(['<', '>']) || description.contains(['<', '>']) {
        issues.push("YouTube does not allow < or >".into());
    }
    for (name, text) in [("title", title), ("description", description)] {
        if let Some(start) = text.find('{') {
            if text[start..].contains('}') {
                issues.push(format!("{name} has an unknown {{placeholder}}"));
            }
        }
    }
    issues
}

/// All series configs, stored as one JSON file in the output folder.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SeriesStore {
    pub series: BTreeMap<String, SeriesConfig>,
}

const STORE_FILE: &str = "series.json";

impl SeriesStore {
    pub fn load(output_dir: &Path) -> Self {
        std::fs::read(output_dir.join(STORE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, output_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(output_dir)?;
        std::fs::write(output_dir.join(STORE_FILE), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    pub fn get_or_default(&self, key: &str) -> SeriesConfig {
        self.series.get(key).cloned().unwrap_or_else(|| SeriesConfig::new_for(key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names() {
        assert_eq!(parse_name("samurai1.mkv"), ("samurai".into(), Some(1)));
        assert_eq!(parse_name("samurai 2.mkv"), ("samurai".into(), Some(2)));
        assert_eq!(parse_name("Samurai_3.mp4"), ("samurai".into(), Some(3)));
        assert_eq!(parse_name("Elden Ring parte 12.mkv"), ("elden ring".into(), Some(12)));
        assert_eq!(parse_name("elden ring - ep4.mkv"), ("elden ring".into(), Some(4)));
        assert_eq!(parse_name("hades #7.mkv"), ("hades".into(), Some(7)));
        assert_eq!(parse_name("deep 2.mkv"), ("deep".into(), Some(2)));
        assert_eq!(parse_name("intro.mkv"), ("intro".into(), None));
        assert_eq!(parse_name("2077.mkv"), ("2077".into(), None));
    }

    #[test]
    fn renders_titles() {
        let mut c = SeriesConfig { title_template: "Onimusha - Parte {n}".into(), ..Default::default() };
        assert_eq!(c.title(Some(3)), "Onimusha - Parte 3");
        c.final_part = Some(4);
        assert_eq!(c.title(Some(4)), "Onimusha - Parte 4 - FINAL");
        c.title_template = "Onimusha - Parte {n} ({final}) [Sem Comentários]".into();
        assert_eq!(c.title(Some(3)), "Onimusha - Parte 3 [Sem Comentários]");
        assert_eq!(c.title(Some(4)), "Onimusha - Parte 4 (FINAL) [Sem Comentários]");
    }

    #[test]
    fn renders_description() {
        let c = SeriesConfig {
            title_template: "Game {n}".into(),
            description_template: "{title}\nParte {n} da série.".into(),
            ..Default::default()
        };
        assert_eq!(c.description(Some(2)), "Game 2\nParte 2 da série.");
    }
}
