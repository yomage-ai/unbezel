# Unbezel

**One device. Control them all.** 从一台设备，操作你的所有设备。

Unbezel 是一个开源、零账号、局域网直连的跨平台多设备操作工具。你可以用一套键鼠在 Mac、Windows 和手机间无缝穿梭、互传文件与剪贴板，也可以通过独立实时画面窗口、命令行（CLI）或 AI（MCP）按设备 ID 截屏、操控界面、执行命令和收发文件。通过 `unbezel-cli ctl` / `mcp` 连接桌面端时，会复用桌面端的配对身份与细粒度权限规则；独立运行的 `unbezel-cli run` 面向可信局域网/CI 场景，默认在局域网直连接受自签 Ed25519 TLS 握手（无桌面交互式配对弹窗，也不持久化未知指纹）。

[产品定位与开发路线图](docs/product-roadmap.md) · [性能预算与门控](docs/perf-budget.md) · [品牌资源](assets/brand/README.md)

## 3 步快速上手（桌面端）

1. **在两台设备打开 Unbezel**：运行 `cargo run --release -p unbezel-app`（或安装对应平台发布包）。macOS 首次启动请按顶部提示授予「辅助功能」权限；权限就绪后本机默认进入**局域网可被发现**状态，无需手动开启监听。
2. **配对连接**：同一 Wi-Fi 下，另一台设备会自动出现在「设备与屏幕」列表，点击 **连接** 并核对配对码即可（跨网段或未自动发现时，可点击右上角 **+ 添加设备** 输入局域网 `IP:端口` 直连）。
3. **拖动对齐，滑过蓝边即跨屏**：在画布中拖动调整两块屏幕的相对位置，把鼠标移过蓝色发光边缘就能无缝穿梭。Win ↔ Mac 会自动翻译常用快捷键（普通软件 `Ctrl` ↔ `Cmd`，终端自动保留原生 `Ctrl`）；任何时候连续**双击 Esc** 可立即将键鼠焦点收回本机。

> **隐私与安全默认关闭远端自动化**：桌面端、Android、iOS 和 CLI 默认均**关闭**远端截屏、自动化输入和远程命令执行。只有当你在目标设备的「共享圈与安全」（或「远程与 AI → AI 接入」）中显式开启对应能力后，独立画面、CLI 或 MCP 才可调用。公共 Wi-Fi 下可在侧边栏左下角一键切换为「仅允许已配对设备」或「暂不接收新连接」。

## 现在可以做什么

- **桌面端（Windows / macOS）**：局域网自动发现与持久身份配对、物理尺寸拖拽跨屏、边缘防误触阻尼、自动惰性剪贴板同步、拖放高速传文件（默认保存至 `~/Downloads/Unbezel`，可自定义）、独立实时画面窗口，以及面向家庭/团队的**共享圈与共享茶几**（剪贴板与键鼠默认隔离，支持多设备一键同步更新）。
- **移动端（Android / iOS）**：
  - **Android** 通过系统无障碍服务支持电脑鼠标跨屏光标、手势、剪贴板、文件互传与截屏。
  - **iOS / iPadOS** 支持与电脑双向同步剪贴板、高速互传文件，以及在手机/平板上反向查看并点控电脑画面。
- **CLI 与 MCP**：复用本机正在运行的桌面端或 `unbezel-cli run` 连接。支持查询设备列表与可用能力、截屏、操控键鼠/剪贴板/焦点、通过原生终端或 `~/.ssh/config` 执行远程命令、按授权目录双向读写文件，以及按调用端查看审计记录与单独撤销授权。被控设备无需运行另一个 AI。

## 常见使用场景

### 1. 一套键鼠操作多台个人设备
在两台设备打开 Unbezel 完成首次配对后选择「我的设备」，即可共享剪贴板、直接拖入文件传输、按真实屏幕尺寸拖拽排布跨屏。配对信任关系与屏幕相对位置会自动持久化，运行期间断线会自动指数退避重连，重启后重新连上该设备即自动恢复原有屏幕布局。

### 2. 家庭 / 团队共享茶几与公共设备
在「共享圈与安全」点击 **+ 创建共享圈**（支持家庭、团队、24 小时临时桌），直接从已连接或附近局域网设备列表中点击 **发送邀请**（无需复制邀请码，也可在设备列表行直接点击 **邀入圈**）。对方顶部弹出确认横幅并核对配对码后即可选择本机角色加入：
- 对方以 **我的个人设备** 加入：共用共享茶几自由拿取文件与链接，彼此剪贴板与键鼠完全隔离。
- 客厅主机或测试机以 **公共 / 共享设备** 加入：允许对方跨屏操作该共享设备，同时严格隔离各自个人剪贴板（发起方如需跨屏操控该设备，可在「共享圈与安全」中显式将其关系切换为「共享设备」）。

在侧边栏打开「共享茶几」，先选共享圈，再拖入文件或粘贴便签。点击「整理」可以重置所有共享圈的卡片位置。只给一台设备发文件时，请在「文件与剪贴板」中选择接收设备。

加入共享圈后，悬浮抽屉默认智能隐藏。鼠标在屏幕顶部中央停留约 0.3 秒可显示入口，点击或继续停留即可展开。拖文件靠近入口也能展开。收到新内容时会短暂提示，点击提示可打开对应的共享圈。

拖着文件时，按住 `Shift` 或快速左右、上下晃动鼠标两次，茶几会在指针处展开。浮窗出现后可以松开 `Shift`，确认共享圈后在窗内松开鼠标即可投放。按 `Esc` 取消。已固定的茶几会留在原位。

在「设置与诊断 → 跨屏与茶几」可选择智能隐藏、极简常驻、始终显示或关闭，也可更改停靠位置。关闭后仍可通过托盘或快捷键打开抽屉，macOS 使用 `⌥ ⇧ T`，Windows 使用 `Alt + Shift + T`。

### 3. 让 AI（MCP）或脚本操作你的另一台真机
在本机保持桌面端运行（或在终端运行 `unbezel-cli run`），在目标设备按需开启「查看画面与截屏」「远端键鼠输入」或「执行远程命令」权限。

在桌面端「远程与 AI → AI 接入」点击 **复制 MCP 配置**，粘贴到支持 stdio MCP 的客户端（如 T3 Code、Claude Desktop、Cursor 等），启动命令为本机 `unbezel-cli` 路径，参数为 `mcp`。当前提供 13 个工具：
- 设备与状态：`unbezel_peers`、`unbezel_state`、`unbezel_capabilities`、`unbezel_ssh_hosts`、`unbezel_activity`
- 画面与交互：`unbezel_screenshot`、`unbezel_pointer`、`unbezel_keyboard`、`unbezel_clipboard`、`unbezel_focus`
- 命令与文件：`unbezel_exec`、`unbezel_file_push`、`unbezel_file_pull`

也可以直接用命令行 `ctl` 调用：

```bash
# 查看已连接设备与 SSH 主机
./target/release/unbezel-cli ctl peers

# 直接在目标设备执行命令（原生直连终端或 ssh:<alias>）
./target/release/unbezel-cli ctl exec --target win --cmd "hostname"

# 截屏并保存，或执行点击与文本输入
./target/release/unbezel-cli ctl screenshot --target win --max-width 1280 --out /tmp/win.png
./target/release/unbezel-cli ctl pointer --target win --action click --x 640 --y 360
./target/release/unbezel-cli ctl keyboard --target win --action type --text "hello from mac"

# 排查局域网连通性（代理网卡 / UDP / mDNS）
./target/release/unbezel-cli net doctor
```

### 4. 纯命令行双端运行（无界面 / CI）

> **注意**：独立启动的 `unbezel-cli run` 面向可信局域网与自动化测试，监听端直接接受局域网自签 Ed25519 TLS 握手（不含桌面端配对审批弹窗，也不自动记录未知指纹），默认仍关闭 `--allow-agent` 与 `--allow-command-exec`。如需在公共网络下按设备严格审批、仅允许已配对设备或按共享圈隔离权限，请运行桌面端并由 `unbezel-cli ctl` / `mcp` 复用其会话。

```bash
# 查看全部子命令与参数说明
cargo run --release -p unbezel-cli -- --help
cargo run --release -p unbezel-cli -- run --help

# 在 Windows 启动监听，在 Mac 自动发现连接（按需附加 --allow-agent / --allow-command-exec / --headless）
cargo run --release -p unbezel-cli -- run --mode listen --id win --side right
cargo run --release -p unbezel-cli -- run --mode connect --target auto --id mac --side left
```

## 仓库结构

```text
unbezel/
├── android/               # Android 应用与无障碍服务
├── ios/                   # iOS / iPadOS SwiftUI 应用与 XCFramework 桥接
├── docs/
│   ├── product-roadmap.md # 产品定位、优先级与验收场景
│   └── perf-budget.md     # M0–M4 全阶段性能预算与门控规范
├── scripts/
│   ├── gate.ps1           # Windows 一键全门控（clippy + test + release perf-gate）
│   ├── gate.sh            # macOS/Linux 一键全门控
│   ├── package-android-apk.sh
│   ├── package-ios-ipa.sh
│   └── package-mac-app.sh
└── crates/
    ├── unbezel-app/       # 纯 Rust (CPUI) 桌面应用、多设备布局、独立实时画面与更新器
    ├── unbezel-android/   # Android JNI 桥接与设备会话
    ├── unbezel-ios/       # iOS C-ABI 静态库桥接
    ├── unbezel-proto/     # 设备、焦点、输入、共享圈与授权协议 + postcard 零分配编解码
    ├── unbezel-core/      # 纯内存桌面空间状态机：毫米拼接、防误触、防卡键、智能键位、惰性剪贴板
    ├── unbezel-transport/ # mDNS+UDP 自动发现、Ed25519 双向 TLS QUIC 三信道隔离、BLAKE3 流式传输与自愈重连
    ├── unbezel-platform/  # Win32 / macOS 原生输入捕获、注入、截屏与 MockPlatform
    ├── unbezel-runtime/   # 多机 Hub 编排层、SSH/原生 Shell 执行器、审计与本地控制 IPC
    ├── unbezel-perf/      # 全阶段性能门控引擎
    └── unbezel-cli/       # 命令行入口、网络诊断、双端会话、ctl 控制与 MCP 服务
```

## 开发与质量门控

```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run --release -p unbezel-perf -- check
```
