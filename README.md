# Unbezel

[MPL-2.0](LICENSE) · [品牌使用](TRADEMARK.md) · [参与贡献](CONTRIBUTING.md) · [CLA](CLA.md) · [安全政策](SECURITY.md)

**One device. Control them all.** 从一台设备，操作你的所有设备。

用一套键鼠操作 Mac 和 Windows，在电脑和手机之间复制文字、传文件。想让几个人自己来拿文件，可以放到「共享茶几」。Unbezel 开源，设备通过局域网直连，无需账号。

[产品定位与开发路线图](docs/product-roadmap.md) · [个人空间设计与进度](docs/personal-space.md) · [性能预算与门控](docs/perf-budget.md) · [品牌资源](assets/brand/README.md)

## 3 步快速上手（桌面端）

1. **打开 Unbezel**　让两台电脑连到同一网络。安装对应平台的发布包，或从源码运行 `cargo run --release -p unbezel-app`。macOS 首次启动时，按提示授予「辅助功能」权限。
2. **配对自己的电脑**　在「附近设备」点「加入我的设备」，在另一端点「查看请求」。双方核对配对码并确认。找不到设备时，检查两台设备的网络、版本和可见性。
3. **移过屏幕边缘**　按桌上的实际位置拖动屏幕，让两块屏幕贴合。把鼠标移过蓝色边缘就能跨屏。连按两次 **Esc** 收回键鼠。Mac 与 Windows 会自动转换常用的 Ctrl 和 Cmd 快捷键，终端保留 Ctrl。

> 和他人分享文件，请从「共享茶几」邀请对方。在公共网络上，可在侧栏左下角选择「仅允许已配对设备」或「暂不接收新连接」。

## 现在可以做什么

- **Windows 和 macOS**　共用键鼠、同步剪贴板、互传文件、查看远程画面，也能邀请家人和同事使用共享茶几。接收文件默认保存在 `~/Downloads/Unbezel`，可在设置中更改。
- **Android**　可与手机、平板或电脑配对，同步文本并互传文件，也能独立创建茶几、分享照片和便签。跨屏操控需开启本机的无障碍服务。
- **iPhone 和 iPad**　可以独立配对、收发文件、共享文本和创建茶几，也能查看其他个人设备的画面，在支持输入的设备上点按和输入文字。
- **CLI 与 MCP**　脚本或 AI 可复用本机的连接，按授权范围截屏、操作界面、执行命令或读写文件。远端截屏、自动化输入和命令执行默认关闭。桌面端可在「设置 → 远程访问」勾选需要的权限，点「保存授权」生效，也可查看调用记录和撤销授权。

## 常见使用场景

### 1. 一套键鼠操作多台个人设备
在两台新版设备上打开 Unbezel，从「附近设备」选择「加入我的设备」，核对配对码并在另一台设备上确认。新设备与任意一台已有设备配对一次即可。各台设备会自动连接同一网络内可达的成员。需要临时断开时，暂停对应设备即可。

**从旧版升级**　首次启动会丢弃旧版配对、授权、屏幕布局和旧茶几。已有的新版「我的设备」和新版茶几会保留。仅通过旧版连接的设备，请各自与任一现有成员重新配对一次。

**排列屏幕**　在桌面端的设备页拖动屏幕，让相邻边缘贴合。沿蓝色接缝移动鼠标即可跨屏。设备离线后会保留位置。两组设备分开使用时，各自调整不同屏幕，重连后两边的调整都会保留。遇到「位置重叠」时，可直接拖开屏幕，或点击画布上的建议按钮移到空位。

**一台电脑接了多块屏幕**　在 macOS 或 Windows 的显示设置中排列主屏和扩展屏。两端都支持多屏时，画布会按系统排列显示每块屏幕。拖动远端任一屏幕可移动整台电脑，蓝线标出能跨到其他设备的外沿。要把文件发给这台电脑，拖到它的任一屏幕即可。旧版设备仍显示为一整块桌面。

**本机虚拟屏幕（实验功能）**　在「工作空间 → 虚拟屏幕」选择最左侧或最右侧，开启后把鼠标移过对应外沿，就能在同一块屏幕上使用扩展桌面。往回移或连按两次 Esc 返回，无需配对。Windows 需另装虚拟显示驱动，macOS 需屏幕录制权限。详见[使用与兼容性说明](docs/virtual-screen.md)。

**跨电脑复制文件**　在访达或文件资源管理器复制文件或文件夹，到另一台电脑的目标目录按 `Cmd + V` 或 `Ctrl + V`。两台电脑都要使用支持此功能的版本，以「我的设备」在局域网直连，并在「设置 → 常规」开启自动同步和「跨设备复制文件和文件夹」。复制时共享文件名、相对目录和大小，应用读取时按需下载到临时目录。较慢的传输可在屏幕右下角和「传输记录」查看进度。Mac 访达中按一次 `Cmd + V`，慢传时 Unbezel 会尝试记住当前文件夹，下载完成后自动保存。首次可能需允许 Unbezel 自动化控制访达。进度浮窗显示速度和预计剩余时间，可取消。若未授权或无法确定保存位置，请按「文件已就绪」提示再粘贴一次。剪贴板管理工具也可能触发读取。源文件保留，首次粘贴前请保持来源在线且不要重新复制。每批最多 2,000 项、16 层文件夹，跳过符号链接。

**跨电脑拖放**　在局域网直连的两台个人电脑上开启键鼠控制和文件交换。把访达或文件资源管理器里的文件拖到远端实时画面内的文件夹，或从画面里按住文件拖出到本机。使用实体跨屏时，在目标屏幕边缘停留约 180 毫秒，等另一台电脑出现拖拽图标再继续移动，松手复制，按 `Esc` 取消。也可以在受控电脑上拖住文件，沿接缝返回本机。源文件会保留，无需开启剪贴板同步。

目标应用需要接受 macOS 文件承诺或 Windows 虚拟文件。只接受已有本地路径的应用可先拖到桌面。仅看模式、跨网连接或旧版本仍可把文件拖入画面发到对方收件箱。目标应用拒绝原生拖放时不会另外发送一份。

**发给一台设备**　在设备行点「发文件」或「更多操作 → 发文件夹」，也可以把文件或文件夹拖到对应的设备行或屏幕。拖到设备页空白处会让你选择接收方。在「传输记录」查看待接收项目和收发记录。「已通知」表示等待对方接收。

**我的设备**　自己的设备默认共享剪贴板、文件直传和茶几。独立画面窗口从「看画面」打开，终端在设备行的「更多操作」或「设置 → 远程访问」里。

**手机和平板**　在「设备」页点选一台在线设备，用「发文件」或「看画面」操作。收到的文件和剪贴板在「传输记录」。设备断开后请重新选择，文件不会转发给其他在线设备。手动点「共享到设备」可向在线个人设备共享当前文本，有新内容时点「复制到本机」取回。iOS 被系统挂起后，回前台会重新发现附近设备。

**手机设置**　在「设备」右上角打开设置，查看本机远程访问、版本和运行日志。Android 支持通过无障碍服务接收键鼠操作。iPhone 和 iPad 可提供本应用画面。

**更新我的设备**　在电脑上打开「设置 → 更新」，或在手机和平板的「设备 → 我的设备」点开更新汇总。离线设备 24 小时内的检查结果会保留。批量更新只包含确认时在线且支持自动安装的设备。手机和平板在本机完成安装。

### 2. 和家人或同事共享茶几

Mac、Windows、Android、iPhone 和 iPad 都可以发起共享。选择对方的一台设备，双方核对配对码，对方点「加入茶几」即可。两边各自的个人设备会自动获得这张茶几的访问权。对方只能看到主动放上来的内容。

**桌面端**　在「共享茶几」点「新建茶几」，填入名称，可选「24 小时后关闭」。点「创建并邀请」，选择附近的设备发送邀请。也可以先自己使用，之后再点「邀请」。

茶几名称下方显示谁能看到内容。发起共享的一方可在「成员」里移出成员或解散茶几，受邀方可退出。操作对该成员的全部个人设备生效。只有一张茶几时直接打开，多张时可切换。拖入文件、点击「放文件」或在下方写便签，其他成员就能自己来拿。一次放入的多份文件或文件夹共用一张卡片，下载后保留文件层级。点「更多操作」可放文件夹、添加备注或整理布局。整理后的卡片位置会同步给其他成员。

点「打开小窗」可以把当前茶几留在屏幕上。小窗默认智能隐藏。鼠标在屏幕顶部中央停留约 0.3 秒可显示入口，点击或继续停留即可展开。拖文件靠近入口也能展开。收到新内容时会短暂提示，点击提示可打开对应的茶几。

在 Mac 和 Windows 上，按住茶几里的文件卡片，在画布内拖动可调整位置。拖出画布，松手即可复制到桌面、访达或文件资源管理器中的文件夹。其他成员分享的文件会在松手后开始接收，来源设备需保持在线。单击卡片仍可下载到默认接收目录。

拖着文件时，按住 `Shift` 或快速左右、上下晃动鼠标两次，茶几会在指针处展开。浮窗出现后可以松开 `Shift`，确认茶几后在窗内松开鼠标即可投放。按 `Esc` 取消。已固定的茶几会留在原位。

在「设置 → 跨屏与茶几」可选择智能隐藏、极简常驻、始终显示或关闭，也可更改停靠位置。关闭后仍可通过托盘或快捷键打开小窗，macOS 使用 `⌥ ⇧ T`，Windows 使用 `Alt + Shift + T`。

**手机和平板上的共享茶几**　打开「共享茶几」，点「新建茶几」，一部手机就能开始使用。自己的其他新版设备上线后也能看到这张茶几。从右上角「…」选择「邀请附近的人」。

- 用底部的「照片」「文件」「便签」放入内容，照片和文件可以多选，一次放成一张卡片。原件保存在发布设备，其他设备只同步卡片和预览。来源离线时仍能复制便签和链接，来源上线后再点「下载」。
- 点卡片查看，点卡片底部的按钮下载、打开或复制，长按可以分享、多选，或撤回自己放的内容。
- 在其他应用里点系统「分享」，选择「放到共享茶几」。Android 会直接放入，iPhone 和 iPad 在下次打开 Unbezel 时放入。
- 在「茶几成员」里移出对方，或从菜单退出茶几。移出和退出对该成员的所有个人设备生效。解散茶几会结束所有成员的共享。已经下载的文件会保留。
- 在「空间视图」缩放和平移，按住卡片可以拖动，新位置会同步给其他成员。下载后，iOS 可在「文件 → 我的 iPhone / iPad → Unbezel → UnbezelInbox」查看，Android 可在应用内打开或长按卡片另存。

**原来用过旧茶几**　请新建茶几，重新放入需要共享的内容，并邀请其他人。升级会清除旧茶几的卡片和成员记录，原文件和已下载的文件会保留。

### 3. 让 AI（MCP）或脚本操作你的另一台真机
在本机保持桌面端运行，在目标设备按需开启「查看画面与截屏」「远端键鼠输入」或「执行远程命令」权限。

在桌面端「设置 → 远程访问 → AI 接入 · MCP」点击 **复制 MCP 配置**，粘贴到支持 stdio MCP 的客户端（如 T3 Code、Claude Desktop、Cursor 等），启动命令为本机 `unbezel-cli` 路径，参数为 `mcp`。当前提供 21 个工具。可参考[桌面设备探测、后台任务和一次性凭据](docs/desktop-jobs.md)。

- 设备与状态：`unbezel_peers`、`unbezel_state`、`unbezel_capabilities`、`unbezel_ssh_hosts`、`unbezel_activity`、`unbezel_inspect`、`unbezel_logs`
- 画面与交互：`unbezel_screenshot`、`unbezel_pointer`、`unbezel_keyboard`、`unbezel_clipboard`、`unbezel_focus`、`unbezel_ui_tree`、`unbezel_ui_action`
- 命令与文件：`unbezel_exec`、`unbezel_file_push`、`unbezel_file_pull`
- 后台任务：`unbezel_task_list`、`unbezel_task_status`、`unbezel_task_output`、`unbezel_task_cancel`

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

## 仓库结构

运行 `python3 scripts/verify-usp.py` 可验证远程串流的画面提交、分包重组、FEC 恢复、丢包统计、长时参考帧（LTR）恢复、会话生命周期、中继回退、控制权交接、键鼠释放、动态分辨率、DPI、异步解码、混合编码的差分基准、关键帧重试、图块历史缓存回滚、视频静止后的无损细化和串流撤权。参见 [TLA+ 模型、反例和验证范围](formal/usp/README.md)。

```text
unbezel/
├── android/               # Android Jetpack Compose 应用与无障碍服务
├── ios/                   # iOS / iPadOS SwiftUI 应用与 XCFramework 桥接
├── docs/
│   ├── product-roadmap.md # 产品定位、优先级与验收场景
│   ├── personal-space.md  # 个人空间、多设备连接与升级设计
│   └── perf-budget.md     # M0–M4 全阶段性能预算与门控规范
├── scripts/
│   ├── gate.ps1           # Windows 一键全门控（形式化验证、静态检查、测试、性能）
│   ├── gate.sh            # macOS/Linux 一键全门控
│   ├── package-android-apk.sh
│   ├── package-ios-ipa.sh
│   └── package-mac-app.sh
└── crates/
    ├── unbezel-app/       # 纯 Rust (CPUI) 桌面应用、多设备布局、独立实时画面与更新器
    ├── unbezel-mobile/    # Android / iOS 共用移动引擎、平台桥接与 UI 状态投影
    ├── unbezel-android/   # Android JNI 薄壳桥接
    ├── unbezel-ios/       # iOS C-ABI 薄壳静态库桥接
    ├── unbezel-proto/     # 设备、焦点、输入、共享圈与授权协议 + postcard 零分配编解码
    ├── unbezel-core/      # 纯内存桌面空间状态机：毫米拼接、防误触、防卡键、智能键位、惰性剪贴板
    ├── unbezel-transport/ # mDNS+UDP 自动发现、Ed25519 双向 TLS QUIC 三信道隔离、BLAKE3 流式传输与自愈重连
    ├── unbezel-platform/  # Win32 / macOS 原生输入捕获、注入、截屏与 MockPlatform
    ├── unbezel-runtime/   # 多机 Hub 编排层、SSH/原生 Shell 执行器、审计与本地控制 IPC
    ├── unbezel-perf/      # 全阶段性能门控引擎
    └── unbezel-cli/       # 命令行入口、网络诊断、ctl 控制与 MCP 服务
```

## 开发与质量门控

在 macOS 或 Linux 上运行 `bash scripts/gate.sh`，在 Windows 上运行 `.\scripts\gate.ps1`。先准备 Rust、Python 3 和 Java（CI 使用 Java 21）。脚本依次检查 Rust 增量格式、运行 USP 形式化验证、Clippy、工作区测试和发布性能检查。首次运行会下载并校验 TLC，离线配置见[验证说明](formal/usp/README.md)。

PR 必须经过六项检查。依赖审计、[USP 验证](.github/workflows/usp.yml) 与四个平台任务在变更分类后并行执行。纯文档或社区模板 PR 仍可走轻量检查，发布时不能用它代替完整验证。PR 在 GitHub 托管机运行。Rust 测试默认使用两个测试线程，本地可用 `RUST_TEST_THREADS` 调整。Android 测试在启动前校验 [Robolectric SDK 清单](scripts/robolectric.sha512)，切换 Robolectric 版本时同步更新文件名和校验值。

合入 `main` 时，[CI](.github/workflows/ci.yml) 会核对同仓已合入 PR 的实际测试树、PR 头提交和合入提交。三者相同且最近一轮完整六项检查通过时，主分支保留累计格式检查并复用原始结果。此时六个重复任务显示为跳过，发布门禁会重新读取 PR 检查记录。无法确认时自动跑完整 CI，macOS 默认使用 Mac mini。要强制全测，在 Actions → CI → Run workflow 选择 `main` 和运行器。主分支已有实际失败时不能用 PR 的结果覆盖。

本地的 [格式检查](scripts/fmt_check.py) 以与 `origin/main` 的共同祖先为基准。PR 使用目标分支，主分支 CI 回溯最近一次成功的主分支祖先，覆盖中途取消或失败的推送。

### 正式发布

- **普通开发**。功能 PR 合并后只验证主分支。可用 Squash 或 Rebase，也可以为该 PR 开启 Auto-merge。
- **修复后立即发布**。在同一个 PR 里更新 `Cargo.toml` 的工作区版本和 `Cargo.lock`，并新增非空的 `release-notes/vX.Y.Z.md`，将文件名改成对应的新版本。文件内容同时用于 GitHub Release 和更新清单。新增这份文件即请求自动发布，版本须高于合入前的版本。PR 检查摘要会显示发布请求。
- **批量发布**。多个功能 PR 合入后，单独开一个 PR 做上述版本和说明变更。无需修改工作流。

主分支 CI 成功且提交仍是 `main` 最新提交后，[自动发布](.github/workflows/auto-release.yml) 调用 `python3 scripts/release_gate.py --push-tag vX.Y.Z`。脚本检查完整 CI、最近的 Nightly 关键任务及上一个已发布正式版以来的累计格式。仓库内置令牌推送标签后，工作流显式调度标签对应的 [Release](.github/workflows/release.yml)。普通开发和手动重跑全量 CI 都不会创建标签。

**手动及恢复路径**。用 `python3 scripts/release_gate.py` 只读检查当前 HEAD 的 GitHub Actions 结果。需要手动发版时，在确认的主分支提交上运行上述 `--push-tag` 命令，需登录 GitHub CLI。已有标签不会被移动或重复调度。若标签已创建但调度失败，在 Actions → Release → Run workflow 选择该标签并填入相同版本。发布前会再次核对标签、版本、CI、Nightly 和格式。

[Windows 依赖缓存预热](.github/workflows/windows-cache.yml) 在主分支独立运行，缓存首次生成或依赖变动时可能需要冷构建。发布时三端并行打包，Mac mini 先完成性能检查，再分目录处理两种架构，任一失败即停止发布。正式发布检查七个安装包或更新归档，生成校验和与更新清单。GitHub Release 成功后单独上传 TestFlight。只上传 TestFlight 仍可独立运行，缺少完整 CI 时单独执行 USP 验证。

若 [Nightly](.github/workflows/nightly.yml) 在主分支的 Fuzz、Linux 或 macOS Sanitizer、Miri、Loom 和组网测试有失败或缺项，发布检查会列出任务及链接。修复后在 `main` 手动运行 Nightly，等关键任务通过再发布。Linux TSan 单独运行移动引擎释放和回调重入测试，再运行完整并行测试，三份日志保存在 `tsan-mobile-*`。取消任务不能清除已有失败。

Release 与 Nightly 的性能任务互斥。[性能检查](scripts/measure_perf.py) 记录 CPU 负载、可用空间和系统热状态。已知的吞吐或计时指标超限时，须有两次独立完整复测都通过同一预算。数据不完整、内容校验失败和程序异常直接失败。报告保留 30 天，Nightly 仍比较滚动与固定基线。

Mac mini 的整文件吞吐量先校验一次预热传输，再取三次测量的中位数。Nightly 按运行器与架构隔离性能基线。iOS 打包和体积检查共用 `ios-release` 构建配置。

## 许可、商业边界与品牌

除另有标注外，本仓库中的 Unbezel 代码与文档按 [Mozilla Public License 2.0（MPL-2.0）](LICENSE) 发布，允许商用、修改、再分发和自建中继；对外分发对受许可源文件的修改时，须按 MPL-2.0 条款提供对应文件的源码并保留适用的[归属声明](NOTICE)。历史版本请以对应版本的许可为准。

**开源与商业边界（Open-Core）**：本仓库按 MPL-2.0 开放个人跨端客户端、统一工作空间、USP 串流、共享茶几、CLI/MCP 及基础可自建中继；未来由 Shanghai Yomage Intelligent Technology Co., Ltd. 提供的官方 **Unbezel Cloud** 托管与调度控制面，以及面向团队与企业的 **Unbezel Pro / Enterprise**（集中管控台、设备池调度、SSO/RBAC、AI Agent 审计与合规、商业双授权等）将作为独立闭源商业产品提供，开源本地能力不受此限制。

外部贡献者提交 PR 须签署 [CLA](CLA.md)；如发现安全漏洞，请按 [安全政策](SECURITY.md) 私密披露。Leap 标志、应用图标及其平台副本适用[独立的素材许可](assets/brand/BRAND-LICENSE.txt)。发布衍生产品前请阅读[品牌政策](TRADEMARK.md)并核对[第三方许可](THIRD_PARTY_NOTICES.md)。
