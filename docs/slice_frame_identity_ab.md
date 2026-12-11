# 切片帧身份：PC 重复提交取证与 A/B 验收

## 1. PC 重复提交：已证实的范围

[既有 RCA](slice_tail_and_disconnect_rca.md#2-三条带-121-deadline-miss-分层归因)在 72 Hz 三条带 SBS 稳态记录到 **23,882 次提交、23,367 个目标时间戳、202 个重复键、515 次额外提交（2.16%）**。其中 **82/813（10.1%）** 次 miss 直接观察到同一个已呈现 `target_timestamp_ns` 的三片在截止前到达却全被拒；**424/813（52.2%）** 是与重复键相关的区间上界，不是因果占比。另有历史 Wave 2 的 12.149%，不能与上述数据或本轮候选直接相减。

从[历史原始 PC copy trace](../agent_tmp/slice-rca-H1XcNe/three-copy.csv)独立重算连续重复长度：每次提交只取 `slice_id=0`，排除 `target_timestamp_ns=0`，按 PC `submit_us` 排序，连续相同键算一段。这个统计覆盖**整段采集（含非稳态）**，不是上表稳态 78 窗，也没有静止/动态标签。整段 24,675 次、24,030 个唯一键、645 次额外提交。[直方图原始输出](../agent_tmp/frame-identity-hSvCYk/historical-repeat-runs.json)

| 连段长度（含首次提交） | 段数 |
|---|---:|
| 2 | 35 |
| 3 | 40 |
| 4+ | 135（128 段为 4、6 段为 5、1 段为 123） |

[SubmitLayer / Present](../alvr/server_openvr/cpp/platform/win32/OvrDirectModeComponent.cpp#L218-L282)只在本轮首个 layer 匹配 pose；`Present` 消费 layer 计数，并保留重复键分支旁的注释 `return`。若没有新的 `SubmitLayer`，不会刷新目标键。[PoseHistory](../alvr/server_openvr/cpp/alvr_server/PoseHistory.cpp#L46-L80)在时间窗内按 3×3 旋转矩阵平方误差找最近项，平局保留更新项；平移未参与匹配。即便输入发生变化，仍可能选到同一历史项，不能仅以同时间戳证明像素没有变化。

临时 PC 探针每 300 次 `Present` 汇总新 layer、双眼各层纹理句柄、同步纹理、HMD 矩阵、命中误差/历史槽位及重复连段。不读取像素；换槽位且有新 `SubmitLayer` 证明是新提交，不能证明像素逐块都变了。

| 操作者标记的完整窗口（PC 当地时间，列窗口结束） | 提交 | 相邻同 pose 键 | 新 layer + 换双眼槽位 + 逐字节相同姿态 | 无新 layer（同/不同 sync） | 连段 2 / 3 / 4+ |
|---|---:|---:|---:|---:|---:|
| 静置 13:22:03.628–13:22:28.128（7 窗） | 2,100 | 14（0.67%） | 14/14（100%） | 0 / 0 | 6 / 1 / 2 |
| 佩戴持续转头 13:22:56.712–13:23:17.127（6 窗） | 1,800 | 3（0.17%） | 3/3（100%） | 0 / 0 | 3 / 0 / 0 |

只取操作者动作区间内的完整窗口，剔除提示开始、动作转换和结束后可能混入的窗口。两组重复样本 `changed_sync=0`，没有输入矩阵实际变化却重复命中旧键的记录。17 次匹配旋转误差均为零；静置命中均在最新槽位，转头有一例命中落后 3 槽、目标时间距队头 13.862 ms。静止与动态的重复率只描述本次两段样本。**不启用提前 `return` 或跳编码**：静置时也实测有新提交复用旧姿态，直接丢重复键会误丢新提交。

[静置原始日志](../agent_tmp/frame-ab-9ZNaz9/pc-static.log) · [转头原始日志](../agent_tmp/frame-ab-9ZNaz9/pc-dynamic.log) · [分类汇总](../agent_tmp/frame-ab-9ZNaz9/pc-classification.json)

```text
13:22:24.044 [INFO] [frame-id-probe] n=300 repeats=7 no_layer_same_sync=0 no_layer_changed_sync=0 new_layer_same_eyes=0 new_layer_changed_eyes=7 changed_sync=0 exact=7 tiny=0 changed_pose=0 no_pose=0 moving=152 runs_2=2 runs_3=1 runs_4plus=1 pose_lag_us_sum=0 pose_slot_sum=0 pose_error_sum=0
13:23:08.962 [INFO] [frame-id-probe] n=300 repeats=1 no_layer_same_sync=0 no_layer_changed_sync=0 new_layer_same_eyes=0 new_layer_changed_eyes=1 changed_sync=0 exact=1 tiny=0 changed_pose=0 no_pose=0 moving=136 runs_2=1 runs_3=0 runs_4plus=0 pose_lag_us_sum=13862 pose_slot_sum=3 pose_error_sum=0
```

## 2. 帧身份改动与回归验证

- Windows/Linux 切片编码池每会话从 `1` 分配 `frame_index`。同一次提交的所有切片共享该值；已有 C ABI、NAL 回调、`SliceVideoPacketHeader.frame_index` 原样传递。遇到非同步返回的编码器，按输出携带的 codec 时间标记取回其**原提交**的 index、姿态时间戳与计时，不能用当前调用的提交信息标记上次输出。视频的 `target_timestamp_ns` 未改写。
- Android 每片独立用 codec 伪 PTS 查回 `(frame_index, target_timestamp_ns)`，只消费对应条目。相同目标时间戳及乱序回调不会互相覆盖。组帧、最新完整帧淘汰与 stale/重放保护按 index；同 index 的跨片时间戳必须一致，同 index/slice_id 的重复输入只占一个位置。原始时间戳仍给渲染姿态查询。
- 客户端切片统计分开按 index 记录，不覆盖一帧之外的统计；缺失姿态采样不伪造时延。服务端可按 index 关联 CSV 和切片统计。完整帧 index 通过统计消息可选的 8 字节小端 payload 携带，既有 header 不变；无 payload 时只回退到无歧义的时间戳关联。CSV 的 `frame_index` 追加到末列。deadline miss 沿用既有 header/时间语义，不发送推测的目标帧身份；原版单流不附加此 payload。
- `0.6 ×` 组帧超时、`0.8 ×` render poll、`PartialCarryover`、SDR range、pacer/码率反馈和 Wave 3 均未变。GPL 子模块未新增 EGL/GLES/NDK 依赖。

| 验证项 | 结果 |
|---|---|
| Windows x64 Release，client OpenXR + OpenVR driver，`slice-stream-gpl` 关 / 开 | 均通过 `cargo check --locked --release` |
| Android arm64 Release，client OpenXR，`slice-stream-gpl` 关 / 开 | 均通过 `cargo check --locked --release` |
| GPL 子模块全测 | 34/34；同 pose 时间戳的帧 10 和 11 各自呈现、帧 10 晚片拒绝、重复片/超时淘汰，以及同 index 的时间戳冲突保护均通过 |
| 客户端切片统计 + PTS 映射 | 4/4；复用时间戳统计独立、IDR 归帧、无姿态样本不记时延、PTS 乱序恢复 |
| PC Release DLL + Quest Release APK | 构建成功；候选 APK 实际安装、启动，本地及设备 SHA-256 一致 |

同 pose 两帧的回归用例在旧组帧逻辑下先失败（`two slices of the new frame`），修改后通过。[RED](../agent_tmp/frame-identity-hSvCYk/regression-red.log) · [GPL 测试日志](../agent_tmp/frame-identity-hSvCYk/modules-test.log) · [APK 安装哈希](../agent_tmp/frame-identity-hSvCYk/installed-sha256.txt)

## 3. Quest 2 三条带单变量 A/B

同一 Quest 2、同一个 PC `vrserver` PID `6008` 和生产 DLL，同一个 Quest Release 诊断 APK（PID `17252`），按 A→B 顺序采样。断开后读模式文件，**只切换 assembler 键**：A 用原 `target_timestamp_ns`，B 用 `frame_index`；两组 PTS、原姿态/统计时间戳、线上的帧 ID、缓冲二进制观测点一致。PC 分类探针不在 A/B 驱动中。两组都是 72 Hz、H.264、三条带 SBS `2560×1216` post-FFE、`StrictAtomic`、重叠 16 px／羽化 12 px、恒定 30 Mbps；WLAN、视频/统计 UDP、USB NCM 关闭。各记录 33 窗，统一剔除前 3 窗；组帧 trace 与原窗口 miss 计数逐窗匹配。单次顺序 A/B，环境波动和姿态轨迹未做随机化或机械复现，不把全部改善归因给一种机制。

| 指标（各 30×300 = 9,000 个 poll） | A：时间戳 | B：帧序号 |
|---|---:|---:|
| 整体 deadline miss | 434（4.82%） | 313（3.48%，−1.34 个百分点／相对 −27.9%） |
| `frame_poll_wait` 各窗 P50 / P95 / P99 中位数（µs） | 4 / 5,378.5 / 11,128.5 | 4 / 4,940.5 / 9,795 |
| 完整 / 复用 / partial | 8,566 / 434 / 0 | 8,687 / 313 / 0 |
| 一整帧三片均被 stale 拒绝，且是新 index 复用已呈现 pose 键 | 202 帧（606 片） | 0 |
| 本次 poll 缺帧，且至少一组上述三片在前次取帧后、本次截止前已全到 | 82 / 434 | 0 / 313 |
| 连续呈现同一 pose 键但 index 严格变大的次数 | 0 | 124 |
| 已取帧的切片来自不同线上 index / 相邻取帧 index 不增 | 71 / 0 | 0 / 0 |
| `egl_cache` 活跃项 / miss / evictions | 51/72；0 / 0 | 50–53/72；3 / 0 |
| `native_fence acq_err / rel_err`；`max_images_acquired_errs` | 0 / 0；0 | 0 / 0；0 |

两个 A/B 指标 `202` 和 `82` 分母不同：第一个数线上 `frame_index`，第二个数失败的显示轮次，一轮可包含不止一个被拒的帧。B 保留正常淘汰：全部 `DroppedStale` 切片 A/B 为 **917 / 158**。B 有一片恰好也复用了上一已呈现 pose，但同 index `8231` 的另两片已接受，迟片距首片 **8.681 ms**，超过 **8.333 ms** 组帧超时；不是重复键拒绝。B 的 3 次 EGL cache miss 分布在两窗，活跃项从 50 长到 53，之后无 cache miss、无 evictions，未看到 LRU 抖动。数据中的 82 次为本次 A 现测，与旧 RCA 的 82/813 是不同分母、不同会话。

[A 窗口原文](../agent_tmp/frame-ab-9ZNaz9/quest-a.log) · [B 窗口原文](../agent_tmp/frame-ab-9ZNaz9/quest-b.log) · [双端配置与协商](../agent_tmp/frame-ab-9ZNaz9/pc-ab-full-session.txt) · [统计、帧级样本和对齐结果](../agent_tmp/frame-ab-9ZNaz9/summary.json) · [B 剩余单片原始记录](../agent_tmp/frame-ab-9ZNaz9/b-single-stale-evidence.txt)

## 4. 同进程重连、佩戴画质与复原

两次受控 B→B 通过服务端 `Disconnecting`，Quest PID `17252` 不变并重新 `Streaming`。各轮等待至少四个 300 帧窗口后读取资源。稳态 FD 是外部 `/proc/<pid>/fd` 瞬时计数，`self_fd_total` 比较固定的 `network_stopped` 相位。

| 采样 | EGL mtrack（KiB） | Graphics（KiB） | 稳态打开 FD | `network_stopped` 自计 FD |
|---|---:|---:|---:|---:|
| 重连前 | 249,288 | 269,476 | 376 | — |
| 第一次重连 | 254,124 | 274,284 | 385 | 221 |
| 第二次重连 | 254,124 | 275,124 | 388 | 221 |

两个 teardown 的 **全部 FD 分类一致**，包括 `eventfd=36`、`eventpoll=8`、`sync_file=1`、`ashmem=38`、`dmabuf=12`、`socket=12`。EGL mtrack 第一次重连后增加 4,836 KiB，第二次不再增加；主 B 会话中另有 254,204 KiB 稳态样本。稳态打开 FD 快照并未持平；固定 teardown 相位未发现跨会话残留增长，不能把这两次样本外推为长期稳定。佩戴者缓慢/快速转头，未见跨片错位、撕裂或旧画面倒放；同一佩戴区间覆盖的两个 session 合计 **11,117 个已取帧，跨 index 混片和 index 回退均为 0**（每次重连重置序号）。[重连 1 原文](../agent_tmp/frame-ab-9ZNaz9/controlled-reconnect-1.log) · [重连 2 原文](../agent_tmp/frame-ab-9ZNaz9/controlled-reconnect-2.log) · [FD 分类](../agent_tmp/frame-ab-9ZNaz9/controlled-teardown-fd-classes.jsonl) · [佩戴区间帧级核对](../agent_tmp/frame-ab-9ZNaz9/visual-trace.txt)

基线主仓 `4be5f0af60cd31ac179745851731434f67f74315`、GPL 子模块 `36a1b7144249ccbfe03b0bccbf413e732e15ec41`；候选为其上的工作树，未提交。上次 SteamVR `27062` 冲突已在本轮开始前恢复；开测和复原后均检查了实际 90 Hz Streaming。

| 产物 | SHA-256 / 验证 |
|---|---|
| [A/B 共享 APK](../agent_tmp/frame-ab-9ZNaz9/frame-ab.apk) | `32bcdcd2df56c0e08088067e9e003256b84d80ab50e661153384e0fa9b870743`；与设备 `base.apk` 相同，两组同 APK/PID |
| [生产 PC DLL](../agent_tmp/frame-identity-hSvCYk/frame-index-driver.dll) | `75237c798356212671564cfa5f6bd5817e4a7d44fd5a392d4660539a03519a01`；`vrserver` 已加载的模块路径与 SHA-256 均核对 |
| [生产 Release APK](../agent_tmp/frame-identity-hSvCYk/frame-index-quest.apk) | `6450dab7a57ad119e047bdf8e65964cfada8981f943f0135ccb7cbb68f952360`；上轮版本已实际安装验证哈希，真机 A/B 使用上表共享诊断版 |

实验结束后恢复原版 DLL、APK、`session_settings`、90 Hz 单流、USB NCM 原值 `true` 和原始手动 IP 空列表；服务端 `Streaming`，Quest `VrApi` 实测 `90/90` 或 `91/90` 且 `TA=0/70/70`。临时 Android 源码改动已逐字节复原，设备的模式文件和二进制 trace 已删除。PC 临时分类 DLL 已撤下，不保留任何每帧日志或超时/pacer 策略改动。[加载模块证据](../agent_tmp/frame-ab-9ZNaz9/live-driver.txt) · [复原配置](../agent_tmp/frame-ab-9ZNaz9/restore-state.json) · [复原后 90 Hz 设备日志](../agent_tmp/frame-ab-9ZNaz9/restored-90hz-quest.log) · [复原后加载的 DLL](../agent_tmp/frame-ab-9ZNaz9/restored-driver-live.txt)
