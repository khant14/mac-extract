//! Format-neutral description of an archive member.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Hardlink,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

/// Seconds between 1601-01-01 (NT epoch) and 1970-01-01.
const NT_UNIX_DIFF_SECS: i64 = 11_644_473_600;

impl Timestamp {
    pub fn from_unix(secs: i64) -> Timestamp {
        Timestamp { secs, nanos: 0 }
    }

    pub fn from_system(t: SystemTime) -> Timestamp {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => Timestamp {
                secs: d.as_secs() as i64,
                nanos: d.subsec_nanos(),
            },
            Err(e) => {
                let d = e.duration();
                let mut secs = -(d.as_secs() as i64);
                let mut nanos = d.subsec_nanos();
                if nanos > 0 {
                    secs -= 1;
                    nanos = 1_000_000_000 - nanos;
                }
                Timestamp { secs, nanos }
            }
        }
    }

    pub fn to_system(self) -> SystemTime {
        if self.secs >= 0 {
            UNIX_EPOCH + Duration::new(self.secs as u64, self.nanos)
        } else {
            UNIX_EPOCH - Duration::from_secs(self.secs.unsigned_abs()) + Duration::from_nanos(self.nanos as u64)
        }
    }

    /// From Windows FILETIME (100 ns ticks since 1601).
    pub fn from_nt(ticks: u64) -> Option<Timestamp> {
        if ticks == 0 {
            return None;
        }
        let secs = (ticks / 10_000_000) as i64 - NT_UNIX_DIFF_SECS;
        let nanos = ((ticks % 10_000_000) * 100) as u32;
        Some(Timestamp { secs, nanos })
    }

    pub fn to_nt(self) -> u64 {
        let secs = self.secs + NT_UNIX_DIFF_SECS;
        if secs < 0 {
            return 0;
        }
        secs as u64 * 10_000_000 + (self.nanos / 100) as u64
    }

    /// MS-DOS date/time fields are expressed in local time.
    pub fn from_dos(date: u16, time: u16) -> Option<Timestamp> {
        if date == 0 {
            return None;
        }
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = ((date >> 9) & 0x7f) as i32 + 80;
        tm.tm_mon = ((date >> 5) & 0x0f) as i32 - 1;
        tm.tm_mday = (date & 0x1f) as i32;
        tm.tm_hour = ((time >> 11) & 0x1f) as i32;
        tm.tm_min = ((time >> 5) & 0x3f) as i32;
        tm.tm_sec = ((time & 0x1f) * 2) as i32;
        tm.tm_isdst = -1;
        let t = unsafe { libc::mktime(&mut tm) };
        if t == -1 { None } else { Some(Timestamp::from_unix(t)) }
    }

    pub fn to_dos(self) -> (u16, u16) {
        let t: libc::time_t = self.secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() || tm.tm_year < 80 {
            return ((1 << 5) | 1, 0); // 1980-01-01 00:00:00
        }
        if tm.tm_year > 207 {
            return ((127 << 9) | (12 << 5) | 31, (23 << 11) | (59 << 5) | 29);
        }
        let date = (((tm.tm_year - 80) as u16) << 9) | (((tm.tm_mon + 1) as u16) << 5) | tm.tm_mday as u16;
        let time = ((tm.tm_hour as u16) << 11) | ((tm.tm_min as u16) << 5) | ((tm.tm_sec / 2) as u16);
        (date, time)
    }
}

/// A single item inside an archive.
#[derive(Clone, Debug)]
pub struct Entry {
    /// Relative path using `/` separators, without leading or trailing slashes.
    pub path: String,
    pub kind: EntryKind,
    /// Uncompressed size in bytes.
    pub size: u64,
    /// Compressed size, when the format records it per entry.
    pub packed: Option<u64>,
    pub mtime: Option<Timestamp>,
    /// Unix permission bits (and file type bits when known).
    pub mode: Option<u32>,
    pub crc: Option<u32>,
    pub encrypted: bool,
    pub method: Option<String>,
    /// Target for symbolic and hard links (when known without reading data).
    pub link: Option<String>,
    /// Native index inside the archive (meaning depends on the reader).
    pub index: usize,
}

impl Entry {
    pub fn new(path: String, kind: EntryKind) -> Entry {
        Entry {
            path,
            kind,
            size: 0,
            packed: None,
            mtime: None,
            mode: None,
            crc: None,
            encrypted: false,
            method: None,
            link: None,
            index: 0,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Dir
    }

    pub fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }
}

/// Normalize an archive member name to `a/b/c` form. Backslashes are only treated as
/// separators when `backslash_is_separator` is set (archives made on Windows).
pub fn normalize_name(raw: &str, backslash_is_separator: bool) -> String {
    let mut out = String::with_capacity(raw.len());
    let replaced;
    let raw = if backslash_is_separator && raw.contains('\\') {
        replaced = raw.replace('\\', "/");
        replaced.as_str()
    } else {
        raw
    };
    for comp in raw.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if !out.is_empty() {
            out.push('/');
        }
        out.push_str(comp);
    }
    out
}

pub const S_IFMT: u32 = 0o170000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nt_roundtrip() {
        let t = Timestamp { secs: 1_700_000_000, nanos: 123_456_700 };
        assert_eq!(Timestamp::from_nt(t.to_nt()), Some(t));
    }

    #[test]
    fn dos_roundtrip() {
        let t = Timestamp::from_unix(1_700_000_000);
        let (d, tm) = t.to_dos();
        let back = Timestamp::from_dos(d, tm).unwrap();
        assert!((back.secs - t.secs).abs() <= 2);
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_name("/a//b/./c/", false), "a/b/c");
        assert_eq!(normalize_name("a\\b", true), "a/b");
        assert_eq!(normalize_name("a\\b", false), "a\\b");
    }
}
