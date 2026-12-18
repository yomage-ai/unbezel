# Unbezel

**One device. Control them all.** 从一台设备，操作你的所有设备。

Unbezel 是一个跨平台的多设备操作工具。你可以用一套键鼠在设备间切换，也可以让脚本或 AI 按设备 ID 查询状态、截屏和操作界面。桌面应用、命令行和 MCP 是同一个产品的三个入口。

[产品定位与开发路线图](docs/product-roadmap.md) · [性能预算与门控](docs/perf-budget.md) · [品牌资源](assets/brand/README.md)

## 现在可以做什么

- **桌面端**支持 Windows 和 macOS。发现并连接局域网设备，拖动调整屏幕布局，跨屏使用键鼠、剪贴板和文件中转架。
- **Android 端**通过系统无障碍服务提供光标、手势和截屏能力，实际可用范围取决于系统版本与授权。
- **CLI 与 MCP**复用本机正在运行的连接。按设备 ID 查询状态、获取截图、操作键鼠与剪贴板，或显式切换键鼠焦点。目标设备无需运行另一个 AI。

**接下来的目标**是一次配对，按需使用已授权的设备能力。先完善持久设备身份与分项授权，再接入标准 SSH、原生远程 Shell 和双向文件操作，后续支持实时画面。上述规划功能尚未提供，当前可运行的命令见下文。

## 核心概念

1. **Spatial Device（空间设备）**：带真实物理尺寸（毫米）、空间坐标与角色（`Control` / `Display` / `Portal` / `Pocket`）的平等设备节点。
2. **Attention / Focus（人的焦点）**：决定人的键鼠输入送到哪里，负责防卡键、紧急逃生与跨屏接力。按设备 ID 发起的操作可独立指定目标。
3. **Capability Stream（能力流）**：在协议层按 QUIC 信道语义隔离的标准化流（不可靠 Datagram 跑高频鼠标、高优可靠 Stream 跑按键与控制、低优大块 Stream 跑文件）。
4. **Spatial Payload（空间数据物）**：统一惰性剪贴板（延迟拉取）与边缘空间中转架（Spatial Shelf）的跨设备数据载体。

## 仓库结构

```text
unbezel/
├── android/               # Android 应用与无障碍服务
├── docs/
│   ├── product-roadmap.md # 产品定位、优先级与验收场景
│   └── perf-budget.md     # M0–M4 全阶段性能预算与门控规范
├── scripts/
│   ├── gate.ps1           # Windows 一键全门控（clippy + test + release perf-gate）
│   ├── gate.sh            # macOS/Linux 一键全门控
│   ├── package-android-apk.sh
│   └── package-mac-app.sh
└── crates/
    ├── unbezel-app/       # 桌面应用、多设备连接与可拖拽布局
    ├── unbezel-android/   # Android JNI 桥接与设备会话
    ├── unbezel-proto/     # 设备、焦点、输入与数据传输模型 + postcard 零分配二进制编解码（零 OS 依赖）
    ├── unbezel-core/      # 纯内存桌面空间状态机：物理毫米拼接、边缘阻力、焦点路由、防卡键、Win↔Mac 快捷键翻译、惰性剪贴板与中转架
    ├── unbezel-transport/ # M1+M3 传输层：mDNS 自动发现 + Ed25519 双向 TLS QUIC 三信道隔离 + BLAKE3 流式文件/剪贴板传输 + 自愈重连
    ├── unbezel-platform/  # M2+M3 平台层：Win32 (`WH_MOUSE_LL`/`SendInput`/剪贴板/边缘捕手) + macOS (`CGEventTap`/`CGEventPost`) + MockPlatform
    ├── unbezel-runtime/   # M2+M3 实时编排层：串联状态机、三信道 QUIC、双向键鼠、惰性剪贴板与原子落盘中转架
    ├── unbezel-perf/      # M0–M3 全阶段性能门控引擎（包体/零分配/核心延迟/QUIC RTT/大文件并发隔离/钩子驻留/25MB 惰性剪贴板/BLAKE3 文件吞吐）
    └── unbezel-cli/       # 命令行入口、网络诊断、双端会话、ctl 控制与 MCP 服务
```

## 快速运行

桌面端可运行 `cargo run --release -p unbezel-app`，在多台设备上打开应用后连接附近设备。Android 构建入口见 [APK 打包脚本](scripts/package-android-apk.sh)。

> **连接前请检查权限。** 桌面端和 Android 界面默认勾选「允许远端 AI 截屏与操控」，不需要时请在连接前关闭。命令行 `unbezel-cli run` 默认关闭这项能力，使用 `--allow-agent` 显式启用。当前版本建议仅在可信局域网内与自己的设备联调。

### Windows 与 macOS 双端命令行

```powershell
# Win ↔ Mac 真机 M2+M3 跨屏互联（键鼠跨屏 + 惰性剪贴板 + 边缘文件传输）：
# 1) 在 Windows 主机启动（假设 Mac 摆在右侧）
cargo run --release -p unbezel-cli -- run --mode listen --id win --side right

# 2) 在 MacBook 上自动发现并加入（Windows 在左侧；需先在系统设置→辅助功能授权终端）
cargo run --release -p unbezel-cli -- run --mode connect --target auto --id mac --side left

# 3) 若局域网互访受阻，一键诊断
cargo run --release -p unbezel-cli -- net doctor

# 观看 M0 完整场景演练（Win 27" 4K ↔ MacBook 14" 物理拼接 + 边缘阻力 + 智能键位 + 断连防卡键 + 惰性剪贴板 + 中转架）
cargo run -p unbezel-cli -- demo

# 启动交互式状态机沙盒
cargo run -p unbezel-cli -- repl
```

### 脚本和 AI 调用

在本机运行桌面端或 `unbezel-cli run` 建立连接。以下示例使用上面的双端配置，在两端的 `run` 命令末尾加上 `--allow-agent`，并按系统提示授予所需权限。若要截取 Mac 画面，还需开启屏幕录制权限。控制端只需操作远端时可另加 `--headless`，跳过本机原生输入捕获。

在 Mac 的另一个终端中运行以下命令。多台设备在线时先查看设备列表，再把 `win` 换成目标 ID。`peer` 在多设备模式下会选择列表中的第一台远端设备。

```bash
./target/release/unbezel-cli ctl peers
./target/release/unbezel-cli ctl state --target win
./target/release/unbezel-cli ctl screenshot --target win --max-width 1280 --out /tmp/win.png
```

确认目标设备已打开可输入的测试窗口后，可用以下命令验证点击与输入。坐标按目标窗口的实际位置调整。

```bash
./target/release/unbezel-cli ctl pointer --target win --action click --x 640 --y 360
./target/release/unbezel-cli ctl keyboard --target win --action type --text "hello from mac"
```

在支持 stdio 的 MCP 客户端中，将启动命令设为本机 `unbezel-cli` 可执行文件的绝对路径，参数为 `mcp`。可用工具包括 `unbezel_peers`、`unbezel_state`、`unbezel_screenshot`、`unbezel_pointer`、`unbezel_keyboard`、`unbezel_clipboard` 和 `unbezel_focus`。

### 开发检查

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run --release -p unbezel-perf -- check
cargo run --release -p unbezel-perf -- json
```
