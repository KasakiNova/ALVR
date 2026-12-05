use alvr_common::{
    ALVR_VERSION,
    i18n::{tr, tr_with},
};
use alvr_gui_common::theme;
use eframe::egui::{Frame, RichText, ScrollArea, Ui};

pub fn about_tab_ui(ui: &mut Ui) {
    ui.label(
        RichText::new(tr_with(
            || format!("ALVR streamer v{}", *ALVR_VERSION),
            || format!("ALVR 串流端 v{}", *ALVR_VERSION),
        ))
        .size(30.0),
    );
    ui.add_space(10.0);
    ui.hyperlink_to(
        tr("Visit us on GitHub", "访问 GitHub 仓库"),
        "https://github.com/alvr-org/ALVR",
    );
    ui.hyperlink_to(
        tr("Join us on Discord", "加入 Discord 社区"),
        "https://discord.gg/ALVR",
    );
    ui.hyperlink_to(
        tr("Latest release", "最新版本发布页"),
        "https://github.com/alvr-org/ALVR/releases/latest",
    );
    ui.hyperlink_to(
        tr(
            "Donate to ALVR on Open Collective",
            "在 Open Collective 上赞助 ALVR",
        ),
        "https://opencollective.com/alvr",
    );
    ui.add_space(10.0);
    ui.label(tr("License:", "许可证："));
    Frame::group(ui.style())
        .fill(theme::DARKER_BG)
        .inner_margin(theme::FRAME_PADDING)
        .show(ui, |ui| {
            ScrollArea::new([false, true])
                .id_salt("license_scroll")
                .show(ui, |ui| ui.label(include_str!("../../../../../LICENSE")))
        });
}
