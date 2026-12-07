//! Built-in codec benchmark (like `7z b`): compress/decompress a synthetic,
//! moderately compressible buffer with every multithreaded codec.

use std::{
    io::{Read, Write},
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    codecs::ParGzWriter,
    formats::stream::{Compression, Encoder},
    progress::Progress,
};

#[derive(Clone, Debug)]
pub struct BenchResult {
    pub codec: &'static str,
    pub level: u32,
    pub threads: usize,
    pub input: u64,
    pub output: u64,
    pub compress: Duration,
    pub decompress: Duration,
}

impl BenchResult {
    pub fn ratio(&self) -> f64 {
        self.output as f64 / self.input.max(1) as f64
    }
    pub fn compress_mbps(&self) -> f64 {
        self.input as f64 / 1e6 / self.compress.as_secs_f64().max(1e-9)
    }
    pub fn decompress_mbps(&self) -> f64 {
        self.input as f64 / 1e6 / self.decompress.as_secs_f64().max(1e-9)
    }
}

/// Text-like data with repeats at many distances, so dictionary codecs have work to do.
pub fn synthetic_data(len: usize) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "archive", "compress", "the", "of", "and", "macOS", "Rust", "thread", "block", "data", "stream",
        "file", "folder", "\n", "lzma", "deflate", "zstd", "zip", "7z", "0123456789", "ABCDEF", "{", "}",
        "fn", "let", "mut", "self", "return", "struct", "impl", ";", "(", ")", "=", "->",
    ];
    let mut v = Vec::with_capacity(len + 64);
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    while v.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if x % 11 == 0 && v.len() > 4096 {
            // Back-reference: copy an earlier run.
            let dist = (x >> 20) as usize % (v.len().min(1 << 22)) + 1;
            let run = 8 + (x >> 40) as usize % 120;
            let start = v.len() - dist;
            for k in 0..run {
                let b = v[start + k % dist];
                v.push(b);
            }
        } else if x % 5 == 0 {
            v.push((x >> 32) as u8);
        } else {
            v.extend_from_slice(WORDS[(x >> 24) as usize % WORDS.len()].as_bytes());
            v.push(b' ');
        }
    }
    v.truncate(len);
    v
}

fn run_stream(c: Compression, codec: &'static str, level: u32, threads: usize, data: &[u8]) -> std::io::Result<BenchResult> {
    let t0 = Instant::now();
    let mut enc = Encoder::new(Vec::with_capacity(data.len() / 2), c, level, threads, data.len() as u64)?;
    enc.write_all(data)?;
    let out = enc.finish()?;
    let compress = t0.elapsed();

    let tmp = std::env::temp_dir().join(format!("mx-bench-{}-{codec}", std::process::id()));
    std::fs::write(&tmp, &out)?;
    let t1 = Instant::now();
    let mut dec = crate::formats::stream::decoder(&tmp, c, threads, None).map_err(std::io::Error::other)?;
    let mut sink = Vec::with_capacity(data.len());
    dec.read_to_end(&mut sink)?;
    let decompress = t1.elapsed();
    let _ = std::fs::remove_file(&tmp);
    if sink != data {
        return Err(std::io::Error::other(format!("{codec}: round trip mismatch")));
    }
    Ok(BenchResult {
        codec,
        level,
        threads,
        input: data.len() as u64,
        output: out.len() as u64,
        compress,
        decompress,
    })
}

fn run_lzma2(level: u32, threads: usize, data: &[u8]) -> std::io::Result<BenchResult> {
    // Same settings the 7z writer uses, through a real archive round trip in memory.
    let opts = lzma_rust2::Lzma2Options::with_preset(level);
    let dict = opts.lzma_options.dict_size;
    let chunk = ((dict as u64) * 4).min((data.len() as u64 / threads as u64).max(dict as u64)).max(1 << 20);
    let t0 = Instant::now();
    let mut o = opts.clone();
    o.set_chunk_size(std::num::NonZeroU64::new(chunk));
    let mut w = lzma_rust2::Lzma2WriterMt::new(Vec::new(), o, threads as u32)?;
    w.write_all(data)?;
    let out = w.finish()?;
    let compress = t0.elapsed();
    let t1 = Instant::now();
    let mut r = lzma_rust2::Lzma2ReaderMt::new(std::io::Cursor::new(&out), dict, None, threads as u32);
    let mut sink = Vec::with_capacity(data.len());
    r.read_to_end(&mut sink)?;
    let decompress = t1.elapsed();
    if sink != data {
        return Err(std::io::Error::other("lzma2: round trip mismatch"));
    }
    Ok(BenchResult {
        codec: "LZMA2 (7z)",
        level,
        threads,
        input: data.len() as u64,
        output: out.len() as u64,
        compress,
        decompress,
    })
}

/// Run all codecs; `on_result` is called as each finishes.
pub fn run(size_mb: usize, threads: usize, progress: &Arc<Progress>, mut on_result: impl FnMut(&BenchResult)) -> std::io::Result<Vec<BenchResult>> {
    let data = synthetic_data(size_mb.max(1) << 20);
    let mut results = Vec::new();
    let jobs: Vec<(&'static str, Box<dyn Fn(&[u8]) -> std::io::Result<BenchResult>>)> = vec![
        ("LZMA2 (7z)", Box::new(move |d: &[u8]| run_lzma2(5, threads, d))),
        ("Deflate (zip/gz)", Box::new(move |d: &[u8]| run_stream(Compression::Gz, "Deflate (zip/gz)", 6, threads, d))),
        ("Zstandard", Box::new(move |d: &[u8]| run_stream(Compression::Zst, "Zstandard", 3, threads, d))),
        ("XZ", Box::new(move |d: &[u8]| run_stream(Compression::Xz, "XZ", 6, threads, d))),
        ("BZip2", Box::new(move |d: &[u8]| run_stream(Compression::Bz2, "BZip2", 9, threads, d))),
    ];
    progress.set_totals(jobs.len() as u64, jobs.len() as u64);
    for (name, job) in jobs {
        if progress.is_cancelled() {
            break;
        }
        progress.set_current(name);
        let r = job(&data)?;
        on_result(&r);
        results.push(r);
        progress.add_bytes(1);
        progress.add_files(1);
    }
    let _ = ParGzWriter::new(Vec::new(), 1, 1); // keep type linked for docs
    Ok(results)
}
