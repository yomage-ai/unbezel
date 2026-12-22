# 主窗口

启动后显示设备页，底栏给出本机名称、是否接收新连接、配对码和版本。

## 行为

- `launch`　窗口打开并显示设备页。
- `identity`　底栏显示实例名和配对码，与 `capabilities` 的 `fingerprint` 一致。
- `not-receiving`　隔离实例显示「暂不接收新连接」。

## 用户入口

- 打开 Unbezel。

## 驱动方式

1. `V shot main`　查看保存的图片，标题栏、「设备」和「共享茶几」入口、底栏都完整可见。
2. `V ctl capabilities`　`device_id` 和 `fingerprint` 与底栏一致。
3. `V ctl status`　`listening` 为 `false`，与底栏的接收状态一致。

其他页面和弹窗没有命令入口，需要人工点开后再 `V shot <页面名>`。检查项见 [DESIGN.md](../../../../DESIGN.md) 末尾的清单。

## 注意

- 窗口最小化时截图会报空白，先还原窗口。
- 「附近设备」会列出局域网内的真实设备，包括用户自己的实例，内容因环境而异，不要用它判断通过与否。
