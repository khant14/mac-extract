//! mx-core: the archive engine behind MacExtract.
//!
//! * Create: 7z (LZMA2, AES-256), zip (Deflate, AES-256), tar, tar.gz/.bz2/.xz/.zst,
//!   and single-file gz/bz2/xz/zst, all multithreaded.
//! * Extract/list/test: the above plus RAR (via UnRAR) and, through the system
//!   libarchive, ISO, CAB, XAR/PKG, CPIO, AR/DEB, LHA, RPM, WARC, .Z, .lz4, ...

pub mod archive;
pub mod bench;
pub mod codecs;
pub mod create;
pub mod entry;
pub mod error;
pub mod format;
pub mod formats;
pub mod fsutil;
pub mod ops;
pub mod pool;
pub mod progress;
pub mod sink;
pub mod tree;

pub use archive::{ArchiveInfo, ArchiveReader, open, open_as};
pub use create::{CreateOptions, CreateStats, create_archive};
pub use entry::{Entry, EntryKind, Timestamp};
pub use error::{Error, Result};
pub use format::Format;
pub use ops::{ExtractReport, extract_archive, smart_destination, test_archive};
pub use progress::{Phase, Progress, Snapshot};
pub use sink::{ExtractOptions, OverwriteAnswer, OverwriteMode, OverwritePrompt, Selection};
pub use tree::Tree;

// The vendored libarchive (C) needs these static libraries; keep them linked.
extern crate liblzma_sys as _;
extern crate lz4_sys as _;
extern crate zstd_sys as _;
