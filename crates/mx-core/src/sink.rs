//! Destinations for extracted data: the file system (`DiskSink`) or nowhere (`TestSink`).
//!
//! Safety rules enforced here, independent of the archive format:
//! * member paths are made relative and cannot climb out of the destination;
//! * symbolic and hard links are created only after every regular file, and never
//!   through a link created by the same extraction, so a crafted archive cannot use
//!   a link to write outside the destination;
//! * existing files are replaced by unlinking first (never written through a symlink);
//! * set-uid/set-gid/sticky bits are dropped.

use std::{
    collections::HashSet,
    fs::{self, File, FileTimes, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use crate::{
    entry::{Entry, Timestamp},
    error::{Error, Result},
    fsutil::{self, safe_relative_path},
    progress::Progress,
};

/// Receives extracted members. Implementations must be usable from many threads.
pub trait EntrySink: Sync {
    fn dir(&self, entry: &Entry) -> Result<()>;
    /// Returns `None` when the member should be skipped.
    fn file(&self, entry: &Entry) -> Result<Option<Box<dyn FileOut + '_>>>;
    fn symlink(&self, entry: &Entry, target: &str) -> Result<()>;
    /// `target` is the archive path of the member this link points to.
    fn hardlink(&self, entry: &Entry, target: &str) -> Result<()>;
    fn finish(&self) -> Result<()>;
}

pub trait FileOut: Write {
    fn finish(self: Box<Self>) -> Result<()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverwriteMode {
    Ask,
    Overwrite,
    Skip,
    /// Keep the existing file and give the new one a unique name.
    Rename,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverwriteAnswer {
    Yes,
    YesToAll,
    No,
    NoToAll,
    Rename,
    RenameAll,
    Cancel,
}

/// Asked (from a worker thread) when a file already exists in `Ask` mode.
pub trait OverwritePrompt: Send + Sync {
    fn ask(&self, existing: &Path, entry: &Entry) -> OverwriteAnswer;
}

#[derive(Clone, Debug)]
pub struct ExtractOptions {
    pub overwrite: OverwriteMode,
    /// Ignore stored folders (7-Zip "e" command).
    pub flatten: bool,
    /// Archive folder to treat as the root (e.g. the folder being browsed in the GUI).
    pub strip_prefix: Option<String>,
    pub preserve_permissions: bool,
    pub preserve_times: bool,
    /// Copy the archive's `com.apple.quarantine` attribute to extracted items.
    pub propagate_quarantine: bool,
    /// Skip `__MACOSX/` AppleDouble side-car entries.
    pub skip_macosx: bool,
    pub threads: usize,
}

impl Default for ExtractOptions {
    fn default() -> Self {
        ExtractOptions {
            overwrite: OverwriteMode::Ask,
            flatten: false,
            strip_prefix: None,
            preserve_permissions: true,
            preserve_times: true,
            propagate_quarantine: true,
            skip_macosx: true,
            threads: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Overwrite,
    Skip,
    Rename,
}

struct DeferredDir {
    path: PathBuf,
    mtime: Option<Timestamp>,
    mode: Option<u32>,
}

/// An AppleDouble sidecar spilled to a temp file, merged into its target at the end.
struct Sidecar {
    target_rel: PathBuf,
    /// Where the member goes as a plain file if it isn't metadata for an extracted
    /// item (`None` for `__MACOSX/` members, which are then dropped).
    own_rel: Option<PathBuf>,
    entry: Entry,
    tmp: PathBuf,
}

/// Sidecars larger than this are extracted as ordinary files.
const SIDECAR_MAX: u64 = 64 << 20;

struct DeferredLink {
    rel: PathBuf,
    target: String,
    mtime: Option<Timestamp>,
    hard: bool,
}

pub struct DiskSink {
    root: PathBuf,
    opts: ExtractOptions,
    prompt: Option<Arc<dyn OverwritePrompt>>,
    sticky: Mutex<Option<Action>>,
    quarantine: Option<Vec<u8>>,
    dirs_made: Mutex<HashSet<PathBuf>>,
    deferred_dirs: Mutex<Vec<DeferredDir>>,
    deferred_links: Mutex<Vec<DeferredLink>>,
    progress: Arc<Progress>,
    /// Files actually written (for reporting / opening).
    written: Mutex<Vec<PathBuf>>,
    record_written: bool,
    sidecars: Mutex<Vec<Sidecar>>,
    sidecar_seq: AtomicUsize,
    meta_dir: OnceLock<Option<PathBuf>>,
}

impl DiskSink {
    pub fn new(
        root: &Path,
        opts: ExtractOptions,
        archive_path: Option<&Path>,
        prompt: Option<Arc<dyn OverwritePrompt>>,
        progress: Arc<Progress>,
    ) -> Result<DiskSink> {
        fs::create_dir_all(root).map_err(|e| Error::io_at(root, e))?;
        let root = fs::canonicalize(root).map_err(|e| Error::io_at(root, e))?;
        let quarantine = if opts.propagate_quarantine {
            archive_path.and_then(fsutil::get_quarantine)
        } else {
            None
        };
        let mut dirs = HashSet::new();
        dirs.insert(root.clone());
        Ok(DiskSink {
            root,
            opts,
            prompt,
            sticky: Mutex::new(None),
            quarantine,
            dirs_made: Mutex::new(dirs),
            deferred_dirs: Mutex::new(Vec::new()),
            deferred_links: Mutex::new(Vec::new()),
            progress,
            written: Mutex::new(Vec::new()),
            record_written: false,
            sidecars: Mutex::new(Vec::new()),
            sidecar_seq: AtomicUsize::new(0),
            meta_dir: OnceLock::new(),
        })
    }

    /// Remember the paths of written files (used by the GUI to open a single extracted file).
    pub fn record_written(mut self) -> Self {
        self.record_written = true;
        self
    }

    pub fn written(&self) -> Vec<PathBuf> {
        self.written.lock().map(|w| w.clone()).unwrap_or_default()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Archive member path -> relative destination path (None = skip member).
    fn rel_path(&self, member: &str) -> Option<PathBuf> {
        if self.opts.skip_macosx && fsutil::is_macosx_sidecar(member) {
            return None;
        }
        let mut name = member;
        if let Some(prefix) = self.opts.strip_prefix.as_deref().filter(|p| !p.is_empty()) {
            let prefix = prefix.trim_end_matches('/');
            name = name.strip_prefix(prefix)?.strip_prefix('/')?;
        }
        if self.opts.flatten {
            name = name.rsplit('/').next().unwrap_or(name);
        }
        safe_relative_path(name)
    }

    fn ensure_dir(&self, dir: &Path) -> Result<()> {
        if let Ok(made) = self.dirs_made.lock() {
            if made.contains(dir) {
                return Ok(());
            }
        }
        match fs::create_dir_all(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
            Err(e) => return Err(Error::io_at(dir, e)),
        }
        if let Ok(mut made) = self.dirs_made.lock() {
            // Record every ancestor so later lookups are cheap.
            let mut cur = Some(dir);
            while let Some(d) = cur {
                if d == self.root || !made.insert(d.to_path_buf()) {
                    break;
                }
                cur = d.parent();
            }
        }
        Ok(())
    }

    fn decide(&self, existing: &Path, entry: &Entry) -> Result<Action> {
        match self.opts.overwrite {
            OverwriteMode::Overwrite => Ok(Action::Overwrite),
            OverwriteMode::Skip => Ok(Action::Skip),
            OverwriteMode::Rename => Ok(Action::Rename),
            OverwriteMode::Ask => {
                // Holding the lock serializes prompts: one question at a time.
                let mut sticky = self.sticky.lock().map_err(|_| Error::archive("lock poisoned"))?;
                if let Some(a) = *sticky {
                    return Ok(a);
                }
                self.progress.checkpoint()?;
                let Some(prompt) = &self.prompt else {
                    return Ok(Action::Skip);
                };
                Ok(match prompt.ask(existing, entry) {
                    OverwriteAnswer::Yes => Action::Overwrite,
                    OverwriteAnswer::YesToAll => {
                        *sticky = Some(Action::Overwrite);
                        Action::Overwrite
                    }
                    OverwriteAnswer::No => Action::Skip,
                    OverwriteAnswer::NoToAll => {
                        *sticky = Some(Action::Skip);
                        Action::Skip
                    }
                    OverwriteAnswer::Rename => Action::Rename,
                    OverwriteAnswer::RenameAll => {
                        *sticky = Some(Action::Rename);
                        Action::Rename
                    }
                    OverwriteAnswer::Cancel => {
                        self.progress.cancel();
                        return Err(Error::Cancelled);
                    }
                })
            }
        }
    }

    /// Create a new file at `path`, resolving conflicts per policy.
    fn create_file(&self, mut path: PathBuf, entry: &Entry) -> Result<Option<(File, PathBuf)>> {
        let mut replaced = false;
        loop {
            let res = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o666)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path);
            match res {
                Ok(f) => return Ok(Some((f, path))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && !replaced => {
                    let meta = fs::symlink_metadata(&path).map_err(|e| Error::io_at(&path, e))?;
                    match self.decide(&path, entry)? {
                        Action::Skip => return Ok(None),
                        Action::Rename => {
                            path = fsutil::unique_path(&path);
                        }
                        Action::Overwrite => {
                            if meta.is_dir() {
                                self.progress
                                    .warn(format!("{}: a folder with this name already exists", path.display()));
                                return Ok(None);
                            }
                            fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
                            replaced = true;
                        }
                    }
                }
                Err(e) => return Err(Error::io_at(&path, e)),
            }
        }
    }

    /// True if any existing component between root and `rel`'s parent is a symlink.
    fn crosses_symlink(&self, rel: &Path) -> bool {
        let mut cur = self.root.clone();
        let comps: Vec<_> = rel.components().collect();
        for comp in &comps[..comps.len().saturating_sub(1)] {
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(m) if m.file_type().is_symlink() => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    }

    fn apply_link(&self, link: &DeferredLink) -> Result<()> {
        if self.crosses_symlink(&link.rel) {
            self.progress.warn(format!(
                "{}: skipped, its folder is a symbolic link",
                link.rel.display()
            ));
            return Ok(());
        }
        let mut path = self.root.join(&link.rel);
        if let Some(parent) = path.parent() {
            self.ensure_dir(parent)?;
        }
        if let Ok(meta) = fs::symlink_metadata(&path) {
            let probe = Entry::new(link.rel.to_string_lossy().into_owned(), crate::entry::EntryKind::Symlink);
            match self.decide(&path, &probe)? {
                Action::Skip => return Ok(()),
                Action::Rename => path = fsutil::unique_path(&path),
                Action::Overwrite => {
                    if meta.is_dir() {
                        self.progress
                            .warn(format!("{}: a folder with this name already exists", path.display()));
                        return Ok(());
                    }
                    fs::remove_file(&path).map_err(|e| Error::io_at(&path, e))?;
                }
            }
        }
        if link.hard {
            let Some(target_rel) = self.rel_path(&link.target) else {
                self.progress.warn(format!("{}: hard link target is outside the selection", path.display()));
                return Ok(());
            };
            if self.crosses_symlink(&target_rel) {
                self.progress.warn(format!("{}: unsafe hard link target", path.display()));
                return Ok(());
            }
            let target = self.root.join(target_rel);
            match fs::symlink_metadata(&target) {
                Ok(m) if m.is_file() => {}
                _ => {
                    self.progress.warn(format!("{}: hard link target is missing", path.display()));
                    return Ok(());
                }
            }
            fs::hard_link(&target, &path).map_err(|e| Error::io_at(&path, e))?;
        } else {
            std::os::unix::fs::symlink(&link.target, &path).map_err(|e| Error::io_at(&path, e))?;
            if self.opts.preserve_times {
                if let Some(t) = link.mtime {
                    fsutil::set_times_nofollow(&path, t);
                }
            }
            if let Some(q) = &self.quarantine {
                fsutil::set_quarantine_path(&path, q);
            }
        }
        if self.record_written {
            if let Ok(mut w) = self.written.lock() {
                w.push(path);
            }
        }
        Ok(())
    }

    /// Private temp folder for AppleDouble sidecars (created on first use).
    fn meta_dir(&self) -> Option<&Path> {
        self.meta_dir
            .get_or_init(|| {
                static SEQ: AtomicUsize = AtomicUsize::new(0);
                let dir = std::env::temp_dir().join(format!(
                    "mx-meta-{}-{}",
                    std::process::id(),
                    SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                fs::DirBuilder::new().mode(0o700).create(&dir).ok().map(|_| dir)
            })
            .as_deref()
    }

    /// Open a regular file for `entry` at `rel`.
    fn open_plain(&self, rel: PathBuf, entry: &Entry) -> Result<Option<Box<dyn FileOut + '_>>> {
        let path = self.root.join(&rel);
        if let Some(parent) = path.parent() {
            if let Err(e) = self.ensure_dir(parent) {
                self.progress.warn(e.to_string());
                return Ok(None);
            }
        }
        let Some((file, path)) = self.create_file(path, entry)? else { return Ok(None) };
        Ok(Some(Box::new(DiskFile {
            sink: self,
            file: Some(file),
            path,
            mtime: entry.mtime,
            mode: self.file_mode(entry),
        })))
    }

    /// Merge a sidecar into the item it describes, Archive Utility style; if there is
    /// no such item (or it isn't AppleDouble data) a `._name` member becomes a file.
    fn apply_sidecar(&self, sc: &Sidecar) -> Result<()> {
        let target = self.root.join(&sc.target_rel);
        let mut head = [0u8; 8];
        let valid = File::open(&sc.tmp).and_then(|mut f| f.read_exact(&mut head)).is_ok()
            && fsutil::is_apple_double(&head);
        if valid && !self.crosses_symlink(&sc.target_rel) {
            if let Ok(meta) = fs::symlink_metadata(&target) {
                // Extended attributes can't be written to a read-only file.
                let mode = meta.permissions().mode();
                let locked = meta.is_file() && mode & 0o200 == 0;
                if locked {
                    let _ = fs::set_permissions(&target, Permissions::from_mode(mode | 0o200));
                }
                let res = fsutil::unpack_apple_double(&sc.tmp, &target);
                if let Ok(m) = meta.modified() {
                    fsutil::set_times_nofollow(&target, Timestamp::from_system(m));
                }
                // The archive's own quarantine always wins over one carried in metadata.
                if let Some(q) = &self.quarantine {
                    fsutil::set_quarantine_path(&target, q);
                }
                if locked {
                    let _ = fs::set_permissions(&target, Permissions::from_mode(mode));
                }
                match res {
                    Ok(()) => return Ok(()),
                    Err(e) => self.progress.warn(format!("{}: Mac metadata not restored: {e}", target.display())),
                }
                return Ok(());
            }
        }
        if let Some(own) = &sc.own_rel {
            let mut src = File::open(&sc.tmp).map_err(|e| Error::io_at(&sc.tmp, e))?;
            if let Some(mut out) = self.open_plain(own.clone(), &sc.entry)? {
                io::copy(&mut src, &mut out).map_err(|e| Error::io_at(own, e))?;
                out.finish()?;
            }
        }
        Ok(())
    }

    fn file_mode(&self, entry: &Entry) -> Option<u32> {
        if !self.opts.preserve_permissions {
            return None;
        }
        // rwx bits only (never setuid/setgid/sticky), filtered by the umask like tar does.
        entry.mode.map(|m| m & 0o777 & !fsutil::umask())
    }
}

pub struct DiskFile<'a> {
    sink: &'a DiskSink,
    file: Option<File>,
    path: PathBuf,
    mtime: Option<Timestamp>,
    mode: Option<u32>,
}

impl Write for DiskFile<'_> {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.as_mut().expect("file open").write(buf)
    }

    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.file.as_mut().expect("file open").write_all(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl FileOut for DiskFile<'_> {
    fn finish(mut self: Box<Self>) -> Result<()> {
        let file = self.file.take().expect("file open");
        if self.sink.opts.preserve_times {
            if let Some(t) = self.mtime {
                let st = t.to_system();
                let _ = file.set_times(FileTimes::new().set_modified(st).set_accessed(st));
            }
        }
        // Quarantine before chmod: a read-only file can't take new attributes.
        if let Some(q) = &self.sink.quarantine {
            fsutil::set_quarantine_fd(&file, q);
        }
        // Files are created 0666 & !umask; only differing modes need a chmod.
        if let Some(mode) = self.mode.filter(|&m| m != 0o666 & !fsutil::umask()) {
            let _ = file.set_permissions(Permissions::from_mode(mode));
        }
        drop(file);
        if self.sink.record_written {
            if let Ok(mut w) = self.sink.written.lock() {
                w.push(self.path.clone());
            }
        }
        Ok(())
    }
}

impl Drop for DiskFile<'_> {
    fn drop(&mut self) {
        // Not finished: extraction failed or was cancelled. Don't leave a truncated file.
        if self.file.take().is_some() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct SidecarOut<'a> {
    sink: &'a DiskSink,
    file: Option<File>,
    sidecar: Option<Sidecar>,
}

impl Write for SidecarOut<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.as_mut().expect("open").write(buf)
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.file.as_mut().expect("open").write_all(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl FileOut for SidecarOut<'_> {
    fn finish(mut self: Box<Self>) -> Result<()> {
        drop(self.file.take());
        if let (Some(sc), Ok(mut list)) = (self.sidecar.take(), self.sink.sidecars.lock()) {
            list.push(sc);
        }
        Ok(())
    }
}

impl Drop for SidecarOut<'_> {
    fn drop(&mut self) {
        if let Some(sc) = self.sidecar.take() {
            let _ = fs::remove_file(&sc.tmp);
        }
    }
}

impl Drop for DiskSink {
    fn drop(&mut self) {
        if let Some(Some(dir)) = self.meta_dir.get() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl EntrySink for DiskSink {
    fn dir(&self, entry: &Entry) -> Result<()> {
        if self.opts.flatten {
            return Ok(());
        }
        let Some(rel) = self.rel_path(&entry.path) else { return Ok(()) };
        let path = self.root.join(&rel);
        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.is_dir() {
                self.progress.warn(format!("{}: exists and is not a folder", path.display()));
                return Ok(());
            }
        }
        self.ensure_dir(&path)?;
        if let Ok(mut d) = self.deferred_dirs.lock() {
            d.push(DeferredDir {
                path,
                mtime: entry.mtime,
                mode: entry.mode.map(|m| ((m & 0o777) | 0o700) & !fsutil::umask()),
            });
        }
        Ok(())
    }

    fn file(&self, entry: &Entry) -> Result<Option<Box<dyn FileOut + '_>>> {
        if self.opts.skip_macosx && entry.size <= SIDECAR_MAX {
            if let Some((target, in_macosx)) = fsutil::apple_double_target(&entry.path) {
                let own_rel = if in_macosx { None } else { self.rel_path(&entry.path) };
                if let (Some(target_rel), Some(dir)) = (self.rel_path(&target), self.meta_dir()) {
                    let tmp = dir.join(self.sidecar_seq.fetch_add(1, Ordering::Relaxed).to_string());
                    match File::create(&tmp) {
                        Ok(file) => {
                            return Ok(Some(Box::new(SidecarOut {
                                sink: self,
                                file: Some(file),
                                sidecar: Some(Sidecar {
                                    target_rel,
                                    own_rel,
                                    entry: entry.clone(),
                                    tmp,
                                }),
                            })));
                        }
                        Err(e) => self.progress.warn(format!("{}: {e}", tmp.display())),
                    }
                }
                if in_macosx {
                    return Ok(None);
                }
            }
        }
        let Some(rel) = self.rel_path(&entry.path) else { return Ok(None) };
        self.open_plain(rel, entry)
    }

    fn symlink(&self, entry: &Entry, target: &str) -> Result<()> {
        let Some(rel) = self.rel_path(&entry.path) else { return Ok(()) };
        if let Ok(mut l) = self.deferred_links.lock() {
            l.push(DeferredLink {
                rel,
                target: target.to_string(),
                mtime: entry.mtime,
                hard: false,
            });
        }
        Ok(())
    }

    fn hardlink(&self, entry: &Entry, target: &str) -> Result<()> {
        let Some(rel) = self.rel_path(&entry.path) else { return Ok(()) };
        if let Ok(mut l) = self.deferred_links.lock() {
            l.push(DeferredLink {
                rel,
                target: target.to_string(),
                mtime: entry.mtime,
                hard: true,
            });
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        // Hard links first (they need regular files), then symlinks.
        let mut links = std::mem::take(&mut *self.deferred_links.lock().unwrap());
        links.sort_by_key(|l| !l.hard);
        for link in &links {
            self.progress.checkpoint()?;
            if let Err(e) = self.apply_link(link) {
                if matches!(e, Error::Cancelled) {
                    return Err(e);
                }
                self.progress.warn(e.to_string());
            }
        }

        // Mac metadata (AppleDouble sidecars) once every target exists.
        let sidecars = std::mem::take(&mut *self.sidecars.lock().unwrap());
        for sc in &sidecars {
            self.progress.checkpoint()?;
            if let Err(e) = self.apply_sidecar(sc) {
                if matches!(e, Error::Cancelled) {
                    return Err(e);
                }
                self.progress.warn(e.to_string());
            }
            let _ = fs::remove_file(&sc.tmp);
        }

        // Quarantine every folder we created (Gatekeeper checks the bundle folder of apps).
        if let Some(q) = &self.quarantine {
            for d in self.dirs_made.lock().unwrap().iter() {
                if d != &self.root {
                    fsutil::set_quarantine_path(d, q);
                }
            }
        }

        // Folder times and modes last, deepest first, so children don't disturb them.
        let mut dirs = std::mem::take(&mut *self.deferred_dirs.lock().unwrap());
        dirs.sort_by_key(|d| std::cmp::Reverse(d.path.components().count()));
        for d in dirs {
            if self.opts.preserve_times {
                if let Some(t) = d.mtime {
                    fsutil::set_times_nofollow(&d.path, t);
                }
            }
            if self.opts.preserve_permissions {
                if let Some(mode) = d.mode {
                    let _ = fs::set_permissions(&d.path, Permissions::from_mode(mode));
                }
            }
        }
        Ok(())
    }
}

/// Integrity test: data is decoded (and checksums verified by the reader) but discarded.
pub struct TestSink;

struct NullOut;

impl Write for NullOut {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl FileOut for NullOut {
    fn finish(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

impl EntrySink for TestSink {
    fn dir(&self, _: &Entry) -> Result<()> {
        Ok(())
    }
    fn file(&self, _: &Entry) -> Result<Option<Box<dyn FileOut + '_>>> {
        Ok(Some(Box::new(NullOut)))
    }
    fn symlink(&self, _: &Entry, _: &str) -> Result<()> {
        Ok(())
    }
    fn hardlink(&self, _: &Entry, _: &str) -> Result<()> {
        Ok(())
    }
    fn finish(&self) -> Result<()> {
        Ok(())
    }
}

/// Which archive members (by position in `ArchiveReader::entries`) to process.
#[derive(Clone, Debug, Default)]
pub struct Selection(Option<Vec<bool>>);

impl Selection {
    pub fn all() -> Selection {
        Selection(None)
    }

    pub fn from_indices(len: usize, indices: impl IntoIterator<Item = usize>) -> Selection {
        let mut mask = vec![false; len];
        for i in indices {
            if i < len {
                mask[i] = true;
            }
        }
        Selection(Some(mask))
    }

    #[inline]
    pub fn contains(&self, i: usize) -> bool {
        match &self.0 {
            None => true,
            Some(mask) => mask.get(i).copied().unwrap_or(false),
        }
    }

    pub fn is_all(&self) -> bool {
        self.0.is_none()
    }

    pub fn count(&self, len: usize) -> usize {
        match &self.0 {
            None => len,
            Some(mask) => mask.iter().filter(|b| **b).count(),
        }
    }
}

// ---------------------------------------------------------------------------
// Write-behind: parallel file creation
// ---------------------------------------------------------------------------

/// Files up to this size are buffered and handed to writer threads.
const WRITE_BEHIND_MAX_FILE: u64 = 1 << 20;
/// A buffer that grows past this (the entry's size was wrong or unknown) is
/// switched to a direct write.
const WRITE_BEHIND_SPILL: usize = 4 << 20;
/// Bytes buffered but not yet written, across all writers.
const WRITE_BEHIND_BUDGET: u64 = 256 << 20;

struct WriteJob {
    entry: Entry,
    data: Vec<u8>,
}

/// Shared state between producers (decoders) and writer threads.
#[derive(Default)]
pub struct WriteBehindState {
    inflight: Mutex<u64>,
    inflight_cv: std::sync::Condvar,
    /// Queued jobs per member path, so a later direct write of the same path waits
    /// for them and archive order is kept for duplicate members.
    pending: Mutex<std::collections::HashMap<String, usize>>,
    pending_cv: std::sync::Condvar,
}

/// Wraps a [`DiskSink`]: small files are buffered and created by a pool of writer
/// threads, so decoding never waits on per-file system calls (open, write, times,
/// mode, xattrs), which dominate when an archive holds many small files. A member's
/// path decides its writer, so jobs for the same path stay in order.
pub struct WriteBehind<'s> {
    sink: &'s DiskSink,
    senders: Vec<crossbeam_channel::Sender<WriteJob>>,
    state: &'s WriteBehindState,
}

/// Run `f` with a write-behind sink over `sink` using `writers` threads (no pool for
/// fewer than two). Every queued file is written before this returns.
pub fn with_write_behind<R>(
    sink: &DiskSink,
    state: &WriteBehindState,
    writers: usize,
    f: impl FnOnce(&dyn EntrySink) -> R,
) -> R {
    if writers < 2 {
        return f(sink);
    }
    std::thread::scope(|scope| {
        let mut senders = Vec::with_capacity(writers);
        for _ in 0..writers {
            let (tx, rx) = crossbeam_channel::unbounded::<WriteJob>();
            senders.push(tx);
            scope.spawn(move || {
                for job in rx {
                    write_job(sink, state, job);
                }
            });
        }
        let wb = WriteBehind { sink, senders, state };
        let result = f(&wb);
        drop(wb); // closes the queues; the scope waits for the writers to drain them
        result
    })
}

fn write_job(sink: &DiskSink, state: &WriteBehindState, job: WriteJob) {
    let len = job.data.len() as u64;
    if !sink.progress.is_cancelled() {
        let result = (|| -> Result<()> {
            if let Some(mut out) = sink.file(&job.entry)? {
                out.write_all(&job.data).map_err(|e| Error::io_at(&job.entry.path, e))?;
                out.finish()?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {}
            Err(Error::Cancelled) => sink.progress.cancel(),
            Err(e) => sink.progress.error(format!("{}: {e}", job.entry.path)),
        }
    }
    drop(job.data);
    if let Ok(mut n) = state.inflight.lock() {
        *n = n.saturating_sub(len);
        state.inflight_cv.notify_all();
    }
    if let Ok(mut p) = state.pending.lock() {
        if let Some(c) = p.get_mut(&job.entry.path) {
            *c -= 1;
            if *c == 0 {
                p.remove(&job.entry.path);
                state.pending_cv.notify_all();
            }
        }
    }
}

impl WriteBehind<'_> {
    fn submit(&self, entry: Entry, data: Vec<u8>) -> Result<()> {
        let len = data.len() as u64;
        {
            let mut n = self.state.inflight.lock().map_err(|_| Error::archive("lock poisoned"))?;
            while *n > 0 && *n + len > WRITE_BEHIND_BUDGET {
                if self.sink.progress.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                n = self
                    .state
                    .inflight_cv
                    .wait_timeout(n, std::time::Duration::from_millis(100))
                    .map_err(|_| Error::archive("lock poisoned"))?
                    .0;
            }
            *n += len;
        }
        if let Ok(mut p) = self.state.pending.lock() {
            *p.entry(entry.path.clone()).or_insert(0) += 1;
        }
        let worker = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            entry.path.hash(&mut h);
            (h.finish() % self.senders.len() as u64) as usize
        };
        self.senders[worker]
            .send(WriteJob { entry, data })
            .map_err(|_| Error::archive("writer thread stopped"))
    }

    /// Before writing `path` directly, let queued writes of the same path finish.
    fn wait_pending(&self, path: &str) {
        let Ok(mut p) = self.state.pending.lock() else { return };
        while p.contains_key(path) {
            match self.state.pending_cv.wait_timeout(p, std::time::Duration::from_millis(50)) {
                Ok((g, _)) => p = g,
                Err(_) => return,
            }
        }
    }

    fn direct(&self, entry: &Entry) -> Result<Option<Box<dyn FileOut + '_>>> {
        self.wait_pending(&entry.path);
        self.sink.file(entry)
    }
}

/// A small file being buffered for a writer thread.
struct BufferedOut<'a> {
    wb: &'a WriteBehind<'a>,
    entry: Option<Entry>,
    data: Vec<u8>,
    /// Set once the buffer outgrew the limit and switched to a direct write.
    spilled: Option<Box<dyn FileOut + 'a>>,
    skipped: bool,
}

impl Write for BufferedOut<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_all(buf)?;
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.skipped {
            return Ok(());
        }
        if let Some(out) = self.spilled.as_mut() {
            return out.write_all(buf);
        }
        if self.data.len() + buf.len() > WRITE_BEHIND_SPILL {
            let entry = self.entry.as_ref().expect("entry");
            match self.wb.direct(entry) {
                Ok(Some(mut out)) => {
                    out.write_all(&self.data)?;
                    out.write_all(buf)?;
                    self.data = Vec::new();
                    self.spilled = Some(out);
                }
                Ok(None) => {
                    self.skipped = true;
                    self.data = Vec::new();
                }
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
            return Ok(());
        }
        self.data.extend_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl FileOut for BufferedOut<'_> {
    fn finish(mut self: Box<Self>) -> Result<()> {
        if let Some(out) = self.spilled.take() {
            return out.finish();
        }
        if self.skipped {
            return Ok(());
        }
        let entry = self.entry.take().expect("entry");
        let data = std::mem::take(&mut self.data);
        self.wb.submit(entry, data)
    }
}

impl EntrySink for WriteBehind<'_> {
    fn dir(&self, entry: &Entry) -> Result<()> {
        self.sink.dir(entry)
    }

    fn file(&self, entry: &Entry) -> Result<Option<Box<dyn FileOut + '_>>> {
        if entry.size > WRITE_BEHIND_MAX_FILE {
            return self.direct(entry);
        }
        // Members the sink would skip anyway cost nothing to discard here.
        if self.sink.rel_path(&entry.path).is_none() && fsutil::apple_double_target(&entry.path).is_none() {
            return Ok(None);
        }
        Ok(Some(Box::new(BufferedOut {
            wb: self,
            entry: Some(entry.clone()),
            data: Vec::with_capacity(entry.size as usize),
            spilled: None,
            skipped: false,
        })))
    }

    fn symlink(&self, entry: &Entry, target: &str) -> Result<()> {
        self.sink.symlink(entry, target)
    }

    fn hardlink(&self, entry: &Entry, target: &str) -> Result<()> {
        self.sink.hardlink(entry, target)
    }

    fn finish(&self) -> Result<()> {
        Ok(())
    }
}
