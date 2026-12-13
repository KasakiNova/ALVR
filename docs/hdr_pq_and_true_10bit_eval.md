# HDR PQ 对齐与 PC SDR 真 10-bit 评估

## 1. 核心结论

- **HDR 切片已经打通真 10-bit 编解码与 GLES 高精度提交。** Quest 2 上，EyeSplit2 和三条带 SBS 均为 P010 → NVENC HEVC Main 10（BT.2020 NCL／ST.2084／full）→ `OMX.qcom.video.decoder.hevc` → highp OES → `RGBA16F` staging 和 swapchain。HDR 和 SDR 同 PID 会话分别实际选择 `REC2020` 与 `REC709`。
- **90 Hz USB NCM UDP 的 HDR 稳态 miss 为 SBS 3 `3/4200`（0.071%）、EyeSplit2 `10/4200`（0.238%）。** `VrApi App` 中位数 `5.89 / 5.47 ms`；SBS 的 Pass 1 elapsed 数字严重失真，不能据此启动 Wave 3。见 §3 的原始读数与限制。
- **没有观察到构成 Vulkan 迁移门槛的 GLES OES 范围或矩阵错误。** 码流和 HDR staging RGB 直接比对见 §3；Quest 2 的物理面板色深、峰值亮度及色度准确度不由 swapchain 枚举或系统截图证明。
- **SDR 真 10-bit 推荐方案 A + 客户端选项 1**：线性高精度中间层 → 显式 sRGB 编码的 RGB10／ABGR10 → NVENC 10→10；头显优先验证 32 bpp RGB10 staging，保留 SDR8 swapchain，在最后量化前做 TPDF 抖动。本轮未修改 SDR 合成、FFE 或输出精度。

依据：[路线 A 评估](route_a_90hz_10bit_pass2_eval.md)、[EyeSplit2 计时与 FFR 复位报告](eyesplit2_pass2_and_ffr_reset_report.md)。本轮未改 FFR 复位、帧身份、组帧时限、性能采样实现、EGL 缓存/Fence、mDNS 或 swapchain teardown 次序。

## 2. HDR PQ 修复与链路实证

| 段 | 修复与核查 |
| --- | --- |
| Windows 合成与编码输入 | `FrameRender::Startup`、`FFR::Initialize` 保留 HDR 16F 合成/FFE。在 Windows HEVC Main10 HDR 路径，`FrameRender::RenderFrame` 做线性输入准备（硬件 sRGB SRV 不重复解码），`rgbtoyuv420.hlsl::Rec709ScRgbToRec2020Pq` 按 [Windows scRGB 80 cd/m² 参考白](https://learn.microsoft.com/en-us/windows/win32/direct3darticles/high-dynamic-range) 将线性 BT.709 转 BT.2020 与 ST.2084；Y 偏置为 0，UV 中性码为 512，full-range 10-bit 码舍入后放入 P010 的高 10 位。`rgbtoyuv420.cso` 随 HLSL 重编。既有 SDR 与旧 HDR shader 分支未改用 PQ。 |
| 切片与 VUI | `Win32SliceEncoderPool::EnsureSliceRingTextures`／`SubmitFrame` 按源格式申请和复制 P010，YUV 4:2:0 矩形遵循偶数边界。`VideoEncoderNVENC::FillEncodeConfig` 用显式 Main10 profile、10-bit P010 输入和 10-bit 输出，VUI `9/9/16`、`videoFullRangeFlag=1`。SDR 仍为 BT.709／sRGB／full；HEVC SDR 的 8→10 路径没有被伪装成 10→10。Windows 其他可选编码后端同步 PQ VUI 决策，避免 P010 回退编码器写入旧 transfer；本次实机只验证 NVENC。 |
| 协商 | `server_core/src/connection.rs`、`packets/src/lib.rs::NegotiatedStreamingConfigExt` 使用现有扩展 JSON 传 `hdr_pq`，至少需要 Windows、HEVC、HDR、10-bit；缺键按旧模式处理。旧客户端并不具备本次的 PQ 解码显示变换，不能把新服务器的 PQ HDR 宣称为已验证的混版本能力。 |
| 运行时色域 | `client_openxr/src/lib.rs` 创建 XR session 后枚举并缓存 `XR_FB_color_space` 列表。`graphics.rs::set_session_color_space` 只尝试已枚举的值；HDR 依次 REC2020、P3、QUEST、REC709，SDR 首选 REC709，无可用扩展/值时不盲设。`stream.rs::StreamContext::new` 按每会话应用，退出 stream 后在 lobby 显式复位 SDR。 |
| 解码与 GLES | `client_core/src/video_decoder/android.rs` 日志记录实际 codec、`raw_std/raw_range/raw_transfer` 和硬件缓冲格式。HDR 两个 staging 路径禁用 SDR 拉伸，切片 shader 保持 highp／OES mode 0；`staging_fragment.glsl` 的单流 PQ 路径不在 PQ 码值域套旧 sRGB 变换。`graphics/src/stream.rs` 独立确保 PQ staging 为线性格式的 FP16 容器（内容仍是 PQ 码）；`stream.wgsl::pq_to_display_linear` 只解一次 PQ，再按实际选择色域转换。`srgb_correction=false encoding_gamma=0` 禁用旧 sRGB/gamma 路径，目标本机为非 sRGB `RGBA16F`。 |

**实际 `ffprobe`**：分别抓每布局的 slice 0，180 包（90 Hz 约 2 s）。

```text
ffprobe -v error -f hevc -count_packets -show_streams <slice0.h265>
                 width  height  profile  pix_fmt       primaries  matrix    transfer        range  packets
EyeSplit2        1280   1216    Main 10  yuv420p10le   bt2020     bt2020nc  smpte2084       pc     180
SBS 3            2560    416    Main 10  yuv420p10le   bt2020     bt2020nc  smpte2084       pc     180
SBS 3 SDR 对照   2560    416    Main     yuvj420p      bt709      bt709     iec61966-2-1    pc     180
```

NVENC 日志 `P010 input, Main 10, BT.2020 NCL / ST.2084 / full range`；切片池进入 `zero-double-copy direct slice input`，无 P010 → 8-bit 回退。Quest 正式 APK 短测及长测共同证实：

```text
[stream-color] runtime_color_spaces=[UNMANAGED, REC2020, REC709, RIFT_CV1, RIFT_S, QUEST, P3, ADOBE_RGB]
[stream-color] phase=stream requested=REC2020 actual=Some(REC2020)
[stream-color] pq_gamut=Some(Rec2020) staging_gl_format=0x881a swapchain_gl_format=0x881a srgb_correction=false encoding_gamma=0
[stream-color] slice_staging=highp hdr=true oes_range_mode=0
[slice-stream] ... codec=OMX.qcom.video.decoder.hevc ...
[slice-stream] ... raw_std=Some(6) raw_range=Some(1) raw_transfer=Some(6) hwbuf_format=__Unknown(2141391881) effective_fix_limited_range=false ...
[stream-color] phase=lobby_reset requested=REC709 actual=Some(REC709)
```

`0x881a` 为 `GL_RGBA16F`；`0x8c43` 为 `GL_SRGB8_ALPHA8`。Quest 实际只有前者作为本轮选用的 XR 高精度格式，枚举未见 `0x8059 GL_RGB10_A2`。`2141391881 = 0x7fa30c09` 是 Qualcomm 分配器的 OEM 枚举，不能据此宣称解码输出 AHardwareBuffer 是 Android 公开 P010 布局。两种布局均有 `raw_std=6 / range=1 / transfer=6` 输出记录；SDR 回切为 `1 / 1 / 2`。输入 P010 和码流位深分别由 NVENC 与 SPS 取证。

### 同 PID 色域与资源复位

应用 PID 全程 **27422**；保持应用进程，PC 按会话重开。EGL 单位 KiB；在 active 测性能，在 teardown 后比较资源基线。

| 次序 | 实际色域 / staging、XR GL 格式 | EGL active → stopped | self FD started → network_stopped → xr_stopped |
| --- | --- | ---: | ---: |
| SBS 3 SDR before | REC709 / `0x8c43` | 236,152 → 107,400 | 349 → 218 → 220 |
| SBS 3 HDR | REC2020 / `0x881a` | 313,200 → 107,400 | 343 → 218 → 220 |
| SBS 3 SDR after | REC709 / `0x8c43` | 241,068 → 107,400 | 349 → 218 → 220 |
| EyeSplit2 HDR | REC2020 / `0x881a` | 315,644 → 107,400 | 294 → 218 → 220 |

四次退出都明确下发并接受 REC709；active 增量是 FP16 会话资源，未观察到 teardown 后累积。结论限于本次往返，不是任意工作负载的长期泄漏保证。

## 3. 90 Hz USB NCM 性能与画质

Quest 2／RTX 4060 Laptop、90 Hz、固定 30 Mbps、HEVC、`2560×1216` post-FFE、`StrictAtomic`、FFR OFF。PC `UsbNcm Host Device` 与 Quest `usb0` 之间的 TCP 控制为 `fe80::3be:205e:12f3:8673%6` → `fe80::78ca:284d:434f:2b4%6:9944`，Quest UDP 为 `%usb0:9944` ← PC `:9943`；`wlan0` 保留给无线 ADB，并不承载视频。每组丢前 3 个 300 帧窗，其余取各窗 P95 的中位数；PC 数字是每帧取三片（或双眼）最大 `copy→encode` 后做窗口 P50/P95，PC 和 Quest 的窗口不是逐帧同步。

| 组 | 稳态窗 | miss / poll | Pass 1 / 2 P95 读数 µs | staging / submit CPU P95 µs | VrApi App 中位 ms | PC copy→encode P50/P95 µs | Quest USB / WLAN RX B |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SBS 3 SDR before | 5 | 4 / 1500 (0.267%) | 14,675† / 48,041† | 519 / 694 | 5.66 | 6,515 / 7,039 | 72,529,036 / 28,822 |
| SBS 3 HDR Main10 | 14 | 3 / 4200 (0.071%) | 53,472† / 4,457 | 530 / 690.5 | 5.89 | 5,585 / 6,021 | 119,030,121 / 58,196 |
| SBS 3 SDR after | 5 | 47 / 1500 (3.133%) | 14,619† / 47,858† | 504 / 675 | 5.62 | 5,849.5 / 6,951 | 75,093,078 / 24,122 |
| EyeSplit2 HDR Main10 | 14 | 10 / 4200 (0.238%) | 809 / 4,891 | 459 / 1,087.5 | 5.47 | 6,083 / 6,399 | 163,854,279 / 60,822 |

† `GL_EXT_disjoint_timer_query` 的 elapsed 表观读数，不是该 Pass 的 shader 执行时间。HDR SBS Pass 1 高值亦出现在**无 PC 探针**的正式短测（稳态后三窗 P95 `53,739 / 54,037 / 53,983 µs`，同窗展开 `300/300` 个 Pass 2 样本，P95 `4,479 / 4,541 / 4,509 µs`）。约 53 ms 与 90 Hz 完整帧数和 `VrApi App` 不自洽；不把两列相加，也不将其定性为 HDR 的真实 GPU 开销。EyeSplit2 的历史计量异常见[前序报告](eyesplit2_pass2_and_ffr_reset_report.md)。本轮不再改变计时边界；判断 shader 真实成本需要 GPU 时间戳/轨迹的独立对照。

两组 HDR 保留窗内 cache misses/evictions 和 `acq_err / rel_err / max_images_acquired_errs` 均为 0；`acq_waited=0`（没有验证 pending acquire fence 分支）。两组 partial 均为 0。SDR after 的 47 次 miss 中 40 次集中在一个 300 帧窗，另有 3 次 cache miss；没有证据将这一窗归因于色域复位，也不拿它证明 HDR 更稳。

### 画质检查方法与解释

- 两张 `screencap` 都包含非黑色双眼 SteamVR 场景（3664×1920），所以本机这次没有复现“所有 HDR/FP16 截图都黑”的说法。最初校准探针没有把目标图成功送入画面，这两张截图不当作灰阶或色带样本；路线 A 的黑屏原因仍未证实。
- 从同一轮稳定的 HDR SBS 3 场景取三路 Main 10 裸流，FFmpeg 解码 Y′CbCr，以 BT.2020 NCL full-range 换算为 PQ R′G′B′；与 Quest Pass 1 `RGBA16F` 在相同画面坐标的单次读回比对。在不跨边缘的示例点，软件 `(0.4790,0.4790,0.4790)`、`(0.1787,0.1560,0.2933)`、`(0.1989,0.1449,0.2812)`，Quest 分别为 `(0.4790,0.4802,0.4790)`、`(0.1772,0.1565,0.2932)`、`(0.1989,0.1448,0.2810)`；读回 `gl_error=0x0`。软件/设备帧和 chroma tap 非逐像素锁定，移动边缘不用于误差上界。这个对照不支持“驱动固定套用 SDR 矩阵或范围”的假设。
- 另用专用 PC 校准构建将静态图拷入 FFE 之后、HDR RGB→P010 之前的纹理；同布局分别走 SDR8 和 HDR Main10，Quest 探针只在稳定完整帧取样一次。灰块结果为每块 `R≈G≈B` 的归一化值；HDR 参考值由 sRGB EOTF、scRGB 80 cd/m² 和 ST.2084 计算。SDR 行是 sRGB RT 储存码，包含现有颜色补偿，不能直接与 PQ 码比较绝对亮度。

| 采样 | 输入 | Quest staging 样本（按输入顺序） |
| --- | --- | --- |
| SDR `SRGB8_ALPHA8` | `0 / 16 / 235 / 255` | `0 / 0.27843 / 0.96471 / 1.00000`，四块可分 |
| HDR `RGBA16F` | 同一组灰块，PQ 参考 `0 / 0.10963 / 0.46767 / 0.48586` | `0 / 0.10944 / 0.46704 / 0.48560`，四块可分 |
| HDR `RGBA16F` | `80 / 160 / 400 / 1000 cd/m²`，PQ 参考 `0.48586 / 0.55596 / 0.65258 / 0.75183` | `0.48560 / 0.55615 / 0.65283 / 0.75146`，高光未在 OES 被截平 |
| 暗场 `0–40`，同一眼三行 | 对比 staging 每行实际离散的 G 值 | SDR **39**，HDR **158**；不是面板可见灰级数，也不等价于 OES 有效位深的独立测量 |

HDR 暗场参考四点 `0.06762 / 0.10636 / 0.13751 / 0.16557`，实际 `0.06744 / 0.10651 / 0.13782 / 0.16516`；灰块、高光和暗场所选样本最大误差小于 `0.00064` PQ，约 `0.65` 个 10-bit LSB。黑块峰值通道为 `2.98e-7`。两组 `gl_error=0x0`，彩块和中性灰符合 BT.2020 转换的通道顺序。SDR 校准系统截图可见双眼灰块、原色和暗场；HDR 校准流在 SteamVR 重启间隙完成了 staging 读回，未获得同图有效系统截图。故结论是 **GLES 外部纹理未观察到固定矩阵错配、暗阶范围截断或退回 SDR 级数**，不是对合成器、物理屏亮度或肉眼色带的标定，也不是所有 Adreno 版本的兼容性承诺。

## 4. PC SDR 真 10-bit：只读工程评估

### 精度账本

| 段 | 当前 SDR 10-bit | 最小升级目标 |
| --- | --- | --- |
| `OvrDirectModeComponent::CreateSwapTextureSet` / `SubmitLayer` | `CreateSwapTextureSet` 使用应用的 `nFormat` 创建共享纹理；`SubmitLayer` 提交句柄和 pose，不把格式当作 transfer metadata。`R8G8B8A8/B8G8R8A8`（UNORM 或 SRGB）是需支持的 8-bit 路径；`R10G10B10A2_UNORM` 和 `R16G16B16A16_FLOAT` 可被传入，但本轮不是应用格式普查，也不能仅凭 DXGI 枚举推断应用线性、sRGB 或 PQ。 | 保留源格式及 SRV。硬件 `_SRGB` 采样只解码一次；普通 UNORM 的现有解释按测试图验证。10-bit float/packed 上游样本需有明确范围/transfer 边界。 |
| `FrameRender::Startup` / `RenderFrame`、`FrameRender.fx`，`FFR::Initialize` / `Render` | SDR composition、色彩校正 RT 和 FFE RT 最终都落在 `R8G8B8A8_UNORM_SRGB`；多次重采样、混合与校色后产生的分数结果会再次量化。 | 即使源是 8-bit，混合、线性采样、FFE 或校色都会产生新的中间值；保留这些值可减轻新增 banding，但不能恢复源图中已量化成同一码值的区域。不要直接选线性 10-bit UNORM 存暗场：在 sRGB 阴影区它的等效码步可能比原 sRGB8 更粗。 |
| `Win32SliceEncoderPool::EnsureSliceRingTextures` / `SubmitFrame`、`VideoEncoderNVENC::AcquireDirectSliceInputTarget` / `FillEncodeConfig` | 切片继承源格式，GPU 子区复制；SDR NVENC ABGR 为 8-bit，Main 10 是 8→10。注册格式兼容只允许同格式或 RGBA8/BGRA8 各自的 typed/typeless 家族。 | 让最终 encoder surface 和注册目标的 DXGI 枚举严格一致。HEVC Main10 的 `inputBitDepth` 和 `outputBitDepth` 都是 10，码流 SDR 保留 BT.709、full、sRGB。 |
| Android `ImageReader` / `samplerExternalOES` → `StagingRenderer` → `StreamRenderer` | SDR `GL_SRGB8_ALPHA8` staging 与 XR 目标是两个 8-bit 量化点。Quest 2 的 SDR mode 3 是现有完整色阶行为的一部分；不能把 HDR mode 0 或旧的 8-bit 补偿常数自动推成 10-bit 私有格式的正确解。 | 先单独确认实际解码 buffer、OES range、10-bit 阴影离散级数；避免在最终 dithering 前已经丢掉精度。 |

### PC 方案 A / B

| 项 | A：高精度中间层 → RGB10 / ABGR10 | B：高精度中间层 → SDR P010 |
| --- | --- | --- |
| 最小改动 | `FrameRender.cpp::Startup` 让 SDR 10-bit 合成、校色采用线性 float16（其他 SDR 不变）；`FFR.cpp::Initialize` 选 10-bit 输出，在线性 FFE 的终点写一次显式 `linear→sRGB`。需改 `compress_axis_aligned` 和启用时的 nonlinear 变体；无 FFE 时在合成/校色后加同一 RGB10 输出 pass。`DXGI_FORMAT_R10G10B10A2_UNORM` **没有** `_SRGB` RTV/SRV 变体，不能把现有 sRGB8 的自动写入/自动采样当作仍然生效。不要在 2-bit alpha 的 packed RT 上做场景混合；只作最终不透明传输表面。 | `FrameRender.cpp::Startup` 及 `FFR.cpp::Initialize` 仍需线性 float16；将 `rgbtoyuv420.hlsl` / `.cso` 的 HDR-only 转换拓展到 SDR10 分支，先明确 `linear→sRGB`，再用 BT.709 的 `Kr=.2126,Kb=.0722` 写 full 10-bit YUV；UV 居中 512、10-bit 位对齐并保证奇偶边界。保持 BT.709/IEC61966-2-1；不要误走 PQ OETF 或 limited offset。 |
| NVENC / 切片 | `VideoEncoderNVENC::Initialize` 选 `NV_ENC_BUFFER_FORMAT_ABGR10`。`NvEncoderD3D11.cpp::GetD3D11Format` 已把 ABGR10 映射到 `R10G10B10A2_UNORM`，`RegisterInputResources` 沿用 DirectX 类型，`FillEncodeConfig` 已识别 10-bit RGB 格式并可设 Main10；切片同格式直接，通常无需改 `alvr-modules`。SDK 13 定义支持该路径；仍需对目标 GPU 查询该 codec 的 `nvEncGetInputFormats` 与 10-bit caps，再验证真正的 D3D11 注册、颜色通道顺序与 SPS。 | `Initialize` 选 `NV_ENC_BUFFER_FORMAT_YUV420_10BIT`；`GetD3D11Format` 已是 P010。切片池已有 P010 even chroma 和 direct input，核对 `left/top/right/bottom`、`CropRect`、VUI 及 odd crop；不新增平台依赖。这条路显式掌控矩阵、UV 采样与量化，避免对 NVENC RGB→YUV 矩阵实现作假设。 |
| 带宽 / GPU | 最终源及直拷贝 4 B/px，和 RGBA8 一样；合成/校色/可能含 FFE 的线性 float 中转 8 B/px。可把终端转移函数折入 FFE shader；NVENC RGB→YUV 额外 GPU 成本必须真测。 | 最终 P010 平均 3 B/px，切片 payload 纹理字节比 ABGR10 少 25%；增加显式 YUV pass 和两个 plane 写入。相同 30 Mbps 码率时，NCM 网络吞吐不会因此降低 25%。 |
| 规模（设计估计） | PC 约 90–150 行，另有 shader 字节码重编；2–4 工程日含 NVENC capability、无 FFE 和画质验证。 | PC 约 120–200 行，3–6 工程日含 YUV 两 plane、矩阵、平面 chroma 边界与两布局验证。两方案均不包括其他 encoder 后端全面推广。 |

**首选 A（明确限定 Windows/NVENC HEVC Main10），B 作为同场景备选。** A 利用已存在的 ABGR10 D3D11 映射与直拷贝；先过 `nvEncGetInputFormats`、暗阶和 RGB 通道顺序门槛。如果驱动不接受 ABGR10、RGB→YUV 的 full-range/矩阵对不齐，或实测 `copy → encode` / FFE+encode 总成本更差，再选 B。没有修改或启用 SDR 的这些管线。

### Quest 接收端选项

| 选项 | 文件与函数 | 预算和验证门槛 |
| --- | --- | --- |
| 1：HDR-无关的 SDR 32 bpp staging + SDR8 输出 | 在 `graphics/src/lib.rs::gl_format_to_wgpu`、`graphics/src/stream.rs::StreamRenderer::new` 支持独立 staging `GL_RGB10_A2 → Rgb10a2Unorm`，需 GLES render/filter/blend 实测；`staging.rs` 只为确认的 SDR Main10 variant 保留 highp，原 SDR8 不动。`stream.wgsl::fragment_main` 仅在最终 SDR8 量化前做三角抖动（两个独立均匀噪声之差、静态像素种子、±1 个 8-bit LSB、零均值，灰阶使用同一噪声避免彩噪）。对 sRGB attachment 在 **sRGB 码值域** 加噪，再回到线性让硬件只做一次 sRGB 写入；不要硬套常数线性阈值。保留现有 8-bit staging 的变体作对照，不认为仅加抖动能恢复被 staging 丢掉的等级。 | 32 bpp 与当前 staging/输出相同，理论纹理读写 B/px 不增加；tiler、blend 吞吐与黑位噪声仍须测。最终 SDR8，称为“8-bit 呈现的高精度解码/重建”，不能叫全端 10-bit。增量约 50–100 行，另加测量与平台分支。 |
| 2：全端高精度 | `client_openxr/src/graphics.rs::swapchain_format` 按 SDP/能力为 SDR 10-bit 枚举单独候选；`graphics/src/lib.rs::choose_swapchain_format` / `create_gl_swapchain` 与 `StreamRenderer::new` 分离 staging 及 XR 目标的 sRGB/linear 语义。若 XR 提供 RGB10_A2 才考虑端到端 packed；本机 **枚举不到 `0x8059 GL_RGB10_A2`，但有 `0x881a GL_RGBA16F`**，10-bit 能力的 staging 与 XR 枚举是两回事。XR 的 float16 输出代表高精度提交，仍不能证明面板原生 10-bit。 | 基准每眼 `1280×1216` staging，双眼 **11.875→23.75 MiB**；每对 `2144×2336` XR 图像 **38.21→76.42 MiB**（再乘每眼 swapchain 图像数）。都是未压缩理论值，不是 EGL mtrack 的预测；测 Pass 1 / 2、FD 与 EGL mtrack。仅在选项 1 留下可见色带且预算允许时运行。 |

**首选 A + 选项 1**：32 bpp staging 首先尝试 `RGB10_A2`，SDR8 swapchain 只在输出量化前加可开关的 TPDF。先在同 Quest 2、同内容、90 Hz NCM、同 30 Mbps 与布局、同 FFR OFF 条件下，按一步一变量顺序对照：① 当前 8→10 vs PC 10→10（GPU 端抓码与 SPS、`copy→encode`、PC 预处理）；② 相同 10→10 只切 staging RGBA8/RGB10_A2；③ 同 staging 只切 dither；④ 同 10-bit staging 输出 SDR8 对比 XR RGBA16F。每组剔除前三窗、保留至少 15×300 帧；报告 `deadline_miss`、同眼各 Pass 及 EGL mtrack。因为 EyeSplit2 的逐布局 elapsed query 已知有边界效应，另报同组 `VrApi App` 和 shader 设置，不直接把两个 Pass 的 P95 相加当作帧耗时。

暗场用**连续线性 16F 源**转换成 0–40 的等效 sRGB 码域取样（与 8-bit 阶梯源分开）；两个眼分别取内区与 feather 跨缝区域。按位置对 8–16 行求中位数，报告有效单调灰级数、最长平台像素数、反向跃阶数量（滤掉 ≤0.5 LSB 抖动）、黑位偏差、灰阶 RGB spread、255 白阶偏差；另报 dither 开启后的空间噪声标准差和连续帧稳定度。源、解码裸面、staging 读回及显示截图不能混在同一张图上计算阈值。建议先用“灰级数提升、最长平台缩短、0/16 可分且黑位不抬升、无新增 seam/V 轴回归”，再根据已观察噪声与设备稳定性设定发布阈值。

## 5. 构建检查、SHA-256 与环境复原

基线 HEAD `bcdc6f54a49548e705b67bb9c164b5850f827aae`，加本报告所列未提交正式改动；`alvr-modules` HEAD `dddb7fe67ade`。RTX 4060 Laptop，驱动 `610.88`。临时校准图、抓包和显存读回只存在于测试构建，未留在正式源码；`alvr-modules` 无改动。

| 检查 | 结果 |
| --- | --- |
| Windows `cargo check --locked --release -p alvr_client_openxr -p alvr_server_openvr`，默认及 `--no-default-features` | 两组通过（默认包含 `slice-stream-gpl`） |
| Android `cargo check --locked --release -p alvr_client_openxr --target aarch64-linux-android`，默认及 `--no-default-features` | 两组通过 |
| `cargo test --locked -p alvr_client_openxr -p alvr_graphics -p alvr_packets --lib` | 22 通过，含色域枚举/回切决策、PQ 协商兼容默认值和排除双 transfer |
| `cargo test --locked --manifest-path alvr-modules/Cargo.toml -p alvr_slice_stream --test assembler_tests --test bitrate_idr_protocol_tests` | 21 通过 |
| Windows 完整 DLL Release 构建、NDK Quest APK Release 打包 | 通过 |

| 产物 | SHA-256 |
| --- | --- |
| 正式 PC DLL（无探针，最终部署） | `f02ca23804f7f6932c380f219475769bc4d29953d52c2bea06f39b027d2ad832` |
| 正式 Quest APK（长窗及最终部署；本地和设备 `base.apk` 一致） | `3fc2e2d5e7357e026a2da870a0cc2346a1f7ef0b439aed6c3281b0cb91bebd84` |
| 长窗 PC 抓流／耗时探针 DLL（`vrserver` 实际加载） | `bef2c0b3f488561ded8c78ab312d7467734f040c39867895b55d8cf25e9d6d8b` |
| 画质校准 PC DLL | `f6d9b4c963fb2229f53b331d25538bc5811fee5934c25c23ea142bdb0f4bbc25` |
| 画质探针 Quest APK（本地和设备一致） | `168d4757a9b4cdb49d6fc5e1074ef540d06e09fee36b04430ae1fc0006125830` |

**已恢复原设置并验证正常串流。** 原 `session_settings` 与快照逐字段相同：90 Hz、单流 H.264、30 Mbps，`enable_usb_ncm=true` 保持原值。将 Quest USB gadget 功能恢复为原空值后确认 `usb0 DOWN`；原受信客户端通过 WLAN 为 `Streaming`，Quest PID `21845` 的 `VrApi` 随后连续记录三条 `FPS=90/90`。`vrserver` PID `25688` 的实际加载模块 SHA 与表中正式 DLL 一致，设备 `base.apk` 与正式 APK 一致。短暂的 SteamVR 安全模式封锁在复原时已解除 ALVR 项；未用卡住/无帧的校准尝试充当有效测量。临时 `.h265`、校准 DLL 的部署副本和执行脚本已删除，正式源码及汇总报告保留。
