use alvr_client_core::{ClientCapabilities, ClientCoreContext, ClientCoreEvent};
use alvr_common::{
    DeviceMotion, HEAD_ID, Pose, RelaxedAtomic, ViewParams,
    glam::{Quat, UVec2, Vec3},
    i18n::{tr, tr_with},
    parking_lot::RwLock,
};
use alvr_packets::{FaceData, TrackingData};
use alvr_session::CodecType;
use eframe::{
    Frame, NativeOptions,
    egui::{
        CentralPanel, Context, FontData, FontDefinitions, FontFamily, RichText, Slider, Ui,
        ViewportBuilder,
    },
};
use std::{
    f32::consts::{FRAC_PI_2, PI},
    fs,
    path::PathBuf,
    sync::{
        Arc,
        mpsc::{self, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, PartialEq)]
struct WindowInput {
    height: f32,
    yaw: f32,
    pitch: f32,
    use_random_orientation: bool,
    emulated_decode_ms: u64,
    emulated_compositor_ms: u64,
    emulated_vsync_ms: u64,
}

impl Default for WindowInput {
    fn default() -> Self {
        Self {
            height: 1.5,
            yaw: 0.0,
            pitch: 0.0,
            use_random_orientation: true,
            emulated_decode_ms: 5,
            emulated_compositor_ms: 1,
            emulated_vsync_ms: 25,
        }
    }
}

#[derive(Clone)]
struct WindowOutput {
    hud_message: String,
    connected: bool,
    fps: f32,
    resolution: UVec2,
    decoder_codec: Option<CodecType>,
    current_frame_timestamp: Duration,
}

impl Default for WindowOutput {
    fn default() -> Self {
        Self {
            hud_message: "".into(),
            connected: false,
            fps: 1.0,
            resolution: UVec2::ZERO,
            decoder_codec: None,
            current_frame_timestamp: Duration::ZERO,
        }
    }
}

pub struct Window {
    input: WindowInput,
    input_sender: mpsc::Sender<WindowInput>,
    output: WindowOutput,
    output_receiver: mpsc::Receiver<WindowOutput>,
}

impl Window {
    fn new(
        input_sender: mpsc::Sender<WindowInput>,
        output_receiver: mpsc::Receiver<WindowOutput>,
    ) -> Self {
        Self {
            input: WindowInput::default(),
            input_sender,
            output: WindowOutput::default(),
            output_receiver,
        }
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut Ui, _: &mut Frame) {
        while let Ok(output) = self.output_receiver.try_recv() {
            self.output = output;
        }

        let mut input = self.input.clone();

        CentralPanel::default().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.heading(RichText::new(&self.output.hud_message));
            });
            ui.label(tr_with(
                || format!("Connected: {}", self.output.connected),
                || {
                    format!(
                        "已连接: {}",
                        if self.output.connected { "是" } else { "否" }
                    )
                },
            ));
            ui.label(format!("{}: {}", tr("FPS", "帧率 (FPS)"), self.output.fps));
            ui.label(format!(
                "{}: {}",
                tr("View resolution", "视图分辨率"),
                self.output.resolution
            ));
            ui.label(format!(
                "{}: {:?}",
                tr("Codec", "编解码器"),
                self.output.decoder_codec
            ));
            ui.label(format!(
                "{}: {:?}",
                tr("Current frame", "当前帧"),
                self.output.current_frame_timestamp
            ));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(tr("Height:", "高度:"));
                ui.add(Slider::new(&mut input.height, 0.0..=2.0));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Yaw:", "偏航角 (Yaw):"));
                ui.add(Slider::new(&mut input.yaw, -PI..=PI));
            });
            ui.horizontal(|ui| {
                ui.label(tr("Pitch:", "俯仰角 (Pitch):"));
                ui.add(Slider::new(&mut input.pitch, -FRAC_PI_2..=FRAC_PI_2));
            });
            ui.checkbox(
                &mut input.use_random_orientation,
                tr("Use randomized orientation offset", "使用随机朝向偏移"),
            );
        });

        if input != self.input {
            self.input = input;

            self.input_sender.send(self.input.clone()).ok();
        }

        ui.request_repaint();
    }
}

fn tracking_thread(
    context: Arc<ClientCoreContext>,
    streaming: Arc<RelaxedAtomic>,
    fps: f32,
    input: Arc<RwLock<WindowInput>>,
) {
    let timestamp_origin = Instant::now();
    context.send_view_params([ViewParams::DUMMY; 2]);

    let mut loop_deadline = Instant::now();
    while streaming.value() {
        let input_lock = input.read();

        let mut orientation =
            Quat::from_rotation_y(input_lock.yaw) * Quat::from_rotation_x(input_lock.pitch);

        if input_lock.use_random_orientation {
            orientation *= Quat::from_rotation_z(rand::random::<f32>() * 0.001);
        }

        let position = Vec3::new(0.0, input_lock.height, 0.0);

        context.send_tracking(TrackingData {
            poll_timestamp: timestamp_origin.elapsed(),
            device_motions: vec![(
                *HEAD_ID,
                DeviceMotion {
                    pose: Pose {
                        orientation,
                        position,
                    },
                    linear_velocity: Vec3::ZERO,
                    angular_velocity: Vec3::ZERO,
                },
            )],
            hand_skeletons: [None, None],
            face: FaceData::default(),
            body: None,
        });

        drop(input_lock);

        loop_deadline += Duration::from_secs_f32(1.0 / fps / 3.0);
        thread::sleep(loop_deadline.saturating_duration_since(Instant::now()))
    }
}

fn client_thread(
    output_sender: mpsc::Sender<WindowOutput>,
    input_receiver: mpsc::Receiver<WindowInput>,
) {
    let capabilities = ClientCapabilities {
        platform: alvr_system_info::platform(None, None),
        default_view_resolution: UVec2::new(1920, 1832),
        max_view_resolution: UVec2::new(1920, 1832),
        refresh_rates: vec![60.0, 72.0, 80.0, 90.0, 120.0],
        foveated_encoding: false,
        nonlinear_foveation: false,
        encoder_high_profile: false,
        encoder_10_bits: false,
        encoder_av1: false,
        prefer_10bit: false,
        preferred_encoding_gamma: 1.0,
        prefer_hdr: false,
        slice_capabilities: None,
    };
    let client_core_context = Arc::new(ClientCoreContext::new(capabilities, vec![]));

    client_core_context.resume();

    let streaming = Arc::new(RelaxedAtomic::new(false));
    let got_decoder_config = Arc::new(RelaxedAtomic::new(false));
    let mut maybe_tracking_thread = None;

    let mut window_output = WindowOutput::default();
    let window_input = Arc::new(RwLock::new(WindowInput::default()));

    let mut deadline = Instant::now();
    'main_loop: loop {
        let input_lock = window_input.read();

        while let Some(event) = client_core_context.poll_event() {
            match event {
                ClientCoreEvent::UpdateHudMessage(message) => {
                    window_output.hud_message = message;
                }
                ClientCoreEvent::StreamingStarted(config) => {
                    window_output.fps = config.negotiated_config.refresh_rate_hint;
                    window_output.connected = true;
                    window_output.resolution = config.negotiated_config.view_resolution;

                    streaming.set(true);

                    let context = Arc::clone(&client_core_context);
                    let streaming = Arc::clone(&streaming);
                    let input = Arc::clone(&window_input);
                    maybe_tracking_thread = Some(thread::spawn(move || {
                        tracking_thread(
                            context,
                            streaming,
                            config.negotiated_config.refresh_rate_hint,
                            input,
                        )
                    }));
                }
                ClientCoreEvent::StreamingStopped => {
                    streaming.set(false);
                    got_decoder_config.set(false);

                    if let Some(thread) = maybe_tracking_thread.take() {
                        thread.join().ok();
                    }

                    window_output.fps = 1.0;
                    window_output.connected = false;
                    window_output.resolution = UVec2::ZERO;
                    window_output.decoder_codec = None;
                }
                ClientCoreEvent::DecoderConfig { codec, .. } => {
                    got_decoder_config.set(true);

                    window_output.decoder_codec = Some(codec);
                }
                ClientCoreEvent::SliceDecoderConfig { .. } => (),
                ClientCoreEvent::Haptics { .. } | ClientCoreEvent::RealTimeConfig(_) => (),
            }

            output_sender.send(window_output.clone()).ok();
        }

        thread::sleep(Duration::from_millis(3));

        client_core_context.report_compositor_start(window_output.current_frame_timestamp);

        thread::sleep(Duration::from_millis(input_lock.emulated_compositor_ms));

        client_core_context.report_submit(
            window_output.current_frame_timestamp,
            Duration::from_millis(input_lock.emulated_vsync_ms),
        );

        drop(input_lock);

        match input_receiver.try_recv() {
            Ok(input) => *window_input.write() = input,
            Err(TryRecvError::Disconnected) => break 'main_loop,
            Err(TryRecvError::Empty) => (),
        }

        deadline += Duration::from_secs_f32(1.0 / window_output.fps);
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
    }

    streaming.set(false);
    if let Some(thread) = maybe_tracking_thread {
        thread.join().unwrap();
    }

    client_core_context.pause()

    // client_core_context destroy is called here on drop
}

fn configure_cjk_fonts(ctx: &Context) {
    let candidates: Vec<(PathBuf, u32)> = {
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
                ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2),
                ("/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc", 2),
                ("/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc", 0),
                ("/usr/share/fonts/truetype/wqy/wqy-microhei.ttc", 0),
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
    };

    let Some((bytes, index)) = candidates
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

fn main() {
    env_logger::init();

    let (input_sender, input_receiver) = mpsc::channel::<WindowInput>();
    let (output_sender, output_receiver) = mpsc::channel::<WindowOutput>();

    let client_thread = thread::spawn(|| {
        client_thread(output_sender, input_receiver);
    });

    eframe::run_native(
        tr("Mock client", "ALVR 模拟客户端"),
        NativeOptions {
            viewport: ViewportBuilder::default().with_inner_size((400.0, 400.0)),
            ..Default::default()
        },
        Box::new(|cc| {
            configure_cjk_fonts(&cc.egui_ctx);
            Ok(Box::new(Window::new(input_sender, output_receiver)))
        }),
    )
    .ok();

    client_thread.join().unwrap();
}
