# 调用方

每个 CLI 或 MCP 客户端以自己的身份调用。第一次操作设备前要由用户允许，撤销其中一个不影响其他客户端。

## 行为

- `ask-first`　新调用方可以查看设备和状态，操作时收到 `approval_required`，窗口顶部立即出现确认横幅。
- `revoke`　被撤销的调用方立即收到明确的拒绝，查看也不行。
- `no-rename`　被撤销后换一个名字，仍要重新经过允许。
- `others-unaffected`　其他调用方照常工作。
- `persist`　允许、撤销和调用记录在重启后保留。
- `user-only`　命令行不能允许或恢复调用方。
- `audit`　拒绝出现在调用记录里。

## 用户入口

- 新调用方第一次操作时，窗口顶部横幅的「允许」和「拒绝」。
- 「设置 → 远程访问」中允许、撤销、恢复调用方，查看调用记录。
- `unbezel-cli ctl callers`、`revoke-caller`、`activity`。

## 驱动方式

前提：`V start --approve cli --grant command_exec`。

1. `V ctl exec --target local --cmd "echo ok"`　`outcome` 为 `completed`。
2. `V ctl peers --caller-id probe`　正常返回，退出码 0。`V shot` 没有横幅。
3. `V ctl exec --target local --cmd "echo no" --caller-id probe`　退出码 1，错误含 `approval_required`。`V shot` 出现写有 `probe` 的横幅。
4. `V ctl revoke-caller --id probe`，再执行第 2 步　退出码 1，错误含 `caller_revoked`，横幅消失。
5. 把第 3 步的身份换成 `probe-2`　仍是 `approval_required`。
6. `V ctl restore-caller --id probe`　不是可用的命令，`probe` 仍被拒绝。
7. `V stop --keep-state`，再 `V start`　第 1 步仍可执行，`probe` 仍被拒绝，`V ctl activity` 里还有重启前的记录。

## 注意

- `--caller-id` 只对部分子命令生效，`peers`、`status`、`exec`、`activity` 支持，`state` 和 `focus` 始终使用默认身份。
- 点击「允许」的路径由 [desk/tests.rs](../../../../crates/unbezel-app/src/desk/tests.rs) 覆盖，这里不操作用户的鼠标。
