# unbezel 性能预算与门控规范（Performance Budget & Gate）

`unbezel` 的核心体感标准是：**让跨设备的键鼠操控像插在同一台电脑上一样无感、不漂、不卡键，且后台零存在感。**
因此性能不是“做完功能再优化”，而是从 M0 起写进仓库、随每次改动自动阻断回归的硬门控。

---

## 一、门控分级原则

| 类别 | 说明 | 阻断策略 |
| :--- | :--- | :--- |
| **Deterministic Gate（确定性门控）** | 线缆帧字节数、结构体内存大小、热路径堆分配次数（0 alloc）。与宿主机 CPU 负载无关，永不误报。 | 挂入 `cargo test --workspace`，**任何违背直接测试失败**。 |
| **Timing & Throughput Gate（Release 延迟/吞吐门控）** | 热路径 `p99` 微秒延迟与持续吞吐（events/sec）。仅在 `--release` 模式下考核。 | 挂入 `cargo perf-gate` / `scripts/gate.*`，**超硬门控非零退出**。 |
| **Target（工程目标）** | 理想水平（用于持续优化和对比趋势，通常比 Hard Gate 严格 3×~10×）。 | 输出在报告中对比展示，不因 CI 轻度抖动误杀。 |

---

## 二、全阶段性能预算总表（M0 → M4）

### M0：核心协议与状态机（当前已激活门控）

| 指标项 | Target（目标） | Hard Gate（阻断阈值） | 门控类型 | 设计依据 |
| :--- | :---: | :---: | :---: | :--- |
| 热路径堆分配（`LocalPointerMove` / `RemotePointerDelta` / `LocalKey` / `LocalMouseButton`） | `0 allocs` | **`0 allocs`** | Deterministic | 避免 1000Hz 鼠标与 OS 底层钩子触发分配器锁争用和尾延迟毛刺 |
| 热路径编解码堆分配（`encode_frame_into` + `decode_frame`） | `0 allocs` | **`0 allocs`** | Deterministic | Datagram 零分配序列化直发 QUIC |
| `DatagramFrame::PointerDelta` 线缆字节数 | `<= 12 B` | **`<= 16 B`** | Deterministic | 单 MTU 可承载极小包，降低 Wi-Fi 空口竞争 |
| `DatagramFrame::Scroll` 线缆字节数 | `<= 12 B` | **`<= 16 B`** | Deterministic | 高频触控板双指滚动不膨胀 |
| `ControlMessage::Key` / `MouseButton` 线缆字节数 | `<= 6 B` | **`<= 8 B`** | Deterministic | 高优可靠控制流保持极简帧头 |
| `ControlMessage::Heartbeat` 线缆字节数 | `<= 10 B` | **`<= 12 B`** | Deterministic | 每 100ms 双向保活带宽可忽略 |
| `ControlMessage::ClipboardOffer`（典型 3 MIME） | `<= 96 B` | **`<= 160 B`** | Deterministic | 惰性剪贴板只广播元数据，绝不夹带大内容 |
| `size_of::<DatagramFrame>()` | `<= 16 B` | **`<= 24 B`** | Deterministic | 热路径帧保持单 Cache Line 1/3 内 |
| `LocalPointerMove` 单次处理延迟（release） | `p99 <= 1 µs` | **`p99 <= 10 µs`** | Release Gate | 占 1000Hz 鼠标 1ms 周期 `< 1%` |
| `RemotePointerDelta` 单次处理延迟（release） | `p99 <= 1 µs` | **`p99 <= 10 µs`** | Release Gate | 远端操控高频路径极低抖动 |
| `LocalKey` Win↔Mac 翻译处理延迟（release） | `p99 <= 2 µs` | **`p99 <= 15 µs`** | Release Gate | 按键处理零感知延迟 |
| `PointerDelta` 编解码往返延迟（release） | `p99 <= 0.5 µs` | **`p99 <= 5 µs`** | Release Gate | 协议编解码不构成网络延迟瓶颈 |
| `RemotePointerDelta + encode_frame_into` 持续吞吐 | `>= 1,000,000 ev/s` | **`>= 200,000 ev/s`** | Release Gate | 相比 1000Hz 鼠标保留 `>= 200×` 余量 |

### M1：QUIC 传输层与自愈发现（已激活本地回环实测门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| 同局域网/回环 QUIC Datagram RTT（`net.quic_datagram_rtt_p99`） | `p99 <= 2.5 ms` | **`p99 <= 5.0 ms`** | Release Gate | Win ↔ Mac 5GHz Wi-Fi / 有线直连 & 本地回环实测 |
| Bulk 大文件满载并发下的光标 Datagram RTT（`net.quic_datagram_under_bulk_p99`） | `p99 <= 300 µs` | **`p99 <= 1000 µs`** | Release Gate | 8 MiB Bulk Stream 并发下验证三信道隔离，大文件不拖卡鼠标（10× 收紧） |
| 休眠唤醒 / 重启无感自愈重连时间（`net.self_heal_reconnect_ms`） | `<= 30 ms` | **`<= 150 ms`** | Release Gate | 服务端骤断重启 → 自动重连并恢复首帧 Pong（10× 收紧） |
| 0-RTT 会话票据热重连延迟（`net.zero_rtt_reconnect_ms`） | `<= 8 ms` | **`<= 20 ms`** | Release Gate | 复用客户端 `QuicNode` 缓存 TLS 1.3 会话票据，服务端骤断同身份同端口重启 → `connect + 首帧 Pong` 3 次中位数（Wave 2） |
| 断网/心跳丢失防卡键自动释放响应 | `<= 320 ms` | `<= 360 ms` | M0/M1 协同 | 配合 300ms 心跳超时 |

### M2：Win / Mac 平台输入与后台资源（已激活 4 项 Release 门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| OS 输入钩子回调驻留时间（`platform.hook_callback_p99`） | `p99 <= 100 µs` | **`p99 <= 500 µs`** | Release Gate | 非阻塞 `HookDispatcher` 零锁分发，杜绝触发 Windows 钩子超时卸载 |
| 4K 截图双线性缩放 + PNG 编码（`platform.capture_4k_resize_encode_ms`） | `<= 25 ms` | **`<= 60 ms`** | Release Gate | 3840×2160 RGBA → 1280×720 双线性缩放 + PNG 编码（3 次中位数） |
| 本地剪贴板稳态元数据轮询延迟（`platform.clipboard_meta_poll_p99_us`） | `p99 <= 200 µs` | **`p99 <= 1000 µs`** | Release Gate | 连续 20 次稳态 `read_local_meta()` 延迟，禁止轮询拉起子进程 |
| 原生主屏抓图 + 缩放编码延迟（`platform.native_capture_ms`） | `<= 50 ms` | **`<= 120 ms`** | Release Gate | `create_local_screen_capture()` 实机抓图（`max_width=1280` 1 次预热 + 3 次中位数；仅 OS 返回 `PermissionDenied` 时 `SKIP(n/a)`）（Wave 2） |
| 空闲常驻 CPU 占用 | `<= 0.1%` | `<= 0.5%` | 真机巡检 | 开机后台静默运行无感知 |
| 250Hz 持续滑动鼠标 CPU 占用 | `<= 1.5%` | `<= 3.0%` | 真机巡检 | 不影响笔记本续航与风扇噪音 |
| Daemon 常驻内存（RSS） | `<= 20 MB` | `<= 35 MB` | 真机巡检 | 远低于 Electron/WebView 方案 |

### M3：惰性剪贴板与空间中转架（已激活 5 项 Release 门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| 25MB 截图复制后未粘贴时的线缆流量（`m3.lazy_clipboard_25mb_idle_wire`） | `<= 256 B` | **`<= 512 B`** | Release Gate | 校验 `eager_reads == 0` 且仅广播轻量元数据 |
| 16MB 磁盘→QUIC→磁盘 BLAKE3 文件吞吐（`m3.shelf_file_blake3_mib_s`） | `>= 600 MiB/s` | **`>= 350 MiB/s`** | Release Gate | 端到端流式 BLAKE3 校验 + 路径防穿越 + 原子落盘（10× 收紧） |
| 32MB 大文件并发下小截图接收延迟（`m3.bulk_concurrent_screenshot_ms`） | `<= 15 ms` | **`<= 40 ms`** | Release Gate | 同一会话并行发 32 MiB 货架文件与小截图，验证 Lane-3 流并发与优先级不被队头阻塞 |
| 32MB 可压缩日志磁盘→QUIC→磁盘有效吞吐（`m3.compressible_bulk_mib_s`） | `>= 2000 MiB/s` | **`>= 1200 MiB/s`** | Release Gate | 真实结构化 JSONL 日志端到端 `ShelfFile` 传输，校验完整解压后字节数与 BLAKE3 哈希（Wave 2） |
| 64MB 不可压缩高熵大文件磁盘→QUIC→磁盘吞吐（`m3.large_file_64mb_mib_s`） | `>= 1100 MiB/s` | **`>= 950 MiB/s`** | Release Gate | xorshift64* 高熵不可压缩二进制文件端到端 `ShelfFile` 传输，验证真实裸流吞吐与 BLAKE3 哈希（Wave 2） |

### Stability：故障隔离与防卡死稳定性门控（已激活 5 项 Release 门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| Lane-3 畸形/恶意流故障自愈（`stability.bulk_fault_recovery`） | `>= 1 ok` | **`>= 1 ok`** | Release Gate | 注入路径穿越 `../escape.txt` 与非法流标签后无需重连，同会话后续有效剪贴板流正常送达 |
| 慢节点控制流阻塞隔离（`stability.slow_peer_isolation_p99_us`） | `p99 <= 1000 µs` | **`p99 <= 5000 µs`** | Release Gate | Peer B 握手后永不读控制流并打满广播，健康 Peer A 控制面 RTT 仍无卡顿（3s 超时防挂死） |
| 乱序 Warp 丢弃、断连防卡键与悬空 RPC 清理（`stability.stale_warp_and_stuck_key_free`） | `<= 0 err` | **`<= 0 err`** | Release Gate | (i) 乱序旧 `PointerWarp(seq=5)` 不覆盖新坐标；(ii) 5 轮快速断连/重连零残留按键/鼠标键；(iii) 断连后挂起远程截图/状态 RPC 立即失败不挂死 |
| UDP 混沌丢包乱序抖动稳定性（`stability.chaos_loss_reorder_anomalies`） | `<= 0 err` | **`<= 0 err`** | Release Gate | 进程内确定性 UDP 混沌代理注入 3% 丢包 + 5% 乱序 + 2–8 ms 抖动，并发 150 `PointerDelta` + 乱序 `PointerWarp(50→20)` + 30 按键事件 + 4 MiB `ShelfFile` 传输，零旧坐标覆盖/卡键/文件损坏/断连（Wave 2） |
| 双向同时重连撞车收敛延迟（`stability.glare_reconnect_convergence_ms`） | `<= 100 ms` | **`<= 500 ms`** | Release Gate | 连续 3 轮 A↔B 并发双向连接与同时 `AddPeer` 撞车竞争，验证不触发互相替换双杀且双向 `GetRemoteState` RPC 在 1500ms 内收敛（Wave 2） |

### M4：音频汇流（M4 接入实测门控）

| 指标项 | Target | Hard Gate | 说明 |
| :--- | :---: | :---: | :--- |
| 端到端音频延迟（采集 → Opus → QUIC → 播放） | `<= 35 ms` | `<= 50 ms` | 视频会议与日常音画同步无违和感 |

### USP 极限串流协议性能预算与门控（USP v1 + v2：4 项确定性门控 + 16 项 Release/硬件门控）

USP（Unbezel Stream Protocol v1/v2，见 [usp-protocol-rfc.md](usp-protocol-rfc.md)）通过独立加密 UDP 媒体面、固定 16B 小端帧头 + 0B 线缆 Nonce、0-RTT HKDF-SHA256 密钥派生、纯安全 Rust 系统化 Cauchy Reed-Solomon FEC、以及 `BlitOp + 4:4:4 YCoCg-R` 桌面混合编码，与 Unbezel 既有 mTLS QUIC 键鼠控制面完全隔离。以下 20 项门控（12 项 USP v1 + 8 项 USP v2 新增/升级）已永久接入 `crates/unbezel-perf` 与 `scripts/gate.*`：

| 指标项 | Target（目标） | Hard Gate（阻断阈值） | 门控类型 | 设计与实测验证依据 |
| :--- | :---: | :---: | :---: | :--- |
| USP 线缆帧头字节数（`usp.header_wire_bytes`） | `<= 16 B` | **`<= 16 B`** | Deterministic | 精确 16B Little-Endian 帧头 + 16B AEAD Tag + 0B 线缆 Nonce（总加密开销 32B，校验完整编解码往返） |
| USP 稳态热路径堆分配（`usp.zero_alloc_hot_path`，v2 扩展） | `0 allocs` | **`0 allocs`** | Deterministic | `CountingAlloc`（配正例分配金丝雀测试）覆盖 Header+Nonce+`FeedbackAck`、AES-128-GCM 原地加解密、Cauchy RS FEC、`FrameRingReassembler + UspCc`、`HybridEncoder` 1080p 滚动/静止 + `Compositor`、`CursorPacket::Move/Shape` + LRU、`AudioFrameHeader` + `ImaAdpcmAudioCodec` + `AudioJitterBuffer` + PLC + `AvSyncTracker`、`split_annexb_into_blocks` |
| 帧头 + 确定性 Nonce 编解码吞吐（`usp.header_throughput_mpps`） | `>= 100.0 M/s` | **`>= 30.0 M/s`** | Release Gate | `black_box` 下 500 万次 `encode_header_into + build_aead_nonce_from_wire + decode_header` 吞吐 |
| Cauchy RS FEC 四丢包恢复吞吐（`usp.fec_cauchy_k16_m4_gbps`） | `>= 2.0 GB/s` | **`>= 0.8 GB/s`** | Release Gate | `K=16, M=4, 1452B` 符号 4 处擦除重建吞吐，校验重建结果逐字节一致（`#![forbid(unsafe_code)]`） |
| 帧重组器 + 拥塞控制包处理速率（`usp.reassembler_cc_mpps`） | `>= 10.0 M/s` | **`>= 3.0 M/s`** | Release Gate | `FrameRingReassembler + UspCc` 80 万包（50,000 帧）连续处理速率 |
| 1080p60 IDE 滚动带宽压缩比 vs 20 Mbps 视频（`usp.hybrid_scroll_vs_20mbps_x`） | `>= 150.0 x` | **`>= 100.0 x`** | Release Gate | 60 帧 1080p60 代码滚动 `BlitOp + 4:4:4 YCoCg-R` 实测线缆字节数对比 20 Mbps 全帧视频，强制校验 `0` 像素误差与静止帧 `0 B/f` |
| 1080p60 IDE 滚动带宽压缩比 vs 旧版 PNG（`usp.hybrid_scroll_vs_png_x`） | `>= 500.0 x` | **`>= 200.0 x`** | Release Gate | 同源 1080p60 滚动帧直接对比 Unbezel 既有 `encode_rgba_png` 输出体积，校验 PNG 有效性与 `0` 像素误差 |
| 0-RTT 加密 UDP 媒体通道建连延迟（`usp.udp_zero_rtt_setup_ms`） | `<= 2.0 ms` | **`<= 5.0 ms`** | Release Gate | 9 轮中位数：双端 HKDF-SHA256 派生 + 调优 UDP 绑定 + 线程就绪 + 首包 AES-128-GCM 鉴权送达 |
| 加密 UDP 回环往返尾延迟（`usp.udp_encrypted_rtt_p99_us`） | `p99 <= 200 µs` | **`p99 <= 500 µs`** | Release Gate | 500×1200B AES-128-GCM UDP 回环回显 `p99`，强制 `decrypt_err == 0` 与 `replay_drop == 0` |
| 10,000 帧 5% 丢包 + 5ms 抖动混沌卡顿帧数（`usp.chaos_5pct_freeze_frames`） | `<= 0 frz` | **`<= 0 frz`** | Release Gate | 同信道种子对比：USP（0-RTT Cauchy FEC + USP-CC + LTR）逐帧比特一致交付 vs 同参数 NACK+PLI 基准卡顿统计 |
| 并发 200+ Mbps 加密串流下光标隔离延迟（`usp.concurrent_pointer_isolation_p99_us`） | `p99 <= 300 µs` | **`p99 <= 1000 µs`** | Release Gate | 持续发送 `>= 200 Mbps`（实测 ~500 Mbps）AES-128-GCM USP UDP 洪流，同时运行真实 mTLS QUIC `DatagramFrame::PointerDelta` RTT 探测，验证键鼠零拖卡 |
| macOS 硬件 VideoToolbox HEVC 端到端中位延迟（`usp.e2e_hw_videotoolbox_p50_ms`） | `p50 <= 5.0 ms` | **`p50 <= 10.0 ms`** | Release Gate (macOS HW) | 真实 1080p60 NV12 `IOSurface` → `MacVideoToolboxEncoder` (HEVC) → Cauchy FEC + AES-128-GCM UDP → `MacVideoToolboxDecoder` → `IOSurface` 稳态 E2E `p50`（校验 `IOSurface` 零拷贝与 `PSNR >= 26 dB`；非 macOS 或无硬编宿主自动 `SKIP(n/a)`） |

#### USP v2 专项门控总表（覆盖全部 9 项 P0–P2 优化）

| 指标项（Metric） | 单位 | Target（目标） | Hard Gate（阻断阈值） | 门控类型 | Apple M4 Pro 实测基线 | 防回归覆盖范围与设计依据 |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `usp.zero_alloc_hot_path`（v2 扩展） | `allocs` | `<= 0` | **`<= 0`** | Deterministic | **`0 allocs`（0 B）** | 防止 `FeedbackAck`、`CursorPacket::Move/Shape` + LRU 缓存、`AudioFrameHeader` + `ImaAdpcmAudioCodec` + `AudioJitterBuffer` + PLC、`split_annexb_into_blocks` 多块切分在热路径引入堆分配 |
| `usp.autohybrid_settle_lossless_px_err` | `px` | `<= 0` | **`<= 0`** | Deterministic | **`0 px`（410 KB IDR → 3 块, PSNR = ∞）** | Part A：1452B MTU 加密 UDP 传输 `> 250 KB` 4K/超宽屏 Annex-B IDR，强制 `0` `FrameTooLarge` 且比特一致重组；Part B：`AutoHybrid` 视频回退 → `settle_delay_frames` → `SettleRefine` 后精确 `0` 像素误差且静止帧 `0 B` |
| `usp.cursor_move_wire_bytes` | `B` | `<= 64` | **`<= 64`** | Deterministic | **`48 B`（16B 载荷 + 32B 帧头/Tag）** | 60 次 `CursorPacket::Move` + 2 次相同 `CursorPacket::Shape` 上传：防止光标移动触发屏幕像素重绘（`0` 屏幕帧 / `0` 像素改动）及防止形状 LRU 缓存失效（第 2 次相同形状精确 `0 B`） |
| `usp.gpu_metal_iosurface_present_p99_us` | `us` | `<= 150.0` | **`<= 500.0`** | Release Gate (macOS HW) | **`1.83 us` p99（`1.6 us` p50）** | 实机 Apple Silicon `MacMetalSurfacePresenter::present_surface` 连续 120 帧绑定 1080p `NV12` / `P010` / `YUV444` `IOSurface` 到 `MTLTexture`，强制每帧 `zero_copy == true`、2 平面且 `surface_id != 0`（非 macOS 自动 `SKIP(n/a)`） |
| `usp.viewer_rgba_prep_1080p_us` | `us` | `<= 400.0` | **`<= 1200.0`** | Release Gate | **`115.7 us` p50（`139.5 us` p99）** | 1080p `CpuFrameSurface` BGRA → 复用池 `Arc<[u8]>` 槽位单趟并行转换（`bgra_to_rgba_opaque_into`）+ `FrameSurface::read_rgba_into` 零稳态分配/零重分配/零 UI 拷贝校验，强制 `0` 像素误差（macOS 同步核对 `MacSurface` BGRA8/NV12 逐像素精确） |
| `usp.mac_surface_nv12_rgba_1080p_us` | `us` | `<= 350.0` | **`<= 1200.0`** | Release Gate (macOS HW) | **`109.8 us` p50（ARM64 NEON + 8 路 GCD）** | macOS 1080p `MacSurface` NV12 → RGBA8 单趟 NEON+GCD 直读进复用 `Arc<[u8]>` 槽位（相比 v2.0 标量 `3.33 ms` 提速 **~30×**，非 macOS 自动 `SKIP(n/a)`） |
| `usp.gpu_metal_hybrid_cas_compose_p50_us` | `us` | `<= 600.0` | **`<= 1500.0`** | Release Gate (macOS HW) | **`270.0 us` GPU p50（`0` 锐利区误差）** | Apple Silicon Metal 单趟计算着色器直接在零拷贝 `IOSurface` 上合成 `R8UI` 混合无损图块遮罩 + AMD FidelityFX CAS 锐化，强制 `mask==0` 区域 `0` 像素误差、`zero_copy == true`（非 macOS 自动 `SKIP(n/a)`） |
| `usp.hybrid_tab_switch_cache_hit_pct` | `%` | `>= 95.0` | **`>= 80.0`** | Deterministic | **`100.0%` 命中（`0` alloc / `0` px err）** | 1080p IDE 双标签页（Tab A ↔ Tab B）切换验证 1024 槽 2-way 组相联跨帧 `TileHistoryCache` 4B `HistoryRef` 命中率、回滚锁步一致性及 `CpuOverloadBreaker` 15 连击熔断与冷却恢复 |
| `usp.hevc_444_10bit_hw_e2e_p50_ms` | `ms` | `<= 7.0` | **`<= 12.0`** | Release Gate (macOS HW) | **`6.34 ms` p50（PSNR `38.3..44.7 dB`）** | Apple Silicon VideoToolbox HEVC `YUV 4:4:4` 10-bit 1080p60 完整链路（`UspSender → AES-128-GCM UDP → UspReceiver`，预热后 30 帧），强制 `hw_enc == true`、`hw_dec == true`、`34/34 IOSurface` 且 `PSNR >= 32.0 dB`（非 macOS 自动 `SKIP(n/a)`） |
| `usp.audio_low_latency_p99_us` | `us` | `<= 300` | **`<= 1000`** | Release Gate | **`54 us` p99（`34 us` p50, SNR `35.9 dB`）** | 200 帧 2.5 ms（120 样本 @ 48 kHz 立体声）`ImaAdpcmAudioCodec` + `UspSender` + AES-GCM UDP + `UspReceiver` + `AudioJitterBuffer` + 确定性丢包 PLC 恢复 + `AvSyncTracker`，强制 `SNR >= 30 dB`、PLC 有界无爆音且 A/V 偏斜 `<= 5.0 ms`（实测 `153 us`） |
| `usp.chaos_5pct_ltr_idr_count` | `idr` | `<= 0` | **`<= 2`** | Release Gate (Chaos) | **`0 idr`（`0` 卡顿, `9` 次非 IDR LTR 恢复, `59` 帧 FEC 恢复）** | 360 帧 4-slice 子帧视频 + 原生非 IDR LTR + 自适应 Cauchy FEC 在确定性 5% 突发丢包（`ChaosTransport`）下验证 `0` 冻结、`ltr_confirmations > 0`、`ltr_recoveries > 0`、`fec_frames_recovered > 0` 且避免 IDR 带宽尖峰 |

#### 诚实横向基线对比（USP v1 vs 旧版 PNG vs WebRTC/NACK+PLI vs Moonlight/Parsec）

> **口径说明：** USP 与 Unbezel 旧版 PNG、NACK+PLI 同信道仿真数据均来自本仓库 Apple Silicon `--release` `cargo perf-gate` 实测复现；WebRTC 与 Moonlight/Parsec 列为公开协议架构特性及典型局域网公开量级（非同机重跑），以便客观评估优劣与适用边界。

| 对比维度 | **Unbezel USP v1（本仓实测）** | **Unbezel 旧版 PNG 轮询（本仓实测）** | **WebRTC（NACK + PLI，同信道仿真 / 公开架构）** | **Moonlight / Parsec（公开架构 / 典型 LAN 量级）** |
| :--- | :--- | :--- | :--- | :--- |
| **建连与加密握手** | 复用既有 mTLS QUIC 导出密钥，0-RTT HKDF-SHA256 + AES-128-GCM：**`0.14 ms` p50** | 复用已有 QUIC 控制流，按次 RPC 抓图 | ICE + DTLS-SRTP 多轮握手，典型 **`100–400 ms`**（公网穿透优势强） | 独立控制握手 + RTSP/ENet/自定义会话协商，典型 **`50–300 ms`** |
| **包头与加密线缆开销** | 固定 **16B LE 帧头 + 16B Tag + 0B Nonce（32B）** | QUIC + postcard + 完整 PNG 容器 | RTP(12B+) + SRTP + DTLS/ICE 封装，变长扩展头 | 自定义 UDP/ENet/RTP 封装（约 16–36B） |
| **1080p60 IDE 滚动带宽** | **`185.7 B/帧`（`89.1 kbps`）**，`224×` 优于 20 Mbps 视频，**`1,306×` 优于旧版 PNG** | **`236.9 KB/帧`**（60fps 需 **`~113.7 Mbps`**） | 全帧 H.264/VP8/AV1 视频流，典型 **`8–25 Mbps`** | 全帧硬编视频流，典型 **`15–50 Mbps`**（无 `BlitOp` 滚动指令） |
| **静止办公画面流量** | **`0 B/帧`**（严格零包静默） | 仅手动刷新发包；若连续轮询则全帧重传 | 持续保活/关键帧刷新，非严格 0B | 仍需维持最低码率与周期帧刷新 |
| **文字 / 代码清晰度** | **4:4:4 无损 `YCoCg-R`（`0` 像素误差，PSNR = ∞）** | 无损 RGBA PNG（高清晰但带宽/帧率受限） | 默认 4:2:0 色度抽样，细字发虚 | 默认 4:2:0（部分付费/高配模式支持 4:4:4，码率更高） |
| **5% 丢包 + 5ms 抖动（10,000 帧 @ 12ms RTT）** | **`0 / 10,000` 卡顿帧**（`9,998` 帧 0-RTT FEC 恢复，`0` IDR 尖峰，p99 `11.7 ms`） | 依赖可靠流重传，丢包触发队头阻塞 | 同信道仿真：**`7,194 / 10,000` 卡顿帧**（`3,597` 次 PLI/IDR 尖峰，p99 `32.7 ms`） | Moonlight 有 FEC，但 Parsec/部分实现以重传与降码率为主 |
| **1080p60 硬件端到端处理延迟（不含显示器扫描）** | macOS VideoToolbox HEVC NV12 + FEC + AES-128-GCM 回环：**`p50 = 3.9–4.0 ms`**（编 `3.15 ms` + 传解 `0.78 ms`） | 仅适合按需截图（非连续 60fps 媒体流） | 典型软件/JitterBuffer 管线 **`20–60 ms`** | 典型局域网端到端 **`5–15 ms`**（硬件直出成熟度高） |
| **并发大流量串流下的键鼠隔离** | 独立 UDP 媒体面 + mTLS QUIC 键鼠面：**500 Mbps 并发下 `PointerDelta` p99 = `93–94 µs`** | 大图走 Lane-3 Bulk，与 Datagram 隔离 | DataChannel 与媒体共享拥塞/ICE 通道时更易受抖动影响 | 仅限远程单会话内部输入通道，非多机桌面无感漫游架构 |
| **当前边界与诚实限制** | Windows DXGI/MF 硬件门控需在真机 Windows GPU 上实测；浏览器/强 NAT 穿透场景不如 WebRTC 成熟 | 适合 CLI / MCP / 单帧离线留证，继续保留作为回退路径 | 浏览器零安装与复杂 NAT/TURN 穿透生态最成熟 | 跨平台游戏/远程桌面客户端生态与手柄支持极成熟 |

### Relay：官方受控 UDP 中继性能预算与门控（4 项确定性门控 + 4 项 Release 门控）

官方受控 UDP 中继（`crates/unbezel-relay-proto` + `crates/unbezel-relay`，见 [relay-plan.md](relay-plan.md)）承担无法直连场景下的低开销密文转发。以下 8 项门控已接入 `crates/unbezel-perf`：4 项确定性门控随 `cargo test --workspace` 自动阻断，4 项 Release 吞吐与多租户隔离门控随 `cargo perf-gate` 考核。已完成两轮协议、路由表与同步 UDP I/O 引擎优化并收紧全部门控阈值：

| 指标项（Metric） | 单位 | Target（目标） | Hard Gate（阻断阈值） | 门控类型 | Apple M4 Pro BEFORE → AFTER | 防回归覆盖范围与设计依据 |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `relay.wire_overhead_bytes` | `B` | `<= 40` | **`<= 40`** | Deterministic | `56 B` → **`40 B`**（`-28.6%`） | `UBR3` 固定 `24 B` 帧头 + `16 B` 截断 HMAC-SHA256-128 标签（`MAX_PACKET=1240B`，BoringSSL `CRYPTO_memcmp` 常量时间校验），覆盖 `encode`/`encode_into`/`encode_into_parts`、篡改包头与标签拒收及空包/超长包边界 |
| `relay.route_struct_bytes` | `B` | `<= 432` | **`<= 448`** | Deterministic | `528 B` → **`432 B`**（`-18.2%`） | `Router::route_bytes()`：6B `CompactAddrV4`（拒绝 IPv6 `[::1]`）+ 24B 紧凑重放窗口 + 热字段前置 + 内联双向硬件加速 `HMAC-SHA256` 预计算密钥（避免拆分 SoA 或回退至软件 MAC 导致 1200B 跌破 2 Mpps） |
| `relay.zero_alloc_hot_path` | `allocs` | `<= 0` | **`<= 0`** | Deterministic | `0` → **`0 allocs`**（`0 B`） | `CountingAlloc`（配正例分配金丝雀）全路径审计：覆盖 `Router::forward` 及 Wave 2 零拷贝批量接口（`now_ns` / `is_expired_ns` / `prepare_forward_ns` / `record_send_ok` / `record_send_err` / `encode_into` / `encode_into_parts`）的转发、重放、限流、发包失败退额、拒收与畸形包路径 |
| `relay.full_table_bytes_per_grant` | `B/g` | `<= 640` | **`<= 1024`** | Deterministic | `1593 B/g` → **`534 B/g`**（`-66.5%` / `2.98×`） | 满额 `MAX_GRANTS = 4096` 条非连续 64-bit ID 通道建表总堆申请（`6,520,872 B` → **`2,187,264 B`**，`7 allocs`；紧凑连续 ID 时 `2,179,072 B` = `532.0 B/g`），采用栈端口位图、排序去重校验与扁平 `u16` 开放寻址/直索引表 |
| `relay.router_forward_1200b_mpps` | `Mpps` | `>= 2.1` | **`>= 0.9`** | Release Gate | `2.04` → **`2.21 Mpps`**（M4 Pro）/ **`1.15 Mpps`**（Neoverse-N1） | 1024 条非连续 64-bit ID 通道表（256 账号×4 通道），预编码 65,536 个唯一序号 `1200 B` 报文（步长交错、每 64 包推进时钟），实测纯单核 `Router::forward_at` 服务端 CPU 吞吐（3 轮中位数；HardGate 兼顾 3 GHz 云端 ARM 服务器） |
| `relay.router_forward_64b_mpps` | `Mpps` | `>= 9.0` | **`>= 3.0`** | Release Gate | `7.82` → **`10.18 Mpps`**（M4 Pro）/ **`4.18 Mpps`**（Neoverse-N1） | 同 1024 通道表，预编码 131,072 个唯一序号 `64 B` 小包（3 轮中位数），非 MAC 路由固定开销从 `~35 ns` 压缩至 `~4–5 ns` |
| `relay.worker_loopback_1200b_kpps` | `kpps` | `>= 160.0` | **`>= 110.0`** | Release Gate | `133.5` → **`174.5 kpps`**（峰值 `180.4 kpps`，`1675–1732 Mbps`，`0` 丢包，`+30.7%`） | 真实单核 `Worker::run_blocking_with_wake` UDP 回环 ~1.8s 稳态实测：账号 1 双通道闭环窗口（总在途 48 包）`1200 B` 大流量 + 账号 2 并发 1 kHz 探测，收端实收无损坏计数 |
| `relay.worker_probe_p99_us` | `us` | `<= 500` | **`<= 1500`** | Release Gate | `884 µs` → **`812 µs`**（`p50=567–594 µs`，`1803/1803`，`-8.1%`） | 175+ kpps（`~1.7 Gbps`）大流量负载下独立账号 2 的 1 kHz 往返探测 `p99`（强制 `>= 95%` 送达率），同时吞吐提升 31%+ 且跨账号探测尾延迟继续下降 |

#### Relay 单核实测对比（BEFORE vs AFTER）与硬件瓶颈说明

> **测试环境：** Apple M4 Pro（14 核，ARMv8.2-A 硬件 SHA-256），macOS 27.2.0/27.2.1（Darwin 27.2 ARM64），Rust 1.100.1，`--release` 优化构建。
> - **BEFORE**：`UBR2`（`56 B` 开销，HMAC-SHA256-256）+ `HashMap<u64, Route>`（`528 B/route`）+ Tokio `Worker` + `quinn-udp` macOS 默认单包路径（`BATCH_SIZE = 1`）。
> - **AFTER（Wave 1 + Wave 2）**：`UBR3`（`40 B` 开销，HMAC-SHA256-128 + `CRYPTO_memcmp`）+ 2-step 密钥乘移开放寻址/直索引扁平表（`432 B/route`，`532–534 B/grant`）+ 无 Tokio 同步 `Worker`（`rustix::event::poll` + 唤醒管道，空闲 `0.0%` CPU / `2.12 MiB` RSS）+ macOS `quinn-udp/fast-apple-datapath`（`recvmsg_x` + 按目的地址分组 `sendmsg_x`）及 Linux `recvmmsg`/GRO + UDP GSO + 零拷贝 `rustix::net::sendmmsg`。

| 测试场景 | BEFORE 基线 | AFTER（Wave 2）实测 | 提升幅度 |
| :--- | :---: | :---: | :---: |
| 协议封装开销（`MAX_PACKET - MTU`） | `56 B` | **`40 B`** | **`-28.6%`** |
| 单路由结构大小（`Router::route_bytes()`） | `528 B` | **`432 B`** | **`-18.2%`** |
| 4096 通道满表构造内存（稀疏 / 紧凑 ID） | `6.52 MB`（`1592.0 B/g`） | **`2.19 MB`（`534.0 B/g`） / `2.18 MB`（`532.0 B/g`）** | **`-66.5%`（`3.0×` 压缩）** |
| `unbezel-perf` `Router::forward`（1024 通道，`1200 B`） | `2.04 Mpps`（`490 ns/pkt`，`19.59 Gbps`） | **`2.21 Mpps`（`452 ns/pkt`，`21.26 Gbps`）** | **`+8.3%`** |
| `unbezel-perf` `Router::forward`（1024 通道，`64 B`） | `7.82 Mpps`（`128 ns/pkt`，`4.00 Gbps`） | **`10.18 Mpps`（`98 ns/pkt`，`5.21 Gbps`）** | **`+30.2%`** |
| `unbezel-perf` 闭环单核 `Worker`（`1200 B`，0 丢包） | `133.5 kpps`（`1281.9 Mbps`） / 探测 `p99=884 µs` | **`174.5 kpps`（峰 `180.4 kpps`，`1675–1732 Mbps`） / 探测 `p99=783–831 µs`** | **`+30.7%–35.1%` 吞吐，`-8%` 延迟** |
| `examples/throughput 1200 100000 3`（0 丢包） | `99.2 kpps`，`0.855` 核（`116 kpps/核`），探测 `p99=1034 µs` | **`99.5 kpps`，`0.670` 核（`148.6 kpps/核`），探测 `p99=262 µs`** | **`-22%` CPU，`-75%` 探测 p99** |
| `examples/throughput 64 100000 3`（0 丢包） | `99.7 kpps`，`0.810` 核（`123 kpps/核`），探测 `p99=125 µs` | **`99.7 kpps`，`0.537` 核（`185.5 kpps/核`），探测 `p99=171 µs`** | **`-34%` CPU（`+51%` 核效）** |
| `examples/throughput` 过载峰值（`1200 B` / `64 B`） | `133.0 kpps` / `155.0 kpps`（1.00 核打满） | **`149.2 kpps` / `188.7 kpps`**（1.00 核打满） | **`+12%` / `+22%`** |
| 空闲常驻进程 `unbezel-relay serve` | `2.5 MiB` RSS | **`2.12 MiB`（`2,176 KiB`）RSS，`0.0%` CPU** | **`-15%` 内存，零空转** |

> **诚实硬件边界（macOS XNU 回环 vs Linux 生产节点）：** 在 Apple M4 Pro `1200 B` 满载 `sample` 剖析中，**92%** 的单核时间消耗在 macOS XNU 内核态（`sendmsg_x` 同步 `lo0` 协议栈占 **66%**、`recvmsg_x` 含 `IP_RECVDSTADDR`/`IP_RECVTOS` 控制消息占 **26%**；XNU 不支持内核态 UDP GSO），`ring` 硬件 HMAC-SHA256 占 **7.6%**，全部 Rust `worker.rs` + `Router` 用户态代码合计 **`< 1%`**（`< 60 ns/pkt`）。因此 macOS 单套接字本机回环的物理上限约在 `175–190 kpps`；部署到真实 Linux 主机并启用内核 UDP GRO + UDP GSO + 零拷贝 `sendmmsg` 后，内核系统调用成本可进一步下降数倍，向纯用户态 `2.2+ Mpps`（1200B）/ `10+ Mpps`（64B）极限逼近。上线前仍须在独立 Linux 网卡实机复测公网混流与多核扩展性。

---

## 三、运行性能门控

```powershell
# Windows 一键全门控（clippy + test含零分配/包体门控 + release 延迟/吞吐门控）
.\scripts\gate.ps1

# macOS / Linux 一键全门控
./scripts/gate.sh

# 单独运行 Release 性能门控（输出可读报告；超标返回非零退出码）
cargo perf-gate

# 导出 JSON 报告供基线对比 / CI 归档
cargo run --release -p unbezel-perf -- json > current.json

# 与历史滚动基线 + 版本固定锚点做双锚点对比（防单次突变与温水煮青蛙慢漂移）
cargo run --release -p unbezel-perf -- compare baseline.json current.json --max-regression-pct 15 --anchor anchor.json --max-anchor-regression-pct 30 --markdown summary.md

# 运行长稳与资源泄漏（RSS / FD / OS 线程数）门控（支持 micro / runtime / all）
cargo run --release -p unbezel-perf -- soak --mode all --duration-secs 30
```

### 移动端权威投影门控（Mobile）

| 指标项（Metric） | Target（目标） | Hard Gate（阻断阈值） | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| 典型多设备 `MobileUiSnapshot` JSON 体积（`mobile.snapshot_json_bytes`） | `<= 8192 B` | **`<= 16384 B`** | Deterministic | 防止 JNI / C-ABI 跨语言状态快照膨胀 |
| 增量事件投影 + JSON 序列化尾延迟（`mobile.projection_update_p99_us`） | `p99 <= 150 µs` | **`p99 <= 500 µs`** | Release Gate | 500 轮连续 `MobileUiStore` 投影 + `serde_json` 编码 |

### 个人空间网状连接回归测试

```sh
cargo test -p unbezel-runtime --lib idle_mesh_loopback -- --ignored --nocapture
```

测试通过本机 QUIC 回环建立签名个人空间。先让 10 台设备两两连接，再扩展到 30 台。每轮核对各设备的名册和存活连接，统计采样窗口内主连接双向的 STREAM 帧，每对设备只计一次。统计不含 QUIC 保活、确认包和文件通道，移动端耗电需要另外在真机上测量。

- 正在跨屏控制的双方保持默认 100 毫秒心跳。未协商降频的连接也保持原频率。
- 协商成功后，由发起连接的一方优先探测。空闲时约每 3 秒一次，持续空闲 60 秒后约每 15 秒一次。空闲超时为 35 秒，切入远端时立即恢复原有的控制超时。
- 只有双方都支持按需重连、且互相发现的独立茶几连接才会休眠。每 60 秒检查一次，连续一个检查周期没有数据且没有传输任务时释放连接。发布、刷新、取文件和成员变更会触发重连。个人设备之间的连接保持在线。
