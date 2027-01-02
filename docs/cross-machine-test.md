# 通过 Unbezel 复测 Mac 与 Windows 串流

在 Mac 上运行 `scripts/cross-machine-test.py`。管理通道使用已配对设备的 Unbezel MCP，串流走临时配对的两个桌面实例。每轮创建新身份，结束时主动释放本轮的控制和媒体租约，再删除隔离数据目录。异常退出时，测试租约按计划时长加启动及清理余量到期。编译缓存及测试证据会保留。脚本不会调用 SSH、修改系统网络、切换分辨率或在桌面置顶播放动画。

## 首次配置

- 两端使用 Python 3.10 或更高版本、Git 和项目所需的 Rust 工具链。Windows 使用独立的 `unbezel-verify-*` 工作目录，基准提交与 Mac 相同。远端须允许后台命令和收件目录写入。
- 两端各自准备专用的测试中继配置目录，设备名以 `verify-` 或 `usp-test-` 开头。测试版本从该目录就地读取中继配置与凭据。不要提供日常使用的身份目录。测试配对仅传输这轮生成的 Windows 身份文件。
- 默认从 Mac 已安装的 Unbezel 应用包启动 MCP。可将以下路径放入 Git 忽略的 `target/verify/machines.json`，按目标 ID 分组。也可传入 `--profile`、`--remote`、`--remote-profile` 和 `--inbox`。

```json
{
  "win-test": {
    "profile": "/path/to/test-relay-mac",
    "remote": "F:/project/unbezel-verify-test",
    "remote_profile": "C:/test-relay-win",
    "inbox": "C:/Users/test/Downloads/Unbezel"
  }
}
```

## 运行

```sh
python3 scripts/cross-machine-test.py --target win-test --deploy --suite matrix
python3 scripts/cross-machine-test.py --target win-test --bidirectional --suite desktop-interactive --modes hybrid
python3 scripts/cross-machine-test.py --target win-test --win-source native --display 0
python3 scripts/cross-machine-test.py --target win-test --suite soak --net low
```

- `--deploy` 校验提交、打包变更的 Rust 和原生源码、Cargo 清单及测试脚本，校验传输内容并在两端构建带 `verify-stream` 的程序。Windows 如果存在测试脚本未管理的冲突改动，会停止部署并保留原文件。删除或重命名源文件时请重新准备独立工作目录。省略此选项会复用已经构建的程序。运行前比较两端的 `unbezel-cli --version`，启动后再核对每个隔离实例的应用版本。
- 默认方向为 Windows 发送画面、Mac 接收。用 `--reverse-only` 反向，用 `--bidirectional` 依次测两个方向。默认使用合成画面。只有显式设置发送侧 `--win-source native` 或 `--source native` 才会串流对应的真实桌面。真实桌面需系统授权，静止期间不要求连续发帧。
- `matrix` 覆盖拒绝授权、错误参数、双向混合图块与视频切换、输入回显、重复开流、发送端重启后重新拨号、QUIC 媒体受损恢复及限速中继。每个场景单独建连。与 `--deploy` 一起使用时还会在 Windows 运行 100 次混合 DPI 布局下的推边输入序列重放，检查到达停留时间后只发出一次焦点进入。该测试不操作实体鼠标。正常连接会尝试从中继升级到直连，实际路径见结果。用 `--repeat` 检查同参数的第二次启动是否有新的会话。用 `--redial --modes hybrid` 在首帧后重启 Windows 隔离发送端，等到 Mac 检测到中断，再由脚本重新请求串流并检查会话变化。协商支持心跳的连接在查看期间按往返时间设置 8 至 15 秒的无响应超时，静止画面仍有心跳时保持连接。该项与路径升级时客户端自动恢复分开统计。
- `--net impaired` 仅在测试版 QUIC 媒体通道的第 2 至 8 秒注入约 1% 丢包和 0 至 5 毫秒抖动，第 6 秒额外丢弃 250 毫秒的媒体包。控制通道保持连接。验收要求最终会话使用 QUIC，且自该会话首次观测到画面后至少 9 秒仍有新画面。保持中继或太晚才升级直连，都会因为无法确认完整注入和恢复而失败。该项无法证明物理断网后的重新拨号。用 `--relay-only` 关闭临时实例的 P2P。用 `--net low` 将目标媒体码率限制在 2 Mbps，发送节流保留协议开销余量。
- `desktop-interactive` 或 `--echo` 在虚拟输入端使用 20 次中文输入、20 次移动、滚动及拖动指令。接收端检测画面中 8 位标记和互补色块，按同一台机器的时钟统计从 CLI 启动到解码画面交付前的耗时。路径升级时，若原连接丢失命令应答，脚本会保存失败记录并继续等同一标记。切换到新会话的标记须与当前活动会话号匹配。脚本不会重发输入，未看到对应画面的探测照常计为失败。不会将按键、鼠标或文字写入操作系统。这个测量包含 CLI 进程启动与测试专用 GPU 读回，不覆盖真实输入法、面板扫描、系统悬浮动画或实体推边。
- 回显计时结束后另发校准画面，先显示黑白方格，再向下滚动 32 像素，最后只修改一个方格。接收端在标记行下方逐格检查中心亮度，容许编解码色差。每阶段最多等待 4 秒，漏检或发现残块均报错。该检查不保证整屏逐像素无损。
- 启用回显时，结果中的 `clarity` 统计静止文字的清晰度。合成画面左侧的代码区只使用六种固定颜色，逐帧计算颜色准确的像素占比，低于 99.5% 记为变糊，给出变糊的累计时长 `blurred_ms` 和最长一次 `longest_blur_ms`。显示时缩放过的帧颜色本就会混合，不计入统计。没有 `clarity` 表示画面宽度与窗口不一致，将 `--width` 设为统计信息中的 `presented_width` 再测。
- `soak` 每个方向运行至少 1800 秒，持续轮询状态和进度。使用 `--baseline <上次的 results.json>` 比较方向、模式、来源、宽度、网络条件、路径及编码相同的历史样本。显示器、输入探针数量、重启和重复开流设置也须一致。

## 判定与证据

正常动态画面的接收事件间隔 P95 目标为 25 毫秒，移动与中文回显 P95 分别为 60 和 80 毫秒。脚本会核对实际串流模式，合成混合场景要求至少两次轨道转换。缺首帧、错误参数被接受、未收到回显、合成画面连续十秒无进展、目标超限或缺少指定路径的证据都会使脚本以非零状态退出。静止真实桌面和弱网分别报告观测值。正常场景若回落到高延迟中继，仍保留原有阈值，分析时结合实际路径和 RTT。

每轮本机报告在 `target/verify/evidence/verify-mac-*/` 下。查看 `results.json`、`report.json`、采样序列和诊断包。反向的详细追踪与合成窗口截图在 Windows 对应的 `verify-win-*` 证据目录。Windows 截图只限隔离进程自身。诊断包中含双端日志，部分记录可能带有设备名，请勿直接公开。逐帧记录是最近 4096 条媒体事件的环形缓冲，长稳测试另看全程采样和累积计数。路径切换可能分配新会话号，`progress.sessions` 按会话列出最后观测到的计数，`sampled_frames` 汇总各会话的采样最大值。采样之间结束的会话可能有少量尾帧未计入。一次采集可能生成多条接收事件，不能直接用事件数估算屏幕刷新率。

发送端日志中的 `wan_defer` 统计 WAN 队列触发的采集退避，`vbv_skip` 为硬件码率控制主动放弃且不破坏参考链的帧数，`decode_skip` 为接收端持续积压触发的跳帧。用同一会话的相邻快照计算增量。中继有可能在本地队列为空时出现下游积压，需同时检查发送速率和接收速率。

若测试机离线导致清理失败，恢复连接后用对应目录中的 `instance.py --name <报告中的临时实例名> --profile release stop` 清理，勿按进程名结束其他实例。
