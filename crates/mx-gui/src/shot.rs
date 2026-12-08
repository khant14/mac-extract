//! Debug-only window screenshots for design reviews and scripted UI checks.
//!
//! `MX_GUI_SHOT=/path/out.bmp` renders the window once the app is idle, saves it
//! as a BMP and quits. `MX_GUI_SCENE` picks what to show first (see `Scene`), and
//! `MX_GUI_THEME=dark|light` forces the appearance.

use std::{
    path::PathBuf,
    sync::Arc,
};

use eframe::egui::{self, ColorImage};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scene {
    /// Whatever the launch arguments lead to (empty window, archive, compress form).
    Default,
    /// Select the first few rows.
    Selected,
    /// Open the first folder and select its second item.
    Folder,
    Info,
    Error,
    Access,
    Password,
    Overwrite,
    Report,
}

pub struct Shot {
    path: PathBuf,
    pub scene: Scene,
    idle_since: Option<std::time::Instant>,
    requested: bool,
    pub scene_applied: bool,
}

impl Shot {
    pub fn from_env() -> Option<Shot> {
        let path = PathBuf::from(std::env::var_os("MX_GUI_SHOT")?);
        let scene = match std::env::var("MX_GUI_SCENE").unwrap_or_default().as_str() {
            "selected" => Scene::Selected,
            "folder" => Scene::Folder,
            "info" => Scene::Info,
            "error" => Scene::Error,
            "access" => Scene::Access,
            "password" => Scene::Password,
            "overwrite" => Scene::Overwrite,
            "report" => Scene::Report,
            _ => Scene::Default,
        };
        Some(Shot {
            path,
            scene,
            idle_since: None,
            requested: false,
            scene_applied: false,
        })
    }

    pub fn apply_theme(ctx: &egui::Context) {
        match std::env::var("MX_GUI_THEME").as_deref() {
            Ok("dark") => ctx.set_theme(egui::Theme::Dark),
            Ok("light") => ctx.set_theme(egui::Theme::Light),
            _ => {}
        }
    }

    /// Call every frame. `idle` = nothing loading and the scene is set up.
    pub fn tick(&mut self, ctx: &egui::Context, idle: bool) {
        if self.requested {
            ctx.request_repaint(); // the screenshot is taken on the next painted frame
            return;
        }
        if !idle {
            self.idle_since = None;
        } else if self.idle_since.is_none() {
            self.idle_since = Some(std::time::Instant::now());
        }
        ctx.request_repaint();
        // Let layout, fonts, textures and fade-in animations settle.
        if self.idle_since.is_none_or(|t| t.elapsed() < std::time::Duration::from_millis(900)) {
            return;
        }
        self.requested = true;
        let path = self.path.clone();
        ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(
            move |img: Arc<ColorImage>| {
                if let Err(e) = write_bmp(&path, &img) {
                    eprintln!("screenshot: {e}");
                }
                std::process::exit(0);
            },
        )));
    }
}

fn write_bmp(path: &std::path::Path, img: &ColorImage) -> std::io::Result<()> {
    let [w, h] = img.resolution();
    let row = (w * 3 + 3) & !3;
    let size = 54 + row * h;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        let start = out.len();
        for x in 0..w {
            let c = img.pixels()[y * w + x];
            out.extend_from_slice(&[c.b(), c.g(), c.r()]);
        }
        out.resize(start + row, 0);
    }
    std::fs::write(path, out)
}
