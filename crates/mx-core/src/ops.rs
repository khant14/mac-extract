//! High-level operations used by the CLI and the GUI.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    archive::{ArchiveReader, selection_totals},
    error::Result,
    fsutil::{self, default_threads},
    progress::{Phase, Progress},
    sink::{DiskSink, EntrySink, ExtractOptions, OverwritePrompt, Selection, TestSink, WriteBehindState, with_write_behind},
};

#[derive(Clone, Debug, Default)]
pub struct ExtractReport {
    pub dest: PathBuf,
    pub files: u64,
    pub bytes: u64,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub elapsed: Duration,
    /// Paths written (only when requested, e.g. to open a single extracted file).
    pub written: Vec<PathBuf>,
}

impl ExtractReport {
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Extract `selection` from `reader` into `dest`.
pub fn extract_archive(
    reader: &mut dyn ArchiveReader,
    selection: &Selection,
    dest: &Path,
    opts: &ExtractOptions,
    prompt: Option<Arc<dyn OverwritePrompt>>,
    progress: &Arc<Progress>,
    record_written: bool,
) -> Result<ExtractReport> {
    fsutil::raise_fd_limit();
    let (bytes, files) = selection_totals(reader.entries(), selection);
    progress.set_totals(bytes, files);
    progress.set_phase(Phase::Extracting);
    let archive_path = reader.info().path.clone();
    let mut sink = DiskSink::new(dest, opts.clone(), Some(&archive_path), prompt, progress.clone())?;
    if record_written {
        sink = sink.record_written();
    }
    let threads = if opts.threads == 0 { default_threads() } else { opts.threads };
    // File creation runs on its own threads; APFS stops scaling at around 8 writers.
    let writers = std::env::var("MX_WRITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(threads.min(8));
    let state = WriteBehindState::default();
    with_write_behind(&sink, &state, writers, |s| reader.extract(selection, s, progress, threads))
        .map_err(|e| progress.map_err(e))?;
    progress.set_phase(Phase::Finishing);
    sink.finish().map_err(|e| progress.map_err(e))?;
    Ok(ExtractReport {
        dest: sink.root().to_path_buf(),
        files,
        bytes,
        errors: progress.errors(),
        warnings: progress.warnings(),
        elapsed: progress.elapsed(),
        written: sink.written(),
    })
}

/// Decode everything (verifying checksums) without writing anything.
pub fn test_archive(
    reader: &mut dyn ArchiveReader,
    selection: &Selection,
    threads: usize,
    progress: &Arc<Progress>,
) -> Result<ExtractReport> {
    let (bytes, files) = selection_totals(reader.entries(), selection);
    progress.set_totals(bytes, files);
    progress.set_phase(Phase::Testing);
    let threads = if threads == 0 { default_threads() } else { threads };
    reader
        .extract(selection, &TestSink, progress, threads)
        .map_err(|e| progress.map_err(e))?;
    Ok(ExtractReport {
        dest: PathBuf::new(),
        files,
        bytes,
        errors: progress.errors(),
        warnings: progress.warnings(),
        elapsed: progress.elapsed(),
        written: Vec::new(),
    })
}

/// Where "Extract Here" should put an archive's contents, Archive Utility style:
/// if everything lives under one top-level item that doesn't exist yet, extract
/// straight into `parent`; otherwise into a new folder named after the archive.
pub fn smart_destination(reader: &dyn ArchiveReader, parent: &Path) -> PathBuf {
    let mut top: Option<&str> = None;
    let mut single = true;
    for e in reader.entries() {
        if e.path.is_empty() || fsutil::is_macosx_sidecar(&e.path) {
            continue;
        }
        let first = e.path.split('/').next().unwrap_or("");
        match top {
            None => top = Some(first),
            Some(t) if t == first => {}
            Some(_) => {
                single = false;
                break;
            }
        }
    }
    if single {
        if let Some(t) = top {
            if std::fs::symlink_metadata(parent.join(t)).is_err() {
                return parent.to_path_buf();
            }
        }
    }
    let name = reader
        .info()
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Archive".into());
    let (stem, _) = fsutil::split_name_ext(&name);
    let stem = if stem.is_empty() { "Archive" } else { stem };
    fsutil::unique_path(&parent.join(stem))
}
