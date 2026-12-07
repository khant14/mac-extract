use std::{path::Path, sync::Arc, time::Duration};

use eframe::egui;
use mx_core::{Format, Timestamp};

pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

pub fn duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

pub fn date(t: Option<Timestamp>) -> String {
    let Some(t) = t else { return String::new() };
    let secs = t.secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// Extensions of formats read through libarchive (detected by content otherwise).
const OTHER_ARCHIVE_EXTS: &[&str] = &[
    "iso", "cab", "xar", "pkg", "cpio", "deb", "ar", "a", "rpm", "lha", "lzh", "z", "lz4", "lzma", "tlz", "warc",
    "jar", "apk", "ipa", "xpi", "cbz", "cbr", "cb7", "epub", "whl",
];

/// Whether a dropped or opened file should be browsed (rather than compressed).
pub fn looks_like_archive(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if Format::from_path_name(path).is_some() {
        return true;
    }
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if OTHER_ARCHIVE_EXTS.contains(&ext.as_str()) {
        return true;
    }
    matches!(mx_core::format::detect(path), Some(f) if f != Format::Other)
}

/// Default output name for compressing `inputs` into `format`.
pub fn default_output(inputs: &[std::path::PathBuf], format: Format) -> std::path::PathBuf {
    let first = &inputs[0];
    let dir = first.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = if inputs.len() == 1 {
        first.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Archive".into())
    } else {
        "Archive".into()
    };
    let mut out = dir.join(format!("{stem}.{}", format.extension()));
    let mut n = 2;
    while out.exists() {
        out = dir.join(format!("{stem} {n}.{}", format.extension()));
        n += 1;
    }
    out
}

/// egui's built-in fonts have no CJK, Thai, Arabic... glyphs; fall back to system fonts.
pub fn install_fonts(ctx: &egui::Context) {
    let candidates = [
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    ];
    let mut fonts = egui::FontDefinitions::default();
    let mut added = false;
    for (i, path) in candidates.iter().enumerate() {
        if let Ok(bytes) = std::fs::read(path) {
            let name = format!("system-fallback-{i}");
            fonts.font_data.insert(name.clone(), Arc::new(egui::FontData::from_owned(bytes)));
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.clone());
            }
            added = true;
        }
    }
    if added {
        ctx.set_fonts(fonts);
    }
}
