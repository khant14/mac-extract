//! Finder integration: documents opened with MacExtract (double click, Open With,
//! dropping on the Dock icon) arrive as `application:openURLs:` on the app delegate.
//! winit's delegate doesn't implement it, so the method is added at runtime.

use std::{
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use objc2::{
    AnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Imp, NSObject, Sel},
    sel,
};
use objc2_app_kit::{
    NSApplication, NSBitmapImageRep, NSColor, NSColorSpace, NSDeviceRGBColorSpace, NSEventModifierFlags,
    NSFontWeightRegular, NSGraphicsContext, NSImage, NSImageSymbolConfiguration, NSMenu, NSMenuItem, NSWorkspace,
};
use objc2_foundation::{
    NSArray, NSBundle, NSData, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLBookmarkCreationOptions,
    NSURLBookmarkResolutionOptions,
};

static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();

pub fn queue_paths(paths: impl IntoIterator<Item = PathBuf>) {
    if let Ok(mut p) = PENDING.lock() {
        p.extend(paths);
    }
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

pub fn take_paths() -> Vec<PathBuf> {
    PENDING.lock().map(|mut p| std::mem::take(&mut *p)).unwrap_or_default()
}

pub fn set_context(ctx: &eframe::egui::Context) {
    let _ = CTX.set(ctx.clone());
}

unsafe extern "C-unwind" fn open_urls(_this: *mut AnyObject, _cmd: Sel, _app: *mut AnyObject, urls: *mut AnyObject) {
    if urls.is_null() {
        return;
    }
    // SAFETY: AppKit passes an NSArray<NSURL *> for this selector.
    let urls: &NSArray<NSURL> = unsafe { &*(urls as *const NSArray<NSURL>) };
    let paths: Vec<PathBuf> = urls
        .iter()
        .filter_map(|u| u.path().map(|p| PathBuf::from(p.to_string())))
        .collect();
    queue_paths(paths);
}

/// Call after the winit event loop exists (it registers the delegate class) and
/// before it runs (launch-time documents are delivered while it starts).
pub fn install_open_handler() {
    let Some(class) = AnyClass::get(c"WinitApplicationDelegate") else { return };
    let sel = Sel::register(c"application:openURLs:");
    if class.instance_method(sel).is_some() {
        return;
    }
    unsafe {
        let imp: Imp = std::mem::transmute(
            open_urls as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject, *mut AnyObject),
        );
        objc2::ffi::class_addMethod(class as *const AnyClass as *mut AnyClass, sel, imp, c"v@:@@".as_ptr());
    }
}

/// Show a file or folder in Finder.
pub fn reveal(path: &Path) {
    let url = file_url(path, path.is_dir());
    let urls = NSArray::from_retained_slice(&[url]);
    NSWorkspace::sharedWorkspace().activateFileViewerSelectingURLs(&urls);
}

/// Open a file with its default application.
pub fn open_with_default_app(path: &Path) {
    NSWorkspace::sharedWorkspace().openURL(&file_url(path, false));
}

/// Open a web page in the default browser.
pub fn open_web(url: &str) {
    if let Some(u) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&u);
    }
}

fn file_url(path: &Path, is_dir: bool) -> Retained<NSURL> {
    NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path.to_string_lossy()), is_dir)
}

// ---------------------------------------------------------------------------
// App Sandbox: folder access
// ---------------------------------------------------------------------------
//
// A sandboxed app can only touch files the user handed it (open panel, drag and
// drop, Finder "Open With"). Opening `x.zip` grants that file, not its folder, so
// "Extract Here" and multi-part archives need the user to grant the folder once.
// Grants are kept as security-scoped bookmarks and restored at launch.

/// True when running inside the App Sandbox (Mac App Store build).
pub fn sandboxed() -> bool {
    std::env::var_os("APP_SANDBOX_CONTAINER_ID").is_some()
}

fn bookmarks_file() -> Option<PathBuf> {
    // Inside the sandbox HOME is the app's container.
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/MacExtract/granted-folders.bin"))
}

fn load_bookmarks() -> Vec<Vec<u8>> {
    let Some(data) = bookmarks_file().and_then(|f| std::fs::read(f).ok()) else { return Vec::new() };
    let mut out = Vec::new();
    let mut rest = &data[..];
    while rest.len() >= 4 {
        let n = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        if rest.len() < 4 + n {
            break;
        }
        out.push(rest[4..4 + n].to_vec());
        rest = &rest[4 + n..];
    }
    out
}

fn save_bookmarks(list: &[Vec<u8>]) {
    let Some(f) = bookmarks_file() else { return };
    if let Some(dir) = f.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut data = Vec::new();
    for b in list {
        data.extend_from_slice(&(b.len() as u32).to_le_bytes());
        data.extend_from_slice(b);
    }
    let _ = std::fs::write(f, data);
}

/// Resolve saved folder grants and start using them. Call once at launch.
pub fn restore_folder_access() {
    if !sandboxed() {
        return;
    }
    let mut kept = Vec::new();
    for b in load_bookmarks() {
        let data = NSData::with_bytes(&b);
        let mut stale = Bool::NO;
        let resolved = unsafe {
            NSURL::URLByResolvingBookmarkData_options_relativeToURL_bookmarkDataIsStale_error(
                &data,
                NSURLBookmarkResolutionOptions::WithSecurityScope,
                None,
                &mut stale,
            )
        };
        let Ok(url) = resolved else { continue };
        if unsafe { url.startAccessingSecurityScopedResource() } {
            // Refresh stale bookmarks (folder moved or renamed) while we have access.
            let fresh = if stale.as_bool() { bookmark(&url) } else { None };
            kept.push(fresh.unwrap_or(b));
        }
    }
    save_bookmarks(&kept);
}

fn bookmark(url: &NSURL) -> Option<Vec<u8>> {
    url.bookmarkDataWithOptions_includingResourceValuesForKeys_relativeToURL_error(
        NSURLBookmarkCreationOptions::WithSecurityScope,
        None,
        None,
    )
    .ok()
    .map(|d| d.to_vec())
}

/// Remember a folder the user just picked in an open panel, so access survives relaunch.
pub fn remember_folder(dir: &Path) {
    if !sandboxed() {
        return;
    }
    let url = file_url(dir, true);
    if let Some(b) = bookmark(&url) {
        unsafe { url.startAccessingSecurityScopedResource() };
        let mut list = load_bookmarks();
        list.push(b);
        save_bookmarks(&list);
    }
}

/// Whether the sandbox lets us read (list) or write into `dir`. Always true outside it.
pub fn can_access(dir: &Path, write: bool) -> bool {
    if !sandboxed() {
        return true;
    }
    if write {
        let probe = dir.join(format!(".mx-access-{}", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&probe) {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => true,
            Err(_) => false,
        }
    } else {
        std::fs::read_dir(dir).is_ok()
    }
}

// ---------------------------------------------------------------------------
// Menu bar
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuCommand {
    Open = 1,
    Compress,
    Extract,
    ExtractHere,
    Test,
    Info,
    CloseArchive,
    Benchmark,
    Help,
}

impl MenuCommand {
    const ALL: [MenuCommand; 9] = [
        MenuCommand::Open,
        MenuCommand::Compress,
        MenuCommand::Extract,
        MenuCommand::ExtractHere,
        MenuCommand::Test,
        MenuCommand::Info,
        MenuCommand::CloseArchive,
        MenuCommand::Benchmark,
        MenuCommand::Help,
    ];
}

static COMMANDS: Mutex<Vec<MenuCommand>> = Mutex::new(Vec::new());

pub fn take_commands() -> Vec<MenuCommand> {
    COMMANDS.lock().map(|mut c| std::mem::take(&mut *c)).unwrap_or_default()
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MXMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(menuCommand:))]
        fn menu_command(&self, sender: &NSMenuItem) {
            let tag = sender.tag();
            if let Some(c) = MenuCommand::ALL.into_iter().find(|c| *c as isize == tag) {
                if let Ok(mut q) = COMMANDS.lock() {
                    q.push(c);
                }
                if let Some(ctx) = CTX.get() {
                    ctx.request_repaint();
                }
            }
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

fn item(mtm: MainThreadMarker, title: &str, action: Option<Sel>, key: &str, mods: NSEventModifierFlags) -> Retained<NSMenuItem> {
    let it = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    };
    if !key.is_empty() {
        it.setKeyEquivalentModifierMask(mods);
    }
    it
}

fn submenu(mtm: MainThreadMarker, bar: &NSMenu, title: &str) -> Retained<NSMenu> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(title));
    let holder = item(mtm, title, None, "", NSEventModifierFlags::empty());
    holder.setSubmenu(Some(&menu));
    bar.addItem(&holder);
    menu
}

/// Replace winit's minimal menu with a standard Mac menu bar. Call on the main
/// thread after the app has finished launching (e.g. from `App::new`).
pub fn install_menu_bar() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let target = MenuTarget::new(mtm);
    let cmd = NSEventModifierFlags::Command;
    let none = NSEventModifierFlags::empty();
    let app = NSApplication::sharedApplication(mtm);
    let bar = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str(""));

    let custom = |menu: &NSMenu, title: &str, key: &str, mods: NSEventModifierFlags, c: MenuCommand| {
        let it = item(mtm, title, Some(sel!(menuCommand:)), key, mods);
        it.setTag(c as isize);
        unsafe { it.setTarget(Some(&target)) };
        menu.addItem(&it);
    };
    let std_item = |menu: &NSMenu, title: &str, action: Sel, key: &str, mods: NSEventModifierFlags| {
        menu.addItem(&item(mtm, title, Some(action), key, mods));
    };
    let sep = |menu: &NSMenu| menu.addItem(&NSMenuItem::separatorItem(mtm));

    // App menu.
    let m = submenu(mtm, &bar, "MacExtract");
    std_item(&m, "About MacExtract", sel!(orderFrontStandardAboutPanel:), "", none);
    sep(&m);
    custom(&m, "Run Benchmark", "", none, MenuCommand::Benchmark);
    sep(&m);
    let services = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Services"));
    let sv = item(mtm, "Services", None, "", none);
    sv.setSubmenu(Some(&services));
    m.addItem(&sv);
    app.setServicesMenu(Some(&services));
    sep(&m);
    std_item(&m, "Hide MacExtract", sel!(hide:), "h", cmd);
    std_item(&m, "Hide Others", sel!(hideOtherApplications:), "h", cmd | NSEventModifierFlags::Option);
    std_item(&m, "Show All", sel!(unhideAllApplications:), "", none);
    sep(&m);
    std_item(&m, "Quit MacExtract", sel!(terminate:), "q", cmd);

    // File.
    let m = submenu(mtm, &bar, "File");
    custom(&m, "Open Archive…", "o", cmd, MenuCommand::Open);
    custom(&m, "Compress Files…", "n", cmd, MenuCommand::Compress);
    sep(&m);
    custom(&m, "Extract To…", "e", cmd, MenuCommand::Extract);
    custom(&m, "Extract Here", "e", cmd | NSEventModifierFlags::Shift, MenuCommand::ExtractHere);
    custom(&m, "Test Archive", "t", cmd, MenuCommand::Test);
    custom(&m, "Archive Info", "i", cmd, MenuCommand::Info);
    sep(&m);
    custom(&m, "Close Archive", "w", cmd, MenuCommand::CloseArchive);

    // Edit: standard actions, sent down the responder chain (text fields handle
    // copy and paste themselves, so these stay out of the way).
    let m = submenu(mtm, &bar, "Edit");
    std_item(&m, "Cut", sel!(cut:), "x", cmd);
    std_item(&m, "Copy", sel!(copy:), "c", cmd);
    std_item(&m, "Paste", sel!(paste:), "v", cmd);
    std_item(&m, "Select All", sel!(selectAll:), "a", cmd);

    // Window.
    let m = submenu(mtm, &bar, "Window");
    std_item(&m, "Minimize", sel!(performMiniaturize:), "m", cmd);
    std_item(&m, "Zoom", sel!(performZoom:), "", none);
    app.setWindowsMenu(Some(&m));

    // Help.
    let m = submenu(mtm, &bar, "Help");
    custom(&m, "MacExtract Help", "?", cmd, MenuCommand::Help);
    app.setHelpMenu(Some(&m));

    app.setMainMenu(Some(&bar));
    // Menu items hold their target weakly; keep it for the life of the app.
    std::mem::forget(target);
}

// ---------------------------------------------------------------------------
// Images: SF Symbols, Finder file icons, the app icon, the accent color
// ---------------------------------------------------------------------------

/// Premultiplied RGBA pixels, top row first.
pub struct Bitmap {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Draw `image` into a `box_pt`-point square at `scale` pixels per point.
/// `fit` scales the image to fill the box; otherwise it keeps its natural size
/// (shrunk only if too big), as SF Symbols should be.
fn render(image: &NSImage, box_pt: f64, scale: f64, fit: bool) -> Option<Bitmap> {
    let px = (box_pt * scale).round().max(1.0) as isize;
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            px,
            px,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    }?;
    rep.setSize(NSSize::new(box_pt, box_pt));
    let gc = NSGraphicsContext::graphicsContextWithBitmapImageRep(&rep)?;
    let natural = image.size();
    let k = if fit {
        box_pt / natural.width.max(natural.height).max(1.0)
    } else {
        (box_pt / natural.width.max(natural.height).max(1.0)).min(1.0)
    };
    let (w, h) = (natural.width * k, natural.height * k);
    NSGraphicsContext::saveGraphicsState_class();
    NSGraphicsContext::setCurrentContext(Some(&gc));
    image.drawInRect(NSRect::new(NSPoint::new((box_pt - w) / 2.0, (box_pt - h) / 2.0), NSSize::new(w, h)));
    gc.flushGraphics();
    NSGraphicsContext::restoreGraphicsState_class();

    let data = rep.bitmapData();
    if data.is_null() {
        return None;
    }
    let stride = rep.bytesPerRow() as usize;
    let (width, height) = (px as usize, px as usize);
    let mut rgba = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = unsafe { std::slice::from_raw_parts(data.add(y * stride), width * 4) };
        rgba.extend_from_slice(row);
    }
    Some(Bitmap { width, height, rgba })
}

/// An SF Symbol as a white template (tint it when drawing). macOS 11+.
pub fn symbol(name: &str, point_size: f64, scale: f64) -> Option<Bitmap> {
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)?;
    let config = NSImageSymbolConfiguration::configurationWithPointSize_weight(point_size, unsafe { NSFontWeightRegular });
    let image = image.imageWithSymbolConfiguration(&config)?;
    let mut bmp = render(&image, (point_size * 1.4).ceil(), scale, false)?;
    for px in bmp.rgba.chunks_exact_mut(4) {
        let a = px[3];
        px[0] = a;
        px[1] = a;
        px[2] = a;
    }
    Some(bmp)
}

/// The Finder icon for a file type: an extension ("pdf"), or a type identifier
/// ("public.folder").
#[allow(deprecated)] // iconForFileType: is the simplest API that takes an extension.
pub fn file_icon(file_type: &str, point_size: f64, scale: f64) -> Option<Bitmap> {
    let image = NSWorkspace::sharedWorkspace().iconForFileType(&NSString::from_str(file_type));
    render(&image, point_size, scale, true)
}

/// This app's icon. Inside a bundle it's the bundle's Finder icon (AppKit's
/// applicationIconImage can be the generic one when not launched by Finder).
pub fn app_icon(point_size: f64, scale: f64) -> Option<Bitmap> {
    let bundle = NSBundle::mainBundle().bundlePath().to_string();
    let image = if bundle.ends_with(".app") {
        NSWorkspace::sharedWorkspace().iconForFile(&NSString::from_str(&bundle))
    } else {
        NSApplication::sharedApplication(MainThreadMarker::new()?).applicationIconImage()?
    };
    render(&image, point_size, scale, true)
}

/// The accent color the user picked in System Settings, as sRGB.
pub fn accent_color() -> Option<[u8; 3]> {
    let c = NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
    let to = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    Some([to(c.redComponent()), to(c.greenComponent()), to(c.blueComponent())])
}
