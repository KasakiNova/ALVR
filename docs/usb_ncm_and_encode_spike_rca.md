# USB NCM 对照与 Windows `copy → encode` 尖刺 RCA

## 1. 核心结论

1. **同版、同配置切到 USB NCM 后，deadline miss 从 WLAN UDP 的 346/9,000（3.84%）降至 8/9,000（0.089%，相对 −97.7%）**。相对历史 B 组的 313/9,000（3.48%）下降 3.39 个百分点。本轮正常帧的 `RX skew` P95 从 **4.744 降至 3.364 ms**，miss 候选从 **41.707 降至 8.692 ms**，后者 USB 仅 9 个候选。USB 的正常帧 `send_done` skew P95 仍为 3.317 ms，已接近 `RX skew` P95。接口与 socket 证据确认视频和控制都切到了 `usb0`。
2. **USB 组的 50 个 `copy → encode ≥14 ms` 尖刺全部由阶段 E 的 NVENC 异步完成事件等待主导**。在各帧最慢的切片上，该等待占 `copy → encode` 的中位数为 **97.3%**。NVENC 输入映射、D3D 提交锁、worker 排队和 `nvEncLockBitstream` 均未出现同量级增长。GPU fence 只给出完成时刻上界，现有观测能把长尾定位到完成事件等待，无法在所有样本中把上游 GPU 依赖、NVENC 硬件排队与 Windows 线程唤醒逐一拆开。

## 2. WLAN UDP 与 USB NCM 有线对照

同一 Quest 2 PID `18447`、同一诊断 APK、同 hash 的 Windows DLL。按 WLAN → USB 顺序各采 33 个 300 帧窗口，剔除前 3 窗。两份 `session_settings` 除 `enable_usb_ncm` 外逐字段相同。两组均为 72 Hz、H.264、三条带 SBS、`2560×1216` post-FFE、`StrictAtomic`、重叠 16 px、羽化 12 px、恒定 30 Mbps，视频与统计均用 UDP。`client.wired` 是 NCM 组的连接入口。固定顺序和设备现场负载的差异限制了两组结果的外推。历史 B 组用于对比原验收结果，同时保留本轮同版 WLAN 作为主对照。[WLAN 配置](../agent_tmp/usb-ncm-eUVMw6/settings-wlan.json) · [USB 配置](../agent_tmp/usb-ncm-eUVMw6/settings-usb.json) · [历史 B 组](slice_frame_identity_ab.md) · [WLAN 协商](../agent_tmp/usb-ncm-eUVMw6/server-wlan.log) · [USB 协商](../agent_tmp/usb-ncm-eUVMw6/server-usb.log)

### 底层链路核验

| 实测对象 | 本轮 WLAN | USB NCM |
|---|---|---|
| Windows 网卡和地址 | `Local Area Connection* 9`，ifIndex 8，`192.168.137.1` | `Ethernet 3`，`UsbNcm Host Device #2`，ifIndex 6，`fe80::ae6b:4c88:b851:3af9%6`，426 Mbps |
| Quest 网卡和地址 | `wlan0`，`192.168.137.41` | `usb0`，`fe80::78ca:284d:434f:2b4` |
| TCP 控制 | PID 35856，PC `:17785` ↔ Quest `:9944`，上述 IPv4 | PID 32784，PC `:8529` ↔ Quest `%usb0:9944`，上述 IPv6 |
| UDP 视频 | PC PID 35856 持有 UDP `:9943`，Quest UDP `192.168.137.41:9944` 对端 `192.168.137.1:9943` | PC PID 32784 持有 UDP `:9943`，Quest UDP `fe80::78ca:284d:434f:2b4%usb0:9944` 对端 `fe80::ae6b:4c88:b851:3af9:9943` |
| 接口流量交叉核对 | 两次 WLAN 快照间，Quest `wlan0` RX `+430,296,167 B`，`usb0` RX `+2,266 B` | 从 WLAN 结束快照到 USB 结束快照，Quest `usb0` RX `+456,468,407 B`，`wlan0` RX `+2,347,536 B` |

Quest 的 `wlan0` 保持 UP，采集使用无线 ADB。视频协议由双方 UDP 端点、同一 `vrserver` PID 的本地端口和接口字节增量共同确认。端口 9943 在 PC 上是通配绑定，出口以连接对端和 Quest 的 `%usb0` socket 为准。[WLAN 开始快照](../agent_tmp/usb-ncm-eUVMw6/link-wlan-start.txt) · [WLAN 结束快照](../agent_tmp/usb-ncm-eUVMw6/link-wlan-end.txt) · [USB 结束快照](../agent_tmp/usb-ncm-eUVMw6/link-usb-end.txt)

### 稳态窗口与同帧时延

时延单位为 µs。`frame_poll_wait` 和 `swapchain_wait` 取各窗口 P50/P95/P99 的中位数。其余分位数取该组帧或切片样本的 nearest-rank。Quest `RX` 时戳记录在切片接收线程拿到完整 NAL 后，包含接收重组与线程调度。缺帧 poll 本身没有 `frame_index`，候选要求位于相邻成功取帧序号之间，有三片的 acquire 与 assembler 事件，且到达时间贴近该失败 poll。通过探针记录的拒片原因独立识别截止前超时拒片。两组 9,000 个 poll 与 30 窗的 miss 逐窗对齐，误差均为 0。历史 B 组的探针只记 assembler/取帧，缺少本表所需的 RX、codec 和真实拒片分支记录。[WLAN 逐窗日志](../agent_tmp/usb-ncm-eUVMw6/quest-wlan.log) · [USB 逐窗日志](../agent_tmp/usb-ncm-eUVMw6/quest-usb.log) · [历史 B 原始汇总](../agent_tmp/usb-ncm-eUVMw6/historical-wlan-b.json) · [历史探针格式](../agent_tmp/frame-ab-9ZNaz9/android-ab-probe.patch)

| 指标（各 30 窗 / 9,000 poll） | 历史 WLAN B | 本轮 WLAN UDP | 本轮 USB NCM UDP |
|---|---:|---:|---:|
| deadline miss | 313（3.48%） | 346（3.84%） | **8（0.089%）** |
| 完整 / 复用 / partial | 8,687 / 313 / 0 | 8,654 / 346 / 0 | 8,992 / 8 / 0 |
| `frame_poll_wait` | 4 / 4,940.5 / 9,795 | 8 / 7,662.5 / 11,173.5 | **7 / 21 / 303.5** |
| `swapchain_wait` | 3 / 4 / 6 | 3 / 4 / 6 | 3 / 3 / 4 |
| 同帧分层样本，正常 / miss 候选 | — | 8,423 / 325 帧 | 8,984 / 9 帧 |
| `RX skew`，正常 | — | 2,912.6 / 4,743.6 / 6,515.9 | 2,913.3 / 3,364.3 / 3,692.2 |
| `RX skew`，miss 候选 | — | 2,424.7 / 41,707.5 / 48,716.0 | 2,942.1 / 8,691.6 / 8,691.6 |
| `queued → output`，正常 | — | 2,355.6 / 4,284.2 / 7,870.1 | 2,296.4 / 2,903.0 / 3,448.2 |
| `queued → output`，miss 候选 | — | 2,827.7 / 6,353.1 / 7,857.3 | 2,414.0 / 4,132.2 / 4,250.2 |
| `acquire skew`，正常 | — | 2,849.2 / 5,153.0 / 7,107.5 | 2,651.5 / 3,357.6 / 3,821.6 |
| `acquire skew`，miss 候选 | — | 3,744.5 / 42,870.9 / 51,573.9 | 3,160.2 / 9,624.6 / 9,624.6 |
| 截止前 3 片到达且因 8.333 ms 超时拒片的 miss | 未采到逐分支计数 | 53 / 346 | **1 / 8** |
| EGL cache 活跃项峰值 / miss / eviction | 53/72 · 3 / 0 | 54/72 · 4 / 0 | 49/72 · **0 / 0** |
| `acq_err / rel_err / max_images_acquired_errs` | 0 / 0 / 0 | 0 / 0 / 0 | 0 / 0 / 0 |
| 跨 `frame_index` 混片 | 0 | 0（25,962 片） | 0（26,976 片） |

本轮 WLAN 的 miss 候选 PC `send_done` skew P95 为 **3.423 ms**，同一批帧在 Quest 到达时是 **41.707 ms**。长尾主要在 PC 发包完成到 Quest 切片接收之间扩张。这个区间包含 WLAN 传输、接收重组和线程调度。USB 组仍有尾部样本，且两个组均未记录 RX `packet_loss` 标志或已记录发包的失败返回。该标志覆盖的是接收端观察到的丢包事件。USB 九个候选的 P95/P99 都取到同一个最大值。[WLAN 汇总与分母](../agent_tmp/usb-ncm-eUVMw6/summary-wlan.json) · [USB 汇总与分母](../agent_tmp/usb-ncm-eUVMw6/summary-usb.json)

**USB 唯一截止前超时拒片样本 `frame_index=3922`**。slice 0 在 `54.509798920 s` 入槽。slice 1/2 分别在 `54.518559963 / 54.519413036 s` acquire，距首片入槽 **8.761 / 9.614 ms**。两片均在 `54.524309837 s` poll 截止前到达，assembler 均记录 `DroppedStale(reason=timeout)`，该 poll 复用旧帧。此帧三片 `copy → encode` 最大 **8.629 ms**。slice 1 在 Rust `send` 内耗时 **6.701 ms**，其他两片为 **0.073 / 0.117 ms**，给出独立于 PC 编码尖刺的发包长尾样本。USB 组共 4 片因组帧超时被拒，现表的 `1` 按有完整证据的失败 poll 计数。[USB PC 发送记录](../agent_tmp/usb-ncm-eUVMw6/tx-usb.bin) · [USB Quest 原始记录](../agent_tmp/usb-ncm-eUVMw6/ncm-spike-usb-1796970222685810212-18447.bin) · [8.333 ms 阈值](../alvr/client_core/src/video_decoder/android.rs#L984) · [assembler 超时分支](../alvr-modules/crates/alvr_slice_stream/src/assembler.rs#L388) · [poll 截止起点](../alvr/client_openxr/src/stream.rs#L696)

## 3. PC 阶段 A–F 分层与根因边界

`copy → encode` 从每片 `CopySubresourceRegion + Flush` 的 CPU 返回到取到 bitstream、开始复制前。所有 PC 阶段用同一 QPC，按 `frame_index` + `slice_id` 贯通 Rust 发送。`Present` 用池提交时记录的原 `Present` QPC tick 关联，USB 稳态 **9,156/9,156** 次提交均配齐三片 A–F 和发送记录，WLAN 稳态 **9,180/9,180** 次。Quest 使用自己的单调时间，两端靠序号对齐。采集期间只写内存，窗口只输出汇总，停流时落盘。PC 写满上限，WLAN/USB 分别丢弃 **134,051 / 29,900 条**后段记录，最后可用提交序号为 **11,034 / 11,033**，本次稳态覆盖到 **10,040 / 10,008**。分析范围止于第 33 窗。[PC WLAN 原始记录](../agent_tmp/usb-ncm-eUVMw6/pc-wlan.bin) · [PC USB 原始记录](../agent_tmp/usb-ncm-eUVMw6/pc-usb.bin) · [PC WLAN 落盘日志](../agent_tmp/usb-ncm-eUVMw6/finish-wlan.log) · [PC USB 落盘日志](../agent_tmp/usb-ncm-eUVMw6/finish-usb.log)

USB 的尖刺定义为三片中任一 `copy → encode ≥14,000 µs`。正常列为成功取帧且未进入 miss 候选集合的帧，所以可能包含跨过 14 ms 的已呈现帧。尖刺与 miss 候选也是交叉集合。表格为 P50/P95/P99，单位 µs。`Present`、slot 和 staging 行按帧采样，其余 A–F 行按片采样。最后两行按帧采样。

| 阶段 / 边界 | 正常（8,984 帧） | 尖刺（50 帧） | miss 候选（9 帧） |
|---|---:|---:|---:|
| A · `Present` mutex wait | 0/0/0 | 0/0/0 | 0/0/0 |
| A · `AcquireSync` wait | 46/109/163 | 43/96/107 | 44/98/98 |
| A · keyed mutex hold | 97/152/202 | 94/138/197 | 99/120/120 |
| A · WaitForEncode / signal→encoder wake | 1/2/3 · 4/15/74 | 1/2/3 · 4/14/91 | 1/2/2 · 4/5/5 |
| A · SubmitFrame entry→slot ready / slot wait | 3/7/8 · 0/0/0 | 3/5/7 · 0/0/0 | 3/3/3 · 0/0/0 |
| A · slice copy 前 D3D submit mutex wait | 0/0/177 | 0/0/209 | 0/0/185 |
| B · Present `CopyToStaging` CPU | 76/126/174 | 74/117/173 | 78/101/101 |
| B · Present 两次 `Flush` CPU | 2/9/11 · 2/3/4 | 2/7/10 · 2/4/10 | 2/6/6 · 2/3/3 |
| B · 每片 `CopySubresourceRegion + Flush` CPU | 11/33/70 | 11/32/59 | 15/33/117 |
| C · worker notify→开始 | 4/16/86 | 4/13/80 | 4/17/72 |
| C · 上次 worker 完成→本次开始 | 6,698/9,121/10,154 | 6,447/8,784/10,152 | 6,678/9,089/10,152 |
| D · map/encode 前 D3D submit mutex wait | 180/348/425 | 170/347/442 | 178/327/480 |
| D · input map | 4/13/17 | 3/12/17 | 4/13/17 |
| D · `nvEncEncodePicture` | 123/192/249 | 120/196/266 | 124/238/287 |
| E · **NVENC completion event** | 6,620/8,590/8,908 | **15,624/26,800/29,413** | **19,681/29,413/29,613** |
| E · `nvEncLockBitstream` | 26/62/72 | 24/62/68 | 20/66/68 |
| F · bitstream copy/unlock/unmap | 5/18/23 | 5/21/81 | 5/7/23 |
| F · NAL 解析→Rust 入口 | 4/9/14 | 4/8/14 | 4/10/14 |
| F · Rust 入口→enqueue / enqueue→dequeue | 1/1/2 · 6/20/77 | 1/1/1 · 6/20/101 | 1/1/2 · 6/29/53 |
| F · socket `send` | 82/146/189 | 82/159/176 | 80/247/6,701 |
| 每帧最大 `copy → encode` | 8,695/9,169/10,795 | **17,006/28,949/30,031** | 22,917/30,031/30,031 |
| 同帧 `encode-done skew` | 3,121/3,326/3,433 | **3,176/3,340/3,365** | 3,102/3,329/3,329 |

- **阶段 E 归因。** 逐帧选出 `copy → encode` 最慢片，和该 slice 的正常中位数比较，C、D、E 各子阶段中最大增量在 USB **50/50**、WLAN **61/61** 个尖刺里均来自完成事件等待。USB **26/50** 帧三片相对各自正常中位数都增加至少 8 ms。全部 **27,468** 片走 direct input 和异步 NVENC，尖刺帧中 IDR 为 **0/50**。最慢片有 **0/50** 次在 worker 可开始时仍等它处理前帧。D3D11 内部锁没有独立观测，表中是应用的 `m_d3dSubmitMutex` 等待。[切片拷贝与 worker](../alvr-modules/cpp/server/win32_slice_encoder_pool.cpp#L434) · [direct NVENC 提交](../alvr/server_openvr/cpp/platform/win32/VideoEncoderNVENC.cpp#L355) · [wait 和锁取流](../alvr/server_openvr/cpp/platform/win32/NvEncoder.cpp#L728) · [Windows 等待调用](../alvr/server_openvr/cpp/platform/win32/NvEncoder.cpp#L1047)
- **GPU 完成边界。** Copy/Flush 后每片记录一次 `ID3D11Fence`，后续自然工作点调用 `GetCompletedValue`。USB 的 **0/50** 个最慢片在 E 开始前已观察到 fence 完成。**30/50** 在 E 返回前已观察到 copy 完成，之后至 E 返回尚有 **0.085 / 1.761 / 6.924 ms（最小 / 中位 / 最大）**。其余 **20/50** 首次观测晚于 E 结束，Top 5 全部属于这一组。后续观测受 poll 间隔影响，无法用该时刻推算 GPU 实际完成时刻。完成事件还包含 NVENC 队列执行、事件通知和线程恢复运行。数据支持整帧共享的完成等待尾部，缺少 GPU 队列/调度时间戳来确认尖刺开端究竟是上游渲染晚交还是 NVENC 调度。
- **Present 和客户端关联。** USB 尖刺帧的前一个 `Present` 间隔 P95 为 **14.177 ms**，接下一个间隔 P95 为 **22.401 ms**，正常帧对应为 **14.183 / 14.188 ms**。变化集中在尖刺之后，尚缺 SteamVR GPU 时间线来确定先后因果。USB **5/8** 个 miss 各有一个满足尖刺阈值的唯一候选（`3902、6923、7353、9500、9691`），其余 3 个无此关联。50 个 PC 尖刺仅 5 个落入这种失败 poll 的候选组。报告将此比例作为序号与时间窗关联。[汇总与 Top 5 原始字段](../agent_tmp/usb-ncm-eUVMw6/summary-usb.json)

## 4. USB Top 5 尖刺的双端逐片瀑布

按帧内最大 `copy → encode` 排序，单位 µs。A = `AcquireSync wait / hold / slice-copy D3D lock wait / slot wait`。B = `CopySubresourceRegion + Flush`。C = notify→worker。D = `D3D lock wait / map / encode call`。E = `completion event / bitstream lock`。F = `copy+unlock+unmap / NAL→Rust / Rust 入口→enqueue / enqueue→dequeue / send`。

| `frame_index` | slice | A | B | C | D | E | F | `copy → encode` |
|---:|---:|---|---:|---:|---|---|---|---:|
| 9691 | 0 | 41/107/0/0 | 19 | 5 | 30/6/151 | 26,800/62 | 6/5/0/29/247 | 27,068 |
| 9691 | 1 | 41/107/0/0 | 10 | 3 | 178/3/114 | 28,402/16 | 4/10/2/10/98 | 28,728 |
| 9691 | 2 | 41/107/0/0 | 9 | 3 | 283/3/104 | 29,613/14 | 4/4/0/5/49 | 30,031 |
| 3902 | 0 | 34/101/0/0 | 33 | 5 | 69/7/167 | 26,529/21 | 6/4/1/7/83 | 26,818 |
| 3902 | 1 | 34/101/0/0 | 15 | 3 | 229/5/122 | 28,202/51 | 4/3/1/53/159 | 28,626 |
| 3902 | 2 | 34/101/0/0 | 28 | 6 | 311/4/113 | 29,413/56 | 4/3/1/6/65 | 29,929 |
| 8390 | 0 | 107/108/0/0 | 17 | 4 | 29/4/148 | 25,483/48 | 11/7/1/11/118 | 25,729 |
| 8390 | 1 | 107/108/0/0 | 9 | 3 | 171/3/114 | 27,135/16 | 4/3/0/5/71 | 27,455 |
| 8390 | 2 | 107/108/0/0 | 8 | 3 | 278/2/110 | 28,488/57 | 3/4/0/5/39 | 28,949 |
| 5441 | 0 | 48/82/0/0 | 17 | 3 | 191/2/163 | 26,335/27 | 8/7/0/11/123 | 26,733 |
| 5441 | 1 | 48/82/0/0 | 11 | 6 | 11/4/147 | 24,860/52 | 9/7/0/9/87 | 25,094 |
| 5441 | 2 | 48/82/0/0 | 9 | 4 | 325/3/102 | 27,692/9 | 4/3/1/5/79 | 28,147 |
| 9500 | 0 | 34/84/0/0 | 28 | 4 | 28/5/139 | 23,014/66 | 23/14/1/5/83 | 23,273 |
| 9500 | 1 | 34/84/0/0 | 9 | 3 | 160/3/118 | 23,902/22 | 6/5/1/7/80 | 24,221 |
| 9500 | 2 | 34/84/0/0 | 8 | 3 | 274/1/84 | 24,706/58 | 5/4/0/7/41 | 25,135 |

下表 PC 以 `SubmitFrame` 入口为零，顺序为 `copy return / worker enter / event wait begin / bitstream available / send done / fence first seen`。Quest 以该帧第一片 RX 为零，顺序为 `RX / queued / output / acquire / assembler`。两列使用各自时钟。15 片均成功入槽。`†` 表示在失败 poll 的关联范围内，该帧最终仍齐片。

| `frame_index` | slice | PC 时间坐标（µs） | Quest 时间坐标（µs） |
|---:|---:|---|---|
| 9691 † | 0 | 26/38/231/27094/27382/40202 | 0/224/3103/3342/3352 |
| 9691 † | 1 | 45/55/354/28773/28897/40202 | 2116/2392/6642/6889/6897 |
| 9691 † | 2 | 61/72/465/30092/30154/40203 | 2560/2655/5191/5369/5380 |
| 3902 † | 0 | 40/57/307/26858/26960/41073 | 0/131/2506/2735/2746 |
| 3902 † | 1 | 69/80/441/28695/28915/41073 | 1865/1963/4334/4558/4563 |
| 3902 † | 2 | 105/132/563/30034/30113/41073 | 3088/3186/5629/5824/5832 |
| 8390 | 0 | 22/33/219/25751/25900/29376 | 0/127/2400/2632/2641 |
| 8390 | 1 | 39/49/341/27494/27578/29376 | 1561/1657/3715/3914/3919 |
| 8390 | 2 | 54/65/457/29003/29054/29376 | 3034/3123/5237/5589/5596 |
| 5441 | 0 | 23/33/393/26756/26906/28508 | 1661/1777/3837/4025/4030 |
| 5441 | 1 | 41/54/222/25135/25247/28508 | 0/118/2402/2584/2593 |
| 5441 | 2 | 57/70/502/28204/28296/28508 | 3077/3167/5261/5385/5390 |
| 9500 † | 0 | 34/49/226/23307/23433/27034 | 0/121/2513/2817/2827 |
| 9500 † | 1 | 56/66/352/24277/24376/27034 | 678/773/3950/4164/4169 |
| 9500 † | 2 | 71/80/441/25206/25263/27035 | 1522/1629/4894/5078/5082 |

相对于各自关联的 Quest poll 截止，`9691` 首片 RX 早 **0.475 ms**，最后一片入槽晚 **6.423 ms**。`3902` 首片 RX 早 **4.802 ms**，最后一片入槽晚 **1.031 ms**。`9500` 首片 RX 晚 **2.550 ms**，最后一片入槽晚 **7.632 ms**。三个样本都有阶段 E 长尾，首片 RX 与 poll 相位的关系各不相同。[两端字段及关联汇总](../agent_tmp/usb-ncm-eUVMw6/summary-usb.json)

## 5. 下一步单变量验证与环境复原

1. **将 USB NCM UDP 用作后续 PC 编码验证的对照链路。** 固定 72 Hz、三条带、30 Mbps 和现有阈值。每轮剔除前三窗，比较剩余 30 窗的正常 RX P95、`frame_poll_wait` P95/P99 和总 miss。本轮 USB 参考值为 **3.364 ms、21/303.5 µs、8/9,000**。若验证 WLAN，记录发送与接收偏斜及 socket 错误，保留同配置 WLAN 样本。
2. **先分解阶段 E 的 GPU 和 OS 等待，再选 PC 改动。** 在 `OvrDirectModeComponent.cpp`、`win32_slice_encoder_pool.cpp` 和 `NvEncoder.cpp` 保留 `frame_index` 标记，下一轮配合同机 ETW/GPU 调度与线程切换事件。给每片 fence 记录最近一次未完成和第一次已完成两端，避免在 encode worker 上阻塞查询。将上游 GPU copy 完成、NVENC 提交到完成通知、通知到 worker 运行三段对齐。若 GPU fence 确认早已完成，独立测试 NVENC 调度/上游 GPU 负载变量。验收看 `≥14 ms` 帧数、阶段 E P99、片间 skew 和 8 次 miss 的对应类型。本轮 GPU 观测给出了分段目标和上界，尚无可验证的硬件侧具体修复。
3. **独立复现 `3922` 型 socket 尾部。** 在 `alvr/server_core/src/connection.rs` 和 `alvr/sockets/src/lib.rs` 按同帧同片记录 `send` 内和后续接收重组的跨度。验证能否稳定复现单片发送尾部与截止前超时拒片，再考虑改发送路径。USB 仅 **1/9,000** 个 poll 有直接证据，当前样本不足以支持放宽组帧超时。

**测试环境。** RTX 4060 Laptop GPU，驱动 `610.88`，SteamVR `2.19.6`，Quest 2 Android 14（build `52202280028100150`）。主仓 `4be5f0af60cd31ac179745851731434f67f74315`，GPL 子模块 `36a1b7144249ccbfe03b0bccbf413e732e15ec41`，测试使用其上的 `frame_index` 生产工作树和临时诊断探针。生产阶段控制仍为 `0.6×` assembler、`0.8×` poll、同 NVENC 预设、同 pacer/码率反馈。两个 Release 构建成功。诊断 APK 本地和设备 SHA-256 均为 `73c7ae0006a58ed649362c676d947f59aea6f86af135f728fa15271ee3cd0d25`。两个 `vrserver` 实际加载 DLL 的 SHA-256 均为 `251caa1bf2fc4ee91d20ef26a78d365211c9fefaeee36f834322727963863a60`。[哈希](../agent_tmp/usb-ncm-eUVMw6/probe-hashes.txt) · [WLAN 模块](../agent_tmp/usb-ncm-eUVMw6/driver-wlan.json) · [USB 模块](../agent_tmp/usb-ncm-eUVMw6/driver-usb.json)

**复原。** 13 份源码与探针前备份逐字节相同，四个临时探针源码、Quest 模式文件和设备采集文件已移除。原有 `frame_index` 工作树保留。复原后的 `cargo check --locked --release -p alvr_server_openvr` 和 `cargo check --locked --release --target aarch64-linux-android -p alvr_client_openxr` 均通过。原 APK、原 PC DLL 哈希均匹配，`session_settings` 与备份相同，90 Hz 单流、USB NCM 设置原值 `true`、手动 IP 空列表。服务端已回到 `Streaming`，Quest `VrApi` 观察到 `90/90` 和 `91/90`。[源码核对](../agent_tmp/usb-ncm-eUVMw6/restore-source.txt) · [Windows check](../agent_tmp/usb-ncm-eUVMw6/restored-pc-check.log) · [Android check](../agent_tmp/usb-ncm-eUVMw6/restored-android-check.log) · [配置](../agent_tmp/usb-ncm-eUVMw6/restore-state.json) · [APK](../agent_tmp/usb-ncm-eUVMw6/restored-apk.txt) · [已加载 DLL](../agent_tmp/usb-ncm-eUVMw6/driver-restored.json) · [90 Hz 日志](../agent_tmp/usb-ncm-eUVMw6/restored-90hz.log)
