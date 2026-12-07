//! The MacExtract window: a file browser over the open archive, plus dialogs for
//! extracting, compressing, passwords, overwrite questions and progress.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use eframe::egui::{self, Color32, Key, KeyboardShortcut, Modifiers, RichText};
use egui_extras::{Column, TableBuilder};
use mx_core::{
    ArchiveInfo, ArchiveReader, CreateOptions, CreateStats, Entry, Error, ExtractOptions, ExtractReport, Format,
    OverwriteAnswer, OverwriteMode, Progress, Selection, Tree,
    bench::BenchResult,
    tree::{NodeId, ROOT},
};

use crate::{macos, prompt::GuiPrompt, util};

// ---------------------------------------------------------------------------
// Background jobs
// ---------------------------------------------------------------------------

type Reader = Box<dyn ArchiveReader>;

enum Outcome {
    Opened {
        path: PathBuf,
        password: Option<String>,
        result: Result<Reader, Error>,
    },
    Extracted {
        reader: Option<Reader>,
        password: Option<String>,
        result: Result<ExtractReport, Error>,
        retry: Option<ExtractRequest>,
    },
    Tested {
        reader: Option<Reader>,
        password: Option<String>,
        result: Result<ExtractReport, Error>,
    },
    Created {
        output: PathBuf,
        result: Result<CreateStats, Error>,
    },
    Bench(Result<Vec<BenchResult>, String>),
}

struct Job {
    title: String,
    progress: Arc<Progress>,
    rx: mpsc::Receiver<Outcome>,
}

impl Job {
    fn spawn(ctx: &egui::Context, title: impl Into<String>, work: impl FnOnce(&Arc<Progress>) -> Outcome + Send + 'static) -> Job {
        let progress = Progress::new();
        let (tx, rx) = mpsc::channel();
        let p = progress.clone();
        let ctx = ctx.clone();
        thread::Builder::new()
            .name("mx-job".into())
            .spawn(move || {
                let outcome = work(&p);
                let _ = tx.send(outcome);
                ctx.request_repaint();
            })
            .expect("spawn job thread");
        Job {
            title: title.into(),
            progress,
            rx,
        }
    }
}

#[derive(Clone)]
enum Dest {
    /// A smart destination inside this folder (no clutter for multi-item archives).
    SmartIn(PathBuf),
    /// A private temp folder; the extracted file is opened afterwards.
    OpenTemp,
}

#[derive(Clone)]
struct ExtractRequest {
    dest: Dest,
    indices: Option<Vec<usize>>,
    strip_prefix: Option<String>,
}

// ---------------------------------------------------------------------------
// Archive being browsed
// ---------------------------------------------------------------------------

struct Opened {
    path: PathBuf,
    password: Option<String>,
    /// `None` while a job is using it.
    reader: Option<Reader>,
    info: ArchiveInfo,
    entries: Vec<Entry>,
    tree: Tree,
    /// Nodes not shown: `__MACOSX` and `._name` sidecars of shown items.
    hidden: Vec<bool>,
}

impl Opened {
    fn new(path: PathBuf, password: Option<String>, reader: Reader) -> Opened {
        let info = reader.info().clone();
        let entries = reader.entries().to_vec();
        let tree = Tree::build(&entries);
        let hidden = hidden_nodes(&tree);
        Opened {
            path,
            password,
            reader: Some(reader),
            info,
            entries,
            tree,
            hidden,
        }
    }
}

fn hidden_nodes(tree: &Tree) -> Vec<bool> {
    let mut hidden = vec![false; tree.nodes.len()];
    for (id, node) in tree.nodes.iter().enumerate() {
        if id == ROOT as usize {
            continue;
        }
        if node.parent == ROOT && node.name == "__MACOSX" && node.is_dir {
            hidden[id] = true;
        } else if let Some(base) = node.name.strip_prefix("._") {
            let parent = tree.node(node.parent);
            hidden[id] = parent.children.iter().any(|&c| tree.node(c).name == base);
        }
    }
    hidden
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SortKey {
    Name,
    Size,
    Packed,
    Modified,
}

// ---------------------------------------------------------------------------
// Dialogs
// ---------------------------------------------------------------------------

enum PasswordFor {
    Open(PathBuf),
    Extract(ExtractRequest),
    Test,
}

struct PasswordDialog {
    purpose: PasswordFor,
    text: String,
    wrong: bool,
    focus: bool,
}

struct CreateForm {
    inputs: Vec<PathBuf>,
    output: PathBuf,
    format: Format,
    level: u32,
    password: String,
    confirm: String,
    encrypt_names: bool,
    solid: bool,
    exclude_mac_junk: bool,
}

impl CreateForm {
    fn new(inputs: Vec<PathBuf>) -> CreateForm {
        let format = Format::Zip;
        CreateForm {
            output: util::default_output(&inputs, format),
            inputs,
            format,
            level: 5,
            password: String::new(),
            confirm: String::new(),
            encrypt_names: true,
            solid: true,
            exclude_mac_junk: true,
        }
    }

    fn supports_password(&self) -> bool {
        matches!(self.format, Format::SevenZ | Format::Zip)
    }

    fn single_stream(&self) -> bool {
        matches!(self.format, Format::Gz | Format::Xz | Format::Zst | Format::Bz2)
    }
}

struct Report {
    title: String,
    lines: Vec<String>,
    errors: Vec<String>,
    reveal: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

pub struct App {
    archive: Option<Opened>,
    job: Option<Job>,
    prompt: Arc<GuiPrompt>,
    cwd: NodeId,
    selected: HashSet<NodeId>,
    anchor: Option<NodeId>,
    sort: (SortKey, bool),
    filter: String,
    password: Option<PasswordDialog>,
    create: Option<CreateForm>,
    report: Option<Report>,
    error: Option<String>,
    show_info: bool,
    bench: Option<Vec<BenchResult>>,
    status: String,
    temp_root: PathBuf,
    temp_seq: usize,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> App {
        util::install_fonts(&cc.egui_ctx);
        macos::set_context(&cc.egui_ctx);
        let temp_root = std::env::temp_dir().join(format!("MacExtract-{}", std::process::id()));
        clean_old_temp_dirs();
        App {
            archive: None,
            job: None,
            prompt: Arc::new(GuiPrompt::new(cc.egui_ctx.clone())),
            cwd: ROOT,
            selected: HashSet::new(),
            anchor: None,
            sort: (SortKey::Name, true),
            filter: String::new(),
            password: None,
            create: None,
            report: None,
            error: None,
            show_info: false,
            bench: None,
            status: "Drop an archive to browse it, or files to compress them.".into(),
            temp_root,
            temp_seq: 0,
        }
    }

    fn busy(&self) -> bool {
        self.job.is_some()
    }

    // ----- actions ---------------------------------------------------------

    fn open_paths(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        if paths.is_empty() || self.busy() {
            return;
        }
        if paths.len() == 1 && util::looks_like_archive(&paths[0]) {
            self.open_archive(ctx, paths[0].clone(), None);
        } else {
            self.create = Some(CreateForm::new(paths));
        }
    }

    fn open_archive(&mut self, ctx: &egui::Context, path: PathBuf, password: Option<String>) {
        let name = file_name(&path);
        self.job = Some(Job::spawn(ctx, format!("Opening {name}"), move |_p| {
            let result = mx_core::open(&path, password.as_deref());
            Outcome::Opened { path, password, result }
        }));
    }

    fn start_extract(&mut self, ctx: &egui::Context, req: ExtractRequest, password_override: Option<String>) {
        let Some(a) = self.archive.as_mut() else { return };
        let reopen = password_override.is_some();
        let password = password_override.or_else(|| a.password.clone());
        let reader = if reopen { None } else { a.reader.take() };
        let path = a.path.clone();
        let prompt = self.prompt.clone();
        self.temp_seq += 1;
        let temp_dir = self.temp_root.join(self.temp_seq.to_string());
        let title = match req.dest {
            Dest::OpenTemp => "Opening".to_string(),
            _ => format!("Extracting {}", file_name(&path)),
        };
        self.job = Some(Job::spawn(ctx, title, move |progress| {
            let mut reader = match reader {
                Some(r) => r,
                None => match mx_core::open(&path, password.as_deref()) {
                    Ok(r) => r,
                    Err(e) => {
                        return Outcome::Extracted {
                            reader: None,
                            password,
                            result: Err(e),
                            retry: Some(req),
                        };
                    }
                },
            };
            let (dest, overwrite, record) = match &req.dest {
                Dest::SmartIn(parent) => {
                    let d = if req.indices.is_none() { mx_core::smart_destination(reader.as_ref(), parent) } else { parent.clone() };
                    (d, OverwriteMode::Ask, false)
                }
                Dest::OpenTemp => (temp_dir, OverwriteMode::Overwrite, true),
            };
            let selection = match &req.indices {
                Some(ix) => Selection::from_indices(reader.entries().len(), ix.iter().copied()),
                None => Selection::all(),
            };
            let opts = ExtractOptions {
                overwrite,
                strip_prefix: req.strip_prefix.clone(),
                ..ExtractOptions::default()
            };
            let prompt: Arc<dyn mx_core::OverwritePrompt> = prompt;
            let result = mx_core::extract_archive(reader.as_mut(), &selection, &dest, &opts, Some(prompt), progress, record);
            Outcome::Extracted {
                reader: Some(reader),
                password,
                result,
                retry: Some(req),
            }
        }));
    }

    fn start_test(&mut self, ctx: &egui::Context, password_override: Option<String>) {
        let Some(a) = self.archive.as_mut() else { return };
        let reopen = password_override.is_some();
        let password = password_override.or_else(|| a.password.clone());
        let reader = if reopen { None } else { a.reader.take() };
        let path = a.path.clone();
        self.job = Some(Job::spawn(ctx, format!("Testing {}", file_name(&path)), move |progress| {
            let mut reader = match reader {
                Some(r) => r,
                None => match mx_core::open(&path, password.as_deref()) {
                    Ok(r) => r,
                    Err(e) => {
                        return Outcome::Tested {
                            reader: None,
                            password,
                            result: Err(e),
                        };
                    }
                },
            };
            let result = mx_core::test_archive(reader.as_mut(), &Selection::all(), 0, progress);
            Outcome::Tested {
                reader: Some(reader),
                password,
                result,
            }
        }));
    }

    fn start_create(&mut self, ctx: &egui::Context) {
        let Some(form) = self.create.take() else { return };
        let opts = CreateOptions {
            format: form.format,
            level: form.level,
            password: (form.supports_password() && !form.password.is_empty()).then(|| form.password.clone()),
            encrypt_names: form.encrypt_names,
            solid: form.solid,
            exclude_mac_junk: form.exclude_mac_junk,
            ..CreateOptions::default()
        };
        let output = form.output.clone();
        let inputs = form.inputs.clone();
        self.job = Some(Job::spawn(ctx, format!("Compressing to {}", file_name(&output)), move |progress| {
            let result = mx_core::create_archive(&output, &inputs, &opts, progress);
            Outcome::Created { output, result }
        }));
    }

    fn start_bench(&mut self, ctx: &egui::Context) {
        self.job = Some(Job::spawn(ctx, "Benchmarking codecs", move |progress| {
            let threads = mx_core::fsutil::default_threads();
            Outcome::Bench(mx_core::bench::run(128, threads, progress, |_| {}).map_err(|e| e.to_string()))
        }));
    }

    /// Entry indices and strip prefix for the current selection (None = everything).
    fn selection_request(&self, dest: Dest) -> Option<ExtractRequest> {
        let a = self.archive.as_ref()?;
        if self.selected.is_empty() {
            return Some(ExtractRequest {
                dest,
                indices: None,
                strip_prefix: None,
            });
        }
        let mut indices = Vec::new();
        for &n in &self.selected {
            a.tree.collect_entries(n, &mut indices);
        }
        let prefix = a.tree.path_of(self.cwd);
        Some(ExtractRequest {
            dest,
            indices: Some(indices),
            strip_prefix: (!prefix.is_empty()).then_some(prefix),
        })
    }

    fn extract_with_dialog(&mut self, ctx: &egui::Context) {
        let Some(a) = self.archive.as_ref() else { return };
        let start = a.path.parent().map(Path::to_path_buf).unwrap_or_default();
        let Some(folder) = rfd::FileDialog::new()
            .set_title("Extract to")
            .set_directory(start)
            .set_can_create_directories(true)
            .pick_folder()
        else {
            return;
        };
        if let Some(req) = self.selection_request(Dest::SmartIn(folder)) {
            self.start_extract(ctx, req, None);
        }
    }

    fn extract_here(&mut self, ctx: &egui::Context) {
        let Some(a) = self.archive.as_ref() else { return };
        let parent = a.path.parent().map(Path::to_path_buf).unwrap_or_default();
        if let Some(req) = self.selection_request(Dest::SmartIn(parent)) {
            self.start_extract(ctx, req, None);
        }
    }

    fn activate(&mut self, ctx: &egui::Context, node: NodeId) {
        let Some(a) = self.archive.as_ref() else { return };
        if a.tree.node(node).is_dir {
            self.cwd = node;
            self.selected.clear();
            self.anchor = None;
            return;
        }
        let Some(entry) = a.tree.node(node).entry else { return };
        let parent = a.tree.path_of(a.tree.node(node).parent);
        let req = ExtractRequest {
            dest: Dest::OpenTemp,
            indices: Some(vec![entry]),
            strip_prefix: (!parent.is_empty()).then_some(parent),
        };
        self.start_extract(ctx, req, None);
    }

    fn go_up(&mut self) {
        if let Some(a) = self.archive.as_ref() {
            if self.cwd != ROOT {
                let prev = self.cwd;
                self.cwd = a.tree.node(self.cwd).parent;
                self.selected.clear();
                self.selected.insert(prev);
                self.anchor = Some(prev);
            }
        }
    }

    fn close_archive(&mut self, ctx: &egui::Context) {
        self.archive = None;
        self.cwd = ROOT;
        self.selected.clear();
        self.show_info = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("MacExtract".into()));
    }

    // ----- job completion --------------------------------------------------

    fn poll_job(&mut self, ctx: &egui::Context) {
        let Some(job) = self.job.as_ref() else { return };
        let outcome = match job.rx.try_recv() {
            Ok(o) => o,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.job = None;
                self.error = Some("The operation stopped unexpectedly.".into());
                return;
            }
        };
        let job = self.job.take().unwrap();
        let progress = job.progress;
        match outcome {
            Outcome::Opened { path, password, result } => match result {
                Ok(reader) => {
                    let name = file_name(&path);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} — MacExtract")));
                    let opened = Opened::new(path, password, reader);
                    debug(&format!("opened {} ({} entries)", opened.path.display(), opened.entries.len()));
                    self.status = format!(
                        "{} · {} items · {}",
                        opened.info.format_name,
                        opened.entries.len(),
                        util::human(opened.tree.node(ROOT).size)
                    );
                    self.archive = Some(opened);
                    self.cwd = ROOT;
                    self.selected.clear();
                    self.anchor = None;
                    self.filter.clear();
                }
                Err(e) if e.needs_password() => {
                    self.password = Some(PasswordDialog {
                        purpose: PasswordFor::Open(path),
                        text: String::new(),
                        wrong: matches!(e, Error::WrongPassword) || password.is_some(),
                        focus: true,
                    });
                }
                Err(e) => {
                    debug(&format!("open failed: {e}"));
                    self.error = Some(format!("Could not open {}:\n{e}", file_name(&path)));
                }
            },
            Outcome::Extracted {
                reader,
                password,
                result,
                retry,
            } => {
                self.restore_reader(reader, &password);
                match result {
                    Ok(report) => {
                        if matches!(retry.as_ref().map(|r| &r.dest), Some(Dest::OpenTemp)) {
                            match report.written.first() {
                                Some(p) if report.errors.is_empty() => macos::open_with_default_app(p),
                                _ => self.show_report("Could not open the file", &report, None),
                            }
                        } else {
                            self.status = format!(
                                "Extracted {} items ({}) in {:.1}s",
                                report.files,
                                util::human(report.bytes),
                                report.elapsed.as_secs_f64()
                            );
                            let title = if report.errors.is_empty() { "Extraction complete" } else { "Extraction finished with errors" };
                            let dest = report.dest.clone();
                            self.show_report(title, &report, Some(dest));
                        }
                    }
                    Err(Error::Cancelled) => self.status = "Cancelled.".into(),
                    Err(e) if e.needs_password() => {
                        if let Some(req) = retry {
                            self.password = Some(PasswordDialog {
                                purpose: PasswordFor::Extract(req),
                                text: String::new(),
                                wrong: matches!(e, Error::WrongPassword) || password.is_some(),
                                focus: true,
                            });
                        }
                    }
                    Err(e) => self.error = Some(format!("Extraction failed:\n{e}")),
                }
            }
            Outcome::Tested { reader, password, result } => {
                self.restore_reader(reader, &password);
                match result {
                    Ok(report) => {
                        let title = if report.errors.is_empty() { "No errors found" } else { "The archive is damaged" };
                        self.show_report(title, &report, None);
                    }
                    Err(Error::Cancelled) => self.status = "Cancelled.".into(),
                    Err(e) if e.needs_password() => {
                        self.password = Some(PasswordDialog {
                            purpose: PasswordFor::Test,
                            text: String::new(),
                            wrong: matches!(e, Error::WrongPassword) || password.is_some(),
                            focus: true,
                        });
                    }
                    Err(e) => self.error = Some(format!("Test failed:\n{e}")),
                }
            }
            Outcome::Created { output, result } => match result {
                Ok(stats) => {
                    let secs = progress.elapsed().as_secs_f64();
                    let pct = if stats.input_bytes > 0 { stats.output_bytes as f64 * 100.0 / stats.input_bytes as f64 } else { 100.0 };
                    self.status = format!("Created {}", file_name(&output));
                    self.report = Some(Report {
                        title: "Archive created".into(),
                        lines: vec![
                            output.display().to_string(),
                            format!(
                                "{} items · {} → {} ({pct:.1}%)",
                                stats.files,
                                util::human(stats.input_bytes),
                                util::human(stats.output_bytes)
                            ),
                            format!("{secs:.1} s · {}/s", util::human((stats.input_bytes as f64 / secs.max(1e-3)) as u64)),
                        ],
                        errors: progress.warnings(),
                        reveal: Some(output),
                    });
                }
                Err(Error::Cancelled) => self.status = "Cancelled.".into(),
                Err(e) => self.error = Some(format!("Could not create {}:\n{e}", file_name(&output))),
            },
            Outcome::Bench(r) => match r {
                Ok(results) => self.bench = Some(results),
                Err(e) => self.error = Some(format!("Benchmark failed: {e}")),
            },
        }
    }

    fn restore_reader(&mut self, reader: Option<Reader>, password: &Option<String>) {
        if let (Some(a), Some(r)) = (self.archive.as_mut(), reader) {
            a.reader = Some(r);
            a.password = password.clone();
        }
    }

    fn show_report(&mut self, title: &str, report: &ExtractReport, reveal: Option<PathBuf>) {
        let mut lines = vec![format!(
            "{} items · {} · {:.1} s",
            report.files,
            util::human(report.bytes),
            report.elapsed.as_secs_f64()
        )];
        if let Some(d) = &reveal {
            lines.insert(0, d.display().to_string());
        }
        let mut errors = report.errors.clone();
        errors.extend(report.warnings.iter().map(|w| format!("Warning: {w}")));
        self.report = Some(Report {
            title: title.into(),
            lines,
            errors,
            reveal,
        });
    }

    // ----- UI pieces -------------------------------------------------------

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let has = self.archive.is_some() && !self.busy();
        ui.horizontal(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);
            if ui.add_enabled(!self.busy(), egui::Button::new("📂 Open…")).on_hover_text("Open an archive (⌘O)").clicked() {
                self.pick_and_open(&ctx);
            }
            if ui.add_enabled(!self.busy(), egui::Button::new("🗜 Compress…")).on_hover_text("Create an archive (⌘N)").clicked() {
                self.pick_and_compress();
            }
            ui.separator();
            let what = if self.selected.is_empty() { "all" } else { "selected" };
            if ui
                .add_enabled(has, egui::Button::new("⬇ Extract…"))
                .on_hover_text(format!("Extract {what} items to a folder you choose (⌘E)"))
                .clicked()
            {
                self.extract_with_dialog(&ctx);
            }
            if ui
                .add_enabled(has, egui::Button::new("Extract Here"))
                .on_hover_text(format!("Extract {what} items next to the archive"))
                .clicked()
            {
                self.extract_here(&ctx);
            }
            if ui.add_enabled(has, egui::Button::new("✔ Test")).on_hover_text("Verify every file's checksum").clicked() {
                self.start_test(&ctx, None);
            }
            if ui.add_enabled(self.archive.is_some(), egui::Button::new("ℹ Info")).clicked() {
                self.show_info = !self.show_info;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_enabled(!self.busy(), egui::Button::new("⏱ Benchmark")).clicked() {
                    self.start_bench(&ctx);
                }
                if self.archive.is_some() {
                    ui.add(egui::TextEdit::singleline(&mut self.filter).hint_text("🔍 Filter").desired_width(160.0));
                }
            });
        });
    }

    fn pick_and_open(&mut self, ctx: &egui::Context) {
        if let Some(p) = rfd::FileDialog::new().set_title("Open Archive").pick_file() {
            self.open_archive(ctx, p, None);
        }
    }

    fn pick_and_compress(&mut self) {
        if let Some(paths) = rfd::FileDialog::new().set_title("Choose Files and Folders to Compress").pick_files_or_folders() {
            if !paths.is_empty() {
                self.create = Some(CreateForm::new(paths));
            }
        }
    }

    fn breadcrumbs(&mut self, ui: &mut egui::Ui) {
        let Some(a) = self.archive.as_ref() else { return };
        let mut chain = Vec::new();
        let mut n = self.cwd;
        while n != ROOT {
            chain.push(n);
            n = a.tree.node(n).parent;
        }
        chain.reverse();
        let mut go = None;
        let mut up = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(self.cwd != ROOT, egui::Button::new("⬆").small()).on_hover_text("Up (⌘↑)").clicked() {
                up = true;
            }
            if ui.link(RichText::new(file_name(&a.path)).strong()).clicked() {
                go = Some(ROOT);
            }
            for id in chain {
                ui.label(RichText::new("›").weak());
                if ui.link(&a.tree.node(id).name).clicked() {
                    go = Some(id);
                }
            }
        });
        if up {
            self.go_up();
        } else if let Some(g) = go {
            self.cwd = g;
            self.selected.clear();
        }
    }

    /// Children of the current folder after filtering and sorting.
    fn visible_children(&self) -> Vec<NodeId> {
        let Some(a) = self.archive.as_ref() else { return Vec::new() };
        let filter = self.filter.to_lowercase();
        let mut kids: Vec<NodeId> = if filter.is_empty() {
            a.tree.node(self.cwd).children.iter().copied().filter(|&c| !a.hidden[c as usize]).collect()
        } else {
            // Search the whole subtree when filtering.
            let mut out = Vec::new();
            let mut stack = vec![self.cwd];
            while let Some(n) = stack.pop() {
                for &c in &a.tree.node(n).children {
                    if a.hidden[c as usize] {
                        continue;
                    }
                    if a.tree.node(c).name.to_lowercase().contains(&filter) {
                        out.push(c);
                    }
                    stack.push(c);
                }
            }
            out
        };
        let (key, asc) = self.sort;
        kids.sort_by(|&x, &y| {
            let (nx, ny) = (a.tree.node(x), a.tree.node(y));
            let ord = ny.is_dir.cmp(&nx.is_dir).then_with(|| {
                let o = match key {
                    SortKey::Name => natural_cmp(&nx.name, &ny.name),
                    SortKey::Size => nx.size.cmp(&ny.size),
                    SortKey::Packed => nx.packed.cmp(&ny.packed),
                    SortKey::Modified => nx.mtime.map(|t| t.secs).cmp(&ny.mtime.map(|t| t.secs)),
                };
                if asc { o } else { o.reverse() }
            });
            ord.then_with(|| x.cmp(&y))
        });
        kids
    }

    fn file_table(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let kids = self.visible_children();
        let Some(a) = self.archive.as_ref() else { return };
        let filtering = !self.filter.is_empty();
        let mut clicked: Option<(NodeId, Modifiers)> = None;
        let mut activated: Option<NodeId> = None;
        let mut sort_by: Option<SortKey> = None;
        let row_h = 22.0;
        let header = |ui: &mut egui::Ui, label: &str, key: SortKey, sort: (SortKey, bool), sort_by: &mut Option<SortKey>| {
            let arrow = if sort.0 == key { if sort.1 { " ▲" } else { " ▼" } } else { "" };
            if ui.add(egui::Button::new(RichText::new(format!("{label}{arrow}")).strong()).frame(false)).clicked() {
                *sort_by = Some(key);
            }
        };
        let sort = self.sort;
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(220.0).clip(true))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::initial(130.0).at_least(80.0))
            .column(Column::initial(110.0).at_least(60.0).clip(true))
            .header(24.0, |mut h| {
                h.col(|ui| header(ui, "Name", SortKey::Name, sort, &mut sort_by));
                h.col(|ui| header(ui, "Size", SortKey::Size, sort, &mut sort_by));
                h.col(|ui| header(ui, "Packed", SortKey::Packed, sort, &mut sort_by));
                h.col(|ui| header(ui, "Modified", SortKey::Modified, sort, &mut sort_by));
                h.col(|ui| {
                    ui.label(RichText::new("Method").strong());
                });
            })
            .body(|body| {
                body.rows(row_h, kids.len(), |mut row| {
                    let id = kids[row.index()];
                    let node = a.tree.node(id);
                    let entry = node.entry.map(|i| &a.entries[i]);
                    row.set_selected(self.selected.contains(&id));
                    row.col(|ui| {
                        let icon = if node.is_dir {
                            "📁"
                        } else if entry.is_some_and(|e| e.kind == mx_core::EntryKind::Symlink) {
                            "🔗"
                        } else {
                            "📄"
                        };
                        let name = if filtering { a.tree.path_of(id) } else { node.name.clone() };
                        let lock = if entry.is_some_and(|e| e.encrypted) { " 🔒" } else { "" };
                        ui.add(egui::Label::new(format!("{icon} {name}{lock}")).selectable(false).truncate());
                    });
                    row.col(|ui| {
                        let text = if node.is_dir { format!("{} items", node.files) } else { util::human(node.size) };
                        ui.add(egui::Label::new(RichText::new(text).weak()).selectable(false));
                    });
                    row.col(|ui| {
                        let text = if node.packed > 0 { util::human(node.packed) } else { String::new() };
                        ui.add(egui::Label::new(RichText::new(text).weak()).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(RichText::new(util::date(node.mtime)).weak()).selectable(false));
                    });
                    row.col(|ui| {
                        let m = entry.and_then(|e| e.method.clone()).unwrap_or_default();
                        ui.add(egui::Label::new(RichText::new(m).weak()).selectable(false).truncate());
                    });
                    let resp = row.response();
                    if resp.double_clicked() {
                        activated = Some(id);
                    } else if resp.clicked() {
                        clicked = Some((id, ctx.input(|i| i.modifiers)));
                    } else if resp.secondary_clicked() && !self.selected.contains(&id) {
                        clicked = Some((id, Modifiers::NONE));
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Open").clicked() {
                            activated = Some(id);
                        }
                    });
                });
            });

        if let Some(k) = sort_by {
            self.sort = if self.sort.0 == k { (k, !self.sort.1) } else { (k, true) };
        }
        if let Some((id, m)) = clicked {
            if m.command {
                if !self.selected.remove(&id) {
                    self.selected.insert(id);
                }
                self.anchor = Some(id);
            } else if m.shift {
                if let Some(anchor) = self.anchor {
                    let (p1, p2) = (kids.iter().position(|&k| k == anchor), kids.iter().position(|&k| k == id));
                    if let (Some(p1), Some(p2)) = (p1, p2) {
                        self.selected = kids[p1.min(p2)..=p1.max(p2)].iter().copied().collect();
                    }
                }
            } else {
                self.selected.clear();
                self.selected.insert(id);
                self.anchor = Some(id);
            }
        }
        if let Some(id) = activated {
            if !self.busy() {
                if filtering && self.archive.as_ref().is_some_and(|a| a.tree.node(id).is_dir) {
                    self.filter.clear();
                }
                self.activate(&ctx, id);
            }
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.28);
            ui.label(RichText::new("🗜").size(56.0));
            ui.add_space(8.0);
            ui.heading("MacExtract");
            ui.label(RichText::new("Drop an archive here to browse it, or files and folders to compress them.").weak());
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let w = 290.0;
                ui.add_space((ui.available_width() - w).max(0.0) / 2.0);
                if ui.add_sized([140.0, 30.0], egui::Button::new("Open Archive…")).clicked() {
                    self.pick_and_open(&ctx);
                }
                if ui.add_sized([140.0, 30.0], egui::Button::new("Compress Files…")).clicked() {
                    self.pick_and_compress();
                }
            });
            ui.add_space(18.0);
            ui.label(
                RichText::new("7z · zip · rar · tar · gz · xz · zst · bz2 · iso · cab · xar · cpio · deb · rpm · lzh").small().weak(),
            );
        });
    }

    fn info_window(&mut self, ctx: &egui::Context) {
        let Some(a) = self.archive.as_ref() else { return };
        let mut open = self.show_info;
        egui::Window::new("Archive Info").open(&mut open).resizable(false).collapsible(false).show(ctx, |ui| {
            let i = &a.info;
            let root = a.tree.node(ROOT);
            egui::Grid::new("info").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                let mut row = |k: &str, v: String| {
                    ui.label(RichText::new(k).weak());
                    ui.label(v);
                    ui.end_row();
                };
                row("File", a.path.display().to_string());
                row("Format", i.format_name.clone());
                row("Archive size", util::human(i.physical_size));
                row("Content size", util::human(root.size));
                if root.size > 0 && i.physical_size > 0 {
                    row("Ratio", format!("{:.1}%", i.physical_size as f64 * 100.0 / root.size as f64));
                }
                row("Items", format!("{} ({} files)", a.entries.len(), root.files));
                if !i.method.is_empty() {
                    row("Method", i.method.clone());
                }
                row("Solid", if i.solid { format!("yes, {} blocks", i.blocks) } else { "no".into() });
                row(
                    "Encryption",
                    if i.encrypted_headers {
                        "contents and file names".into()
                    } else if i.has_encrypted {
                        "contents".into()
                    } else {
                        "none".into()
                    },
                );
                if let Some(c) = &i.comment {
                    row("Comment", c.clone());
                }
            });
        });
        self.show_info = open;
    }

    fn progress_modal(&mut self, ctx: &egui::Context) {
        let Some(job) = self.job.as_ref() else { return };
        let s = job.progress.snapshot();
        let title = job.title.clone();
        let progress = job.progress.clone();
        egui::Modal::new(egui::Id::unique("progress")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.heading(title);
            ui.add_space(6.0);
            let indeterminate = s.total_bytes == 0 && s.total_files == 0;
            let mut bar = egui::ProgressBar::new(s.fraction()).desired_height(10.0);
            if indeterminate {
                bar = bar.animate(true);
            }
            ui.add(bar);
            ui.add_space(4.0);
            let mut detail = format!("{} {}", s.phase.label(), util::human(s.done_bytes));
            if s.total_bytes > 0 {
                detail.push_str(&format!(" of {}", util::human(s.total_bytes)));
            }
            if s.elapsed.as_secs_f64() > 0.5 && s.speed() > 0.0 {
                detail.push_str(&format!(" · {}/s", util::human(s.speed() as u64)));
            }
            if let Some(eta) = s.eta() {
                detail.push_str(&format!(" · {} left", util::duration(eta)));
            }
            if s.paused {
                detail.push_str(" · paused");
            }
            ui.label(detail);
            if s.total_files > 0 {
                ui.label(RichText::new(format!("{} of {} items", s.done_files.min(s.total_files), s.total_files)).weak());
            }
            ui.add(egui::Label::new(RichText::new(&s.current).small().weak()).truncate());
            if s.errors > 0 {
                ui.label(RichText::new(format!("{} errors so far", s.errors)).color(Color32::from_rgb(220, 80, 60)));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if s.cancelled {
                    ui.label("Cancelling…");
                    return;
                }
                if ui.button(if s.paused { "Resume" } else { "Pause" }).clicked() {
                    progress.set_paused(!s.paused);
                }
                if ui.button("Cancel").clicked() {
                    progress.cancel();
                }
            });
        });
    }

    fn overwrite_modal(&mut self, ctx: &egui::Context) {
        let Some((existing, member)) = self.prompt.pending() else { return };
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("overwrite")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading("Replace existing file?");
            ui.add_space(4.0);
            ui.label(format!("“{}” already exists in the destination.", file_name(&existing)));
            ui.label(RichText::new(existing.display().to_string()).small().weak());
            ui.label(RichText::new(format!("From the archive: {member}")).small().weak());
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Replace").clicked() {
                    answer = Some(OverwriteAnswer::Yes);
                }
                if ui.button("Replace All").clicked() {
                    answer = Some(OverwriteAnswer::YesToAll);
                }
                if ui.button("Skip").clicked() {
                    answer = Some(OverwriteAnswer::No);
                }
                if ui.button("Skip All").clicked() {
                    answer = Some(OverwriteAnswer::NoToAll);
                }
                if ui.button("Keep Both").on_hover_text("Rename the extracted file").clicked() {
                    answer = Some(OverwriteAnswer::Rename);
                }
                if ui.button("Keep Both for All").clicked() {
                    answer = Some(OverwriteAnswer::RenameAll);
                }
                if ui.button("Stop").clicked() {
                    answer = Some(OverwriteAnswer::Cancel);
                }
            });
        });
        if let Some(a) = answer {
            self.prompt.answer(a);
        }
    }

    fn password_modal(&mut self, ctx: &egui::Context) {
        let Some(d) = self.password.as_mut() else { return };
        let mut submit = false;
        let mut cancel = false;
        let what = match &d.purpose {
            PasswordFor::Open(p) => format!("“{}” is encrypted.", file_name(p)),
            _ => "The files in this archive are encrypted.".to_string(),
        };
        egui::Modal::new(egui::Id::unique("password")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Enter Password");
            ui.label(what);
            if d.wrong {
                ui.label(RichText::new("That password is not correct.").color(Color32::from_rgb(220, 80, 60)));
            }
            ui.add_space(6.0);
            let r = ui.add(egui::TextEdit::singleline(&mut d.text).password(true).desired_width(f32::INFINITY));
            if d.focus {
                r.request_focus();
                d.focus = false;
            }
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                submit = true;
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() {
                    submit = true;
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    cancel = true;
                }
            });
        });
        if cancel {
            self.password = None;
        } else if submit {
            let d = self.password.take().unwrap();
            let pw = Some(d.text);
            match d.purpose {
                PasswordFor::Open(path) => self.open_archive(ctx, path, pw),
                PasswordFor::Extract(req) => self.start_extract(ctx, req, pw),
                PasswordFor::Test => self.start_test(ctx, pw),
            }
        }
    }

    fn create_modal(&mut self, ctx: &egui::Context) {
        let Some(f) = self.create.as_mut() else { return };
        let mut go = false;
        let mut cancel = false;
        egui::Modal::new(egui::Id::unique("create")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("Compress");
            ui.add_space(4.0);
            let names: Vec<String> = f.inputs.iter().map(|p| file_name(p)).collect();
            let summary = if names.len() <= 3 { names.join(", ") } else { format!("{}, {} and {} more", names[0], names[1], names.len() - 2) };
            ui.label(RichText::new(summary).weak());
            ui.add_space(8.0);
            egui::Grid::new("create-grid").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                ui.label("Format");
                let before = f.format;
                egui::ComboBox::from_id_salt("fmt").selected_text(format_label(f.format)).width(220.0).show_ui(ui, |ui| {
                    for &fmt in mx_core::format::WRITABLE {
                        ui.selectable_value(&mut f.format, fmt, format_label(fmt));
                    }
                });
                if f.format != before {
                    f.output = retarget_output(&f.output, before, f.format);
                }
                ui.end_row();

                ui.label("Save as");
                ui.horizontal(|ui| {
                    let mut s = f.output.display().to_string();
                    if ui.add(egui::TextEdit::singleline(&mut s).desired_width(330.0)).changed() {
                        f.output = PathBuf::from(s);
                    }
                    if ui.button("Choose…").clicked() {
                        let mut dlg = rfd::FileDialog::new().set_title("Save Archive As");
                        if let Some(dir) = f.output.parent() {
                            dlg = dlg.set_directory(dir);
                        }
                        if let Some(name) = f.output.file_name() {
                            dlg = dlg.set_file_name(name.to_string_lossy());
                        }
                        if let Some(p) = dlg.save_file() {
                            f.output = p;
                        }
                    }
                });
                ui.end_row();

                ui.label("Compression");
                ui.horizontal(|ui| {
                    ui.add(egui::Slider::new(&mut f.level, 0..=9).show_value(false));
                    ui.label(level_label(f.level));
                });
                ui.end_row();

                if f.supports_password() {
                    ui.label("Password");
                    ui.add(egui::TextEdit::singleline(&mut f.password).password(true).hint_text("optional").desired_width(240.0));
                    ui.end_row();
                    if !f.password.is_empty() {
                        ui.label("Confirm");
                        ui.add(egui::TextEdit::singleline(&mut f.confirm).password(true).desired_width(240.0));
                        ui.end_row();
                    }
                }
            });
            ui.add_space(6.0);
            if f.format == Format::SevenZ {
                ui.checkbox(&mut f.solid, "Solid archive (smaller; slower to extract single files)");
                if !f.password.is_empty() {
                    ui.checkbox(&mut f.encrypt_names, "Encrypt file names");
                }
            }
            if f.format == Format::Zip && !f.password.is_empty() {
                ui.label(RichText::new("ZIP uses AES-256. File names stay visible; use 7z to hide them.").small().weak());
            }
            ui.checkbox(&mut f.exclude_mac_junk, "Leave out .DS_Store and other macOS clutter");
            let mut problem = None;
            if f.single_stream() && (f.inputs.len() != 1 || !f.inputs[0].is_file()) {
                problem = Some(format!("{} compresses a single file. Use a tar format for folders.", format_label(f.format)));
            } else if !f.password.is_empty() && f.password != f.confirm {
                problem = Some("The passwords don't match.".to_string());
            } else if f.output.as_os_str().is_empty() {
                problem = Some("Choose where to save the archive.".to_string());
            } else if f.output.exists() {
                problem = Some("A file with that name already exists; it will be replaced.".to_string());
            }
            if let Some(p) = &problem {
                ui.label(RichText::new(p).color(Color32::from_rgb(220, 140, 40)));
            }
            let blocking = problem.as_deref().is_some_and(|p| !p.contains("replaced"));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add_enabled(!blocking, egui::Button::new("Compress")).clicked() {
                    go = true;
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape)) {
                    cancel = true;
                }
            });
        });
        if cancel {
            self.create = None;
        } else if go {
            self.start_create(ctx);
        }
    }

    fn report_modal(&mut self, ctx: &egui::Context) {
        let Some(r) = self.report.as_ref() else { return };
        let mut close = false;
        let mut reveal = None;
        egui::Modal::new(egui::Id::unique("report")).show(ctx, |ui| {
            ui.set_width(480.0);
            ui.heading(&r.title);
            ui.add_space(4.0);
            for l in &r.lines {
                ui.label(l);
            }
            if !r.errors.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new(format!("{} problems:", r.errors.len())).strong());
                egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                    for e in &r.errors {
                        ui.label(RichText::new(e).small().color(Color32::from_rgb(220, 80, 60)));
                    }
                });
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() || ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Escape)) {
                    close = true;
                }
                if let Some(p) = &r.reveal {
                    if ui.button("Show in Finder").clicked() {
                        reveal = Some(p.clone());
                        close = true;
                    }
                }
            });
        });
        if let Some(p) = reveal {
            macos::reveal(&p);
        }
        if close {
            self.report = None;
        }
    }

    fn error_modal(&mut self, ctx: &egui::Context) {
        let Some(msg) = self.error.clone() else { return };
        let mut close = false;
        egui::Modal::new(egui::Id::unique("error")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Something went wrong");
            ui.add_space(4.0);
            ui.label(msg);
            ui.add_space(8.0);
            if ui.button("OK").clicked() || ui.input(|i| i.key_pressed(Key::Enter) || i.key_pressed(Key::Escape)) {
                close = true;
            }
        });
        if close {
            self.error = None;
        }
    }

    fn bench_window(&mut self, ctx: &egui::Context) {
        let Some(results) = self.bench.as_ref() else { return };
        let mut open = true;
        egui::Window::new("Benchmark").open(&mut open).resizable(false).show(ctx, |ui| {
            ui.label(
                RichText::new(format!("128 MB of mixed synthetic data · {} threads", mx_core::fsutil::default_threads())).weak(),
            );
            ui.add_space(4.0);
            egui::Grid::new("bench").striped(true).num_columns(5).spacing([18.0, 4.0]).show(ui, |ui| {
                for h in ["Codec", "Level", "Compress", "Decompress", "Size"] {
                    ui.label(RichText::new(h).strong());
                }
                ui.end_row();
                for r in results {
                    ui.label(r.codec);
                    ui.label(r.level.to_string());
                    ui.label(format!("{:.0} MB/s", r.compress_mbps()));
                    ui.label(format!("{:.0} MB/s", r.decompress_mbps()));
                    ui.label(format!("{:.1}%", r.ratio() * 100.0));
                    ui.end_row();
                }
            });
        });
        if !open {
            self.bench = None;
        }
    }

    fn handle_drops_and_keys(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        if !dropped.is_empty() && self.modal_open().not() {
            self.open_paths(ctx, dropped);
        }
        let queued = macos::take_paths();
        if !queued.is_empty() {
            if self.busy() {
                macos::queue_paths(queued); // try again when the current job is done
            } else {
                self.open_paths(ctx, queued);
            }
        }
        if self.modal_open() {
            return;
        }
        let shortcut = |k: Key| KeyboardShortcut::new(Modifiers::COMMAND, k);
        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::O))) && !self.busy() {
            self.pick_and_open(ctx);
        }
        if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::N))) && !self.busy() {
            self.pick_and_compress();
        }
        if self.archive.is_some() && !self.busy() {
            if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::E))) {
                self.extract_with_dialog(ctx);
            }
            if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::W))) {
                self.close_archive(ctx);
            }
            if ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::A))) {
                self.selected = self.visible_children().into_iter().collect();
            }
            let up = ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::ArrowUp)))
                || ctx.input(|i| i.key_pressed(Key::Backspace) && !i.modifiers.any() && !ctx.egui_wants_keyboard_input());
            if up {
                self.go_up();
            }
            let enter = ctx.input(|i| i.key_pressed(Key::Enter)) && !ctx.egui_wants_keyboard_input();
            if enter && self.selected.len() == 1 {
                let id = *self.selected.iter().next().unwrap();
                self.activate(ctx, id);
            }
            // Arrow keys move the selection.
            let (down, upk) = ctx.input(|i| (i.key_pressed(Key::ArrowDown), i.key_pressed(Key::ArrowUp) && !i.modifiers.command));
            if (down || upk) && !ctx.egui_wants_keyboard_input() {
                let kids = self.visible_children();
                if !kids.is_empty() {
                    let cur = self.anchor.and_then(|a| kids.iter().position(|&k| k == a));
                    let next = match (cur, down) {
                        (None, _) => 0,
                        (Some(p), true) => (p + 1).min(kids.len() - 1),
                        (Some(p), false) => p.saturating_sub(1),
                    };
                    self.selected.clear();
                    self.selected.insert(kids[next]);
                    self.anchor = Some(kids[next]);
                }
            }
        }
    }

    fn modal_open(&self) -> bool {
        self.job.is_some() || self.password.is_some() || self.create.is_some() || self.report.is_some() || self.error.is_some()
    }
}

trait Not {
    fn not(self) -> bool;
}

impl Not for bool {
    fn not(self) -> bool {
        !self
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_job(ctx);
        self.handle_drops_and_keys(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.add_space(6.0);
            self.toolbar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(&self.status).small().weak());
                if !self.selected.is_empty() {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("{} selected", self.selected.len())).small().weak());
                    });
                }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| {
            if self.archive.is_some() {
                self.breadcrumbs(ui);
                ui.add_space(2.0);
                self.file_table(ui);
            } else {
                self.empty_state(ui);
            }
        });

        // Drop target highlight.
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let rect = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(90));
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to open or compress",
                egui::FontId::proportional(22.0),
                Color32::WHITE,
            );
        }

        self.info_window(&ctx);
        self.bench_window(&ctx);
        self.create_modal(&ctx);
        self.password_modal(&ctx);
        self.report_modal(&ctx);
        self.error_modal(&ctx);
        self.progress_modal(&ctx);
        self.overwrite_modal(&ctx);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Opt-in diagnostics for scripted testing: `MX_GUI_DEBUG=1`.
fn debug(msg: &str) {
    if std::env::var_os("MX_GUI_DEBUG").is_some() {
        eprintln!("[MacExtract] {msg}");
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string())
}

fn format_label(f: Format) -> &'static str {
    match f {
        Format::SevenZ => "7z — best compression",
        Format::Zip => "ZIP — opens everywhere",
        Format::Tar => "tar — no compression",
        Format::TarGz => "tar.gz",
        Format::TarXz => "tar.xz — small",
        Format::TarZst => "tar.zst — fast",
        Format::TarBz2 => "tar.bz2",
        Format::Gz => "gz (single file)",
        Format::Xz => "xz (single file)",
        Format::Zst => "zst (single file)",
        Format::Bz2 => "bz2 (single file)",
        _ => "other",
    }
}

fn level_label(level: u32) -> &'static str {
    match level {
        0 => "Store (no compression)",
        1 | 2 => "Fastest",
        3 | 4 => "Fast",
        5 | 6 => "Normal",
        7 | 8 => "Maximum",
        _ => "Ultra",
    }
}

/// Swap the extension of `out` from `from`'s to `to`'s.
fn retarget_output(out: &Path, from: Format, to: Format) -> PathBuf {
    let s = out.display().to_string();
    let old = format!(".{}", from.extension());
    let base = s.strip_suffix(&old).unwrap_or(&s);
    PathBuf::from(format!("{base}.{}", to.extension()))
}

/// "file2" before "file10".
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(c1), Some(c2)) if c1.is_ascii_digit() && c2.is_ascii_digit() => {
                let n1: String = std::iter::from_fn(|| x.next_if(|c| c.is_ascii_digit())).collect();
                let n2: String = std::iter::from_fn(|| y.next_if(|c| c.is_ascii_digit())).collect();
                let (t1, t2) = (n1.trim_start_matches('0'), n2.trim_start_matches('0'));
                let o = t1.len().cmp(&t2.len()).then_with(|| t1.cmp(t2));
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (Some(c1), Some(c2)) => {
                let o = c1.to_lowercase().cmp(c2.to_lowercase());
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Remove temp folders (files opened from archives) left by earlier runs.
fn clean_old_temp_dirs() {
    let Ok(dir) = std::fs::read_dir(std::env::temp_dir()) else { return };
    let mine = format!("MacExtract-{}", std::process::id());
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(pid) = name.strip_prefix("MacExtract-") {
            let alive = pid.parse::<i32>().is_ok_and(|p| unsafe { libc::kill(p, 0) } == 0);
            if name != mine && !alive {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering::*;

    #[test]
    fn natural_order() {
        assert_eq!(natural_cmp("file2", "file10"), Less);
        assert_eq!(natural_cmp("File10", "file9"), Greater);
        assert_eq!(natural_cmp("a007", "a7"), Less); // equal numbers fall back to the raw strings
        assert_eq!(natural_cmp("abc", "abcd"), Less);
    }

    #[test]
    fn retarget() {
        let p = retarget_output(Path::new("/x/Photos.zip"), Format::Zip, Format::TarZst);
        assert_eq!(p, PathBuf::from(format!("/x/Photos.{}", Format::TarZst.extension())));
    }
}
