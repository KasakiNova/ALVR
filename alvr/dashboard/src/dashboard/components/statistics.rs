use crate::dashboard::{ServerRequest, theme::graph_colors};
use alvr_common::i18n::{tr, tr_with};
use alvr_events::{GraphStatistics, StatisticsSummary};
use alvr_gui_common::theme;
use eframe::{
    egui::{
        Align2, Color32, CornerRadius, FontId, Frame, Grid, Painter, Rect, RichText, ScrollArea,
        Shape, Stroke, Ui, pos2, vec2,
    },
    emath::RectTransform,
    epaint::Pos2,
};
use statrs::statistics::{self, OrderStatistics};
use std::{collections::VecDeque, ops::RangeInclusive};

const GRAPH_HISTORY_SIZE: usize = 1000;
const UPPER_QUANTILE: f64 = 0.90;

fn draw_lines(painter: &Painter, points: Vec<Pos2>, color: Color32) {
    painter.add(Shape::line(points, Stroke::new(1.0, color)));
}

pub struct StatisticsTab {
    history: VecDeque<GraphStatistics>,
    last_statistics_summary: Option<StatisticsSummary>,
}

impl StatisticsTab {
    pub fn new() -> Self {
        Self {
            history: vec![GraphStatistics::default(); GRAPH_HISTORY_SIZE]
                .into_iter()
                .collect(),
            last_statistics_summary: None,
        }
    }

    pub fn update_statistics(&mut self, statistics: StatisticsSummary) {
        self.last_statistics_summary = Some(statistics);
    }

    pub fn update_graph_statistics(&mut self, statistics: GraphStatistics) {
        self.history.pop_front();
        self.history.push_back(statistics);
    }

    pub fn ui(&self, ui: &mut Ui) -> Option<ServerRequest> {
        if let Some(stats) = &self.last_statistics_summary {
            ScrollArea::new([false, true]).show(ui, |ui| {
                let available_width = ui.available_width();
                self.draw_latency_graph(ui, available_width);
                self.draw_fps_graph(ui, available_width);
                self.draw_bitrate_graph(ui, available_width);
                self.draw_statistics_overview(ui, stats);
            });
        } else {
            ui.heading(tr(
                "No statistics available. 
            Start SteamVR and connect to a device to gather statistics.",
                "暂无统计数据。\n请启动 SteamVR 并连接设备以收集统计信息。",
            ));
        }

        None
    }

    fn draw_graph(
        &self,
        ui: &mut Ui,
        available_width: f32,
        title: &str,
        data_range: RangeInclusive<f32>,
        graph_content: impl FnOnce(&Painter, RectTransform),
        tooltip_content: impl FnOnce(&mut Ui, &GraphStatistics),
    ) {
        ui.add_space(10.0);
        ui.label(RichText::new(title).size(20.0));

        let canvas_response = Frame::canvas(ui.style()).show(ui, |ui| {
            ui.ctx().request_repaint();
            let size = available_width * vec2(1.0, 0.2);

            let (_id, canvas_rect) = ui.allocate_space(size);

            let max = *data_range.end();
            let min = *data_range.start();
            let data_rect = Rect::from_x_y_ranges(0.0..=GRAPH_HISTORY_SIZE as f32, max..=min);
            let to_screen = RectTransform::from_to(data_rect, canvas_rect);

            let painter = ui.painter().with_clip_rect(canvas_rect);

            if max == min {
                // Drawing using a 0 sized rectangle causes a crash
                return data_rect;
            }

            graph_content(&painter, to_screen);

            ui.painter().text(
                to_screen * pos2(0.0, min),
                Align2::LEFT_BOTTOM,
                format!("{min:.0}"),
                FontId::monospace(20.0),
                Color32::GRAY,
            );
            ui.painter().text(
                to_screen * pos2(0.0, max),
                Align2::LEFT_TOP,
                format!("{max:.0}"),
                FontId::monospace(20.0),
                Color32::GRAY,
            );

            data_rect
        });

        if let Some(pos) = canvas_response.response.hover_pos() {
            let graph_pos =
                RectTransform::from_to(canvas_response.response.rect, canvas_response.inner) * pos;
            let history_index = (graph_pos.x as usize).clamp(0, GRAPH_HISTORY_SIZE - 1);

            canvas_response
                .response
                .on_hover_ui_at_pointer(|ui| tooltip_content(ui, &self.history[history_index]));
        }
    }

    fn draw_latency_graph(&self, ui: &mut Ui, available_width: f32) {
        let mut data = statistics::Data::new(
            self.history
                .iter()
                .map(|stats| stats.total_pipeline_latency_s as f64)
                .collect::<Vec<_>>(),
        );

        self.draw_graph(
            ui,
            available_width,
            tr("Latency", "延迟"),
            0.0..=(data.quantile(UPPER_QUANTILE) * 1.2) as f32 * 1000.0,
            |painter, to_screen_trans| {
                for (i, stats) in self.history.iter().enumerate() {
                    let mut offset = 0.0;
                    for (value, color) in &[
                        (stats.game_time_s, graph_colors::RENDER_EXTERNAL),
                        (stats.server_compositor_s, graph_colors::RENDER),
                        (stats.encoder_s, graph_colors::TRANSCODE),
                        (stats.network_s, graph_colors::NETWORK),
                        (stats.decoder_s, graph_colors::TRANSCODE),
                        (stats.decoder_queue_s, graph_colors::IDLE),
                        (stats.client_compositor_s, graph_colors::RENDER),
                        (stats.vsync_queue_s, graph_colors::RENDER_EXTERNAL),
                    ] {
                        painter.rect_filled(
                            Rect {
                                min: to_screen_trans * pos2(i as f32, offset + value * 1000.0),
                                max: to_screen_trans * pos2(i as f32 + 2.0, offset),
                            },
                            CornerRadius::ZERO,
                            *color,
                        );
                        offset += value * 1000.0;
                    }
                }
            },
            |ui, stats| {
                use graph_colors::*;

                Grid::new("latency_tooltip").num_columns(2).show(ui, |ui| {
                    fn label(ui: &mut Ui, text: &str, value_s: f32, color: Color32) {
                        ui.colored_label(color, text);
                        ui.colored_label(color, format!("{:.2}ms", value_s * 1000.0));
                        ui.end_row();
                    }

                    let transmission_total_latency_s = stats.server_compositor_s
                        + stats.encoder_s
                        + stats.network_s
                        + stats.decoder_s
                        + stats.decoder_queue_s
                        + stats.client_compositor_s;

                    label(
                        ui,
                        tr("Motion to Photon Latency", "动作到显示延迟"),
                        stats.total_pipeline_latency_s,
                        theme::FG,
                    );
                    label(
                        ui,
                        tr("ALVR Latency", "ALVR 延迟"),
                        transmission_total_latency_s,
                        theme::FG,
                    );
                    label(
                        ui,
                        tr(
                            "Client System (not ALVR latency)",
                            "客户端系统 (非 ALVR 延迟)",
                        ),
                        stats.vsync_queue_s,
                        RENDER_EXTERNAL_LABEL,
                    );
                    label(
                        ui,
                        tr("Client App Compositor", "客户端应用合成器"),
                        stats.client_compositor_s,
                        RENDER,
                    );
                    label(
                        ui,
                        tr("Frame Buffering", "帧缓冲"),
                        stats.decoder_queue_s,
                        IDLE,
                    );
                    label(ui, tr("Decode", "解码"), stats.decoder_s, TRANSCODE);
                    label(ui, tr("Network", "网络"), stats.network_s, NETWORK);
                    label(ui, tr("Encode", "编码"), stats.encoder_s, TRANSCODE);
                    label(
                        ui,
                        tr("Streamer Compositor", "串流端合成器"),
                        stats.server_compositor_s,
                        RENDER,
                    );
                    label(
                        ui,
                        tr("Game Render (not ALVR latency)", "游戏渲染 (非 ALVR 延迟)"),
                        stats.game_time_s,
                        RENDER_EXTERNAL_LABEL,
                    );
                });
            },
        );
    }

    fn draw_fps_graph(&self, ui: &mut Ui, available_width: f32) {
        let mut data = statistics::Data::new(
            self.history
                .iter()
                .map(|stats| stats.client_fps)
                .chain(self.history.iter().map(|stats| stats.server_fps))
                .map(|v| v as f64)
                .collect::<Vec<_>>(),
        );
        let upper_quantile = data.quantile(UPPER_QUANTILE);
        let lower_quantile = data.quantile(1.0 - UPPER_QUANTILE);

        let max = upper_quantile + (upper_quantile - lower_quantile);
        let min = f64::max(0.0, lower_quantile - (upper_quantile - lower_quantile));

        self.draw_graph(
            ui,
            available_width,
            tr("Framerate", "帧率"),
            min as f32..=max as f32,
            |painter, to_screen_trans| {
                let (server_fps_points, client_fps_points) = (0..GRAPH_HISTORY_SIZE)
                    .map(|i| {
                        (
                            to_screen_trans * pos2(i as f32, self.history[i].server_fps),
                            to_screen_trans * pos2(i as f32, self.history[i].client_fps),
                        )
                    })
                    .unzip();

                draw_lines(painter, server_fps_points, graph_colors::SERVER_FPS);
                draw_lines(painter, client_fps_points, graph_colors::CLIENT_FPS);
            },
            |ui, stats| {
                Grid::new("fps_tooltip").num_columns(2).show(ui, |ui| {
                    fn label(ui: &mut Ui, text: &str, value: f32, color: Color32) {
                        ui.colored_label(color, text);
                        ui.colored_label(color, format!("{value:.2}Hz"));
                        ui.end_row();
                    }

                    label(
                        ui,
                        tr("Server FPS", "串流端 FPS"),
                        stats.server_fps,
                        graph_colors::SERVER_FPS,
                    );
                    label(
                        ui,
                        tr("Client FPS", "客户端 FPS"),
                        stats.client_fps,
                        graph_colors::CLIENT_FPS,
                    );
                });
            },
        );
    }

    fn draw_bitrate_graph(&self, ui: &mut Ui, available_width: f32) {
        let mut data = statistics::Data::new(
            self.history
                .iter()
                .map(|stats| stats.throughput_bps as f64)
                .collect::<Vec<_>>(),
        );

        self.draw_graph(
            ui,
            available_width,
            tr("Bitrate and Throughput", "码率与吞吐量"),
            0.0..=(data.quantile(UPPER_QUANTILE) * 1.2) as f32 / 1e6,
            |painter, to_screen_trans| {
                let mut scaled_calculated = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut decoder_latency_limiter = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut network_latency_limiter = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut encoder_latency_limiter = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut max_throughput = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut min_throughput = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut requested_bitrate = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut recorded_throughput = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                let mut recorded_bitrate = Vec::with_capacity(GRAPH_HISTORY_SIZE);
                for (i, stats) in self.history.iter().enumerate() {
                    let d = &stats.bitrate_directives;

                    if let Some(value) = d.scaled_calculated_throughput_bps {
                        scaled_calculated.push(to_screen_trans * pos2(i as f32, value / 1e6))
                    }
                    if let Some(value) = d.decoder_latency_limiter_bps {
                        decoder_latency_limiter.push(to_screen_trans * pos2(i as f32, value / 1e6))
                    }
                    if let Some(value) = d.network_latency_limiter_bps {
                        network_latency_limiter.push(to_screen_trans * pos2(i as f32, value / 1e6))
                    }
                    if let Some(value) = d.encoder_latency_limiter_bps {
                        encoder_latency_limiter.push(to_screen_trans * pos2(i as f32, value / 1e6))
                    }
                    if let Some(value) = d.manual_max_throughput_bps {
                        max_throughput.push(to_screen_trans * pos2(i as f32, value / 1e6))
                    }
                    if let Some(value) = d.manual_min_throughput_bps {
                        min_throughput.push(to_screen_trans * pos2(i as f32, value / 1e6))
                    }
                    requested_bitrate
                        .push(to_screen_trans * pos2(i as f32, d.requested_bitrate_bps / 1e6));
                    recorded_throughput
                        .push(to_screen_trans * pos2(i as f32, stats.throughput_bps / 1e6));
                    recorded_bitrate
                        .push(to_screen_trans * pos2(i as f32, stats.bitrate_bps / 1e6));
                }

                draw_lines(
                    painter,
                    scaled_calculated,
                    graph_colors::INITIAL_CALCULATED_THROUGHPUT,
                );
                draw_lines(
                    painter,
                    encoder_latency_limiter,
                    graph_colors::ENCODER_DECODER_LATENCY_LIMITER,
                );
                draw_lines(
                    painter,
                    network_latency_limiter,
                    graph_colors::NETWORK_LATENCY_LIMITER,
                );
                draw_lines(
                    painter,
                    decoder_latency_limiter,
                    graph_colors::ENCODER_DECODER_LATENCY_LIMITER,
                );
                draw_lines(
                    painter,
                    max_throughput,
                    graph_colors::MIN_MAX_LATENCY_THROUGHPUT,
                );
                draw_lines(
                    painter,
                    min_throughput,
                    graph_colors::MIN_MAX_LATENCY_THROUGHPUT,
                );
                draw_lines(painter, requested_bitrate, graph_colors::REQUESTED_BITRATE);
                draw_lines(
                    painter,
                    recorded_throughput,
                    graph_colors::RECORDED_THROUGHPUT,
                );
                draw_lines(painter, recorded_bitrate, theme::FG);
            },
            |ui, stats| {
                Grid::new("bitrate_tooltip").num_columns(2).show(ui, |ui| {
                    fn maybe_label(
                        ui: &mut Ui,
                        text: &str,
                        maybe_value_bps: Option<f32>,
                        color: Color32,
                    ) {
                        if let Some(value) = maybe_value_bps {
                            ui.colored_label(color, text);
                            ui.colored_label(color, format!("{:.2} Mbps", value / 1e6));
                            ui.end_row();
                        }
                    }

                    let td = &stats.bitrate_directives;

                    maybe_label(
                        ui,
                        tr("Initial calculated throughput", "初始计算吞吐量"),
                        td.scaled_calculated_throughput_bps,
                        graph_colors::INITIAL_CALCULATED_THROUGHPUT,
                    );
                    maybe_label(
                        ui,
                        tr("Encoder latency limiter", "编码器延迟限制"),
                        td.encoder_latency_limiter_bps,
                        graph_colors::ENCODER_DECODER_LATENCY_LIMITER,
                    );
                    maybe_label(
                        ui,
                        tr("Network latency limiter", "网络延迟限制"),
                        td.network_latency_limiter_bps,
                        graph_colors::NETWORK_LATENCY_LIMITER,
                    );
                    maybe_label(
                        ui,
                        tr("Decoder latency limiter", "解码器延迟限制"),
                        td.decoder_latency_limiter_bps
                            .filter(|l| *l < stats.throughput_bps),
                        graph_colors::ENCODER_DECODER_LATENCY_LIMITER,
                    );
                    maybe_label(
                        ui,
                        tr("Manual max throughput", "手动最大吞吐量"),
                        td.manual_max_throughput_bps,
                        graph_colors::MIN_MAX_LATENCY_THROUGHPUT,
                    );
                    maybe_label(
                        ui,
                        tr("Manual min throughput", "手动最小吞吐量"),
                        td.manual_min_throughput_bps,
                        graph_colors::MIN_MAX_LATENCY_THROUGHPUT,
                    );
                    maybe_label(
                        ui,
                        tr("Requested bitrate", "请求码率"),
                        Some(td.requested_bitrate_bps),
                        graph_colors::REQUESTED_BITRATE,
                    );
                    maybe_label(
                        ui,
                        tr("Recorded throughput", "实测吞吐量"),
                        Some(stats.throughput_bps),
                        graph_colors::RECORDED_THROUGHPUT,
                    );
                    maybe_label(
                        ui,
                        tr("Recorded bitrate", "实测码率"),
                        Some(stats.bitrate_bps),
                        graph_colors::RECORDED_BITRATE,
                    );
                });

                ui.small(tr(
                    "Note: throughput is the peak bitrate, packet_size/network_latency.",
                    "注：吞吐量即峰值码率，计算方式为 数据包大小 / 网络延迟。",
                ));
            },
        )
    }

    fn draw_statistics_overview(&self, ui: &mut Ui, statistics: &StatisticsSummary) {
        ui.add_space(10.0);

        ui.columns(2, |ui| {
            ui[0].label(tr("Total packets:", "总数据包数："));
            ui[1].label(tr_with(
                || {
                    format!(
                        "{} packets ({} packets/s)",
                        statistics.video_packets_total, statistics.video_packets_per_sec
                    )
                },
                || {
                    format!(
                        "{} 个数据包 ({} 包/秒)",
                        statistics.video_packets_total, statistics.video_packets_per_sec
                    )
                },
            ));

            ui[0].label(tr("Total sent:", "总发送量："));
            ui[1].label(format!("{} MB", statistics.video_mbytes_total));

            ui[0].label(tr("Bitrate:", "码率："));
            ui[1].label(format!("{:.1} Mbps", statistics.video_mbits_per_sec));

            ui[0].label(tr("Total latency:", "总延迟："));
            ui[1].label(format!("{:.0} ms", statistics.total_latency_ms));

            ui[0].label(tr("Encoder latency:", "编码延迟："));
            ui[1].label(format!("{:.2} ms", statistics.encode_latency_ms));

            ui[0].label(tr("Transport latency:", "传输延迟："));
            ui[1].label(format!("{:.2} ms", statistics.network_latency_ms));

            ui[0].label(tr("Decoder latency:", "解码延迟："));
            ui[1].label(format!("{:.2} ms", statistics.decode_latency_ms));

            ui[0].label(tr("Client FPS:", "客户端 FPS："));
            ui[1].label(format!("{} FPS", statistics.client_fps));

            ui[0].label(tr("Streamer FPS:", "串流端 FPS："));
            ui[1].label(format!("{} FPS", statistics.server_fps));

            ui[0].label(tr("Headset battery", "头显电量："));
            ui[1].label(format!(
                "{}% ({})",
                statistics.battery_hmd,
                if statistics.hmd_plugged {
                    tr("plugged", "充电中")
                } else {
                    tr("unplugged", "未充电")
                }
            ));

            let format_controller_battery = |battery: Option<u32>, plugged: bool| match battery {
                Some(level) => format!(
                    "{level}% ({})",
                    if plugged {
                        tr("plugged", "充电中")
                    } else {
                        tr("unplugged", "未充电")
                    }
                ),
                None => tr("N/A", "未知").to_owned(),
            };

            ui[0].label(tr("Left controller battery:", "左手柄电量："));
            ui[1].label(format_controller_battery(
                statistics.battery_left_controller,
                statistics.left_controller_plugged,
            ));

            ui[0].label(tr("Right controller battery:", "右手柄电量："));
            ui[1].label(format_controller_battery(
                statistics.battery_right_controller,
                statistics.right_controller_plugged,
            ));
        });
    }
}
