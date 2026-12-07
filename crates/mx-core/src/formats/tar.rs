//! TAR, optionally wrapped in gzip / bzip2 / xz / zstd.

use std::{
    fs::File,
    io::{self, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    archive::{ArchiveInfo, ArchiveReader},
    create::{CreateOptions, FileSource, PREFETCH_MAX_FILE, Prefetch, SourceItem, SourceKind, current_ids},
    entry::{Entry, EntryKind, Timestamp, normalize_name},
    error::{Error, Result, from_io},
    format::Format,
    formats::stream::{Compression, CountingWriter, Encoder, decoder},
    fsutil::{copy_stream, default_threads},
    progress::Progress,
    sink::{EntrySink, Selection},
};

pub struct TarReader {
    info: ArchiveInfo,
    entries: Vec<Entry>,
    path: PathBuf,
    fmt: Format,
}

fn kind_of(t: tar::EntryType) -> Option<EntryKind> {
    use tar::EntryType as T;
    match t {
        T::Regular | T::Continuous | T::GNUSparse => Some(EntryKind::File),
        T::Directory => Some(EntryKind::Dir),
        T::Symlink => Some(EntryKind::Symlink),
        T::Link => Some(EntryKind::Hardlink),
        _ => None,
    }
}

fn to_entry<R: io::Read>(ord: usize, e: &tar::Entry<'_, R>) -> io::Result<Option<Entry>> {
    let header = e.header();
    let Some(kind) = kind_of(header.entry_type()) else { return Ok(None) };
    let raw = e.path()?;
    let path = normalize_name(&raw.to_string_lossy(), false);
    if path.is_empty() {
        return Ok(None);
    }
    let link = match kind {
        EntryKind::Symlink => e.link_name()?.map(|l| l.to_string_lossy().into_owned()),
        EntryKind::Hardlink => e.link_name()?.map(|l| normalize_name(&l.to_string_lossy(), false)),
        _ => None,
    };
    Ok(Some(Entry {
        path,
        kind,
        size: if kind == EntryKind::File { e.size() } else { 0 },
        packed: None,
        mtime: header.mtime().ok().map(|t| Timestamp::from_unix(t as i64)),
        mode: header.mode().ok(),
        crc: None,
        encrypted: false,
        method: None,
        link,
        index: ord,
    }))
}

fn method_label(fmt: Format) -> &'static str {
    match fmt {
        Format::TarGz => "Deflate",
        Format::TarBz2 => "BZip2",
        Format::TarXz => "LZMA2 (xz)",
        Format::TarZst => "Zstandard",
        _ => "Store",
    }
}

impl TarReader {
    pub fn open(path: &Path, fmt: Format) -> Result<TarReader> {
        let c = Compression::of(fmt);
        let mut entries = Vec::new();
        let bad = |e: io::Error| Error::Archive(format!("tar: {e}"));
        if c == Compression::None {
            let f = File::open(path).map_err(|e| Error::io_at(path, e))?;
            let mut ar = tar::Archive::new(BufReader::with_capacity(256 * 1024, f));
            for (ord, e) in ar.entries_with_seek().map_err(bad)?.enumerate() {
                let e = e.map_err(bad)?;
                if let Some(entry) = to_entry(ord, &e).map_err(bad)? {
                    entries.push(entry);
                }
            }
        } else {
            let r = decoder(path, c, default_threads(), None)?;
            let mut ar = tar::Archive::new(r);
            for (ord, e) in ar.entries().map_err(bad)?.enumerate() {
                let e = match e {
                    Ok(e) => e,
                    Err(err) if !entries.is_empty() => {
                        // Truncated or trailing garbage: keep what we could read.
                        let _ = err;
                        break;
                    }
                    Err(err) => return Err(bad(err)),
                };
                if let Some(entry) = to_entry(ord, &e).map_err(bad)? {
                    entries.push(entry);
                }
            }
        }
        let physical_size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        Ok(TarReader {
            info: ArchiveInfo {
                path: path.to_path_buf(),
                format: Some(fmt),
                format_name: fmt.name().to_uppercase(),
                physical_size,
                method: method_label(fmt).into(),
                solid: c != Compression::None,
                blocks: 1,
                encrypted_headers: false,
                has_encrypted: false,
                comment: None,
            },
            entries,
            path: path.to_path_buf(),
            fmt,
        })
    }
}

impl ArchiveReader for TarReader {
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
        let c = Compression::of(self.fmt);
        let reader = decoder(&self.path, c, threads, Some(progress.clone()))?;
        let mut ar = tar::Archive::new(reader);
        let wanted = selection.count(self.entries.len());
        let mut done = 0usize;
        let mut pos = 0usize;
        let bad = |e: io::Error| match from_io(e) {
            Error::Io(io) => Error::Archive(format!("tar: {io}")),
            other => other,
        };
        for (ord, te) in ar.entries().map_err(bad)?.enumerate() {
            if done >= wanted {
                break;
            }
            progress.checkpoint()?;
            let mut te = te.map_err(bad)?;
            while pos < self.entries.len() && self.entries[pos].index < ord {
                pos += 1;
            }
            if pos >= self.entries.len() || self.entries[pos].index != ord {
                continue;
            }
            let i = pos;
            pos += 1;
            if !selection.contains(i) {
                continue;
            }
            done += 1;
            let e = &self.entries[i];
            match e.kind {
                EntryKind::Dir => sink.dir(e)?,
                EntryKind::Symlink => sink.symlink(e, e.link.as_deref().unwrap_or(""))?,
                EntryKind::Hardlink => sink.hardlink(e, e.link.as_deref().unwrap_or(""))?,
                EntryKind::File => {
                    progress.set_current(&e.path);
                    match sink.file(e)? {
                        Some(mut out) => {
                            copy_stream(&mut te, &mut out, progress).map_err(bad)?;
                            out.finish()?;
                        }
                        None => progress.add_bytes(e.size),
                    }
                }
            }
            progress.add_files(1);
        }
        Ok(())
    }
}

/// Write a tar stream (optionally compressed) containing `items`.
pub fn write(out_path: &Path, items: &[SourceItem], opts: &CreateOptions, progress: &Arc<Progress>) -> Result<()> {
    let file = File::create(out_path).map_err(|e| Error::io_at(out_path, e))?;
    let counting = CountingWriter {
        inner: file,
        progress: progress.clone(),
    };
    let threads = opts.effective_threads();
    let total: u64 = items.iter().map(|i| i.data_len() + 512).sum();
    let enc = Encoder::new(counting, Compression::of(opts.format), opts.level, threads, total).map_err(from_io)?;
    let mut builder = tar::Builder::new(enc);
    let (uid, gid) = current_ids();
    let shared: Arc<Vec<SourceItem>> = Arc::new(items.to_vec());
    let small: Vec<usize> = (0..items.len())
        .filter(|&i| matches!(items[i].kind, SourceKind::File) && items[i].size > 0 && items[i].size <= PREFETCH_MAX_FILE)
        .collect();
    let prefetch = Prefetch::start(shared, small, threads, progress);

    let run = (|| -> io::Result<()> {
        for (idx, item) in items.iter().enumerate() {
            progress.io_checkpoint()?;
            let mut h = tar::Header::new_gnu();
            h.set_mtime(item.mtime.map(|t| t.secs.max(0) as u64).unwrap_or(0));
            h.set_mode(item.mode & 0o7777);
            h.set_uid(uid);
            h.set_gid(gid);
            match &item.kind {
                SourceKind::Dir => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_size(0);
                    builder.append_data(&mut h, format!("{}/", item.name), io::empty())?;
                }
                SourceKind::File => {
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(item.size);
                    if item.size > (64 << 10) {
                        progress.set_current(&item.name);
                    }
                    let src = if item.size > 0 && item.size <= PREFETCH_MAX_FILE {
                        FileSource::prefetched(item, prefetch.take(idx)?, progress)
                    } else {
                        FileSource::new(item, progress)
                    };
                    builder.append_data(&mut h, &item.name, src)?;
                }
                SourceKind::Symlink(target) => {
                    h.set_entry_type(tar::EntryType::Symlink);
                    h.set_size(0);
                    builder.append_link(&mut h, &item.name, target)?;
                }
            }
            progress.add_files(1);
        }
        progress.set_phase(crate::progress::Phase::Finishing);
        let enc = builder.into_inner()?;
        let counting = enc.finish()?;
        counting.inner.sync_data().ok();
        Ok(())
    })();
    run.map_err(|e| progress.map_err(from_io(e)))
}
