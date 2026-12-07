//! Finder integration: documents opened with MacExtract (double click, Open With,
//! dropping on the Dock icon) arrive as `application:openURLs:` on the app delegate.
//! winit's delegate doesn't implement it, so the method is added at runtime.

use std::{
    path::PathBuf,
    sync::{Mutex, OnceLock},
};

use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
use objc2_foundation::{NSArray, NSURL};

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
pub fn reveal(path: &std::path::Path) {
    let _ = std::process::Command::new("/usr/bin/open").arg("-R").arg(path).spawn();
}

/// Open a file with its default application.
pub fn open_with_default_app(path: &std::path::Path) {
    let _ = std::process::Command::new("/usr/bin/open").arg(path).spawn();
}
