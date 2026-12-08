//! 7z reading (parallel across solid blocks) and writing (multithreaded LZMA2).

use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
};

use rayon::prelude::*;
use sevenz_rust2::{
    Archive, ArchiveEntry, ArchiveWriter, BlockDecoder, EncoderConfiguration, EncoderMethod, NtTime,
    Password, SourceReader,
    encoder_options::{AesEncoderOptions, Lzma2Options},
};

use crate::{
    archive::{ArchiveInfo, ArchiveReader},
    create::{CreateOptions, FileSource, PREFETCH_MAX_FILE, Prefetch, SourceItem, SourceKind},
    entry::{Entry, EntryKind, S_IFLNK, S_IFMT, Timestamp, normalize_name},
    error::{Error, Result, from_io},
    format::Format,
    fsutil::{PReader, copy_stream},
    progress::Progress,
    sink::{EntrySink, Selection},
};

pub struct SevenZReader {
    info: ArchiveInfo,
    entries: Vec<Entry>,
    archive: Arc<Archive>,
    source: PReader,
    password: Password,
}

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_UNIX_EXTENSION: u32 = 0x8000;

fn coder_name(id: &[u8], props: &[u8]) -> String {
    let base = EncoderMethod::by_id(id).map(|m| m.name()).unwrap_or("?");
    match id {
        EncoderMethod::ID_LZMA2 if !props.is_empty() => {
            // Dictionary size: 2^(p/2 + 12) (+50% for odd values).
            let p = props[0] as u32;
            if p >= 40 {
                return "LZMA2:4g".into();
            }
            let dict = (2 | (p & 1)) << (p / 2 + 11);
            format!("LZMA2:{}", dict_label(dict as u64))
        }
        EncoderMethod::ID_LZMA if props.len() >= 5 => {
            let dict = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
            format!("LZMA:{}", dict_label(dict as u64))
        }
        EncoderMethod::ID_AES256_SHA256 => "AES-256".into(),
        _ => base.to_string(),
    }
}

fn dict_label(bytes: u64) -> String {
    if bytes >= 1 << 20 && bytes % (1 << 20) == 0 {
        format!("{}m", bytes >> 20)
    } else if bytes >= 1 << 10 {
        format!("{}k", bytes >> 10)
    } else {
        bytes.to_string()
    }
}

impl SevenZReader {
    pub fn open(path: &Path, password: Option<&str>) -> Result<SevenZReader> {
        let mut source = PReader::open(path).map_err(|e| Error::io_at(path, e))?;
        let physical_size = source.len();
        let pw = password.map(Password::from).unwrap_or_else(Password::empty);
        // Read without a password first: if that works the headers are not encrypted.
        let (archive, encrypted_headers) = match Archive::read(&mut source, &Password::empty()) {
            Ok(a) => (a, false),
            Err(e) => {
                let err = Error::from(e);
                if !err.needs_password() {
                    return Err(err);
                }
                if password.is_none() {
                    return Err(Error::PasswordRequired);
                }
                let a = Archive::read(&mut source, &pw).map_err(|e| match Error::from(e) {
                    Error::PasswordRequired => Error::WrongPassword,
                    other if matches!(other, Error::Archive(_) | Error::Io(_) | Error::DataError(_)) => {
                        Error::WrongPassword
                    }
                    other => other,
                })?;
                (a, true)
            }
        };

        let block_methods: Vec<String> = archive
            .blocks
            .iter()
            .map(|b| {
                b.ordered_coder_iter()
                    .map(|(_, c)| coder_name(c.encoder_method_id(), c.properties()))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();

        // Files per block: in a solid block the packed size covers all of its files,
        // so a per-file packed size is only meaningful for single-file blocks.
        let mut files_in_block = vec![0usize; archive.blocks.len()];
        for b in archive.stream_map.file_block_index.iter().flatten() {
            if let Some(n) = files_in_block.get_mut(*b) {
                *n += 1;
            }
        }
        let mut entries = Vec::with_capacity(archive.files.len());
        let mut has_encrypted = false;
        for (i, f) in archive.files.iter().enumerate() {
            let attrs = f.windows_attributes;
            let mode = (f.has_windows_attributes && attrs & FILE_ATTRIBUTE_UNIX_EXTENSION != 0)
                .then_some(attrs >> 16);
            let kind = if f.is_directory || (f.has_windows_attributes && attrs & FILE_ATTRIBUTE_DIRECTORY != 0) {
                EntryKind::Dir
            } else if mode.is_some_and(|m| m & S_IFMT == S_IFLNK) {
                EntryKind::Symlink
            } else {
                EntryKind::File
            };
            let encrypted = archive.is_file_encrypted(i);
            has_encrypted |= encrypted;
            let block = archive.stream_map.file_block_index.get(i).copied().flatten();
            entries.push(Entry {
                path: normalize_name(&f.name, true),
                kind,
                size: f.size,
                packed: (f.compressed_size > 0 && block.is_some_and(|b| files_in_block.get(b) == Some(&1)))
                    .then_some(f.compressed_size),
                mtime: if f.has_last_modified_date {
                    Timestamp::from_nt(u64::from(f.last_modified_date))
                } else {
                    None
                },
                mode,
                crc: f.has_crc.then_some(f.crc as u32),
                encrypted,
                method: block.and_then(|b| block_methods.get(b).cloned()),
                link: None,
                index: i,
            });
        }

        let mut method = block_methods.first().cloned().unwrap_or_default();
        if block_methods.iter().any(|m| m != &method) {
            method.push_str(" (mixed)");
        }
        let info = ArchiveInfo {
            path: path.to_path_buf(),
            format: Some(Format::SevenZ),
            format_name: "7z".into(),
            physical_size,
            method,
            solid: archive.is_solid,
            blocks: archive.blocks.len(),
            encrypted_headers,
            has_encrypted,
            comment: None,
        };
        Ok(SevenZReader {
            info,
            entries,
            archive: Arc::new(archive),
            source,
            password: pw,
        })
    }
}

/// Error raised inside the decoder callback, carried out separately.
fn stop_marker() -> sevenz_rust2::Error {
    sevenz_rust2::Error::Other("stopped by sink".into())
}

impl ArchiveReader for SevenZReader {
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
        let archive = self.archive.clone();
        let map = &archive.stream_map;

        // Members without data (folders, empty files) need no decoding.
        let mut blocks_needed: Vec<usize> = Vec::new();
        let mut last_selected: HashMap<usize, usize> = HashMap::new();
        for (i, e) in self.entries.iter().enumerate() {
            if !selection.contains(i) {
                continue;
            }
            match map.file_block_index[i] {
                Some(b) if archive.files[i].has_stream => {
                    let last = last_selected.entry(b).or_insert(i);
                    if i > *last {
                        *last = i;
                    }
                    if !blocks_needed.contains(&b) {
                        blocks_needed.push(b);
                    }
                }
                _ => {
                    match e.kind {
                        EntryKind::Dir => sink.dir(e)?,
                        EntryKind::Symlink => sink.symlink(e, "")?,
                        _ => {
                            if let Some(out) = sink.file(e)? {
                                out.finish()?;
                            }
                        }
                    }
                    progress.add_files(1);
                }
            }
        }
        blocks_needed.sort_unstable();

        let threads = threads.max(1);
        let per_block_threads = crate::fsutil::lzma_decode_threads(threads / blocks_needed.len().max(1)) as u32;
        let fatal: Mutex<Option<Error>> = Mutex::new(None);
        let entries = &self.entries;
        let password = &self.password;
        let source = &self.source;

        let decode_block = |block: usize| {
            if progress.is_cancelled() || fatal.lock().map(|f| f.is_some()).unwrap_or(true) {
                return;
            }
            let mut reader = source.clone();
            let start = map.block_first_file_index[block];
            let last = last_selected.get(&block).copied().unwrap_or(start);
            let mut idx = start;
            let mut sink_err: Option<Error> = None;
            let decoder = BlockDecoder::new(per_block_threads, block, &archive, password, &mut reader);
            let res = decoder.for_each_entries(&mut |_f: &ArchiveEntry, data: &mut dyn Read| {
                let i = idx;
                idx += 1;
                if i > last {
                    return Ok(false);
                }
                if !selection.contains(i) {
                    // Solid stream: data is decoded and discarded by the decoder.
                    return Ok(true);
                }
                let e = &entries[i];
                let r = (|| -> Result<()> {
                    progress.checkpoint()?;
                    match e.kind {
                        EntryKind::Dir => sink.dir(e)?,
                        EntryKind::Symlink => {
                            let mut target = String::new();
                            data.read_to_string(&mut target).map_err(from_io)?;
                            sink.symlink(e, &target)?;
                            progress.add_bytes(e.size);
                        }
                        _ => {
                            progress.set_current(&e.path);
                            match sink.file(e)? {
                                Some(mut out) => {
                                    copy_stream(data, &mut out, progress).map_err(from_io)?;
                                    out.finish()?;
                                }
                                None => progress.add_bytes(e.size),
                            }
                        }
                    }
                    progress.add_files(1);
                    Ok(())
                })();
                match r {
                    Ok(()) => Ok(true),
                    Err(err) => {
                        sink_err = Some(err);
                        Err(stop_marker())
                    }
                }
            });
            let err = match (sink_err, res) {
                (Some(e), _) => Some(e),
                (None, Err(e)) => Some(Error::from(e)),
                (None, Ok(_)) => None,
            };
            if let Some(err) = err {
                match err {
                    Error::Cancelled | Error::PasswordRequired | Error::WrongPassword => {
                        if let Ok(mut f) = fatal.lock() {
                            f.get_or_insert(err);
                        }
                    }
                    Error::Io(io) if io.kind() == io::ErrorKind::Other || io.kind() == io::ErrorKind::InvalidData => {
                        let name = entries.get(idx.saturating_sub(1)).map(|e| e.path.as_str()).unwrap_or("?");
                        progress.error(format!("{name}: data error ({io})"));
                    }
                    other => {
                        let name = entries.get(idx.saturating_sub(1)).map(|e| e.path.as_str()).unwrap_or("?");
                        progress.error(format!("{name}: {other}"));
                    }
                }
            }
        };

        if blocks_needed.len() <= 1 || threads == 1 {
            for &b in &blocks_needed {
                decode_block(b);
            }
        } else {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads.min(blocks_needed.len()))
                .build()
                .map_err(|e| Error::archive(e.to_string()))?;
            pool.install(|| blocks_needed.par_iter().for_each(|&b| decode_block(b)));
        }

        if let Some(err) = fatal.into_inner().ok().flatten() {
            return Err(err);
        }
        progress.checkpoint()
    }
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

/// LZMA2 settings for a 7-Zip style level (0..=9).
struct LevelParams {
    preset: u32,
    dict: u32,
}

fn level_params(level: u32) -> LevelParams {
    // Dictionary sizes follow 7-Zip's defaults for the same level.
    match level {
        0 | 1 => LevelParams { preset: 1, dict: 256 << 10 },
        2 => LevelParams { preset: 2, dict: 1 << 20 },
        3 => LevelParams { preset: 3, dict: 4 << 20 },
        4 => LevelParams { preset: 4, dict: 8 << 20 },
        5 | 6 => LevelParams { preset: 5, dict: 16 << 20 },
        7 => LevelParams { preset: 7, dict: 32 << 20 },
        8 => LevelParams { preset: 8, dict: 64 << 20 },
        _ => LevelParams { preset: 9, dict: 64 << 20 },
    }
}

struct CountingFile<'a> {
    inner: File,
    progress: &'a Progress,
}

impl Write for CountingFile<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.progress.add_packed(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl io::Seek for CountingFile<'_> {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn to_7z_entry(item: &SourceItem) -> ArchiveEntry {
    let mut e = match item.kind {
        SourceKind::Dir => ArchiveEntry::new_directory(&item.name),
        _ => ArchiveEntry::new_file(&item.name),
    };
    if let Some(t) = item.mtime {
        e.last_modified_date = NtTime::from(t.to_nt());
        e.has_last_modified_date = true;
    }
    let ftype = match item.kind {
        SourceKind::Dir => 0o040000,
        SourceKind::Symlink(_) => S_IFLNK,
        SourceKind::File => 0o100000,
    };
    let mode = (item.mode & 0o7777) | ftype;
    let mut attrs = if matches!(item.kind, SourceKind::Dir) { FILE_ATTRIBUTE_DIRECTORY } else { 0x20 };
    if mode & 0o222 == 0 {
        attrs |= 0x1;
    }
    e.has_windows_attributes = true;
    e.windows_attributes = attrs | FILE_ATTRIBUTE_UNIX_EXTENSION | (mode << 16);
    e
}

/// Byte source for one member: file contents (read ahead for small files) or a
/// symlink target.
enum MemberData {
    File(FileSource),
    Bytes(io::Cursor<Vec<u8>>),
    /// Contents come from the read-ahead queue on first read.
    Ahead {
        idx: usize,
        item: SourceItem,
        prefetch: Arc<Prefetch>,
        progress: Arc<Progress>,
        src: Option<FileSource>,
    },
}

impl Read for MemberData {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            MemberData::File(f) => f.read(buf),
            MemberData::Bytes(c) => c.read(buf),
            MemberData::Ahead {
                idx,
                item,
                prefetch,
                progress,
                src,
            } => {
                if src.is_none() {
                    *src = Some(FileSource::prefetched(item, prefetch.take(*idx)?, progress));
                }
                src.as_mut().unwrap().read(buf)
            }
        }
    }
}

fn member_data(idx: usize, item: &SourceItem, prefetch: &Arc<Prefetch>, progress: &Arc<Progress>) -> MemberData {
    match &item.kind {
        SourceKind::Symlink(target) => MemberData::Bytes(io::Cursor::new(target.clone().into_bytes())),
        _ if prefetchable(item) => MemberData::Ahead {
            idx,
            item: item.clone(),
            prefetch: prefetch.clone(),
            progress: progress.clone(),
            src: None,
        },
        _ => MemberData::File(FileSource::new(item, progress)),
    }
}

fn prefetchable(item: &SourceItem) -> bool {
    matches!(item.kind, SourceKind::File) && item.size > 0 && item.size <= PREFETCH_MAX_FILE
}

/// Write a 7z archive. Members are grouped into solid blocks; each block is one
/// LZMA2 stream compressed by a pool of threads (independent chunks, like 7-Zip -mmt).
pub fn write(
    out_path: &Path,
    items: &[SourceItem],
    opts: &CreateOptions,
    progress: &Arc<Progress>,
) -> Result<()> {
    let file = File::create(out_path).map_err(|e| Error::io_at(out_path, e))?;
    let mut writer = ArchiveWriter::new(CountingFile { inner: file, progress })?;

    let threads = opts.effective_threads();
    let level = opts.level.min(9);
    let total_data: u64 = items.iter().map(|i| i.data_len()).sum();

    let mut methods: Vec<EncoderConfiguration> = Vec::new();
    if let Some(pw) = opts.password.as_deref().filter(|p| !p.is_empty()) {
        methods.push(AesEncoderOptions::new(Password::from(pw)).into());
        writer.set_encrypt_header(opts.encrypt_names);
    } else {
        writer.set_encrypt_header(false);
    }

    if level == 0 {
        methods.push(EncoderConfiguration::new(EncoderMethod::COPY));
    } else {
        let p = level_params(level);
        // No point in a dictionary larger than the data.
        let dict = p.dict.min((total_data.max(1 << 16)).next_power_of_two().min(u32::MAX as u64 / 2) as u32).max(1 << 16);
        // Chunk = unit of parallelism. 4x dict like 7-Zip, smaller when that would
        // leave cores idle.
        let chunk = crate::formats::stream::balanced_unit(total_data, threads, (dict as u64).max(1 << 20), (dict as u64 * 4).max(1 << 20));

        // Respect memory: each worker holds a match finder (~10x dict) plus its chunk.
        let mut lo = lzma_rust2::LzmaOptions::with_preset(p.preset);
        lo.dict_size = dict;
        let enc_mem = lo.get_memory_usage() as u64 * 1024;
        let per_thread = enc_mem + chunk * 2;
        let budget = crate::fsutil::encoder_memory_budget();
        let max_by_mem = (budget / per_thread.max(1)).max(1) as usize;
        let workers = threads.min(max_by_mem).max(1);

        let mut lz = if workers > 1 && total_data > chunk {
            Lzma2Options::from_level_mt(p.preset, workers as u32, chunk)
        } else {
            Lzma2Options::from_level(p.preset)
        };
        lz.set_dictionary_size(dict);
        methods.push(lz.into());
    }
    writer.set_content_methods(methods);

    // Empty members first: they belong to no block.
    let mut data_idx: Vec<usize> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        if item.data_len() == 0 && !matches!(item.kind, SourceKind::Symlink(_)) {
            writer
                .push_archive_entry::<io::Empty>(to_7z_entry(item), None)
                .map_err(|e| progress.map_err(e.into()))?;
            progress.add_files(1);
        } else {
            data_idx.push(i);
        }
    }

    // 7-Zip sorts solid input by extension: similar files compress better together.
    if opts.solid {
        data_idx.sort_by(|&a, &b| {
            let (a, b) = (&items[a], &items[b]);
            ext_key(&a.name).cmp(ext_key(&b.name)).then_with(|| a.name.cmp(&b.name))
        });
    }
    // Small files are read ahead, in exactly the order the encoder consumes them.
    let order: Vec<usize> = data_idx.iter().copied().filter(|&i| prefetchable(&items[i])).collect();
    let prefetch = Arc::new(Prefetch::start(Arc::new(items.to_vec()), order, threads, progress));
    let data_items: Vec<(usize, &SourceItem)> = data_idx.iter().map(|&i| (i, &items[i])).collect();

    let solid_limit: u64 = if opts.solid { 4 << 30 } else { 0 };
    let mut start = 0;
    while start < data_items.len() {
        progress.checkpoint()?;
        let mut end = start + 1;
        if opts.solid {
            let mut size = data_items[start].1.data_len();
            while end < data_items.len() && size + data_items[end].1.data_len() <= solid_limit {
                size += data_items[end].1.data_len();
                end += 1;
            }
        }
        let group = &data_items[start..end];
        let entries: Vec<ArchiveEntry> = group.iter().map(|(_, i)| to_7z_entry(i)).collect();
        progress.set_current(&group[0].1.name);
        if group.len() == 1 {
            let data = member_data(group[0].0, group[0].1, &prefetch, progress);
            writer
                .push_archive_entry(entries.into_iter().next().unwrap(), Some(data))
                .map_err(|e| progress.map_err(e.into()))?;
        } else {
            let readers: Vec<SourceReader<MemberData>> = group
                .iter()
                .map(|&(idx, item)| SourceReader::new(member_data(idx, item, &prefetch, progress)))
                .collect();
            writer
                .push_archive_entries(entries, readers)
                .map_err(|e| progress.map_err(e.into()))?;
        }
        progress.add_files(group.len() as u64);
        start = end;
    }

    progress.set_phase(crate::progress::Phase::Finishing);
    let mut out = writer.finish().map_err(|e| progress.map_err(from_io(e)))?;
    out.flush().map_err(from_io)?;
    out.inner.sync_all().ok();
    Ok(())
}

fn ext_key(name: &str) -> &str {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base.rfind('.') {
        Some(i) if i > 0 => &base[i + 1..],
        _ => "",
    }
}
