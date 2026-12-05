use egui::{self, Color32, Context, CornerRadius, Stroke, TextStyle, ThemePreference, Visuals};
#[cfg(not(target_arch = "wasm32"))]
use egui::{FontData, FontDefinitions, FontFamily};
#[cfg(not(target_arch = "wasm32"))]
use std::{fs, path::PathBuf, sync::Arc};

pub const ACCENT: Color32 = Color32::from_rgb(0, 76, 176);
pub const BG: Color32 = Color32::from_rgb(30, 30, 30);
pub const LIGHTER_BG: Color32 = Color32::from_rgb(36, 36, 36);
pub const SECTION_BG: Color32 = Color32::from_rgb(36, 36, 36);
pub const DARKER_BG: Color32 = Color32::from_rgb(26, 26, 26);
pub const SEPARATOR_BG: Color32 = Color32::from_rgb(69, 69, 69);
pub const FG: Color32 = Color32::from_rgb(250, 250, 250);
pub const SCROLLBAR_DOT_DIAMETER: f32 = 20.0;
pub const SWITCH_DOT_DIAMETER: f32 = SCROLLBAR_DOT_DIAMETER;
pub const FRAME_PADDING: f32 = 10.0;
pub const CORNER_RADIUS: u8 = 10;
pub const FRAME_TEXT_SPACING: f32 = 5.0;

pub const OK_GREEN: Color32 = Color32::GREEN;
pub const KO_RED: Color32 = Color32::RED;

pub mod log_colors {
    use egui::epaint::Color32;

    pub const ERROR_LIGHT: Color32 = Color32::from_rgb(255, 50, 50);
    pub const WARNING_LIGHT: Color32 = Color32::from_rgb(205, 147, 9);
    pub const INFO_LIGHT: Color32 = Color32::from_rgb(134, 171, 241);
    pub const DEBUG_LIGHT: Color32 = Color32::LIGHT_GRAY;
    pub const EVENT_LIGHT: Color32 = Color32::GRAY;
}

// Graph colors
pub mod graph_colors {
    use egui::Color32;

    // Colors taken from https://colorhunt.co/palette/ff6b6bffd93d6bcb774d96ff
    pub const RENDER_EXTERNAL: Color32 = Color32::from_rgb(64, 64, 64);
    pub const RENDER_EXTERNAL_LABEL: Color32 = Color32::GRAY;
    pub const RENDER: Color32 = Color32::RED;
    pub const IDLE: Color32 = Color32::from_rgb(255, 217, 61);
    pub const TRANSCODE: Color32 = Color32::from_rgb(107, 203, 119);
    pub const NETWORK: Color32 = Color32::from_rgb(77, 150, 255);

    pub const SERVER_FPS: Color32 = Color32::LIGHT_BLUE;
    pub const CLIENT_FPS: Color32 = Color32::KHAKI;

    pub const INITIAL_CALCULATED_THROUGHPUT: Color32 = Color32::GRAY;
    pub const ENCODER_DECODER_LATENCY_LIMITER: Color32 = TRANSCODE;
    pub const NETWORK_LATENCY_LIMITER: Color32 = NETWORK;
    pub const MIN_MAX_LATENCY_THROUGHPUT: Color32 = Color32::RED;
    pub const REQUESTED_BITRATE: Color32 = Color32::GREEN;
    pub const RECORDED_THROUGHPUT: Color32 = Color32::KHAKI;
    pub const RECORDED_BITRATE: Color32 = super::FG;
}

#[cfg(not(target_arch = "wasm32"))]
fn cjk_font_candidates() -> Vec<(PathBuf, u32)> {
    #[cfg(target_os = "windows")]
    {
        let fonts_dir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("Fonts");
        [
            ("msyh.ttc", 0),
            ("msyh.ttf", 0),
            ("simhei.ttf", 0),
            ("simsun.ttc", 0),
            ("Deng.ttf", 0),
        ]
        .into_iter()
        .map(|(name, idx)| (fonts_dir.join(name), idx))
        .collect()
    }
    #[cfg(target_os = "linux")]
    {
        [
            ("/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf", 0),
            ("/usr/share/fonts/noto-cjk/NotoSansCJKsc-Regular.otf", 0),
            (
                "/usr/share/fonts/google-noto-cjk/NotoSansCJKsc-Regular.otf",
                0,
            ),
            (
                "/usr/share/fonts/adobe-source-han-sans/SourceHanSansCN-Regular.otf",
                0,
            ),
            (
                "/usr/share/fonts/opentype/adobe-source-han-sans/SourceHanSansCN-Regular.otf",
                0,
            ),
            ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2),
            ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
            (
                "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
                2,
            ),
            ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", 0),
            ("/usr/share/fonts/wenquanyi/wqy-zenhei/wqy-zenhei.ttc", 0),
            ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
            (
                "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
                0,
            ),
        ]
        .into_iter()
        .map(|(path, idx)| (PathBuf::from(path), idx))
        .collect()
    }
    #[cfg(target_os = "macos")]
    {
        [
            ("/System/Library/Fonts/PingFang.ttc", 0),
            ("/System/Library/Fonts/STHeiti Light.ttc", 0),
            ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
        ]
        .into_iter()
        .map(|(path, idx)| (PathBuf::from(path), idx))
        .collect()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn configure_cjk_fonts(ctx: &Context) {
    let Some((bytes, index)) = cjk_font_candidates()
        .into_iter()
        .find_map(|(path, idx)| fs::read(path).ok().map(|bytes| (bytes, idx)))
    else {
        return;
    };

    let mut font_data = FontData::from_owned(bytes);
    font_data.index = index;

    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert("cjk".to_owned(), Arc::new(font_data));

    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        if let Some(list) = fonts.families.get_mut(&family) {
            let insert_idx = usize::min(1, list.len());
            list.insert(insert_idx, "cjk".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

pub fn set_theme(ctx: &Context) {
    #[cfg(not(target_arch = "wasm32"))]
    configure_cjk_fonts(ctx);

    ctx.set_theme(ThemePreference::Dark);

    let mut style = (*ctx.global_style()).clone();
    style.spacing.slider_width = 200_f32; // slider width can only be set globally
    style.spacing.interact_size.x = 35.0;
    style.spacing.interact_size.y = 35.0;

    style.spacing.item_spacing = egui::vec2(15.0, 15.0);
    style.spacing.button_padding = egui::vec2(10.0, 10.0);
    style.spacing.window_margin = egui::Margin::from(FRAME_PADDING);

    style.text_styles.get_mut(&TextStyle::Body).unwrap().size = 14.0;
    style.interaction.tooltip_delay = 0.0;

    ctx.set_global_style(style);

    let mut visuals = Visuals::dark();

    let corner_radius = CornerRadius::same(CORNER_RADIUS);

    visuals.widgets.active.bg_fill = ACCENT;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, FG);
    visuals.widgets.active.corner_radius = corner_radius;

    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, FG);
    visuals.widgets.inactive.corner_radius = corner_radius;

    visuals.widgets.hovered.corner_radius = corner_radius;

    visuals.widgets.open.bg_fill = SEPARATOR_BG;
    visuals.widgets.open.corner_radius = corner_radius;

    visuals.selection.bg_fill = ACCENT;
    visuals.selection.stroke = Stroke::new(1.0, FG);

    visuals.faint_bg_color = DARKER_BG;

    visuals.widgets.noninteractive.bg_fill = BG;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, FG);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(0.5, SEPARATOR_BG);
    visuals.widgets.noninteractive.corner_radius =
        CornerRadius::same(CORNER_RADIUS + FRAME_PADDING as u8); // Frame corner radius

    ctx.set_visuals(visuals);
}
