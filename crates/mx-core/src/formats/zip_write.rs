//! Parallel ZIP writer.
//!
//! * Small members are read, compressed (and encrypted) as independent jobs on all cores.
//! * Large members are split into 1 MiB chunks compressed in parallel into a single
//!   standard deflate stream (see `codecs`), so even one huge file uses every core.
//! * Headers are patched in place after streaming, so no data descriptors are needed.
//! * Writes ZIP64 records when required, Unix permissions + symlinks (made-by = Unix),
//!   extended timestamps, UTF-8 names, and WinZip AES-256 (AE-2) encryption.
//!
//! The central directory lists members in input order even though local records are
//! written in completion order.

use std::{
    fs::File,
    io::{self, BufWriter, Read, Write},
    os::unix::fs::FileExt,
    path::Path,
    sync::Arc,
};

use aes::{
    Aes256,
    cipher::{BlockCipherEncrypt, KeyInit},
};
use hmac::{Hmac, Mac};
use sha1::Sha1;

use crate::{
    codecs::{ParDeflateWriter, deflate_chunk},
    create::{CreateOptions, FileSource, SourceItem, SourceKind},
    entry::{S_IFDIR, S_IFLNK, S_IFREG, Timestamp},
    error::{Error, Result, from_io},
    pool::OrderedPool,
    progress::Progress,
};

const SMALL_FILE: u64 = 1 << 20;
const CHUNK: usize = 1 << 20;
const ZIP64_THRESHOLD: u64 = 0xF000_0000;

const METHOD_STORE: u16 = 0;
const METHOD_DEFLATE: u16 = 8;
const METHOD_AES: u16 = 99;

const FLAG_ENCRYPTED: u16 = 1;
const FLAG_UTF8: u16 = 1 << 11;

const VERSION_MADE_BY: u16 = (3 << 8) | 63; // Unix, spec 6.3

// ---------------------------------------------------------------------------
// WinZip AES (AE-2, 256-bit)
// ---------------------------------------------------------------------------

const AES_SALT_LEN: usize = 16;
const AES_MAC_LEN: usize = 10;
const KS_BLOCKS: usize = 64;

struct AesCtr {
    cipher: Aes256,
    counter: u128,
    ks: [u8; 16 * KS_BLOCKS],
    pos: usize,
    mac: Hmac<Sha1>,
}

impl AesCtr {
    /// Derive keys; returns the cipher state plus the header (salt + password verifier).
    fn new(password: &[u8]) -> io::Result<(AesCtr, [u8; AES_SALT_LEN + 2])> {
        let mut salt = [0u8; AES_SALT_LEN];
        getrandom::fill(&mut salt).map_err(|e| io::Error::other(e.to_string()))?;
        let mut derived = [0u8; 66];
        pbkdf2::pbkdf2_hmac::<Sha1>(password, &salt, 1000, &mut derived);
        let cipher = Aes256::new_from_slice(&derived[..32]).map_err(|_| io::Error::other("aes key"))?;
        let mac = <Hmac<Sha1> as hmac::KeyInit>::new_from_slice(&derived[32..64]).map_err(|_| io::Error::other("hmac key"))?;
        let mut header = [0u8; AES_SALT_LEN + 2];
        header[..AES_SALT_LEN].copy_from_slice(&salt);
        header[AES_SALT_LEN..].copy_from_slice(&derived[64..66]);
        Ok((
            AesCtr {
                cipher,
                counter: 1,
                ks: [0; 16 * KS_BLOCKS],
                pos: 16 * KS_BLOCKS,
                mac,
            },
            header,
        ))
    }

    fn refill(&mut self) {
        let mut blocks: [aes::cipher::Block<Aes256>; KS_BLOCKS] = std::array::from_fn(|_| Default::default());
        for b in blocks.iter_mut() {
            b.copy_from_slice(&self.counter.to_le_bytes());
            self.counter += 1;
        }
        self.cipher.encrypt_blocks(&mut blocks);
        for (i, b) in blocks.iter().enumerate() {
            self.ks[i * 16..i * 16 + 16].copy_from_slice(b);
        }
        self.pos = 0;
    }

    /// Encrypt in place and feed the ciphertext to the MAC.
    fn encrypt(&mut self, data: &mut [u8]) {
        let mut rest = &mut data[..];
        while !rest.is_empty() {
            if self.pos == self.ks.len() {
                self.refill();
            }
            let n = (self.ks.len() - self.pos).min(rest.len());
            let (head, tail) = rest.split_at_mut(n);
            for (d, k) in head.iter_mut().zip(&self.ks[self.pos..self.pos + n]) {
                *d ^= *k;
            }
            self.pos += n;
            rest = tail;
        }
        self.mac.update(data);
    }

    fn finish(self) -> [u8; AES_MAC_LEN] {
        let tag = self.mac.finalize().into_bytes();
        let mut out = [0u8; AES_MAC_LEN];
        out.copy_from_slice(&tag[..AES_MAC_LEN]);
        out
    }
}

fn aes_encrypt_buffer(mut data: Vec<u8>, password: &[u8]) -> io::Result<Vec<u8>> {
    let (mut ctr, header) = AesCtr::new(password)?;
    ctr.encrypt(&mut data);
    let mac = ctr.finish();
    let mut out = Vec::with_capacity(header.len() + data.len() + AES_MAC_LEN);
    out.extend_from_slice(&header);
    out.extend_from_slice(&data);
    out.extend_from_slice(&mac);
    Ok(out)
}

/// Streaming AES writer used for large members.
struct AesWriter<W: Write> {
    inner: W,
    ctr: AesCtr,
    buf: Vec<u8>,
}

impl<W: Write> AesWriter<W> {
    fn new(mut inner: W, password: &[u8]) -> io::Result<Self> {
        let (ctr, header) = AesCtr::new(password)?;
        inner.write_all(&header)?;
        Ok(AesWriter {
            inner,
            ctr,
            buf: Vec::with_capacity(64 * 1024),
        })
    }

    fn finish(mut self) -> io::Result<W> {
        let mac = self.ctr.finish();
        self.inner.write_all(&mac)?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for AesWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.clear();
        self.buf.extend_from_slice(data);
        self.ctr.encrypt(&mut self.buf);
        self.inner.write_all(&self.buf)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// ---------------------------------------------------------------------------
// Output with position tracking and in-place patching
// ---------------------------------------------------------------------------

struct Out {
    w: BufWriter<File>,
    pos: u64,
    progress: Arc<Progress>,
}

impl Out {
    fn patch(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        self.w.flush()?;
        self.w.get_ref().write_all_at(bytes, at)
    }
}

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.w.write(buf)?;
        self.pos += n as u64;
        self.progress.add_packed(n as u64);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

struct CdEntry {
    idx: usize,
    name: Vec<u8>,
    flags: u16,
    method: u16,
    version_needed: u16,
    time: u16,
    date: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    offset: u64,
    external: u32,
    mtime: Option<u32>,
    aes_method: Option<u16>,
    zip64_local: bool,
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

fn ut_extra(v: &mut Vec<u8>, mtime: Option<u32>) {
    if let Some(t) = mtime {
        put16(v, 0x5455);
        put16(v, 5);
        v.push(1);
        put32(v, t);
    }
}

fn aes_extra(v: &mut Vec<u8>, method: Option<u16>) {
    if let Some(m) = method {
        put16(v, 0x9901);
        put16(v, 7);
        put16(v, 2); // AE-2
        v.extend_from_slice(b"AE");
        v.push(3); // AES-256
        put16(v, m);
    }
}

/// Local header. With `zip64`, sizes live in a ZIP64 extra (patched later).
fn local_header(e: &CdEntry) -> Vec<u8> {
    let mut extra = Vec::new();
    if e.zip64_local {
        put16(&mut extra, 0x0001);
        put16(&mut extra, 16);
        put64(&mut extra, e.usize);
        put64(&mut extra, e.csize);
    }
    ut_extra(&mut extra, e.mtime);
    aes_extra(&mut extra, e.aes_method);

    let mut h = Vec::with_capacity(30 + e.name.len() + extra.len());
    put32(&mut h, 0x04034b50);
    put16(&mut h, e.version_needed);
    put16(&mut h, e.flags);
    put16(&mut h, e.method);
    put16(&mut h, e.time);
    put16(&mut h, e.date);
    put32(&mut h, e.crc);
    if e.zip64_local {
        put32(&mut h, 0xFFFF_FFFF);
        put32(&mut h, 0xFFFF_FFFF);
    } else {
        put32(&mut h, e.csize as u32);
        put32(&mut h, e.usize as u32);
    }
    put16(&mut h, e.name.len() as u16);
    put16(&mut h, extra.len() as u16);
    h.extend_from_slice(&e.name);
    h.extend_from_slice(&extra);
    h
}

fn central_header(e: &CdEntry) -> Vec<u8> {
    let big_u = e.zip64_local || e.usize >= 0xFFFF_FFFF;
    let big_c = e.zip64_local || e.csize >= 0xFFFF_FFFF;
    let big_o = e.offset >= 0xFFFF_FFFF;
    let mut extra = Vec::new();
    if big_u || big_c || big_o {
        let mut z = Vec::new();
        if big_u {
            put64(&mut z, e.usize);
        }
        if big_c {
            put64(&mut z, e.csize);
        }
        if big_o {
            put64(&mut z, e.offset);
        }
        put16(&mut extra, 0x0001);
        put16(&mut extra, z.len() as u16);
        extra.extend_from_slice(&z);
    }
    ut_extra(&mut extra, e.mtime);
    aes_extra(&mut extra, e.aes_method);

    let mut h = Vec::with_capacity(46 + e.name.len() + extra.len());
    put32(&mut h, 0x02014b50);
    put16(&mut h, VERSION_MADE_BY);
    put16(&mut h, e.version_needed);
    put16(&mut h, e.flags);
    put16(&mut h, e.method);
    put16(&mut h, e.time);
    put16(&mut h, e.date);
    put32(&mut h, e.crc);
    put32(&mut h, if big_c { 0xFFFF_FFFF } else { e.csize as u32 });
    put32(&mut h, if big_u { 0xFFFF_FFFF } else { e.usize as u32 });
    put16(&mut h, e.name.len() as u16);
    put16(&mut h, extra.len() as u16);
    put16(&mut h, 0); // comment
    put16(&mut h, 0); // disk
    put16(&mut h, 0); // internal attrs
    put32(&mut h, e.external);
    put32(&mut h, if big_o { 0xFFFF_FFFF } else { e.offset as u32 });
    h.extend_from_slice(&e.name);
    h.extend_from_slice(&extra);
    h
}

fn base_entry(idx: usize, item: &SourceItem, encrypted: bool) -> CdEntry {
    let mut name = item.name.clone().into_bytes();
    let (type_bits, dos) = match item.kind {
        SourceKind::Dir => {
            name.push(b'/');
            (S_IFDIR, 0x10)
        }
        SourceKind::Symlink(_) => (S_IFLNK, 0),
        SourceKind::File => (S_IFREG, 0),
    };
    let mut flags = 0;
    if !name.is_ascii() {
        flags |= FLAG_UTF8;
    }
    if encrypted {
        flags |= FLAG_ENCRYPTED;
    }
    let mtime = item.mtime.unwrap_or(Timestamp::from_unix(315_532_800));
    let (date, time) = mtime.to_dos();
    CdEntry {
        idx,
        name,
        flags,
        method: METHOD_STORE,
        version_needed: if encrypted { 51 } else { 20 },
        time,
        date,
        crc: 0,
        csize: 0,
        usize: 0,
        offset: 0,
        external: (((item.mode & 0o7777) | type_bits) << 16) | dos,
        mtime: u32::try_from(mtime.secs).ok(),
        aes_method: None,
        zip64_local: false,
    }
}

/// Result of compressing a small member on a worker thread.
struct Prepared {
    idx: usize,
    crc: u32,
    usize: u64,
    method: u16,
    payload: Vec<u8>,
}

fn prepare_small(idx: usize, item: &SourceItem, level: u32, password: Option<&[u8]>) -> io::Result<Prepared> {
    let data = match &item.kind {
        SourceKind::Symlink(t) => t.clone().into_bytes(),
        _ => std::fs::read(&item.path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", item.path.display())))?,
    };
    let crc = crc32fast::hash(&data);
    let usize = data.len() as u64;
    let (method, mut payload) = if level == 0 || data.len() < 8 {
        (METHOD_STORE, data)
    } else {
        let compressed = deflate_chunk(&data, None, level, true)?;
        if compressed.len() < data.len() { (METHOD_DEFLATE, compressed) } else { (METHOD_STORE, data) }
    };
    if let Some(pw) = password {
        payload = aes_encrypt_buffer(payload, pw)?;
    }
    Ok(Prepared {
        idx,
        crc,
        usize,
        method,
        payload,
    })
}

fn write_prepared(out: &mut Out, cd: &mut Vec<CdEntry>, items: &[SourceItem], p: Prepared, encrypted: bool) -> io::Result<()> {
    // Link targets are metadata like names (which zip never hides); leaving them
    // unencrypted keeps the archive readable by libarchive-based tools.
    let encrypted = encrypted && !matches!(items[p.idx].kind, SourceKind::Symlink(_));
    let mut e = base_entry(p.idx, &items[p.idx], encrypted);
    e.offset = out.pos;
    e.usize = p.usize;
    e.csize = p.payload.len() as u64;
    if encrypted {
        e.method = METHOD_AES;
        e.aes_method = Some(p.method);
        e.crc = 0; // AE-2: integrity comes from the HMAC
    } else {
        e.method = p.method;
        e.crc = p.crc;
    }
    out.write_all(&local_header(&e))?;
    out.write_all(&p.payload)?;
    cd.push(e);
    Ok(())
}

/// Stream a member body through deflate (parallel chunks) or store; returns (sink, crc, size).
fn compress_body<W: Write>(
    sink: W,
    src: &mut FileSource,
    method: u16,
    level: u32,
    pool: &Arc<rayon::ThreadPool>,
    threads: usize,
) -> io::Result<(W, u32, u64)> {
    let mut buf = vec![0u8; CHUNK];
    if method == METHOD_DEFLATE {
        let mut dw = ParDeflateWriter::with_pool(sink, level, pool.clone(), threads * 2 + 2, CHUNK);
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dw.write_all(&buf[..n])?;
        }
        let (sink, crc, n, _) = dw.finish()?;
        Ok((sink, crc, n))
    } else {
        let mut sink = sink;
        let mut crc = crc32fast::Hasher::new();
        let mut total = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            crc.update(&buf[..n]);
            total += n as u64;
            sink.write_all(&buf[..n])?;
        }
        Ok((sink, crc.finalize(), total))
    }
}

#[allow(clippy::too_many_arguments)]
fn write_large(
    out: &mut Out,
    cd: &mut Vec<CdEntry>,
    idx: usize,
    item: &SourceItem,
    level: u32,
    password: Option<&[u8]>,
    pool: &Arc<rayon::ThreadPool>,
    threads: usize,
    progress: &Arc<Progress>,
) -> io::Result<()> {
    let encrypted = password.is_some();
    let mut e = base_entry(idx, item, encrypted);
    let method = if level == 0 { METHOD_STORE } else { METHOD_DEFLATE };
    e.offset = out.pos;
    e.zip64_local = item.size > ZIP64_THRESHOLD;
    if e.zip64_local {
        e.version_needed = e.version_needed.max(45);
    }
    if encrypted {
        e.method = METHOD_AES;
        e.aes_method = Some(method);
    } else {
        e.method = method;
    }
    let header = local_header(&e);
    out.write_all(&header)?;
    let data_start = out.pos;

    let mut src = FileSource::new(item, progress);
    let (crc, total_in) = match password {
        Some(pw) => {
            let aes = AesWriter::new(&mut *out, pw)?;
            let (aes, crc, n) = compress_body(aes, &mut src, method, level, pool, threads)?;
            aes.finish()?;
            (crc, n)
        }
        None => {
            let (_, crc, n) = compress_body(&mut *out, &mut src, method, level, pool, threads)?;
            (crc, n)
        }
    };

    e.usize = total_in;
    e.csize = out.pos - data_start;
    e.crc = if encrypted { 0 } else { crc };
    if !e.zip64_local && (e.csize >= 0xFFFF_FFFF || e.usize >= 0xFFFF_FFFF) {
        return Err(io::Error::other(format!("{}: grew past 4 GiB while compressing", item.name)));
    }
    // Patch CRC and sizes into the local header.
    let mut fix = Vec::with_capacity(12);
    put32(&mut fix, e.crc);
    if e.zip64_local {
        put32(&mut fix, 0xFFFF_FFFF);
        put32(&mut fix, 0xFFFF_FFFF);
    } else {
        put32(&mut fix, e.csize as u32);
        put32(&mut fix, e.usize as u32);
    }
    out.patch(e.offset + 14, &fix)?;
    if e.zip64_local {
        let mut z = Vec::with_capacity(16);
        put64(&mut z, e.usize);
        put64(&mut z, e.csize);
        let extra_at = e.offset + 30 + e.name.len() as u64 + 4;
        out.patch(extra_at, &z)?;
    }
    cd.push(e);
    Ok(())
}

pub fn write(out_path: &Path, items: &[SourceItem], opts: &CreateOptions, progress: &Arc<Progress>) -> Result<()> {
    let file = File::create(out_path).map_err(|e| Error::io_at(out_path, e))?;
    let mut out = Out {
        w: BufWriter::with_capacity(1 << 20, file),
        pos: 0,
        progress: progress.clone(),
    };
    let threads = opts.effective_threads();
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("mx-zip-{i}"))
            .build()
            .map_err(|e| Error::archive(e.to_string()))?,
    );
    let level = opts.level.min(9);
    let password: Option<Arc<Vec<u8>>> = opts
        .password
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|p| Arc::new(p.as_bytes().to_vec()));
    let encrypted = password.is_some();
    let items_arc: Arc<Vec<SourceItem>> = Arc::new(items.to_vec());
    let mut cd: Vec<CdEntry> = Vec::with_capacity(items.len());
    let mut queue: OrderedPool<Prepared> = OrderedPool::with_pool(pool.clone(), threads * 4);

    let run = (|| -> io::Result<()> {
        for (idx, item) in items.iter().enumerate() {
            progress.io_checkpoint()?;
            match item.kind {
                SourceKind::Dir => {
                    let mut e = base_entry(idx, item, false);
                    e.offset = out.pos;
                    e.version_needed = 20;
                    out.write_all(&local_header(&e))?;
                    cd.push(e);
                    progress.add_files(1);
                }
                SourceKind::File if item.size > SMALL_FILE => {
                    progress.set_current(&item.name);
                    write_large(&mut out, &mut cd, idx, item, level, password.as_deref().map(|v| v.as_slice()), &pool, threads, progress)?;
                    progress.add_files(1);
                }
                _ => {
                    let job_items = items_arc.clone();
                    let pw = if matches!(item.kind, SourceKind::Symlink(_)) { None } else { password.clone() };
                    let prog = progress.clone();
                    let job = move || {
                        prog.io_checkpoint()?;
                        let item = &job_items[idx];
                        let p = prepare_small(idx, item, level, pw.as_deref().map(|v| v.as_slice()))?;
                        prog.add_bytes(item.data_len());
                        prog.add_files(1);
                        if idx % 64 == 0 {
                            prog.set_current(&item.name);
                        }
                        Ok(p)
                    };
                    if let Some(r) = queue.submit(job) {
                        write_prepared(&mut out, &mut cd, items, r?, encrypted)?;
                    }
                }
            }
            while let Some(r) = queue.try_pop() {
                write_prepared(&mut out, &mut cd, items, r?, encrypted)?;
            }
        }
        while let Some(r) = queue.pop() {
            write_prepared(&mut out, &mut cd, items, r?, encrypted)?;
        }

        // Central directory in input order.
        progress.set_phase(crate::progress::Phase::Finishing);
        cd.sort_by_key(|e| e.idx);
        let cd_start = out.pos;
        for e in &cd {
            out.write_all(&central_header(e))?;
        }
        let cd_size = out.pos - cd_start;
        let count = cd.len() as u64;
        if count >= 0xFFFF || cd_size >= 0xFFFF_FFFF || cd_start >= 0xFFFF_FFFF {
            let z64_at = out.pos;
            let mut z = Vec::with_capacity(76);
            put32(&mut z, 0x06064b50);
            put64(&mut z, 44);
            put16(&mut z, VERSION_MADE_BY);
            put16(&mut z, 45);
            put32(&mut z, 0);
            put32(&mut z, 0);
            put64(&mut z, count);
            put64(&mut z, count);
            put64(&mut z, cd_size);
            put64(&mut z, cd_start);
            put32(&mut z, 0x07064b50);
            put32(&mut z, 0);
            put64(&mut z, z64_at);
            put32(&mut z, 1);
            out.write_all(&z)?;
        }
        let mut eocd = Vec::with_capacity(22);
        put32(&mut eocd, 0x06054b50);
        put16(&mut eocd, 0);
        put16(&mut eocd, 0);
        put16(&mut eocd, count.min(0xFFFF) as u16);
        put16(&mut eocd, count.min(0xFFFF) as u16);
        put32(&mut eocd, cd_size.min(0xFFFF_FFFF) as u32);
        put32(&mut eocd, cd_start.min(0xFFFF_FFFF) as u32);
        put16(&mut eocd, 0);
        out.write_all(&eocd)?;
        out.flush()
    })();

    // Drain outstanding jobs before returning so worker threads stop touching files.
    if run.is_err() {
        while queue.pop().is_some() {}
    }
    run.map_err(|e| progress.map_err(from_io(e)))
}
