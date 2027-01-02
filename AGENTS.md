# Unbezel 项目约定

涉及界面、交互或品牌资源时，先阅读 [DESIGN.md](DESIGN.md)。桌面端沿用现有 CPUI 主题和组件，标志使用 [Leap 品牌资源](assets/brand/README.md)。

修改界面后，按设计文档末尾的清单检查受影响的页面与状态。若调整了共用样式、导航或交互规则，同步更新设计文档。

## 验证与分支协作

- `main` 分支受 GitHub Ruleset 保护，**禁止直接推送或强推**。所有改动（含发版版本变更）须在独立功能分支或 worktree 上开发，提交 Pull Request 并通过全部 6 项跨平台 CI（`audit`、`verify-usp / formal`、`checks-linux`、`checks-windows`、`checks-macos`、`checks-android`）后，以 Squash 或 Rebase 合入（支持开启 Auto-merge）。
- 改动桌面端、本地控制接口、权限或持久化后，按 [verify-unbezel](.claude/skills/verify-unbezel/SKILL.md) 在隔离实例上验证。不要直接操作用户正在运行的 Unbezel。
- 提交前运行 `scripts/gate.ps1`（Windows）或 `scripts/gate.sh`（macOS）。

## 规则由什么保证

同一个错误出现第二次时，在这里加一行，并优先用类型、lint 或测试拦住它。

| 规则 | 由什么保证 |
| --- | --- |
| 连接路径升级只重开仍在查看的设备，保持原参数。命令行等待首帧时须区分超时、权限拒绝和中断 | [画面状态机](crates/unbezel-app/src/remote_viewer.rs)、[命令行断言](crates/unbezel-cli/src/ctl.rs) 与 [跨机验收](docs/cross-machine-test.md) |
| 观看或控制中更换连接须由两端在新连接上约定（`Ready`）：旧连接保留到切换那一刻，任何一方单独放弃都不得让另一方断线。连接因互拨淘汰或升级而被取代时，画面须在新连接上自动重开，不得报断线。定时重复的消息不算交互，否则控制期间永远等不到切换时机 | [path_upgrade.rs](crates/unbezel-runtime/src/hub/path_upgrade.rs) 穷举所有先后顺序，[两端回环](crates/unbezel-runtime/src/hub/tests/path_upgrade.rs) 用真实连接核对 |
| 保存状态用 `storage::write_atomic`，移动文件用 `storage::rename`。Windows 上杀毒软件会短暂占用文件，直接改名会失败 | [clippy.toml](clippy.toml) |
| 本机数据的路径从 `storage::data_dir` 取，隔离实例才不会碰到用户的数据（合理例外需在白名单登记原因） | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs) 的路径隔离门禁与白名单检查，`instance.py doctor` 检查控制文件和收件目录 |
| 任何事件顺序下，失去焦点的设备都不残留按键 | [focus_properties.rs](crates/unbezel-core/tests/focus_properties.rs) |
| 同一设备在实体跨屏与远程画面之间交接时，松开键鼠并保留租约。已结束或被拒绝的控制代不得凭迟到输入重新取得控制权 | [ControlLease.tla](formal/usp/ControlLease.tla)、[InputFocus.tla](formal/usp/InputFocus.tla) 与 [Rust 重放](scripts/verify-usp.py) |
| 同帧显示配置按包序号判新旧。解码器清空或复用后，旧回调不得占用新提交或推进画面 | [Resolution.tla](formal/usp/Resolution.tla)、[ResolutionRetry.tla](formal/usp/ResolutionRetry.tla)、[DecodeEpoch.tla](formal/usp/DecodeEpoch.tla) 与 [Rust 重放](scripts/verify-usp.py) |
| 撤销远程查看权限须作废待处理的中继请求，关闭旧发送器的控制与媒体提交入口。重新授权后须重新请求串流 | [StreamPermission.tla](formal/usp/StreamPermission.tla)、[SenderRevocation.tla](formal/usp/SenderRevocation.tla) 与 [Rust 重放](scripts/verify-usp.py) |
| 只有系统拖放能唤出茶几，按住鼠标选文字不能 | [hub.rs](crates/unbezel-runtime/src/hub.rs) 的手势测试，[drag.rs](crates/unbezel-platform/src/win/drag.rs) 用真实的 `DoDragDrop` 核对系统窗口类名 |
| 用 `python3 scripts/release_gate.py --push-tag vX.Y.Z` 创建正式标签，须有同一提交（或 Git Tree SHA 完全一致的同仓已合入 PR）的完整 6 项 CI，发布阶段直接并行执行性能门禁与三端打包避免重复全测 | [release.yml](.github/workflows/release.yml)、[release_gate.py](scripts/release_gate.py) 与 [test_gates.py](formal/usp/test_gates.py) |
| 明确要求立即发版时，将修复、工作区版本、锁文件与新增的 `release-notes/vX.Y.Z.md` 放在同一 PR。普通改动不新增该文件。主分支仅在实际测试树、同仓已合入 PR 头和合入提交完全一致且六项全绿时复用检查 | [CI 规划](scripts/ci_plan.py)、[自动发版](.github/workflows/auto-release.yml) 与 [门禁回归](formal/usp/test_gates.py) |
| 主分支格式检查覆盖上次成功 CI 后的全部推送，正式发布检查上个已发布版本以来的改动。Nightly 关键检查失败时禁止正式发布，正式 TestFlight 上传等待 GitHub Release 成功 | [基准选择](scripts/ci_base.py)、[发布检查](scripts/release_gate.py) 与 [门禁测试](formal/usp/test_gates.py) |
| 单线程串流回环测试须在等待桌面帧时同时处理发送端反馈，超时记录队列、池、重传和帧状态。控制包恢复按实际缺失符号验收 | [超宽屏与打字回环](crates/unbezel-stream/tests/e2e_pipeline.rs) 与 [NACK 压力回归](crates/unbezel-stream/tests/hybrid_nack_and_dirty_rects.rs) |
| 按字节截取外部字符串须验证 UTF-8 边界，错误信息不得包含凭据 | [中继 URI 回归](crates/unbezel-transport/tests/fuzz_regression.rs) |
| 采样进程级 RSS、文件描述符和线程数的长稳测试，每种负载独占一个测试进程，避免把其他测试的套接字算作泄漏 | [内存负载](crates/unbezel-perf/tests/soak_micro.rs) 与 [运行时负载](crates/unbezel-perf/tests/soak_runtime.rs) |
| 单线程零分配测试只统计被测线程，避免测试框架的并发分配干扰计数。跨线程中继测试仍须覆盖收发线程 | [alloc_counter.rs](crates/unbezel-perf/src/alloc_counter.rs)、[并发分配回归](crates/unbezel-stream/tests/zero_alloc_hot_path.rs) 与 [中继测试](crates/unbezel-stream-transport/tests/zero_alloc.rs) |
| 带超时的 UDP 接收一律走 `recv_wait`，先等可读再接收。Windows 的 `SO_RCVTIMEO` 会无声丢掉恰好在超时那一刻到达的数据报，丢包再被当成拥塞而降画质。本机回环丢包按产品缺陷排查，不得在测试里豁免 | [recv_wait.rs](crates/unbezel-stream-transport/src/recv_wait.rs) 的 `datagrams_arriving_around_the_timeout_are_kept` 与 [流水线回环](crates/unbezel-stream/tests/e2e_pipeline.rs) |
| 直连局域网降码率只能依据同一批包的离开与确认时刻（`DeliveryMeter`）。观看端上报的单向延迟含其自身处理时间，不得单独作为拥塞证据，否则观看端一忙画面就变糊 | [path_budget.rs](crates/unbezel-stream/src/path_budget.rs) 的直连与公网链路模拟，[tlc_congestion_loop](crates/unbezel-stream/src/sender/tests/commit.rs) |
| Windows 上一台 D3D11 设备写、另一台读的画面一律走 `SharedTexture`，由它让读方等写方的显卡工作做完。`Flush` 只提交不等待，显卡被游戏占满时读方会拿到上一帧，画面就往回跳 | [win_shared.rs](crates/unbezel-stream-hw/src/win_shared.rs) 在繁忙显卡上核对读写两个方向，[static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs) 的 `textures_cross_d3d11_devices_only_through_shared_texture` 禁止在别处使用原始共享句柄 |
| 恢复帧自己解不出时必须立即要关键帧，再要同样的恢复帧只会一直定住。一帧拆成多块时须把恢复标记带到解码处 | [VideoRecovery.tla](formal/usp/VideoRecovery.tla) 与 [接收端重放](crates/unbezel-stream/src/receiver/tests/pipeline.rs) |
| UDP 发送节流测试用逻辑时钟检查预约时隙和抢占顺序，真实回环检查收包顺序，避免把运行机调度延迟算作额外时隙 | [udp.rs](crates/unbezel-stream-transport/src/udp.rs) 的 `microsecond_pacer_preserves_spacing_when_paced_interactive_preempts_bulk` |
| 后台 UDP 响应/中继线程计数必须在 `send_to` 前以 `Release` 递增（失败回滚）并以 `Acquire` 读取，测试等待就绪用有界轮询而非固定短 sleep | [nat.rs](crates/unbezel-stream-transport/src/nat.rs)、[relay.rs](crates/unbezel-stream-transport/src/relay.rs)、[ubr3_relay.rs](crates/unbezel-stream-transport/src/ubr3_relay.rs) |
| WAN 退避须先于 `HybridEncoder::encode_frame` 修改 `prev_frame`。从 GPU 切回 CPU 时不得用未发出的画面作差分基准。退避或发送失败后须能在静止时重试，完整发出关键帧后才解除请求。混合帧缺失或乱序越界时须冻结干净画布并请求 `REQUEST_KEYFRAME`，严禁在失步画布上继续叠 `BlitOp` | [HybridCommit.tla](formal/usp/HybridCommit.tla)、[VideoCommit.tla](formal/usp/VideoCommit.tla)、[收发重放](crates/unbezel-stream/src/sender/tests/commit.rs) 与 [运行时回归](crates/unbezel-runtime/src/usp_stream/sender_commit.rs) |
| 放弃一帧须撤销所有图块历史写入。整帧视频覆盖的图块在无损修复前不得作为滚动复制源，回到无损更新时须完整修复有损图块；局部稀疏编辑（打字、光标闪烁）不得饿死其余静止有损图块的渐进无损细化 | [TileHistory.tla](formal/usp/TileHistory.tla)、[Settle.tla](formal/usp/Settle.tla) 与 [Rust 重放](crates/unbezel-stream/tests/refinement.rs) |
| QUIC 不可靠数据报发送通道必须具备足够缓冲区（≥ 2 MiB）、有界优先发送队列、微秒限速器、真实 `tx_queue_len()` 背压与 `send_buffer_space()` 余量守卫，防止大帧在 Quinn 内部静默队首自淘汰；WAN `SettleRefine` 须受单帧字节上限约束且超额图块保持待修复 | [QuicPacing.tla](formal/usp/QuicPacing.tla)、[Rust 重放](crates/unbezel-stream/tests/quic_pacing.rs) 与 [Quinn 回环测试](crates/unbezel-stream-transport/src/fallback.rs) |
| USP 跨层状态、时钟、拥塞反馈与呈现路径变更须核对形式性质并更新对应的 Rust 重放。迟到的区域清除包不得撤销新帧的遮罩 | [覆盖规则](formal/usp/coverage.md)、[变更检查](scripts/usp_coverage.py) 与 [HybridRoi.tla](formal/usp/HybridRoi.tla) |
| `Drop` 实现（及 `drop` 调用的同类型清理方法）严禁在锁上 `.unwrap()`/`.expect()`，防止 panic 展开期二次 panic 中止进程 | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)（`drop_impls_never_unwrap_or_expect_locks`） |
| `Cargo.toml`、`.cargo/config.toml`、`.github/workflows/*.yml` 与 `build.rs` 严禁硬编码 `target-cpu=native` 或非通用 SIMD 特性（如 `+avx2`、`+avx512`、`-march=native`） | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)（`build_configs_forbid_non_portable_cpu_and_simd_flags`） |
| 跨平台 FFI 与 TLS 边界：Windows `WDA_EXCLUDEFROMCAPTURE` 必须经 `RtlGetVersion` 校验 Win10 2004（build ≥ 19041）并失败降级；macOS ObjC 桥接入口必须具备 `@autoreleasepool`/`AutoreleasePool`、`@try/@catch`（Rust 回调 `catch_unwind`）、`-fobjc-arc`、类型化 `objc_msgSend` 及 AppKit/HIToolbox 主线程守卫；workspace 内 `reqwest` 依赖与客户端构造统一锁定 `rustls-tls` 与最低 TLS 1.2 | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)、[privacy.rs](crates/unbezel-platform/src/privacy.rs)、[workspace.rs](crates/unbezel-platform/src/win/workspace.rs) |
| 移动端 FFI 恐慌与 ABI 契约及分层隔离：`unbezel-ios`/`unbezel-android` 所有 `#[unsafe(no_mangle)]` 导出入口必须包裹 `catch_unwind`；`unbezel_ios.h` 与 `UnbezelNative.kt` 符号和参数数须与 Rust 导出 1:1 同步；`MobileAction` 写方向契约须与 Swift/Kotlin 调用对齐；纯核心/协议 crate 严禁引入 `tokio`/OS/UI 依赖 | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)、[action_contract.rs](crates/unbezel-mobile/tests/action_contract.rs)、[test-ios-contract.sh](scripts/test-ios-contract.sh) |
| 跨版本线缆/存储兼容与恶意输入抗性：`unbezel-proto` / `unbezel-relay-proto` / `unbezel-stream-proto` 与 `PersonalSpace` 持久化变更必须通过 v0.3.0 黄金语料库解码；公网/解析边界与自更新归档解压必须通过畸形输入/解压炸弹回归和 `fuzz/` 模糊测试 | [wire_golden.rs](crates/unbezel-proto/tests/wire_golden.rs)、[storage_golden.rs](crates/unbezel-runtime/tests/storage_golden.rs)、[fuzz/README.md](fuzz/README.md) |
| 锁顺序与长稳防回归：`unbezel-runtime` 与 `unbezel-mobile` 全部同步锁必须使用 `OrderedMutex`/`OrderedRwLock` 并在 debug/test 下校验锁层级与跨线程 AB-BA 环路；全仓禁用 `clippy::await_holding_lock`；核心原子/锁原语经 `loom/` 穷举弱内存序交错；PR/Nightly 经 `ci.yml`/`nightly.yml` 与 `unbezel-perf compare --anchor`/`soak --mode all` 守卫跨平台编译（含 iOS Simulator / Android APK）、Linux/macOS ASan/TSan/Miri、双锚点基线防漂移与 RSS/FD/线程泄漏 | [lock_order.rs](crates/unbezel-core/src/lock_order.rs)、[static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)、[loom/README.md](loom/README.md)、[ci.yml](.github/workflows/ci.yml)、[nightly.yml](.github/workflows/nightly.yml)、[deny.toml](deny.toml) |
| 崩溃现场与卡顿可观测：`unbezel-app`/`unbezel-cli`/`unbezel-relay` 启动须注册脱敏 Panic Hook（落盘至 `storage::data_dir()/crashes` 并随 `diag_bundle` 导出），桌面端主线程经 `MainThreadWatchdog` 监测帧卡顿 | [crash.rs](crates/unbezel-runtime/src/crash.rs)、[watchdog.rs](crates/unbezel-runtime/src/watchdog.rs)、[diag_bundle.rs](crates/unbezel-runtime/src/diag_bundle.rs) |
| macOS 后台轮询线程严禁调用 `AXUIElementCreateSystemWide()` 或对自身 PID 查询 `AXUIElement`（同进程 AX 会同步重入 AppKit / `accesskit_macos` 非线程安全 `RefCell` 触发 `SIGABRT`）；前台 PID 由主线程 `NSWorkspace`/`NSApplication` 观察者缓存，后台仅对 `pid != self_pid` 构造 `AXUIElementCreateApplication` | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)（`macos_ax_background_pollers_forbid_system_wide_and_self_pid_queries`）、[mac_foreground.rs](crates/unbezel-platform/src/mac_foreground.rs) 与 [mac_foreground.m](crates/unbezel-platform/src/mac_foreground.m) |
| macOS 所有 `NSPasteboard` 访问（含 `generalPasteboard` 与 `NSPasteboardNameDrag` 的文本、图片、文件及拖放读写）必须经 Objective-C ARC 桥接 `mac_pasteboard.m`（`@autoreleasepool` + `@try/@catch` + GUI 模式下经可取消的 `dispatch_async(main_queue)` 主线程执行器与 CPUI/AppKit 串行，拖放探测采用非阻塞缓存+异步刷新）及 Rust 私有 `mod locked_pasteboard` 独立进程全局锁 `GENERAL_PASTEBOARD_LOCK` / `DRAG_PASTEBOARD_LOCK`，防止多线程并发刷新 `-[NSPasteboard _updateTypeCacheIfNeeded]` 触发 `SIGSEGV` 或 ObjC 异常越界 | [static_invariants.rs](crates/unbezel-core/tests/static_invariants.rs)（`macos_pasteboard_access_is_globally_serialized_and_pool_guarded`）、[mac_pasteboard.m](crates/unbezel-platform/src/mac_pasteboard.m)、[mac.rs](crates/unbezel-platform/src/mac.rs) 与 [mac_file_promise.m](crates/unbezel-platform/src/mac_file_promise.m) |
