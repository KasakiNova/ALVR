# 三条带 SBS 长尾与四条带 SBS 断连 RCA

## 1. 核心结论摘要

历史 **2,770/22,800（12.149%）** 来自 Wave 2 的汇总日志，无逐帧追踪，不能把本轮归因比例套回那 2,770 次。本轮 Wave 2.5 三条带复跑为 **813/23,400（3.47%）**：**82/813（10.1%）** 直接观察到 PC 复用已呈现的 `target_timestamp_ns`，三片都在截止前被 assembler 拒绝，且没有另一新齐片可用；**269/813（33.1%）** 有可跟踪的候选帧在截止后齐片，其中 **121/813（14.9%）** 只差不足或等于 2 ms，两类有重叠。813 次内均无证据表明一个新完整帧已按时齐片却因 render backlog 没取走；在能定位的候选中，传输/收包、编码和 VPU 分别有少数显著尾部，没有输入索引耗尽的迹象。四条带原版与探针版均越过历史第 5 窗，未复现非计划断连；历史只观察到 `network_stopped`，发起方和直接触发点仍未知。

## 2. 三条带 12.1% Deadline Miss 分层归因

### 历史记录与本轮对照

| 记录 | 300 帧窗数 | miss | 各窗 P95 中位数：poll / swapchain / staging GPU（µs） |
|---|---:|---:|---:|
| [Wave 2 长跑](../agent_tmp/wave2-quest-t9U9Cj/soak.log) | 76 | 2,770/22,800（12.149%） | 11,165 / 535.5 / 802 |
| [Wave 2.5 最终包留存](../agent_tmp/wave25-cRNtHM/final-sbs.log)，去掉一个重复窗口 | 13 | 580/3,900（14.872%） | 11,162 / 6 / 690 |
| [本轮探针，丢弃前两窗](../agent_tmp/slice-rca-H1XcNe/three.json)，PID 16594 | 78 | 813/23,400（3.474%） | 3,718 / 4 / 693.5 |

- **历史时间分布仅能量化到窗口。** 窗间隔中位数 4.167 s；四组连续 19 窗各有 `514 / 684 / 819 / 753` 次。`≥50/300` 的 18 窗占 1,358 次（49.0%），分成 9 段，最长连续五窗 `[50,77,109,95,50]`，峰值 `130/300`（`soak.log:387`）。这能证明多秒聚集，不能判断哪些是连续单帧，也没有历史 IDR、热事件或码率时间点可对齐。历史高 miss 窗的 swapchain P95 中位数 4,627.5 µs，其余窗 5 µs；同期 staging GPU 是 802 vs 801.5 µs。`0.54 ms` 是全窗中位数，不能用它排除高 miss 窗里 XR 调度的相关性；而本轮逐帧 miss 标志在 swapchain wait **之前** 已由取帧结果决定。
- **本轮有逐显示轮次。** 连续 miss 段长 `1/2/3/4` 个轮次分别发生 `355/88/70/18` 段；单发 355 次（43.7%），相邻 miss 458 次（56.3%）。10 个 ≥30 miss 的窗口合计 567 次（69.7%），峰值 77，散落于长跑中。峰值窗原文包含 `frame_poll_wait_us=Some((3648, 11160, 11196)) swapchain_wait=Some((3, 6112, 7608)) ... deadline_miss=77 complete=223 partial=0 reuse=77`（`quest-all.log` epoch `1796961480.391`）。78 窗没有 PC trace 的请求触发 IDR；服务端连接日志的 `InitialSync` 请求在热身前，未观察到稳态丢包/饱和 IDR 风暴。配置固定 30 Mbps；按唯一时间戳归并的 NVENC payload 等效约 15.24–20.35 Mbps（含重复键被折叠，不是线速），最高三个 miss 窗都约 16.1–16.3 Mbps，不在实测码流上沿。头尾 `Thermal Status: 0`，稳态没有与峰值对应的降频事件；温度两点不能排除所有短时硬件波动。没有从单次长跑推断固定周期。
- **指标语义。** 72 Hz 的名义 `poll_start + 0.8 × 13.889 ms = 11.111 ms`；11.165 ms 是 Condvar 等待、重取锁和返回后的统计值，约多 54 µs，不是逐帧的网络或 VPU 延时。这里的 miss 是尝试取帧返回空并复用已有画面，和 OpenXR `xrEndFrame` 丢帧不是一个指标。`ALVR_SLICE_TELEMETRY_CSV` 在单独的 `is_deadline_miss()` 分支之后才写成功 join 的行；miss 消息携带的是预测显示时间，该字段**不能**当作未到视频帧的 `target_timestamp_ns`。[OpenXR poll 与计数](../alvr/client_openxr/src/stream.rs#L687-L746) · [miss 上报](../alvr/client_core/src/lib.rs#L373-L381) · [服务端 CSV 分支](../alvr/server_core/src/connection.rs#L1773-L1876)

### 同帧逐段对比

探针捕获 PC `submit / copy API 返回 / NVENC bitstream 输出 / enqueue / send_start / send_done`；Quest 捕获 `完整 NAL RX / input 等待 / queueInputBuffer / output callback / release worker / ImageReader acquire / assembler / XR poll`。视频用同一 `target_timestamp_ns` 与 slice ID 关联；MediaCodec 回调用逐解码器 PTS 序号还原该键。重复提交键不混进逐段耗时。对 miss 没有官方唯一目标帧 ID：用前后成功显示的目标键、期间实测 PC 键、组帧事件和截止线给候选；相邻只看到一个后来成功的目标键时，只能说它是下一个候选，不能假定当时已被 XR 调度为必取。PC 与 Quest 各自链上算差；跨端用键及相对 skew 关联，不把校时误差当传输延迟。

| 区间/同帧量 | 正常齐片（22,387 唯一键） P50/P95/P99，µs | miss 候选（337 唯一键） P50/P95/P99，µs |
|---|---:|---:|
| PC submit → D3D11 `CopySubresourceRegion` + `Flush` 返回 | 59 / 308 / 416 | 59 / 314 / 403 |
| PC copy 返回 → NVENC bitstream 可用 | 4,536 / 5,764 / 6,441 | 4,680 / 14,647 / 25,090 |
| PC 同帧 encode-done skew | 2,289 / 2,382 / 2,440 | 2,291 / 2,394 / 2,483 |
| PC encode-done → send API 返回 | 123 / 225 / 304 | 136 / 250 / 459 |
| PC send API 内（含分片发送） | 102 / 187 / 249 | 112 / 207 / 316 |
| PC 同帧 send-done skew | 2,285 / 2,421 / 2,500 | 2,299 / 2,433 / 2,601 |
| Quest 完整包 RX skew | 2,269 / 3,556 / 5,375 | 2,457 / 14,785 / 21,188 |
| Quest input 索引锁定/等待 | 0 / 1 / 1 | 0 / 1 / 1 |
| Quest RX → input queued | 113 / 212 / 367 | 118 / 227 / 361 |
| Quest input queued → output callback | 2,609 / 4,126 / 5,052 | 2,702 / 5,515 / 7,617 |
| Quest output callback → release worker 开始 | 26 / 39 / 64 | 26 / 41 / 61 |
| Quest release worker 开始 → ImageReader acquire | 156 / 258 / 343 | 157 / 274 / 369 |
| Quest 同帧 acquire skew | 2,284 / 3,749 / 5,563 | 2,706 / 16,231 / 24,012 |
| Quest acquire → assembler 接受（仅有接受记录） | 6 / 11 / 33 | 6 / 11 / 27 |
| Quest 齐片 → poll 取出；miss 列为齐片减截止 | 5,361 / 12,480 / 13,443 | +2,215 / +9,319 / +13,496（269 样本） |

- **PC 同帧与跨帧是两件事。** 正常/候选的最后 NVENC 输出均偏 slice 2（16,031/22,387、239/337），与按序 `Copy → Flush → wake` 一致；miss 候选的同帧编码偏斜并未普遍恶化。`copy → encode` 的长尾可让同一帧整体晚，但不能区分 GPU copy 完成、D3D mutex、调度、NVENC；`Flush` 返回是 CPU 提交边界。原 CSV 的 `sN_enc_us` 是 C++ 宽区间与 Rust enqueue 后统计的混合量，不是这张表的 NVENC 时钟。[PC pool](../alvr-modules/cpp/server/win32_slice_encoder_pool.cpp#L331-L514) · [NVENC 发包前打点位置](../alvr/server_openvr/cpp/platform/win32/VideoEncoderNVENC.cpp#L301-L373) · [Rust 编码累计](../alvr/server_core/src/lib.rs#L624-L744)
- **上游重复键是可复盘的触发机制。** PC 稳态目标范围内有 23,882 次 submit、23,367 个唯一键（202 个键被重复，额外 515 次）；submit 间隔 P50/P95/P99 为 `13.610 / 14.119 / 14.413 ms`，只有七次大于 1.5 周期。424 次 miss（52.2%）所在前后成功帧区间同时出现唯一键不足和 PC 重复键，这是相关上界；其中直接观察到完整旧键被拒的 82 次是实证下界，不能归为“网络没收到”。`SubmitLayer` 的 pose 匹配生成时间戳，`Present` 的重复检测旁 `return` 被注释，仍交给编码和发送；assembler 明确拒绝 `timestamp_ns <= last_presented_ts`。重复来自编码前，而不是 Quest 拼包拼错。尚不能区分 SteamVR 实际复用 tracking pose、近似矩阵匹配重复选中老 pose，以及相位反馈对重复发生率各占多少。[pose 匹配](../alvr/server_openvr/cpp/alvr_server/PoseHistory.cpp#L46-L80) · [提交和放行重复](../alvr/server_openvr/cpp/platform/win32/OvrDirectModeComponent.cpp#L218-L278) · [assembler 拒绝规则](../alvr-modules/crates/alvr_slice_stream/src/assembler.rs#L329-L395)
- **传输与 VPU 确有局部尾部。** WLAN UDP 视频；这组不是 TCP 视频，不支持用 TCP 写锁/HOL 解释本轮。UDP 仍共享 socket；`send_done` 不是网卡发送，`RX` 是客户端线程解析完整 NAL，不是分片入网卡时间。RX skew 突刺可以是链路、重组或线程调度。真实入队调用共 **71,646**，索引空队列和 4 ms 超时均 **0**。候选中最后出图最常见的是 slice 1（175/337）和 slice 2（148/337）；候选最后一片截止时第一缺失边界主要是 `output callback`（199）或 `RX`（79），不是“199 次已证实 VPU 硬件过载”。按最后一片、与该片正常 P95 比较，295 个有全量数据且最后 acquire 迟到的候选中，最大额外阶段超过 1 ms 的分布为相对 RX spread 38（12.9%）、queued→callback 33（11.2%）、copy→encode 29（9.8%），195（66.1%）无该阈值下突出的单一阶段。这个分布只在该候选子集成立，是排查线索，不是互斥因果占比。TCP 的共享 `write_all` 和 UDP 重组的独立分支仍是后续 A/B 的边界。[TCP 写](../alvr/sockets/src/tcp.rs#L240-L292) · [UDP 重组](../alvr/sockets/src/udp.rs#L278-L329) · [客户端收包/IDR](../alvr/client_core/src/connection.rs#L562-L669) · [MediaCodec input](../alvr/client_core/src/video_decoder/android.rs#L569-L652) · [output/release](../alvr/client_core/src/video_decoder/android.rs#L1369-L1384)
- **没有 miss→IDR/码率突变证据。** 完整三条带会话服务端收到 831 条显式 miss，trace 中每条输出 `−300 µs` 相位请求（含热身以及采集边界外）；该分支立即 `continue`，没有 bitrate update/IDR。普通 joined row 才进入码率及常规 pacer，丢包、decoder saturation、发送队列满才走独立 IDR 路径。本轮确实观测到相位请求；没有记录驱动实际消费的累计相移，不能宣称没有 pacing 正反馈，也不能把它当主因。没有改动任何一条反馈。[miss/正常反馈分流](../alvr/server_core/src/connection.rs#L1802-L1876) · [驱动实际应用相移](../alvr/server_openvr/src/vsync.rs#L70-L137)

### 截止时状态与迟到幅度

| 813 次 miss 的互斥证据桶 | 次数 | 占比 |
|---|---:|---:|
| 期间候选键不够/无法唯一分配，不填猜测的目标帧 | 456 | 56.1% |
| 候选最终齐片，比截止晚 `(0,2] ms`（其中 <0.5 ms 32 次、0.5–2 ms 89 次） | 121 | 14.9% |
| 候选最终齐片，比截止晚 `(2,13.889] ms` | 145 | 17.8% |
| 候选最终齐片，比截止晚超过一周期 | 3 | 0.4% |
| 收齐了三张 AImage，但未完成；有 `DroppedStale` 48 次，另 20 次未齐片但未记录特定淘汰原因 | 68 | 8.4% |
| 候选 TS 重复，无法安全确定是哪次提交的阶段耗时 | 19 | 2.3% |
| 窗尾缺后续参照 | 1 | 0.1% |

**A：真缺可用片/新帧。** 813 个 poll 退出前的 assembler ready count 均为 0；在此前一轮返回到当前截止之间也未找到新的完整组帧事件。候选 337/337 都有三片的 send、RX、codec output 和 acquire 证据，故本队列没有可断言的永久丢片；无法映射的 476 次（456+19+1）不能因此排除丢片。assembler 计数 `timeout_evictions` 从 3 增到 117、拒绝 stale slice 1,649 次；两者是 frame-slot/slice 计数，不能直接除以 miss 数。8.33 ms 组帧截止和 11.11 ms poll 截止从不同事件起算：前者从**本键第一片入槽**，后者从**本次 render poll**。下方样本证明有三片实际在 poll 截止前 acquire，但后两片超过前一门槛，无法齐片。

**B：相位贴边/已有完整帧但没取走。** 后一子类实测 **0/813**；不把“所有 AImage 已到但 assembler 拒片”算成完整帧积压。窄边界候选 121 次是相位敏感的下游症状，不等于 121 次由渲染起始相位独立造成；与“完整重复旧键被拒”重合 18 次。全量中 `poll_ready_count > 1` 未出现。`0.6 × 帧间隔`、`StrictAtomic` 与 `0.8 × 帧间隔` 均保持原值。[组帧过期](../alvr-modules/crates/alvr_slice_stream/src/assembler.rs#L363-L376) · [淘汰与取最新](../alvr-modules/crates/alvr_slice_stream/src/assembler.rs#L465-L568) · [wait/ready](../alvr/client_core/src/video_decoder/android.rs#L1579-L1620)

### 同一目标键逐片瀑布样本

单位 µs。PC 每组以本目标的第一次 submit 为 0，Quest 以该 poll 起点为 0；两列各自为单机坐标，**不能直接相减**。PC 顺序 `submit/copy-return/encode-done/send-done`，Quest 顺序 `RX/queued/output/release-start/acquire/insert`，`拒` 是 probe 的 `DroppedStale`；该组三片最后成功 insert 为齐片时间。

| 目标 `target_timestamp_ns`；显示轮次 `vsync` | slice | PC 时间 | Quest 时间 |
|---|---:|---:|---:|
| `1044833905343`；`1044836332288`，正常，poll 6 µs 返回 | 0 | `0/29/3366/3523` | `−14764/−14630/−12024/−12001/−11729/−11722` |
| 同上 | 1 | `0/71/4571/4743` | `−13687/−13585/−11017/−10999/−10894/−10890` |
| 同上 | 2 | `0/101/5701/5894` | `−12762/−12630/−10062/−10029/−9846/−9842` |
| `885447627633`；`885441470291`，11,110 截止，未齐 | 0 | `0/27/1615/1817` | `−2088/−1984/325/357/524/532` |
| 同上 | 1 | `0/43/2818/2910` | `6722/6836/9593/9627/9811/拒@9824` |
| 同上 | 2 | `0/267/3829/3912` | `8313/8412/10529/10560/10719/拒@10731` |
| `891815328903`；`891800599609`，齐片晚 1,844 µs | 0 | `0/46/1581/1711` | `8183/8294/10624/10645/10804/10812` |
| 同上 | 1 | `0/69/2750/2905` | `8926/9031/12830/12857/12948/12954` |
| 同上 | 2 | `0/329/3746/3827` | `9558/9637/11756/11780/11982/11987` |
| `968957259372`；`968984931207`，齐片晚 26,694 µs | 0 | `0/34/3448/3531` | `28294/28436/31119/31141/31269/31276` |
| 同上 | 1 | `0/50/4666/4771` | `28536/28633/37662/37694/37799/37804` |
| 同上 | 2 | `0/252/5736/5809` | `28708/28953/32374/32406/32515/32518` |
| `908514122841` 第三次提交；`908559275331`，旧键已呈现 | 0 | `26821/26845/30187/30295` | `−7138/−7066/1945/1966/2134/拒@2146` |
| 同上 | 1 | `26821/26874/31610/31739` | `−6990/−6819/6880/6897/6983/拒@6991` |
| 同上 | 2 | `26821/26891/32620/32769` | `−6988/−6888/4168/4185/4278/拒@4291` |

第二组 slice 1/2 从首片入槽到拒绝分别 **9.292 / 10.199 ms**，且到下一次选中更新键 `885461535278` 前仍未齐片；不是 fence 或 swapchain 卡住。旧键样本的 PC 四次提交相对时刻 `0 / 13754 / 26821 / 40993`，四次都有三片编码和发送，合并后的 Quest 收包成簇；第三次三片全部在 11,110 µs 前被拒。原始 CSV 行示例（PC copy，`target,slice,submit_us,copy_return_us`）：

```text
908514122841,0,1796961475255919,1796961475255946
908514122841,0,1796961475269673,1796961475269703
908514122841,0,1796961475282740,1796961475282764
908514122841,0,1796961475296912,1796961475296935
```

## 3. 四条带 SBS 断连时间线重建

### 历史事件（Wave 2.5 原版）

最后三窗和网络 teardown 来自同一 PID 12451；原始日志保留 `[stream-perf]/[stream-fd]`，没有同期完整系统日志。历史客户端时钟按日志原样；没有能和 PC 做毫秒级校准的历史锚点。

| Quest 日志时刻 | 事件 | poll P95 | miss | EGL 缓存和错误 |
|---|---|---:|---:|---|
| `00:34:07.713` | 第 3 窗 | 11.160 ms | 32/300（10.7%） | 77/96，miss/evict 0/0；acq/rel/max Images 错误 0/0/0 |
| `00:34:11.903` | 第 4 窗 | 11.161 ms | 44/300（14.7%） | 同上 |
| `00:34:16.066` | 第 5 窗 | 11.163 ms | 68/300（22.7%） | 同上 |
| `00:34:17.870` | `network_stopped`，晚于第 5 窗 1.804 s | — | — | teardown FD 224；不是断连前 FD 采样 |

[历史 Quest 原文:13–23](../agent_tmp/wave25-cRNtHM/final-4sbs-timeout.log#L13)；其 `00:33:49.307` 的 `xr_stopped` 在四条带启动前，不能填进这条断连时间线。摘录：

```text
12-11 00:34:16.066 12451 12479 I [ALVR NATIVE-RUST]: [stream-perf] 300-frame egl_cache hits=928 misses=0 evictions=0 invalidations=0 active_entries=77; native_fence acq_waited=0 acq_already_signaled=928 acq_err=0 rel_ok=232 rel_err=0; reader max_images_acquired_errs=0
12-11 00:34:17.870 12451 12524 I [ALVR NATIVE-RUST]: [stream-fd] phase=network_stopped self_fd_total=224 …
00:35:12.049 [ERROR] Could not initiate connection for <redacted>: connection timed out
```

最后一行来自 [历史 PC crash log](../build/alvr_streamer_windows/crash_log.txt#L335)，内容是后续的**建连**失败，不是已连接 socket 的心跳超时或 EOF。历史最后三窗未保存每片编解码/网络瀑布、IDR 或 EGL mtrack/Graphics/FD 稳态曲线。未找到同时间的 PC 原因日志、Quest MediaCodec fatal、XR STOPPING、LMKD 或 TCP 错误，原因是当时的采集欠缺，不能把缺日志写成“没有发生”。后来出现过房间定位 UI，但没有事件同窗证据，不认定为历史断连原因。

### 本轮无探针版四条带对照

`11:52:40.738 [INFO] [slice-stream] Negotiated 4 slices (mode=FullFrameHorizontalStrips, frame=2560x1216, align=16px, overlap=16px, feather=12px, codec=H264, stream_ids=16..20)`。Quest PID 21933 在 `1796961163.541` 首次齐片，直到 `1796961427.613` 第 64 个完整窗口仍在出图（960/19,200 次 miss，含首窗）；记录 `Streaming` 后才由操作者切换探针包。到第 4 窗已到 77/96，之后无 cache miss/eviction、acquire/release/reader 错误；第 5 窗 85 miss 仍继续。资源抽样 20 次：FD **436–441**，EGL mtrack **260,652 KiB** 每次一致，Graphics **280,796–281,584 KiB**。这直接否定“到 77/96 或第 5 窗必断”，不能排除特定场景下的媒体或其它资源错误。[PC ALVR](../agent_tmp/slice-rca-H1XcNe/four-stock-alvr.log) · [Quest 全缓冲](../agent_tmp/slice-rca-H1XcNe/quest-all.log) · [资源曲线](../agent_tmp/slice-rca-H1XcNe/resources-four-live.txt)

### 本轮探针版和受控停止（不是故障复现）

探针版 PID 31679 在 Quest epoch `1796961800.586` 首次齐片，出图至第 **124 窗**、约 **8 分 37 秒**，最后仍为 `Streaming`；去掉前两窗，**1,408/36,600（3.85%）**。四个 `OMX.qcom.video.decoder.avc` 初始化成功。稳态 trace 有 149,397 次索引获取，2 次起始为空但均等到索引，超时为 0；并未出现“第四路起不来”或随时间停产出图。停止采用明确记录的非 root `am force-stop`，用于校验能辨认客户端主动退出和服务端后续报错，不能代入历史事故。

| 最后三个 300 帧窗（Quest epoch） | miss | poll P95 | 每片 `queued→output` P95，s0/s1/s2/s3（ms） | 同帧 RX skew P95 | IDR 请求 | cache |
|---|---:|---:|---:|---:|---:|---:|
| `1796962309.028` | 3/300（1.0%） | 0.708 ms | 5.148 / 3.216 / 3.824 / 4.536 | 3.760 ms | 0 | 77/96 |
| `1796962313.193` | 1/300（0.3%） | 1.193 ms | 5.318 / 3.308 / 3.661 / 4.421 | 3.793 ms | 0 | 77/96 |
| `1796962317.349` | 72/300（24.0%） | 11.170 ms | 12.236 / 9.391 / 8.139 / 9.955 | 9.359 ms | 0 | 77/96 |

三窗 `cache misses/evictions=0/0`，`acq_err/rel_err/max_images_acquired_errs=0/0/0`，双端日志无 IDR 请求，PC trace 无插入 IDR 标志。停止前的 3 个独立资源样本（取样时刻不是帧边界）在 PC 本地 `12:11:47.253 / 51.708 / 56.124`：`self_fd_total 438 / 440 / 437`，`EGL mtrack 260,652 / 260,652 / 260,652 KiB`，`Graphics 281,048 / 281,068 / 281,076 KiB`。全程定期资源采样的 28 个 `Thermal Status` 均为 0。最后一窗有 VPU 代理量和 RX 长尾，但同窗仍完成 228 帧；不支持判定 VPU 已停止或超时看门狗已触发。

**受控结束最后 10 秒（双端各自时钟）。** Quest 上表三窗后 `1796962317.677` 接到 shell 停止请求；PC trace 最末有效 send 成功为 Unix `1796962317767471 µs`，`12:11:58.017` 在 ALVR 的两条接收路径记录 peer close/发送端已关，`12:11:58.022` UDP 才记录 10054。`vrserver` 原始日志该时段无额外崩溃/掉线事件。直接发起方可由操作者命令及 Android 对 PID 的 kill 证实，不能仅以未精校的跨端墙钟差判断。原文：

```text
1796962317.677  6442  6544 I ActivityManager: Force stopping alvr.client.novadev appid=10149 user=0: from pid 24890
1796962317.681  6442  6544 I ActivityManager: Killing 31679:alvr.client.novadev/u0a149 (adj 0): stop alvr.client.novadev due to from pid 24890
12:11:58.017 [INFO] Client disconnected. Cause: alvr-tcp-peer-closed
12:11:58.017 [INFO] Client disconnected. Cause: channel is empty and sending half is closed
12:11:58.022 [WARNING] UDP receive error: 远程主机强迫关闭了一个现有的连接。 (os error 10054)
```

原始证据：[Quest 控停前 30 秒至后 5 秒，全缓冲 3,247 行](../agent_tmp/slice-rca-H1XcNe/quest-four-control-window.log) · [PC vrserver](../agent_tmp/slice-rca-H1XcNe/four-vrserver.log) · [PC ALVR](../agent_tmp/slice-rca-H1XcNe/four-alvr.log) · [窗口逐片统计](../agent_tmp/slice-rca-H1XcNe/four.json) · [末段资源](../agent_tmp/slice-rca-H1XcNe/resources-four-end.txt)。没有按 tag 白名单抓取：窗口包含 OMX、VrApi、OpenXR、Thermal、ActivityManager；MediaCodec、CCodec、ACodec、C2BqBuffer、BufferQueue、ImageReader、lmkd 在该 35 秒内无匹配，四条 `potentially unexpected fatal signal 11` 是 `app_process64`、无 ALVR PID 或对应 tombstone，不能充作应用退出原因。此前全缓冲另保存完整 decoder 启动和其余系统事件；历史非计划断连无对应 35 秒原始记录。

## 4. 可执行修复路线建议（按投入产出比排序）

1. **先验证 PC 重复目标键；不要放松客户端 stale 保护。** 在 `OvrDirectModeComponent.cpp::SubmitLayer/Present`（匹配 pose 序号、匹配误差、提交帧序号）和现有 `SliceVideoPacketHeader.frame_index` 上做一次独立 A/B：把视频呈现身份和 pose 时间语义分开，验证同一 pose 指向的不同真实视频提交能否各自组帧。若证实有益，再落 `client_core/src/video_decoder/android.rs` 与 `alvr-modules/.../assembler.rs` 的帧身份贯通；保留 `target_timestamp_ns` 给 pose/统计/pacer，勿用伪造时间戳骗过 stale。验收看 PC 重复键与接收端旧键拒绝对应的 82 次明确信号、present/reuse 新鲜度和跨片一致性；分开区分“新画面用同一 pose”和“旧画面重送”，后者应在 PC 避免白做编码，不计为多出一帧。
2. **再按边界验证三条带相位长尾，分开三项实验。** (a) 针对 RX 相对 skew，在 `alvr/sockets` 写出/重组完成及 `client_core/connection.rs` dequeue 间加分片完成计数，确认是链路还是线程调度后，同 Wi-Fi 同码率只切换视频 UDP/TCP，观测 `rx_skew` P95/P99；(b) 针对 PC 同帧整体晚，单独记录 D3D mutex wait/hold 和 `NvEncoder.cpp` 的 event wait/bitstream lock，若是编码路径再比较一个 NVENC 参数或 direct/fallback，验收 copy→encode P95 与 miss 同降；(c) 若重复已消除仍大量 `Δ≤2 ms`，在 `vsync.rs` 先**只记录**实际相移、XR begin/margin，再单独 A/B 非零相移的触发门限/执行与遵守提交预算的策略。若确认 VPU callback 尾部独立存在，再对相同总像素/码率的两路、三路重复验证 `queued→output`，不要改 4 ms 输入等待（本轮 0 次触发）。不把几个开关混在一次测试。
3. **四条带先做触发器可观测，不因缓存接近上限去降片数。** 为 `client_openxr/src/lib.rs` 的 XR `STOPPING/LOSS_PENDING`、`client_core/src/connection.rs` 的 fatal decoder/keepalive/poller/生命周期、`server_core/src/connection.rs` 的主动断开/控制 EOF 添加一次性的同会话 `disconnect_cause` 及单调时刻。按这条触发器滚存双端前 30 s 后 5 s；把每 300 帧的各 slice 输出/重组 P95、等待错误、IDR 的 reason 和资源快照一起落盘。若首因是 codec resource/fatal，再单独 A/B 四路与三路或同四路下只减每路像素率；若首因是 XR STOPPING 或 TCP EOF，分别查 OS 生命周期/对端，不能拿后续 codec stop 当起因。验收是拿到同会话首个因果事件并复跑，不是把断连回调延后。

## 5. 真机验收环境与复原确认

- 基线主仓 `4be5f0af60cd31ac179745851731434f67f74315`；GPL 子模块 `36a1b7144249ccbfe03b0bccbf413e732e15ec41`。Quest 2 `hollywood` / Android 14 build `52202280028100150`，Windows SteamVR / RTX 4060 Laptop GPU，H.264 NVENC direct input，Quest `OMX.qcom.video.decoder.avc`。复跑 `72 Hz, 2560×1216` post-FFE SBS、三或四片、SDR `Bt709Full`、`StrictAtomic`、overlap 16 px、feather 12 px、Constant 30 Mbps；服务端 frame pacing 开启。保留同场景/画质配置，未复原历史场景或头姿轨迹。真机服务连接走 WLAN，测试配置 USB NCM 关闭，视频/统计为 UDP，TCP 控制通道仍存在；[设备 socket 证据](../agent_tmp/slice-rca-H1XcNe/four-transport.txt)。
- 临时构建：`cargo xtask build-client --release`、`cargo build --locked --release -p alvr_server_openvr` 均成功；安装探针 APK 的本地/设备 SHA-256 同为 `06a729e4b3d500130901e2fe763955a97659bdcc398db33626a048ae47e42d87`。探针使用缓冲文件，非逐帧 logcat；只读 ADB 资源，未调等待值、pacer、码率反馈或引入子模块 EGL/GLES/NDK 依赖。探针存在少量捕获开销，不能把本轮相较 Wave 2 的 miss 率差解释为性能改进。历次日志保留于 [本地证据目录](../agent_tmp/slice-rca-H1XcNe/)：`three-{copy,encode,send}.csv`、`three-quest.bin`、`three.json`、`three-vrserver.log`、`three-alvr.log`、`quest-all.log`、四路同类证据与资源曲线。PC 绝对时间比 Quest epoch 快约 286/283 ms，最佳 ADB 探针 RTT 88/69 ms；仅用于 30 s 级事件窗口，不用于毫秒级跨端先后争议。
- 复原：9 个探针涉及的源码文件与进入任务前的快照逐字节一致，新增临时模块、设备 trace 文件均移除。原始 PC DLL SHA-256 `97278e22758b2e6a237d5e9e7da327bec3f47ba48410f0a85175721320a25dd7`，原版 APK 本地与 Quest SHA-256 同为 `ff41fa300abd8691cca096fdaa0fb0d1722246ec50531e3e59710f9a466b9e29`。`session_settings` 与入场 JSON 精确相等；恢复 90 Hz、切片关闭、USB NCM 原值、手动 IP 原空列表和日志原值。服务端状态 `Streaming`，实际 HMD 刷新率 90，Quest 同一应用 PID 的 `VrApi` 输出 `FPS=90/90` 或 `91/90` 且 `TA=0/70/70`。[恢复状态](../agent_tmp/slice-rca-H1XcNe/restore-state.json) · [90 Hz 设备日志](../agent_tmp/slice-rca-H1XcNe/restore-90hz.log)。保留入场前的独立 `.gitignore` 修改；源码未提交、未留诊断改动。
