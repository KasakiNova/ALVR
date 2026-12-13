# SDR 真 10-bit：NVENC ABGR10、Quest RGB10_A2 与 TPDF 验收

## 1. 核心结论

RTX 4060 Laptop（驱动 610.88）**通过 D3D11 ABGR10 10→10 硬件门禁**。独立探针与实际切片编码池都产出符合 BT.709／sRGB／全范围信令的 HEVC Main 10；没有用 8→10 的 SPS 假证实 RGB10 输入。实际切片池报告 `zero-double-copy direct slice input`。

Quest 2 实测 `RGB10_A2` attachment 完整、双眼可采样和读回，继续向 `GL_SRGB8_ALPHA8` swapchain 交付；两个 staging 格式都是 32 bpp。`OMX.qcom.video.decoder.hevc` 虽报告全范围，实测 OES 仍按 10-bit studio swing 扩展：直接使用 mode 0 会挤掉 `0/16` 附近暗阶。正式代码因此只在 Quest 2 的 SDR10 下还原 `64–940` 范围；不把 SDR8 的 8-bit 常量用于 10-bit，也不改 HDR PQ 分支。

在 SBS 3 的固定暗场带，单独修正 OES 范围后右眼 **27→54 级，最长平坦平台 359→17 px**；左眼保持 **54 级 / 17 px**。更换 USB 3 端口后补齐有线双布局八臂校准和同 PID `SDR8 → SDR10 → HDR PQ → SDR8`，确认四个灰块可分、原色与 V 轴方向正确，SBS 缝区无可见 alpha 阶梯，退出资源无累积。

**TPDF 近黑保护已修复并在两种布局验证。** 初版在源图纯黑区约 27% 像素出现 1 LSB 绿色；新版不再对一个 RGB10 码以内的近黑整像素加噪，两种布局的双眼黑块恢复全零，暗坡未贴黑。

**短 USB 3 数据线与新接口组合通过 90 Hz 验收。** 旧组合在 USB 下行出现事务错误，随后 TCP 超时。新组合正式版 SDR8 连续 184.45 秒未断，SDR Main 10 八组均完成，合计 96/36,000（0.267%）miss。两项硬件同时改变，不能判定哪一个有故障。没有修改 ALVR 网络策略、驱动或系统参数。

**建议**：沿用新线和新接口。正式版真 10-bit + TPDF 在本场景可用，三条带 SBS 和 EyeSplit2 分别为 0.200% 和 0.378% miss。若优先保留 GPU 余量，测试配置 C（RGB10 staging、关闭 TPDF）值得优先考虑：两种布局 App 中位数都更低。当前正式版仍按原设计启用 TPDF；本次没有新增用户开关，也没有用这轮静态场景推断重负载游戏表现。

## 2. 实现与端到端格式证据

| 层 | 改动与约束 |
| --- | --- |
| 协商与能力门禁 | `server_core/src/connection.rs` 仅为 SDR、HEVC、客户端可接 10-bit、未强制软件编码的会话调用 Windows 驱动能力探针；使用配置的 DXGI 适配器。`ProbeNvencSdr10Bit` 查询 HEVC 输入枚举与 `NV_ENC_CAPS_SUPPORT_10BIT_ENCODE`，不支持则记录 legacy 8→10，且不发布 `sdr_10bit`。`VideoEncoderNVENC::Initialize` 在实际编码设备上再次查询；已协商为 RGB10 后若实际初始化失败，按既有错误通道退出，不把 RGB10 送给其他后端或冒充已成功。`NegotiatedStreamingConfigExt` 缺键默认为 `false`。 |
| PC 合成与 FFE | `FrameRender::Startup/RenderFrame` 的 SDR10 合成和校色均用线性 `R16G16B16A16_FLOAT`，避免在 2-bit alpha 上混合。硬件 `_SRGB` SRV 不重复解码；已有普通 SDR8 UNORM 和 SDR RGB10 UNORM 解释为有传递函数的 RGB，float 保持线性。`FFR.cpp` 在原 cbuffer padding 的 56 字节偏移传递 `packSdr10`，axis-aligned 和 nonlinear shader 都只在最终 RGB10 写入执行一次 sRGB OETF。无 FFE 由 `Sdr10Output.hlsl` 执行同一函数；`Sdr10Transfer.hlsli` clamp 到 `[0,1]`、alpha 固定 1。三个 Windows `.cso` 均用 FXC `ps_5_0` 重编（nonlinear 编译的 `-I` 为主仓库 `alvr_server/shader`）。 |
| 切片与 NVENC | `Win32SliceEncoderPool::TryInitializeBackendForSlices` 为已协商 SDR10 仅选 NVENC，普通会话仍走原后端顺序；纹理直拷、worker、帧身份和反馈未改。`NvEncoderD3D11` 原映射为 ABGR10 → DXGI 枚举 `24`，`FillEncodeConfig` 复用已有 ABGR10 输入位深、HEVC Main10 和 SDR VUI 逻辑。 |
| GLES／OpenXR | `gl_format_to_wgpu` 映射 `RGB10_A2` 为 `Rgb10a2Unorm`，`StreamRenderer::new` 对 packed FBO 做一次性能力检查并保留 SDR8 staging fallback，swapchain 独立。切片 alpha 权重仍在 shader 里乘到 RGB，混合实际为 **`GL_ONE, GL_ONE`**，不使用 `GL_SRC_ALPHA` 或 `GL_DST_ALPHA`，因此 2-bit destination alpha 不参与颜色羽化。HDR 与 SDR10 走 highp，既有 SDR8 方案不变。 |
| Pass 2 | `stream.wgsl` 对 RGB10 staging 走显式 video sRGB EOTF；既有 SDR8 staging 的硬件 sRGB 读取只撤销 Pass 1 attachment 的编码，之后仍按原路径执行 video EOTF。TPDF 仅在协商 SDR10 且输出为 `GL_SRGB8_ALPHA8` 时启用：两次由静态像素哈希导出的均匀样本之差、±1 个 8-bit LSB、RGB 共用噪声，保护纯黑通道，逆变换回线性，交给 sRGB attachment 量化。HDR、原 SDR8、非 sRGB swapchain 都不启用。 |

### PC：驱动枚举、D3D11 注册与实际码流

使用仓库锁定的 NVENC 头文件与 `NvEncoderD3D11` 封装，直接向目标硬件的 RGB10 注册纹理写校准图，90 Hz 编码 180 包：

```text
adapter=NVIDIA GeForce RTX 4060 Laptop GPU
ABGR10=1 cap_query_success=1 SUPPORT_10BIT_ENCODE=1
nvEncInitializeEncoder + D3D11 nvEncRegisterResource OK
input_dxgi=24 width=1280 height=416
packets=180
```

```text
ffprobe -v error -f hevc -count_packets -show_streams <slice0.h265>
profile=Main 10
pix_fmt=yuv420p10le
color_primaries=bt709
color_space=bt709
color_transfer=iec61966-2-1
color_range=pc
nb_read_packets=180
```

两类裸流均查到上述 `ffprobe` 字段；实际 SBS slice 0 为 `2560×416`。独立探针的 0/16/235/255 等效码转换后，解码 Y′ 为 `0/64/943/1023`，U/V 恒为 `512/512`。红绿蓝三块按 BT.709 全范围反推 RGB10（舍入）为 `(1022,0,0)`、`(0,1024,1)`、`(0,0,1022)`，其中 1024 是反推计算的 1 LSB 舍入误差。160 级跨度的输入坡度解码有 161 个 Y′ 值。没有通道互换或 studio-range 编码；此处验证的是 NVENC 转换，不是 Quest OES。

### Quest：格式与范围

```text
[stream-color] RGB10_A2 framebuffer_status=0x8cd5 gl_error=0x0
[stream-color] sdr_10bit_staging=0x8059 fallback=false swapchain=0x8c43 dither=true
[slice-stream] ... codec=OMX.qcom.video.decoder.hevc ...
[slice-stream] ... raw_std=Some(1) raw_range=Some(1) raw_transfer=Some(2) hwbuf_format=__Unknown(2141391881) effective_fix_limited_range=false ...
```

`2141391881=0x7fa30c09` 是 Qualcomm 私有枚举，不能称为公开 Android P010。`effective_fix_limited_range=false` 指没有把明确标为 limited 的输入拉伸；Quest 的 mode 3 是逆向操作，用于还原 OES 暗中做的扩展。修正前同一静态校准图的 slice 裸流对照：

| 同坐标 PC Y′（10-bit） | 65 | 73 | 80 | 88 | 95 | 103 | 110 | 118 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Quest mode 0 staging G | 2 | 11 | 20 | 29 | 36 | 46 | 54 | 64 |

该斜率和偏移接近 `(Y′−64)×1023/876`，而非恒等。Stage 读回采样固定为 `GL_UNSIGNED_INT_2_10_10_10_REV`；OpenXR SDR8 读回为 `GL_UNSIGNED_BYTE`；这两次只在画质臂执行，未加入生产热路径。

## 3. 90 Hz USB NCM：分步性能与画质

固定条件：Quest 2、90 Hz、HEVC、30 Mbps、FFR OFF，EyeSplit2 和 SBS 3 均为 `2560×1216` post-FFE、`StrictAtomic`。端口实测：控制 TCP 为 PC `fe80::3be:205e:12f3:8673%6` ↔ Quest `fe80::78ca:284d:434f:2b4%usb0:9944`，视频 UDP 由 PC `:9943` 发给 Quest `:9944`。首轮 SDR10 动态烟测期间 `usb0` 收到 **14,001,453 B**、`wlan0` 仅 **10,624 B**。采样臂 A＝旧 PC 8→10＋sRGB8 staging，B＝真 PC 10→10＋sRGB8 staging，C＝10→10＋RGB10 staging／TPDF OFF，D＝同 C 仅开 TPDF。长窗每臂丢弃前 3 个 300 帧窗；PC `copy→encode` 取同帧最慢切片后按窗统计。Pass 1、Pass 2 的 P95 不相加。

### 最终验收：USB 下行事务错误与换线换口对照

旧组合追加两次正式版 HEVC SDR8、SBS 3、90 Hz、30 Mbps 复现，分别在第 22 和 30 窗后超时。Quest 的 `usb0` 只采 IPv6 TCP 9944 前 74 字节，分别 676、891 包，内核丢包均为 0。两次 Windows PktMon 在正常期也未采到包，不以空记录推断网卡没有发包。第二轮另用 [USB UCX HeadersBusTrace](https://learn.microsoft.com/en-us/windows-hardware/drivers/usbcon/how-to-capture-a-usb-event-trace) 采集无载荷的请求头。按设备、管道和 IRP 匹配事件 26/27；以持续大流量、传输长度及启停时间识别头显 NCM 上下行。没有抓到 PC 侧 TCP 序号，不能把某个 URB 直接指认为保活报文。

| 第二轮时刻 | 观测 |
| --- | --- |
| Quest 15:24:50.573779 | PC 端口 13457 发来的最后 19 B，seq=290989911；101 µs 后 Quest 回 ACK=290989930，之后只见上行和重传。第一轮同样在最后一个下行段后约 2 秒超时。 |
| PC 15:24:53.393698，约为 Quest 15:24:50.83 | USB OUT 首次返回 `0xC0000011`（`USBD_STATUS_XACT_ERROR`），请求 1,512 B、完成 0 B、历时 70 µs。最后一次成功完成在 56 µs 前。此后再无成功 OUT。 |
| Quest 15:24:50.778 至 51.050 之间 | `usb0` RX 停在 423,885,758 B，TX 继续增长。PC 首错之后 IN 仍成功 635 笔、849,484 B。 |
| Quest 15:24:52.574 / 52.828 | 客户端先报「连接超时。」，254 ms 后才记录 `USB NCM transport failed mid-session` 并请求重配。PC 15:24:55.453，128 笔积压 OUT 统一返回 `0xC0010000`（取消），其中 127 笔在首错后提交。 |

PC 到 Quest 的时差按双端采样估计为 −2.56 秒，最短 RTT 约 69 ms；跨端时序只取约数。首错早于超时约 **1.75 秒**。Windows 端 154,959 笔下行全部匹配，154,830 笔成功，其中 117,960 笔长度同为 1,512 B。最大请求 16,184 B，没有观察到 [微软 NCM #27](https://github.com/microsoft/NCM-Driver-for-Windows/issues/27) 所述超过 16 KiB 的块。按[微软状态码](https://learn.microsoft.com/en-us/previous-versions/windows/hardware/usb/ff539136(v=vs.85))与[错误恢复说明](https://learn.microsoft.com/en-us/windows-hardware/drivers/usbcon/how-to-recover-from-usb-pipe-errors)，证据定位到 **USB 下行事务失败后管道停发**，不是控制线程先超时导致初始停流，也不能据此区分线材、接口、主控或设备端问题。用延长保活掩盖下行停发没有依据。[脱敏 UCX 汇总](../agent_tmp/sdr10-gate/ncm-ucx/quest-ucx-summary.json)；[Quest 序号](../agent_tmp/sdr10-gate/ncm-ucx/quest.json)。

用户同时更换 USB 3 短线和接口。新组合仍为 SuperSpeed、Windows Ethernet 3 / ifIndex 6、3.8 Gbps。正式版 Quest PID 10395、vrserver PID 27704 连续观测 **184.45 s**，56 窗无重连；PC TX +415,244,601 B、Quest USB RX +414,270,576 B、WLAN RX +37,103 B。排除 3 窗预热后 92/15,900（0.579%）miss，App 5.60 ms，缓存 miss/eviction 和 fence 错误均为 0。此样本用于验证新物理组合，不混入下列编码 A/B。

### 最终验收：同 PID 的八组 Main 10 长窗

同一 Quest PID 8712，每组都重启 PC 编码进程。两个布局分别按 A→B→C→D 运行，同布局设置文件逐项相同。每组至少 19 个连续客户端窗口，统一取第 4 至 18 窗，共 4,500 poll，约 50 s；每组同期有 50 条 VrApi 样本，全部目标 90 Hz、Fov=0。PC 分别取第 4 至 18 个 300 帧聚合窗，不按帧强行对齐客户端。各组 CPU/GPU 列为窗口 P95 的中位数，PC 列为窗口 P50 / P95 的中位数，单位 µs。App 取 VrApi 中位数，EGL 为该组采集结束时活跃快照。`GL_TIME_ELAPSED_EXT` 受[查询边界影响](eyesplit2_pass2_and_ffr_reset_report.md)，尤其是 EyeSplit2，不能与 App 等同或将两列相加。

| 组 | miss / 4,500 | App ms | GPU MHz | EGL KiB | CPU staging / submit / xrEndFrame | GPU Pass 1 / 2 | PC 预处理 | PC 最慢片 copy→encode |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| EyeSplit2 A | 20 (0.444%) | 5.765 | 441 | 254,376 | 390 / 724 / 336 | 549 / 9726 | 94 / 170 | 6598 / 6973 |
| EyeSplit2 B | 7 (0.156%) | 5.755 | 441 | 251,152 | 416 / 787 / 355 | 552 / 9749 | 97 / 159 | 5843 / 6225 |
| EyeSplit2 C | 8 (0.178%) | 5.750 | 441 | 251,152 | 414 / 803 / 350 | 550 / 9724 | 97 / 167 | 5867 / 6174 |
| EyeSplit2 D | 17 (0.378%) | 6.490 | 587 | 254,376 | 417 / 799 / 343 | 459 / 9781 | 96 / 156 | 5971 / 6311 |
| SBS 3 A | 16 (0.356%) | 5.715 | 490 | 255,156 | 525 / 732 / 362 | 1472 / 3860 | 98 / 160 | 5067 / 5897 |
| SBS 3 B | 15 (0.333%) | 5.685 | 525 | 261,912 | 520 / 690 / 363 | 1473 / 3856 | 96 / 154 | 4938 / 5470 |
| SBS 3 C | 4 (0.089%) | 5.680 | 490 | 259,716 | 536 / 726 / 376 | 670 / 4852 | 97 / 160 | 4793 / 5375 |
| SBS 3 D | 9 (0.200%) | 6.890 | 587 | 259,716 | 518 / 693 / 364 | 566 / 6058 | 94 / 158 | 4996 / 5463 |

- **A→B，只改 PC 输入精度。** EyeSplit2、SBS 的 copy→encode P95 分别减少 748、427 µs，预处理 P95 未增加。App 变化分别为 −0.010、−0.030 ms。八组 slice 0 实际抓取各 180 包，ffprobe 均为 `Main 10 / yuv420p10le / pc / bt709 / iec61966-2-1 / bt709`（EyeSplit2 1280×1216；SBS 2560×416）。A 在日志中是 8→10；B/C/D 明确为 ABGR10 10→10。仅凭码流 profile 不能区分两种输入。
- **B→C，只改 staging。** 两布局 App 均仅差 −0.005 ms，EGL 分别相同和少 2,196 KiB。两种格式均 32 bpp；缓存条目也有变化，不能将活跃内存的小差值归因于格式本身。没有看到 16F 式翻倍。
- **C→D，只开 TPDF。** EyeSplit2 App +0.740 ms，SBS +1.210 ms；EGL 分别 +3,224 KiB、持平。GPU 频率中位数从 441 / 490 MHz 升至 587 MHz。以上是整应用在实际调频下的观察值，不是固定频率的着色器净开销。D 组 miss 高于 C，但每组仅一次、顺序固定，没有按因果归于 TPDF。Step 4 的 16F 上界不是必测项，本次未跑。

以下按组首尾核对同一 TCP 对端和 UDP 端点。PC `fe80::9804:6882:9da2:40c2%6` → Quest `fe80::78ca:284d:434f:2b4%usb0`；视频 UDP 9943→9944，控制 TCP 的 PC 端口见表，Quest 为 9944。字节增量覆盖连续采集首尾，不是截取的 15 窗码率。每组 `swapchain_wait` P50/P95/P99 均为 2/3/4 µs。

| 组 | TCP PC 端口 | PC TX / USB RX / WLAN RX，B | 完整 / 复用 | frame_poll_wait P50/P95/P99 µs | 缓存 hit / miss / 末窗条目 |
| --- | ---: | ---: | ---: | ---: | ---: |
| EyeSplit2 A | 10021 | 213798295 / 212796149 / 73257 | 4480 / 20 | 3 / 43 / 648 | 8959 / 1 / 27 |
| EyeSplit2 B | 59793 | 214651006 / 212583276 / 55980 | 4493 / 7 | 4 / 13 / 894 | 8986 / 0 / 26 |
| EyeSplit2 C | 20488 | 210254993 / 209579307 / 56551 | 4492 / 8 | 4 / 6 / 652 | 8984 / 0 / 26 |
| EyeSplit2 D | 8893 | 213694096 / 213837383 / 51225 | 4483 / 17 | 4 / 7 / 595 | 8966 / 0 / 27 |
| SBS 3 A | 49479 | 152375272 / 152223714 / 53753 | 4484 / 16 | 4 / 5 / 469 | 13452 / 0 / 39 |
| SBS 3 B | 44547 | 158530354 / 159815738 / 56483 | 4485 / 15 | 4 / 5 / 206 | 13453 / 2 / 42 |
| SBS 3 C | 34395 | 154816652 / 154778131 / 55854 | 4496 / 4 | 4 / 5 / 339 | 13488 / 0 / 41 |
| SBS 3 D | 21865 | 161007976 / 162407444 / 56461 | 4491 / 9 | 4 / 5 / 510 | 13471 / 2 / 41 |

总计 35,904 完整、96 复用、0 partial；缓存 89,759 hit、5 miss、0 eviction、0 invalidation。`acq_waited / acq_err / rel_err / max_images_acquired_errs` 均为 0。没有跨连接拼接。设置 30 Mbps 不代表实际发满，两布局的 USB 接收量不同，不把跨布局差值解释为纯渲染成本。[逐组原始汇总](../agent_tmp/sdr10-gate/ncm-short/results.json)；[连接与双端流量记录](../agent_tmp/sdr10-gate/ncm-short/matrix.jsonl)。以下各小节保留此前短窗、诊断和画质验证历史，不参与本表统计。

### 初轮诊断样本：范围修正前，不能代替最终单变量矩阵

SBS 3 的 10→10／TPDF ON 烟测只有三个 300 帧窗；后两窗均为 `0/300` miss，CPU staging／submit P95 中位分别 **446.5 / 562 µs**，Pass 1／2 表观 P95 **0.567 / 6.449 ms**。开始的首窗有 2 次 miss，没有按三窗预热后称其稳态。首个 legacy 动态臂只产出六窗，最后一窗 **54/300** miss 后收到 TCP `Connection reset by peer`；不当成 ≥15 窗对照或归咎于编码格式。

FP16 源图包含连续暗场、原色、灰块和箭头。以下为**修正前 mode 0 对照**，用于暴露裁切，不能解释为最终增益。取每眼 staging `x=250..949` 与 11 行（`y=177..187`）的 G 中位数；相邻反向降幅门槛 `>0.5` 个 8-bit LSB。保留右眼暗场被裁切影响，不假定两眼相同。

| 布局 | 流程 | 离散级数 左／右 | 最长平台 左／右（px） | 反向跃阶 左／右 |
| --- | --- | ---: | ---: | ---: |
| SBS 3 | 初轮 A：legacy 8→10／sRGB8 | 28 / 14 | 54 / 341 | 15 / 4 |
| SBS 3 | 初轮 C：10→10／RGB10／mode 0 | 54 / 27 | 17 / 359 | 0 / 0 |
| EyeSplit2 | 初轮 A：legacy 8→10／sRGB8 | 17 / 10 | 54 / 341 | 2 / 2 |
| EyeSplit2 | 初轮 C：10→10／RGB10／mode 0 | 54 / 27 | 15 / 359 | 0 / 0 |

初轮 C/D 的双眼 RGB10 staging 和 SDR8 swapchain GL 读回皆 `gl_error=0`；两布局原色块顺序为 R→G→B。TPDF 按设计只改变 Pass 2；在 SBS 左眼一块选定的灰区（24×24 个目标像素），样本 G 空间标准差为 **0 → 0.510** 个 8-bit LSB，OFF/ON 各自连续两帧 RGB 都是 **0/576** 像素改变。该统计是固定小块的空间／时间证据，不能代替整帧噪声评估。

### 范围修正后（SBS 3、TPDF OFF；此臂实际走 WLAN）

Quest 出现 NCM 发现超时并回退 WLAN：服务器记载 `USB NCM did not become ready after 12.2s ... allowing Wi-Fi fallback`，会话名是 `2182.client.local.`（非 `client.wired`），设备控制 socket 为 `192.168.137.41:9944` ↔ `192.168.137.1`。该臂只用于静态像素／范围取证，不并入 NCM 性能。`full_range_oes_mode=3`，六份 staging / XR readback 都记录 `gl_error=0x0`。

- 同一图、同样的 11 行暗场区域：mode 0→3，左眼 **54→54** 个离散灰级、最长平台 **17→17 px**；右眼 **27→54**、**359→17 px**；两眼均无超过 0.5 个 8-bit LSB 的反向跃阶。与初轮 legacy 比较为 `28/14→54/54` 级、`54/341→17/17 px`，是 **PC 输入精度＋staging＋范围修正**的合并差异，不作为单步骤收益。
- `0/16/235/255` 四块，两眼 RGB10 中位数同为 `(0,1,0)`、`(61,65,61)`、`(938,941,937)`、`(1018,1021,1017)`。黑块最高 1 个 10-bit 码（0.25 个 8-bit LSB），灰块最大通道 spread 4 码。mode 0 时前两块 G 为 `0/1`，后两块 G 均为 `1023`；mode 3 恢复可分性。
- 在两个 SBS 羽化中心（staging 行 `405`、`811`）取每缝 12 行、`x=256`，左眼固定灰块 G 为 `64–65`，右眼黑块为 `1`。这一窄带读回未发现固定硬线或 2-bit alpha 阶梯；不把单列采样推广成任意图像的全缝证明。原色顺序有读回证据；没有完成箭头朝向与运动接缝的独立判定。

### 历史：首次长窗状态（已由本节最终验收取代）

| 步骤 | SBS 3 | EyeSplit2 |
| --- | --- | --- |
| 1：只换 PC 输入 8→10 / 10→10 | ABGR10 硬件与实流确认；A 只得六窗，B 无合格 NCM 长窗 | 只有校准会话，未取得 ≥15 窗 |
| 2：同 10→10 只换 staging | 确认 RGB10 FBO 完整、GL 零错误、静态缝读回正常；无合格长窗 B/C | RGB10 FBO 和无错误读回已确认；范围修正后尚无该布局的有效像素采样或长窗 |
| 3：同 packed staging 只换 TPDF | 初轮静态 OFF/ON 已采到；范围修正后没有 NCM C/D 对照 | 初轮静态 OFF/ON 已采到；没有最终 NCM 对照 |
| 可选 4：RGBA16F swapchain | 未运行 | 未运行 |

首轮 SBS 10→10 烟测的后两窗 `evictions/acq_err/rel_err/max_images_acquired_errs` 均为 0。因最终动态矩阵不成立，不给 PC 预处理／`copy→encode`、`VrApi App`、GPU 或 cache 的长窗 A/B 差值。TPDF 已有短测，不能签核 90 Hz 帧预算。

### ADB 恢复后的 NCM 复跑

重新确认视频 UDP 和控制 TCP 都经 NCM：Windows 控制连接为 `[fe80::a6ae:b2f2:f796:b46d%6]` → `[fe80::78ca:284d:434f:2b4%6]:9944`；Quest `usb0` 地址为同一 `fe80::78ca:284d:434f:2b4`，UDP `:9944` 的对端为主机 `[fe80::a6ae:b2f2:f796:b46d]:9943`。Quest 的 shell `ss` 因权限不可打印 scope 名，但返回了完整 socket 元组，且本机 link-local 地址与 `ip addr show usb0` 一致。服务端选择 `client.wired`，头显协商 `StrictAtomic transport=UDP`。

同一 Quest PID `9302` 的 SDR8 SBS 烟测在采样期间出现 `Connection reset by peer (os error 104)`，设备随后记录 `USB NCM transport failed mid-session (network_ready=true)`，服务器记录 `alvr-tcp-peer-closed` 和连续连接 `:9944` 超时，约 12 秒后回退无线。该次记录不满足从首窗到末窗都经 NCM 的验收口径。在后续拒绝 WLAN 串流回退的测试中，主机仍持续连接超时；重新枚举 NCM 后，主机对 Quest scoped link-local 地址的探测也未通。当前证据不能定位 USB 传输断开的底层发起方；断开前尚未进入 SDR10 长窗，不能据此归因于 ABGR10、staging 或 TPDF。

改用可达的 ADB 接口后另做 WLAN 短臂，计划只补充画质与资源复位，不并入 NCM。无线 ADB 一度消失；改用 USB ADB 后，SDR8 与 SDR10 校准臂都曾出现 renderer 初始化，但未取得连续合格窗口或成套双眼读回；同 PID 四模式往返也未完成。未补写缺失的色带、帧时或泄漏结果。

### 更换 USB 3 端口后的复跑

SBS legacy 8→10 已确认当时走 USB NCM，连续采到 **13 个 300 帧窗口**；剔除前 3 个后余 10 窗，`deadline_miss=6/3,000（0.20%）`。短样本的窗口 P95 中位数：raw staging CPU `442.5 µs`、wgpu submit CPU `550.5 µs`、Pass 1 GPU `1,469.5 µs`、Pass 2 GPU `3,849 µs`。不把它算作合格的 15 窗基线，也不与另一次连接的窗口拼接。

断流前 `1797087016.974` Quest 输出 `连接超时。`；对应 `alvr/client_core/src/connection.rs:1043–1111` 控制 TCP 接收线程的 keepalive 超时分支。`1797087017.216` 客户端才启动 NCM recovery，`1797087017.222` Android 开始重配 USB，`1797087017.248` `usb0` 变为 down。因此这次 USB 重配置是超时后的恢复动作，不能作为物理链路先掉线的证据；控制包为何未到仍未知。后续只用无线 ADB 采集，串流端继续只信任 `client.wired`。

复跑覆盖两布局 A/B/C/D，**0/8 臂达到连续 18 窗**：

| 组别 | A：8→10 | B：10→10／sRGB8 | C：10→10／RGB10 | D：C＋TPDF |
| --- | --- | --- | --- | --- |
| SBS 3 | 13 窗后超时；另一次 6 窗后 TCP reset | 3 窗后控制通道超时 | 0 窗，NCM TCP 建连超时 | 0 窗，NCM TCP 建连超时 |
| EyeSplit2 | 0 窗，NCM TCP 建连超时 | 同左 | 同左 | 同左 |

三次短窗的起始 TCP/UDP socket 均已核对，且 WLAN 串流客户端未受信；未拼接不同连接。无完整 `start/end` 样本，不报告 90 Hz A/B 帧预算、PC 耗时或资源长期差值。下一次复跑前应先在 SDR8 对照抓取双端控制 TCP（保活发送、接收与重传），而不是继续替换渲染参数。[运行结果](../agent_tmp/sdr10-gate/usb3-long-window-outcomes.tsv)。

### 正式版 SDR8 断连复测：未见物理链路先掉线

复测使用 SHA-256 已校验的正式 DLL/APK、90 Hz、SBS 3、HEVC SDR8、30 Mbps，禁用 WLAN 串流回退。首轮未建立 NCM 串流；重开 Quest 客户端后，核对 Windows scoped IPv6 TCP 与 Quest `usb0` 上的 UDP 对端，确认走 NCM。第二轮出帧两个 300 帧窗后断开。PC 和 Quest 时钟经无线 ADB 对齐，估计误差约 ±31 ms；同一 Quest 日志中的事件先后不依赖对时。

| Quest epoch（秒） | 实测事件 |
| --- | --- |
| `1797091326.761–1797091328.323` | PC NCM 的 TX 字节维持 `19,188,728`，RX 增加 `749,578` 字节；网卡为 `Up`，`vrserver` PID `45864` 不变 |
| `1797091328.728` | Quest ALVR 控制 TCP 报 `连接超时。` |
| `1797091328.995–1797091329.000` | ALVR 启动 NCM recovery；Android 清空 USB config，USB ADB 随后离线 |
| `1797091329.029` | Quest `usb0` 首次报告 down，`ip monitor` 记录 `NO-CARRIER` |
| `1797091330.447` | Quest `usb0` 恢复 `LOWER_UP` |

此次证据指向控制流超时后重配 USB，不是先观察到双向物理链路中断。不能排除单向传输故障，也不能仅凭 NIC 字节计数区分服务端没有交包与驱动没有发出。PktMon 返回拒绝访问。证据为 `link-retest-retry-{host.jsonl,quest.log,ip-link.log,net-start.txt,pc-session.log}`。

另一次使用现有 Npcap 复跑，确认 NCM 出帧 **7 窗**后再次发生相同顺序：超时前 `−1.556` 至 `−0.274 s`，PC 网卡保持 `Up`、进程不变、TX 停涨而 RX 增加 `629,319 B`；Quest 在 `1797091732.664` 报控制 TCP 超时，`+325 ms` 请求恢复，`+357 ms` 才报 `usb0` down。Npcap 打开成功，但在有实际串流的期间没有返回任何可用 TCP/ICMP6 记录，不能据此推断主机未发送或对端未 ACK。证据为 `link-pcap-{host.jsonl,quest.log,net-start.txt,tcp.jsonl}`。下一步优先对齐主机控制 `send_header` 与可工作的 NCM 出站抓包，而非据此更换线材；未改驱动或生产代码。

### 双端控制流探针：写入成功，正向数据未获确认

两组在 90 Hz、HEVC SDR8、三条带 SBS、30 Mbps、StrictAtomic 下复现；每组以 PC scoped IPv6 控制 TCP 与 Quest `usb0` 视频 UDP 对端确认 NCM，禁用 WLAN 串流回退。不改发送、超时、回退、码率或渲染策略。探针记录保活线程尝试、锁获取、`write_all` 返回、Quest socket 读与解包；只在断连时输出有界环形记录。

| 诊断臂 | 连续 300 帧窗 | PC 发送侧 | Quest 接收侧 |
| --- | ---: | --- | --- |
| 双端应用层探针 | 41 | 控制序号 `392–395` 每约 500 ms 提交，全部成功，`write_all` 31–46 µs | 最后交付 `391`，之后无 socket 读数据，2.000 秒后超时 |
| 加 Windows `SIO_TCP_INFO` | 23 | 序号 `167–170` 的写入均成功，25–66 µs；发送窗口仍为 `117,504 B`；未确认字节升到 `76 B`，累计重传字节从 0 升至 `114 B`，发生一次重传超时 | 序号 `166` 已到达并投递；下一次底层 socket read 已进入，超时前没有新读结果；同期 Quest→PC 的控制序号 `183–185` 仍被 PC 读取并投递 |

**排除本次故障由保活线程停跑、共享锁阻塞、Quest 控制队列漏投递或发送窗口归零引发。** `write_all` 成功只说明 Windows 接收了应用的写入；未确认字节和重传表明 PC 没有收到这些数据的确认，Quest 的读结果也没有推进。它不证明 TCP 段已经上了 USB 总线，仍不能区分主机出站、Quest 入站与 ACK 返回路径。结合 `NO-CARRIER` 出现在软件恢复之后，没有证据表明换线是首选修复。

内核探针同一轮的 Windows 网卡记录也显示：最后约 1 秒（保活序号 `166` 粗略对时），NCM TX 计数保持 `195,857,642 B`，RX 从 `37,469,572 B` 增到 `37,966,565 B`，网卡为 `Up`，`vrserver` PID `42880` 不变。这是网卡计数与内核重传同期的证据，不是对 USB 总线实际报文的观测。

未达到 3 分钟稳定门槛；**未改网络生产逻辑，也未用两个 SDR8 诊断臂代替 SDR Main 10 的 A/B**。下一步是有权限的两端包头抓取：用相同四元组与 TCP 序号对齐 PC 出站段、Quest 入站段、Quest 出站 ACK 和 PC 入站 ACK，再决定是否针对 Windows NCM、Quest USB gadget 或其他环节做单变量修复。应用层与内核证据：[双端序号](../agent_tmp/sdr10-gate/control-fault-summary.json)、[TCP 内核观测](../agent_tmp/sdr10-gate/control-kernel-pc-session.log)、[Quest 读等待](../agent_tmp/sdr10-gate/control-kernel-quest.log)。

后续经 UAC 查询确认 PktMon 未运行、全局过滤器为空。采集器最初未识别本地化的空过滤器输出，按保护逻辑退出；以实测输出通过空／非空门禁测试后，再启动时 Windows 返回操作已取消。所有尝试均在启动抓包前结束：未添加过滤器、未切换 ALVR 测试会话、无 ETL 或 pcapng，因此没有新增报文级结论。原 PC `session_settings` 仍与快照一致；该次末次查询为 `Disconnected`，与之前成功恢复时的 `Streaming` 快照分开记录。

### 更换端口后取得的有线校准证据

八组校准臂均采到双眼 staging 和连续两帧 XR swapchain，全部经 NCM。下表对 11 行取逐列 G 中位数。暗场 staging 区为 `x=250..949, y=177..187`，最终 XR 取 `x=90..2053, y=1863..1873`。灰级用从左到右创下新高的计数，反向跃阶阈值为 `>0.5` 个 8-bit LSB。括号内为左／右眼。

| 布局／臂 | Staging 单调级数 | Staging 最长平台（px） | Staging 反向跃阶 | 最终 SDR8 最长平台（px） | 最终 SDR8 反向跃阶 |
| --- | ---: | ---: | ---: | ---: | ---: |
| SBS A | 17 / 19 | 54 / 54 | 1 / 3 | 58 / 58 | 0 / 0 |
| SBS B | 25 / 31 | 41 / 29 | 0 / 5 | 81 / 81 | 2 / 2 |
| SBS C | 54 / 53 | 17 / 16 | 0 / 0 | 68 / 68 | 3 / 3 |
| SBS D | 54 / 53 | 17 / 17 | 0 / 0 | 46 / 54 | 158 / 166 |
| EyeSplit2 A | 15 / 15 | 54 / 54 | 0 / 3 | 58 / 58 | 0 / 0 |
| EyeSplit2 B | 25 / 31 | 41 / 28 | 3 / 5 | 80 / 80 | 1 / 1 |
| EyeSplit2 C | 54 / 53 | 15 / 15 | 0 / 0 | 68 / 73 | 0 / 0 |
| EyeSplit2 D | 54 / 53 | 15 / 15 | 0 / 0 | 46 / 46 | 160 / 165 |

最终 SDR8 在所选坡度区仍只有 **37 个单调中位级**。TPDF 缩短固定平台，用空间扰动表达子级差，但也增加了逐列中位数的 1 LSB 反向跃阶，不能称为引入新的面板灰级。与 A 比较，C 的 staging 平台从 `54 px` 缩到 `15–17 px`，新增灰级来自 PC 10→10 和客户端 packed staging 两步，各有 A→B、B→C 独立数据。

- 同一图在 SBS 3 和 EyeSplit2 的 RGB10 staging 中，四块灰色全部可分：`(0,1,0)`、`(61,65,61)`、`(938,941,937)`、`(1018,1021,1017)`。原色块 `(998,6,2)`、`(14,1015,14)`、`(0,3,995)` 的主通道分别为 R、G、B；校正 XR readback 的 GL 行序后，两布局双眼箭头皆朝上。测试图注入点在 PC FFE 前，统计位置按每眼实际 FFE 后坐标选取。[SBS staging 双眼图](../agent_tmp/sdr10-gate/usb3-chart-sc-contact.png)／[EyeSplit2 staging 双眼图](../agent_tmp/sdr10-gate/usb3-chart-ec-contact.png)。
- SBS 两条缝的中心行 `405/811`，每缝每眼采样四列、每列连续 12 行；固定灰块的 G 最大波动 **2 个 10-bit 码（约 0.50 个 8-bit LSB）**。未观察到静态接缝硬线或 2-bit alpha 阶梯。
- 真 10-bit 图样裸流的两个布局都通过 `ffprobe`：SBS slice 0 为 `2560×416`，EyeSplit2 slice 0 为 `1280×1216`；每组 `180` 包，均为 `Main 10 / yuv420p10le / bt709 / bt709 / iec61966-2-1 / pc`。同 PID HDR 裸流仍为 `bt2020 / bt2020nc / smpte2084 / pc`。
- **初版 TPDF 黑位失败样本。** 在两种布局的 SDR8 swapchain 固定纯黑 24×24 区（`x=268, y=1168` 中心），TPDF OFF 双眼均为 `576/576` 个 `(0,0,0)`，初版 ON 双眼各有 `157/576（27.26%）` 个 `(0,1,0)`，剩余为 `(0,0,0)`。逐通道零值保护保住 R/B，但实测 staging 黑块仍有 1 个 RGB10 G 码，正侧扰动使其越过 RGB8 舍入阈值。按理想 TPDF 计算，跨到 1 的概率为 `(0.5 + 255/1023)²/2 ≈ 28.1%`，与读回接近。[初版 RGB 直方图](../agent_tmp/sdr10-gate/usb3-black-roi.json)。均匀灰块的空间 G 标准差由 `0` 升到 `0.517` 个 8-bit LSB；连续两帧同区域 `7,998` 个像素 RGB 均未变。这是固定空间噪声；修复版见下节。

### TPDF 近黑修复：独立复验

`stream.wgsl::dither_srgb8` 在最终线性 RGB 上检查整像素：若三个通道均不超过 `1 / (1023 × 12.92)`，原样返回给 sRGB8 attachment，不加噪。该阈值对应实测 OES 黑底的一个 RGB10 码，小于 SDR8 第一个量化阈值；不把邻近暗阶钳为零，也不调整 SDR8、HDR、OES 范围或羽化。保留初版读回作为失败对照；修复后仅以 WLAN 跑静态图，隔离 NCM 故障，不计入性能 A/B。

- SBS 3 和 EyeSplit2 的双眼 staging 黑块仍为 `RGB10(0,1,0)`；最终相同 24×24 黑块从每眼 `157/576` 个 `(0,1,0)` 降到 **`0/576`**，四眼在两个读回帧均为 `576/576` 个 `(0,0,0)`。
- 暗坡近黑区域仍有非零像素，选定区域可见 `1–3` 个 SDR8 码；`16` 灰块 G 保持 `15–17`。灰色区的空间 G 标准差为 `0.517` 个 SDR8 LSB，连续两帧同区域 `0/7,998` 像素改变。两个布局各六次 GL 读回均无错误。[修复样本统计](../agent_tmp/sdr10-gate/tpdf-fixed-pixels.json)。

## 4. 同 PID 资源回落与 HDR 往返

下表是初轮静态对照，**同一 Quest PID 32555**；以实际退出日志为准。各组皆为 SDR Main10（A 为 PC 8→10），**不是** SDR 8-bit / SDR10 / HDR PQ 四阶段往返。括号内为 staging / XR 格式。

| 模式 | 实际色域 | Dither | EGL mtrack active → stopped（KiB） | `network_stopped` / `xr_stopped` FD |
| --- | --- | --- | ---: | ---: |
| SBS A（`0x8c43 / 0x8c43`） | REC709 | OFF | 261,912 → 107,400 | 218 / 220 |
| SBS C（`0x8059 / 0x8c43`） | REC709 | OFF | 261,912 → 未抓到 | 218 / 220 |
| SBS D（`0x8059 / 0x8c43`） | REC709 | ON | 261,912 → 107,400 | 218 / 220 |
| Eye A（`0x8c43 / 0x8c43`） | REC709 | OFF | 257,600 → 107,400 | 218 / 220 |
| Eye C（`0x8059 / 0x8c43`） | REC709 | OFF | 257,600 → 107,400 | 218 / 220 |
| Eye D（`0x8059 / 0x8c43`） | REC709 | ON | 257,600 → 107,400 | 218 / 220 |

两种 32 bpp staging 在初轮相同布局的 active EGL mtrack 一致，且已采到的退出值均回到 `107,400 KiB`。

更换 USB 3 端口后，在 **Quest PID `14731`** 保持进程不重启，完成 SBS、90 Hz、USB NCM UDP 的 `SDR8 → SDR10 → HDR PQ → SDR8`。第一次切回 SDR8 已完成出帧但在两个采样窗前断流，随后在同 PID 重连相同 SDR8 设置，补齐末臂的格式与资源取证。

| 模式 | OpenXR 实际色域 | Staging / Swapchain | TPDF | EGL mtrack active → stopped（KiB） | `network_stopped` / `xr_stopped` FD |
| --- | --- | --- | --- | ---: | ---: |
| SDR8（初始） | REC709 | `0x8c43 / 0x8c43` | OFF | 236,152 → 107,400 | 232 / 234 |
| SDR10 | REC709 | `0x8059 / 0x8c43` | ON | 259,548 → 107,400 | 232 / 234 |
| HDR PQ | REC2020 | `0x881a / 0x881a` | OFF | 313,200 → 107,400 | 232 / 234 |
| SDR8（返回） | REC709 | `0x8c43 / 0x8c43` | OFF | 236,152 → 107,400 | 232 / 234 |

HDR 退出后日志记录 `phase=lobby_reset requested=REC709 actual=Some(REC709)`；末臂 SDR8 的活跃与退出资源均等于初始值。FD 绝对值只在本 PID 内对比，不与初轮 `218/220` 混算。[资源汇总](../agent_tmp/sdr10-gate/usb3-roundtrip.json)包含各组格式与色域原文。

## 5. 检查、SHA-256 与环境复原

基线主仓库 `bcdc6f54`（含本轮开始前已有的 HDR PQ 工作树改动）；GPL 子模块基线 `dddb7fe`。未提交。Windows／Android arm64（默认与 `--no-default-features`）四组 `cargo check --locked --release` 通过。主仓库 `alvr_client_openxr`、`alvr_graphics`、`alvr_packets --lib` 共 **24** 项测试通过，`alvr_slice_stream` **34** 项通过。三个 HLSL 目标均通过 FXC `ps_5_0` 编译；无 FFE 和 nonlinear 的 bitcode 已进正式构建，但无这两个配置的真机串流样本。`git diff --check` 主仓库和子模块均通过。

| 产物 | SHA-256 | 核对状态 |
| --- | --- | --- |
| 正式 PC DLL | `d8cd1999ea0214534668de187d6cd04d1aae879406d50df78bc5ec93075716c5` | 复跑后实际加载：`vrserver` PID `37528`，部署路径／哈希一致 |
| 正式 Quest Release APK | `c185c03edca040384770eb162fc013bd2a290541a4ea35d0c3db93b99f571cf5` | ADB 恢复后重装成功；设备 `base.apk` 与本地 SHA-256 一致 |
| 范围修正画质 APK（含临时探针） | `0b2570db0a136cb225fcc430c4da0ef62c2cc3520481083bf5b28d71aca49871` | 曾核对设备 `base.apk` SHA 一致，取得表中 mode 3 像素样本 |
| PC 取证 DLL（含临时探针） | `f9c65df44df75d241136be6d52f406acd139b795fa70280db6f3163ffe97c670` | 确认实际加载用于烟测和校准；已替换为正式 DLL |

PC `session_settings` 与原快照逐字段一致，恢复 90 Hz、H.264 30 Mbps 单流。主仓库与子模块已撤除临时抓流、图样注入、GPU 读回和 A/B 属性开关。首轮因 ADB 掉线中止；当时 Windows 只枚举 Quest 的 USB 大容量存储接口。

ADB 恢复后，已安装正式 APK 并核对设备 SHA-256；旧 `sdr10-calibrate` 标记、两眼 staging 与 swapchain 读回文件已清除，试验属性为空。NCM 预检时 Quest 的 `usb0` 出现 IPv6 link-local 地址，Windows `UsbNcm Host Device` 接口为 `Up`；预检后已恢复测试前 USB gadget 功能空值。网卡枚举不等同于串流实际经过 NCM，未计入 A/B 样本。

前一轮恢复曾通过：Quest PID `13410` 在 USB functions 复原后，维持原 WLAN H.264 30 Mbps 单流 `Streaming`。

更换 USB 3 端口的复跑结束后，原 `session_settings` 已逐字段复原，正式 APK 与设备 `base.apk` SHA-256 一致；`vrserver` PID `12064` 实际加载表中的正式 DLL。设备试验属性和临时文件为空，USB functions 恢复为空值；本地抓流、原始读回、采集脚本和 DLL 备份均已清理。未修改生产源码或渲染设置。

该轮正式 Quest PID `25923` 曾用原设置重连并记录 `VrApi FPS=90/90`，但随后 SteamVR 日志记录 `[vrserver] Graceful exit`，当时最终状态为 `Disconnected`。

**正式版 SDR8 断连复测收尾已恢复正常。** 原 `session_settings` 逐字段一致，USB functions 为空，设备 APK 哈希匹配；第二次复现后，正式 DLL 由 `vrserver` PID `55204` 实际加载。Quest PID `2845` 的 `slice_layout=single-stream` 与 `VrApi FPS=90/90` 已核对，最后查询原 90 Hz H.264 WLAN 单流为 `Streaming`。临时取证脚本已移除；该结果不是 NCM 长窗通过。

本轮仅保留 TPDF shader 修复；临时 TCP 探针、GL 读回探针、裸流和执行脚本已清理。修复后 Windows `alvr_graphics` 与 Android arm64 `alvr_client_openxr` 的 `cargo check --locked --release`（各自默认和 `--no-default-features`）、`cargo test --locked -p alvr_graphics --lib`（8 项）及 Release APK 打包均通过。

最终已安装无探针 APK SHA-256 `f75d97a0d07d0ebb7b2bd6247374c3ae5d21323fb4c2c14c357aaea2a9c7ad5d`，设备 `base.apk` 相同。`vrserver` PID `24108` 实际加载未改动的正式 PC DLL；Quest PID `11950` 以原 90 Hz H.264 30 Mbps WLAN 单流回到 `Streaming`，USB functions 和 PC 原设置与快照一致。

### 短线复测最终复原

八组共用带 300 帧 PC 计时的诊断 DLL `f9c65df44df75d241136be6d52f406acd139b795fa70280db6f3163ffe97c670` 和含最新黑位保护、仅在初始化读取测试开关的 Release APK `771b22c4a33e49a117ba8b520f378c215cceaf9d897893014a2fed9fe2141c79`。测试未注入校准图，未开启逐帧读回。临时开关撤销后 `alvr/client_openxr/src/stream.rs` SHA-256 与本轮开始前逐字节一致（`34a4444c5a669f8d676fc7c554a21e2523212c769747828863d6621e558c53ca`）；`cargo check --locked --release -p alvr_client_openxr --target aarch64-linux-android` 通过。未改网络、超时、pacer、渲染架构或驱动。

已停止双端抓包、清除本次 PktMon 过滤器和原始 UCX 跟踪。测试后正式 DLL 哈希为上表 `d8cd1999…716c5`，实际加载进程 PID 58760；正式 APK 为 `f75d97a0…7ad5d`，设备 `base.apk` 一致。Quest PID 7141 的原 90 Hz H.264 30 Mbps WLAN 单流为 `Streaming`，`VrApi FPS=90/90`；`session_settings` 与原快照逐字段一致。应用重启后曾自动申请 NCM，随后在 WLAN 串流中复原 USB functions 为空，复查仍在串流；测试属性已清空。
