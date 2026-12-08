//! Builds the vendored libarchive (vendor/libarchive, 3.8.11) as a static library.
//!
//! The system /usr/lib/libarchive.dylib has no public headers, so the Mac App Store
//! treats it as private API. We compile our own copy and link it only against
//! public SDK libraries (zlib, bzip2, iconv, expat, CommonCrypto) plus static
//! liblzma / zstd / lz4 from their -sys crates.
//!
//! vendor/libarchive/config.h was generated once by libarchive's ./configure for
//! macOS 11 (see vendor/libarchive/README.md).

use std::{env, path::PathBuf};

fn main() {
    let vendor = PathBuf::from("vendor/libarchive");
    let src = vendor.join("libarchive");
    println!("cargo:rerun-if-changed=vendor/libarchive");
    println!("cargo:rerun-if-changed=build.rs");

    let mut files: Vec<PathBuf> = std::fs::read_dir(&src)
        .expect("vendor/libarchive/libarchive")
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "c"))
        .collect();
    files.sort();

    let mut build = cc::Build::new();
    build
        .files(&files)
        .include(&vendor)
        .include(&src)
        .define("HAVE_CONFIG_H", None)
        .flag_if_supported("-fvisibility=hidden")
        .warnings(false)
        .opt_level(2);
    for dep in ["LZMA", "ZSTD", "LZ4"] {
        let var = format!("DEP_{dep}_INCLUDE");
        let inc = env::var(&var).unwrap_or_else(|_| panic!("{var} not set; is the -sys crate a direct dependency?"));
        build.include(inc);
    }
    build.compile("mx_archive");

    // Public SDK libraries libarchive uses.
    for lib in ["z", "bz2", "iconv", "expat"] {
        println!("cargo:rustc-link-lib=dylib={lib}");
    }
}
