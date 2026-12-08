use std::{path::Path, time::Duration};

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

/// Finder-style date: "Today at 18:11", "Yesterday at 09:02", "7 Dec 2026 at 18:11".
pub fn finder_date(t: Option<Timestamp>) -> String {
    let Some(t) = t else { return "--".into() };
    let local = |secs: i64| {
        let secs = secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&secs, &mut tm) };
        tm
    };
    let tm = local(t.secs);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let today = local(now);
    let yesterday = local(now - 86_400);
    let same = |a: &libc::tm, b: &libc::tm| a.tm_year == b.tm_year && a.tm_yday == b.tm_yday;
    let time = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
    if same(&tm, &today) {
        format!("Today at {time}")
    } else if same(&tm, &yesterday) {
        format!("Yesterday at {time}")
    } else {
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        format!("{} {} {} at {time}", tm.tm_mday, MONTHS[tm.tm_mon.clamp(0, 11) as usize], tm.tm_year + 1900)
    }
}

/// A path with the home folder shown as "~".
pub fn tilde(p: &Path) -> String {
    let s = p.display().to_string();
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && s.starts_with(&home) => format!("~{}", &s[home.len()..]),
        _ => s,
    }
}

/// "About 5 seconds remaining", "About 2 minutes remaining".
pub fn remaining(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=4 => "Less than 5 seconds remaining".into(),
        5..=59 => format!("About {} seconds remaining", (s + 4) / 5 * 5),
        60..=119 => "About a minute remaining".into(),
        120..=3599 => format!("About {} minutes remaining", (s + 30) / 60),
        _ => format!("About {} hours remaining", (s + 1800) / 3600),
    }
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

/// Names of the first (or any) part of a multi-volume archive:
/// `x.part1.rar`, `x.7z.001`, `x.zip.001`, `x.r00`, `x.z01`.
pub fn is_multivolume(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let Some((stem, ext)) = name.rsplit_once('.') else { return false };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if ext == "rar" {
        return stem.rsplit_once('.').is_some_and(|(_, p)| p.strip_prefix("part").is_some_and(digits));
    }
    if digits(ext) && ext.len() == 3 {
        return true; // x.7z.001, x.zip.001, x.001
    }
    ext.len() == 3 && (ext.starts_with('r') || ext.starts_with('z')) && digits(&ext[1..]) // x.r00, x.z01
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multivolume_names() {
        for yes in ["a.part1.rar", "a.PART02.rar", "a.7z.001", "a.zip.001", "a.r00", "a.z01"] {
            assert!(is_multivolume(Path::new(yes)), "{yes}");
        }
        for no in ["a.rar", "a.zip", "a.7z", "part1.rar", "a.tar.zst", "a.zst"] {
            assert!(!is_multivolume(Path::new(no)), "{no}");
        }
    }
}
