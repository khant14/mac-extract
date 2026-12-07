//! Parallel stream compressors.
//!
//! * Deflate/gzip: input is cut into chunks compressed independently on worker threads,
//!   each primed with the previous 32 KiB as dictionary and terminated by a sync flush,
//!   so concatenating them yields one standard deflate stream (the pigz technique).
//! * Bzip2: each chunk becomes a complete bzip2 stream; concatenated streams are valid
//!   (the pbzip2 technique) and every decoder handles them.

use std::{
    io::{self, Write},
    sync::Arc,
};

use flate2::{Compress, Compression, FlushCompress, Status};

use crate::pool::OrderedPool;

pub const DEFLATE_WINDOW: usize = 32 * 1024;

/// Compress one chunk of a raw deflate stream.
pub fn deflate_chunk(data: &[u8], dict: Option<&[u8]>, level: u32, last: bool) -> io::Result<Vec<u8>> {
    let mut c = Compress::new(Compression::new(level.min(9)), false);
    if let Some(d) = dict {
        c.set_dictionary(d).map_err(io::Error::other)?;
    }
    let mut out = Vec::with_capacity(data.len() / 2 + 8192);
    let flush = if last { FlushCompress::Finish } else { FlushCompress::Sync };
    loop {
        if out.capacity() - out.len() < 16 * 1024 {
            out.reserve(out.capacity().max(64 * 1024));
        }
        let consumed = c.total_in() as usize;
        let status = c.compress_vec(&data[consumed..], &mut out, flush).map_err(io::Error::other)?;
        let all_in = c.total_in() as usize == data.len();
        match status {
            Status::StreamEnd => break,
            _ if !last && all_in && out.len() < out.capacity() => break,
            _ => {}
        }
    }
    Ok(out)
}

struct DeflatedChunk {
    data: Vec<u8>,
    crc: u32,
    len: usize,
}

/// Parallel raw-deflate writer. Tracks CRC-32 and sizes of the uncompressed input.
pub struct ParDeflateWriter<W: Write> {
    inner: W,
    pool: OrderedPool<DeflatedChunk>,
    buf: Vec<u8>,
    tail: Option<Arc<Vec<u8>>>,
    level: u32,
    chunk: usize,
    crc: crc32fast::Hasher,
    total_in: u64,
    total_out: u64,
}

impl<W: Write> ParDeflateWriter<W> {
    pub fn new(inner: W, level: u32, threads: usize) -> io::Result<Self> {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads.max(1))
            .build()
            .map_err(io::Error::other)?;
        Ok(Self::with_pool(inner, level, Arc::new(pool), threads * 2 + 2, 1 << 20))
    }

    /// Use an existing thread pool (e.g. shared by all members of a zip archive).
    pub fn with_pool(inner: W, level: u32, pool: Arc<rayon::ThreadPool>, inflight: usize, chunk: usize) -> Self {
        ParDeflateWriter {
            inner,
            pool: OrderedPool::with_pool(pool, inflight),
            buf: Vec::with_capacity(chunk),
            tail: None,
            level,
            chunk: chunk.max(DEFLATE_WINDOW * 2),
            crc: crc32fast::Hasher::new(),
            total_in: 0,
            total_out: 0,
        }
    }

    fn handle(&mut self, r: io::Result<DeflatedChunk>) -> io::Result<()> {
        let c = r?;
        self.inner.write_all(&c.data)?;
        self.total_out += c.data.len() as u64;
        self.crc.combine(&crc32fast::Hasher::new_with_initial_len(c.crc, c.len as u64));
        Ok(())
    }

    fn dispatch(&mut self, last: bool) -> io::Result<()> {
        let data = std::mem::replace(&mut self.buf, if last { Vec::new() } else { Vec::with_capacity(self.chunk) });
        self.total_in += data.len() as u64;
        let dict = self.tail.take();
        if !last {
            let tail_start = data.len().saturating_sub(DEFLATE_WINDOW);
            self.tail = Some(Arc::new(data[tail_start..].to_vec()));
        }
        let level = self.level;
        let job = move || {
            let out = deflate_chunk(&data, dict.as_deref().map(|v| v.as_slice()), level, last)?;
            Ok(DeflatedChunk {
                crc: crc32fast::hash(&data),
                len: data.len(),
                data: out,
            })
        };
        if let Some(r) = self.pool.submit(job) {
            self.handle(r)?;
        }
        Ok(())
    }

    /// Flush everything; returns (inner, crc32, uncompressed size, compressed size).
    pub fn finish(mut self) -> io::Result<(W, u32, u64, u64)> {
        self.dispatch(true)?;
        while let Some(r) = self.pool.pop() {
            self.handle(r)?;
        }
        let crc = self.crc.clone().finalize();
        Ok((self.inner, crc, self.total_in, self.total_out))
    }
}

impl<W: Write> Write for ParDeflateWriter<W> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let n = data.len();
        while !data.is_empty() {
            let take = (self.chunk - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.chunk {
                self.dispatch(false)?;
            }
        }
        while let Some(r) = self.pool.try_pop() {
            self.handle(r)?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Parallel gzip writer (single gzip member, standard deflate stream inside).
pub struct ParGzWriter<W: Write> {
    inner: ParDeflateWriter<W>,
}

impl<W: Write> ParGzWriter<W> {
    pub fn new(mut inner: W, level: u32, threads: usize) -> io::Result<Self> {
        let xfl = match level {
            9 => 2,
            0 | 1 => 4,
            _ => 0,
        };
        // magic, CM=deflate, FLG=0, MTIME=0, XFL, OS=Unix
        inner.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 3])?;
        Ok(ParGzWriter {
            inner: ParDeflateWriter::new(inner, level, threads)?,
        })
    }

    pub fn finish(self) -> io::Result<W> {
        let (mut w, crc, len, _) = self.inner.finish()?;
        w.write_all(&crc.to_le_bytes())?;
        w.write_all(&(len as u32).to_le_bytes())?;
        Ok(w)
    }
}

impl<W: Write> Write for ParGzWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Parallel bzip2 writer: one complete bzip2 stream per block-sized chunk.
pub struct ParBz2Writer<W: Write> {
    inner: W,
    pool: OrderedPool<Vec<u8>>,
    buf: Vec<u8>,
    level: u32,
    chunk: usize,
}

impl<W: Write> ParBz2Writer<W> {
    pub fn new(inner: W, level: u32, threads: usize) -> io::Result<Self> {
        let level = level.clamp(1, 9);
        let chunk = level as usize * 100_000 - 1_000;
        Ok(ParBz2Writer {
            inner,
            pool: OrderedPool::new(threads, threads * 2 + 2)?,
            buf: Vec::with_capacity(chunk),
            level,
            chunk,
        })
    }

    fn dispatch(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let data = std::mem::replace(&mut self.buf, Vec::with_capacity(self.chunk));
        let level = self.level;
        let job = move || {
            let mut enc = bzip2::write::BzEncoder::new(Vec::with_capacity(data.len() / 3), bzip2::Compression::new(level));
            enc.write_all(&data)?;
            enc.finish()
        };
        if let Some(r) = self.pool.submit(job) {
            self.inner.write_all(&r?)?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<W> {
        let empty = self.buf.is_empty() && self.pool.is_empty();
        if empty {
            // Zero-length input still needs one valid (empty) stream.
            let enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::new(self.level));
            self.inner.write_all(&enc.finish()?)?;
            return Ok(self.inner);
        }
        self.dispatch()?;
        while let Some(r) = self.pool.pop() {
            self.inner.write_all(&r?)?;
        }
        Ok(self.inner)
    }
}

impl<W: Write> Write for ParBz2Writer<W> {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let n = data.len();
        while !data.is_empty() {
            let take = (self.chunk - self.buf.len()).min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.chunk {
                self.dispatch()?;
            }
        }
        while let Some(r) = self.pool.try_pop() {
            self.inner.write_all(&r?)?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn sample(n: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(n);
        let mut x: u32 = 12345;
        while v.len() < n {
            x = x.wrapping_mul(1103515245).wrapping_add(12345);
            let word = ["alpha ", "beta ", "gamma ", "delta ", "\n", "epsilon "][(x >> 16) as usize % 6];
            v.extend_from_slice(word.as_bytes());
            if x % 7 == 0 {
                v.push((x >> 8) as u8);
            }
        }
        v.truncate(n);
        v
    }

    #[test]
    fn pargz_roundtrip() {
        for size in [0usize, 1, 1000, (1 << 20) - 1, 1 << 20, (3 << 20) + 17] {
            let data = sample(size);
            let mut w = ParGzWriter::new(Vec::new(), 6, 4).unwrap();
            w.write_all(&data).unwrap();
            let gz = w.finish().unwrap();
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&gz[..]).read_to_end(&mut out).unwrap();
            assert_eq!(out, data, "size {size}");
        }
    }

    #[test]
    fn parbz2_roundtrip() {
        for size in [0usize, 10, 2_000_000] {
            let data = sample(size);
            let mut w = ParBz2Writer::new(Vec::new(), 9, 4).unwrap();
            w.write_all(&data).unwrap();
            let bz = w.finish().unwrap();
            let mut out = Vec::new();
            bzip2::read::MultiBzDecoder::new(&bz[..]).read_to_end(&mut out).unwrap();
            assert_eq!(out, data, "size {size}");
        }
    }
}
