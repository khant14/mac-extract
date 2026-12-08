# MacExtract

A fast, native archiver for macOS written in Rust: a 7-Zip-style app (`MacExtract.app`) and a command line tool (`mx`).

- **Creates** 7z (LZMA2, AES-256, encrypted names, solid), ZIP (Deflate, AES-256), tar, tar.gz / .xz / .zst / .bz2, and single-file gz / xz / zst / bz2.
- **Extracts** all of the above plus RAR 4/5 (solid, multi-volume, encrypted), ISO, CAB, XAR/pkg, cpio, deb, rpm, LZH and more.
- **Multithreaded end to end:** parallel compression and decompression, read-ahead when creating, and parallel write-behind when extracting many small files.
- **Mac-aware:** keeps extended attributes and resource forks (merges `._` AppleDouble files), applies quarantine to extracted files, normalizes names to NFC, and skips `.DS_Store`/`__MACOSX` clutter.

## Speed

Measured on a 658 MB tree of 55,639 files (the Rust toolchain), default levels:

| Task | MacExtract | System tools |
|---|---|---|
| Create zip | **1.45 s** | ditto 6.6 s · zip 6.7 s · bsdtar 18.8 s |
| Create tar.zst | **1.11 s** | tar + zstd 14.8 s |
| Create 7z | **7.85 s** | bsdtar 65 s |
| Extract zip | **1.48 s** | bsdtar 4.5 s · unzip 6.2 s · ditto 8.6 s |
| Extract 7z | **1.51 s** | bsdtar 5.3 s |
| Extract tar.gz | **1.67 s** | bsdtar 4.06 s |

## Build

Requires Rust (edition 2024) and Xcode command line tools.

```sh
scripts/bundle.sh               # → dist/MacExtract.app (includes mx in Contents/MacOS)
UNIVERSAL=1 scripts/bundle.sh   # arm64 + x86_64
SANDBOX=1 scripts/bundle.sh     # local build with the App Store sandbox, for testing
MAS=1 scripts/bundle.sh         # Mac App Store package (see packaging/APP_STORE.md)
cargo build --release -p mx-cli # just the CLI → target/release/mx
```

libarchive (used for ISO, CAB, XAR/pkg, cpio, deb, rpm, LZH and .Z/.lz4) is compiled in
from `crates/mx-core/vendor/libarchive`, so the app uses no private system libraries.

## The app

Open an archive (double-click it in Finder, drop it on the window or the Dock icon, or press ⌘O) to browse it like a folder. Extract everything or just the selected items, double-click a file to open it, or test the archive's checksums. Drop files or folders onto the window to compress them (⌘N).

Shortcuts: ⌘O open · ⌘N compress · ⌘E extract · ⌘W close · ⌘A select all · ⌘↑ / ⌫ up · ↩ open.

## The CLI

```sh
mx a backup.7z ~/Documents -l 9 -p          # 7z, max compression, ask for a password
mx a site.tar.zst public/                   # format comes from the extension
mx x archive.rar -o ~/Desktop               # extract (smart destination folder)
mx x big.zip 'docs/*' -o out                # only matching members
mx l archive.7z                             # list
mx t archive.7z                             # test
mx b                                        # benchmark the codecs
```

7-Zip switches work too: `mx a -t7z -mx9 -mhe=on -pSECRET out.7z dir`.

## Layout

- `crates/mx-core`: formats, codecs, the parallel pipelines and the Mac metadata handling.
- `crates/mx-cli`: `mx`.
- `crates/mx-gui`: the egui app.
- `scripts/compat`: round-trip and compatibility suites against `bsdtar`, `ditto`, `zip`/`unzip` and the system compressors. Run them with `scripts/compat/run_all.sh` after a release build.
