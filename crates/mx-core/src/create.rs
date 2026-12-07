//! Creating archives: scanning inputs and dispatching to format writers.

use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    entry::Timestamp,
    error::{Error, Result},
    format::Format,
    formats,
    fsutil::{self, is_mac_junk_name},
    progress::{Phase, Progress},
};

#[derive(Clone, Debug)]
pub struct CreateOptions {
    pub format: Format,
    /// 0 = store, 1 = fastest ... 5 = normal ... 9 = ultra.
    pub level: u32,
    /// 0 = use all cores.
    pub threads: usize,
    pub password: Option<String>,
    /// 7z: also encrypt the file list.
    pub encrypt_names: bool,
    /// 7z: solid compression.
    pub solid: bool,
    /// Skip .DS_Store, ._* AppleDouble files, __MACOSX, .Spotlight-V100, ...
    pub exclude_mac_junk: bool,
    /// Archive the files symlinks point to instead of the links.
    pub follow_symlinks: bool,
}

impl Default for CreateOptions {
    fn default() -> Self {
        CreateOptions {
            format: Format::SevenZ,
            level: 5,
            threads: 0,
            password: None,
            encrypt_names: true,
            solid: true,
            exclude_mac_junk: true,
            follow_symlinks: false,
        }
    }
}

impl CreateOptions {
    pub fn effective_threads(&self) -> usize {
        if self.threads == 0 { fsutil::default_threads() } else { self.threads.clamp(1, 256) }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceKind {
    File,
    Dir,
    Symlink(String),
}

/// A file system object to be stored.
#[derive(Clone, Debug)]
pub struct SourceItem {
    pub path: PathBuf,
    /// Name inside the archive, `/` separated, no trailing slash.
    pub name: String,
    pub kind: SourceKind,
    pub size: u64,
    pub mtime: Option<Timestamp>,
    pub mode: u32,
}

impl SourceItem {
    /// Number of payload bytes this member carries.
    pub fn data_len(&self) -> u64 {
        match &self.kind {
            SourceKind::File => self.size,
            SourceKind::Symlink(t) => t.len() as u64,
            SourceKind::Dir => 0,
        }
    }
}

/// Member names are stored in Unicode NFC: macOS often hands out decomposed (NFD)
/// names, which look garbled or duplicated on Windows and Linux.
fn to_nfc(name: String) -> String {
    use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfc_quick};
    if name.is_ascii() || is_nfc_quick(name.chars()) == IsNormalized::Yes {
        name
    } else {
        name.nfc().collect()
    }
}

fn item_from(path: &Path, name: String, meta: &fs::Metadata) -> Result<Option<SourceItem>> {
    let name = to_nfc(name);
    let ft = meta.file_type();
    let kind = if ft.is_dir() {
        SourceKind::Dir
    } else if ft.is_file() {
        SourceKind::File
    } else if ft.is_symlink() {
        let target = fs::read_link(path).map_err(|e| Error::io_at(path, e))?;
        SourceKind::Symlink(target.to_string_lossy().into_owned())
    } else {
        // Sockets, FIFOs, devices: not archivable.
        return Ok(None);
    };
    Ok(Some(SourceItem {
        path: path.to_path_buf(),
        name,
        size: if ft.is_file() { meta.len() } else { 0 },
        mtime: meta.modified().ok().map(Timestamp::from_system),
        mode: meta.permissions().mode() & 0o7777,
        kind,
    }))
}

fn display_name(input: &Path) -> String {
    if let Some(n) = input.file_name() {
        return n.to_string_lossy().into_owned();
    }
    fs::canonicalize(input)
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "root".to_string())
}

/// Expand the user's inputs into archive members. Each input is stored under its own
/// name (like Finder's "Compress"), folders recursively.
pub fn collect_sources(
    inputs: &[PathBuf],
    opts: &CreateOptions,
    exclude: &[PathBuf],
    progress: &Progress,
) -> Result<Vec<SourceItem>> {
    let mut items = Vec::new();
    let exclude: Vec<PathBuf> = exclude.iter().filter_map(|p| absolute(p).ok()).collect();
    for input in inputs {
        progress.checkpoint()?;
        let meta = if opts.follow_symlinks { fs::metadata(input) } else { fs::symlink_metadata(input) }
            .map_err(|e| Error::io_at(input, e))?;
        let base = display_name(input);
        if !meta.is_dir() {
            if let Some(item) = item_from(input, base, &meta)? {
                items.push(item);
            }
            continue;
        }
        let walker = walkdir::WalkDir::new(input)
            .follow_links(opts.follow_symlinks)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0 || !(opts.exclude_mac_junk && is_mac_junk_name(&e.file_name().to_string_lossy()))
            });
        for dent in walker {
            progress.checkpoint()?;
            let dent = match dent {
                Ok(d) => d,
                Err(e) => {
                    progress.warn(format!("{e}"));
                    continue;
                }
            };
            let path = dent.path();
            if !exclude.is_empty() {
                if let Ok(abs) = absolute(path) {
                    if exclude.contains(&abs) {
                        continue;
                    }
                }
            }
            let rel = path.strip_prefix(input).unwrap_or(path);
            let mut name = base.clone();
            for comp in rel.components() {
                name.push('/');
                name.push_str(&comp.as_os_str().to_string_lossy());
            }
            let meta = match dent.metadata() {
                Ok(m) => m,
                Err(e) => {
                    progress.warn(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            if items.len() % 512 == 0 {
                progress.set_current(&name);
            }
            match item_from(path, name, &meta) {
                Ok(Some(item)) => items.push(item),
                Ok(None) => progress.warn(format!("{}: skipped special file", path.display())),
                Err(e) => progress.warn(e.to_string()),
            }
        }
    }
    Ok(items)
}

fn absolute(p: &Path) -> io::Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}

#[derive(Clone, Debug, Default)]
pub struct CreateStats {
    pub files: u64,
    pub input_bytes: u64,
    pub output_bytes: u64,
}

/// Create `output` from `inputs`. The archive is written to a temporary file next to
/// the destination and renamed into place only on success.
pub fn create_archive(
    output: &Path,
    inputs: &[PathBuf],
    opts: &CreateOptions,
    progress: &Arc<Progress>,
) -> Result<CreateStats> {
    fsutil::raise_fd_limit();
    progress.set_phase(Phase::Scanning);
    let output = absolute(output).map_err(|e| Error::io_at(output, e))?;
    let parent = output.parent().unwrap_or(Path::new("/")).to_path_buf();
    fs::create_dir_all(&parent).map_err(|e| Error::io_at(&parent, e))?;
    let file_name = output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = parent.join(format!(".{file_name}.mxtmp-{}", std::process::id()));

    let items = collect_sources(inputs, opts, &[output.clone(), tmp.clone()], progress)?;
    if items.is_empty() {
        return Err(Error::Unsupported("nothing to compress".into()));
    }
    if opts.format.is_single_stream() {
        let files: Vec<_> = items.iter().filter(|i| i.kind == SourceKind::File).collect();
        if items.len() != 1 || files.len() != 1 {
            return Err(Error::Unsupported(format!(
                "{} compresses a single file; use tar.{} to compress folders or several files",
                opts.format.name(),
                opts.format.name()
            )));
        }
    }
    if opts.password.as_deref().is_some_and(|p| !p.is_empty()) && !opts.format.supports_password() {
        return Err(Error::Unsupported(format!("{} archives do not support passwords", opts.format.name())));
    }

    let total: u64 = items.iter().map(|i| i.data_len()).sum();
    progress.set_totals(total, items.len() as u64);
    progress.set_phase(Phase::Compressing);

    let result = match opts.format {
        Format::SevenZ => formats::sevenz::write(&tmp, &items, opts, progress),
        Format::Zip => formats::zip_write::write(&tmp, &items, opts, progress),
        Format::Tar | Format::TarGz | Format::TarBz2 | Format::TarXz | Format::TarZst => {
            formats::tar::write(&tmp, &items, opts, progress)
        }
        Format::Gz | Format::Bz2 | Format::Xz | Format::Zst => {
            formats::single::write(&tmp, &items[0], opts, progress)
        }
        Format::Rar | Format::Other => Err(Error::Unsupported(format!(
            "creating {} archives is not supported",
            opts.format.name()
        ))),
    };

    match result {
        Ok(()) => {
            progress.checkpoint().inspect_err(|_| {
                let _ = fs::remove_file(&tmp);
            })?;
            fs::rename(&tmp, &output).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                Error::io_at(&output, e)
            })?;
            let output_bytes = fs::metadata(&output).map(|m| m.len()).unwrap_or(0);
            Ok(CreateStats {
                files: items.len() as u64,
                input_bytes: total,
                output_bytes,
            })
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(progress.map_err(e))
        }
    }
}

/// Streams one file for compression: opened lazily (so thousands of members never
/// hold thousands of descriptors), buffered, and capped at the size seen when
/// scanning so headers written up-front stay truthful.
pub struct FileSource {
    path: PathBuf,
    file: Option<io::BufReader<File>>,
    buffered: Option<io::Cursor<Vec<u8>>>,
    expected: u64,
    read: u64,
    progress: Arc<Progress>,
    count_progress: bool,
}

impl FileSource {
    pub fn new(item: &SourceItem, progress: &Arc<Progress>) -> FileSource {
        FileSource {
            path: item.path.clone(),
            file: None,
            buffered: None,
            expected: item.size,
            read: 0,
            progress: progress.clone(),
            count_progress: true,
        }
    }

    /// Don't report bytes to the progress counters (caller does it).
    pub fn quiet(mut self) -> Self {
        self.count_progress = false;
        self
    }
}

impl Read for FileSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.expected - self.read;
        if remaining == 0 {
            self.file = None;
            return Ok(0);
        }
        self.progress.io_checkpoint()?;
        if let Some(c) = self.buffered.as_mut() {
            let n = c.read(buf)?;
            self.read += n as u64;
            if self.count_progress {
                self.progress.add_bytes(n as u64);
            }
            if self.read == self.expected {
                self.buffered = None;
            }
            return Ok(n);
        }
        if self.file.is_none() {
            let f = File::open(&self.path)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", self.path.display())))?;
            let cap = (self.expected as usize).clamp(4096, 1 << 20);
            self.file = Some(io::BufReader::with_capacity(cap, f));
        }
        let want = buf.len().min(remaining.min(usize::MAX as u64) as usize);
        let n = self.file.as_mut().unwrap().read(&mut buf[..want])?;
        if n == 0 {
            self.file = None;
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{}: file shrank while being compressed", self.path.display()),
            ));
        }
        self.read += n as u64;
        if self.count_progress {
            self.progress.add_bytes(n as u64);
        }
        Ok(n)
    }
}

/// Unix uid/gid of the current user (stored in tar headers).
pub(crate) fn current_ids() -> (u64, u64) {
    unsafe { (libc::getuid() as u64, libc::getgid() as u64) }
}

/// Owner of a file, if it can be read.
pub(crate) fn _owner(meta: &fs::Metadata) -> (u32, u32) {
    (meta.uid(), meta.gid())
}

// ---------------------------------------------------------------------------
// Read-ahead for single-threaded consumers
// ---------------------------------------------------------------------------

/// Files up to this size are read ahead into memory.
pub(crate) const PREFETCH_MAX_FILE: u64 = 1 << 20;

/// Reads small files ahead of a sequential consumer on several I/O threads.
///
/// Stream compressors (tar.*, 7z solid blocks) take their input on one thread;
/// with thousands of small files that thread would otherwise spend most of its
/// time in open/read/close while the compression workers wait. `take` must be
/// called for exactly the scheduled items, in order.
pub(crate) struct Prefetch {
    rx: crossbeam_channel::Receiver<(usize, io::Result<Vec<u8>>)>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Prefetch {
    /// Schedule `order` (indices into `items`, small regular files only).
    pub(crate) fn start(items: Arc<Vec<SourceItem>>, order: Vec<usize>, io_threads: usize, progress: &Arc<Progress>) -> Prefetch {
        use std::sync::atomic::{AtomicBool, Ordering};
        // At most ~(128 + 32) MiB buffered, and far less for typical small files.
        let (tx, rx) = crossbeam_channel::bounded(128);
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let progress = progress.clone();
        std::thread::Builder::new()
            .name("mx-prefetch".into())
            .spawn(move || {
                let Ok(mut pool) = crate::pool::OrderedPool::new(io_threads.clamp(1, 8), 32) else { return };
                let mut queued = std::collections::VecDeque::new();
                let send = |idx: usize, r: io::Result<Vec<u8>>| tx.send((idx, r)).is_ok();
                for i in order {
                    if stop2.load(Ordering::Relaxed) || progress.is_cancelled() {
                        return;
                    }
                    let path = items[i].path.clone();
                    let size = items[i].size;
                    queued.push_back(i);
                    if let Some(r) = pool.submit(move || read_whole(&path, size)) {
                        if !send(queued.pop_front().unwrap(), r) {
                            return;
                        }
                    }
                }
                while let Some(r) = pool.pop() {
                    if !send(queued.pop_front().unwrap(), r) {
                        return;
                    }
                }
            })
            .expect("spawn prefetch thread");
        Prefetch { rx, stop }
    }

    /// The contents of scheduled item `idx` (blocks until read).
    pub(crate) fn take(&self, idx: usize) -> io::Result<Vec<u8>> {
        match self.rx.recv() {
            Ok((i, r)) if i == idx => r,
            Ok((i, _)) => Err(io::Error::other(format!("read-ahead out of order ({i} != {idx})"))),
            Err(_) => Err(io::Error::other("read-ahead stopped")),
        }
    }
}

impl Drop for Prefetch {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

fn read_whole(path: &Path, size: u64) -> io::Result<Vec<u8>> {
    let f = File::open(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    let mut buf = Vec::with_capacity(size as usize);
    f.take(size).read_to_end(&mut buf)?;
    if (buf.len() as u64) < size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{}: file shrank while being compressed", path.display()),
        ));
    }
    Ok(buf)
}

impl FileSource {
    /// A source whose contents were already read (by [`Prefetch`]).
    pub(crate) fn prefetched(item: &SourceItem, data: Vec<u8>, progress: &Arc<Progress>) -> FileSource {
        let mut f = FileSource::new(item, progress);
        f.buffered = Some(io::Cursor::new(data));
        f
    }
}
