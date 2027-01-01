//! Shared type, colors and controls for the desktop window.
use super::SourceKind;
use eframe::egui::{
    self, Color32, FontFamily, FontId, Rect, RichText, Stroke, TextStyle, Ui, vec2,
};

const BLUE: Color32 = rgb(0, 112, 194);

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

pub(super) fn configure(ctx: &egui::Context) {
    if ctx.options(|options| options.theme_preference == egui::ThemePreference::System) {
        ctx.set_theme(egui::Theme::Dark);
    }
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

    // A single high-resolution mask for all the Lucide icons. Keep a handle
    // in the context so the same atlas can be tinted for either theme.
    let png = eframe::icon_data::from_png_bytes(include_bytes!("assets/icons.png"))
        .expect("embedded icon atlas");
    let atlas = egui::ColorImage::from_rgba_unmultiplied(
        [png.width as usize, png.height as usize],
        &png.rgba,
    );
    let options = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
    let icons = ctx.load_texture("lucide", atlas, options);
    ctx.data_mut(|data| data.insert_temp(egui::Id::new("lucide"), icons));

    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        ctx.style_mut_of(theme, |style| {
            let (canvas, surface, inset, border, text, muted, accent) = match theme {
                egui::Theme::Light => (
                    rgb(250, 250, 250),
                    Color32::WHITE,
                    rgb(231, 233, 236),
                    rgb(210, 213, 218),
                    rgb(30, 32, 35),
                    rgb(87, 92, 100),
                    BLUE,
                ),
                egui::Theme::Dark => (
                    rgb(32, 32, 32),
                    rgb(39, 39, 40),
                    rgb(52, 52, 53),
                    rgb(62, 62, 64),
                    rgb(240, 240, 241),
                    rgb(177, 177, 181),
                    rgb(98, 184, 255),
                ),
            };
            for (kind, points, family) in [
                (TextStyle::Heading, 16.0, semibold()),
                (TextStyle::Button, 14.0, FontFamily::Proportional),
                (TextStyle::Body, 14.0, FontFamily::Proportional),
                (TextStyle::Small, 13.0, FontFamily::Proportional),
            ] {
                style.text_styles.insert(kind, FontId::new(points, family));
            }
            style.spacing.item_spacing = vec2(8.0, 5.0);
            style.spacing.icon_spacing = 6.0;
            style.spacing.interact_size.y = 26.0;
            style.spacing.button_padding = vec2(10.0, 4.0);
            style.spacing.scroll = egui::style::ScrollStyle {
                dormant_handle_opacity: 0.38,
                floating_width: 4.0,
                ..egui::style::ScrollStyle::floating()
            };
            style.interaction.tooltip_delay = 0.35;
            let visuals = &mut style.visuals;
            visuals.panel_fill = canvas;
            visuals.window_fill = surface;
            visuals.window_corner_radius = 7.into();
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
            visuals.menu_corner_radius = 6.into();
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
                widget.corner_radius = 5.into();
                widget.expansion = 0.0;
                widget.fg_stroke.color = text;
                widget.weak_bg_fill = inset;
                widget.bg_stroke = Stroke::NONE;
            }
            widgets.hovered.weak_bg_fill = inset.lerp_to_gamma(text, 0.08);
            widgets.active.weak_bg_fill = inset.lerp_to_gamma(text, 0.12);
            widgets.active.bg_stroke = Stroke::new(1.0_f32, accent);
            widgets.inactive.bg_fill = border;
            visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
        });
    }
}

pub(super) fn toolbar_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        rgb(18, 18, 19)
    } else {
        rgb(237, 238, 240)
    }
}

pub(super) fn bar_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        rgb(0, 138, 232)
    } else {
        BLUE
    }
}

pub(super) fn success_color(ui: &Ui) -> Color32 {
    if ui.visuals().dark_mode {
        rgb(91, 216, 166)
    } else {
        rgb(14, 121, 85)
    }
}

pub(super) fn primary_style(ui: &mut Ui) {
    let widgets = &mut ui.visuals_mut().widgets;
    for (widget, fill) in [
        (&mut widgets.inactive, BLUE),
        (&mut widgets.hovered, rgb(0, 121, 205)),
        (&mut widgets.active, rgb(0, 95, 166)),
    ] {
        widget.weak_bg_fill = fill;
        widget.fg_stroke.color = Color32::WHITE;
    }
}

/// Fixed-width captions line up the source and destination across transfer states.
pub(super) fn field_label(ui: &mut Ui, text: &str, width: f32) {
    let size = vec2(width, ui.spacing().interact_size.y);
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 5, ui.visuals().faint_bg_color);
    ui.place(rect, egui::Label::new(RichText::new(text).small().weak()));
}

// Indices into the eight-column atlas in assets/icons.svg.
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
    Send,
    Check,
    Shield,
    Close,
    Clock,
    Stop,
    OpenFolder,
    FolderIn,
    FolderOut,
    Trash,
    Video,
    Audio,
    Archive,
    Code,
    Upload,
    Cable,
    Unplug,
    Sun,
    Moon,
    Up,
    Down,
    Queue,
    Enqueue,
    Pause,
    Play,
    Right,
    Decline,
    // Rotations of the Next chevron in the atlas.
    ChevronDown,
    ChevronUp,
}

pub(super) fn icon(ui: &mut Ui, glyph: Icon, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    draw_icon(ui, glyph, rect, color);
}

pub(super) fn draw_icon(ui: &Ui, glyph: Icon, rect: Rect, color: Color32) {
    let atlas = ui
        .data(|data| data.get_temp::<egui::TextureHandle>(egui::Id::new("lucide")))
        .expect("icons configured");
    let (index, rotation) = match glyph {
        Icon::ChevronDown => (Icon::Next as usize, Some(std::f32::consts::FRAC_PI_2)),
        Icon::ChevronUp => (Icon::Next as usize, Some(-std::f32::consts::FRAC_PI_2)),
        _ => (glyph as usize, None),
    };
    let cell = vec2(1. / 8., 1. / 5.);
    let origin = egui::pos2((index % 8) as f32 * cell.x, (index / 8) as f32 * cell.y);
    let uv = Rect::from_min_size(origin, cell);
    if let Some(angle) = rotation {
        egui::Image::new((atlas.id(), rect.size()))
            .uv(uv)
            .tint(color)
            .rotate(angle, vec2(0.5, 0.5))
            .paint_at(ui, rect);
    } else {
        ui.painter().image(atlas.id(), rect, uv, color);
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
            Some("mp4" | "m4v" | "mkv" | "avi" | "mov" | "webm") => {
                (Icon::Video, ui.visuals().hyperlink_color)
            }
            Some("mp3" | "flac" | "m4a" | "wav" | "opus" | "ogg") => {
                (Icon::Audio, ui.visuals().hyperlink_color)
            }
            Some("zip" | "gz" | "rar" | "7z" | "tar" | "xz") => {
                (Icon::Archive, ui.visuals().weak_text_color())
            }
            Some("rs" | "json" | "py" | "go" | "c" | "js" | "html") => {
                (Icon::Code, success_color(ui))
            }
            // Older previews may only supply a name.
            _ if kind == SourceKind::Unspecified => (Icon::Package, ui.visuals().weak_text_color()),
            _ => (Icon::File, ui.visuals().weak_text_color()),
        }
    };
    icon(ui, glyph, 18., color);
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
    draw_icon(ui, glyph, response.rect.shrink(5.), color);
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
    let button = egui::Button::new((atom, label));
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
