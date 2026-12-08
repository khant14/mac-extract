//! Mac-style controls drawn with egui: borderless toolbar buttons, push buttons
//! (the default one in the accent color), and alert / sheet containers.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Frame, Image, Key, Layout, Margin, Response, RichText, Sense, Stroke,
    TextureId, Ui, Vec2, vec2,
};

use crate::{
    icons::{Icons, symbol_box},
    style::{self, Palette},
};

/// Tint for toolbar symbols (a little lighter than body text, as in Finder).
fn icon_tint(p: &Palette, enabled: bool) -> Color32 {
    match (enabled, p.dark) {
        (false, _) => p.tertiary,
        (true, true) => Color32::from_white_alpha(190),
        (true, false) => Color32::from_black_alpha(165),
    }
}

/// Draw a template image (white symbol) tinted, centered in `rect`.
pub fn paint_symbol(ui: &Ui, tex: TextureId, rect: egui::Rect, side: f32, tint: Color32) {
    let r = egui::Rect::from_center_size(rect.center(), vec2(side, side));
    Image::new((tex, vec2(side, side))).tint(tint).paint_at(ui, r);
}

/// Borderless toolbar button: an SF Symbol, optionally with a label, and a rounded
/// highlight on hover and press.
/// `name` is what VoiceOver reads (the visible label, or the tooltip for icon-only buttons).
pub fn tool_button(
    ui: &mut Ui,
    icons: &mut Icons,
    symbol: &str,
    label: Option<&str>,
    name: &str,
    enabled: bool,
) -> Response {
    let p = style::current(ui.ctx());
    let point = 15.0;
    let side = symbol_box(point);
    let tint = icon_tint(&p, enabled);
    let text_color = if enabled { p.text } else { p.tertiary };
    let galley = label.map(|l| ui.painter().layout_no_wrap(l.to_string(), egui::FontId::proportional(13.0), text_color));
    let width = 6.0 + side + galley.as_ref().map_or(0.0, |g| g.size().x + 6.0) + 6.0;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width.max(30.0), 28.0), sense);
    if enabled && (resp.hovered() || resp.is_pointer_button_down_on()) {
        let fill = if resp.is_pointer_button_down_on() { p.pressed } else { p.hover };
        ui.painter().rect_filled(rect, CornerRadius::same(6), fill);
    }
    let icon_rect = egui::Rect::from_min_size(rect.min + vec2(6.0, (rect.height() - side) / 2.0), vec2(side, side));
    if let Some(tex) = icons.symbol(ui.ctx(), symbol, point) {
        paint_symbol(ui, tex, icon_rect, side, tint);
    }
    if let Some(g) = galley {
        let pos = egui::pos2(icon_rect.right() + 4.0, rect.center().y - g.size().y / 2.0);
        ui.painter().galley(pos, g, text_color);
    }
    accessible(ui, &resp, egui::Role::Button, name, enabled, 6);
    resp
}

/// A small borderless symbol button (sort arrows, the search field's clear button...).
pub fn symbol_button(ui: &mut Ui, icons: &mut Icons, symbol: &str, point: f32, tint: Color32, name: &str) -> Response {
    let side = symbol_box(point);
    let (rect, resp) = ui.allocate_exact_size(vec2(side, side), Sense::click());
    if let Some(tex) = icons.symbol(ui.ctx(), symbol, point) {
        paint_symbol(ui, tex, rect, side, tint);
    }
    accessible(ui, &resp, egui::Role::Button, name, true, 4);
    resp
}

/// Give a custom-painted control a name and role for VoiceOver, and draw the
/// keyboard focus ring when it has focus (Tab / full keyboard access).
fn accessible(ui: &Ui, resp: &Response, kind: egui::Role, name: &str, enabled: bool, radius: u8) {
    let name = name.to_string();
    resp.widget_info(|| egui::WidgetInfo::labeled(kind, enabled, name.clone()));
    if resp.has_focus() {
        let p = style::current(ui.ctx());
        ui.painter().rect_stroke(
            resp.rect.expand(1.0),
            CornerRadius::same(radius + 1),
            Stroke::new(3.0, p.accent.gamma_multiply(0.55)),
            egui::StrokeKind::Outside,
        );
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Accent-colored, triggered by Return.
    Default,
    /// Triggered by Escape.
    Cancel,
    Normal,
}

/// A macOS push button. `Role::Default` is filled with the accent color.
pub fn push_button(ui: &mut Ui, text: &str, role: Role, enabled: bool, min_width: f32) -> Response {
    let p = style::current(ui.ctx());
    let primary = role == Role::Default && enabled;
    let text_color = match (primary, enabled) {
        (true, _) => Color32::WHITE,
        (false, true) => p.text,
        (false, false) => p.tertiary,
    };
    let galley = ui.painter().layout_no_wrap(text.to_string(), egui::FontId::proportional(13.0), text_color);
    let width = (galley.size().x + 24.0).max(min_width);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 24.0), sense);
    let down = enabled && resp.is_pointer_button_down_on();
    let fill = if primary {
        if down { p.accent.gamma_multiply(0.85) } else { p.accent }
    } else if down {
        if p.dark { Color32::from_gray(110) } else { Color32::from_gray(222) }
    } else {
        p.control
    };
    let radius = CornerRadius::same(6);
    if !p.dark && !primary {
        // The faint drop shadow light-mode push buttons have.
        ui.painter().rect_filled(rect.translate(vec2(0.0, 0.5)), radius, Color32::from_black_alpha(18));
    }
    ui.painter().rect(
        rect,
        radius,
        fill,
        if primary { Stroke::NONE } else { Stroke::new(0.5, p.control_border) },
        egui::StrokeKind::Inside,
    );
    let pos = rect.center() - galley.size() / 2.0;
    ui.painter().galley(pos, galley, text_color);
    accessible(ui, &resp, egui::Role::Button, text, enabled, 6);
    resp
}

fn sheet_frame(p: &Palette) -> Frame {
    Frame::new()
        .fill(p.window)
        .stroke(Stroke::new(0.5, p.separator))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(20))
        .shadow(egui::Shadow {
            offset: [0, 12],
            blur: 36,
            spread: 0,
            color: Color32::from_black_alpha(if p.dark { 120 } else { 60 }),
        })
}

/// A sheet: a modal panel that hangs from the top of the window, below the
/// toolbar, like an AppKit sheet.
pub fn sheet<R>(ctx: &egui::Context, id: &str, width: f32, add: impl FnOnce(&mut Ui) -> R) -> R {
    let p = style::current(ctx);
    let area = egui::Modal::default_area(egui::Id::unique(id))
        .anchor(Align2::CENTER_TOP, vec2(0.0, style::TITLEBAR + style::TOOLBAR + 8.0));
    egui::Modal::new(egui::Id::unique(id))
        .area(area)
        .frame(sheet_frame(&p))
        .backdrop_color(Color32::from_black_alpha(if p.dark { 70 } else { 28 }))
        .show(ctx, |ui| {
            ui.set_width(width);
            add(ui)
        })
        .inner
}

/// Right-aligned dialog buttons in AppKit order (the default button rightmost).
/// Return and Escape trigger the Default and Cancel buttons.
pub fn dialog_buttons(ui: &mut Ui, buttons: &[(&str, Role, bool)]) -> Option<usize> {
    let mut clicked = None;
    ui.add_space(6.0);
    let width = ui.available_width();
    ui.allocate_ui_with_layout(vec2(width, 24.0), Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        for (i, (text, role, enabled)) in buttons.iter().enumerate().rev() {
            if push_button(ui, text, *role, *enabled, 80.0).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked.or_else(|| keyboard_choice(ui, buttons))
}

fn keyboard_choice(ui: &Ui, buttons: &[(&str, Role, bool)]) -> Option<usize> {
    let (enter, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Escape)));
    let find = |role| buttons.iter().position(|(_, r, en)| *r == role && *en);
    if enter { find(Role::Default) } else if esc { find(Role::Cancel) } else { None }
}

/// A macOS alert as a sheet: the app icon, a bold message, informative text and
/// buttons. Two buttons sit side by side (default on the right); more are stacked
/// with the default on top. Returns the index of the button chosen.
pub fn alert(
    ctx: &egui::Context,
    icons: &mut Icons,
    id: &str,
    title: &str,
    body: impl FnOnce(&mut Ui),
    buttons: &[(&str, Role, bool)],
) -> Option<usize> {
    let p = style::current(ctx);
    sheet(ctx, id, 260.0, |ui| {
        ui.vertical_centered(|ui| {
            if let Some(tex) = icons.app(ctx, 64.0) {
                ui.add(Image::new((tex, Vec2::splat(64.0))));
            }
            ui.add_space(6.0);
            ui.label(RichText::new(title).font(style::bold_font(13.0)).color(p.text));
            ui.add_space(2.0);
            ui.scope(|ui| {
                ui.style_mut().override_text_style = Some(egui::TextStyle::Small);
                ui.visuals_mut().override_text_color = Some(p.text);
                body(ui);
            });
        });
        ui.add_space(12.0);
        let mut clicked = None;
        let full = ui.available_width();
        if buttons.len() <= 2 {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let w = (full - 8.0 * (buttons.len() as f32 - 1.0)) / buttons.len() as f32;
                // Cancel first, default last (on the right).
                let mut order: Vec<usize> = (0..buttons.len()).collect();
                order.sort_by_key(|&i| buttons[i].1 == Role::Default);
                for i in order {
                    let (text, role, enabled) = buttons[i];
                    if push_button(ui, text, role, enabled, w).clicked() {
                        clicked = Some(i);
                    }
                }
            });
        } else {
            let mut order: Vec<usize> = (0..buttons.len()).collect();
            order.sort_by_key(|&i| buttons[i].1 != Role::Default);
            for i in order {
                let (text, role, enabled) = buttons[i];
                if push_button(ui, text, role, enabled, full).clicked() {
                    clicked = Some(i);
                }
                ui.add_space(2.0);
            }
        }
        clicked.or_else(|| keyboard_choice(ui, buttons))
    })
}

/// A label in a form, right-aligned with a colon as in AppKit forms.
pub fn form_label(ui: &mut Ui, text: &str) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.label(format!("{text}:"));
    });
}
