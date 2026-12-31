# 本机虚拟屏幕

一台电脑即可使用。在「工作空间」找到「添加设备」旁的「虚拟屏幕」，选择「最左侧」或「最右侧」，再点「开启虚拟屏幕」。系统会临时扩展出一块显示器。多屏电脑会使用所选方向最外侧那块屏幕的分辨率。

以右侧为例，指针越过最右边缘后，刚才的实体屏会显示新桌面。可以按住窗口标题栏拖过去，也可以在新屏上打开应用。把指针从新屏左边缘移回，或者连按两次 Esc 回到原屏。新屏上的窗口仍留在新屏。

「完成」只收起对话框。要结束会话，重新打开「虚拟屏幕」并点「关闭虚拟屏幕」，或退出应用。系统负责安置仍在扩展屏上的窗口。应用不会记住开启状态。显示布局会影响整台电脑，使用其他屏幕共享软件时也能看到多出来的显示器。

## Windows

在虚拟屏里点击启动应用、按 Windows + I 打开「设置」或按回车启动搜索结果时，请让指针留在虚拟屏上。若新出现的前台主窗口开在实体屏，Unbezel 会尝试将它移到虚拟屏，保留最大化状态。切回实体屏会取消尚未执行的移动。这个过程不会更换 Windows 主显示器。

如果应用只是激活进入虚拟屏前就已显示的窗口，窗口会留在原处。可以拖动标题栏跨屏。工具窗口、从属弹窗以及权限更高或自行重设位置的应用可能不会跟随。

需要 Windows 10 2004（内部版本 19041）或更高版本，才能使用[带指针的屏幕采集](https://learn.microsoft.com/en-us/uwp/api/windows.graphics.capture.graphicscapturesession.iscursorcaptureenabled)。

需要单独安装 [Virtual Display Driver](https://github.com/VirtualDrivers/Virtual-Display-Driver/releases)。请按上游说明使用签名包，安装时需要管理员权限。Unbezel 不内置驱动，也不会自动下载、安装或卸载它。

1. 在驱动中只配置一块空闲显示器，使用默认的 `MTT1337` 标识，确认支持相邻屏的分辨率。实体屏应保持为主屏。不要借用正在供其他软件使用的显示器。
2. 如果安装后 Windows 已经扩展到虚拟屏，在「设置 → 系统 → 显示」中选中这块虚拟屏，选择「断开此显示器的连接」。保留驱动和设备。这样关闭功能后就只剩原来的实体屏。若开启前已连接该虚拟屏，关闭时也会恢复其原有连接。
3. 打开 Unbezel 试用。若应用提示未找到 MttVDD，请检查设备管理器的「监视器」中能否找到硬件 ID 为 `MONITOR\MTT1337` 的设备。仅在「显示适配器」下看到驱动还不足以开启功能。

在 Windows 10 19044 双屏测试机上，26.12.3 的适配器安装成功但未枚举出监视器。[25.7.23 发行包](https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/tag/25.7.23)中的驱动 11.30.4.434 完成了双向扩展和恢复测试。这是单机兼容记录，其他系统请按上游说明选版。

## macOS

需要 macOS 14 或更高版本。在「系统设置 → 隐私与安全性」中允许 Unbezel 录制屏幕，按系统提示重新打开应用。虚拟显示器使用非公开的 `CGVirtualDisplay` 接口，系统升级可能影响可用性。虚拟屏画面通过 ScreenCaptureKit 在本机显示。

## 开发验证

在 Windows 上可单独测试窗口落点。主屏左侧或右侧需有一块顶边对齐的扩展屏。以下命令只在独立桌面上创建测试窗口，不切换用户桌面，也不改动显示配置。

```powershell
cargo test --locked -p unbezel-platform window_placement_on_private_desktop -- --ignored --nocapture
```

排查时查看 `virtual-screen` 日志。事件 `window-on-target` 表示窗口已在虚拟屏，`window-moved` 表示移动后已核对落点，`window-move-failed` 表示移动失败或未能在检查时确认落点。日志不包含窗口标题或输入内容。

常规测试不会主动改变显示布局。下列测试只在有一块空闲 MttVDD 的 Windows 交互桌面上手动运行。先停掉隔离实例，构建后串行执行。测试会短暂显示虚拟屏画面，并验证正常关闭与显示进程被强制结束时的恢复。

```powershell
cargo build --locked -p unbezel-app -p unbezel-cli
$env:UNBEZEL_TEST_APP = (Resolve-Path target\debug\unbezel-app.exe).Path
$env:UNBEZEL_HOME = Join-Path $PWD 'target\verify\verify-vscreen-worker'
cargo test --locked -p unbezel-platform virtual_screen -- --ignored --nocapture --test-threads=1
```

按 [verify-unbezel](../.claude/skills/verify-unbezel/SKILL.md) 启动隔离实例，在「工作空间」分别验证左右两侧，检查实体屏之间仍能直接移动。开启时停止隔离实例，确认系统恢复原有布局。手动检查拖动、点击、打字及连按两次 Esc，自动测试只用模拟坐标检查显隐。
