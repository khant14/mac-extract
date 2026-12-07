//! Opening archives and the reader abstraction shared by all formats.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    entry::Entry,
    error::{Error, Result},
    format::{self, Format},
    formats,
    progress::Progress,
    sink::{EntrySink, Selection},
};

#[derive(Clone, Debug, Default)]
pub struct ArchiveInfo {
    pub path: PathBuf,
    pub format: Option<Format>,
    /// Human readable format name (e.g. "7z", "ISO 9660" for libarchive formats).
    pub format_name: String,
    pub physical_size: u64,
    pub method: String,
    pub solid: bool,
    pub blocks: usize,
    pub encrypted_headers: bool,
    pub has_encrypted: bool,
    pub comment: Option<String>,
}

pub trait ArchiveReader: Send {
    fn info(&self) -> &ArchiveInfo;

    /// All members, in archive order. `entries()[i].index` is reader specific.
    fn entries(&self) -> &[Entry];

    /// Decode the selected members into `sink`. Per-member data errors are reported
    /// through `progress.error` and do not stop the operation; cancellation and
    /// password problems are returned as errors.
    fn extract(
        &mut self,
        selection: &Selection,
        sink: &dyn EntrySink,
        progress: &Arc<Progress>,
        threads: usize,
    ) -> Result<()>;
}

/// Open an archive, detecting its format from content.
pub fn open(path: &Path, password: Option<&str>) -> Result<Box<dyn ArchiveReader>> {
    let fmt = format::detect(path).ok_or(Error::UnsupportedFormat)?;
    open_as(path, fmt, password)
}

pub fn open_as(path: &Path, fmt: Format, password: Option<&str>) -> Result<Box<dyn ArchiveReader>> {
    let password = password.filter(|p| !p.is_empty());
    let primary: Result<Box<dyn ArchiveReader>> = match fmt {
        Format::SevenZ => formats::sevenz::SevenZReader::open(path, password).map(|r| Box::new(r) as _),
        Format::Zip => formats::zip_read::ZipReader::open(path, password).map(|r| Box::new(r) as _),
        Format::Tar | Format::TarGz | Format::TarBz2 | Format::TarXz | Format::TarZst => {
            formats::tar::TarReader::open(path, fmt).map(|r| Box::new(r) as _)
        }
        Format::Gz | Format::Bz2 | Format::Xz | Format::Zst => {
            formats::single::SingleReader::open(path, fmt).map(|r| Box::new(r) as _)
        }
        Format::Rar => formats::rar::RarReader::open(path, password).map(|r| Box::new(r) as _),
        Format::Other => formats::libarchive::LaReader::open(path, password).map(|r| Box::new(r) as _),
    };
    match primary {
        Ok(r) => Ok(r),
        // Password and cancellation problems are definitive; anything else gets a
        // second chance through libarchive (e.g. odd zip variants, partial RAR support).
        Err(e) if e.needs_password() || matches!(e, Error::Cancelled) => Err(e),
        Err(e) if fmt != Format::Other => {
            match formats::libarchive::LaReader::open(path, password) {
                Ok(r) if !r.entries().is_empty() => Ok(Box::new(r)),
                _ => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// Total uncompressed size and member count of a selection (used for progress totals).
pub fn selection_totals(entries: &[Entry], sel: &Selection) -> (u64, u64) {
    let mut bytes = 0;
    let mut files = 0;
    for (i, e) in entries.iter().enumerate() {
        if sel.contains(i) {
            bytes += e.size;
            files += 1;
        }
    }
    (bytes, files)
}
