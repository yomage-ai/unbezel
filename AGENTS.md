# Unbezel 项目约定

涉及界面、交互或品牌资源时，先阅读 [DESIGN.md](DESIGN.md)。桌面端沿用现有 CPUI 主题和组件，标志使用 [Leap 品牌资源](assets/brand/README.md)。

修改界面后，按设计文档末尾的清单检查受影响的页面与状态。若调整了共用样式、导航或交互规则，同步更新设计文档。

## 验证

改动桌面端、本地控制接口、权限或持久化后，按 [verify-unbezel](.claude/skills/verify-unbezel/SKILL.md) 在隔离实例上验证。不要直接操作用户正在运行的 Unbezel。

提交前运行 `scripts/gate.ps1`（Windows）或 `scripts/gate.sh`（macOS）。

## 规则由什么保证

同一个错误出现第二次时，在这里加一行，并优先用类型、lint 或测试拦住它。

| 规则 | 由什么保证 |
| --- | --- |
| 保存状态用 `storage::write_atomic`，移动文件用 `storage::rename`。Windows 上杀毒软件会短暂占用文件，直接改名会失败 | [clippy.toml](clippy.toml) |
| 本机数据的路径从 `storage::data_dir` 取，隔离实例才不会碰到用户的数据 | `instance.py doctor` 检查控制文件和收件目录，其余靠审查 |
| 任何事件顺序下，失去焦点的设备都不残留按键 | [focus_properties.rs](crates/unbezel-core/tests/focus_properties.rs) |
| 只有系统拖放能唤出茶几，按住鼠标选文字不能 | [hub.rs](crates/unbezel-runtime/src/hub.rs) 的手势测试，[drag.rs](crates/unbezel-platform/src/win/drag.rs) 用真实的 `DoDragDrop` 核对系统窗口类名 |
| clippy 和测试在 Windows、macOS 上通过后才能发版 | [ci.yml](.github/workflows/ci.yml)，[release.yml](.github/workflows/release.yml) 依赖它 |
