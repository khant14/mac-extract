//! Compression stream plumbing shared by tar.* and single-file formats.

use std::{
    fs::File,
    io::{self, BufReader, Read, Write},
    num::NonZeroU64,
    path::Path,
    sync::Arc,
};

use crate::{
    codecs::{ParBz2Writer, ParGzWriter},
    error::{Error, Result},
    format::Format,
    progress::Progress,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Compression {
    None,
    Gz,
    Bz2,
    Xz,
    Zst,
}

impl Compression {
    pub fn of(fmt: Format) -> Compression {
        match fmt {
            Format::TarGz | Format::Gz => Compression::Gz,
            Format::TarBz2 | Format::Bz2 => Compression::Bz2,
            Format::TarXz | Format::Xz => Compression::Xz,
            Format::TarZst | Format::Zst => Compression::Zst,
            _ => Compression::None,
        }
    }
}

/// Counts compressed bytes consumed (for progress while decoding).
pub struct CountingReader<R> {
    inner: R,
    progress: Option<Arc<Progress>>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if let Some(p) = &self.progress {
            p.add_packed(n as u64);
        }
        Ok(n)
    }
}

impl<R: io::Seek> io::Seek for CountingReader<R> {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// Open a decompressing reader for `path`.
pub fn decoder(path: &Path, c: Compression, threads: usize, progress: Option<Arc<Progress>>) -> Result<Box<dyn Read + Send>> {
    let file = File::open(path).map_err(|e| Error::io_at(path, e))?;
    let counted = CountingReader { inner: file, progress };
    Ok(match c {
        Compression::None => Box::new(BufReader::with_capacity(1 << 20, counted)),
        Compression::Gz => Box::new(flate2::read::MultiGzDecoder::new(BufReader::with_capacity(1 << 20, counted))),
        Compression::Bz2 => Box::new(bzip2::read::MultiBzDecoder::new(BufReader::with_capacity(1 << 20, counted))),
        Compression::Xz => {
            if crate::fsutil::lzma_decode_threads(threads) > 1 {
                // Multi-block files (from xz -T, pixz, MacExtract) decode in parallel.
                match lzma_rust2::XzReaderMt::new(counted, true, crate::fsutil::lzma_decode_threads(threads) as u32) {
                    Ok(r) => Box::new(r),
                    Err(_) => {
                        let f = File::open(path).map_err(|e| Error::io_at(path, e))?;
                        Box::new(lzma_rust2::XzReader::new(BufReader::with_capacity(1 << 20, f), true))
                    }
                }
            } else {
                Box::new(lzma_rust2::XzReader::new(BufReader::with_capacity(1 << 20, counted), true))
            }
        }
        Compression::Zst => {
            let mut d = zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(1 << 20, counted))
                .map_err(Error::Io)?;
            // Accept long-window frames (zstd --long) up to 2 GiB.
            let _ = d.window_log_max(31);
            Box::new(d)
        }
    })
}

pub fn zstd_level(level: u32) -> i32 {
    [1, 1, 2, 3, 5, 6, 9, 12, 16, 19][level.min(9) as usize]
}

/// A compressing writer for any supported stream format.
pub enum Encoder<W: Write> {
    Plain(io::BufWriter<W>),
    Gz(ParGzWriter<W>),
    Bz2(ParBz2Writer<W>),
    Xz(lzma_rust2::XzWriter<W>),
    XzMt(lzma_rust2::XzWriterMt<W>),
    Zst(zstd::stream::write::Encoder<'static, W>),
}

impl<W: Write> Encoder<W> {
    /// `size_hint`: expected input size (0 = unknown), used to size parallel work units.
    pub fn new(w: W, c: Compression, level: u32, threads: usize, size_hint: u64) -> io::Result<Encoder<W>> {
        let level = level.min(9);
        Ok(match c {
            Compression::None => Encoder::Plain(io::BufWriter::with_capacity(1 << 20, w)),
            Compression::Gz => Encoder::Gz(ParGzWriter::new(w, level, threads)?),
            Compression::Bz2 => Encoder::Bz2(ParBz2Writer::new(w, level.max(1), threads)?),
            Compression::Xz => {
                let mut o = lzma_rust2::XzOptions::with_preset(level);
                let dict = o.lzma_options.dict_size as u64;
                // xz-utils uses 3x dictionary blocks; with many cores, smaller blocks
                // (never below the dictionary) keep every core busy to the end.
                let block = balanced_unit(size_hint, threads, dict.max(1 << 20), (dict * 3).max(1 << 20));
                let enc_mem = o.lzma_options.get_memory_usage() as u64 * 1024;
                let max_by_mem = (crate::fsutil::encoder_memory_budget() / (enc_mem + 2 * block)).max(1) as usize;
                let workers = threads.min(max_by_mem).max(1);
                if workers > 1 {
                    o.block_size = NonZeroU64::new(block);
                    Encoder::XzMt(lzma_rust2::XzWriterMt::new(w, o, workers as u32)?)
                } else {
                    Encoder::Xz(lzma_rust2::XzWriter::new(w, o)?)
                }
            }
            Compression::Zst => {
                let mut e = zstd::stream::write::Encoder::new(w, zstd_level(level))?;
                if threads > 1 {
                    e.multithread(threads as u32)?;
                }
                e.include_checksum(true)?;
                Encoder::Zst(e)
            }
        })
    }

    pub fn finish(self) -> io::Result<W> {
        match self {
            Encoder::Plain(b) => b.into_inner().map_err(|e| e.into_error()),
            Encoder::Gz(g) => g.finish(),
            Encoder::Bz2(b) => b.finish(),
            Encoder::Xz(x) => x.finish(),
            Encoder::XzMt(x) => x.finish(),
            Encoder::Zst(z) => z.finish(),
        }
    }
}

impl<W: Write> Write for Encoder<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Encoder::Plain(w) => w.write(buf),
            Encoder::Gz(w) => w.write(buf),
            Encoder::Bz2(w) => w.write(buf),
            Encoder::Xz(w) => w.write(buf),
            Encoder::XzMt(w) => w.write(buf),
            Encoder::Zst(w) => w.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        // Flushing would end compression blocks early; data is flushed by `finish`.
        Ok(())
    }
}

/// Counts compressed bytes produced.
pub struct CountingWriter<W> {
    pub inner: W,
    pub progress: Arc<Progress>,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.progress.add_packed(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Size of a parallel work unit: about three units per worker, so uneven units
/// still balance, clamped to `[min, max]`.
pub fn balanced_unit(total: u64, workers: usize, min: u64, max: u64) -> u64 {
    if total == 0 {
        return max;
    }
    (total / (workers.max(1) as u64 * 3)).clamp(min, max.max(min))
}
