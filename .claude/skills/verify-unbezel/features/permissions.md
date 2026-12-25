# 权限

脚本和 AI 能对本机做什么，由用户逐项决定。执行命令、截屏、输入、文件读写和使用 SSH 主机默认关闭。脚本只能收紧权限，不能放宽。

## 行为

- `deny-default`　新安装的实例拒绝执行命令。
- `allow-one`　只开放一项，其余保持关闭。
- `exec-result`　授权后返回标准输出和命令自己的退出码。
- `persist`　授权在重启后保留。
- `withdraw`　收回后立即拒绝。
- `no-self-grant`　命令行开放权限时收到 `approval_required`，策略不变。
- `ssh`　未勾选「通过 SSH 操作其他主机」时，对 `ssh:` 目标执行命令和传文件都被拒绝。

## 用户入口

- 「设置 → 远程访问」勾选权限后点「保存授权」。
- `unbezel-cli ctl policy`，只能关闭。

## 驱动方式

前提：`V start --approve cli`，尚未修改过权限。

1. `V ctl capabilities`　`policy` 中 `command_exec` 为 `false`。
2. `V ctl exec --target local --cmd "echo verify-marker"`　`outcome` 为 `denied`，`denial_reason` 为 `user_denied`，`stdout` 为空。
3. `V ctl policy --command-exec true`　退出码 1，错误含 `approval_required`，再查 `capabilities` 仍为 `false`。
4. `V stop --keep-state`，再 `V start --grant command_exec`，重复第 2 步　`outcome` 为 `completed`，`stdout` 含 `verify-marker`。
5. `V ctl exec --target local --cmd "exit 3"`　`outcome` 为 `completed`，`exit_code` 为 `3`。
6. `V stop --keep-state`，再 `V start`，再 `V ctl capabilities`　`command_exec` 仍为 `true`。
7. `V ctl policy --command-exec false`，再重复第 2 步　恢复为 `denied`。

## 注意

- 被拒绝时 `ctl` 的退出码仍是 0，要看 `outcome`。
- `clipboard` 默认开启，与其他几项不同。
- 通过界面勾选的路径由 [desk/tests.rs](../../../../crates/unbezel-app/src/desk/tests.rs) 覆盖。
- 本机截屏、键鼠、剪贴板和 `ssh:` 目标的拒绝由 [ipc.rs](../../../../crates/unbezel-runtime/src/ipc.rs) 的测试覆盖，不要在隔离实例上试。
