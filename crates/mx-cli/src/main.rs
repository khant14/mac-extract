//! `mx` — the MacExtract command line archiver.
//!
//! 7-Zip style:  mx a out.7z folder/ -mx9 -pSECRET      mx x archive.zip -o~/Desktop
//! Long style:   mx add out.zip a b --level 9            mx extract file.rar --output dir

use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use clap::{Parser, Subcommand};
use mx_core::{
    ArchiveReader, CreateOptions, Entry, EntryKind, Error, ExtractOptions, Format, OverwriteAnswer, OverwriteMode,
    OverwritePrompt, Progress, Selection, Timestamp, bench, create_archive, extract_archive, open, smart_destination,
    test_archive,
};

#[derive(Parser)]
#[command(
    name = "mx",
    version,
    about = "MacExtract — fast multithreaded archiver for macOS",
    after_help = "7-Zip style switches also work: -mx9  -mx=9  -tzip  -oDIR  -pPASSWORD  -p (ask)  -mmt=8  -mhe=on  -ms=off  -y"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Parser, Clone)]
struct Common {
    /// Password (use -p alone to be asked)
    #[arg(long = "password", value_name = "PASSWORD")]
    password: Option<String>,
    /// Prompt for the password
    #[arg(long = "ask-password", hide = true)]
    ask_password: bool,
    /// Worker threads (default: all cores)
    #[arg(short = 'T', long = "threads", default_value_t = 0)]
    threads: usize,
    /// No progress output
    #[arg(short = 'q', long)]
    quiet: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Add files to a new archive
    #[command(visible_alias = "add", alias = "c", alias = "create")]
    A {
        /// Archive to create (format is taken from the extension unless -t is given)
        archive: PathBuf,
        /// Files and folders to compress
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Archive type: 7z, zip, tar, tgz, txz, tzst, tbz2, gz, xz, zst, bz2
        #[arg(short = 't', long = "type")]
        kind: Option<String>,
        /// Compression level 0 (store) .. 9 (ultra)
        #[arg(short = 'l', long = "level", default_value_t = 5)]
        level: u32,
        /// 7z: don't encrypt file names when a password is set
        #[arg(long)]
        no_encrypt_names: bool,
        /// 7z: non-solid archive
        #[arg(long)]
        no_solid: bool,
        /// Include .DS_Store, ._* and other macOS metadata files
        #[arg(long)]
        keep_mac_files: bool,
        /// Store the targets of symbolic links instead of the links
        #[arg(long)]
        follow_links: bool,
        /// Replace the archive if it exists
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Extract with full paths
    #[command(visible_alias = "extract")]
    X(ExtractArgs),
    /// Extract without folders (flat)
    E(ExtractArgs),
    /// List contents
    #[command(visible_alias = "list")]
    L {
        archive: PathBuf,
        /// Technical details for each member
        #[arg(long)]
        slt: bool,
        #[command(flatten)]
        common: Common,
    },
    /// Test integrity
    #[command(visible_alias = "test")]
    T {
        archive: PathBuf,
        #[command(flatten)]
        common: Common,
    },
    /// Benchmark the compression codecs
    #[command(visible_alias = "bench")]
    B {
        /// Test data size in MiB
        #[arg(long, default_value_t = 256)]
        size: usize,
        #[command(flatten)]
        common: Common,
    },
    /// Show supported formats
    #[command(visible_alias = "info")]
    I,
}

#[derive(Parser)]
struct ExtractArgs {
    archive: PathBuf,
    /// Only these members (archive paths; folders include their contents)
    members: Vec<String>,
    /// Output folder (default: smart — current folder, or a new folder named after
    /// the archive when it has several top-level items)
    #[arg(short = 'o', long = "output")]
    output: Option<PathBuf>,
    /// Overwrite existing files without asking
    #[arg(short = 'y', long = "yes", alias = "overwrite")]
    yes: bool,
    /// Skip existing files
    #[arg(long, conflicts_with = "yes")]
    skip: bool,
    /// Keep existing files and rename the extracted ones
    #[arg(long, conflicts_with_all = ["yes", "skip"])]
    rename: bool,
    /// Don't copy the download quarantine flag to extracted files
    #[arg(long)]
    no_quarantine: bool,
    /// Also extract __MACOSX/ AppleDouble files
    #[arg(long)]
    keep_macosx: bool,
    #[command(flatten)]
    common: Common,
}

/// Translate 7-Zip style switches into clap-friendly ones.
fn normalize_args() -> Vec<String> {
    let mut out = Vec::new();
    for (i, a) in std::env::args().enumerate() {
        if i == 0 || !a.starts_with('-') || a.starts_with("--") {
            out.push(a);
            continue;
        }
        let lower = a.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("-mx") {
            out.push(format!("--level={}", v.trim_start_matches('=')));
        } else if let Some(v) = lower.strip_prefix("-mmt") {
            let v = v.trim_start_matches('=');
            out.push(format!("--threads={}", if v.is_empty() || v == "on" { "0" } else { v }));
        } else if lower == "-mhe" || lower == "-mhe=on" || lower == "-mhe+" {
            // header encryption is the default with a password
        } else if lower == "-mhe=off" || lower == "-mhe-" {
            out.push("--no-encrypt-names".into());
        } else if lower == "-ms=off" || lower == "-ms-" {
            out.push("--no-solid".into());
        } else if lower == "-ms=on" || lower == "-ms" {
        } else if a == "-p" {
            out.push("--ask-password".into());
        } else if let Some(v) = a.strip_prefix("-p") {
            out.push(format!("--password={v}"));
        } else if let Some(v) = a.strip_prefix("-t").filter(|v| !v.is_empty() && !v.starts_with('=')) {
            out.push(format!("--type={v}"));
        } else {
            out.push(a);
        }
    }
    out
}

fn read_password(prompt: &str) -> io::Result<String> {
    let mut stderr = io::stderr();
    write!(stderr, "{prompt}")?;
    stderr.flush()?;
    let fd = libc::STDIN_FILENO;
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    let is_tty = unsafe { libc::tcgetattr(fd, &mut term) } == 0;
    if is_tty {
        let mut quiet = term;
        quiet.c_lflag &= !libc::ECHO;
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) };
    }
    let mut line = String::new();
    let res = io::stdin().read_line(&mut line);
    if is_tty {
        unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
        eprintln!();
    }
    res?;
    Ok(line.trim_end_matches(['\n', '\r']).to_string())
}

fn initial_password(c: &Common, confirm: bool) -> io::Result<Option<String>> {
    if let Some(p) = &c.password {
        return Ok(Some(p.clone()));
    }
    if c.ask_password {
        let p = read_password("Enter password: ")?;
        if confirm {
            let again = read_password("Verify password: ")?;
            if again != p {
                return Err(io::Error::other("passwords do not match"));
            }
        }
        return Ok(Some(p));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Progress display
// ---------------------------------------------------------------------------

static PROMPTING: AtomicBool = AtomicBool::new(false);
static OUTPUT_LOCK: Mutex<()> = Mutex::new(());

fn human(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

struct ProgressLine {
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ProgressLine {
    fn start(progress: Arc<Progress>, enabled: bool) -> ProgressLine {
        let stop = Arc::new(AtomicBool::new(false));
        let handle = (enabled && io::stderr().is_terminal()).then(|| {
            let stop = stop.clone();
            thread::spawn(move || {
                let width = terminal_width();
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(120));
                    if PROMPTING.load(Ordering::Relaxed) {
                        continue;
                    }
                    let s = progress.snapshot();
                    let pct = (s.fraction() * 100.0) as u32;
                    let eta = s.eta().map(|d| format!(" ETA {}", fmt_duration(d))).unwrap_or_default();
                    let mut line = format!(
                        "{:>3}% {} {:>9}/s{} ",
                        pct,
                        s.phase.label(),
                        human(s.speed() as u64),
                        eta
                    );
                    let room = width.saturating_sub(line.chars().count() + 1);
                    let cur: String = s.current.chars().rev().take(room).collect::<Vec<_>>().into_iter().rev().collect();
                    line.push_str(&cur);
                    let _g = OUTPUT_LOCK.lock();
                    eprint!("\r\x1b[2K{line}");
                    let _ = io::stderr().flush();
                }
                let _g = OUTPUT_LOCK.lock();
                eprint!("\r\x1b[2K");
                let _ = io::stderr().flush();
            })
        });
        ProgressLine { stop, handle }
    }
}

impl Drop for ProgressLine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn terminal_width() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
        ws.ws_col as usize
    } else {
        100
    }
}

struct CliPrompt;

impl OverwritePrompt for CliPrompt {
    fn ask(&self, existing: &Path, _entry: &Entry) -> OverwriteAnswer {
        PROMPTING.store(true, Ordering::Relaxed);
        let _g = OUTPUT_LOCK.lock();
        let answer = loop {
            eprint!(
                "\r\x1b[2KFile exists: {}\nReplace? (y)es / (n)o / (A)lways / (S)kip all / (r)ename / (q)uit: ",
                existing.display()
            );
            let _ = io::stderr().flush();
            let mut line = String::new();
            if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                break OverwriteAnswer::Cancel;
            }
            match line.trim() {
                "y" | "Y" | "yes" => break OverwriteAnswer::Yes,
                "n" | "no" => break OverwriteAnswer::No,
                "A" | "a" | "always" => break OverwriteAnswer::YesToAll,
                "S" | "s" | "N" => break OverwriteAnswer::NoToAll,
                "r" | "R" | "rename" => break OverwriteAnswer::Rename,
                "q" | "Q" | "quit" => break OverwriteAnswer::Cancel,
                _ => continue,
            }
        };
        PROMPTING.store(false, Ordering::Relaxed);
        answer
    }
}

fn install_ctrl_c(progress: &Arc<Progress>) {
    static mut TARGET: Option<Arc<Progress>> = None;
    extern "C" fn handler(_: libc::c_int) {
        // SAFETY: set once before the handler is installed; only read here.
        #[allow(static_mut_refs)]
        if let Some(p) = unsafe { TARGET.as_ref() } {
            if p.is_cancelled() {
                unsafe { libc::_exit(255) };
            }
            p.cancel();
        }
    }
    unsafe {
        TARGET = Some(progress.clone());
        libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t);
    }
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn open_with_password(path: &Path, common: &Common) -> Result<(Box<dyn ArchiveReader>, Option<String>), Error> {
    let mut password = initial_password(common, false)?;
    loop {
        match open(path, password.as_deref()) {
            Ok(r) => return Ok((r, password)),
            Err(e) if e.needs_password() && io::stdin().is_terminal() => {
                if matches!(e, Error::WrongPassword) {
                    eprintln!("Wrong password.");
                }
                password = Some(read_password("Enter password: ")?);
            }
            Err(e) => return Err(e),
        }
    }
}

fn needs_content_password(reader: &dyn ArchiveReader) -> bool {
    reader.info().has_encrypted
}

fn cmd_add(
    archive: PathBuf,
    inputs: Vec<PathBuf>,
    kind: Option<String>,
    level: u32,
    flags: (bool, bool, bool, bool, bool),
    common: Common,
) -> Result<(), Error> {
    let (no_encrypt_names, no_solid, keep_mac_files, follow_links, yes) = flags;
    let format = match kind {
        Some(k) => Format::from_name(&k).ok_or_else(|| Error::Unsupported(format!("unknown archive type '{k}'")))?,
        None => Format::from_path_name(&archive).unwrap_or(Format::SevenZ),
    };
    if !format.is_writable() {
        return Err(Error::Unsupported(format!("cannot create {format} archives")));
    }
    let mut archive = archive;
    if Format::from_path_name(&archive).is_none() {
        archive.set_extension(format.extension());
    }
    if archive.exists() && !yes {
        return Err(Error::Unsupported(format!(
            "{} already exists (use -y to replace it)",
            archive.display()
        )));
    }
    let password = initial_password(&common, true)?;
    let opts = CreateOptions {
        format,
        level: level.min(9),
        threads: common.threads,
        password,
        encrypt_names: !no_encrypt_names,
        solid: !no_solid,
        exclude_mac_junk: !keep_mac_files,
        follow_symlinks: follow_links,
    };
    let progress = Progress::new();
    install_ctrl_c(&progress);
    let stats = {
        let _line = ProgressLine::start(progress.clone(), !common.quiet);
        create_archive(&archive, &inputs, &opts, &progress)?
    };
    for w in progress.warnings() {
        eprintln!("WARNING: {w}");
    }
    if !common.quiet {
        let secs = progress.elapsed().as_secs_f64();
        println!(
            "Created {} ({}) — {} items, {} → {} ({:.1}%), {:.2}s, {}/s",
            archive.display(),
            format,
            stats.files,
            human(stats.input_bytes),
            human(stats.output_bytes),
            if stats.input_bytes > 0 { stats.output_bytes as f64 * 100.0 / stats.input_bytes as f64 } else { 100.0 },
            secs,
            human((stats.input_bytes as f64 / secs.max(1e-6)) as u64)
        );
    }
    Ok(())
}

fn selection_for(reader: &dyn ArchiveReader, members: &[String]) -> Selection {
    if members.is_empty() {
        return Selection::all();
    }
    let wanted: Vec<String> = members.iter().map(|m| m.trim_matches('/').to_string()).collect();
    let idx = reader.entries().iter().enumerate().filter_map(|(i, e)| {
        wanted
            .iter()
            .any(|w| e.path == *w || e.path.starts_with(&format!("{w}/")) || glob_match(w, &e.path))
            .then_some(i)
    });
    Selection::from_indices(reader.entries().len(), idx)
}

/// Minimal `*` / `?` wildcard matching on whole paths or file names.
fn glob_match(pattern: &str, path: &str) -> bool {
    if !pattern.contains(['*', '?']) {
        return false;
    }
    fn m(p: &[u8], s: &[u8]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some(b'*'), _) => m(&p[1..], s) || (!s.is_empty() && m(p, &s[1..])),
            (Some(b'?'), Some(_)) => m(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => m(&p[1..], &s[1..]),
            _ => false,
        }
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    m(pattern.as_bytes(), path.as_bytes()) || m(pattern.as_bytes(), name.as_bytes())
}

fn cmd_extract(args: ExtractArgs, flatten: bool) -> Result<bool, Error> {
    let (mut reader, mut password) = open_with_password(&args.archive, &args.common)?;
    if password.is_none() && needs_content_password(reader.as_ref()) && io::stdin().is_terminal() {
        password = Some(read_password("Enter password: ")?);
        reader = open(&args.archive, password.as_deref())?;
    }
    let selection = selection_for(reader.as_ref(), &args.members);
    let dest = match &args.output {
        Some(o) => o.clone(),
        None => {
            let cwd = std::env::current_dir()?;
            if flatten { cwd } else { smart_destination(reader.as_ref(), &cwd) }
        }
    };
    let overwrite = if args.yes {
        OverwriteMode::Overwrite
    } else if args.skip {
        OverwriteMode::Skip
    } else if args.rename {
        OverwriteMode::Rename
    } else if io::stdin().is_terminal() {
        OverwriteMode::Ask
    } else {
        OverwriteMode::Skip
    };
    let opts = ExtractOptions {
        overwrite,
        flatten,
        strip_prefix: None,
        preserve_permissions: true,
        preserve_times: true,
        propagate_quarantine: !args.no_quarantine,
        skip_macosx: !args.keep_macosx,
        threads: args.common.threads,
    };
    loop {
        let progress = Progress::new();
        install_ctrl_c(&progress);
        let result = {
            let _line = ProgressLine::start(progress.clone(), !args.common.quiet);
            extract_archive(reader.as_mut(), &selection, &dest, &opts, Some(Arc::new(CliPrompt)), &progress, false)
        };
        match result {
            Ok(report) => {
                for w in &report.warnings {
                    eprintln!("WARNING: {w}");
                }
                for e in &report.errors {
                    eprintln!("ERROR: {e}");
                }
                if !args.common.quiet {
                    println!(
                        "Extracted {} items ({}) to {} in {:.2}s{}",
                        report.files,
                        human(report.bytes),
                        report.dest.display(),
                        report.elapsed.as_secs_f64(),
                        if report.errors.is_empty() { String::new() } else { format!(" — {} errors", report.errors.len()) }
                    );
                }
                return Ok(report.errors.is_empty());
            }
            Err(e) if e.needs_password() && io::stdin().is_terminal() => {
                if matches!(e, Error::WrongPassword) {
                    eprintln!("Wrong password.");
                }
                password = Some(read_password("Enter password: ")?);
                reader = open(&args.archive, password.as_deref())?;
            }
            Err(e) => return Err(e),
        }
    }
}

fn local_time(t: Option<Timestamp>) -> String {
    let Some(t) = t else { return " ".repeat(19) };
    let secs = t.secs as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&secs, &mut tm) };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn cmd_list(archive: PathBuf, slt: bool, common: Common) -> Result<(), Error> {
    let (reader, _) = open_with_password(&archive, &common)?;
    let info = reader.info();
    println!("Path = {}", archive.display());
    println!("Type = {}", info.format_name);
    println!("Physical Size = {}", info.physical_size);
    if !info.method.is_empty() {
        println!("Method = {}", info.method);
    }
    if info.solid {
        println!("Solid = +");
    }
    if info.blocks > 0 {
        println!("Blocks = {}", info.blocks);
    }
    if info.has_encrypted || info.encrypted_headers {
        println!("Encrypted = +{}", if info.encrypted_headers { " (headers)" } else { "" });
    }
    if let Some(c) = &info.comment {
        println!("Comment = {c}");
    }
    println!();
    if slt {
        for e in reader.entries() {
            println!("Path = {}", e.path);
            println!("Kind = {:?}", e.kind);
            println!("Size = {}", e.size);
            if let Some(p) = e.packed {
                println!("Packed Size = {p}");
            }
            println!("Modified = {}", local_time(e.mtime));
            if let Some(m) = e.mode {
                println!("Mode = {:o}", m);
            }
            if let Some(c) = e.crc {
                println!("CRC = {c:08X}");
            }
            if let Some(m) = &e.method {
                println!("Method = {m}");
            }
            if let Some(l) = &e.link {
                println!("Link = {l}");
            }
            println!("Encrypted = {}", if e.encrypted { "+" } else { "-" });
            println!();
        }
        return Ok(());
    }
    println!("   Date      Time    Attr         Size   Compressed  Name");
    println!("------------------- ----- ------------ ------------  ------------------------");
    let (mut size, mut packed, mut files, mut dirs) = (0u64, 0u64, 0u64, 0u64);
    for e in reader.entries() {
        if e.path.is_empty() {
            continue;
        }
        let attr = match e.kind {
            EntryKind::Dir => "D....",
            EntryKind::Symlink => "L....",
            EntryKind::Hardlink => "H....",
            EntryKind::File => {
                if e.encrypted {
                    "....E"
                } else {
                    "....A"
                }
            }
        };
        if e.is_dir() {
            dirs += 1;
        } else {
            files += 1;
        }
        size += e.size;
        packed += e.packed.unwrap_or(0);
        println!(
            "{} {} {:>12} {:>12}  {}",
            local_time(e.mtime),
            attr,
            e.size,
            e.packed.map(|p| p.to_string()).unwrap_or_default(),
            e.path
        );
    }
    println!("------------------- ----- ------------ ------------  ------------------------");
    println!("{:>19} {:>5} {:>12} {:>12}  {} files, {} folders", "", "", size, packed, files, dirs);
    Ok(())
}

fn cmd_test(archive: PathBuf, common: Common) -> Result<bool, Error> {
    let (mut reader, mut password) = open_with_password(&archive, &common)?;
    if password.is_none() && needs_content_password(reader.as_ref()) && io::stdin().is_terminal() {
        password = Some(read_password("Enter password: ")?);
        reader = open(&archive, password.as_deref())?;
    }
    let progress = Progress::new();
    install_ctrl_c(&progress);
    let report = {
        let _line = ProgressLine::start(progress.clone(), !common.quiet);
        test_archive(reader.as_mut(), &Selection::all(), common.threads, &progress)?
    };
    for e in &report.errors {
        eprintln!("ERROR: {e}");
    }
    if report.errors.is_empty() {
        println!(
            "Everything is Ok — {} items, {} tested in {:.2}s",
            report.files,
            human(report.bytes),
            report.elapsed.as_secs_f64()
        );
        Ok(true)
    } else {
        println!("{} errors", report.errors.len());
        Ok(false)
    }
}

fn cmd_bench(size: usize, common: Common) -> Result<(), Error> {
    let threads = if common.threads == 0 { mx_core::fsutil::default_threads() } else { common.threads };
    println!("MacExtract benchmark — {size} MiB synthetic data, {threads} threads\n");
    println!("{:<18} {:>6} {:>14} {:>16} {:>8}", "Codec", "Level", "Compress", "Decompress", "Ratio");
    let progress = Progress::new();
    bench::run(size, threads, &progress, |r| {
        println!(
            "{:<18} {:>6} {:>10.0} MB/s {:>12.0} MB/s {:>7.1}%",
            r.codec,
            r.level,
            r.compress_mbps(),
            r.decompress_mbps(),
            r.ratio() * 100.0
        );
    })?;
    Ok(())
}

fn cmd_info() {
    println!("MacExtract {} — formats\n", env!("CARGO_PKG_VERSION"));
    println!("Create + extract : 7z (LZMA2, AES-256), zip (Deflate, AES-256), tar, tar.gz, tar.xz,");
    println!("                   tar.zst, tar.bz2, gz, xz, zst, bz2");
    println!("Extract only     : rar (v1.5-v7), zip (Deflate64, BZip2, LZMA, XZ, Zstd, PPMd, ZipCrypto),");
    println!("                   7z (LZMA, BZip2, Deflate, PPMd, Zstd, LZ4, BCJ/BCJ2/Delta filters),");
    println!("                   iso, cab, xar/pkg, cpio, ar/deb, lha/lzh, rpm, warc, .Z, .lz4, .lzma, .lz");
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse_from(normalize_args()) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { ExitCode::from(7) } else { ExitCode::SUCCESS };
        }
    };
    let result: Result<bool, Error> = match cli.cmd {
        Cmd::A {
            archive,
            inputs,
            kind,
            level,
            no_encrypt_names,
            no_solid,
            keep_mac_files,
            follow_links,
            yes,
            common,
        } => cmd_add(
            archive,
            inputs,
            kind,
            level,
            (no_encrypt_names, no_solid, keep_mac_files, follow_links, yes),
            common,
        )
        .map(|_| true),
        Cmd::X(args) => cmd_extract(args, false),
        Cmd::E(args) => cmd_extract(args, true),
        Cmd::L { archive, slt, common } => cmd_list(archive, slt, common).map(|_| true),
        Cmd::T { archive, common } => cmd_test(archive, common),
        Cmd::B { size, common } => cmd_bench(size, common).map(|_| true),
        Cmd::I => {
            cmd_info();
            Ok(true)
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(Error::Cancelled) => {
            eprintln!("Cancelled.");
            ExitCode::from(255)
        }
        Err(e) => {
            eprintln!("ERROR: {e}");
            ExitCode::from(2)
        }
    }
}
