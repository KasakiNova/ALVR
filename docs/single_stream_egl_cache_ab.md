# Quest 2：单流 EGLImage 缓存与 Native Fence A/B

## 1. Before 提交固化

主仓库 Before：`9444098a8a4287ea975d9f6d5b9414e492345445`（完整 Git SHA-1），`feat(streaming): align HDR PQ and preserve true 10-bit SDR`。父提交为 `bcdc6f54a49548e705b67bb9c164b5850f827aae`。HDR 与 SDR10 共用 NVENC 配置、协商和 GLES staging/显示代码；将已验收版本作为一个里程碑固化，包含 [HDR 报告](hdr_pq_and_true_10bit_eval.md) 和 [SDR10 报告](sdr_true_10bit_impl_and_ab.md)，不含本轮单流重构。

入场时 `alvr-modules` 的 HEAD 确为 `dddb7fe67adecdf8405025ffd9eb03bcbf83ae4e`，但实际有四个未提交路径：Win32 切片 NVENC 门禁、nonlinear FFE HLSL/CSO 和切片 staging GLSL。它们属于既有 SDR10，先固化到 `3d43de5049208a2199ee698f642ae73ec2ed3835`，再由主仓库里程碑固定 gitlink。之后子模块保持干净，本轮共享 GLES 改造未改子模块。入场前已有的 `.gitignore` 改动和两个编辑器备份原样留在工作树，没有暂存或提交任何测试产物。主仓库固化后，除该独立改动和备份外无其他未提交路径；`git diff --check` 通过。

在任何单流源码改动前，从该提交构建正式 Before APK 和无探针 PC DLL，并完成 SDR8、SDR10、HDR 三组有线采样。首个 SDR8 尝试使用原 Error 级客户端日志过滤，缺少性能窗，已排除；正式 A/B 两边统一使用本地 Info，不转发客户端性能日志到 PC。

## 2. 共享 EGLImage、Reader 与 Fence 实现

| 路径 | 实现与所有权 |
| --- | --- |
| Reader 与代际 | `client_core/src/video_decoder/android.rs` 的 `acquire_image`、`ReaderGeneration`、`register_buffer_removal` 同时供单流和切片使用。初始化时按 EGL 能力选择 async/sync acquire。回调只读时间戳、AHB 句柄等元数据；buffer-removed 仅排队。Reader 销毁后提交 generation purge；解码器异常退出仍保持 Reader 有效直到 source 释放当前图像。 |
| 防 ABA 与有界缓存 | `graphics/src/video_import_cache.rs` 由既有切片缓存通用化，Android 默认与无 GPL feature 均编译。以 `(reader_generation, BufferKey)` 索引，优先 `AHardwareBuffer_getId`，失败回退指针。每个条目持有独立 AHB 强引用；失效、LRU 淘汰和 renderer 销毁均在当前 EGL 上下文执行 `glDeleteTextures → eglDestroyImageKHR → AHardwareBuffer_release`。队列满时整体失效，避免漏掉旧代。单流容量 64，SBS 3 容量 72。 |
| Acquire | 渲染开始先 `make_current`，再排空失效消息。`AcquiredImage` 保留原 acquire FD，仅克隆给 `prepare_surface` 使用：原件在未采样丢弃时交给 `AImage_deleteAsync` 作为 producer Fence，避免缓冲区过早回用；成功采样后由 release 路径关闭原件。克隆件只在现有 EGL wrapper 的导入边界移交，不由 Rust 再关闭。`eglWaitSyncKHR` 在采样前排 GPU server wait，不使用 `eglClientWaitSyncKHR`。等待或导入失败不覆写 staging。命中跳过 EGLImage 创建/销毁，在绘制前重新绑定 OES 纹理。 |
| Release | 单流双眼 Pass 1 最后一次采样之后才插入 completion native fence、flush 一次、导出一份 `OwnedFd`，交回 decoder 调 `Image::delete_async`，不为两个眼睛复制释放 FD。Pass 2 只读 staging，不再引用解码图。切片仍按 sampled mask 共用单帧 master fence；其丢帧和组帧规则不变。 |
| 失败回退 | 无导出 FD 就保留当前图像，累加 `rel_err` 并由窗口汇总告警。下轮 poll 前、解码器替换前和 teardown 前调用现有延迟回收：检查 GL sync，只有无法确认完成时走 `glFinish`，随后才允许原有延迟释放。正常 native-fence 路径不执行该屏障。缺扩展时使用同步 acquire，不把空 FD 当作已经完成的 GPU 采样。旧原生 C ABI 只有裸指针，没有提交完成回调，继续使用同步/非池化兼容路径，未更改 C 签名。 |
| 画质与观测 | 缓存与旧导入共用同一个 `draw_single` 和单流 `staging_fragment.glsl`（文件逐字节不变）。SDR8 保留 `16–235` OES 回补；Quest 2 SDR10 保留等效 mode 3 的 `64–940` 回补、RGB10 staging 和 TPDF；HDR 不开 SDR 补偿、用 16F 和 REC2020。300 帧同时输出缓存、acquire、release、Reader 池错误和既有阶段耗时。OpenXR 解绑/销毁顺序、FFR/色域复位、组帧、网络和 pacer 不变。 |

单测覆盖单流容量、相同 buffer key 跨代复用时只清旧代、失效队列溢出的整池保护，以及缺失 completion fence 时图像保持 pinned；真正 EGL 命中和 FD 归还由下表真机计数验证。

## 3. 90 Hz USB NCM A/B 与切片烟测

Quest 2、RTX 4060 Laptop、同一条已验证的 USB 3 短线和接口、同一 SteamVR 面板场景。UDP 视频、30 Mbps、90 Hz、客户端 FFR OFF（`VrApi Fov=0`）；PC FFE 保持原设置。A 与 B 每种模式的设置一致，使用同一份正式 PC DLL，只有 Quest APK 不同。每组剔除前三个 300 帧窗，取连续 15 窗（约 50 秒）；额外回切和 SBS 3 取 5 窗。窗口内 P50/P95/P99 再跨窗取中位数；`VrApi App` 与 GPU 频率取同窗口中位数。Pass 1/Pass 2 是不同 GPU elapsed query，不能相加，也不能当作 `VrApi App`。GPU 墙钟与采样边界的已知差异见[前次取证](eyesplit2_pass2_and_ffr_reset_report.md)。

| 组 | 窗 | Raw staging CPU µs P50/P95/P99 | Pass 1 GPU µs P50/P95/P99 | Pass 2 GPU µs P50/P95/P99 | App ms / GPU MHz | Deadline miss | 完整 / 复用 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| SDR8 A | 15 | 624 / 749 / 847 | 337 / 367 / 412 | 7541 / 7872 / 8103 | 5.565 / 441 | 16/4500 (0.356%) | 4484 / 16 |
| SDR8 B | 15 | 256 / 413 / 522 | 339 / 383 / 433 | 7556 / 7953 / 8322 | 5.550 / 441 | 20/4500 (0.444%) | 4480 / 20 |
| SDR10 A | 15 | 830 / 952 / 1126 | 381 / 427 / 465 | 8965 / 9435 / 9824 | 6.440 / 587 | 12/4500 (0.267%) | 4488 / 12 |
| SDR10 B | 15 | 283 / 448 / 525 | 389 / 426 / 472 | 9010 / 9432 / 9813 | 6.440 / 587 | 14/4500 (0.311%) | 4486 / 14 |
| HDR PQ A | 15 | 867 / 1026 / 1273 | 740 / 808 / 887 | 4838 / 4903 / 5035 | 5.510 / 587 | 13/4500 (0.289%) | 4487 / 13 |
| HDR PQ B | 15 | 290 / 497 / 622 | 760 / 827 / 909 | 4853 / 4917 / 5473 | 5.520 / 587 | 14/4500 (0.311%) | 4486 / 14 |
| SDR8 B 回切 | 5 | 293 / 454 / 580 | 356 / 410 / 451 | 51701 / 52200 / 52515 | 5.600 / 441 | 17/1500 (1.133%) | 1483 / 17 |
| SBS 3 B | 5 | 361 / 513 / 579 | 1381 / 1436 / 1446 | 3883 / 3901 / 3916 | 5.710 / 490 | 0/1500 (0.000%) | 1500 / 0 |

| 组 | wgpu submit CPU µs | xrEndFrame µs | frame_poll_wait µs | swapchain wait µs | 活跃 EGL mtrack KiB |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SDR8 A | 559 / 862 / 1036 | 202 / 326 / 430 | 15 / 21 / 74 | 2 / 3 / 4 | 171,920 |
| SDR8 B | 545 / 751 / 873 | 204 / 331 / 398 | 1 / 2 / 3276 | 2 / 3 / 4 | 282,128 |
| SDR10 A | 631 / 950 / 1111 | 219 / 353 / 428 | 17 / 28 / 939 | 3 / 3 / 4 | 173,744 |
| SDR10 B | 634 / 848 / 1013 | 219 / 363 / 448 | 1 / 2 / 3 | 2 / 3 / 4 | 263,568 |
| HDR PQ A | 695 / 1192 / 1455 | 351 / 483 / 579 | 16 / 26 / 1262 | 3 / 3 / 5 | 231,788 |
| HDR PQ B | 777 / 1135 / 1316 | 246 / 407 / 491 | 1 / 2 / 30 | 2 / 3 / 4 | 328,028 |
| SDR8 B 回切 | 637 / 864 / 1050 | 224 / 358 / 426 | 1 / 5744 / 8348 | 3 / 3 / 5 | 286,720 |
| SBS 3 B | 552 / 706 / 802 | 233 / 376 / 422 | 5 / 7 / 160 | 3 / 3 / 3 | 249,208 |

Raw staging CPU P50/P95 分别减少：SDR8 **59.0% / 44.9%**，SDR10 **65.9% / 52.9%**，HDR PQ **66.6% / 51.6%**。App 基本持平；不能把 CPU 收益说成降 miss：三组一共由 41/13,500 增至 48/13,500，且 SDR8 的 poll P99 变长。回切样本 Pass 2 算出的 52.2 ms 与 App 5.60 ms 和 90 Hz 持续出帧不符，仅保留读数，不定性成 GPU shader 退化。SBS 3 H.264 在 2560×1216 post-FFE / StrictAtomic 下与前序同类样本相符；本轮仅为 1,500 poll 烟测，不给跨版本完整切片 A/B 结论。

活跃 EGL mtrack 快照增加 **110,208 / 89,824 / 96,240 KiB**（SDR8 / SDR10 / HDR）。缓存保留 EGLImage、OES 和底层缓冲引用换取较低 staging CPU；这是会话内实测代价，不是重连泄漏，也不能仅用 EGL mtrack 将增量精确分摊到 EGLImage 与 BufferQueue。

| B 组 | Cache hit / miss / evict / invalidate | 活跃条目范围 | Acquire wait / 已就绪 / err | Release ok / err | Reader 池错误 |
| --- | ---: | ---: | ---: | ---: | ---: |
| SDR8 | 4478 / 2 / 0 / 0 | 25–25 | 0 / 4480 / 0 | 4480 / 0 | 0 |
| SDR10 | 4485 / 1 / 0 / 0 | 14–15 | 0 / 4486 / 0 | 4486 / 0 | 0 |
| HDR PQ | 4484 / 2 / 0 / 0 | 14–16 | 0 / 4486 / 0 | 4486 / 0 | 0 |
| SDR8 回切 | 1481 / 2 / 0 / 0 | 26–26 | 0 / 1483 / 0 | 1483 / 0 | 0 |
| SBS 3 | 4500 / 0 / 0 / 0 | 50–50 | 0 / 4500 / 0 | 1500 / 0 | 0 |

单流主对照 B 合计 **13,447 hit / 5 miss，99.963% 命中率，0 淘汰**。HDR 不是严格零 miss：15 窗中有两次新导入，缓存条目从 14 变到 16。各组 `native_fence_sync_active=true ahb_get_id_available=true`；实测 acquire 都已就绪，非零 `acq_waited` 和 completion 导出失败没有在 Quest 2 自然触发。A 不使用缓存及异步 release，不把缺失计数当作零。所有组 partial 均为 0。

链路：PC `fe80::9804:6882:9da2:40c2%6` ↔ Quest `fe80::78ca:284d:434f:2b4%usb0`，视频 UDP `9943 → 9944`；控制 TCP Quest 端 9944，逐组首尾套接字未变。下列字节增量为首尾核验快照（包含预热，不作为码率估算）：

| 组 | TCP PC 端口 | PC NCM TX B | Quest `usb0` RX B | Quest `wlan0` RX B |
| --- | ---: | ---: | ---: | ---: |
| SDR8 A | 58395 | 204,921,001 | 203,993,751 | 79,285 |
| SDR8 B | 18543 | 204,469,033 | 202,092,390 | 81,216 |
| SDR10 A | 33330 | 210,677,785 | 209,521,375 | 63,639 |
| SDR10 B | 14025 | 210,503,979 | 209,940,812 | 58,745 |
| HDR PQ A | 4767 | 190,180,113 | 187,905,838 | 60,292 |
| HDR PQ B | 58173 | 193,796,722 | 193,226,223 | 59,011 |
| SDR8 B 回切 | 23446 | 94,134,964 | 94,379,631 | 26,798 |
| SBS 3 B | 48732 | 82,320,545 | 81,007,603 | 27,407 |

## 4. 同 PID 重连、色域和画质

另跑资源闭环，等 `xr_stopped` 和 `network_stopped` 均落盘才切下一组。以下四个会话是同一 Quest PID **5434**，三次重连；PC 可按编码模式重启。活跃缓存为该会话最后一个 300 帧窗。

| 会话 | 实际色域 | Staging / XR swapchain | 活跃缓存条目 | 停止后 EGL mtrack KiB | `xr_stopped` / `network_stopped` FD |
| --- | --- | --- | ---: | ---: | ---: |
| H.264 SDR8 | REC709 | SRGB8 / SRGB8 | 26 | 107,400 | 221 / 219 |
| HEVC SDR10 | REC709 | RGB10_A2 / SRGB8，TPDF ON | 16 | 107,400 | 221 / 219 |
| HEVC HDR PQ | REC2020 | RGBA16F / RGBA16F，TPDF OFF | 16 | 107,400 | 221 / 219 |
| H.264 SDR8 | REC709 | SRGB8 / SRGB8 | 24 | 107,400 | 221 / 219 |

两阶段各有 14 个 FD 分类，分别逐项比较四次完整分类快照，两阶段都没有任何类别变化。HDR 退出的 `phase=lobby_reset requested=REC709 actual=Some(REC709)` 和下一次 SDR 会话均已核对。活跃缓存没有累积，且四次 teardown 回到与 A 相同的 EGL mtrack 基线。跨代精确清理另外由单测覆盖，不把新 renderer 的计数重置当作独立的泄漏证据。

B 组 SDR8、SDR10、HDR 三种模式各截取两张双眼合成画面（3664×1920）；SteamVR 面板和场景在六张截图均有效、非黑，两帧之间图像有变化，所查看的帧没有可见残留或撕裂。PC 记录 SDR10 为 NVENC `ABGR10(10->10)`，HDR 为 P010 Main 10、BT.2020 NCL/ST.2084/full；Quest 解析分别为 `OMX.qcom.video.decoder.avc` 和 `OMX.qcom.video.decoder.hevc`，格式和 shader 开关与 A 一致。此项是截图和链路日志烟测，不是逐像素 A/B、全时段黑闪监测或面板色度测量。

## 5. 构建、产物与环境复原

| 检查 | 结果 |
| --- | --- |
| Windows `cargo check --locked --release -p alvr_client_openxr -p alvr_server_openvr` | 默认、`--no-default-features` 均通过 |
| Android arm64 `cargo check --locked --release -p alvr_client_openxr --target aarch64-linux-android` | 默认、`--no-default-features` 均通过 |
| 主仓库 `cargo test --locked --workspace --lib` 和 `--bins` | 113 + 9 项通过。首次 OpenVR 测试缺运行库 `0xc0000135`，在进程 Windows PATH 加入项目现有 DLL 目录，未改动代码后重跑通过 |
| `cargo test --locked --manifest-path alvr-modules/Cargo.toml --workspace` | 34 项通过 |
| 正式 Windows DLL、A/B Android Release APK 构建和 APK 签名校验 | 通过 |

| 产物 | SHA-256 |
| --- | --- |
| Before 正式 APK（固化提交） | `618b1f99597003f95a58ebc435117cae3f00b671f17fdffdf3c6e0f9dd36fa04` |
| After 正式 APK（本地和 Quest `base.apk`） | `0c7188c38bb834274c869a6ee7ca517376321ff669f2a4d9dd7526359ba14263` |
| 双组及最终 SteamVR 实际加载的 `driver_alvr_server.dll` | `ba03923e3c44019d0702325a366c83170af2b96229f22e4a89ade6e3af692b7f` |

交付时设备保留 After 正式 APK，PC 保留同一正式 DLL；核对载入模块路径和哈希。原 `session_settings` 全字段复原，USB functions 恢复为空；Quest PID 5434 回到原 90 Hz、H.264 30 Mbps、WLAN 单流 `Streaming`，`VrApi` 记录 `FPS=90/90`。本轮无临时生产探针或抓流；采集脚本、截图和实验副本清理，保留[指标汇总](../agent_tmp/single-cache-ab/results.json)、[FD 分类快照](../agent_tmp/single-cache-ab/reconnect-fd-classes.json)与采样日志。单流改造未混入 Before 提交。
