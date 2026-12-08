//! The Zipwell window: a file browser over the open archive, plus dialogs for
//! extracting, compressing, passwords, overwrite questions and progress.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Key, KeyboardShortcut, Layout, Modifiers, RichText, Sense, Stroke, Vec2, vec2,
};
use egui_extras::{Column, TableBuilder};
use mx_core::{
    ArchiveInfo, ArchiveReader, CreateOptions, CreateStats, Entry, Error, ExtractOptions, ExtractReport, Format,
    OverwriteAnswer, OverwriteMode, Progress, Selection, Tree,
    bench::BenchResult,
    tree::{NodeId, ROOT},
};

use crate::{
    icons::{self, Icons},
    macos,
    prompt::GuiPrompt,
    shot::{Scene, Shot},
    style, util, widgets,
};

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
enum RowAction {
    Open,
    ExtractHere,
    ExtractTo,
    Info,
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

/// What to do once the user grants the App Sandbox access to a folder.
enum AfterAccess {
    Open(PathBuf, Option<String>),
    Extract(ExtractRequest),
    Create(CreateForm),
}

struct AccessRequest {
    dir: PathBuf,
    write: bool,
    then: AfterAccess,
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
    access: Option<AccessRequest>,
    show_info: bool,
    bench: Option<Vec<BenchResult>>,
    status: String,
    temp_root: PathBuf,
    temp_seq: usize,
    shot: Option<Shot>,
    frame: u64,
    icons: Icons,
    /// "Show in Finder" target for the last status message.
    status_reveal: Option<PathBuf>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> App {
        style::install(&cc.egui_ctx);
        macos::set_context(&cc.egui_ctx);
        macos::restore_folder_access();
        macos::install_menu_bar();
        Shot::apply_theme(&cc.egui_ctx);
        let temp_root = std::env::temp_dir().join(format!("Zipwell-{}", std::process::id()));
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
            access: None,
            show_info: false,
            bench: None,
            status: String::new(),
            temp_root,
            temp_seq: 0,
            shot: Shot::from_env(),
            frame: 0,
            icons: Icons::default(),
            status_reveal: None,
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
        // Multi-part archives read their sibling volumes, which needs the folder.
        if util::is_multivolume(&path) {
            let dir = parent_dir(&path);
            if !macos::can_access(&dir, false) {
                self.request_access(dir, false, AfterAccess::Open(path, password));
                return;
            }
        }
        let name = file_name(&path);
        self.job = Some(Job::spawn(ctx, format!("Opening {name}"), move |_p| {
            let result = mx_core::open(&path, password.as_deref());
            Outcome::Opened { path, password, result }
        }));
    }

    fn start_extract(&mut self, ctx: &egui::Context, req: ExtractRequest, password_override: Option<String>) {
        if let Dest::SmartIn(dir) = &req.dest {
            if !macos::can_access(dir, true) {
                self.request_access(dir.clone(), true, AfterAccess::Extract(req));
                return;
            }
        }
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
        let dir = parent_dir(&form.output);
        if !macos::can_access(&dir, true) {
            self.request_access(dir, true, AfterAccess::Create(form));
            return;
        }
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
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("Zipwell".into()));
        self.status.clear();
        self.status_reveal = None;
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
                    ctx.send_viewport_cmd(egui::ViewportCommand::Title(name.clone()));
                    let opened = Opened::new(path, password, reader);
                    debug(&format!("opened {} ({} entries)", opened.path.display(), opened.entries.len()));
                    self.status.clear();
                    self.status_reveal = None;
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
                    let dir = parent_dir(&path);
                    if macos::sandboxed() && !macos::can_access(&dir, false) {
                        // Possibly a multi-part archive whose other parts we can't see yet.
                        self.request_access(dir, false, AfterAccess::Open(path, password));
                    } else {
                        self.error = Some(format!("“{}” couldn’t be opened.\n{e}", file_name(&path)));
                    }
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
                                _ => self.show_report("The file couldn’t be opened.", &report, None),
                            }
                        } else {
                            let dest = report.dest.clone();
                            let n = report.files;
                            self.status = format!(
                                "Extracted {n} {} to “{}”.",
                                if n == 1 { "item" } else { "items" },
                                file_name(&dest)
                            );
                            self.status_reveal = Some(dest.clone());
                            // Success needs no alert; problems do.
                            if !report.errors.is_empty() || !report.warnings.is_empty() {
                                self.show_report("Some items couldn’t be extracted.", &report, Some(dest));
                            }
                        }
                    }
                    Err(Error::Cancelled) => self.status = "Stopped.".into(),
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
                    Err(e) => self.error = Some(format!("The items couldn’t be extracted.\n{e}")),
                }
            }
            Outcome::Tested { reader, password, result } => {
                self.restore_reader(reader, &password);
                match result {
                    Ok(report) => {
                        let name = self.archive.as_ref().map(|a| file_name(&a.path)).unwrap_or_default();
                        let title = if report.errors.is_empty() {
                            format!("No problems found in “{name}”.")
                        } else {
                            format!("“{name}” is damaged.")
                        };
                        self.show_report(&title, &report, None);
                    }
                    Err(Error::Cancelled) => self.status = "Stopped.".into(),
                    Err(e) if e.needs_password() => {
                        self.password = Some(PasswordDialog {
                            purpose: PasswordFor::Test,
                            text: String::new(),
                            wrong: matches!(e, Error::WrongPassword) || password.is_some(),
                            focus: true,
                        });
                    }
                    Err(e) => self.error = Some(format!("The archive couldn’t be tested.\n{e}")),
                }
            }
            Outcome::Created { output, result } => match result {
                Ok(stats) => {
                    let pct = if stats.input_bytes > 0 { stats.output_bytes as f64 * 100.0 / stats.input_bytes as f64 } else { 100.0 };
                    self.status = format!(
                        "Created “{}”, {} ({pct:.0}% of the original).",
                        file_name(&output),
                        util::human(stats.output_bytes)
                    );
                    self.status_reveal = Some(output.clone());
                    let warnings = progress.warnings();
                    if !warnings.is_empty() {
                        self.report = Some(Report {
                            title: "Some items couldn’t be added.".into(),
                            lines: vec![format!("“{}” was created without them.", file_name(&output))],
                            errors: warnings,
                            reveal: Some(output),
                        });
                    }
                }
                Err(Error::Cancelled) => self.status = "Stopped.".into(),
                Err(e) => self.error = Some(format!("“{}” couldn’t be created.\n{e}", file_name(&output))),
            },
            Outcome::Bench(r) => match r {
                Ok(results) => self.bench = Some(results),
                Err(e) => self.error = Some(format!("The benchmark couldn’t run.\n{e}")),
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
        let n = report.files;
        let lines = vec![format!("{n} {}, {}.", if n == 1 { "item" } else { "items" }, util::human(report.bytes))];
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

    /// The unified title bar and toolbar. The top band sits under the transparent
    /// native title bar (AppKit draws the title and traffic lights there and handles
    /// dragging); the row below holds navigation, actions and search.
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.add_space(style::TITLEBAR);
        let (rect, bg) = ui.allocate_exact_size(vec2(ui.available_width(), style::TOOLBAR), Sense::click_and_drag());
        // Empty toolbar space moves the window and zooms on double-click, like a title bar.
        if bg.drag_started() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        if bg.double_clicked() {
            let max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
        }
        let has = self.archive.is_some() && !self.busy();
        let idle = !self.busy();
        let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
        let ui = &mut ui;
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.add_space(10.0);
        if self.archive.is_some() {
            self.path_control(ui);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.add_space(10.0);
            if self.archive.is_some() {
                self.search_field(ui);
                ui.add_space(10.0);
            }
            let icons = &mut self.icons;
            let info = widgets::tool_button(ui, icons, "info.circle", None, "Get Info", self.archive.is_some())
                .on_hover_text("Get Info (⌘I)");
            let test = widgets::tool_button(ui, icons, "checkmark.seal", None, "Test Archive", has).on_hover_text("Test Archive (⌘T)");
            ui.add_space(8.0);
            let what = if self.selected.is_empty() { "the archive" } else { "the selected items" };
            let to = widgets::tool_button(ui, icons, "folder.badge.plus", Some("Extract To…"), "Extract To…", has)
                .on_hover_text(format!("Extract {what} to a folder you choose (⌘E)"));
            let here = widgets::tool_button(ui, icons, "arrow.down.circle", Some("Extract"), "Extract", has)
                .on_hover_text(format!("Extract {what} next to the archive (⇧⌘E)"));
            ui.add_space(8.0);
            let compress =
                widgets::tool_button(ui, icons, "archivebox", None, "Compress Files", idle).on_hover_text("Compress Files (⌘N)");
            let open = widgets::tool_button(ui, icons, "folder", None, "Open Archive", idle).on_hover_text("Open Archive (⌘O)");
            if open.clicked() {
                self.pick_and_open(&ctx);
            }
            if compress.clicked() {
                self.pick_and_compress();
            }
            if here.clicked() {
                self.extract_here(&ctx);
            }
            if to.clicked() {
                self.extract_with_dialog(&ctx);
            }
            if test.clicked() {
                self.start_test(&ctx, None);
            }
            if info.clicked() {
                self.show_info = true;
            }
        });
    }

    /// Back button and the path inside the archive (click a component to go there).
    fn path_control(&mut self, ui: &mut egui::Ui) {
        let p = style::current(ui.ctx());
        let can_go_back = self.cwd != ROOT && !self.busy();
        let Some(a) = self.archive.as_ref() else { return };
        let back = widgets::tool_button(ui, &mut self.icons, "chevron.left", None, "Back", can_go_back)
            .on_hover_text("Back (⌘[)");
        ui.add_space(6.0);
        let mut chain = Vec::new();
        let mut n = self.cwd;
        while n != ROOT {
            chain.push(n);
            n = a.tree.node(n).parent;
        }
        if chain.is_empty() {
            return; // at the top level the window title already names the archive
        }
        chain.push(ROOT);
        chain.reverse();
        // Long paths: archive › … › last two folders.
        let shown: Vec<Option<NodeId>> = if chain.len() > 4 {
            let mut v = vec![Some(ROOT), None];
            v.extend(chain[chain.len() - 2..].iter().map(|&c| Some(c)));
            v
        } else {
            chain.iter().map(|&c| Some(c)).collect()
        };
        let mut go = None;
        let mut back_clicked = back.clicked();
        for (i, item) in shown.iter().enumerate() {
            if i > 0 {
                if let Some(tex) = self.icons.symbol(ui.ctx(), "chevron.right", 9.0) {
                    let side = icons::symbol_box(9.0);
                    let (r, _) = ui.allocate_exact_size(vec2(side, side), Sense::hover());
                    widgets::paint_symbol(ui, tex, r, side, p.tertiary);
                }
            }
            let Some(id) = *item else {
                ui.label(RichText::new("…").color(p.secondary));
                continue;
            };
            let last = i == shown.len() - 1;
            let name = if id == ROOT { file_name(&a.path) } else { a.tree.node(id).name.clone() };
            if id == ROOT {
                let ft = icons::file_type(&name, false);
                if let Some(tex) = self.icons.file(ui.ctx(), &ft, 16.0) {
                    ui.add(egui::Image::new((tex, Vec2::splat(16.0))));
                }
            }
            let text = if last {
                RichText::new(name).font(style::bold_font(13.0)).color(p.text)
            } else {
                RichText::new(name).color(p.secondary)
            };
            let r = ui.add(egui::Label::new(text).sense(Sense::click()).truncate());
            if !last && r.clicked() {
                go = Some(id);
            }
        }
        if std::mem::take(&mut back_clicked) {
            self.go_up();
        } else if let Some(g) = go {
            self.cwd = g;
            self.selected.clear();
            self.anchor = None;
        }
    }

    fn search_field(&mut self, ui: &mut egui::Ui) {
        let p = style::current(ui.ctx());
        let fill = if p.dark { Color32::from_white_alpha(18) } else { Color32::from_black_alpha(12) };
        let edit = egui::TextEdit::singleline(&mut self.filter)
            .hint_text(RichText::new("Search").color(p.tertiary))
            .desired_width(180.0)
            .frame(
                egui::Frame::new()
                    .fill(fill)
                    .corner_radius(CornerRadius::same(7))
                    .inner_margin(egui::Margin { left: 26, right: 22, top: 4, bottom: 4 }),
            );
        let resp = ui.add(edit);
        if resp.has_focus() {
            ui.painter().rect_stroke(
                resp.rect.expand(1.5),
                CornerRadius::same(8),
                Stroke::new(3.0, p.accent.gamma_multiply(0.5)),
                egui::StrokeKind::Outside,
            );
        }
        if let Some(tex) = self.icons.symbol(ui.ctx(), "magnifyingglass", 12.0) {
            let side = icons::symbol_box(12.0);
            let r = egui::Rect::from_center_size(resp.rect.left_center() + vec2(14.0, 0.0), Vec2::splat(side));
            widgets::paint_symbol(ui, tex, r, side, p.secondary);
        }
        if !self.filter.is_empty() {
            let side = icons::symbol_box(12.0);
            let r = egui::Rect::from_center_size(resp.rect.right_center() - vec2(12.0, 0.0), Vec2::splat(side));
            let clear = ui.interact(r, egui::Id::unique("clear-search"), Sense::click());
            if let Some(tex) = self.icons.symbol(ui.ctx(), "xmark.circle.fill", 12.0) {
                widgets::paint_symbol(ui, tex, r, side, p.tertiary);
            }
            if clear.clicked() {
                self.filter.clear();
            }
        }
        if resp.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)) {
            self.filter.clear();
            resp.surrender_focus();
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let p = style::current(ui.ctx());
        let rect = ui.max_rect();
        ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0, p.separator));
        let small = |t: String| RichText::new(t).size(11.0).color(p.secondary);
        let summary = self.archive.as_ref().map(|a| {
            let n = self.visible_children().len();
            if self.selected.is_empty() {
                format!("{n} items")
            } else {
                let bytes: u64 = self.selected.iter().map(|&id| a.tree.node(id).size).sum();
                format!("{} of {n} selected, {}", self.selected.len(), util::human(bytes))
            }
        });
        let mut reveal = None;
        ui.horizontal_centered(|ui| {
            ui.add_space(10.0);
            ui.label(small(self.status.clone()));
            if let Some(path) = &self.status_reveal {
                if ui.add(egui::Label::new(RichText::new("Show in Finder").size(11.0).color(p.accent)).sense(Sense::click())).clicked()
                {
                    reveal = Some(path.clone());
                }
            }
            if let Some(s) = summary {
                let center = rect.center().x;
                let g = ui.painter().layout_no_wrap(s, egui::FontId::proportional(11.0), p.secondary);
                ui.painter().galley(egui::pos2(center - g.size().x / 2.0, rect.center().y - g.size().y / 2.0), g, p.secondary);
            }
        });
        if let Some(r) = reveal {
            macos::reveal(&r);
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
        let p = style::current(&ctx);
        let kids = self.visible_children();
        let filtering = !self.filter.is_empty();
        let sort = self.sort;
        let mut clicked: Option<(NodeId, Modifiers)> = None;
        let mut activated: Option<NodeId> = None;
        let mut menu_action: Option<(NodeId, RowAction)> = None;
        let mut sort_by: Option<SortKey> = None;
        let icons = &mut self.icons;
        let selected = &self.selected;
        let Some(a) = self.archive.as_ref() else { return };

        let header = |ui: &mut egui::Ui, icons: &mut Icons, label: &str, key: SortKey, right: bool, sort_by: &mut Option<SortKey>| {
            let active = sort.0 == key;
            let layout = if right { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) };
            ui.with_layout(layout, |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let text = RichText::new(label).size(12.0);
                let text = if active { text.font(style::bold_font(12.0)).color(p.text) } else { text.color(p.secondary) };
                let mut r = ui.add(egui::Label::new(text).sense(Sense::click()).selectable(false));
                if active {
                    let sym = if sort.1 { "chevron.up" } else { "chevron.down" };
                    r |= widgets::symbol_button(ui, icons, sym, 9.0, p.secondary, if sort.1 { "Ascending" } else { "Descending" });
                }
                if r.clicked() {
                    *sort_by = Some(key);
                }
            });
        };

        egui::Frame::new().inner_margin(egui::Margin { left: 8, right: 8, top: 4, bottom: 0 }).show(ui, |ui| {
            TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .sense(Sense::click())
                .cell_layout(Layout::left_to_right(Align::Center))
                .column(Column::remainder().at_least(200.0).clip(true))
                .column(Column::initial(170.0).at_least(90.0).clip(true))
                .column(Column::initial(80.0).at_least(56.0))
                .column(Column::initial(80.0).at_least(56.0))
                .column(Column::initial(110.0).at_least(60.0).clip(true))
                .header(24.0, |mut h| {
                    h.col(|ui| header(ui, icons, "Name", SortKey::Name, false, &mut sort_by));
                    h.col(|ui| header(ui, icons, "Date Modified", SortKey::Modified, false, &mut sort_by));
                    h.col(|ui| header(ui, icons, "Size", SortKey::Size, true, &mut sort_by));
                    h.col(|ui| header(ui, icons, "Packed", SortKey::Packed, true, &mut sort_by));
                    h.col(|ui| {
                        ui.label(RichText::new("Method").size(12.0).color(p.secondary));
                    });
                })
                .body(|body| {
                    body.rows(24.0, kids.len(), |mut row| {
                        let id = kids[row.index()];
                        let node = a.tree.node(id);
                        let entry = node.entry.map(|i| &a.entries[i]);
                        let is_sel = selected.contains(&id);
                        row.set_selected(is_sel);
                        let (fg, fg2) = if is_sel { (Color32::WHITE, Color32::WHITE) } else { (p.text, p.secondary) };
                        let cell = |t: String, c: Color32| egui::Label::new(RichText::new(t).color(c)).selectable(false).truncate();
                        row.col(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let ft = icons::file_type(&node.name, node.is_dir);
                            if let Some(tex) = icons.file(ui.ctx(), &ft, 16.0) {
                                ui.add(egui::Image::new((tex, Vec2::splat(16.0))));
                            }
                            ui.add(cell(node.name.clone(), fg));
                            if entry.is_some_and(|e| e.kind == mx_core::EntryKind::Symlink) {
                                widgets::symbol_button(ui, icons, "arrow.turn.up.right", 9.0, fg2, "Symbolic link").on_hover_text("Symbolic link");
                            }
                            if entry.is_some_and(|e| e.encrypted) {
                                widgets::symbol_button(ui, icons, "lock.fill", 9.0, fg2, "Encrypted").on_hover_text("Encrypted");
                            }
                            if filtering {
                                let parent = a.tree.path_of(node.parent);
                                if !parent.is_empty() {
                                    ui.add(cell(parent, if is_sel { fg } else { p.tertiary }));
                                }
                            }
                        });
                        row.col(|ui| {
                            ui.add(cell(util::finder_date(node.mtime), fg2));
                        });
                        row.col(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let t = if node.is_dir { "--".into() } else { util::human(node.size) };
                                ui.add(cell(t, fg2));
                            });
                        });
                        row.col(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let t = if !node.is_dir && node.packed > 0 { util::human(node.packed) } else { "--".into() };
                                ui.add(cell(t, fg2));
                            });
                        });
                        row.col(|ui| {
                            let m = if node.is_dir { String::new() } else { entry.and_then(|e| e.method.clone()).unwrap_or_default() };
                            ui.add(cell(m, fg2));
                        });
                        let resp = row.response();
                        if resp.double_clicked() {
                            activated = Some(id);
                        } else if resp.clicked() {
                            clicked = Some((id, ctx.input(|i| i.modifiers)));
                        } else if resp.secondary_clicked() && !selected.contains(&id) {
                            clicked = Some((id, Modifiers::NONE));
                        }
                        resp.context_menu(|ui| {
                            let item = |ui: &mut egui::Ui, text: &str| ui.add(egui::Button::new(text).frame(false)).clicked();
                            if item(ui, "Open") {
                                menu_action = Some((id, RowAction::Open));
                            }
                            ui.separator();
                            if item(ui, "Extract Here") {
                                menu_action = Some((id, RowAction::ExtractHere));
                            }
                            if item(ui, "Extract To…") {
                                menu_action = Some((id, RowAction::ExtractTo));
                            }
                            ui.separator();
                            if item(ui, "Copy Name") {
                                ui.ctx().copy_text(node.name.clone());
                            }
                            if item(ui, "Get Info") {
                                menu_action = Some((id, RowAction::Info));
                            }
                        });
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
        if let Some((id, action)) = menu_action {
            if !self.selected.contains(&id) {
                self.selected = [id].into();
                self.anchor = Some(id);
            }
            match action {
                RowAction::Open => activated = Some(id),
                RowAction::ExtractHere if !self.busy() => self.extract_here(&ctx),
                RowAction::ExtractTo if !self.busy() => self.extract_with_dialog(&ctx),
                RowAction::Info => self.show_info = true,
                _ => {}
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
        let p = style::current(&ctx);
        let mut open = false;
        let mut compress = false;
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() * 0.5 - 150.0).max(20.0));
            if let Some(tex) = self.icons.app(&ctx, 96.0) {
                ui.add(egui::Image::new((tex, Vec2::splat(96.0))));
            }
            ui.add_space(10.0);
            ui.label(RichText::new("Zipwell").font(style::bold_font(20.0)).color(p.text));
            ui.add_space(4.0);
            ui.label(
                RichText::new("Drop an archive here to open it, or drop files and folders to compress them.")
                    .color(p.secondary),
            );
            ui.add_space(18.0);
            let w = 150.0 * 2.0 + 12.0;
            ui.allocate_ui_with_layout(vec2(w, 24.0), Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                compress = widgets::push_button(ui, "Compress Files…", widgets::Role::Normal, true, 150.0).clicked();
                open = widgets::push_button(ui, "Open Archive…", widgets::Role::Default, true, 150.0).clicked();
            });
            ui.add_space(22.0);
            ui.label(
                RichText::new("7z · ZIP · RAR · TAR · GZ · XZ · ZSTD · BZIP2 · ISO · CAB · PKG · CPIO · DEB · RPM · LZH")
                    .size(11.0)
                    .color(p.tertiary),
            );
        });
        if open {
            self.pick_and_open(&ctx);
        }
        if compress {
            self.pick_and_compress();
        }
    }

    /// Get Info for the archive, as a sheet.
    fn info_sheet(&mut self, ctx: &egui::Context) {
        if !self.show_info {
            return;
        }
        let Some(a) = self.archive.as_ref() else {
            self.show_info = false;
            return;
        };
        let p = style::current(ctx);
        let icons = &mut self.icons;
        let mut done = false;
        widgets::sheet(ctx, "info", 380.0, |ui| {
            let i = &a.info;
            let root = a.tree.node(ROOT);
            let name = file_name(&a.path);
            ui.horizontal(|ui| {
                if let Some(tex) = icons.file(ctx, &icons::file_type(&name, false), 48.0) {
                    ui.add(egui::Image::new((tex, Vec2::splat(48.0))));
                }
                ui.vertical(|ui| {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(RichText::new(&name).font(style::bold_font(13.0)).color(p.text)).truncate());
                    ui.label(
                        RichText::new(format!("{} archive — {}", i.format_name, util::human(i.physical_size)))
                            .size(11.0)
                            .color(p.secondary),
                    );
                });
            });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            egui::Grid::new("info-grid").num_columns(2).spacing([10.0, 5.0]).min_col_width(96.0).show(ui, |ui| {
                let mut row = |k: &str, v: String| {
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        ui.label(RichText::new(format!("{k}:")).color(p.secondary));
                    });
                    ui.add(egui::Label::new(RichText::new(v).color(p.text)).wrap());
                    ui.end_row();
                };
                row("Where", util::tilde(&parent_dir(&a.path)));
                row("Contents", format!("{} items ({} files), {}", a.entries.len(), root.files, util::human(root.size)));
                if root.size > 0 && i.physical_size > 0 {
                    row(
                        "Compressed",
                        format!("to {:.1}% of the original size", i.physical_size as f64 * 100.0 / root.size as f64),
                    );
                }
                if !i.method.is_empty() {
                    row("Method", i.method.clone());
                }
                let blocks = if i.blocks == 1 { "1 block".to_string() } else { format!("{} blocks", i.blocks) };
                row("Solid", if i.solid { format!("Yes ({blocks})") } else { "No".into() });
                row(
                    "Encryption",
                    if i.encrypted_headers {
                        "Contents and file names".into()
                    } else if i.has_encrypted {
                        "Contents".into()
                    } else {
                        "None".into()
                    },
                );
                if let Some(c) = &i.comment {
                    row("Comment", c.clone());
                }
            });
            ui.add_space(10.0);
            done = widgets::dialog_buttons(ui, &[("Done", widgets::Role::Default, true)]).is_some()
                || ui.input(|i| i.key_pressed(Key::Escape));
        });
        if done {
            self.show_info = false;
        }
    }

    fn progress_sheet(&mut self, ctx: &egui::Context) {
        let Some(job) = self.job.as_ref() else { return };
        let p = style::current(ctx);
        let s = job.progress.snapshot();
        let title = job.title.clone();
        let progress = job.progress.clone();
        widgets::sheet(ctx, "progress", 420.0, |ui| {
            ui.label(RichText::new(title).font(style::bold_font(13.0)).color(p.text));
            ui.add_space(8.0);
            let indeterminate = s.total_bytes == 0 && s.total_files == 0;
            let mut bar = egui::ProgressBar::new(s.fraction())
                .desired_height(6.0)
                .corner_radius(CornerRadius::same(3))
                .fill(p.accent);
            if indeterminate {
                bar = bar.animate(true);
            }
            ui.add(bar);
            ui.add_space(6.0);
            let mut detail = util::human(s.done_bytes);
            if s.total_bytes > 0 {
                detail.push_str(&format!(" of {}", util::human(s.total_bytes)));
            }
            if s.paused {
                detail.push_str(" — Paused");
            } else if let Some(eta) = s.eta() {
                detail.push_str(&format!(" — {}", util::remaining(eta)));
            } else if s.elapsed.as_secs_f64() > 0.5 && s.speed() > 0.0 {
                detail.push_str(&format!(" — {}/s", util::human(s.speed() as u64)));
            }
            ui.label(RichText::new(detail).size(11.0).color(p.secondary));
            if !s.current.is_empty() {
                ui.add(egui::Label::new(RichText::new(&s.current).size(11.0).color(p.tertiary)).truncate());
            }
            if s.errors > 0 {
                let n = s.errors;
                ui.label(RichText::new(format!("{n} {} so far", if n == 1 { "problem" } else { "problems" })).size(11.0).color(p.danger));
            }
            ui.add_space(6.0);
            if s.cancelled {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new("Stopping…").color(p.secondary));
                });
                return;
            }
            let pause = if s.paused { "Resume" } else { "Pause" };
            match widgets::dialog_buttons(ui, &[(pause, widgets::Role::Normal, true), ("Stop", widgets::Role::Cancel, true)]) {
                Some(0) => progress.set_paused(!s.paused),
                Some(1) => progress.cancel(),
                _ => {}
            }
        });
    }

    fn overwrite_alert(&mut self, ctx: &egui::Context) {
        let Some((existing, _member)) = self.prompt.pending() else { return };
        let all_id = egui::Id::unique("overwrite-apply-all");
        let mut apply_all = ctx.data(|d| d.get_temp::<bool>(all_id).unwrap_or(false));
        let p = style::current(ctx);
        let title = format!("An item named “{}” already exists in this location.", file_name(&existing));
        let choice = widgets::alert(
            ctx,
            &mut self.icons,
            "overwrite",
            &title,
            |ui| {
                ui.label(RichText::new("Do you want to replace it with the one you’re extracting?").color(p.text));
                ui.add_space(8.0);
                ui.checkbox(&mut apply_all, "Apply to all");
            },
            &[
                ("Replace", widgets::Role::Default, true),
                ("Keep Both", widgets::Role::Normal, true),
                ("Skip", widgets::Role::Normal, true),
                ("Stop", widgets::Role::Cancel, true),
            ],
        );
        ctx.data_mut(|d| d.insert_temp(all_id, apply_all));
        let answer = match (choice, apply_all) {
            (Some(0), false) => OverwriteAnswer::Yes,
            (Some(0), true) => OverwriteAnswer::YesToAll,
            (Some(1), false) => OverwriteAnswer::Rename,
            (Some(1), true) => OverwriteAnswer::RenameAll,
            (Some(2), false) => OverwriteAnswer::No,
            (Some(2), true) => OverwriteAnswer::NoToAll,
            (Some(_), _) => OverwriteAnswer::Cancel,
            (None, _) => return,
        };
        ctx.data_mut(|d| d.remove::<bool>(all_id));
        self.prompt.answer(answer);
    }

    fn password_alert(&mut self, ctx: &egui::Context) {
        let Some(d) = self.password.as_mut() else { return };
        let p = style::current(ctx);
        let title = match &d.purpose {
            PasswordFor::Open(path) => format!("“{}” is password protected.", file_name(path)),
            _ => "The files in this archive are password protected.".to_string(),
        };
        let wrong = d.wrong;
        let focus = std::mem::take(&mut d.focus);
        let text = &mut d.text;
        let mut submitted = false;
        let choice = widgets::alert(
            ctx,
            &mut self.icons,
            "password",
            &title,
            |ui| {
                ui.label(RichText::new("Enter the password to open it.").color(p.text));
                if wrong {
                    ui.label(RichText::new("The password is incorrect. Try again.").color(p.danger));
                }
                ui.add_space(8.0);
                let r = ui.add(
                    egui::TextEdit::singleline(text)
                        .password(true)
                        .hint_text("Password")
                        .desired_width(f32::INFINITY),
                );
                if focus {
                    r.request_focus();
                }
                submitted = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            },
            &[("Cancel", widgets::Role::Cancel, true), ("OK", widgets::Role::Default, true)],
        );
        match (choice, submitted) {
            (Some(0), _) => self.password = None,
            (Some(1), _) | (None, true) => {
                let d = self.password.take().unwrap();
                let pw = Some(d.text);
                match d.purpose {
                    PasswordFor::Open(path) => self.open_archive(ctx, path, pw),
                    PasswordFor::Extract(req) => self.start_extract(ctx, req, pw),
                    PasswordFor::Test => self.start_test(ctx, pw),
                }
            }
            _ => {}
        }
    }

    fn create_sheet(&mut self, ctx: &egui::Context) {
        let Some(f) = self.create.as_mut() else { return };
        let p = style::current(ctx);
        let mut go = false;
        let mut cancel = false;
        widgets::sheet(ctx, "create", 480.0, |ui| {
            let n = f.inputs.len();
            let title = if n == 1 { format!("Compress “{}”", file_name(&f.inputs[0])) } else { format!("Compress {n} Items") };
            ui.label(RichText::new(title).font(style::bold_font(13.0)).color(p.text));
            if n > 1 {
                let names: Vec<String> = f.inputs.iter().map(|p| file_name(p)).collect();
                let summary = if n <= 3 { names.join(", ") } else { format!("{}, {} and {} more", names[0], names[1], n - 2) };
                ui.add(egui::Label::new(RichText::new(summary).size(11.0).color(p.secondary)).truncate());
            }
            ui.add_space(12.0);
            egui::Grid::new("create-grid").num_columns(2).spacing([10.0, 10.0]).min_col_width(90.0).show(ui, |ui| {
                widgets::form_label(ui, "Save As");
                ui.horizontal(|ui| {
                    let mut name = f.output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    if ui.add(egui::TextEdit::singleline(&mut name).desired_width(250.0)).changed() {
                        f.output = parent_dir(&f.output).join(name);
                    }
                    if widgets::push_button(ui, "Choose…", widgets::Role::Normal, true, 0.0).clicked() {
                        let mut dlg = rfd::FileDialog::new().set_title("Save Archive As");
                        dlg = dlg.set_directory(parent_dir(&f.output));
                        if let Some(name) = f.output.file_name() {
                            dlg = dlg.set_file_name(name.to_string_lossy());
                        }
                        if let Some(p) = dlg.save_file() {
                            f.output = p;
                        }
                    }
                });
                ui.end_row();

                widgets::form_label(ui, "Where");
                ui.add(
                    egui::Label::new(RichText::new(parent_dir(&f.output).display().to_string()).color(p.secondary))
                        .truncate(),
                );
                ui.end_row();

                widgets::form_label(ui, "Format");
                let before = f.format;
                egui::ComboBox::from_id_salt("fmt").selected_text(format_label(f.format)).width(250.0).show_ui(ui, |ui| {
                    for &fmt in mx_core::format::WRITABLE {
                        ui.selectable_value(&mut f.format, fmt, format_label(fmt));
                    }
                });
                if f.format != before {
                    f.output = retarget_output(&f.output, before, f.format);
                }
                ui.end_row();

                widgets::form_label(ui, "Compression");
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Faster").size(11.0).color(p.secondary));
                    ui.spacing_mut().slider_width = 170.0;
                    ui.add(egui::Slider::new(&mut f.level, 0..=9).show_value(false));
                    ui.label(RichText::new("Smaller").size(11.0).color(p.secondary));
                    ui.label(RichText::new(level_label(f.level)).size(11.0).color(p.tertiary));
                });
                ui.end_row();

                if f.supports_password() {
                    widgets::form_label(ui, "Password");
                    ui.add(egui::TextEdit::singleline(&mut f.password).password(true).hint_text("Optional").desired_width(250.0));
                    ui.end_row();
                    if !f.password.is_empty() {
                        widgets::form_label(ui, "Verify");
                        ui.add(egui::TextEdit::singleline(&mut f.confirm).password(true).desired_width(250.0));
                        ui.end_row();
                    }
                }

                ui.label("");
                ui.vertical(|ui| {
                    if f.format == Format::SevenZ {
                        ui.checkbox(&mut f.solid, "Solid archive")
                            .on_hover_text("Smaller, but extracting single files takes longer");
                        if !f.password.is_empty() {
                            ui.checkbox(&mut f.encrypt_names, "Encrypt file names");
                        }
                    }
                    ui.checkbox(&mut f.exclude_mac_junk, "Leave out .DS_Store and other Mac-only files");
                    if f.format == Format::Zip && !f.password.is_empty() {
                        ui.label(
                            RichText::new("ZIP encrypts contents with AES-256, but file names stay visible. Use 7z to hide them.")
                                .size(11.0)
                                .color(p.secondary),
                        );
                    }
                });
                ui.end_row();
            });
            let mut problem = None;
            let mut blocking = true;
            if f.single_stream() && (f.inputs.len() != 1 || !f.inputs[0].is_file()) {
                problem = Some(format!("{} compresses a single file. Choose a tar format for folders.", format_short(f.format)));
            } else if !f.password.is_empty() && f.password != f.confirm {
                problem = Some("The passwords don’t match.".to_string());
            } else if f.output.file_name().is_none() {
                problem = Some("Enter a name for the archive.".to_string());
            } else if f.output.exists() {
                problem = Some(format!("“{}” already exists and will be replaced.", file_name(&f.output)));
                blocking = false;
            }
            ui.add_space(8.0);
            if let Some(msg) = &problem {
                ui.label(RichText::new(msg).size(11.0).color(if blocking { p.danger } else { p.secondary }));
            }
            let ok = problem.is_none() || !blocking;
            match widgets::dialog_buttons(ui, &[("Cancel", widgets::Role::Cancel, true), ("Compress", widgets::Role::Default, ok)]) {
                Some(0) => cancel = true,
                Some(1) => go = true,
                _ => {}
            }
        });
        if cancel {
            self.create = None;
        } else if go {
            self.start_create(ctx);
        }
    }

    fn report_alert(&mut self, ctx: &egui::Context) {
        let Some(r) = self.report.as_ref() else { return };
        let p = style::current(ctx);
        let mut buttons = vec![("OK", widgets::Role::Default, true)];
        if r.reveal.is_some() {
            buttons.insert(0, ("Show in Finder", widgets::Role::Normal, true));
        }
        let choice = widgets::alert(
            ctx,
            &mut self.icons,
            "report",
            &r.title,
            |ui| {
                for l in &r.lines {
                    ui.label(RichText::new(l).color(p.text));
                }
                if !r.errors.is_empty() {
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                        for e in &r.errors {
                            ui.add(egui::Label::new(RichText::new(e).size(11.0).color(p.secondary)).wrap());
                        }
                    });
                }
            },
            &buttons,
        );
        let Some(i) = choice else { return };
        if buttons[i].0 == "Show in Finder" {
            if let Some(path) = &r.reveal {
                macos::reveal(path);
            }
        }
        self.report = None;
    }

    fn error_alert(&mut self, ctx: &egui::Context) {
        let Some(msg) = self.error.clone() else { return };
        let p = style::current(ctx);
        let (title, detail) = msg.split_once('\n').unwrap_or((&msg, ""));
        let choice = widgets::alert(
            ctx,
            &mut self.icons,
            "error",
            title,
            |ui| {
                if !detail.is_empty() {
                    ui.label(RichText::new(detail).color(p.text));
                }
            },
            &[("OK", widgets::Role::Default, true)],
        );
        if choice.is_some() {
            self.error = None;
        }
    }

    fn bench_sheet(&mut self, ctx: &egui::Context) {
        let Some(results) = self.bench.as_ref() else { return };
        let p = style::current(ctx);
        let mut done = false;
        widgets::sheet(ctx, "bench", 460.0, |ui| {
            ui.label(RichText::new("Compression Benchmark").font(style::bold_font(13.0)).color(p.text));
            ui.label(
                RichText::new(format!("128 MB of mixed data, {} threads", mx_core::fsutil::default_threads()))
                    .size(11.0)
                    .color(p.secondary),
            );
            ui.add_space(10.0);
            egui::Grid::new("bench").striped(true).num_columns(5).spacing([18.0, 5.0]).show(ui, |ui| {
                for h in ["Codec", "Level", "Compress", "Decompress", "Size"] {
                    ui.label(RichText::new(h).size(12.0).color(p.secondary));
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
            ui.add_space(10.0);
            done = widgets::dialog_buttons(ui, &[("Done", widgets::Role::Default, true)]).is_some();
        });
        if done {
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
                || ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::OpenBracket)))
                || ctx.input(|i| i.key_pressed(Key::Backspace) && !i.modifiers.any() && !ctx.egui_wants_keyboard_input());
            if up {
                self.go_up();
            }
            let enter = (ctx.input(|i| i.key_pressed(Key::Enter)) && !ctx.egui_wants_keyboard_input())
                || ctx.input_mut(|i| i.consume_shortcut(&shortcut(Key::ArrowDown)));
            if enter && self.selected.len() == 1 {
                let id = *self.selected.iter().next().unwrap();
                self.activate(ctx, id);
            }
            // Arrow keys move the selection.
            let (down, upk) =
                ctx.input(|i| (i.key_pressed(Key::ArrowDown) && !i.modifiers.command, i.key_pressed(Key::ArrowUp) && !i.modifiers.command));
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
        self.job.is_some()
            || self.password.is_some()
            || self.create.is_some()
            || self.report.is_some()
            || self.error.is_some()
            || self.access.is_some()
            || self.show_info
            || self.bench.is_some()
    }

    /// Put the window into a given state for a design-review screenshot.
    fn apply_scene(&mut self, scene: Scene) {
        let archive = self.archive.as_ref().map(|a| a.path.clone());
        let dir = archive.as_deref().map(parent_dir).unwrap_or_else(|| PathBuf::from("/Users/Shared"));
        match scene {
            Scene::Default => {}
            Scene::Selected => {
                self.selected = self.visible_children().into_iter().take(3).collect();
                self.anchor = self.selected.iter().next().copied();
            }
            Scene::Folder => {
                if let Some(dir) = self.visible_children().into_iter().find(|&c| self.archive.as_ref().is_some_and(|a| a.tree.node(c).is_dir)) {
                    self.cwd = dir;
                    if let Some(&second) = self.visible_children().get(1) {
                        self.selected = [second].into();
                        self.anchor = Some(second);
                    }
                }
            }
            Scene::Info => self.show_info = true,
            Scene::Error => {
                self.error = Some("“Holiday Photos.zip” couldn’t be opened.\nThe file isn’t an archive, or it’s damaged.".into())
            }
            Scene::Access => {
                self.access = Some(AccessRequest {
                    dir: dir.clone(),
                    write: true,
                    then: AfterAccess::Extract(ExtractRequest {
                        dest: Dest::SmartIn(dir),
                        indices: None,
                        strip_prefix: None,
                    }),
                })
            }
            Scene::Password => {
                self.password = Some(PasswordDialog {
                    purpose: PasswordFor::Open(archive.unwrap_or_else(|| PathBuf::from("Secret.7z"))),
                    text: "hunter2".into(),
                    wrong: std::env::var_os("MX_GUI_WRONG").is_some(),
                    focus: true,
                })
            }
            Scene::Overwrite => self.prompt.show_for_test(dir.join("README.md"), "project/README.md".into()),
            Scene::Report => {
                self.report = Some(Report {
                    title: "Extraction complete".into(),
                    lines: vec![dir.join("Holiday Photos").display().to_string(), "1,204 items · 3.2 GB · 4.1 s".into()],
                    errors: Vec::new(),
                    reveal: Some(dir),
                })
            }
        }
    }

    // ----- App Sandbox folder access ---------------------------------------

    fn request_access(&mut self, dir: PathBuf, write: bool, then: AfterAccess) {
        debug(&format!("needs access to {}", dir.display()));
        self.access = Some(AccessRequest { dir, write, then });
    }

    fn access_alert(&mut self, ctx: &egui::Context) {
        let Some(req) = self.access.as_ref() else { return };
        let p = style::current(ctx);
        let folder = file_name(&req.dir);
        let (title, why) = match (&req.then, req.write) {
            (AfterAccess::Open(..), _) => (
                format!("Allow Zipwell to read “{folder}”?"),
                "This archive has more parts in that folder.".to_string(),
            ),
            (_, true) => (format!("Allow Zipwell to save in “{folder}”?"), "Zipwell needs your permission to save files there.".to_string()),
            (_, false) => (format!("Allow Zipwell to read “{folder}”?"), "Zipwell needs your permission to read files there.".to_string()),
        };
        let choice = widgets::alert(
            ctx,
            &mut self.icons,
            "access",
            &title,
            |ui| {
                ui.label(RichText::new(why).color(p.text));
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Click Allow, then click Open in the window that appears. Zipwell remembers your choice.")
                        .color(p.secondary),
                );
            },
            &[("Cancel", widgets::Role::Cancel, true), ("Allow…", widgets::Role::Default, true)],
        );
        let Some(choice) = choice else { return };
        let req = self.access.take().unwrap();
        if choice == 0 {
            if let AfterAccess::Create(form) = req.then {
                self.create = Some(form); // back to the form to pick another place
            }
            return;
        }
        let picked = rfd::FileDialog::new()
            .set_title(format!("Grant Zipwell access to “{folder}”"))
            .set_directory(&req.dir)
            .set_can_create_directories(false)
            .pick_folder();
        let Some(picked) = picked else {
            if let AfterAccess::Create(form) = req.then {
                self.create = Some(form);
            }
            return;
        };
        macos::remember_folder(&picked);
        if !macos::can_access(&req.dir, req.write) {
            self.error = Some(format!(
                "Zipwell still can’t use “{folder}”.\nChoose that folder, or a folder that contains it."
            ));
            if let AfterAccess::Create(form) = req.then {
                self.create = Some(form);
            }
            return;
        }
        match req.then {
            AfterAccess::Open(path, pw) => self.open_archive(ctx, path, pw),
            AfterAccess::Extract(r) => self.start_extract(ctx, r, None),
            AfterAccess::Create(form) => {
                self.create = Some(form);
                self.start_create(ctx);
            }
        }
    }

    fn handle_menu(&mut self, ctx: &egui::Context) {
        use macos::MenuCommand as M;
        for cmd in macos::take_commands() {
            if cmd == M::Help {
                macos::open_web(HELP_URL);
                continue;
            }
            if self.modal_open() {
                continue;
            }
            let has = self.archive.is_some();
            match cmd {
                M::Open => self.pick_and_open(ctx),
                M::Compress => self.pick_and_compress(),
                M::Extract if has => self.extract_with_dialog(ctx),
                M::ExtractHere if has => self.extract_here(ctx),
                M::Test if has => self.start_test(ctx, None),
                M::Info if has => self.show_info = true,
                M::CloseArchive if has => self.close_archive(ctx),
                M::Benchmark => self.start_bench(ctx),
                _ => {}
            }
        }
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
        self.frame += 1;
        self.poll_job(ctx);
        self.handle_menu(ctx);
        self.handle_drops_and_keys(ctx);
        if let Some(mut shot) = self.shot.take() {
            if !shot.scene_applied && self.frame > 3 && self.job.is_none() {
                self.apply_scene(shot.scene);
                shot.scene_applied = true;
            }
            shot.tick(ctx, shot.scene_applied && self.job.is_none());
            self.shot = Some(shot);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let p = style::current(&ctx);
        egui::Panel::top("toolbar")
            .exact_size(style::TITLEBAR + style::TOOLBAR)
            .frame(egui::Frame::new().fill(p.window))
            .show_separator_line(true)
            .show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status")
            .exact_size(24.0)
            .frame(egui::Frame::new().fill(p.window))
            .show_separator_line(false)
            .show(ui, |ui| self.status_bar(ui));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.content)).show(ui, |ui| {
            if self.archive.is_some() {
                self.file_table(ui);
            } else {
                self.empty_state(ui);
            }
        });

        // Drop target highlight: an accent outline around the window content.
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let rect = ctx.content_rect().shrink(6.0);
            let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            painter.rect(
                rect,
                CornerRadius::same(10),
                p.accent.gamma_multiply(0.08),
                Stroke::new(3.0, p.accent),
                egui::StrokeKind::Inside,
            );
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                if self.archive.is_some() { "Drop to Open or Compress" } else { "Drop to Open or Compress" },
                style::bold_font(17.0),
                p.accent,
            );
        }

        self.info_sheet(&ctx);
        self.bench_sheet(&ctx);
        self.create_sheet(&ctx);
        self.password_alert(&ctx);
        self.report_alert(&ctx);
        self.error_alert(&ctx);
        self.access_alert(&ctx);
        self.progress_sheet(&ctx);
        self.overwrite_alert(&ctx);
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Opt-in diagnostics for scripted testing: `MX_GUI_DEBUG=1`.
fn debug(msg: &str) {
    if std::env::var_os("MX_GUI_DEBUG").is_some() {
        eprintln!("[Zipwell] {msg}");
    }
}

const HELP_URL: &str = "https://khant14.github.io/mac-extract/";

fn parent_dir(p: &Path) -> PathBuf {
    match p.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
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

/// Format name without the description, for messages.
fn format_short(f: Format) -> &'static str {
    format_label(f).split(" — ").next().unwrap_or("")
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
    let mine = format!("Zipwell-{}", std::process::id());
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(pid) = name.strip_prefix("Zipwell-") {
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
