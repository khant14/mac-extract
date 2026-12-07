//! ZIP reading via the `zip` crate, with members decoded in parallel.

use std::{
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
};

use rayon::prelude::*;
use zip::{CompressionMethod, ExtraField, ZipArchive};

use crate::{
    archive::{ArchiveInfo, ArchiveReader},
    entry::{Entry, EntryKind, S_IFDIR, S_IFLNK, S_IFMT, Timestamp, normalize_name},
    error::{Error, Result},
    format::Format,
    fsutil::{PReader, copy_stream},
    progress::Progress,
    sink::{EntrySink, Selection},
};

pub struct ZipReader {
    info: ArchiveInfo,
    entries: Vec<Entry>,
    archive: ZipArchive<PReader>,
    password: Option<String>,
}

fn method_name(m: CompressionMethod) -> &'static str {
    match m {
        CompressionMethod::Stored => "Store",
        CompressionMethod::Deflated => "Deflate",
        CompressionMethod::Deflate64 => "Deflate64",
        CompressionMethod::Bzip2 => "BZip2",
        CompressionMethod::Zstd => "Zstd",
        CompressionMethod::Lzma => "LZMA",
        CompressionMethod::Xz => "XZ",
        CompressionMethod::Ppmd => "PPMd",
        CompressionMethod::Aes => "AES",
        _ => "Unknown",
    }
}

fn decode_name(raw: &[u8], fallback: impl FnOnce() -> String) -> String {
    // Many tools (including macOS Archive Utility) store UTF-8 without setting the
    // UTF-8 flag; prefer that over the CP437 interpretation whenever it is valid.
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => fallback(),
    }
}

impl ZipReader {
    pub fn open(path: &Path, password: Option<&str>) -> Result<ZipReader> {
        let reader = PReader::open(path).map_err(|e| Error::io_at(path, e))?;
        let physical_size = reader.len();
        let archive = ZipArchive::new(reader)?;
        let mut entries = Vec::with_capacity(archive.len());
        let mut has_encrypted = false;
        let mut methods: Vec<&'static str> = Vec::new();

        for i in 0..archive.len() {
            let f = archive.by_index_data(i)?;
            let system = f.system();
            let windows_made = matches!(system, zip::System::Dos) || f.version_made_by().0 == 10;
            let raw_name = decode_name(f.name_raw(), || f.name().map(|n| n.into_owned()).unwrap_or_default());
            let is_dir_name = raw_name.ends_with('/') || (windows_made && raw_name.ends_with('\\'));
            let path = normalize_name(&raw_name, windows_made);
            if path.is_empty() {
                continue_with_placeholder(&mut entries, i);
                continue;
            }
            let mode = f.unix_mode();
            let kind = if is_dir_name || mode.is_some_and(|m| m & S_IFMT == S_IFDIR) {
                EntryKind::Dir
            } else if mode.is_some_and(|m| m & S_IFMT == S_IFLNK) {
                EntryKind::Symlink
            } else {
                EntryKind::File
            };
            let encrypted = f.encrypted();
            has_encrypted |= encrypted;
            let m = method_name(f.compression());
            if !methods.contains(&m) && methods.len() < 4 {
                methods.push(m);
            }
            let mtime = f
                .last_modified()
                .and_then(|dt| Timestamp::from_dos(dt.datepart(), dt.timepart()));
            entries.push(Entry {
                path,
                kind,
                size: f.size(),
                packed: Some(f.compressed_size()),
                mtime,
                mode,
                crc: Some(f.crc32()),
                encrypted,
                method: Some(if encrypted { format!("{m} AES/ZipCrypto") } else { m.to_string() }),
                link: None,
                index: i,
            });
        }

        let comment = (!archive.comment().is_empty())
            .then(|| String::from_utf8_lossy(archive.comment()).into_owned());
        let info = ArchiveInfo {
            path: path.to_path_buf(),
            format: Some(Format::Zip),
            format_name: "ZIP".into(),
            physical_size,
            method: methods.join(", "),
            solid: false,
            blocks: entries.len(),
            encrypted_headers: false,
            has_encrypted,
            comment,
        };
        Ok(ZipReader {
            info,
            entries,
            archive,
            password: password.map(str::to_string),
        })
    }
}

/// Members with an empty name (e.g. "./") are kept as hidden directory placeholders so
/// that entry positions keep matching zip indices.
fn continue_with_placeholder(entries: &mut Vec<Entry>, i: usize) {
    let mut e = Entry::new(String::new(), EntryKind::Dir);
    e.index = i;
    entries.push(e);
}

fn precise_mtime<R: Read>(zf: &zip::read::ZipFile<'_, R>) -> Option<Timestamp> {
    zf.extra_data_fields().find_map(|f| match f {
        ExtraField::ExtendedTimestamp(ts) => ts.mod_time().map(|t| Timestamp::from_unix(t as i64)),
        _ => None,
    })
}

fn open_member<'a>(
    archive: &'a mut ZipArchive<PReader>,
    index: usize,
    password: Option<&str>,
) -> Result<zip::read::ZipFile<'a, PReader>> {
    let r = match password {
        Some(p) => archive.by_index_decrypt(index, p.as_bytes()),
        None => archive.by_index(index),
    };
    r.map_err(Error::from)
}

fn is_fatal(e: &Error) -> bool {
    matches!(e, Error::Cancelled | Error::PasswordRequired | Error::WrongPassword)
}

impl ArchiveReader for ZipReader {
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
        threads: usize,
    ) -> Result<()> {
        let password = self.password.clone();
        let pw = password.as_deref();

        // Folders and links first (cheap, sequential).
        let mut files = Vec::new();
        for (pos, e) in self.entries.iter().enumerate() {
            if !selection.contains(pos) || e.path.is_empty() {
                continue;
            }
            match e.kind {
                EntryKind::Dir => {
                    sink.dir(e)?;
                    progress.add_files(1);
                }
                EntryKind::Symlink => {
                    progress.checkpoint()?;
                    let mut target = String::new();
                    let mut zf = open_member(&mut self.archive, e.index, pw)?;
                    if let Err(err) = zf.read_to_string(&mut target) {
                        progress.error(format!("{}: {err}", e.path));
                        continue;
                    }
                    let mut entry = e.clone();
                    entry.mtime = precise_mtime(&zf).or(entry.mtime);
                    drop(zf);
                    sink.symlink(&entry, &target)?;
                    progress.add_bytes(e.size);
                    progress.add_files(1);
                }
                _ => files.push(pos),
            }
        }

        // Decode in archive order for read locality; rayon splits the range across threads.
        files.sort_by_key(|&p| self.entries[p].index);
        let fatal: Mutex<Option<Error>> = Mutex::new(None);
        let entries = &self.entries;
        let archive = &self.archive;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .build()
            .map_err(|e| Error::archive(e.to_string()))?;

        pool.install(|| {
            files.par_iter().with_min_len(1).for_each_init(
                || archive.clone(),
                |arch, &pos| {
                    if fatal.lock().map(|f| f.is_some()).unwrap_or(true) || progress.is_cancelled() {
                        return;
                    }
                    let e = &entries[pos];
                    let result = (|| -> Result<()> {
                        progress.checkpoint()?;
                        let mut zf = open_member(arch, e.index, pw)?;
                        let mut entry_owned;
                        let mut entry = e;
                        if let Some(t) = precise_mtime(&zf) {
                            entry_owned = e.clone();
                            entry_owned.mtime = Some(t);
                            entry = &entry_owned;
                        }
                        let Some(mut out) = sink.file(entry)? else {
                            progress.add_bytes(e.size);
                            return Ok(());
                        };
                        progress.set_current(&e.path);
                        copy_stream(&mut zf, &mut out, progress).map_err(|err| {
                            let mapped = Error::from(zip::result::ZipError::Io(err));
                            match mapped {
                                Error::Io(io) => Error::DataError(format!("{}: {io}", e.path)),
                                other => other,
                            }
                        })?;
                        out.finish()
                    })();
                    progress.add_files(1);
                    if let Err(err) = result {
                        if is_fatal(&err) {
                            if let Ok(mut f) = fatal.lock() {
                                f.get_or_insert(err);
                            }
                        } else {
                            progress.error(format!("{}: {err}", e.path));
                        }
                    }
                },
            )
        });

        if let Some(err) = fatal.into_inner().ok().flatten() {
            return Err(err);
        }
        progress.checkpoint()
    }
}
