use crate::dashboard::ServerRequest;
use alvr_common::i18n::tr;
use eframe::egui::Ui;

pub fn debug_tab_ui(ui: &mut Ui) -> Option<ServerRequest> {
    let mut request = None;

    ui.label(tr(
        "Recording from ALVR using the buttons below is not suitable for capturing gameplay.
For that, use other means of recording, for example through headset or desktop VR output.",
        "使用下方按钮通过 ALVR 录制的内容不适合用于录制游戏画面。
如需录制游戏视频，请使用其他方式，例如通过头显自带录屏或录制桌面 VR 输出画面。",
    ));

    ui.columns(4, |ui| {
        if ui[0].button(tr("Capture frame", "捕获单帧")).clicked() {
            request = Some(ServerRequest::CaptureFrame);
        }

        if ui[1].button(tr("Insert IDR", "插入 IDR 帧")).clicked() {
            request = Some(ServerRequest::InsertIdr);
        }

        if ui[2].button(tr("Start recording", "开始录制")).clicked() {
            request = Some(ServerRequest::StartRecording);
        }

        if ui[3].button(tr("Stop recording", "停止录制")).clicked() {
            request = Some(ServerRequest::StopRecording);
        }
    });

    request
}
