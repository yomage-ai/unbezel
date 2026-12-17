# unbezel

跨平台多设备「桌面空间（Desk Space）」引擎——用纯 Rust 核心把 Windows、macOS、Linux 与移动设备无缝拼合成同一张桌面。

## 四个一等公民

1. **Spatial Device（空间设备）**：带真实物理尺寸（毫米）、空间坐标与角色（`Control` / `Display` / `Portal` / `Pocket`）的平等设备节点。
2. **Attention / Focus（人的焦点）**：全局唯一注意力焦点状态机，驱动输入路由、防卡键保护、紧急逃生与跨屏接力。
3. **Capability Stream（能力流）**：在协议层按 QUIC 信道语义隔离的标准化流（不可靠 Datagram 跑高频鼠标、高优可靠 Stream 跑按键与控制、低优大块 Stream 跑文件）。
4. **Spatial Payload（空间数据物）**：统一惰性剪贴板（延迟拉取）与边缘空间中转架（Spatial Shelf）的跨设备数据载体。

## 仓库结构

```text
unbezel/
├── docs/
│   └── perf-budget.md   # M0–M4 全阶段性能预算与门控规范
├── scripts/
│   ├── gate.ps1         # Windows 一键全门控（clippy + test + release perf-gate）
│   └── gate.sh          # macOS/Linux 一键全门控
└── crates/
    ├── unbezel-proto/     # 四个一等公民数据模型 + postcard 零分配二进制编解码（零 OS 依赖）
    ├── unbezel-core/      # 纯内存桌面空间状态机：物理毫米拼接、边缘阻力、焦点路由、防卡键、Win↔Mac 快捷键翻译、惰性剪贴板与中转架
    ├── unbezel-transport/ # M1+M3 传输层：mDNS 自动发现 + Ed25519 双向 TLS QUIC 三信道隔离 + BLAKE3 流式文件/剪贴板传输 + 自愈重连
    ├── unbezel-platform/  # M2+M3 平台层：Win32 (`WH_MOUSE_LL`/`SendInput`/剪贴板/边缘捕手) + macOS (`CGEventTap`/`CGEventPost`) + MockPlatform
    ├── unbezel-runtime/   # M2+M3 实时编排层：串联状态机、三信道 QUIC、双向键鼠、惰性剪贴板与原子落盘中转架
    ├── unbezel-perf/      # M0–M3 全阶段性能门控引擎（包体/零分配/核心延迟/QUIC RTT/大文件并发隔离/钩子驻留/25MB 惰性剪贴板/BLAKE3 文件吞吐）
    └── unbezel-cli/       # M0 沙盒 + M1 局域网诊断测速 + M2/M3 Win↔Mac 真机跨屏启动命令
```

## 快速运行（全门控与 Win ↔ Mac 真机跨屏）

```powershell
# 一键运行静态检查 + 全量单测/集成测试（含零分配与包体门控）+ M0–M3 Release 性能门控
.\scripts\gate.ps1        # Windows
./scripts/gate.sh         # macOS / Linux

# Win ↔ Mac 真机 M2+M3 跨屏互联（键鼠跨屏 + 惰性剪贴板 + 边缘文件传输）：
# 1) 在 Windows 主机启动（假设 Mac 摆在右侧）
cargo run --release -p unbezel-cli -- run --mode listen --id win --side right

# 2) 在 MacBook 上自动发现并加入（Windows 在左侧；需先在系统设置→辅助功能授权终端）
cargo run --release -p unbezel-cli -- run --mode connect --target auto --id mac --side left

# 3) 若局域网互访受阻，一键诊断
cargo run --release -p unbezel-cli -- net doctor

# 单独运行 Release 性能门控（或输出 JSON 报告）
cargo perf-gate
cargo perf-json

# 观看 M0 完整场景演练（Win 27" 4K ↔ MacBook 14" 物理拼接 + 边缘阻力 + 智能键位 + 断连防卡键 + 惰性剪贴板 + 中转架）
cargo run -p unbezel-cli -- demo

# 启动交互式状态机沙盒
cargo run -p unbezel-cli -- repl
```

## AI 跨机器操控、截屏与双端全自动联调（`--allow-agent` + `ctl` + `mcp`）

两端启动时显式开启 `--allow-agent`（默认关闭；物理按 `Esc` 可随时强行接管并释放所有合成按键）：

```powershell
# 1) Windows 端常驻监听（对端断开后自动继续等待，不退出）
.\target\release\unbezel-cli.exe run --mode listen --id win --side right --allow-agent
```

```bash
# 2) macOS 端连接（需授权 辅助功能 + 屏幕录制）
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli run --mode connect --target auto --id mac --side left --allow-agent

# 3) 通过本地控制 CLI 跨机器截屏、操控键鼠、查询状态快照
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli ctl peers
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli ctl state --target peer
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli ctl screenshot --target peer --max-width 1280 --out /tmp/win.png
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli ctl pointer --target peer --action click --x 640 --y 360
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli ctl keyboard --target peer --action type --text "hello from mac"

# 4) 以标准 MCP Server (stdio) 暴露给 AI（提供 unbezel_peers / unbezel_state / unbezel_screenshot / unbezel_pointer / unbezel_keyboard / unbezel_clipboard / unbezel_focus）
./dist/unbezel-0.1.0-macos-arm64/unbezel-cli mcp
```
