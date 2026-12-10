use alvr_common::Language;
use settings_schema::{SchemaEntry, SchemaNode};
#[cfg(test)]
use std::collections::HashSet;

#[derive(Clone, Copy)]
struct EntryL10n {
    display_name: Option<&'static str>,
    help: Option<&'static str>,
    notice: Option<&'static str>,
}

impl EntryL10n {
    const fn name(display_name: &'static str) -> Self {
        Self {
            display_name: Some(display_name),
            help: None,
            notice: None,
        }
    }

    const fn name_help(display_name: &'static str, help: &'static str) -> Self {
        Self {
            display_name: Some(display_name),
            help: Some(help),
            notice: None,
        }
    }
}

pub fn localize_schema(schema: &mut SchemaNode, lang: Language) {
    match lang {
        Language::En => {}
        Language::ZhCn => localize_node_zh_cn(schema, "", None),
    }
}

fn lookup_entry_zh_cn(path: &str) -> Option<EntryL10n> {
    ZH_CN_ENTRIES
        .binary_search_by_key(&path, |(key, _)| *key)
        .ok()
        .map(|idx| ZH_CN_ENTRIES[idx].1)
}

fn lookup_suffix_zh_cn(path: &str) -> Option<&'static str> {
    ZH_CN_SUFFIXES
        .binary_search_by_key(&path, |(key, _)| *key)
        .ok()
        .map(|idx| ZH_CN_SUFFIXES[idx].1)
}

fn apply_entry_l10n<T>(
    entry: &mut SchemaEntry<T>,
    path: &str,
    matched: Option<&mut MatchedTracker>,
) {
    if let Some(l10n) = lookup_entry_zh_cn(path) {
        if let Some(tracker) = matched {
            tracker.mark_entry(path);
        }
        if let Some(display_name) = l10n.display_name {
            entry
                .strings
                .insert("display_name".into(), display_name.into());
        }
        if let Some(help) = l10n.help {
            entry.strings.insert("help".into(), help.into());
        }
        if let Some(notice) = l10n.notice {
            entry.strings.insert("notice".into(), notice.into());
        }
    }
}

#[cfg(test)]
pub(crate) struct MatchedTracker {
    pub(crate) entries: HashSet<String>,
    pub(crate) suffixes: HashSet<String>,
}

#[cfg(test)]
impl MatchedTracker {
    pub(crate) fn new() -> Self {
        Self {
            entries: HashSet::new(),
            suffixes: HashSet::new(),
        }
    }

    fn mark_entry(&mut self, path: &str) {
        self.entries.insert(path.to_owned());
    }

    fn mark_suffix(&mut self, path: &str) {
        self.suffixes.insert(path.to_owned());
    }
}

#[cfg(not(test))]
struct MatchedTracker;

#[cfg(not(test))]
impl MatchedTracker {
    fn mark_entry(&mut self, _path: &str) {}
    fn mark_suffix(&mut self, _path: &str) {}
}

#[cfg(test)]
pub(crate) fn localize_zh_cn_and_collect_matches(schema: &mut SchemaNode) -> MatchedTracker {
    let mut tracker = MatchedTracker::new();
    localize_node_zh_cn(schema, "", Some(&mut tracker));
    tracker
}

#[cfg(test)]
pub(crate) fn all_zh_cn_entry_keys() -> Vec<&'static str> {
    ZH_CN_ENTRIES.iter().map(|(k, _)| *k).collect()
}

#[cfg(test)]
pub(crate) fn all_zh_cn_suffix_keys() -> Vec<&'static str> {
    ZH_CN_SUFFIXES.iter().map(|(k, _)| *k).collect()
}

fn localize_node_zh_cn(
    node: &mut SchemaNode,
    path: &str,
    mut matched: Option<&mut MatchedTracker>,
) {
    match node {
        SchemaNode::Section { entries, .. } => {
            for entry in entries {
                let child_path = if path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{path}.{}", entry.name)
                };
                apply_entry_l10n(entry, &child_path, matched.as_deref_mut());
                localize_node_zh_cn(&mut entry.content, &child_path, matched.as_deref_mut());
            }
        }
        SchemaNode::Choice { variants, .. } => {
            for variant in variants {
                let child_path = if path.is_empty() {
                    variant.name.clone()
                } else {
                    format!("{path}.{}", variant.name)
                };
                apply_entry_l10n(variant, &child_path, matched.as_deref_mut());
                if let Some(content) = &mut variant.content {
                    localize_node_zh_cn(content, &child_path, matched.as_deref_mut());
                }
            }
        }
        SchemaNode::Optional { content, .. } | SchemaNode::Switch { content, .. } => {
            localize_node_zh_cn(content, path, matched);
        }
        SchemaNode::Array(elements) => {
            for element in elements {
                localize_node_zh_cn(element, path, matched.as_deref_mut());
            }
        }
        SchemaNode::Vector {
            default_element, ..
        } => {
            localize_node_zh_cn(default_element, path, matched);
        }
        SchemaNode::Dictionary { default_value, .. } => {
            localize_node_zh_cn(default_value, path, matched);
        }
        SchemaNode::Number { suffix, .. } => {
            if let Some(localized_suffix) = lookup_suffix_zh_cn(path) {
                if let Some(tracker) = matched.as_deref_mut() {
                    tracker.mark_suffix(path);
                }
                *suffix = Some(localized_suffix.into());
            }
        }
        // Boolean, Text, and future non_exhaustive variants have no localizable sub-nodes.
        _ => {}
    }
}

// Sorted lexicographically by dot-separated schema path for binary search.
const ZH_CN_SUFFIXES: &[(&str, &str)] = &[
    ("connection.statistics_history_size", " 帧"),
    ("headset.controllers.steamvr_pipeline_frames", " 帧"),
    ("video.bitrate.mode.Adaptive.decoder_latency_limiter.latency_overstep_frames", " 帧"),
    ("video.max_buffering_frames", " 帧"),
];

// Sorted lexicographically by dot-separated schema path for binary search.
const ZH_CN_ENTRIES: &[(&str, EntryL10n)] = &[
    ("audio", EntryL10n::name("音频")),
    ("audio.game_audio", EntryL10n::name("头显扬声器")),
    ("audio.game_audio.buffering", EntryL10n::name("缓冲")),
    ("audio.game_audio.buffering.average_buffering_ms", EntryL10n::name("平均缓冲")),
    ("audio.game_audio.buffering.batch_ms", EntryL10n::name("批处理大小")),
    ("audio.game_audio.device", EntryL10n::name("音频设备")),
    ("audio.game_audio.device.Index", EntryL10n::name("按索引")),
    ("audio.game_audio.device.NameSubstring", EntryL10n::name("按名称（子串）")),
    ("audio.game_audio.mute_when_streaming", EntryL10n::name("串流时静音桌面音频")),
    #[cfg(windows)]
    ("audio.microphone", EntryL10n { display_name: Some("头显麦克风"), help: None, notice: Some("要在 Windows 上使用麦克风，需要先安装 Virtual Audio Cable") }),
    #[cfg(not(windows))]
    ("audio.microphone", EntryL10n::name("头显麦克风")),
    ("audio.microphone.buffering", EntryL10n::name("缓冲")),
    ("audio.microphone.buffering.average_buffering_ms", EntryL10n::name("平均缓冲")),
    ("audio.microphone.buffering.batch_ms", EntryL10n::name("批处理大小")),
    ("audio.microphone.devices", EntryL10n::name("设备")),
    ("audio.microphone.devices.Automatic", EntryL10n::name("自动")),
    ("audio.microphone.devices.Custom", EntryL10n::name("自定义")),
    ("audio.microphone.devices.Custom.sink", EntryL10n::name_help("输出设备", "ALVR 使用此设备输出麦克风音频")),
    ("audio.microphone.devices.Custom.sink.Index", EntryL10n::name("按索引")),
    ("audio.microphone.devices.Custom.sink.NameSubstring", EntryL10n::name("按名称（子串）")),
    ("audio.microphone.devices.Custom.source", EntryL10n::name_help("输入设备", "在 SteamVR 中设为默认麦克风的设备")),
    ("audio.microphone.devices.Custom.source.Index", EntryL10n::name("按索引")),
    ("audio.microphone.devices.Custom.source.NameSubstring", EntryL10n::name("按名称（子串）")),
    ("connection", EntryL10n::name("连接")),
    ("connection.allow_remote_dashboard", EntryL10n::name_help("允许远程访问控制台", "在所有网络接口（而非仅 localhost）上提供控制台服务。由于 Web 服务器没有身份验证，任何能访问本机的设备都可以控制 ALVR。")),
    ("connection.allow_untrusted_http", EntryL10n::name_help("允许未受信任的 HTTP 请求", "允许跨源浏览器请求远程控制 ALVR 设置。")),
    ("connection.avoid_video_glitching", EntryL10n::name_help("避免视频画面异常", "如果客户端、服务端或网络丢弃了某个数据包，则持续丢弃后续数据包直到收到 IDR 帧。")),
    ("connection.client_buffer_config", EntryL10n::name("客户端缓冲区配置")),
    ("connection.client_buffer_config.recv_size_bytes", EntryL10n::name("接收缓冲区大小")),
    ("connection.client_buffer_config.recv_size_bytes.Custom", EntryL10n::name("自定义")),
    ("connection.client_buffer_config.recv_size_bytes.Default", EntryL10n::name("默认")),
    ("connection.client_buffer_config.recv_size_bytes.Maximum", EntryL10n::name("最大")),
    ("connection.client_buffer_config.send_size_bytes", EntryL10n::name("发送缓冲区大小")),
    ("connection.client_buffer_config.send_size_bytes.Custom", EntryL10n::name("自定义")),
    ("connection.client_buffer_config.send_size_bytes.Default", EntryL10n::name("默认")),
    ("connection.client_buffer_config.send_size_bytes.Maximum", EntryL10n::name("最大")),
    ("connection.client_discovery", EntryL10n::name("客户端发现")),
    ("connection.client_discovery.auto_trust_clients", EntryL10n::name_help("自动信任客户端", "允许未信任的客户端无需确认直接连接。出于安全考虑，不建议开启。")),
    ("connection.dscp", EntryL10n::name("DSCP（数据包优先级提示）")),
    ("connection.dscp.AssuredForwarding", EntryL10n::name("确保转发 (Assured Forwarding)")),
    ("connection.dscp.AssuredForwarding.class", EntryL10n::name("类别")),
    ("connection.dscp.AssuredForwarding.drop_probability", EntryL10n::name("丢弃概率")),
    ("connection.dscp.AssuredForwarding.drop_probability.High", EntryL10n::name("高")),
    ("connection.dscp.AssuredForwarding.drop_probability.Low", EntryL10n::name("低")),
    ("connection.dscp.AssuredForwarding.drop_probability.Medium", EntryL10n::name("中")),
    ("connection.dscp.BestEffort", EntryL10n::name("尽力而为 (Best Effort)")),
    ("connection.dscp.ClassSelector", EntryL10n::name("类别选择器 (Class Selector)")),
    ("connection.dscp.ExpeditedForwarding", EntryL10n::name("加速转发 (Expedited Forwarding)")),
    #[cfg(windows)]
    ("connection.enable_on_connect_script", EntryL10n::name_help("启用连接时脚本", "如果 session.json 同目录下存在 on_connect.bat，将在头显连接时运行。环境变量 ACTION 将设为 `connect`。")),
    #[cfg(not(windows))]
    ("connection.enable_on_connect_script", EntryL10n::name_help("启用连接时脚本", "如果 session.json 同目录下存在 on_connect.sh，将在头显连接时运行。环境变量 ACTION 将设为 `connect`。")),
    #[cfg(windows)]
    ("connection.enable_on_disconnect_script", EntryL10n::name_help("启用断开时脚本", "如果 session.json 同目录下存在 on_disconnect.bat，将在头显断开时运行。环境变量 ACTION 将设为 `disconnect`。")),
    #[cfg(not(windows))]
    ("connection.enable_on_disconnect_script", EntryL10n::name_help("启用断开时脚本", "如果 session.json 同目录下存在 on_disconnect.sh，将在头显断开时运行。环境变量 ACTION 将设为 `disconnect`。")),
    ("connection.enable_usb_ncm", EntryL10n::name_help("启用 USB NCM", "启用后，有线连接将通过 USB NCM 网络直连（原生支持 UDP、延迟更低且无需 ADB 端口转发；需在 Meta Quest 头显系统中允许应用使用 USB 连接）。关闭后将回退到传统 ADB 端口转发模式。")),
    ("connection.max_queued_server_video_frames", EntryL10n::name_help("服务端最大排队视频帧数", "如果服务端无法将视频数据包推送到网络，则会丢弃这些数据包。\n这可能发生在 TCP 模式下，此时会请求一个 IDR 帧。")),
    ("connection.minimum_idr_interval_ms", EntryL10n::name("最小 IDR 帧间隔")),
    ("connection.osc_local_port", EntryL10n::name("本地 OSC 端口")),
    ("connection.packet_size", EntryL10n::name("数据包大小")),
    ("connection.preferred_stream_transports", EntryL10n::name_help("首选流传输协议", "UDP：比 TCP 更快，但稳定性略差。如果网络环境优化良好且无干扰，推荐尝试。\nTCP：比 UDP 慢，但更稳定。如果使用 UDP 时出现视频或音频卡顿，请选择此项。")),
    ("connection.preferred_stream_transports.game_audio", EntryL10n::name("游戏音频")),
    ("connection.preferred_stream_transports.haptics", EntryL10n::name("触觉反馈")),
    ("connection.preferred_stream_transports.microphone", EntryL10n::name("麦克风")),
    ("connection.preferred_stream_transports.statistics", EntryL10n::name("统计信息")),
    ("connection.preferred_stream_transports.tracking", EntryL10n::name("追踪")),
    ("connection.preferred_stream_transports.video", EntryL10n::name("视频")),
    ("connection.server_buffer_config", EntryL10n::name("服务端缓冲区配置")),
    ("connection.server_buffer_config.recv_size_bytes", EntryL10n::name("接收缓冲区大小")),
    ("connection.server_buffer_config.recv_size_bytes.Custom", EntryL10n::name("自定义")),
    ("connection.server_buffer_config.recv_size_bytes.Default", EntryL10n::name("默认")),
    ("connection.server_buffer_config.recv_size_bytes.Maximum", EntryL10n::name("最大")),
    ("connection.server_buffer_config.send_size_bytes", EntryL10n::name("发送缓冲区大小")),
    ("connection.server_buffer_config.send_size_bytes.Custom", EntryL10n::name("自定义")),
    ("connection.server_buffer_config.send_size_bytes.Default", EntryL10n::name("默认")),
    ("connection.server_buffer_config.send_size_bytes.Maximum", EntryL10n::name("最大")),
    ("connection.statistics_history_size", EntryL10n::name("统计历史记录大小")),
    ("connection.web_server_port", EntryL10n::name("Web 服务器端口")),
    ("connection.wired_client_autolaunch", EntryL10n::name_help("有线连接自动启动客户端", "建立有线连接时，ALVR 是否应尝试自动启动客户端。")),
    ("connection.wired_client_autolaunch.boot_delay", EntryL10n::name_help("启动延迟", "头显开机后等待尝试启动客户端的延迟时间（秒）。")),
    ("connection.wired_client_type", EntryL10n::name_help("有线客户端类型", "建立有线连接时，ALVR 应查找哪个发行版本的客户端。")),
    ("connection.wired_client_type.Custom", EntryL10n::name("自定义")),
    ("connection.wired_client_type.Github", EntryL10n::name("GitHub 版")),
    ("connection.wired_client_type.Store", EntryL10n::name("应用商店版")),
    ("extra", EntryL10n::name("其他")),
    ("extra.capture", EntryL10n::name("捕获与录制")),
    ("extra.capture.rolling_video_files", EntryL10n::name("循环分段录像")),
    ("extra.capture.rolling_video_files.duration_s", EntryL10n::name("分段时长")),
    ("extra.capture.startup_video_recording", EntryL10n::name("客户端连接时开始录制视频")),
    ("extra.language", EntryL10n::name_help("界面语言", "手动选择界面显示语言。“跟随系统”会在启动时检测系统语言（仅支持简体中文与英文，不支持的语言默认回退为英文）。")),
    ("extra.language.SimplifiedChinese", EntryL10n::name("简体中文")),
    ("extra.language.System", EntryL10n::name("跟随系统")),
    ("extra.logging", EntryL10n::name("日志")),
    ("extra.logging.client_log_report_level", EntryL10n::name("客户端日志上报级别")),
    ("extra.logging.client_log_report_level.Debug", EntryL10n::name("调试")),
    ("extra.logging.client_log_report_level.Error", EntryL10n::name("错误")),
    ("extra.logging.client_log_report_level.Info", EntryL10n::name("信息")),
    ("extra.logging.client_log_report_level.Warning", EntryL10n::name("警告")),
    ("extra.logging.debug_groups", EntryL10n::name_help("调试日志分组", "这些选项会启用大量额外的详细日志用于调试。")),
    ("extra.logging.debug_groups.client_core", EntryL10n::name("客户端核心")),
    ("extra.logging.debug_groups.client_gfx", EntryL10n::name("客户端图形")),
    ("extra.logging.debug_groups.client_impl", EntryL10n::name("客户端实现")),
    ("extra.logging.debug_groups.connection", EntryL10n::name("连接")),
    ("extra.logging.debug_groups.decoder", EntryL10n::name("解码器")),
    ("extra.logging.debug_groups.encoder", EntryL10n::name("编码器")),
    ("extra.logging.debug_groups.server_core", EntryL10n::name("服务端核心")),
    ("extra.logging.debug_groups.server_gfx", EntryL10n::name("服务端图形")),
    ("extra.logging.debug_groups.server_impl", EntryL10n::name("服务端实现")),
    ("extra.logging.debug_groups.sockets", EntryL10n::name("套接字")),
    ("extra.logging.log_button_presses", EntryL10n::name("记录按键日志")),
    ("extra.logging.log_haptics", EntryL10n::name("记录触觉反馈日志")),
    ("extra.logging.log_to_disk", EntryL10n::name_help("将日志写入磁盘", "将日志写入 session_log.txt 文件。")),
    ("extra.logging.log_tracking", EntryL10n::name("记录追踪日志")),
    ("extra.logging.notification_level", EntryL10n::name("通知级别")),
    ("extra.logging.notification_level.Debug", EntryL10n::name("调试")),
    ("extra.logging.notification_level.Error", EntryL10n::name("错误")),
    ("extra.logging.notification_level.Info", EntryL10n::name("信息")),
    ("extra.logging.notification_level.Warning", EntryL10n::name("警告")),
    ("extra.logging.prefer_backtrace", EntryL10n::name_help("优先显示堆栈回溯", "仅适用于部分错误或警告消息。")),
    ("extra.logging.show_notification_tip", EntryL10n::name_help("显示通知提示", "通知提示将指导你如何使用 ALVR")),
    ("extra.logging.show_raw_events", EntryL10n::name("显示原始事件")),
    ("extra.logging.show_raw_events.hide_spammy_events", EntryL10n::name("隐藏高频冗余事件")),
    ("extra.new_version_popup", EntryL10n::name("新版本弹窗")),
    ("extra.new_version_popup.hide_while_version", EntryL10n::name("忽略此版本更新弹窗")),
    ("extra.open_setup_wizard", EntryL10n::name("打开设置向导")),
    ("extra.steamvr_launcher", EntryL10n::name("SteamVR 启动器")),
    #[cfg(windows)]
    ("extra.steamvr_launcher.direct_launch", EntryL10n::name_help("直接启动", "绕过 Steam 直接启动 VR 服务器。如果 session.json 同目录下存在 start_server.bat 则运行它，否则尝试自动查找 SteamVR。")),
    #[cfg(not(windows))]
    ("extra.steamvr_launcher.direct_launch", EntryL10n::name_help("直接启动", "绕过 Steam 直接启动 VR 服务器。如果 session.json 同目录下存在 start_server.sh 则运行它，否则尝试自动查找 SteamVR。")),
    ("extra.steamvr_launcher.open_close_steamvr_with_dashboard", EntryL10n::name_help("自动打开和关闭 SteamVR", "打开 ALVR 控制台时自动启动 SteamVR，关闭控制台时自动关闭 SteamVR。")),
    ("extra.velocities_multiplier", EntryL10n::name_help("速度乘数", "用于调试的线速度和角速度乘数。\n不会实时更新。")),
    ("headset", EntryL10n::name("头显")),
    ("headset.body_tracking", EntryL10n::name("身体追踪")),
    ("headset.body_tracking.sink", EntryL10n::name("输出目标")),
    ("headset.body_tracking.sink.FakeViveTracker", EntryL10n::name("虚拟 Vive 追踪器")),
    ("headset.body_tracking.sink.VrchatBodyOsc.port", EntryL10n::name("端口")),
    ("headset.body_tracking.sources", EntryL10n::name("数据来源")),
    ("headset.body_tracking.sources.bd", EntryL10n::name("PICO (BD)")),
    ("headset.body_tracking.sources.bd.BodyTracking", EntryL10n::name("身体追踪")),
    ("headset.body_tracking.sources.bd.BodyTracking.high_accuracy", EntryL10n::name_help("高精度模式", "以增加延迟为代价提高追踪精度。")),
    ("headset.body_tracking.sources.bd.BodyTracking.prompt_calibration_on_start", EntryL10n::name_help("启动时提示校准", "如果追踪器此前未校准，将在连接到串流端后启动校准流程。")),
    ("headset.body_tracking.sources.bd.ObjectTracking", EntryL10n::name("物体追踪")),
    ("headset.body_tracking.sources.meta", EntryL10n::name("Meta")),
    ("headset.body_tracking.sources.meta.prefer_full_body", EntryL10n::name("优先全身追踪")),
    ("headset.body_tracking.sources.meta.prefer_high_fidelity", EntryL10n::name_help("优先高保真模式", "优先使用主动式上半身追踪（仅限 Quest 3）")),
    ("headset.body_tracking.tracked", EntryL10n::name_help("启用追踪", "关闭此项可暂时暂停追踪。")),
    ("headset.controllers", EntryL10n::name("手柄")),
    ("headset.controllers.angular_velocity_cutoff", EntryL10n::name("角速度截止阈值")),
    ("headset.controllers.button_mapping_config", EntryL10n::name("自动按键映射配置")),
    ("headset.controllers.button_mapping_config.click_threshold", EntryL10n::name("点击阈值")),
    ("headset.controllers.button_mapping_config.click_threshold.deviation", EntryL10n::name("迟滞偏差")),
    ("headset.controllers.button_mapping_config.click_threshold.value", EntryL10n::name("阈值")),
    ("headset.controllers.button_mapping_config.force_threshold", EntryL10n::name("按压力度阈值")),
    ("headset.controllers.button_mapping_config.touch_threshold", EntryL10n::name("触摸阈值")),
    ("headset.controllers.button_mapping_config.touch_threshold.deviation", EntryL10n::name("迟滞偏差")),
    ("headset.controllers.button_mapping_config.touch_threshold.value", EntryL10n::name("阈值")),
    ("headset.controllers.button_mappings", EntryL10n::name_help("按键映射", "OpenXR 风格的路径列表")),
    ("headset.controllers.button_mappings.binary_conditions", EntryL10n::name("二值条件")),
    ("headset.controllers.button_mappings.destination", EntryL10n::name("目标路径")),
    ("headset.controllers.button_mappings.mapping_type", EntryL10n::name("映射类型")),
    ("headset.controllers.button_mappings.mapping_type.BinaryToScalar", EntryL10n::name("二值转标量")),
    ("headset.controllers.button_mappings.mapping_type.BinaryToScalar.off", EntryL10n::name("关闭值")),
    ("headset.controllers.button_mappings.mapping_type.BinaryToScalar.on", EntryL10n::name("开启值")),
    ("headset.controllers.button_mappings.mapping_type.HysteresisThreshold", EntryL10n::name("迟滞阈值")),
    ("headset.controllers.button_mappings.mapping_type.HysteresisThreshold.deviation", EntryL10n::name("迟滞偏差")),
    ("headset.controllers.button_mappings.mapping_type.HysteresisThreshold.value", EntryL10n::name("阈值")),
    ("headset.controllers.button_mappings.mapping_type.Passthrough", EntryL10n::name("直通")),
    ("headset.controllers.button_mappings.mapping_type.Remap", EntryL10n::name("重映射")),
    ("headset.controllers.button_mappings.mapping_type.Remap.max", EntryL10n::name("最大值")),
    ("headset.controllers.button_mappings.mapping_type.Remap.min", EntryL10n::name("最小值")),
    ("headset.controllers.emulation_mode", EntryL10n::name("模拟模式")),
    ("headset.controllers.emulation_mode.Custom", EntryL10n::name("自定义")),
    ("headset.controllers.emulation_mode.Custom.button_set", EntryL10n::name("按键集合")),
    ("headset.controllers.emulation_mode.Custom.serial_number", EntryL10n::name("序列号")),
    ("headset.controllers.emulation_mode.PSVR2Sense", EntryL10n::name("PSVR2 Sense 手柄")),
    ("headset.controllers.extra_openvr_props", EntryL10n::name("额外 OpenVR 属性")),
    ("headset.controllers.extra_openvr_props.key", EntryL10n::name("属性键")),
    ("headset.controllers.extra_openvr_props.value", EntryL10n::name("值")),
    ("headset.controllers.hand_skeleton", EntryL10n::name_help("手部骨骼", "启用后会将手部骨骼数据（手指追踪）传递给 SteamVR。")),
    ("headset.controllers.hand_skeleton.predict", EntryL10n::name_help("骨骼预测", "预测手部骨骼位置以减少漂浮感，但可能会导致手部抖动加剧。")),
    ("headset.controllers.hand_skeleton.steamvr_input_2_0", EntryL10n::name_help("SteamVR 输入 2.0", "启用后，在检测到手部追踪时将使用具有完整骨骼追踪级别的独立追踪器对象。VRChat 手部追踪需要启用此项。")),
    ("headset.controllers.hand_tracking_interaction", EntryL10n::name_help("手势交互", "启用后可使用手部手势模拟手柄输入。")),
    ("headset.controllers.hand_tracking_interaction.activation_delay", EntryL10n::name_help("激活延迟", "手势必须持续保持多长时间才会被激活。")),
    ("headset.controllers.hand_tracking_interaction.curl_touch_distance", EntryL10n::name_help("握拳点击距离", "手指指尖靠近手掌到多近距离时判定为握拳点击。")),
    ("headset.controllers.hand_tracking_interaction.curl_trigger_distance", EntryL10n::name_help("握拳扳机距离", "手指指尖靠近手掌到多近距离时开始触发扳机按压。")),
    ("headset.controllers.hand_tracking_interaction.deactivation_delay", EntryL10n::name_help("停用延迟", "手势必须持续松开多长时间才会被停用。")),
    ("headset.controllers.hand_tracking_interaction.joystick_deadzone", EntryL10n::name("摇杆死区")),
    ("headset.controllers.hand_tracking_interaction.joystick_offset_horizontal", EntryL10n::name("摇杆水平偏移")),
    ("headset.controllers.hand_tracking_interaction.joystick_offset_vertical", EntryL10n::name("摇杆垂直偏移")),
    ("headset.controllers.hand_tracking_interaction.joystick_range", EntryL10n::name_help("摇杆范围", "虚拟摇杆的移动半径。当拇指位于该范围的 2 倍以内时可控制摇杆。")),
    ("headset.controllers.hand_tracking_interaction.only_touch", EntryL10n::name("仅触发触摸")),
    ("headset.controllers.hand_tracking_interaction.pinch_touch_distance", EntryL10n::name_help("捏合点击距离", "手指指尖靠近到多近距离时判定为捏合点击。")),
    ("headset.controllers.hand_tracking_interaction.pinch_trigger_distance", EntryL10n::name_help("捏合扳机距离", "手指指尖靠近到多近距离时开始触发捏合扳机按压。")),
    ("headset.controllers.hand_tracking_interaction.repeat_delay", EntryL10n::name_help("重复延迟", "手势停用后需要间隔多长时间才能再次激活。")),
    ("headset.controllers.haptics", EntryL10n::name("触觉反馈")),
    ("headset.controllers.haptics.amplitude_curve", EntryL10n::name("振幅曲线")),
    ("headset.controllers.haptics.intensity_multiplier", EntryL10n::name("强度乘数")),
    ("headset.controllers.haptics.min_duration_s", EntryL10n::name("最短持续时间")),
    ("headset.controllers.left_controller_position_offset", EntryL10n::name_help("左手柄位置偏移", "右手柄偏移将自动水平镜像")),
    ("headset.controllers.left_controller_rotation_offset", EntryL10n::name_help("左手柄旋转偏移", "右手柄偏移将自动水平镜像")),
    ("headset.controllers.left_hand_tracking_position_offset", EntryL10n::name_help("左手部追踪位置偏移", "右手偏移将自动水平镜像")),
    ("headset.controllers.left_hand_tracking_rotation_offset", EntryL10n::name_help("左手部追踪旋转偏移", "右手偏移将自动水平镜像")),
    ("headset.controllers.linear_velocity_cutoff", EntryL10n::name("线速度截止阈值")),
    ("headset.controllers.steamvr_pipeline_frames", EntryL10n::name_help("预测帧数", "数值越高，手柄追踪越平滑。\n从技术上讲，这是姿态提交到 SteamVR 与对应虚拟垂直同步 (vsync) 之间的时间间隔（以帧计）。\n目前无法可靠地自动估算该值。理论正确值应为 2，但默认设为 3 以轻微延迟为代价换取更平滑的追踪效果。")),
    ("headset.controllers.tracked", EntryL10n::name_help("启用追踪", "关闭此项将使手柄显示为已关机状态。")),
    ("headset.emulation_mode", EntryL10n::name("模拟模式")),
    ("headset.emulation_mode.Custom", EntryL10n::name("自定义")),
    ("headset.emulation_mode.Custom.serial_number", EntryL10n::name("序列号")),
    ("headset.enable_vive_tracker_proxy", EntryL10n::name("启用 Vive 追踪器代理")),
    ("headset.extra_openvr_props", EntryL10n::name("额外 OpenVR 属性")),
    ("headset.extra_openvr_props.key", EntryL10n::name("属性键")),
    ("headset.extra_openvr_props.value", EntryL10n::name("值")),
    ("headset.face_tracking", EntryL10n::name("面部追踪")),
    (
        "headset.face_tracking.eye_tracking_osc_override",
        EntryL10n::name_help(
            "眼动追踪 OSC 覆盖",
            "使用本机 OSC/UDP 接收的外部注视方向替代头显眼动。已启用的眼动输出共享这一来源。",
        ),
    ),
    (
        "headset.face_tracking.eye_tracking_osc_override.accept_vrc_native",
        EntryL10n::name_help(
            "接受 VRC Native OSC",
            "接受 EyeTrackVR 的 VRC Native 注视方向。关闭时该端口只接收 ALVR 综合注视格式。重新连接头显后生效。",
        ),
    ),
    ("headset.face_tracking.eye_tracking_osc_override.port", EntryL10n::name("端口")),
    ("headset.face_tracking.sink", EntryL10n::name("输出目标")),
    ("headset.face_tracking.sink.eye_tracked_foveated_encoding", EntryL10n::name_help("眼动追踪注视点编码", "使用眼动追踪动态移动注视点中心。需要先启用 视频 > 注视点编码。")),
    ("headset.face_tracking.sink.social_presence", EntryL10n::name_help("社交表情转发", "将眼动和面部追踪数据转发到其他应用程序")),
    ("headset.face_tracking.sink.social_presence.VrchatEyeOsc.port", EntryL10n::name("端口")),
    ("headset.face_tracking.sink.steamvr_eye_tracking", EntryL10n::name_help("SteamVR 原生眼动", "向 SteamVR 应用共享所选眼动数据。启用后需重启 SteamVR，关闭后立即停止共享。")),
    ("headset.face_tracking.sources", EntryL10n::name("数据来源")),
    ("headset.face_tracking.sources.PreferEyeTrackingOnly", EntryL10n::name("仅优先眼动追踪")),
    ("headset.face_tracking.sources.PreferFullFaceTracking", EntryL10n::name("优先完整面部追踪")),
    ("headset.max_prediction_ms", EntryL10n::name_help("最大预测时间", "头部与手柄的最大姿态预测时间，用于避免加载过程中出现剧烈抖动。")),
    ("headset.multimodal_tracking", EntryL10n::name_help("多模态追踪", "握持手柄时同时追踪手部骨骼。这会将手部追踪频率降至 30Hz。\n由于运行时限制，启用身体追踪时此选项将被忽略。")),
    ("headset.multimodal_tracking.detached_controllers_steamvr_sink", EntryL10n::name_help("将未手持的手柄映射为 SteamVR 追踪器", "未手持的手柄将被映射到左脚和右脚。\n未来将支持自定义配置。")),
    ("headset.multimodal_tracking.enabled", EntryL10n::name("启用")),
    ("headset.performance_level", EntryL10n::name_help("性能级别", "省电模式：可能会增加延迟或降低帧率稳定性，但可降低发热并延长续航。\n持续低性能：提供稳定的帧率，必要时可能会增加延迟。\n持续高性能：提供稳定的帧率，但会增加发热量。\n此选项主要适用于 Quest 头显，在其他设备上的效果可能有所不同。")),
    ("headset.performance_level.cpu", EntryL10n { display_name: None, help: Some("禁用此项后，需要重启客户端才能生效。"), notice: None }),
    ("headset.performance_level.cpu.PowerSavings", EntryL10n::name("省电模式")),
    ("headset.performance_level.cpu.SustainedHigh", EntryL10n::name("持续高性能")),
    ("headset.performance_level.cpu.SustainedLow", EntryL10n::name("持续低性能")),
    ("headset.performance_level.gpu", EntryL10n { display_name: None, help: Some("禁用此项后，需要重启客户端才能生效。"), notice: None }),
    ("headset.performance_level.gpu.PowerSavings", EntryL10n::name("省电模式")),
    ("headset.performance_level.gpu.SustainedHigh", EntryL10n::name("持续高性能")),
    ("headset.performance_level.gpu.SustainedLow", EntryL10n::name("持续低性能")),
    ("headset.recentering_mode", EntryL10n::name_help("重置中心模式", "房间边界 (Stage)：游玩空间原点由房间尺度安全边界决定。\n本地地面 (Local floor)：原点位于地面，长按重置中心键时重置。\n本地 (Local)：长按重置中心键时重置原点，并根据当前头部位置偏移计算。\n倾斜模式 (Tilted)：长按重置中心键时倾斜虚拟世界，适合躺姿使用 VR。")),
    ("headset.recentering_mode.Local", EntryL10n::name("本地 (Local)")),
    ("headset.recentering_mode.Local.view_height", EntryL10n::name("视角高度")),
    ("headset.recentering_mode.LocalFloor", EntryL10n::name("本地地面 (Local floor)")),
    ("headset.recentering_mode.Stage", EntryL10n::name("房间边界 (Stage)")),
    ("headset.recentering_mode.Tilted", EntryL10n::name("倾斜模式 (Tilted)")),
    ("headset.recentering_mode.Tilted.view_height", EntryL10n::name("视角高度")),
    ("headset.tracking_ref_only", EntryL10n::name("仅作为追踪参考")),
    ("headset.vmc.host", EntryL10n::name("主机地址")),
    ("headset.vmc.orientation_correction", EntryL10n::name("朝向校正")),
    ("headset.vmc.port", EntryL10n::name("端口")),
    ("headset.vmc.publish", EntryL10n::name_help("发送数据", "关闭此项可暂时暂停发送数据。")),
    ("video", EntryL10n::name("视频")),
    ("video.adapter_index", EntryL10n::name_help("显卡适配器索引", "通常无需更改。用于指定 ALVR 合成器使用的显卡适配器。")),
    ("video.bitrate", EntryL10n::name("码率")),
    ("video.bitrate.adapt_to_framerate", EntryL10n::name_help("适应帧率", "确保无论帧率如何变化，都能维持指定的码率值")),
    ("video.bitrate.adapt_to_framerate.framerate_reset_threshold_multiplier", EntryL10n::name_help("帧率重置阈值乘数", "如果帧率变化超过该倍数，则触发参数更新")),
    ("video.bitrate.history_size", EntryL10n::name_help("历史记录大小", "控制计算过程中的平滑程度")),
    ("video.bitrate.image_corruption_fix", EntryL10n::name_help("画面花屏修复", "启用后，在码率更改后会请求一个 IDR 帧。\n仅对 AMD GPU 生效。")),
    ("video.bitrate.mode", EntryL10n::name("模式")),
    ("video.bitrate.mode.Adaptive", EntryL10n::name("自适应")),
    ("video.bitrate.mode.Adaptive.decoder_latency_limiter", EntryL10n::name_help("解码器延迟限制器", "目前存在一个已知问题：码率高于特定值时，解码延迟可能会持续上升")),
    ("video.bitrate.mode.Adaptive.decoder_latency_limiter.latency_overstep_frames", EntryL10n::name_help("延迟超限帧数", "连续超过阈值达到该帧数后触发降低码率")),
    ("video.bitrate.mode.Adaptive.decoder_latency_limiter.latency_overstep_multiplier", EntryL10n::name_help("延迟超限乘数", "控制解码延迟超过阈值时码率的降低幅度")),
    ("video.bitrate.mode.Adaptive.decoder_latency_limiter.max_decoder_latency_ms", EntryL10n::name_help("最大解码延迟", "当解码延迟超过此阈值时，将降低码率")),
    ("video.bitrate.mode.Adaptive.encoder_latency_limiter", EntryL10n::name("编码器延迟限制器")),
    ("video.bitrate.mode.Adaptive.encoder_latency_limiter.max_saturation_multiplier", EntryL10n::name_help("最大饱和度乘数", "允许分配给视频编码的帧间隔百分比")),
    ("video.bitrate.mode.Adaptive.max_network_latency_ms", EntryL10n::name("最大网络延迟")),
    ("video.bitrate.mode.Adaptive.max_throughput_mbps", EntryL10n::name("最大码率")),
    ("video.bitrate.mode.Adaptive.min_throughput_mbps", EntryL10n::name("最小码率")),
    ("video.bitrate.mode.Adaptive.saturation_multiplier", EntryL10n::name_help("饱和度乘数", "分配给视频传输的网络带宽百分比")),
    ("video.bitrate.mode.ConstantMbps", EntryL10n::name("恒定")),
    ("video.buffering_history_weight", EntryL10n::name("缓冲历史权重")),
    ("video.clientside_foveation", EntryL10n::name("客户端注视点渲染")),
    ("video.clientside_foveation.mode", EntryL10n::name("模式")),
    ("video.clientside_foveation.mode.Dynamic", EntryL10n::name("动态")),
    ("video.clientside_foveation.mode.Dynamic.max_level", EntryL10n::name("最高级别")),
    ("video.clientside_foveation.mode.Dynamic.max_level.High", EntryL10n::name("高")),
    ("video.clientside_foveation.mode.Dynamic.max_level.Low", EntryL10n::name("低")),
    ("video.clientside_foveation.mode.Dynamic.max_level.Medium", EntryL10n::name("中")),
    ("video.clientside_foveation.mode.Static", EntryL10n::name("静态")),
    ("video.clientside_foveation.mode.Static.level", EntryL10n::name("级别")),
    ("video.clientside_foveation.mode.Static.level.High", EntryL10n::name("高")),
    ("video.clientside_foveation.mode.Static.level.Low", EntryL10n::name("低")),
    ("video.clientside_foveation.mode.Static.level.Medium", EntryL10n::name("中")),
    ("video.clientside_foveation.vertical_offset_deg", EntryL10n::name("注视点偏移")),
    ("video.clientside_post_processing", EntryL10n::name_help("客户端后处理", "硬件优化算法，适用于 Quest 和 Pico 头显")),
    ("video.clientside_post_processing.sharpening", EntryL10n::name_help("锐化", "提高高对比度边缘的清晰度并减轻模糊。\n当输入分辨率低于头显屏幕分辨率时效果明显。")),
    ("video.clientside_post_processing.sharpening.Disabled", EntryL10n::name("禁用")),
    ("video.clientside_post_processing.sharpening.Normal", EntryL10n::name("标准")),
    ("video.clientside_post_processing.sharpening.Quality", EntryL10n::name("高质量")),
    ("video.clientside_post_processing.super_sampling", EntryL10n::name_help("超采样", "减少高对比度边缘的闪烁。\n当输入分辨率高于头显屏幕分辨率时效果明显。")),
    ("video.clientside_post_processing.super_sampling.Disabled", EntryL10n::name("禁用")),
    ("video.clientside_post_processing.super_sampling.Normal", EntryL10n::name("标准")),
    ("video.clientside_post_processing.super_sampling.Quality", EntryL10n::name("高质量")),
    ("video.color_correction", EntryL10n::name("色彩校正")),
    ("video.color_correction.brightness", EntryL10n::name("亮度")),
    ("video.color_correction.contrast", EntryL10n::name("对比度")),
    ("video.color_correction.gamma", EntryL10n::name("伽马")),
    ("video.color_correction.saturation", EntryL10n::name("饱和度")),
    ("video.color_correction.sharpening", EntryL10n::name("锐化")),
    ("video.emulated_headset_view_resolution", EntryL10n::name_help("模拟头显视图分辨率", "SteamVR 推荐的单眼游戏渲染分辨率。重新连接头显后生效，无需重启 SteamVR；部分游戏需重新启动才会读取新值。")),
    ("video.emulated_headset_view_resolution.Absolute", EntryL10n::name("绝对分辨率")),
    ("video.emulated_headset_view_resolution.Absolute.height", EntryL10n::name("高度")),
    ("video.emulated_headset_view_resolution.Absolute.width", EntryL10n::name("宽度")),
    ("video.emulated_headset_view_resolution.Scale", EntryL10n::name("缩放比例")),
    ("video.encoder_config", EntryL10n::name("编码器配置")),
    ("video.encoder_config.amf.enable_hmqb", EntryL10n::name_help("启用高动态画质增强 (HMQB)", "启用高动态画质增强模式。\n允许编码器对视频运动进行预分析，并利用分析结果优化编码质量。")),
    ("video.encoder_config.amf.enable_pre_analysis", EntryL10n::name_help("启用预分析", "在编码期间启用预分析。这可能会降低性能，但有助于提升画质。\n与“减少色带”选项不兼容，且需要先启用“使用预处理”。")),
    ("video.encoder_config.amf.preproc_sigma", EntryL10n::name("预处理 Sigma")),
    ("video.encoder_config.amf.preproc_tor", EntryL10n::name("预处理 TOR")),
    ("video.encoder_config.amf.use_preproc", EntryL10n::name("使用预处理")),
    ("video.encoder_config.enable_vbaq", EntryL10n::name_help("启用 VBAQ/CAQ", "在 H.264 和 HEVC 中启用基于方差的自适应量化 (VBAQ)，在 AV1 中启用基于内容的自适应量化 (CAQ)")),
    ("video.encoder_config.encoding_gamma", EntryL10n::name_help("编码 Gamma", "设为 2.2 可优先保留暗部细节，但中间调可能出现更多色带；设为 1.0 则由编码器自行决定。")),
    ("video.encoder_config.entropy_coding", EntryL10n::name_help("熵编码", "推荐使用 CAVLC 算法。\nCABAC 压缩率更高，但速度明显更慢，可能导致延迟失控。")),
    ("video.encoder_config.filler_data", EntryL10n::name_help("填充数据", "在 CBR 模式下，确保码率不会低于设定值。主要用于调试。")),
    ("video.encoder_config.h264_profile", EntryL10n::name_help("H.264 配置文件", "尽可能尝试使用此配置文件，可提高不同移动设备的兼容性。仅对 H.264 生效，不影响 Windows 上的 NVENC。")),
    ("video.encoder_config.hdr.clamp_hdr_extended_range", EntryL10n::name_help("限制 HDR 扩展范围", "将 HDR 扩展范围限制在 0.0~1.0 内，适用于仅希望使用 HDR 来减少色带的场景。")),
    ("video.encoder_config.hdr.enable", EntryL10n::name_help("启用 HDR", "当客户端未指定偏好时，启用将 VR 图层合成到 RGBA float16 帧缓冲，并在着色器中执行 sRGB/YUV 转换。")),
    ("video.encoder_config.hdr.force_hdr_srgb_correction", EntryL10n::name_help("强制 HDR sRGB 校正", "强制对所有合成的 SteamVR 图层应用 sRGB 校正。适用于 HDR 注入的游戏画面过暗的情况。")),
    ("video.encoder_config.nvenc.adaptive_quantization_mode", EntryL10n::name_help("自适应量化模式", "空间：有助于减少色带，但在高复杂度场景下画质可能变差。\n时间：有助于提升整体编码质量，对速度影响极小。")),
    ("video.encoder_config.nvenc.adaptive_quantization_mode.Disabled", EntryL10n::name("禁用")),
    ("video.encoder_config.nvenc.adaptive_quantization_mode.Spatial", EntryL10n::name("空间")),
    ("video.encoder_config.nvenc.adaptive_quantization_mode.Temporal", EntryL10n::name("时间")),
    ("video.encoder_config.nvenc.enable_intra_refresh", EntryL10n::name("启用帧内刷新")),
    ("video.encoder_config.nvenc.enable_split_frame_encoding", EntryL10n::name_help("启用分帧编码 (SFE)", "在具备双编码引擎及以上的多 NVENC 引擎 NVIDIA 显卡上，对 HEVC 和 AV1 4:2:0 强制启用 2 路分帧编码以降低编码延迟。单引擎显卡、不兼容的编解码器/配置或启用并行切片串流时将自动回退。")),
    ("video.encoder_config.nvenc.enable_unidirectional_b", EntryL10n::name_help("启用单向 B 帧（实验性）", "实验性功能，需在头显端确认无解码缓冲延迟。仅用于 HEVC 低延迟场景，使用仅参考历史帧的单向 B 帧以提升压缩效率；若硬件不支持或与其他编码设置冲突将自动禁用。")),
    ("video.encoder_config.nvenc.enable_weighted_prediction", EntryL10n::name("启用加权预测")),
    ("video.encoder_config.nvenc.gop_length", EntryL10n::name("GOP 长度")),
    ("video.encoder_config.nvenc.intra_refresh_count", EntryL10n::name("帧内刷新帧数")),
    ("video.encoder_config.nvenc.intra_refresh_period", EntryL10n::name("帧内刷新周期")),
    ("video.encoder_config.nvenc.low_delay_key_frame_scale", EntryL10n::name("低延迟关键帧比例")),
    ("video.encoder_config.nvenc.max_num_ref_frames", EntryL10n::name("最大参考帧数")),
    ("video.encoder_config.nvenc.multi_pass", EntryL10n::name_help("多遍编码", "以略微降低性能为代价减少压缩伪影")),
    ("video.encoder_config.nvenc.multi_pass.Disabled", EntryL10n::name("禁用")),
    ("video.encoder_config.nvenc.multi_pass.FullResolution", EntryL10n::name("全分辨率")),
    ("video.encoder_config.nvenc.multi_pass.QuarterResolution", EntryL10n::name("1/4 分辨率")),
    ("video.encoder_config.nvenc.p_frame_strategy", EntryL10n::name("P 帧策略")),
    ("video.encoder_config.nvenc.quality_preset", EntryL10n::name_help("质量预设", "P1 为最快预设，P7 画质最好。P6 和 P7 速度过慢，通常无法正常使用。")),
    ("video.encoder_config.nvenc.rate_control_mode", EntryL10n::name("码率控制模式")),
    ("video.encoder_config.nvenc.rc_average_bitrate", EntryL10n::name("码率控制平均码率")),
    ("video.encoder_config.nvenc.rc_buffer_size", EntryL10n::name("码率控制缓冲区大小")),
    ("video.encoder_config.nvenc.rc_initial_delay", EntryL10n::name("码率控制初始延迟")),
    ("video.encoder_config.nvenc.rc_max_bitrate", EntryL10n::name("码率控制最大码率")),
    ("video.encoder_config.nvenc.refresh_rate", EntryL10n::name("刷新率")),
    ("video.encoder_config.nvenc.tuning_preset", EntryL10n::name("调优预设")),
    ("video.encoder_config.nvenc.tuning_preset.HighQuality", EntryL10n::name("高质量")),
    ("video.encoder_config.nvenc.tuning_preset.Lossless", EntryL10n::name("无损")),
    ("video.encoder_config.nvenc.tuning_preset.LowLatency", EntryL10n::name("低延迟")),
    ("video.encoder_config.nvenc.tuning_preset.UltraLowLatency", EntryL10n::name("超低延迟")),
    ("video.encoder_config.quality_preset", EntryL10n::name_help("质量预设", "控制编码器的整体质量预设。仅适用于 Windows AMD AMF 和 Linux VAAPI (AMD/Intel)。")),
    ("video.encoder_config.quality_preset.Balanced", EntryL10n::name("平衡")),
    ("video.encoder_config.quality_preset.Quality", EntryL10n::name("质量优先")),
    ("video.encoder_config.quality_preset.Speed", EntryL10n::name("速度优先")),
    ("video.encoder_config.rate_control_mode", EntryL10n::name_help("码率控制模式", "CBR：恒定码率模式，推荐使用。\nVBR：可变码率模式，不推荐使用，可能会干扰自适应码率算法。仅在 Windows 平台的 AMD/Nvidia GPU 上支持。")),
    ("video.encoder_config.software", EntryL10n::name("软件 (CPU) 编码")),
    ("video.encoder_config.software.force_software_encoding", EntryL10n::name_help("强制软件编码", "强制编码器使用 CPU 而非 GPU")),
    ("video.encoder_config.software.thread_count", EntryL10n::name("编码器线程数")),
    ("video.encoder_config.use_10bit", EntryL10n::name_help("10 位编码", "当客户端未指定偏好时，设置编码器使用每通道 10 位而非 8 位色深。不支持 Linux 平台的 Nvidia 显卡。")),
    ("video.enforce_server_frame_pacing", EntryL10n::name_help("强制服务端帧率同步", "仅适用于 Windows。除非确定 VR 游戏无法达到目标帧率，否则不应禁用此选项。")),
    ("video.force_software_decoder", EntryL10n::name_help("强制软件解码", "尝试在设备上使用软件解码器。速度较慢，但可用于绕过损坏的硬件编解码器。")),
    ("video.foveated_encoding", EntryL10n { display_name: Some("注视点编码"), help: None, notice: Some("禁用注视点编码可能会显著增加编解码耗时，导致画面卡顿，甚至崩溃。\n如需提升边缘清晰度，请增大 ALVR FFR 的中心区域，或提高实验模式的编码缩放。\n如需使用眼动追踪，请启用 头显 > 面部追踪 > 输出目标 > 眼动追踪注视点编码。") }),
    ("video.foveated_encoding.algorithm", EntryL10n::name_help("注视点编码算法", "ALVR FFR 保留全密度中心区域，并压缩边缘。\nWiVRn 连续非线性算法处于实验阶段。像素密度在两个轴上逐渐变化，可使边缘过渡更平滑，但会增加 GPU 开销。水平和垂直缩放决定编码分辨率。\n实验模式需要客户端支持。多切片串流会等待完整帧。支持注视点编码的旧客户端使用 ALVR FFR 默认参数。切换算法需要重启 SteamVR。")),
    ("video.foveated_encoding.algorithm.AlvrFfr", EntryL10n::name_help("ALVR FFR", "经典 ALVR 注视点编码：中心区域清晰，边缘按比例逐步压缩，参数与旧版中心大小和边缘压缩比公式一致。更改参数需要重启 SteamVR。")),
    ("video.foveated_encoding.algorithm.AlvrFfr.center_shift", EntryL10n::name_help("中心偏移", "水平和垂直偏移，按 X/Y 顺序。用于固定注视点编码以及眼动追踪不可用时；启用眼动追踪后会直接替换而非叠加此偏移。")),
    ("video.foveated_encoding.algorithm.AlvrFfr.center_size", EntryL10n::name_help("中心区域大小", "宽度和高度，按 X/Y 顺序")),
    ("video.foveated_encoding.algorithm.AlvrFfr.edge_ratio", EntryL10n::name_help("边缘压缩比", "水平和垂直压缩比例，按 X/Y 顺序")),
    ("video.foveated_encoding.algorithm.Nonlinear", EntryL10n::name_help("WiVRn 连续非线性（实验性）", "使用正切映射在两个轴上改变像素密度，并在注视中心保留全像素密度。")),
    ("video.foveated_encoding.algorithm.Nonlinear.center_shift", EntryL10n::name_help("中心偏移", "固定中心的 X/Y 偏移量。正值向右、向下移动。眼动追踪可用时，由视线决定中心位置。")),
    ("video.foveated_encoding.algorithm.Nonlinear.encoded_scale", EntryL10n::name_help("编码缩放", "编码宽度和高度相对于源图像的比例，按 X/Y 顺序。1.0 保留该轴上的全部像素。降低缩放可减少编解码像素量，但会让外围细节更模糊。码率可单独调整。")),
    ("video.foveated_encoding.force_enable", EntryL10n::name_help("强制启用", "在智能手机客户端上强制启用")),
    ("video.max_buffering_frames", EntryL10n::name_help("最大缓冲", "增大此值有助于减少卡顿，但会增加延迟")),
    ("video.mediacodec_extra_options", EntryL10n::name("MediaCodec 附加选项")),
    ("video.mediacodec_extra_options.ty", EntryL10n::name("类型")),
    ("video.mediacodec_extra_options.value", EntryL10n::name("值")),
    ("video.passthrough", EntryL10n::name("透视")),
    ("video.passthrough.Blend", EntryL10n::name("混合")),
    ("video.passthrough.Blend.premultiplied_alpha", EntryL10n::name_help("预乘 Alpha", "启用后将根据每个像素的亮度自适应调整透明度。\n效果类似于 AR 眼镜。")),
    ("video.passthrough.Blend.threshold", EntryL10n::name("阈值")),
    ("video.passthrough.HsvChromaKey", EntryL10n::name("HSV 色度抠像")),
    ("video.passthrough.HsvChromaKey.hue_end_max_deg", EntryL10n::name("色相结束最大值")),
    ("video.passthrough.HsvChromaKey.hue_end_min_deg", EntryL10n::name("色相结束最小值")),
    ("video.passthrough.HsvChromaKey.hue_start_max_deg", EntryL10n::name("色相起始最大值")),
    ("video.passthrough.HsvChromaKey.hue_start_min_deg", EntryL10n::name("色相起始最小值")),
    ("video.passthrough.HsvChromaKey.saturation_end_max", EntryL10n::name("饱和度结束最大值")),
    ("video.passthrough.HsvChromaKey.saturation_end_min", EntryL10n::name("饱和度结束最小值")),
    ("video.passthrough.HsvChromaKey.saturation_start_max", EntryL10n::name("饱和度起始最大值")),
    ("video.passthrough.HsvChromaKey.saturation_start_min", EntryL10n::name("饱和度起始最小值")),
    ("video.passthrough.HsvChromaKey.value_end_max", EntryL10n::name("明度结束最大值")),
    ("video.passthrough.HsvChromaKey.value_end_min", EntryL10n::name("明度结束最小值")),
    ("video.passthrough.HsvChromaKey.value_start_max", EntryL10n::name("明度起始最大值")),
    ("video.passthrough.HsvChromaKey.value_start_min", EntryL10n::name("明度起始最小值")),
    ("video.passthrough.RgbChromaKey", EntryL10n::name("RGB 色度抠像")),
    ("video.passthrough.RgbChromaKey.blue", EntryL10n::name("蓝色")),
    ("video.passthrough.RgbChromaKey.distance_threshold", EntryL10n::name_help("距离阈值", "该阈值按单个颜色通道分别应用")),
    ("video.passthrough.RgbChromaKey.feathering", EntryL10n::name("羽化")),
    ("video.passthrough.RgbChromaKey.green", EntryL10n::name("绿色")),
    ("video.passthrough.RgbChromaKey.red", EntryL10n::name("红色")),
    ("video.preferred_codec", EntryL10n::name_help("首选编解码器", "HEVC 可提供更好的画质，但可能会增加编码延迟")),
    ("video.preferred_codec.H264", EntryL10n::name("H.264")),
    ("video.preferred_fps", EntryL10n::name("首选帧率")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream", EntryL10n {
        display_name: Some("并行切片串流 (GPL)"),
        help: Some("将每帧画面划分为多个并行切片，使编码、网络传输与头显硬件解码流水线重叠，从而显著降低端到端延迟；网络丢包时仅对受损切片触发局部 IDR 恢复，避免全帧关键帧码率尖峰。若 PC 显卡编码器或头显硬件解码器无法分配足够的并发会话，将自动回退到传统单流模式。"),
        notice: Some("更改并行切片串流配置需要重启 SteamVR 生效。启用此功能编译的组合发行版链接了 GPL-3.0-or-later 许可的 alvr-slice-stream 子模块（整体遵循 GPL-3.0-or-later 协议）。"),
    }),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.adaptive_bitrate_alpha", EntryL10n::name_help("自适应码率复杂度权重", "将各切片实时码流复杂度（EMA 指数滑动平均）混入码率分配。\n• 0.0（推荐默认）：严格按注视点压缩后 (post-FFR) 的像素面积分配，最稳定且不会重复叠加注视点权重。\n• 0.15–0.30：向画面更复杂的切片动态倾斜码率，并配合 5% 重配滞回阈值避免编码器卡顿。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.assembly_policy", EntryL10n::name_help("帧重组策略", "控制客户端在呈现截止时间前遇到切片缺失时的处理方式。\n• 严格原子（推荐）：仅当同一时间戳的全部切片均解码完成时才提交渲染，彻底杜绝跨帧撕裂（超时时回退至 OpenXR 重投影）。\n• 部分沿用：单切片丢包或局部 IDR 恢复期间继续刷新正常切片，同时保留恢复中切片的上一帧像素。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.assembly_policy.PartialCarryover", EntryL10n::name_help("部分沿用", "在单切片丢包或局部 IDR 恢复期间，继续刷新其他正常切片并暂留受损切片的上一帧画面；可减轻画面冻结感，但恢复瞬间可能存在轻微的切片间运动错位。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.assembly_policy.StrictAtomic", EntryL10n::name_help("严格原子", "推荐选项。仅当同一时间戳的全部切片解码齐备时才呈现新帧，彻底杜绝跨帧撕裂；若错过呈现截止时间则回退到 OpenXR 异步重投影。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.feather_px", EntryL10n::name_help("重叠羽化宽度", "内部切片重叠带内的平滑混合 (smoothstep) 过渡宽度。\n• 0 px：在中点直接硬裁剪，不执行混合。\n• 推荐值：16 px 重叠时设为 12 px，在两侧各遮蔽 2 px 编解码边缘保护带，实现肉眼无接缝过渡。\n数值超过“内部重叠带宽”时会自动钳位。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.layout_mode", EntryL10n::name_help("切片布局模式", "跨并行编码器与解码器的画面空间划分策略。\n• 左右眼双分屏：按左右眼分为 2 个切片，零重叠与零混合开销、眼内无接缝（推荐首选）。\n• 全帧水平条带：跨双眼的水平分带，适合单编码引擎显卡让切片 0 边传输/解码、切片 1 边编码。\n• 单眼水平条带：左右眼各自水平切分（如 4 切片），并行度更高。\n• 单眼二维网格：每眼按二维网格划分（最高 8 切片），适合高分辨率双 NVENC 平台。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.layout_mode.EyeSplit2", EntryL10n::name_help("左右眼双分屏", "沿立体中缝将画面划分为左眼与右眼共 2 个切片，无需重叠像素或羽化混合开销，且单眼内部完全无接缝。推荐在 Quest 2/3 及双 NVENC 显卡上优先使用。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.layout_mode.FullFrameHorizontalStrips", EntryL10n::name_help("全帧水平条带", "将整幅左右眼并排帧按水平条带切分，适合单编码引擎显卡使切片 0 提前发送和解码、与切片 1 编码重叠；通过重叠羽化消除水平接缝。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.layout_mode.PerEyeHorizontalStrips", EntryL10n::name_help("单眼水平条带", "将左右眼各自独立划分为水平条带（2 × 行数，如 Quest 3 / XR2 Gen2 搭配双 NVENC 时使用 4 切片）；并行度更高，但占用更多并发编解码会话。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.layout_mode.PerEyeTileGrid", EntryL10n::name_help("单眼二维网格", "每眼按二维分块网格划分（最高 8 切片），适合超高分辨率串流且显卡与头显均支持高并发硬件编解码会话的场景。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.overlap_px", EntryL10n::name_help("内部重叠带宽", "相邻内部切片共享的重叠像素总宽度（偶数像素，默认 16 px；外框边界与左右眼立体中缝始终为 0 px），用于消除 4:2:0 色度子采样与宏块边缘伪影。“左右眼双分屏”模式下不使用此项；增大此值会略微增加总编码像素量。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.slice_count", EntryL10n::name_help("切片数量", "请求的并发切片数量（有效范围 2–8），每个切片对应 1 个 PC 显卡编码会话与 1 个头显硬件解码会话。\n常见头显并发参考：Quest 2/3 的 H.264/HEVC 通常为 2–4 路，Quest 3 (XR2 Gen2) 的 AV1 最多 2 路。超出显卡或头显硬件上限时会自动钳位或回退为单流。")),
    #[cfg(feature = "slice-stream-gpl")]
    ("video.slice_stream.urgent_bitrate_cooldown_ms", EntryL10n::name_help("拥塞降码率冷却时间", "当 Wi-Fi 拥塞导致尾切片到达离散度 (excess_rx_spread) 激增并触发紧急自适应降码率时，两次紧急触发之间的最小冷却间隔。\n推荐 250–300 ms（默认 250 ms），等待无线队列排空以避免连续级联降码率；设为 0 ms 可关闭冷却抑制。")),
    ("video.transcoding_view_resolution", EntryL10n::name_help("转码视图分辨率", "用于编解码的分辨率，对应单眼视图。")),
    ("video.transcoding_view_resolution.Absolute", EntryL10n::name("绝对分辨率")),
    ("video.transcoding_view_resolution.Absolute.height", EntryL10n::name("高度")),
    ("video.transcoding_view_resolution.Absolute.width", EntryL10n::name("宽度")),
    ("video.transcoding_view_resolution.Scale", EntryL10n::name("缩放比例")),
    ("video.upscaling", EntryL10n::name_help("超分辨率 (SGSR)", "骁龙游戏超分辨率 (Snapdragon Game Super Resolution) 客户端超分")),
    ("video.upscaling.edge_direction", EntryL10n::name_help("边缘方向检测", "利用边缘方向进行超分以提升画质，会带来轻微性能开销")),
    ("video.upscaling.edge_sharpness", EntryL10n::name("边缘锐度")),
    ("video.upscaling.edge_threshold", EntryL10n::name("边缘阈值")),
    ("video.upscaling.upscale_factor", EntryL10n::name_help("超分倍率", "各维度分辨率放大倍数；数值过高在较弱的头显硬件或高分辨率下会导致性能问题")),
];
