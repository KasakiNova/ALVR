use alvr_common::{LogEntry, LogSeverity, i18n::tr};
use alvr_gui_common::theme::{self, log_colors};
use alvr_session::Settings;
use eframe::{
    egui::{self, Frame, Label, Layout, Panel, RichText, TextWrapMode, Ui},
    emath::Align,
    epaint::Color32,
};
use rand::seq::IndexedRandom;
use std::time::Duration;

#[cfg(target_arch = "wasm32")]
use instant::Instant;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

const TIMEOUT: Duration = Duration::from_secs(5);
const NO_NOTIFICATIONS_MESSAGE: (&str, &str) = ("No new notifications", "暂无新通知");
const NOTIFICATION_TIPS: &[(&str, &str)] = &[
    // The following tips are ordered roughtly in the order settings appear
    (
        r#"If you started having crashes after changing some settings, reset ALVR by re-running "Run setup wizard" from the "Installation" tab and clicking "Reset settings"."#,
        r#"如果在更改设置后开始出现崩溃，请在“安装”标签页中重新点击“运行安装向导”，然后点击“重置设置”以重置 ALVR。"#,
    ),
    (
        r#"Some settings are hidden by default. Click the "Expand" button next to some settings to expand the submenus."#,
        r#"部分设置默认处于隐藏状态。点击设置旁的“展开”按钮即可展开子菜单。"#,
    ),
    (
        r#"It's highly advisable to keep audio settings as default in ALVR and modify the default audio device in the taskbar tray."#,
        r#"强烈建议在 ALVR 中保持音频设置为默认，并在系统任务栏托盘中修改默认音频设备。"#,
    ),
    (
        r#"Increasing "Video"->"Maximum buffering" may reduce stutters at the cost of more latency."#,
        r#"增大“视频”->“最大缓冲”可能会在略微增加延迟的前提下减少卡顿。"#,
    ),
    (
        r#"Sometimes switching between h264 and HEVC codecs is necessary on certain GPUs to fix crashing or fallback to software encoding."#,
        r#"在某些 GPU 上，在 H.264 与 HEVC 编解码器之间切换可以解决崩溃或回退到软件编码的问题。"#,
    ),
    (
        r#"If you're using an NVIDIA GPU, it's best to use high-bitrate H264; if you're using an AMD GPU, HEVC might look better."#,
        r#"如果您使用 NVIDIA GPU，建议使用高码率 H.264；如果您使用 AMD GPU，HEVC 的画质可能会更好。"#,
    ),
    (
        r#"If you experience "white snow" flickering, set "Presets"->"Resolution" to "Low" and disable "Video"->"Foveated encoding"."#,
        r#"如果遇到“雪花噪点”闪烁现象，请将“预设”->“分辨率”设为“低（宽度：3712）”，并关闭“视频”->“注视点编码”。"#,
    ),
    (
        r#"Increasing "Video"->"Color correction"->"Sharpness" may improve the perceived image quality."#,
        r#"提高“视频”->“色彩校正”->“锐化”可以提升主观画质清晰度。"#,
    ),
    (
        r#"If you have problems syncing external controllers or trackers to ALVR tracking space, add one element to "Headset"->"Extra OpenVR properties", then set a custom "Tracking system name string"."#,
        r#"如果在将外部手柄或追踪器同步到 ALVR 追踪空间时遇到问题，请在“头显”->“额外 OpenVR 属性”中添加一项，并设置自定义的“Tracking system name string”。"#,
    ),
    (
        r#"To change the visual appearance of controllers, set "Headset"->"Controllers"->"Emulation mode"."#,
        r#"如需更改手柄的显示外观，请调整“头显”->“手柄”->“模拟模式”。"#,
    ),
    (
        r#"ALVR supports custom button bindings! If you need help, please ask us on our Discord server."#,
        r#"ALVR 支持自定义按键绑定！如需帮助，欢迎前往我们的 Discord 社区询问。"#,
    ),
    (
        r#"ALVR supports hand tracking gestures ("Presets"->"Hand tracking interaction"->"ALVR bindings"). Check out wiki how to use them properly: https://github.com/alvr-org/ALVR/wiki/Hand-tracking-controller-bindings."#,
        r#"ALVR 支持手部追踪手势（“预设”->“手部追踪交互”->“ALVR 键位绑定”）。请查看 Wiki 了解正确用法：https://github.com/alvr-org/ALVR/wiki/Hand-tracking-controller-bindings。"#,
    ),
    (
        r#"If hand tracking gestures are annoying, you can disable them in "Headset"->"Controllers"->"Hand tracking interaction". Alternatively, you can enable "Hand tracking interaction"->"Only touch"."#,
        r#"如果手部追踪手势让您觉得干扰，可以在“头显”->“手柄”->“手势交互”中关闭它们，或者启用“手势交互”->“仅触发触摸”。"#,
    ),
    (
        r#"You can fine-tune the controllers' responsiveness with "Headset"->"Controllers"->"Prediction"."#,
        r#"您可以通过“头显”->“手柄”->“预测”微调手柄的响应速度。"#,
    ),
    (
        r#"If the visual controller/hand models do not match the physical controller's position, you can tweak the offset in "Headset"->"Controllers"->"Left controller position/rotation offset" (affects both controllers)."#,
        r#"如果虚拟手柄/手部模型与实际手柄位置不一致，可以在“头显”->“手柄”->“左手柄位置/旋转偏移”中调整偏移（同时作用于双手柄）。"#,
    ),
    (
        r#"When using external trackers or controllers, you should set both "Headset"->"Position/Rotation recentering mode" to "Disabled"."#,
        r#"使用外部追踪器或手柄时，应将“头显”->“位置/旋转重置中心模式”均设为“禁用”。"#,
    ),
    (
        r#"You can enable tilt mode. Set "Headset"->"Position recentering mode" to "Local" and "Headset"->"Rotation recentering mode" to "Tilted"."#,
        r#"您可以启用倾斜/躺姿模式：将“头显”->“位置重置中心模式”设为“本地 (Local)”，并将“头显”->“旋转重置中心模式”设为“倾斜模式 (Tilted)”。"#,
    ),
    (
        r#"If you often experience image glitching, you can trade that with stutter frames using "Connection"->"Avoid video glitching"."#,
        r#"如果画面经常出现花屏/伪影，可以开启“连接”->“避免视频画面异常”，以少量卡顿帧换取更稳定的画面。"#,
    ),
    (
        r#"You can run custom commands/programs at headset connection/disconnection using "Connection"->"Enable on connect/disconnect script"."#,
        r#"您可以通过“连接”->“启用连接时/断开时脚本”在头显连接或断开时自动运行自定义命令或程序。"#,
    ),
    (
        r#"In case you want to report a bug, to get a log file, enable "Extra"->"Logging"->"Log to disk". The log will be inside "session_log.txt"."#,
        r#"如需反馈 Bug 并获取日志文件，请启用“其他”->“日志”->“将日志写入磁盘”。日志将保存在“session_log.txt”中。"#,
    ),
    (
        r#"For hacking purposes, you can enable "Extra"->"Logging"->"Log tracking", "Log button presses" and "Log haptics". You can get the data using a websocket at ws://localhost:8082/api/events."#,
        r#"如需进行开发调试，可启用“其他”->“日志”->“记录追踪日志”、“记录按键日志”和“记录触觉反馈日志”，并通过 WebSocket 地址 ws://localhost:8082/api/events 获取数据。"#,
    ),
    (
        r#"In case you want to report a bug and share your log, you should enable "Extra"->"Logging"->"Prefer backtrace"."#,
        r#"如需反馈 Bug 并分享日志，建议启用“其他”->“日志”->“优先显示堆栈回溯”。"#,
    ),
    (
        r#"You can quickly cycle through tips like this one by toggling "Extra"->"Logging"->"Show notification tip"."#,
        r#"您可以通过切换“其他”->“日志”->“显示通知提示”来快速切换此类提示信息。"#,
    ),
    (
        r#"It's handy to enable "Extra"->"SteamVR Launcher"->"Open and close SteamVR automatically"."#,
        r#"启用“其他”->“SteamVR 启动器”->“自动打开和关闭 SteamVR”会让日常使用更加便捷。"#,
    ),
    (
        r#"If you want to share a video recording for reporting a bug, you can enable "Extra"->"Capture"->"Rolling video files" to limit the file size of the upload."#,
        r#"如需分享录制视频来反馈 Bug，可以启用“其他”->“捕获与录制”->“循环分段录像”以限制上传文件的大小。"#,
    ),
    // Miscellaneous
    (
        r#"If your headset does not appear in the device list, it might be in a different subnet. Try "Add device manually" with IP shown from inside device."#,
        r#"如果您的头显未出现在设备列表中，可能是它位于不同的子网。请尝试点击“手动添加设备”，并输入头显内显示的 IP 地址。"#,
    ),
];

pub struct NotificationBar {
    message: String,
    current_level: LogSeverity,
    receive_instant: Instant,
    min_notification_level: LogSeverity,
    tip_pair: Option<(&'static str, &'static str)>,
    expanded: bool,
}

impl NotificationBar {
    pub fn new() -> Self {
        Self {
            message: tr(NO_NOTIFICATIONS_MESSAGE.0, NO_NOTIFICATIONS_MESSAGE.1).into(),
            current_level: LogSeverity::Debug,
            receive_instant: Instant::now(),
            min_notification_level: LogSeverity::Debug,
            tip_pair: None,
            expanded: false,
        }
    }

    fn formatted_tip(&self) -> Option<String> {
        self.tip_pair
            .map(|(en, zh)| format!("{}{}", tr("Tip: ", "提示："), tr(en, zh)))
    }

    pub fn refresh_language(&mut self) {
        if self.current_level == LogSeverity::Debug {
            self.message = self
                .formatted_tip()
                .unwrap_or_else(|| tr(NO_NOTIFICATIONS_MESSAGE.0, NO_NOTIFICATIONS_MESSAGE.1).into());
        }
    }

    pub fn update_settings(&mut self, settings: &Settings) {
        self.min_notification_level = settings.extra.logging.notification_level;

        if settings.extra.logging.show_notification_tip {
            if self.tip_pair.is_none() {
                self.tip_pair = NOTIFICATION_TIPS.choose(&mut rand::rng()).copied();
            }
        } else {
            self.tip_pair = None;
        }
    }

    pub fn push_notification(&mut self, event: LogEntry, from_dashboard: bool) {
        let now = Instant::now();
        let min_severity = if from_dashboard {
            if cfg!(debug_assertions) {
                LogSeverity::Debug
            } else {
                LogSeverity::Info
            }
        } else {
            self.min_notification_level
        };

        if event.severity >= min_severity
            && (now > self.receive_instant + TIMEOUT || event.severity >= self.current_level)
        {
            self.message = event.content;
            self.current_level = event.severity;
            self.receive_instant = now;
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        let now = Instant::now();
        if now > self.receive_instant + TIMEOUT {
            self.message = self
                .formatted_tip()
                .unwrap_or_else(|| tr(NO_NOTIFICATIONS_MESSAGE.0, NO_NOTIFICATIONS_MESSAGE.1).into());
            self.current_level = LogSeverity::Debug;
        }

        let (fg, bg) = match self.current_level {
            LogSeverity::Error => (Color32::BLACK, log_colors::ERROR_LIGHT),
            LogSeverity::Warning => (Color32::BLACK, log_colors::WARNING_LIGHT),
            LogSeverity::Info => (Color32::BLACK, log_colors::INFO_LIGHT),
            LogSeverity::Debug => (theme::FG, theme::LIGHTER_BG),
        };

        let mut bottom_bar = Panel::bottom("bottom_panel").frame(
            Frame::default()
                .inner_margin(egui::vec2(10.0, 5.0))
                .fill(bg),
        );
        let alignment = if !self.expanded {
            bottom_bar = bottom_bar.max_size(26.0);

            Align::TOP
        } else {
            Align::Center
        };
        let wrapping = if !self.expanded {
            TextWrapMode::Truncate
        } else {
            TextWrapMode::Wrap
        };

        bottom_bar.show(ui, |ui| {
            ui.with_layout(Layout::right_to_left(alignment), |ui| {
                if !self.expanded {
                    if ui.small_button(tr("Expand", "展开")).clicked() {
                        self.expanded = true;
                    }
                } else if ui.button(tr("Reduce", "收起")).clicked() {
                    self.expanded = false;
                }
                ui.with_layout(Layout::left_to_right(alignment), |ui| {
                    //A LayoutJob that has its TextWrapping updated to fill the available space would probably be a more elegant solution.
                    ui.add(
                        Label::new(RichText::new(&self.message).color(fg).size(12.0))
                            .wrap_mode(wrapping),
                    );
                })
            })
        });
    }
}
