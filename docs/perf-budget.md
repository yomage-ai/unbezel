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
| 断网/心跳丢失防卡键自动释放响应 | `<= 320 ms` | `<= 360 ms` | M0/M1 协同 | 配合 300ms 心跳超时 |

### M2：Win / Mac 平台输入与后台资源（已激活 3 项 Release 门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| OS 输入钩子回调驻留时间（`platform.hook_callback_p99`） | `p99 <= 100 µs` | **`p99 <= 500 µs`** | Release Gate | 非阻塞 `HookDispatcher` 零锁分发，杜绝触发 Windows 钩子超时卸载 |
| 4K 截图双线性缩放 + PNG 编码（`platform.capture_4k_resize_encode_ms`） | `<= 25 ms` | **`<= 60 ms`** | Release Gate | 3840×2160 RGBA → 1280×720 双线性缩放 + PNG 编码（3 次中位数） |
| 本地剪贴板稳态元数据轮询延迟（`platform.clipboard_meta_poll_p99_us`） | `p99 <= 200 µs` | **`p99 <= 1000 µs`** | Release Gate | 连续 20 次稳态 `read_local_meta()` 延迟，禁止轮询拉起子进程 |
| 空闲常驻 CPU 占用 | `<= 0.1%` | `<= 0.5%` | 真机巡检 | 开机后台静默运行无感知 |
| 250Hz 持续滑动鼠标 CPU 占用 | `<= 1.5%` | `<= 3.0%` | 真机巡检 | 不影响笔记本续航与风扇噪音 |
| Daemon 常驻内存（RSS） | `<= 20 MB` | `<= 35 MB` | 真机巡检 | 远低于 Electron/WebView 方案 |

### M3：惰性剪贴板与空间中转架（已激活 3 项 Release 门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| 25MB 截图复制后未粘贴时的线缆流量（`m3.lazy_clipboard_25mb_idle_wire`） | `<= 256 B` | **`<= 512 B`** | Release Gate | 校验 `eager_reads == 0` 且仅广播轻量元数据 |
| 16MB 磁盘→QUIC→磁盘 BLAKE3 文件吞吐（`m3.shelf_file_blake3_mib_s`） | `>= 600 MiB/s` | **`>= 350 MiB/s`** | Release Gate | 端到端流式 BLAKE3 校验 + 路径防穿越 + 原子落盘（10× 收紧） |
| 32MB 大文件并发下小截图接收延迟（`m3.bulk_concurrent_screenshot_ms`） | `<= 15 ms` | **`<= 40 ms`** | Release Gate | 同一会话并行发 32 MiB 货架文件与小截图，验证 Lane-3 流并发与优先级不被队头阻塞 |

### Stability：故障隔离与防卡死稳定性门控（已激活 3 项 Release 门控）

| 指标项 | Target | Hard Gate | 门控类型 | 说明 |
| :--- | :---: | :---: | :---: | :--- |
| Lane-3 畸形/恶意流故障自愈（`stability.bulk_fault_recovery`） | `>= 1 ok` | **`>= 1 ok`** | Release Gate | 注入路径穿越 `../escape.txt` 与非法流标签后无需重连，同会话后续有效剪贴板流正常送达 |
| 慢节点控制流阻塞隔离（`stability.slow_peer_isolation_p99_us`） | `p99 <= 1000 µs` | **`p99 <= 5000 µs`** | Release Gate | Peer B 握手后永不读控制流并打满广播，健康 Peer A 控制面 RTT 仍无卡顿（3s 超时防挂死） |
| 乱序 Warp 丢弃、断连防卡键与悬空 RPC 清理（`stability.stale_warp_and_stuck_key_free`） | `<= 0 err` | **`<= 0 err`** | Release Gate | (i) 乱序旧 `PointerWarp(seq=5)` 不覆盖新坐标；(ii) 5 轮快速断连/重连零残留按键/鼠标键；(iii) 断连后挂起远程截图/状态 RPC 立即失败不挂死 |

### M4：音频汇流（M4 接入实测门控）

| 指标项 | Target | Hard Gate | 说明 |
| :--- | :---: | :---: | :--- |
| 端到端音频延迟（采集 → Opus → QUIC → 播放） | `<= 35 ms` | `<= 50 ms` | 视频会议与日常音画同步无违和感 |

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
cargo run --release -p unbezel-perf -- json
```
