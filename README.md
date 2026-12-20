# Unbezel

**One device. Control them all.** 从一台设备，操作你的所有设备。

用一套键鼠操作 Mac 和 Windows，在电脑和手机之间复制文字、传文件。想让几个人自己来拿文件，可以放到「共享茶几」。Unbezel 开源，设备通过局域网直连，无需账号。

[产品定位与开发路线图](docs/product-roadmap.md) · [性能预算与门控](docs/perf-budget.md) · [品牌资源](assets/brand/README.md)

## 3 步快速上手（桌面端）

1. **打开 Unbezel**　让两台电脑连到同一网络。安装对应平台的发布包，或从源码运行 `cargo run --release -p unbezel-app`。macOS 首次启动时，按提示授予「辅助功能」权限。
2. **配对自己的电脑**　在「设备」中找到另一台电脑，点「连接」并核对配对码。在接收端点「查看请求」，确认是自己的设备后选择「我的设备」。找不到电脑时，点「添加设备」输入局域网 `IP:端口`。
3. **移过屏幕边缘**　按桌上的实际位置拖动屏幕，让两块屏幕贴合。把鼠标移过蓝色边缘就能跨屏。连按两次 **Esc** 收回键鼠。Mac 与 Windows 会自动转换常用的 Ctrl 和 Cmd 快捷键，终端保留 Ctrl。

> 和他人分享文件，请从「共享茶几」邀请对方。在公共网络上，可在侧栏左下角选择「仅允许已配对设备」或「暂不接收新连接」。

## 现在可以做什么

- **Windows 和 macOS**　共用键鼠、同步剪贴板、互传文件、查看远程画面，也能邀请家人和同事使用共享茶几。接收文件默认保存在 `~/Downloads/Unbezel`，可在设置中更改。
- **Android**　复制文字、收发文件。开启无障碍服务并授权后，还可让电脑跨屏操作手机或截屏。
- **iPhone 和 iPad**　复制文字、收发文件，也能在手机或平板上查看并点按电脑画面。
- **CLI 与 MCP**　脚本或 AI 可复用本机的连接，按授权范围截屏、操作界面、执行命令或读写文件。远端截屏、自动化输入和命令执行默认关闭。桌面端可在「设置 → 远程访问」勾选需要的权限，点「保存授权」生效，也可查看调用记录和撤销授权。

## 常见使用场景

### 1. 一套键鼠操作多台个人设备
在两台设备打开 Unbezel 完成首次配对后选择「我的设备」，即可共享剪贴板、同步当前和以后加入的茶几，并按真实屏幕尺寸拖动排列。配对信任关系与屏幕相对位置会自动持久化，运行期间断线会自动指数退避重连，重启后重新连上该设备即自动恢复原有屏幕布局。

**发给一台设备**　在设备行点「发文件」，或直接把文件拖到对应的设备行或屏幕。拖到设备页空白处会让你选择接收方。在「传输记录」查看待接收项目和收发记录。「已通知」表示等待对方接收。

**设备权限**　在「设备」页头或设备行的「更多操作」中打开，管理跨屏、剪贴板和额外获准使用的茶几。在线设备可断开，撤销配对需要确认。仅支持传文件和剪贴板的手机也会出现在已连接列表中。独立画面窗口从「看画面」打开，终端在设备行的「更多操作」或「设置 → 远程访问」里。

### 2. 和家人或同事共享茶几

在「共享茶几」点「新建茶几」，填入名称，可选「24 小时后关闭」。点「创建并邀请」，选择对方的一台设备发送邀请。对方核对配对码后点「加入茶几」，已关联的个人设备也能使用。加入不会新增键鼠或剪贴板权限。要让他人跨屏控制公用电脑，请在「设备权限」里单独授权。

茶几名称下方显示谁能看到内容。「成员」里可以退出或移出成员，移出会影响该成员的全部个人设备。只有一张茶几时直接打开，多张时可切换。拖入文件、点击「放文件」或在下方写便签，其他成员就能自己来拿。点「更多操作」可放文件夹、添加备注或整理布局。整理后的卡片位置会同步给其他成员。

点「打开小窗」可以把当前茶几留在屏幕上。小窗默认智能隐藏。鼠标在屏幕顶部中央停留约 0.3 秒可显示入口，点击或继续停留即可展开。拖文件靠近入口也能展开。收到新内容时会短暂提示，点击提示可打开对应的茶几。

在 Mac 和 Windows 上，按住茶几里的文件卡片，在画布内拖动可调整位置。拖出画布，松手即可复制到桌面、访达或文件资源管理器中的文件夹。其他成员分享的文件会在松手后开始接收，来源设备需保持在线。单击卡片仍可下载到默认接收目录。

**手机自动连接**　升级后在 iOS 上手动连一次电脑，Android 选择「信任并连接」。再次打开 App 时会查找上次配对的电脑，地址或端口改变也会重新校验身份。主动断开会暂停自动连接，手动重连可恢复。取消配对会移除手机端保存的记录。iOS 在后台被系统挂起后，回到前台会检查连接并尝试恢复。

**手机设置**　iPhone 和 iPad 在「连接」右上角打开设置，查看远程访问、版本和运行日志。Android 首页展开「跨屏控制与权限」查看控制开关与无障碍服务。两端都可以选择「复制到电脑」或「从电脑复制」。

**手机和平板使用茶几**　先连接一台电脑，确认电脑已允许这台设备使用共享茶几。iPhone 点底部「共享茶几」，iPad 从侧栏进入，Android 点首页「共享茶几」。连接后「附近设备」自动折叠，点标题可以展开。

- 选择茶几，点「下载」或长按多选。iOS 在「文件 → 我的 iPhone / iPad → Unbezel → UnbezelInbox」查看，Android 在应用内打开，长按已下载的卡片可以另存。图片下载后可保存到相册，Android 9 及更早系统使用「另存到本机」。
- 「空间视图」可缩放、平移查看电脑上的排布。手机端使用加号上传照片、文件或便签。手机上传的内容由直连电脑临时保管，退出该电脑端后会从茶几移除。需要长期留存时请先下载副本。
- 完整功能要求手机和直连电脑都更新。旧版电脑仅能提供它自己分享的内容。下载别人的文件时，来源设备和直连电脑都需要在线，直连电脑会临时接收并校验文件后转交给手机。

拖着文件时，按住 `Shift` 或快速左右、上下晃动鼠标两次，茶几会在指针处展开。浮窗出现后可以松开 `Shift`，确认茶几后在窗内松开鼠标即可投放。按 `Esc` 取消。已固定的茶几会留在原位。

在「设置 → 跨屏与茶几」可选择智能隐藏、极简常驻、始终显示或关闭，也可更改停靠位置。关闭后仍可通过托盘或快捷键打开小窗，macOS 使用 `⌥ ⇧ T`，Windows 使用 `Alt + Shift + T`。

### 3. 让 AI（MCP）或脚本操作你的另一台真机
在本机保持桌面端运行（或在终端运行 `unbezel-cli run`），在目标设备按需开启「查看画面与截屏」「远端键鼠输入」或「执行远程命令」权限。

在桌面端「设置 → 远程访问 → AI 接入 · MCP」点击 **复制 MCP 配置**，粘贴到支持 stdio MCP 的客户端（如 T3 Code、Claude Desktop、Cursor 等），启动命令为本机 `unbezel-cli` 路径，参数为 `mcp`。当前提供 13 个工具：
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

> **注意**：独立启动的 `unbezel-cli run` 面向可信局域网与自动化测试，监听端直接接受局域网自签 Ed25519 TLS 握手（不含桌面端配对审批弹窗，也不自动记录未知指纹），默认仍关闭 `--allow-agent` 与 `--allow-command-exec`。如需在公共网络下按设备严格审批、仅允许已配对设备或按茶几隔离权限，请运行桌面端并由 `unbezel-cli ctl` / `mcp` 复用其会话。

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
