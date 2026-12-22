# 调用方

每个 CLI 或 MCP 客户端以自己的身份调用。撤销其中一个，不影响其他客户端。

## 行为

- `revoke`　被撤销的调用方立即收到明确的拒绝。
- `others-unaffected`　其他调用方照常工作。
- `persist`　撤销在重启后保留。
- `restore`　恢复后可再次调用。
- `audit`　拒绝和恢复都出现在调用记录里。

## 用户入口

- 「设置 → 远程访问」中查看调用记录和撤销授权。
- `unbezel-cli ctl callers`、`revoke-caller`、`restore-caller`、`activity`。

## 驱动方式

1. `V ctl revoke-caller --id probe`　`revoked` 为 `true`。
2. `V ctl peers --caller-id probe`　退出码 1，错误含 `caller_revoked`。
3. `V ctl peers`　默认身份 `cli` 正常返回，退出码 0。
4. `V stop --keep-state`，再 `V start`，重复第 2 步　仍被拒绝。
5. `V ctl restore-caller --id probe`，重复第 2 步　退出码 0。
6. `V ctl activity --limit 5`　能看到 `probe` 的 `caller_revoked` 和一条 `restore_caller`。

## 注意

- `--caller-id` 只对部分子命令生效，`peers`、`status`、`exec`、`activity` 支持，`state` 和 `focus` 始终使用默认身份。
- 调用记录只在内存里，重启后清空。先查记录，再停止实例。
