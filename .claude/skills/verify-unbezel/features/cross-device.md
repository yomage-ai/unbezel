# 跨设备

配对、跨屏键鼠、文件直传和共享茶几需要两台设备。

## 行为

- `pair`　双方核对配对码后互相加入。
- `cross`　鼠标越过贴合的边缘后，键鼠作用于对方。断线时收回，对方不残留按键。
- `transfer`　文件和茶几卡片完整到达。

## 用户入口

- 「附近设备 → 加入我的设备」，另一端「查看请求」。
- 在设备页拖动屏幕使边缘贴合，再移动鼠标。
- 把文件拖到设备行或茶几。

## 驱动方式

配对确认只能在界面上点击，CLI 没有对应命令，所以两个隔离实例目前无法自动连接。改动这些部分时运行下列测试，并在结论里写明没有经过真机验证。

| 行为 | 命令 |
| --- | --- |
| 焦点与按键释放，随机事件顺序 | `cargo test -p unbezel-core --test focus_properties` |
| 配对、名册、退出 | `cargo test -p unbezel-runtime --lib personal` |
| 共享茶几 | `cargo test -p unbezel-runtime --test circle_table_e2e` |
| 剪贴板、文件和远程命令 | `cargo test -p unbezel-runtime --test m2_m3_e2e --test p0_p1_e2e` |
| 丢包、乱序、同时重连 | `cargo perf-gate` |

## 注意

- 这些测试走本机回环和模拟平台，不覆盖系统发现、真实输入钩子和文件管理器拖放。
- 需要真机时，列出要用户操作的步骤和预期结果。
