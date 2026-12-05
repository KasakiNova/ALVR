use crate::dashboard::ServerRequest;
use alvr_common::i18n::tr;
use eframe::{
    egui::{Button, Label, Layout, RichText, Ui},
    emath::Align,
};

pub enum SetupWizardRequest {
    ServerRequest(ServerRequest),
    Close { finished: bool },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Welcome = 0,
    ResetSettings = 1,
    HardwareRequirements = 2,
    SoftwareRequirements = 3,
    Firewall = 4,
    Recommendations = 5,
    Finished = 6,
}

fn index_to_page(index: usize) -> Page {
    match index {
        0 => Page::Welcome,
        1 => Page::ResetSettings,
        2 => Page::HardwareRequirements,
        3 => Page::SoftwareRequirements,
        4 => Page::Firewall,
        5 => Page::Recommendations,
        6 => Page::Finished,
        _ => panic!("Invalid page index"),
    }
}

fn page_content(
    ui: &mut Ui,
    subtitle: &str,
    paragraph: &str,
    interactible_content: impl FnMut(&mut Ui),
) {
    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
        ui.add_space(60.0);
        ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
            ui.add_space(60.0);
            ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                ui.add_space(15.0);
                ui.heading(RichText::new(subtitle).size(20.0));
                ui.add(Label::new(RichText::new(paragraph).size(14.0)).wrap());
                ui.add_space(30.0);
                ui.vertical_centered(interactible_content);
            });
        })
    });
}

pub struct SetupWizard {
    page: Page,
}

impl SetupWizard {
    pub fn new() -> Self {
        Self {
            page: Page::Welcome,
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) -> Option<SetupWizardRequest> {
        let mut request = None;

        ui.horizontal(|ui| {
            ui.add_space(60.0);
            ui.vertical(|ui| {
                ui.add_space(30.0);
                ui.heading(RichText::new(tr("Welcome to ALVR", "欢迎使用 ALVR")).size(30.0));
                ui.add_space(5.0);
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(15.0);
                if ui.button("❌").clicked() {
                    request = Some(SetupWizardRequest::Close { finished: false });
                }
            })
        });
        ui.separator();
        match &self.page {
            Page::Welcome => page_content(
                ui,
                tr(
                    "This setup wizard will help you setup ALVR.",
                    "本安装向导将帮助您完成 ALVR 的初始配置。",
                ),
                "",
                |_| (),
            ),
            Page::ResetSettings => page_content(
                ui,
                tr("Reset settings", "重置设置"),
                tr(
                    "It is recommended to reset your settings everytime you update ALVR.",
                    "建议每次更新 ALVR 后都重置您的设置。",
                ),
                |ui| {
                    if ui.button(tr("Reset settings", "重置设置")).clicked() {
                        request = Some(SetupWizardRequest::ServerRequest(
                            ServerRequest::UpdateSession(Box::default()),
                        ));
                    }
                },
            ),
            Page::HardwareRequirements => page_content(
                ui,
                tr("Hardware requirements", "硬件要求"),
                tr(
                    r"ALVR requires a dedicated and recent graphics card. Low-end Intel integrated graphics may fail to work.
Make sure you have at least one output audio device.",
                    r"ALVR 需要较新的独立显卡，低端 Intel 集成显卡可能无法正常工作。
请确保您至少有一个音频输出设备。",
                ),
                |_| (),
            ),
            Page::SoftwareRequirements => page_content(
                ui,
                tr("Software requirements", "软件要求"),
                if cfg!(windows) {
                    tr(
                        r"To stream the headset microphone on Windows you need to install Virtual Audio Cable, VB-Cable, Voicemeeter",
                        r"要在 Windows 上串流头显麦克风，您需要安装 Virtual Audio Cable、VB-Cable 或 Voicemeeter。",
                    )
                } else if cfg!(target_os = "linux") {
                    tr(
                        r"You need the PipeWire (0.3.49+ version) audio system to be able to stream audio and use microphone.",
                        r"您需要 PipeWire (0.3.49 或更高版本) 音频系统才能串流音频并使用麦克风。",
                    )
                } else {
                    tr(r"Unsupported OS", r"不支持的操作系统")
                },
                #[allow(unused_variables)]
                |ui| {
                    #[cfg(windows)]
                    if ui
                        .button(tr(
                            "Download Virtual Audio Cable (Lite)",
                            "下载 Virtual Audio Cable (精简版)",
                        ))
                        .clicked()
                    {
                        ui.ctx().open_url(eframe::egui::OpenUrl::same_tab(
                            "https://software.muzychenko.net/freeware/vac470lite.zip",
                        ));
                    }
                },
            ),
            Page::Firewall => page_content(
                ui,
                tr("Firewall", "防火墙"),
                tr(
                    r"To communicate with the headset, some firewall rules need to be set.
This requires administrator rights!",
                    r"为与头显正常通信，需要配置相应的防火墙规则。
此操作需要管理员权限！",
                ),
                |ui| {
                    if ui
                        .button(tr("Add firewall rules", "添加防火墙规则"))
                        .clicked()
                    {
                        request = Some(SetupWizardRequest::ServerRequest(
                            ServerRequest::AddFirewallRules,
                        ));
                    }
                },
            ),
            Page::Recommendations => page_content(
                ui,
                tr("Recommendations", "使用建议"),
                tr(
                    r"ALVR supports multiple types of PC hardware and headsets but not all might work correctly with default settings. Please try tweaking different settings like resolution, bitrate, encoder and others if your ALVR experience is not optimal.",
                    r"ALVR 支持多种 PC 硬件与头显，但默认设置未必适用于所有设备。如果串流体验不够理想，请尝试调整分辨率、码率、编解码器等相关设置。",
                ),
                |_| (),
            ),
            Page::Finished => page_content(
                ui,
                tr("Finished", "完成"),
                tr(
                    r#"You can always restart this setup wizard from the "Installation" tab on the left."#,
                    r#"您随时可以在左侧的“安装”标签页中重新运行此安装向导。"#,
                ),
                |_| (),
            ),
        };

        ui.with_layout(Layout::bottom_up(Align::RIGHT), |ui| {
            ui.add_space(30.0);
            ui.horizontal(|ui| {
                ui.add_space(15.0);
                if self.page == Page::Finished {
                    if ui.button(tr("Finish", "完成")).clicked() {
                        request = Some(SetupWizardRequest::Close { finished: true });
                    }
                } else if ui.button(tr("Next", "下一步")).clicked() {
                    self.page = index_to_page(self.page as usize + 1);
                }
                if ui
                    .add_visible(
                        self.page != Page::Welcome,
                        Button::new(tr("Back", "上一步")),
                    )
                    .clicked()
                {
                    self.page = index_to_page(self.page as usize - 1);
                }
            });
            ui.separator();
        });

        request
    }
}
