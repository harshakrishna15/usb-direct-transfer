//! Shared type, colors and controls for the desktop window.
use super::SourceKind;
use eframe::egui::{
    self, Color32, FontFamily, FontId, Rect, RichText, Stroke, StrokeKind, TextStyle, Ui, vec2,
};

pub(super) const BLUE: Color32 = rgb(49, 91, 226);

// eframe also sets the running app's Dock icon on macOS. Keep the smaller
// window icon on Linux so that it fits in one X11 property request.
pub(super) fn app_icon() -> egui::IconData {
    #[cfg(target_os = "macos")]
    let png = include_bytes!("assets/app-icon-1024.png");
    #[cfg(not(target_os = "macos"))]
    let png = include_bytes!("assets/app-icon-128.png");
    eframe::icon_data::from_png_bytes(png).expect("embedded application icon")
}

const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
    Color32::from_rgb(r, g, b)
}

fn semibold() -> FontFamily {
    FontFamily::Name("Inter Semibold".into())
}

pub(super) fn emphasis(text: impl Into<String>) -> RichText {
    RichText::new(text).family(semibold())
}

pub(super) fn configure(ctx: &egui::Context) -> egui::TextureHandle {
    let mut fonts = egui::FontDefinitions::default();
    for (name, bytes) in [
        (
            "Inter",
            include_bytes!("assets/Inter-Regular.otf").as_slice(),
        ),
        (
            "Inter Semibold",
            include_bytes!("assets/Inter-SemiBold.otf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), egui::FontData::from_static(bytes).into());
    }
    // Keep egui's fallback faces for characters outside Inter's coverage.
    let regular = fonts.families.get_mut(&FontFamily::Proportional).unwrap();
    regular.insert(0, "Inter".into());
    let mut strong = regular.clone();
    strong.insert(0, "Inter Semibold".into());
    fonts.families.insert(semibold(), strong);
    ctx.set_fonts(fonts);

    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            let (canvas, surface, inset, border, text, muted, accent) = match theme {
                egui::Theme::Light => (
                    Color32::WHITE,
                    Color32::WHITE,
                    rgb(235, 241, 255),
                    rgb(221, 226, 236),
                    rgb(25, 34, 52),
                    rgb(89, 102, 125),
                    BLUE,
                ),
                egui::Theme::Dark => (
                    rgb(24, 27, 35),
                    rgb(32, 36, 46),
                    rgb(43, 55, 80),
                    rgb(57, 64, 79),
                    rgb(243, 246, 254),
                    rgb(172, 185, 206),
                    rgb(146, 178, 255),
                ),
            };
            for (kind, points, family) in [
                (TextStyle::Heading, 20.0, semibold()),
                (TextStyle::Button, 14.0, semibold()),
                (TextStyle::Body, 14.0, FontFamily::Proportional),
                (TextStyle::Small, 13.0, FontFamily::Proportional),
            ] {
                style.text_styles.insert(kind, FontId::new(points, family));
            }
            style.spacing.item_spacing = vec2(8.0, 8.0);
            style.spacing.icon_spacing = 8.0;
            style.spacing.interact_size.y = 32.0;
            style.spacing.button_padding = vec2(12.0, 6.0);
            style.spacing.scroll = egui::style::ScrollStyle {
                dormant_handle_opacity: 0.38,
                floating_width: 4.0,
                ..egui::style::ScrollStyle::floating()
            };
            style.interaction.tooltip_delay = 0.35;
            let visuals = &mut style.visuals;
            visuals.panel_fill = canvas;
            visuals.window_fill = surface;
            visuals.window_corner_radius = 16.into();
            visuals.window_stroke = Stroke::new(1.0_f32, border);
            visuals.extreme_bg_color = canvas;
            visuals.faint_bg_color = inset;
            visuals.weak_text_color = Some(muted);
            visuals.error_fg_color = if visuals.dark_mode {
                rgb(255, 159, 158)
            } else {
                rgb(177, 45, 53)
            };
            visuals.hyperlink_color = accent;
            visuals.menu_corner_radius = 12.into();
            visuals.selection.bg_fill = BLUE;
            visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);
            let widgets = &mut visuals.widgets;
            widgets.noninteractive.fg_stroke.color = text;
            widgets.noninteractive.bg_stroke.color = border;
            for widget in [
                &mut widgets.inactive,
                &mut widgets.hovered,
                &mut widgets.active,
            ] {
                widget.corner_radius = 9.into();
                widget.expansion = 0.0;
                widget.fg_stroke.color = text;
                widget.weak_bg_fill = inset;
                widget.bg_stroke = Stroke::new(1.0_f32, accent);
            }
            widgets.inactive.bg_stroke = Stroke::new(
                1.0_f32,
                if visuals.dark_mode {
                    rgb(74, 84, 103)
                } else {
                    rgb(204, 212, 226)
                },
            );
            widgets.inactive.bg_fill = surface;
            widgets.inactive.weak_bg_fill = surface;
        });
    }

    // A single texture, including on high DPI displays. Source: assets/transfer.svg.
    let art = eframe::icon_data::from_png_bytes(include_bytes!("assets/transfer.png"))
        .expect("embedded transfer illustration");
    let image = egui::ColorImage::from_rgba_unmultiplied(
        [art.width as usize, art.height as usize],
        &art.rgba,
    );
    ctx.load_texture("transfer", image, egui::TextureOptions::LINEAR)
}

pub(super) fn success_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        rgb(91, 216, 166)
    } else {
        rgb(14, 121, 85)
    }
}

pub(super) fn primary_style(ui: &mut Ui) {
    let focus = ui.visuals().hyperlink_color;
    let widgets = &mut ui.visuals_mut().widgets;
    for (widget, fill) in [
        (&mut widgets.inactive, BLUE),
        (&mut widgets.hovered, rgb(36, 75, 210)),
        (&mut widgets.active, rgb(31, 62, 177)),
    ] {
        widget.weak_bg_fill = fill;
        widget.bg_stroke = Stroke::new(1.0_f32, focus);
        widget.fg_stroke.color = Color32::WHITE;
    }
}

pub(super) fn drop_outline(ui: &Ui, rect: Rect, dragging: bool) {
    let (fill, stroke) = if dragging {
        (ui.visuals().faint_bg_color, ui.visuals().hyperlink_color)
    } else if ui.visuals().dark_mode {
        (rgb(30, 35, 47), rgb(71, 86, 116))
    } else {
        (rgb(247, 249, 255), rgb(184, 201, 235))
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 16, fill);
    if dragging {
        painter.rect_stroke(rect, 16, Stroke::new(2.0_f32, stroke), StrokeKind::Inside);
    } else {
        let mut path = Vec::new();
        egui::epaint::tessellator::path::rounded_rectangle(
            &mut path,
            rect.shrink(0.8),
            16.0.into(),
        );
        path.push(path[0]);
        painter.extend(egui::Shape::dashed_line(
            &path,
            Stroke::new(1.4_f32, stroke),
            6.0,
            5.0,
        ));
    }
}

#[derive(Clone, Copy)]
pub(super) enum Icon {
    Settings,
    Back,
    Next,
    File,
    Photo,
    Folder,
    Package,
    Computer,
    Activity,
    Sliders,
    History,
    Tray,
    Plus,
    Right,
    Check,
    Close,
}

pub(super) fn icon(ui: &mut Ui, glyph: Icon, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    draw_icon(ui, glyph, rect, color);
}

pub(super) fn draw_icon(ui: &Ui, glyph: Icon, rect: Rect, color: Color32) {
    let center = rect.center();
    let scale = rect.width() / 20.0;
    let p = |x, y| center + vec2(x, y) * scale;
    let stroke = Stroke::new((1.65 * scale).max(1.3), color);
    let painter = ui.painter();
    let line = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| p(x, y)).collect(),
            stroke,
        ));
    };
    match glyph {
        Icon::Settings => {
            let mut rim = Vec::with_capacity(32);
            for i in 0..8 {
                for (offset, radius) in [(-0.36, 7.0), (-0.18, 8.9), (0.18, 8.9), (0.36, 7.0)] {
                    let angle = (i as f32 + offset) * std::f32::consts::FRAC_PI_4;
                    rim.push(p(angle.cos() * radius, angle.sin() * radius));
                }
            }
            painter.add(egui::Shape::closed_line(rim, stroke));
            painter.circle_stroke(center, 3.1 * scale, stroke);
        }
        Icon::Sliders => {
            for (x, y) in [(-3.0, -4.0), (3.0, 4.0)] {
                line(&[(-8.0, y), (x - 2.0, y)]);
                line(&[(x + 2.0, y), (8.0, y)]);
                painter.circle_stroke(p(x, y), 2.1 * scale, stroke);
            }
        }
        Icon::Activity => line(&[
            (-9., 0.),
            (-5., 0.),
            (-2., -7.),
            (2., 7.),
            (5., 0.),
            (9., 0.),
        ]),
        Icon::Back | Icon::Right => {
            let s = if matches!(glyph, Icon::Back) { -1. } else { 1. };
            line(&[(-7., 0.), (7., 0.)]);
            line(&[(s, -6.), (7. * s, 0.), (s, 6.)]);
        }
        Icon::Next => line(&[(-2.5, -5.), (2.5, 0.), (-2.5, 5.)]),
        Icon::Plus => {
            line(&[(-6., 0.), (6., 0.)]);
            line(&[(0., -6.), (0., 6.)]);
        }
        Icon::Close => {
            line(&[(-5., -5.), (5., 5.)]);
            line(&[(-5., 5.), (5., -5.)]);
        }
        Icon::Check => line(&[(-7., 0.), (-2., 5.), (7., -5.)]),
        Icon::File => {
            line(&[
                (-6.5, -8.),
                (1.5, -8.),
                (6.5, -3.),
                (6.5, 8.),
                (-6.5, 8.),
                (-6.5, -8.),
            ]);
            line(&[(1., -8.), (1., -2.5), (6., -2.5)]);
            line(&[(-3., 1.), (3., 1.)]);
            line(&[(-3., 4.), (1., 4.)]);
        }
        Icon::Photo => {
            painter.rect_stroke(rect.shrink(2. * scale), 2, stroke, StrokeKind::Middle);
            painter.circle_filled(p(-3.5, -3.5), 1.6 * scale, color);
            line(&[(-8., 5.), (-4., 1.), (-1., 4.), (4., -2.), (8., 2.)]);
        }
        Icon::Folder => {
            line(&[
                (-8., -6.),
                (-2., -6.),
                (0., -4.),
                (8., -4.),
                (8., 6.),
                (-8., 6.),
                (-8., -6.),
            ]);
            line(&[(-8., -1.), (8., -1.)]);
        }
        Icon::Package => {
            line(&[
                (0., -9.),
                (8., -5.),
                (8., 4.5),
                (0., 9.),
                (-8., 4.5),
                (-8., -5.),
                (0., -9.),
            ]);
            line(&[(-8., -5.), (0., -1.), (8., -5.)]);
            line(&[(0., -1.), (0., 9.)]);
            line(&[(-4., -7.), (4., -3.)]);
        }
        Icon::Computer => {
            painter.rect_stroke(
                Rect::from_min_max(p(-7., -6.), p(7., 4.)),
                2,
                stroke,
                StrokeKind::Middle,
            );
            line(&[(-9., 6.5), (9., 6.5)]);
        }
        Icon::History => {
            painter.circle_stroke(center, 7.6 * scale, stroke);
            line(&[(0., -4.5), (0., 0.), (3.5, 2.)]);
        }
        Icon::Tray => {
            line(&[(-8., 0.), (-8., 6.), (8., 6.), (8., 0.)]);
            line(&[(0., -8.), (0., 2.)]);
            line(&[(-4., -2.), (0., 2.), (4., -2.)]);
        }
    }
}

pub(super) fn file_icon(ui: &mut Ui, name: &str, kind: SourceKind) {
    let extension = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase());
    let dark = ui.visuals().dark_mode;
    let (glyph, color) = if kind == SourceKind::Folder {
        (Icon::Folder, ui.visuals().hyperlink_color)
    } else {
        match extension.as_deref() {
            Some("png" | "jpeg" | "jpg" | "heic" | "webp" | "gif" | "avif" | "svg") => (
                Icon::Photo,
                if dark {
                    rgb(193, 162, 255)
                } else {
                    rgb(121, 74, 202)
                },
            ),
            Some("pdf") => (
                Icon::File,
                if dark {
                    rgb(255, 153, 146)
                } else {
                    rgb(198, 68, 60)
                },
            ),
            // An incoming offer gives us names, not file types. Avoid showing
            // a document for an item that may be a whole folder.
            _ if kind == SourceKind::Unspecified => (Icon::Package, ui.visuals().weak_text_color()),
            _ => (Icon::File, ui.visuals().weak_text_color()),
        }
    };
    let (rect, _) = ui.allocate_exact_size(vec2(30., 30.), egui::Sense::hover());
    ui.painter().rect_filled(
        rect,
        7,
        color.linear_multiply(if dark { 0.17 } else { 0.1 }),
    );
    draw_icon(ui, glyph, rect.shrink(6.), color);
    ui.add_space(4.);
}

pub(super) fn icon_only(ui: &mut Ui, glyph: Icon, label: &str, size: f32) -> egui::Response {
    let response = ui.add(
        egui::Button::new(())
            .min_size(egui::Vec2::splat(size))
            .frame_when_inactive(false),
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let color = if response.hovered() || response.has_focus() {
        ui.visuals().hyperlink_color
    } else {
        ui.visuals().weak_text_color()
    };
    draw_icon(ui, glyph, response.rect.shrink(7.), color);
    response.on_hover_text(label)
}

pub(super) fn icon_button(
    ui: &mut Ui,
    glyph: Icon,
    label: &str,
    min_size: egui::Vec2,
    framed: bool,
) -> egui::Response {
    let id = ui.id().with(label);
    let atom = egui::Atom::custom(id, vec2(17., 17.));
    let button = if matches!(glyph, Icon::Right) {
        egui::Button::new((label, atom))
    } else {
        egui::Button::new((atom, label))
    };
    let button = button
        .frame_when_inactive(framed)
        .min_size(min_size)
        .atom_ui(ui);
    if let Some(rect) = button.rect(id) {
        draw_icon(
            ui,
            glyph,
            rect,
            ui.style().interact(&button.response).text_color(),
        );
    }
    button.response
}
