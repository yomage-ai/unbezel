# 用 AI 或脚本操作桌面设备

在目标桌面端的「设置 → 远程访问」勾选「执行远程命令」并保存授权。设备探测、后台任务和凭据注入支持本机与新版原生 QUIC 桌面端，受现有命令权限和调用方撤销规则约束。旧桌面端、移动端和 SSH 主机保留原来的同步命令能力。新功能遇到不支持的目标时会报错，不会自动切换到 SSH、模拟键鼠或重试执行。

## 确认目标

1. 调用 `unbezel_peers`。默认只返回本机和在线设备的 ID、名称、平台、指纹与可直接使用的 `target`。传 `full: true` 获取布局、个人设备名册、版本和 SSH 等原始详情。命令行保留 `ctl peers` 的完整输出，可加 `--compact`。
2. 优先沿用返回的 `target`。在多设备连接中，`fp:<指纹>` 指向对应的在线设备。重连时重新获取列表，用之前记录的指纹核对身份。不要凭相同的显示名猜测。
3. 用 `unbezel_capabilities` 确认授权。调用 `unbezel_inspect` 可读取主机名、系统版本、架构、硬件型号、CPU、内存和系统盘可用空间、执行用户与 Unbezel 版本。缺失的系统信息可能留空。内存和磁盘容量以字节及 GiB 返回。

4. 新版 `unbezel_capabilities` 分别给出 `file_access.read` 与 `file_access.write`。检查 `scope` 和 `roots`，区分 `denied`、`inbox_only`、`restricted` 与 `unknown`。原生桌面授权中的空列表表示只允许收件目录。老设备没返回目录时，请明确提供实际收件路径。旧服务端可能完全缺少 `file_access`。
5. 检查 `mcp_version`、`daemon_version` 和 `version_match`。前两项分别指调用方的 MCP 可执行文件和本地桌面服务。远端版本和后台任务能力以 `unbezel_inspect` 为准。macOS 建议使用 `/Applications/Unbezel.app/Contents/MacOS/unbezel-cli mcp`，应用更新后重新连接 MCP 以刷新工具列表。

## 串流启动与验收

`ctl stream start` 默认异步提交。传 `--wait-secs 1..30` 时，只有当前请求的状态为 `active` 且收到首帧才返回 0。等待超时返回 3，权限拒绝返回 4，启动后中断返回 5。参数或控制接口错误返回 1。超时只结束等待，需要关闭画面时执行 `ctl stream stop --target <设备>`。选择显示器使用 `--display`，不支持 `--display-index`。

`stream stats` 的 `frames_completed` 仍统计协议重组块，`visual_events` 和 `visual_keyframes` 统计送往显示端的画面及关键帧。一次采集可能同时产生桌面更新与视频更新。[跨机验收说明](cross-machine-test.md) 介绍如何在隔离实例上复测。

## 跨调用跟踪任务

`unbezel_exec` 默认等待结果。传入 `background: true` 后，目标设备立即返回 `task_id`。接下来各工具均沿用同一个 `target` 和调用方。

| MCP 工具 | 额外参数 | 用途 |
| --- | --- | --- |
| `unbezel_task_list` | 无 | 列出自己的运行中与近期任务。断线后重新连接，先查列表，避免重复执行 |
| `unbezel_task_status` | `task_id` | 查询状态、耗时、退出码及输出范围 |
| `unbezel_task_output` | `task_id`，可选 `cursor`、`limit` | 从游标读取 stdout 和 stderr。每次最多 16 块，按接收顺序返回 |
| `unbezel_task_cancel` | `task_id` | 请求终止，继续查询直到 `done: true` |

用返回的 `next_cursor` 继续读。若 `truncated` 为真，旧输出已被覆盖。等到 `done` 为真且 `has_more` 为假才算读完。普通任务保留最近 512 KiB 或 1024 块输出，先达到的上限生效。每个任务注册表最多同时运行 8 个，最多保留 32 条记录，完成后最多保留 30 分钟。记录只在目标运行时的内存里，网络重连后可查询，目标程序重启后清空。取消会尝试终止子进程，已分离的服务可能继续运行。

同步命令默认超时 30 秒，普通原生命令上限 5 分钟。后台任务默认 1 小时，最长 24 小时，使用 `timeout_ms` 调整。运行中 `ok` 为 null。完成后以 `ok` 和 `status` 判断结果，`outcome: completed` 只表示进程已退出。退出码为 0 时是 `succeeded`，非零时是 `command_failed`。拒绝、启动失败、超时、取消和中断后结果未知分别有独立状态。MCP 会将同步执行失败标为工具错误，查询失败任务的状态仍是一次成功的查询。

以下在控制端执行，假设已将 `unbezel-cli` 加入 PATH，目标是已授权的 macOS 设备 `mac`。

```bash
unbezel-cli ctl peers --compact
unbezel-cli ctl inspect --target mac
unbezel-cli ctl exec --target mac --background --cmd 'echo first && sleep 5 && echo last'
unbezel-cli ctl task-list --target mac
unbezel-cli ctl task-output --target mac --task-id "$TASK_ID" --cursor 0
unbezel-cli ctl task-status --target mac --task-id "$TASK_ID"
unbezel-cli ctl task-cancel --target mac --task-id "$TASK_ID"
```

将 `TASK_ID` 设为启动命令返回的任务 ID。使用 MCP 启动的任务需要由同一 MCP 客户端查询。

## 一次性凭据

在控制端把受信任凭据提供方的标准输出直接通过管道交给 `ctl secret-put`，避免让模型读取明文。用 `ctl callers` 查目标客户端 ID。下例从 macOS 钥匙串读取已保存的测试凭据。

```bash
security find-generic-password -s demo-runner -w |
  unbezel-cli ctl secret-put --target mac --for-caller mcp:t3-code
```

只将返回的 `secret_ref` 交给 MCP 客户端。在 `unbezel_exec` 的参数里引用它，以下命令只检查变量是否非空。

```json
{
  "target": "mac",
  "command": "test -n \"$RUNNER_TOKEN\"",
  "secret_env": { "RUNNER_TOKEN": "secret://REPLACE_WITH_RETURNED_REFERENCE" }
}
```

纯 CLI 场景可以省略 `--for-caller`，在同一调用方的 `ctl exec` 中传 `--secret-env "RUNNER_TOKEN=$SECRET_REF"`。每个值限 16 KiB UTF-8，去掉末尾单个换行符，每次最多 8 个引用。引用绑定调用方和目标身份，5 分钟过期，派发时一次性消费。网络异常后先查任务，不要直接重发。

凭据只在目标进程启动时注入环境。带凭据的命令关闭两路输出，返回 `output_suppressed: true` 和执行状态。审计不保存命令、输出、引用或凭据。引用防止工作流无意记录明文，仍须信任目标、调用方和运行的程序。程序可以访问凭据，也可能自行写日志或通过网络发送。优先使用直接从环境读取凭据的工具，避免展开到进程参数中。调用方身份沿用本机客户端声明的 ID，同名客户端共用身份。
