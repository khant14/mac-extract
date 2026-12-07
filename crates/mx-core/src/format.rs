//! Archive format identification (by content first, file name second).

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    SevenZ,
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    Gz,
    Bz2,
    Xz,
    Zst,
    Rar,
    /// Anything the system libarchive can read (iso, cab, xar/pkg, cpio, ar/deb, rpm, lha, .Z, lz4, ...).
    Other,
}

/// Formats that MacExtract can create.
pub const WRITABLE: &[Format] = &[
    Format::SevenZ,
    Format::Zip,
    Format::Tar,
    Format::TarGz,
    Format::TarXz,
    Format::TarZst,
    Format::TarBz2,
    Format::Gz,
    Format::Xz,
    Format::Zst,
    Format::Bz2,
];

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::SevenZ => "7z",
            Format::Zip => "zip",
            Format::Tar => "tar",
            Format::TarGz => "tar.gz",
            Format::TarBz2 => "tar.bz2",
            Format::TarXz => "tar.xz",
            Format::TarZst => "tar.zst",
            Format::Gz => "gz",
            Format::Bz2 => "bz2",
            Format::Xz => "xz",
            Format::Zst => "zst",
            Format::Rar => "rar",
            Format::Other => "other",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Format::SevenZ => "7z (LZMA2) - best compression",
            Format::Zip => "ZIP (Deflate) - most compatible",
            Format::Tar => "TAR - uncompressed bundle",
            Format::TarGz => "TAR + Gzip",
            Format::TarBz2 => "TAR + Bzip2",
            Format::TarXz => "TAR + XZ",
            Format::TarZst => "TAR + Zstandard - very fast",
            Format::Gz => "Gzip (single file)",
            Format::Bz2 => "Bzip2 (single file)",
            Format::Xz => "XZ (single file)",
            Format::Zst => "Zstandard (single file)",
            Format::Rar => "RAR",
            Format::Other => "Other",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::SevenZ => "7z",
            Format::Zip => "zip",
            Format::Tar => "tar",
            Format::TarGz => "tar.gz",
            Format::TarBz2 => "tar.bz2",
            Format::TarXz => "tar.xz",
            Format::TarZst => "tar.zst",
            Format::Gz => "gz",
            Format::Bz2 => "bz2",
            Format::Xz => "xz",
            Format::Zst => "zst",
            Format::Rar => "rar",
            Format::Other => "",
        }
    }

    /// Single-stream formats compress exactly one file.
    pub fn is_single_stream(self) -> bool {
        matches!(self, Format::Gz | Format::Bz2 | Format::Xz | Format::Zst)
    }

    pub fn supports_password(self) -> bool {
        matches!(self, Format::SevenZ | Format::Zip)
    }

    pub fn is_writable(self) -> bool {
        WRITABLE.contains(&self)
    }

    /// Parse a user supplied type name (CLI `-t` switch).
    pub fn from_name(s: &str) -> Option<Format> {
        let s = s.trim().trim_start_matches('.').to_ascii_lowercase();
        Some(match s.as_str() {
            "7z" | "7zip" => Format::SevenZ,
            "zip" => Format::Zip,
            "tar" => Format::Tar,
            "tgz" | "tar.gz" | "targz" => Format::TarGz,
            "tbz" | "tbz2" | "tar.bz2" | "tarbz2" => Format::TarBz2,
            "txz" | "tar.xz" | "tarxz" => Format::TarXz,
            "tzst" | "tar.zst" | "tarzst" | "tar.zstd" => Format::TarZst,
            "gz" | "gzip" => Format::Gz,
            "bz2" | "bzip2" => Format::Bz2,
            "xz" => Format::Xz,
            "zst" | "zstd" => Format::Zst,
            "rar" => Format::Rar,
            _ => return None,
        })
    }

    /// Guess the output format from an archive file name.
    pub fn from_path_name(path: &Path) -> Option<Format> {
        let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
        let ends = |suffix: &str| name.ends_with(suffix);
        Some(if ends(".tar.gz") || ends(".tgz") {
            Format::TarGz
        } else if ends(".tar.bz2") || ends(".tbz2") || ends(".tbz") {
            Format::TarBz2
        } else if ends(".tar.xz") || ends(".txz") {
            Format::TarXz
        } else if ends(".tar.zst") || ends(".tzst") || ends(".tar.zstd") {
            Format::TarZst
        } else if ends(".7z") {
            Format::SevenZ
        } else if ends(".zip") {
            Format::Zip
        } else if ends(".tar") {
            Format::Tar
        } else if ends(".gz") {
            Format::Gz
        } else if ends(".bz2") {
            Format::Bz2
        } else if ends(".xz") {
            Format::Xz
        } else if ends(".zst") || ends(".zstd") {
            Format::Zst
        } else if ends(".rar") {
            Format::Rar
        } else {
            return None;
        })
    }
}

impl std::fmt::Display for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

const SEVENZ_MAGIC: &[u8] = &[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
const XZ_MAGIC: &[u8] = &[0xFD, b'7', b'z', b'X', b'Z', 0x00];
const ZSTD_MAGIC: &[u8] = &[0x28, 0xB5, 0x2F, 0xFD];
const RAR_MAGIC: &[u8] = b"Rar!\x1a\x07";

fn looks_like_tar(block: &[u8]) -> bool {
    if block.len() < 512 {
        return false;
    }
    if &block[257..262] == b"ustar" {
        return true;
    }
    // Old v7 tar: validate the header checksum.
    let stored = std::str::from_utf8(&block[148..156])
        .ok()
        .map(|s| s.trim_matches(|c: char| c == '\0' || c == ' '))
        .and_then(|s| u32::from_str_radix(s, 8).ok());
    let Some(stored) = stored else { return false };
    let mut sum: u32 = 0;
    for (i, b) in block[..512].iter().enumerate() {
        sum += if (148..156).contains(&i) { b' ' as u32 } else { *b as u32 };
    }
    sum == stored && block[0] != 0
}

/// Decompress the first few KiB of a compressed stream to see whether it holds a tar.
fn compressed_holds_tar(path: &Path, fmt: Format) -> bool {
    let Ok(file) = File::open(path) else { return false };
    let file = std::io::BufReader::new(file);
    let mut head = vec![0u8; 512];
    let mut reader: Box<dyn Read> = match fmt {
        Format::Gz => Box::new(flate2::read::MultiGzDecoder::new(file)),
        Format::Bz2 => Box::new(bzip2::read::MultiBzDecoder::new(file)),
        Format::Xz => Box::new(lzma_rust2::XzReader::new(file, true)),
        Format::Zst => match zstd::stream::read::Decoder::with_buffer(file) {
            Ok(d) => Box::new(d),
            Err(_) => return false,
        },
        _ => return false,
    };
    let mut filled = 0;
    while filled < head.len() {
        match reader.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    looks_like_tar(&head[..filled])
}

/// Identify an archive. Content sniffing wins over the extension.
pub fn detect(path: &Path) -> Option<Format> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 512];
    let mut n = 0;
    while n < head.len() {
        match file.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    let head = &head[..n];
    let by_name = Format::from_path_name(path);

    let stream = if head.starts_with(SEVENZ_MAGIC) {
        return Some(Format::SevenZ);
    } else if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") || head.starts_with(b"PK\x07\x08") {
        return Some(Format::Zip);
    } else if head.starts_with(RAR_MAGIC) {
        return Some(Format::Rar);
    } else if head.starts_with(&[0x1F, 0x8B]) {
        Format::Gz
    } else if head.starts_with(b"BZh") {
        Format::Bz2
    } else if head.starts_with(XZ_MAGIC) {
        Format::Xz
    } else if head.starts_with(ZSTD_MAGIC) {
        Format::Zst
    } else if looks_like_tar(head) {
        return Some(Format::Tar);
    } else {
        // Self-extracting or prefixed zip (e.g. an .exe stub): look for the end record.
        if matches!(by_name, Some(Format::Zip)) || has_zip_eocd(&mut file) {
            return Some(Format::Zip);
        }
        if matches!(by_name, Some(Format::Rar)) {
            return Some(Format::Rar);
        }
        return if n == 0 { None } else { Some(Format::Other) };
    };

    let tar_named = matches!(
        by_name,
        Some(Format::TarGz | Format::TarBz2 | Format::TarXz | Format::TarZst)
    );
    if tar_named || compressed_holds_tar(path, stream) {
        Some(match stream {
            Format::Gz => Format::TarGz,
            Format::Bz2 => Format::TarBz2,
            Format::Xz => Format::TarXz,
            _ => Format::TarZst,
        })
    } else {
        Some(stream)
    }
}

fn has_zip_eocd(file: &mut File) -> bool {
    let Ok(len) = file.seek(SeekFrom::End(0)) else { return false };
    let tail_len = len.min(66_000);
    if tail_len < 22 || file.seek(SeekFrom::Start(len - tail_len)).is_err() {
        return false;
    }
    let mut tail = vec![0u8; tail_len as usize];
    if file.read_exact(&mut tail).is_err() {
        return false;
    }
    tail.windows(4).rev().any(|w| w == b"PK\x05\x06")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(Format::from_path_name(Path::new("a/b.TAR.GZ")), Some(Format::TarGz));
        assert_eq!(Format::from_path_name(Path::new("x.tgz")), Some(Format::TarGz));
        assert_eq!(Format::from_path_name(Path::new("x.gz")), Some(Format::Gz));
        assert_eq!(Format::from_name("tzst"), Some(Format::TarZst));
    }
}
