//! Read-only support for everything else through libarchive (our vendored static
//! build, see build.rs): ISO 9660, CAB, XAR/PKG, CPIO, AR/DEB, LHA/LZH,
//! RPM, WARC, plus .Z / .lz4 / .lzma / .lz compressed files.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_long, c_void},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Once},
};

use crate::{
    archive::{ArchiveInfo, ArchiveReader},
    entry::{Entry, EntryKind, Timestamp, normalize_name},
    error::{Error, Result},
    progress::Progress,
    sink::{EntrySink, Selection},
};

#[allow(non_camel_case_types)]
type la = c_void;
#[allow(non_camel_case_types)]
type la_entry = c_void;

const ARCHIVE_EOF: c_int = 1;
const ARCHIVE_OK: c_int = 0;
const ARCHIVE_WARN: c_int = -20;

const AE_IFMT: u32 = 0o170000;
const AE_IFREG: u32 = 0o100000;
const AE_IFDIR: u32 = 0o040000;
const AE_IFLNK: u32 = 0o120000;

// Linked from the static mx_archive library built by build.rs.
unsafe extern "C" {
    fn archive_read_new() -> *mut la;
    fn archive_read_support_filter_all(a: *mut la) -> c_int;
    fn archive_read_support_format_7zip(a: *mut la) -> c_int;
    fn archive_read_support_format_ar(a: *mut la) -> c_int;
    fn archive_read_support_format_cab(a: *mut la) -> c_int;
    fn archive_read_support_format_cpio(a: *mut la) -> c_int;
    fn archive_read_support_format_iso9660(a: *mut la) -> c_int;
    fn archive_read_support_format_lha(a: *mut la) -> c_int;
    fn archive_read_support_format_rar(a: *mut la) -> c_int;
    fn archive_read_support_format_rar5(a: *mut la) -> c_int;
    fn archive_read_support_format_tar(a: *mut la) -> c_int;
    fn archive_read_support_format_warc(a: *mut la) -> c_int;
    fn archive_read_support_format_xar(a: *mut la) -> c_int;
    fn archive_read_support_format_zip(a: *mut la) -> c_int;
    fn archive_read_support_format_raw(a: *mut la) -> c_int;
    fn archive_read_add_passphrase(a: *mut la, p: *const c_char) -> c_int;
    fn archive_read_open_filename(a: *mut la, f: *const c_char, block: usize) -> c_int;
    fn archive_read_next_header(a: *mut la, e: *mut *mut la_entry) -> c_int;
    fn archive_read_data_block(a: *mut la, buf: *mut *const c_void, size: *mut usize, offset: *mut i64) -> c_int;
    fn archive_read_data_skip(a: *mut la) -> c_int;
    fn archive_read_free(a: *mut la) -> c_int;
    fn archive_error_string(a: *mut la) -> *const c_char;
    fn archive_format_name(a: *mut la) -> *const c_char;
    fn archive_filter_count(a: *mut la) -> c_int;
    fn archive_filter_name(a: *mut la, n: c_int) -> *const c_char;

    fn archive_entry_pathname_utf8(e: *mut la_entry) -> *const c_char;
    fn archive_entry_pathname(e: *mut la_entry) -> *const c_char;
    fn archive_entry_size(e: *mut la_entry) -> i64;
    fn archive_entry_size_is_set(e: *mut la_entry) -> c_int;
    fn archive_entry_mtime(e: *mut la_entry) -> libc::time_t;
    fn archive_entry_mtime_nsec(e: *mut la_entry) -> c_long;
    fn archive_entry_mtime_is_set(e: *mut la_entry) -> c_int;
    fn archive_entry_filetype(e: *mut la_entry) -> libc::mode_t;
    fn archive_entry_perm(e: *mut la_entry) -> libc::mode_t;
    fn archive_entry_symlink_utf8(e: *mut la_entry) -> *const c_char;
    fn archive_entry_hardlink_utf8(e: *mut la_entry) -> *const c_char;
    fn archive_entry_is_encrypted(e: *mut la_entry) -> c_int;
}

fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        Some(unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned())
    }
}

struct Handle(*mut la);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            archive_read_free(self.0);
        }
    }
}

impl Handle {
    fn error(&self) -> String {
        cstr(unsafe { archive_error_string(self.0) }).unwrap_or_else(|| "unknown libarchive error".into())
    }

    fn to_error(&self, has_password: bool) -> Error {
        let msg = self.error();
        let lower = msg.to_ascii_lowercase();
        if lower.contains("passphrase") || lower.contains("password") || lower.contains("encrypt") {
            if has_password { Error::WrongPassword } else { Error::PasswordRequired }
        } else {
            Error::Archive(msg)
        }
    }
}

fn open_handle(path: &Path, password: Option<&str>, raw: bool) -> Result<Handle> {
    static LOCALE: Once = Once::new();
    LOCALE.call_once(|| unsafe {
        // Lets libarchive translate legacy file name encodings to UTF-8.
        libc::setlocale(libc::LC_CTYPE, c"UTF-8".as_ptr());
    });
    let a = unsafe { archive_read_new() };
    if a.is_null() {
        return Err(Error::Archive("libarchive: out of memory".into()));
    }
    let h = Handle(a);
    unsafe {
        archive_read_support_filter_all(a);
        if raw {
            archive_read_support_format_raw(a);
        } else {
            archive_read_support_format_7zip(a);
            archive_read_support_format_ar(a);
            archive_read_support_format_cab(a);
            archive_read_support_format_cpio(a);
            archive_read_support_format_iso9660(a);
            archive_read_support_format_lha(a);
            archive_read_support_format_rar(a);
            archive_read_support_format_rar5(a);
            archive_read_support_format_tar(a);
            archive_read_support_format_warc(a);
            archive_read_support_format_xar(a);
            archive_read_support_format_zip(a);
        }
        if let Some(pw) = password.and_then(|p| CString::new(p).ok()) {
            archive_read_add_passphrase(a, pw.as_ptr());
        }
    }
    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Archive("bad path".into()))?;
    let rc = unsafe { archive_read_open_filename(a, cpath.as_ptr(), 1 << 20) };
    if rc != ARCHIVE_OK {
        return Err(Error::Archive(h.error()));
    }
    Ok(h)
}

struct RawEntry {
    entry: Entry,
}

fn read_entry(e: *mut la_entry, raw_name: &str) -> RawEntry {
    unsafe {
        let name = cstr(archive_entry_pathname_utf8(e))
            .or_else(|| cstr(archive_entry_pathname(e)))
            .unwrap_or_default();
        let name = if name == "data" && !raw_name.is_empty() { raw_name.to_string() } else { name };
        let ftype = archive_entry_filetype(e) as u32 & AE_IFMT;
        let hard = cstr(archive_entry_hardlink_utf8(e));
        let kind = if hard.is_some() {
            EntryKind::Hardlink
        } else {
            match ftype {
                AE_IFDIR => EntryKind::Dir,
                AE_IFLNK => EntryKind::Symlink,
                _ => EntryKind::File,
            }
        };
        let link = match kind {
            EntryKind::Hardlink => hard.map(|h| normalize_name(&h, false)),
            EntryKind::Symlink => cstr(archive_entry_symlink_utf8(e)),
            _ => None,
        };
        let mtime = (archive_entry_mtime_is_set(e) != 0).then(|| Timestamp {
            secs: archive_entry_mtime(e),
            nanos: archive_entry_mtime_nsec(e).clamp(0, 999_999_999) as u32,
        });
        let size = if archive_entry_size_is_set(e) != 0 { archive_entry_size(e).max(0) as u64 } else { 0 };
        let perm = archive_entry_perm(e) as u32;
        RawEntry {
            entry: Entry {
                path: normalize_name(&name, false),
                kind,
                size,
                packed: None,
                mtime,
                mode: Some(perm | if ftype == 0 { AE_IFREG } else { ftype }),
                crc: None,
                encrypted: archive_entry_is_encrypted(e) > 0,
                method: None,
                link,
                index: 0,
            },
        }
    }
}

pub struct LaReader {
    info: ArchiveInfo,
    entries: Vec<Entry>,
    path: PathBuf,
    password: Option<String>,
    raw: bool,
    raw_name: String,
}

fn raw_name_for(path: &Path) -> String {
    path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "data".into())
}

fn format_label(h: &Handle) -> String {
    let mut name = cstr(unsafe { archive_format_name(h.0) }).unwrap_or_else(|| "archive".into());
    let filters = unsafe { archive_filter_count(h.0) };
    if filters > 1 {
        if let Some(f) = cstr(unsafe { archive_filter_name(h.0, 0) }) {
            name = format!("{name} + {f}");
        }
    }
    name
}

impl LaReader {
    pub fn open(path: &Path, password: Option<&str>) -> Result<LaReader> {
        match Self::scan(path, password, false) {
            Ok(r) => Ok(r),
            Err(e) if e.needs_password() => Err(e),
            Err(e) => {
                // A bare compressed stream (.Z, .lz4, .lzma, ...) holding one file.
                let r = Self::scan(path, password, true).map_err(|_| e)?;
                Ok(r)
            }
        }
    }

    fn scan(path: &Path, password: Option<&str>, raw: bool) -> Result<LaReader> {
        let h = open_handle(path, password, raw)?;
        if raw && unsafe { archive_filter_count(h.0) } <= 1 {
            return Err(Error::UnsupportedFormat);
        }
        let raw_name = raw_name_for(path);
        let mut entries = Vec::new();
        let mut has_encrypted = false;
        let mut format_name = String::new();
        loop {
            let mut e: *mut la_entry = std::ptr::null_mut();
            let rc = unsafe { archive_read_next_header(h.0, &mut e) };
            if rc == ARCHIVE_EOF {
                break;
            }
            if rc < ARCHIVE_WARN {
                if entries.is_empty() {
                    return Err(h.to_error(password.is_some()));
                }
                break;
            }
            if format_name.is_empty() {
                format_name = format_label(&h);
            }
            let mut raw_entry = read_entry(e, if raw { &raw_name } else { "" });
            raw_entry.entry.index = entries.len();
            has_encrypted |= raw_entry.entry.encrypted;
            if !raw_entry.entry.path.is_empty() {
                entries.push(raw_entry.entry);
            } else {
                // Keep positions aligned with the archive's own order.
                let mut placeholder = raw_entry.entry;
                placeholder.kind = EntryKind::Dir;
                entries.push(placeholder);
            }
            unsafe { archive_read_data_skip(h.0) };
        }
        if entries.is_empty() && !raw {
            return Err(Error::UnsupportedFormat);
        }
        let physical_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        Ok(LaReader {
            info: ArchiveInfo {
                path: path.to_path_buf(),
                format: Some(crate::format::Format::Other),
                format_name,
                physical_size,
                method: String::new(),
                solid: false,
                blocks: 0,
                encrypted_headers: false,
                has_encrypted,
                comment: None,
            },
            entries,
            path: path.to_path_buf(),
            password: password.map(str::to_string),
            raw,
            raw_name,
        })
    }
}

impl ArchiveReader for LaReader {
    fn info(&self) -> &ArchiveInfo {
        &self.info
    }

    fn entries(&self) -> &[Entry] {
        &self.entries
    }

    fn extract(
        &mut self,
        selection: &Selection,
        sink: &dyn EntrySink,
        progress: &Arc<Progress>,
        _threads: usize,
    ) -> Result<()> {
        let pw = self.password.as_deref();
        let h = open_handle(&self.path, pw, self.raw)?;
        let wanted = selection.count(self.entries.len());
        let mut done = 0;
        let mut pos = 0usize;
        while done < wanted {
            progress.checkpoint()?;
            let mut le: *mut la_entry = std::ptr::null_mut();
            let rc = unsafe { archive_read_next_header(h.0, &mut le) };
            if rc == ARCHIVE_EOF {
                break;
            }
            if rc < ARCHIVE_WARN {
                return Err(h.to_error(pw.is_some()));
            }
            let i = pos;
            pos += 1;
            if !selection.contains(i) {
                continue;
            }
            done += 1;
            let e = match self.entries.get(i) {
                Some(e) => e.clone(),
                None => read_entry(le, &self.raw_name).entry,
            };
            if e.path.is_empty() {
                continue;
            }
            match e.kind {
                EntryKind::Dir => sink.dir(&e)?,
                EntryKind::Symlink => sink.symlink(&e, e.link.as_deref().unwrap_or(""))?,
                EntryKind::Hardlink => sink.hardlink(&e, e.link.as_deref().unwrap_or(""))?,
                EntryKind::File => {
                    progress.set_current(&e.path);
                    if let Some(mut out) = sink.file(&e)? {
                        // Block API (zero-copy). Offsets are honoured for sparse entries;
                        // `archive_read_data()` is avoided because it keeps a stale offset
                        // across entries (xar reports a running archive total at EOF).
                        let mut failed = None;
                        let mut written = 0u64;
                        loop {
                            progress.checkpoint()?;
                            let mut ptr: *const c_void = std::ptr::null();
                            let mut size = 0usize;
                            let mut offset = 0i64;
                            let rc = unsafe { archive_read_data_block(h.0, &mut ptr, &mut size, &mut offset) };
                            if rc == ARCHIVE_EOF {
                                // A sparse file may end in a hole; never pad past the entry size.
                                let end = (offset.max(0) as u64).min(e.size);
                                if end > written {
                                    write_zeros(&mut *out, end - written).map_err(|err| Error::io_at(&e.path, err))?;
                                }
                                break;
                            }
                            if rc < ARCHIVE_WARN {
                                failed = Some(h.to_error(pw.is_some()));
                                break;
                            }
                            let offset = offset.max(0) as u64;
                            if offset > written {
                                write_zeros(&mut *out, offset - written).map_err(|err| Error::io_at(&e.path, err))?;
                                written = offset;
                            } else if offset < written {
                                failed = Some(Error::DataError("data blocks out of order".into()));
                                break;
                            }
                            if size > 0 && !ptr.is_null() {
                                let data = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
                                out.write_all(data).map_err(|err| Error::io_at(&e.path, err))?;
                                written += size as u64;
                                progress.add_bytes(size as u64);
                            }
                        }
                        match failed {
                            Some(err) if err.needs_password() => return Err(err),
                            Some(err) => {
                                progress.error(format!("{}: {err}", e.path));
                                drop(out);
                            }
                            None => out.finish()?,
                        }
                    } else {
                        progress.add_bytes(e.size);
                    }
                }
            }
            progress.add_files(1);
        }
        Ok(())
    }
}

fn write_zeros(out: &mut dyn std::io::Write, mut n: u64) -> std::io::Result<()> {
    static ZEROS: [u8; 64 * 1024] = [0; 64 * 1024];
    while n > 0 {
        let k = n.min(ZEROS.len() as u64) as usize;
        out.write_all(&ZEROS[..k])?;
        n -= k as u64;
    }
    Ok(())
}
