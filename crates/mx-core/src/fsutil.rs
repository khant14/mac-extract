//! File system helpers: positional readers, safe paths, macOS metadata handling.

use std::{
    cell::RefCell,
    ffi::CString,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::{ffi::OsStrExt, fs::FileExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::progress::Progress;

/// A cheap-to-clone reader over a shared file using `pread`, so many threads can
/// read different parts of one archive concurrently without seeking a shared handle.
pub struct PReader {
    file: Arc<File>,
    len: u64,
    pos: u64,
    buf: Vec<u8>,
    buf_start: u64,
    buf_len: usize,
}

impl PReader {
    pub fn new(file: Arc<File>) -> io::Result<PReader> {
        let len = file.metadata()?.len();
        Ok(PReader::with_capacity(file, len, 64 * 1024))
    }

    pub fn open(path: &Path) -> io::Result<PReader> {
        PReader::new(Arc::new(File::open(path)?))
    }

    pub fn with_capacity(file: Arc<File>, len: u64, cap: usize) -> PReader {
        PReader {
            file,
            len,
            pos: 0,
            buf: vec![0; cap],
            buf_start: 0,
            buf_len: 0,
        }
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn file(&self) -> &Arc<File> {
        &self.file
    }
}

impl Clone for PReader {
    fn clone(&self) -> Self {
        PReader {
            file: self.file.clone(),
            len: self.len,
            pos: self.pos,
            buf: vec![0; self.buf.len()],
            buf_start: 0,
            buf_len: 0,
        }
    }
}

impl Read for PReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        // Serve from buffer.
        if self.pos >= self.buf_start && self.pos < self.buf_start + self.buf_len as u64 {
            let off = (self.pos - self.buf_start) as usize;
            let n = (self.buf_len - off).min(out.len());
            out[..n].copy_from_slice(&self.buf[off..off + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        // Large reads bypass the buffer.
        if out.len() >= self.buf.len() {
            let n = self.file.read_at(out, self.pos)?;
            self.pos += n as u64;
            return Ok(n);
        }
        let n = self.file.read_at(&mut self.buf, self.pos)?;
        self.buf_start = self.pos;
        self.buf_len = n;
        if n == 0 {
            return Ok(0);
        }
        let k = n.min(out.len());
        out[..k].copy_from_slice(&self.buf[..k]);
        self.pos += k as u64;
        Ok(k)
    }
}

impl Seek for PReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new = match pos {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.len as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

/// Map an archive member path to a relative path that can never escape the
/// destination: absolute prefixes are dropped and `..` cannot climb above the root.
pub fn safe_relative_path(name: &str) -> Option<PathBuf> {
    let mut parts: Vec<&str> = Vec::new();
    for comp in name.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            c => {
                if c.contains('\0') {
                    return None;
                }
                parts.push(c);
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut p = PathBuf::new();
    for c in parts {
        p.push(c);
    }
    Some(p)
}

/// AppleDouble side-car folders written by macOS Archive Utility.
pub fn is_macosx_sidecar(path: &str) -> bool {
    path == "__MACOSX" || path.starts_with("__MACOSX/")
}

/// Files macOS litters in folders that should not end up in archives.
pub fn is_mac_junk_name(name: &str) -> bool {
    matches!(
        name,
        ".DS_Store"
            | "__MACOSX"
            | ".Spotlight-V100"
            | ".fseventsd"
            | ".Trashes"
            | ".TemporaryItems"
            | ".DocumentRevisions-V100"
            | ".VolumeIcon.icns"
            | ".com.apple.timemachine.donotpresent"
    ) || name.starts_with("._")
}

fn cpath(path: &Path) -> Option<CString> {
    CString::new(path.as_os_str().as_bytes()).ok()
}

const QUARANTINE: &std::ffi::CStr = c"com.apple.quarantine";

/// Read the Gatekeeper quarantine attribute of a downloaded archive (if any).
pub fn get_quarantine(path: &Path) -> Option<Vec<u8>> {
    let c = cpath(path)?;
    unsafe {
        let size = libc::getxattr(c.as_ptr(), QUARANTINE.as_ptr(), std::ptr::null_mut(), 0, 0, 0);
        if size <= 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let n = libc::getxattr(
            c.as_ptr(),
            QUARANTINE.as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
            0,
        );
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        Some(buf)
    }
}

pub fn set_quarantine_fd(file: &File, value: &[u8]) {
    use std::os::fd::AsRawFd;
    unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            QUARANTINE.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        );
    }
}

pub fn set_quarantine_path(path: &Path, value: &[u8]) {
    if let Some(c) = cpath(path) {
        unsafe {
            libc::setxattr(
                c.as_ptr(),
                QUARANTINE.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_NOFOLLOW,
            );
        }
    }
}

/// Set times on a path without following symlinks.
pub fn set_times_nofollow(path: &Path, mtime: crate::entry::Timestamp) {
    let Some(c) = cpath(path) else { return };
    let ts = libc::timespec {
        tv_sec: mtime.secs as libc::time_t,
        tv_nsec: mtime.nanos as libc::c_long,
    };
    let times = [ts, ts];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW);
    }
}

thread_local! {
    static COPY_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0u8; 256 * 1024]);
}

/// Copy a stream while updating progress and honouring cancellation.
pub fn copy_stream(r: &mut dyn Read, w: &mut dyn Write, progress: &Progress) -> io::Result<u64> {
    COPY_BUF.with(|buf| {
        let mut buf = match buf.try_borrow_mut() {
            Ok(b) => b,
            Err(_) => return copy_stream_with(r, w, progress, &mut vec![0u8; 256 * 1024]),
        };
        copy_stream_with(r, w, progress, &mut buf)
    })
}

fn copy_stream_with(
    r: &mut dyn Read,
    w: &mut dyn Write,
    progress: &Progress,
    buf: &mut [u8],
) -> io::Result<u64> {
    let mut total = 0u64;
    loop {
        progress.io_checkpoint()?;
        let n = match r.read(buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        w.write_all(&buf[..n])?;
        progress.add_bytes(n as u64);
        total += n as u64;
    }
    Ok(total)
}

/// Read until `buf` is full or EOF; returns bytes read.
pub fn read_full(r: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// `name.ext` -> `name 2.ext`, `name 3.ext`, ... (Finder style) until unused.
pub fn unique_path(path: &Path) -> PathBuf {
    if std::fs::symlink_metadata(path).is_err() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let file_name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    // Keep compound archive extensions together: "x.tar.gz" -> "x 2.tar.gz".
    let (stem, ext) = split_name_ext(&file_name);
    for i in 2..100_000 {
        let candidate = parent.join(format!("{stem} {i}{ext}"));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Split a file name into (stem, extension-with-dot), treating `.tar.*` as one extension.
pub fn split_name_ext(name: &str) -> (&str, &str) {
    let lower = name.to_ascii_lowercase();
    for compound in [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.zstd", ".tar.lz4"] {
        if lower.ends_with(compound) && name.len() > compound.len() {
            let at = name.len() - compound.len();
            return (&name[..at], &name[at..]);
        }
    }
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// Physical memory in bytes.
/// Memory compression workers may use together: a quarter of RAM, so a desktop
/// app compressing in the background never pushes the Mac into swap.
pub fn encoder_memory_budget() -> u64 {
    physical_memory() / 4
}

/// lzma-rust2's parallel LZMA2/XZ decoders reserve ~1.1 GB as soon as they use
/// more than one thread; only do that on Macs with 16 GB of RAM or more.
pub fn lzma_decode_threads(threads: usize) -> usize {
    if physical_memory() >= 16 << 30 { threads.max(1) } else { 1 }
}

pub fn physical_memory() -> u64 {
    let mut mem: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let name = c"hw.memsize";
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut mem as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc == 0 && mem > 0 { mem } else { 8 << 30 }
}

pub fn default_threads() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4)
}

/// Raise the soft open-file limit (GUI apps start with 256).
pub fn raise_fd_limit() {
    unsafe {
        let mut rl: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) == 0 {
            let want = rl.rlim_max.min(10_240);
            if rl.rlim_cur < want {
                rl.rlim_cur = want;
                libc::setrlimit(libc::RLIMIT_NOFILE, &rl);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn apple_double_names() {
        use super::apple_double_target as t;
        assert_eq!(t("__MACOSX/a/b/._c.txt"), Some(("a/b/c.txt".into(), true)));
        assert_eq!(t("__MACOSX/._top"), Some(("top".into(), true)));
        assert_eq!(t("dir/._x"), Some(("dir/x".into(), false)));
        assert_eq!(t("._x"), Some(("x".into(), false)));
        assert_eq!(t("dir/._"), None);
        assert_eq!(t("dir/._.."), None);
        assert_eq!(t("dir/x"), None);
        assert_eq!(t("__MACOSX/a"), None);
    }

    use super::*;

    #[test]
    fn sanitize() {
        assert_eq!(safe_relative_path("/etc/passwd"), Some(PathBuf::from("etc/passwd")));
        assert_eq!(safe_relative_path("../../x"), Some(PathBuf::from("x")));
        assert_eq!(safe_relative_path("a/../../b/c"), Some(PathBuf::from("b/c")));
        assert_eq!(safe_relative_path("a/./b//c"), Some(PathBuf::from("a/b/c")));
        assert_eq!(safe_relative_path(".."), None);
        assert_eq!(safe_relative_path(""), None);
    }

    #[test]
    fn name_ext() {
        assert_eq!(split_name_ext("a.tar.gz"), ("a", ".tar.gz"));
        assert_eq!(split_name_ext("a.zip"), ("a", ".zip"));
        assert_eq!(split_name_ext(".hidden"), (".hidden", ""));
        assert_eq!(split_name_ext("noext"), ("noext", ""));
    }
}

/// The process umask (read once; `umask(2)` can only be read by setting it).
pub fn umask() -> u32 {
    static MASK: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MASK.get_or_init(|| unsafe {
        let m = libc::umask(0o022);
        libc::umask(m);
        m as u32
    })
}

/// For an AppleDouble sidecar member (`__MACOSX/dir/._name` or `dir/._name`): the
/// member it describes and whether the sidecar lives under `__MACOSX/`.
pub fn apple_double_target(member: &str) -> Option<(String, bool)> {
    let (rest, in_macosx) = match member.strip_prefix("__MACOSX/") {
        Some(r) => (r, true),
        None => (member, false),
    };
    let (parent, name) = match rest.rsplit_once('/') {
        Some((p, n)) => (Some(p), n),
        None => (None, rest),
    };
    let base = name.strip_prefix("._").filter(|b| !b.is_empty() && *b != "." && *b != "..")?;
    let target = match parent {
        Some(p) if !p.is_empty() => format!("{p}/{base}"),
        _ => base.to_string(),
    };
    Some((target, in_macosx))
}

/// AppleDouble v2 header (as written by copyfile/Archive Utility/bsdtar).
pub fn is_apple_double(head: &[u8]) -> bool {
    head.len() >= 8 && head[..4] == [0x00, 0x05, 0x16, 0x07] && head[4..8] == [0x00, 0x02, 0x00, 0x00]
}

const COPYFILE_XATTR: u32 = 1 << 2;
const COPYFILE_NOFOLLOW: u32 = (1 << 18) | (1 << 19);
const COPYFILE_UNPACK: u32 = 1 << 23;

unsafe extern "C" {
    fn copyfile(
        from: *const std::ffi::c_char,
        to: *const std::ffi::c_char,
        state: *mut std::ffi::c_void,
        flags: u32,
    ) -> std::ffi::c_int;
}

/// Merge an AppleDouble file's extended attributes (Finder info, tags, resource
/// fork) into `target`. ACLs are deliberately never applied: a crafted archive
/// could use one to stop the quarantine attribute from being written.
pub fn unpack_apple_double(sidecar: &Path, target: &Path) -> io::Result<()> {
    let from = cpath(sidecar).ok_or_else(|| io::Error::other("bad path"))?;
    let to = cpath(target).ok_or_else(|| io::Error::other("bad path"))?;
    let rc = unsafe {
        copyfile(
            from.as_ptr(),
            to.as_ptr(),
            std::ptr::null_mut(),
            COPYFILE_UNPACK | COPYFILE_XATTR | COPYFILE_NOFOLLOW,
        )
    };
    if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}
