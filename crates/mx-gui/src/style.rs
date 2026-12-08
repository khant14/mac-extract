//! Mac look and feel: SF Pro, the system accent color, and AppKit's light and dark
//! palettes, applied to egui.

use std::sync::Arc;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontFamily, FontId, Margin, Shadow, Stroke, TextStyle, Theme, Visuals,
    epaint::text::{FontTweak, VariationCoords},
};

use crate::macos;

/// Semibold SF Pro, for titles and emphasis (egui has no bold of its own).
pub fn bold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn bold_font(size: f32) -> FontId {
    FontId::new(size, bold())
}

/// Height of the transparent native title bar drawn over our content.
pub const TITLEBAR: f32 = 28.0;
/// Height of the toolbar row below it.
pub const TOOLBAR: f32 = 38.0;

#[derive(Clone, Copy)]
pub struct Palette {
    pub dark: bool,
    /// windowBackgroundColor: toolbar, status bar, sheets.
    pub window: Color32,
    /// controlBackgroundColor: the file list.
    pub content: Color32,
    /// Alternating row color.
    pub stripe: Color32,
    pub separator: Color32,
    pub text: Color32,
    pub secondary: Color32,
    pub tertiary: Color32,
    pub accent: Color32,
    /// Push-button face and border.
    pub control: Color32,
    pub control_border: Color32,
    /// Hover background for borderless toolbar buttons.
    pub hover: Color32,
    pub pressed: Color32,
    pub danger: Color32,
}

pub fn palette(dark: bool) -> Palette {
    let [r, g, b] = macos::accent_color().unwrap_or([0, 122, 255]);
    let accent = Color32::from_rgb(r, g, b);
    if dark {
        Palette {
            dark,
            window: Color32::from_gray(44),
            content: Color32::from_gray(30),
            stripe: Color32::from_white_alpha(10),
            separator: Color32::from_white_alpha(26),
            text: Color32::from_white_alpha(217),
            secondary: Color32::from_white_alpha(140),
            tertiary: Color32::from_white_alpha(64),
            accent,
            control: Color32::from_gray(92),
            control_border: Color32::from_white_alpha(20),
            hover: Color32::from_white_alpha(20),
            pressed: Color32::from_white_alpha(36),
            danger: Color32::from_rgb(255, 105, 97),
        }
    } else {
        Palette {
            dark,
            window: Color32::from_gray(236),
            content: Color32::WHITE,
            stripe: Color32::from_rgb(244, 245, 245),
            separator: Color32::from_black_alpha(26),
            text: Color32::from_black_alpha(217),
            secondary: Color32::from_black_alpha(128),
            tertiary: Color32::from_black_alpha(66),
            accent,
            control: Color32::WHITE,
            control_border: Color32::from_black_alpha(38),
            hover: Color32::from_black_alpha(15),
            pressed: Color32::from_black_alpha(30),
            danger: Color32::from_rgb(215, 0, 21),
        }
    }
}

pub fn current(ctx: &egui::Context) -> Palette {
    palette(ctx.global_style().visuals.dark_mode)
}

/// Install fonts and the light and dark styles. egui switches between them as the
/// system appearance changes.
pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    for theme in [Theme::Light, Theme::Dark] {
        ctx.set_style_of(theme, style(palette(theme == Theme::Dark)));
    }
}

fn style(p: Palette) -> egui::Style {
    let mut s = egui::Style::default();
    s.text_styles = [
        (TextStyle::Small, FontId::proportional(11.0)),
        (TextStyle::Body, FontId::proportional(13.0)),
        (TextStyle::Button, FontId::proportional(13.0)),
        (TextStyle::Heading, bold_font(13.0)),
        (TextStyle::Monospace, FontId::monospace(12.0)),
    ]
    .into();

    let sp = &mut s.spacing;
    sp.item_spacing = egui::vec2(8.0, 6.0);
    sp.button_padding = egui::vec2(12.0, 3.0);
    sp.interact_size.y = 22.0;
    sp.menu_margin = Margin::same(6);
    sp.window_margin = Margin::same(16);
    sp.combo_width = 160.0;
    sp.text_edit_width = 220.0;
    sp.scroll.floating = true;

    let mut v = if p.dark { Visuals::dark() } else { Visuals::light() };
    v.panel_fill = p.window;
    v.window_fill = p.window;
    v.extreme_bg_color = p.content;
    v.faint_bg_color = p.stripe;
    v.window_corner_radius = CornerRadius::same(12);
    v.menu_corner_radius = CornerRadius::same(7);
    v.window_stroke = Stroke::new(1.0, p.separator);
    v.window_shadow = Shadow {
        offset: [0, 10],
        blur: 30,
        spread: 0,
        color: Color32::from_black_alpha(if p.dark { 110 } else { 55 }),
    };
    v.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(if p.dark { 100 } else { 40 }),
    };
    v.selection.bg_fill = p.accent;
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = p.accent;
    v.text_cursor.stroke = Stroke::new(1.5, p.accent);
    v.slider_trailing_fill = true;
    // Finder-style list: stripes, a line under the header, no grid lines; column
    // dividers appear only while hovering them.
    v.table.striped = true;
    v.table.stripe_fill = Some(p.stripe);
    v.table.header_fill = p.content;
    v.table.selected_row_fill = Some(p.accent);
    v.table.header_stroke = Stroke::new(1.0, p.separator);
    v.table.row_stroke = Stroke::NONE;
    v.table.column_stroke = Stroke::NONE;
    v.table.resize_stroke = Some(Stroke::NONE);
    v.handle_shape = egui::style::HandleShape::Circle;

    let radius = CornerRadius::same(6);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.window;
    w.noninteractive.weak_bg_fill = p.window;
    w.noninteractive.bg_stroke = Stroke::new(1.0, p.separator);
    w.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    w.noninteractive.corner_radius = radius;
    for (state, face) in [
        (&mut w.inactive, p.control),
        (&mut w.hovered, p.control),
        (&mut w.active, if p.dark { Color32::from_gray(110) } else { Color32::from_gray(222) }),
        (&mut w.open, p.control),
    ] {
        state.bg_fill = face;
        state.weak_bg_fill = face;
        state.bg_stroke = Stroke::new(1.0, p.control_border);
        state.fg_stroke = Stroke::new(1.0, p.text);
        state.corner_radius = radius;
        state.expansion = 0.0;
    }
    // Text fields and checkboxes use bg_fill as their face.
    w.inactive.bg_fill = p.content;
    w.hovered.bg_fill = p.content;
    w.hovered.bg_stroke = Stroke::new(1.0, p.tertiary);
    s.visuals = v;
    s
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let read = |p: &str| std::fs::read(p).ok();

    let mut proportional = Vec::new();
    let mut semibold = Vec::new();
    if let Some(sf) = read("/System/Library/Fonts/SFNS.ttf") {
        let sf = Arc::new(sf);
        fonts.font_data.insert("sf".into(), Arc::new(FontData::from_owned(sf.to_vec())));
        let tweak = FontTweak {
            coords: VariationCoords::new([(b"wght", 590.0)]),
            ..FontTweak::default()
        };
        fonts.font_data.insert("sf-semibold".into(), Arc::new(FontData::from_owned(sf.to_vec()).tweak(tweak)));
        proportional.push("sf".to_string());
        semibold.push("sf-semibold".to_string());
    }
    if let Some(mono) = read("/System/Library/Fonts/SFNSMono.ttf") {
        fonts.font_data.insert("sf-mono".into(), Arc::new(FontData::from_owned(mono)));
        fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "sf-mono".into());
    }
    // Scripts SF Pro doesn't cover (CJK, Thai, ...).
    let fallbacks = [
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    ];
    let mut fallback_names = Vec::new();
    for (i, path) in fallbacks.iter().enumerate() {
        if let Some(bytes) = read(path) {
            let name = format!("fallback-{i}");
            fonts.font_data.insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
            fallback_names.push(name);
        }
    }
    let defaults = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let prop: Vec<String> = proportional.iter().chain(&defaults).chain(&fallback_names).cloned().collect();
    let semibold: Vec<String> = semibold.iter().chain(&prop).cloned().collect();
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts.families.insert(bold(), semibold);
    fonts.families.entry(FontFamily::Monospace).or_default().extend(fallback_names);
    ctx.set_fonts(fonts);
}
