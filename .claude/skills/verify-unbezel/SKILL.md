---
name: verify-unbezel
description: 在真实运行的 Unbezel 桌面端上验证改动。启动一个与用户实例隔离的桌面端，用 unbezel-cli ctl 驱动，保存命令输出和窗口截图作为证据。改动桌面端、本地控制接口（CLI / MCP）、权限、配置或持久化后使用，也用于复现桌面端问题。
---

# 验证 Unbezel 桌面端

单元测试只能说明代码分支的行为。这里验证的是用户实际会遇到的结果。

用户自己的 Unbezel 通常正在运行，而且连着真实设备。所有操作都经过 [instance.py](scripts/instance.py)，它用 `UNBEZEL_HOME` 把身份、名册、配置、日志和收件目录放进单独的文件夹。

## 步骤

以下命令在仓库根目录执行，后文用 `V` 代指 `python .claude/skills/verify-unbezel/scripts/instance.py`。

1. **构建**　`cargo build -p unbezel-app -p unbezel-cli`。改完代码要重新构建。Windows 上要先停掉实例，否则程序文件被占用。
2. **启动**　`V start`。打印 `ready` 表示应用已能应答，不只是进程存在。桌面上会出现一个窗口。脚本不能给自己开放权限，需要时在启动前写入：`V start --approve cli --grant command_exec`，两个参数都可重复，也可用于保留的状态。
3. **体检**　`V doctor`。确认是本次启动的进程，且路径都在隔离目录内。结果出乎意料时先跑这一步。
4. **操作**　按[功能地图](features/README.md)选对应的功能，用 `V ctl …` 执行。
5. **截图**　`V shot <名称>`。只画出该窗口的内容，不会截到桌面上的其他东西。仅支持 Windows。
6. **停止**　`V stop`。只结束本次启动的进程，删除隔离目录，保留证据。验证重启后的行为时用 `V stop --keep-state`，再 `V start`。

需要两个实例时，用 `V --name other start` 区分。

## 证据

保存在 `target/verify/evidence/<实例名>/`，每次 `ctl` 调用记录命令、退出码和输出。

- 同时记录操作和操作后的状态，只有最后一张截图不够。
- 有副作用的操作要从另一个入口再读一次。例如授权后既看 `capabilities`，也实际执行一次。
- 截图和 `status` 可能包含局域网内真实设备的名称，不要发到公开的地方。
- 走不到的路径写明试过的命令和缺少的条件，不要用别的路径代替后算作通过。

## 不要做

- 不要直接运行 `unbezel-cli ctl`。没有 `UNBEZEL_HOME` 时，它操作的是用户的实例。
- 不要对 `local` 使用 `pointer`、`keyboard`、`clipboard` 和 `screenshot`。它们作用于用户真实的鼠标、键盘、剪贴板和整个桌面。
- 不要使用 `ssh:` 目标。隔离实例仍会读取用户的 `~/.ssh/config`。
- 不要对「附近设备」里的真实设备发起配对。
- 不要按进程名结束 Unbezel。
