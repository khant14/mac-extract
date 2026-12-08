//! Textures for SF Symbols, Finder file-type icons and the app icon, rendered by
//! AppKit at the screen's scale and cached.

use std::collections::HashMap;

use eframe::egui::{self, ColorImage, TextureHandle, TextureId, TextureOptions};

use crate::macos;

#[derive(Default)]
pub struct Icons {
    cache: HashMap<String, Option<TextureHandle>>,
}

impl Icons {
    fn get(
        &mut self,
        ctx: &egui::Context,
        key: String,
        make: impl FnOnce(f64) -> Option<macos::Bitmap>,
    ) -> Option<TextureId> {
        let scale = ctx.pixels_per_point() as f64;
        let key = format!("{key}@{scale}");
        self.cache
            .entry(key.clone())
            .or_insert_with(|| {
                let bmp = make(scale)?;
                let img = ColorImage::from_rgba_premultiplied([bmp.width, bmp.height], &bmp.rgba);
                Some(ctx.load_texture(key, img, TextureOptions::LINEAR))
            })
            .as_ref()
            .map(|t| t.id())
    }

    /// An SF Symbol as a white template; draw it with a tint. The texture is a
    /// square of `symbol_box(point)` points.
    pub fn symbol(&mut self, ctx: &egui::Context, name: &str, point: f32) -> Option<TextureId> {
        self.get(ctx, format!("sym:{name}:{point}"), |s| macos::symbol(name, point as f64, s))
    }

    /// Finder icon for a file type (extension or type identifier), `point` square.
    pub fn file(&mut self, ctx: &egui::Context, file_type: &str, point: f32) -> Option<TextureId> {
        self.get(ctx, format!("file:{file_type}:{point}"), |s| macos::file_icon(file_type, point as f64, s))
    }

    pub fn app(&mut self, ctx: &egui::Context, point: f32) -> Option<TextureId> {
        self.get(ctx, format!("app:{point}"), |s| macos::app_icon(point as f64, s))
    }
}

/// Side of the square texture `Icons::symbol` renders for a point size.
pub fn symbol_box(point: f32) -> f32 {
    (point * 1.4).ceil()
}

/// The type to ask Finder's icon for: "public.folder", or the file's extension.
pub fn file_type(name: &str, is_dir: bool) -> String {
    if is_dir {
        return "public.folder".into();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_lowercase(),
        _ => "public.data".into(),
    }
}
