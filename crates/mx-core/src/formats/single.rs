//! Single compressed files: .gz, .bz2, .xz, .zst.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    archive::{ArchiveInfo, ArchiveReader},
    create::{CreateOptions, FileSource, SourceItem},
    entry::{Entry, EntryKind, Timestamp},
    error::{Error, Result, from_io},
    format::Format,
    formats::stream::{Compression, CountingWriter, Encoder, decoder},
    fsutil::copy_stream,
    progress::Progress,
    sink::{EntrySink, Selection},
};

pub struct SingleReader {
    info: ArchiveInfo,
    entries: Vec<Entry>,
    path: PathBuf,
    fmt: Format,
}

/// Original file name and mtime from a gzip header, if recorded.
fn gzip_header(path: &Path) -> (Option<String>, Option<Timestamp>) {
    let Ok(mut f) = File::open(path) else { return (None, None) };
    let mut buf = vec![0u8; 64 * 1024];
    let Ok(n) = crate::fsutil::read_full(&mut f, &mut buf) else { return (None, None) };
    let buf = &buf[..n];
    if buf.len() < 10 || buf[0] != 0x1f || buf[1] != 0x8b {
        return (None, None);
    }
    let flags = buf[3];
    let mtime = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let mtime = (mtime != 0).then(|| Timestamp::from_unix(mtime as i64));
    let mut p = 10;
    if flags & 0x04 != 0 {
        if buf.len() < p + 2 {
            return (None, mtime);
        }
        p += 2 + u16::from_le_bytes([buf[p], buf[p + 1]]) as usize;
    }
    if flags & 0x08 != 0 && p < buf.len() {
        if let Some(end) = buf[p..].iter().position(|&b| b == 0) {
            // ISO-8859-1 per RFC 1952; in practice usually UTF-8.
            let raw = &buf[p..p + end];
            let name = std::str::from_utf8(raw)
                .map(str::to_string)
                .unwrap_or_else(|_| raw.iter().map(|&b| b as char).collect());
            let name = name.rsplit('/').next().unwrap_or(&name).to_string();
            if !name.is_empty() {
                return (Some(name), mtime);
            }
        }
    }
    (None, mtime)
}

fn gzip_isize(path: &Path) -> Option<u64> {
    let mut f = File::open(path).ok()?;
    let len = f.seek(SeekFrom::End(0)).ok()?;
    if len < 18 {
        return None;
    }
    f.seek(SeekFrom::End(-4)).ok()?;
    let mut b = [0u8; 4];
    f.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b) as u64)
}

/// The archive's own name minus its compression extension (what gunzip and
/// Archive Utility produce), or None when the extension isn't a known one.
fn stripped_name(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let lower = name.to_ascii_lowercase();
    for ext in [".gz", ".bz2", ".xz", ".zst", ".zstd", ".z", ".gzip", ".bzip2"] {
        if lower.ends_with(ext) && name.len() > ext.len() {
            return Some(name[..name.len() - ext.len()].to_string());
        }
    }
    None
}

impl SingleReader {
    pub fn open(path: &Path, fmt: Format) -> Result<SingleReader> {
        let meta = std::fs::metadata(path).map_err(|e| Error::io_at(path, e))?;
        let base = stripped_name(path);
        let mut header_name = None;
        let mut mtime = meta.modified().ok().map(Timestamp::from_system);
        let mut size = 0u64;
        match fmt {
            Format::Gz => {
                let (n, t) = gzip_header(path);
                // Only the last component of the (untrusted) stored name.
                header_name = n.and_then(|n| n.rsplit(['/', '\\']).next().map(str::to_string)).filter(|n| !n.is_empty() && n != "." && n != "..");
                if t.is_some() {
                    mtime = t;
                }
                size = gzip_isize(path).unwrap_or(0);
            }
            Format::Xz => {
                if let Ok(f) = File::open(path) {
                    size = lzma_rust2::xz_uncompressed_size(io::BufReader::new(f)).unwrap_or(0);
                }
            }
            Format::Zst => {
                let mut head = [0u8; 18];
                if let Ok(mut f) = File::open(path) {
                    if let Ok(n) = crate::fsutil::read_full(&mut f, &mut head) {
                        if let Ok(Some(s)) = zstd::zstd_safe::get_frame_content_size(&head[..n]) {
                            size = s;
                        }
                    }
                }
            }
            _ => {}
        }
        // Validate that the stream actually decodes.
        let mut probe = decoder(path, Compression::of(fmt), 1, None)?;
        let mut first = [0u8; 1];
        probe.read(&mut first).map_err(|e| Error::Archive(format!("{}: {e}", fmt.name())))?;

        let name = base.or(header_name).unwrap_or_else(|| {
            let n = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            format!("{n}.out")
        });
        let entry = Entry {
            path: name,
            kind: EntryKind::File,
            size,
            packed: Some(meta.len()),
            mtime,
            mode: Some(0o644),
            crc: None,
            encrypted: false,
            method: Some(fmt.name().to_string()),
            link: None,
            index: 0,
        };
        Ok(SingleReader {
            info: ArchiveInfo {
                path: path.to_path_buf(),
                format: Some(fmt),
                format_name: fmt.name().to_uppercase(),
                physical_size: meta.len(),
                method: fmt.name().into(),
                solid: false,
                blocks: 1,
                encrypted_headers: false,
                has_encrypted: false,
                comment: None,
            },
            entries: vec![entry],
            path: path.to_path_buf(),
            fmt,
        })
    }
}

impl ArchiveReader for SingleReader {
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
        if !selection.contains(0) {
            return Ok(());
        }
        let e = &self.entries[0];
        let mut r = decoder(&self.path, Compression::of(self.fmt), threads, Some(progress.clone()))?;
        progress.set_current(&e.path);
        if let Some(mut out) = sink.file(e)? {
            copy_stream(&mut r, &mut out, progress).map_err(|err| match from_io(err) {
                Error::Io(io) => Error::DataError(format!("{}: {io}", e.path)),
                other => other,
            })?;
            out.finish()?;
        }
        progress.add_files(1);
        Ok(())
    }
}

/// Compress one file into a .gz / .bz2 / .xz / .zst stream.
pub fn write(out_path: &Path, item: &SourceItem, opts: &CreateOptions, progress: &Arc<Progress>) -> Result<()> {
    let file = File::create(out_path).map_err(|e| Error::io_at(out_path, e))?;
    let counting = CountingWriter {
        inner: file,
        progress: progress.clone(),
    };
    let mut enc = Encoder::new(counting, Compression::of(opts.format), opts.level, opts.effective_threads(), item.size).map_err(from_io)?;
    let mut src = FileSource::new(item, progress);
    progress.set_current(&item.name);
    let mut buf = vec![0u8; 1 << 20];
    let run = (|| -> io::Result<()> {
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            io::Write::write_all(&mut enc, &buf[..n])?;
        }
        progress.set_phase(crate::progress::Phase::Finishing);
        let counting = enc.finish()?;
        counting.inner.sync_data().ok();
        Ok(())
    })();
    progress.add_files(1);
    run.map_err(|e| progress.map_err(from_io(e)))
}
