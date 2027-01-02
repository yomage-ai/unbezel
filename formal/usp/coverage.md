# USP 变更和验证依据

[变更检查](../../scripts/usp_coverage.py) 同时读补丁的旧行和新行，按文件、Rust 函数或类型和字段识别下列边界。检查的范围是登记的实现位置。新模块、宏展开、原生驱动和运行环境仍需要评审。新增协议结构或字段找不到映射时，先登记它对应的性质。

| 变更 | 评审记录使用的性质 | 要更新的 Rust 重放 |
| --- | --- | --- |
| 视频区域、延迟合成 | `HybridRoi.Canvas` | [tlc_hybrid_roi 或 roi](../../crates/unbezel-stream/src/receiver/tests/pipeline.rs) |
| 编码器空输出、强制关键帧 | `EncoderRecovery.CleanSkip` | [tlc_encoder_recovery](../../crates/unbezel-stream/src/sender/tests/commit.rs) |
| 视频断档后的恢复请求 | `VideoRecovery.Escalate` | [tlc_video_recovery](../../crates/unbezel-stream/src/receiver/tests/pipeline.rs) |
| 抢占、延后记账、SACK | `PriorityReorder.NoFalseLoss` | [tlc_priority_reorder](../../crates/unbezel-stream/src/receiver/tests/pipeline.rs) |
| 采集时钟和静止细化时间戳 | `ClockDomain.SameEpoch` | [tlc_clock_domain](../../crates/unbezel-stream-hw/src/clock_domain.rs) |
| 拥塞反馈、限速、Quinn 队列 | `CongestionLoop.LocalOnly` | [发送器](../../crates/unbezel-stream/src/sender/tests/commit.rs)或[传输层](../../crates/unbezel-stream-transport/src/fallback.rs)的 `tlc_congestion_loop` |
| Windows 边界位移、阻力计时 | `EdgeResistance.Direction` | [tlc_edge_resistance](../../crates/unbezel-runtime/src/usp_stream/pipeline.rs) |
| CPU 与 GPU 呈现、颜色转换 | `Presentation.Visible` | [tlc_presentation](../../crates/unbezel-runtime/src/usp_stream/pipeline.rs) |
| 移动端硬件呈现、GPU Surface 同步 Drain、漫游与首帧门禁 | `MobileLifecycle.NoGpuSubmitAfterDetach` | [tlc_mobile_lifecycle](../../crates/unbezel-runtime/tests/tlc_mobile_lifecycle.rs) |
| 移动端 UU 全屏鼠标手势、80ms 消歧、粘滞修饰键与中断清零 | `MobileGesture.ZeroStuckButtonsOnInterrupt` | [tlc_mobile_gesture](../../crates/unbezel-core/tests/mobile_gesture_contract.rs) |
| 受控端隐私黑屏归属独占、本机 Esc×3 逃逸与同空间接力不锁屏 | `PrivacyCurtain.SameSpaceHandoffNeverLocks` | [tlc_privacy_curtain](../../crates/unbezel-runtime/src/hub/tests/privacy_curtain.rs) |

### 移动端远控与个人空间扩展验证模型（Phase 5 / 9 扩展与 Phase 12）

下列 7 份扩展/新增模型已全量接入 `scripts/verify-usp.py` 与 `scripts/usp_coverage.py`，经 TLC 全状态空间穷举、负例校验与真实 Rust 逐边重放（7,960 条新增/扩展转换全覆盖）：

| 模型 | 覆盖边界 | 核心性质 | Rust 重放 |
| --- | --- | --- | --- |
| [ControlLease](ControlLease.tla)（`extended`，4,616 边） | `Personal` 模式抢占 `ControlBusy` 回收、租约受控 `InputText`、撤权同步清租约 | `Exclusive`、`FreshGrant`、`EvictionDelivered`、`NoPingPong`、`RevokeClearsLease` | [tlc_control_lease](../../crates/unbezel-runtime/src/hub/tests/focus_contract.rs) |
| [InputFocus](InputFocus.tla)（`extended`，366 边） | 移动端 `RemoteWindow` + `RelativeLock`（UU 风格 `PointerDelta`）、退后台与 `ControlBusy` 回收 | `LocalWins`、`UnlockClean`、`Ownership`、`NoStaleDelta` | [tlc_input_focus](../../crates/unbezel-core/tests/input_focus.rs) |
| [StreamPermission](StreamPermission.tla)（`extended`，576 边） / [SenderRevocation](SenderRevocation.tla)（`extended`，140 边） | 个人空间远程访问权限与 `allow_agent` 解耦、撤权同步清租约且隔离同空间他端 | `ContinuousGrant`、`PreserveValid`、`DecoupledAccess`、`LeaseRevokedWithPermission`、`LeaseClearedOnRevoke`、`OtherPeerIsolated`、`Recovery` | [tlc_permissions](../../crates/unbezel-runtime/src/hub/tests/revocation.rs) |
| [MobileLifecycle](MobileLifecycle.tla)（1,385 边） | 前后台切换、GPU Surface 同步 Drain 解绑、Wi-Fi↔5G `UBRC` 重绑 / `DirectWan` 路径升级与首帧门禁 | `NoGpuSubmitAfterDetach`、`NoBlindInputBeforeFirstFrame`、`NewSessionNeverStoppedByStaleEvent`、`UpgradePreservesParams` | [tlc_mobile_lifecycle](../../crates/unbezel-runtime/tests/tlc_mobile_lifecycle.rs) |
| [MobileGesture](MobileGesture.tla)（840 边） | 全屏默认鼠标模拟 / 直接触控双模式、80ms 消歧、拖拽配对、粘滞修饰键与外部中断清零 | `SingleActiveGesture`、`ZeroStuckButtonsOnInterrupt`、`DragAlwaysPaired`、`ViewOnlyBlocksMutation` | [tlc_mobile_gesture](../../crates/unbezel-core/tests/mobile_gesture_contract.rs) |
| [PrivacyCurtain](PrivacyCurtain.tla)（37 边） | 隐私黑屏归属独占、本机 `Esc×3` 撤幕不锁屏、同空间无缝接力不误锁屏与断连/崩溃 RAII 锁屏 | `ExclusiveCurtainHolder`、`LocalEscapeAlwaysWins`、`SameSpaceHandoffNeverLocks`、`NoOrphanCurtainOnDisconnect` | [tlc_privacy_curtain](../../crates/unbezel-runtime/src/hub/tests/privacy_curtain.rs) |

每个受影响的边界都要更新对应的实现重放。新增事件、状态、假设或性质时，同步修改模型和故障对照。现有抽象仍然成立时，可在下面另起一行，写明已有动作怎样覆盖新情况，以及实现重放增加了哪项断言。格式为 `- 模型名.性质名 说明`。脚本只认可本次差异新增的记录，评审人仍须核对说明和断言是否充分。

在仓库根目录运行 `python3 scripts/usp_coverage.py` 可快速检查相对于 HEAD 的改动，含暂存区和未跟踪的新文件。通过 `USP_COVERAGE_BASE` 指定完整提交哈希可检查已提交的变更。CI 对 PR 使用目标分支提交，对 main 推送使用推送前的提交。无 Git 元数据的本地源码包会明确报告跳过差异检查。

## 保留已有抽象的评审记录

- ClockDomain.SameEpoch 仍使用同一进程单调时钟。重放在跳过 1、2、17 和 60 个时隙后核对静止细化与上一次采集在 32 位回绕处的间隔。
- CongestionLoop.LocalOnly 本地积压只约束媒体产生量。重放在每条反馈轨迹末尾模拟两个拥塞窗口和一次恢复，检查编码预算边界、网络目标和节流速率。
- EncoderRecovery.CleanSkip 可信的空输出仍是模型中的跳帧事件。重放逐步检查只有成功提交的关键帧才增加视频关键帧计数，空输出、恢复请求和普通帧均不得增加计数。
- Presentation.Visible 呈现刷新继续沿用原始画面。重放核对来源、帧号和采集尺寸不变，并检查未完成的读回不会替换可见缓冲与尺寸。
- EdgeResistance.Direction 移除 PortalSlot 后，边缘推送方向判定、内缩清零与停留计时保持不变；2D 共享边分段仅按全局坐标计算预热区间与目标邻居。重放在保留全部轨迹逐向核对的基础上，增加同边双设备 2D 堆叠场景，核对推边方向与 `EdgeApproach` 子区间、内缩撤回清零及达标越界切入目标。
- Presentation.Visible 拆分 `usp_stream` 为模块化目录并接入 Windows D3D11 + DirectComposition 零拷贝呈现后，接收管线通过会话级 `ViewerPresentationHandle`/`ViewerPresentationReader` 无锁读取呈现目标，沿用原有原始画面与只读降级路径（Windows 端在启用 `PREFER_GPU_SURFACE` 时优先交付 `WinD3D11HybridCasComposer` / 共享句柄零拷贝 `WinDxgiSurface`，降级或不可用时安全回落 CPU RGBA）。重放在 `tlc_presentation` 中全程经由 `ViewerPresentationHandle::standalone` 与 `reader.resolve` 驱动每一条轨迹，并核对句柄释放后状态清零且未污染可见画面。
- CongestionLoop.LocalOnly 拆分 `MediaTransportDialer` 与 `SenderPipeline` 后，Peer QUIC 发送回退沿用 1.25x 微秒限速、64 KiB 内部缓冲上限与 32 KiB 紧急预留，WAN 发送配置保持限速与有界细化而不污染网络速率估算。新增运行时重放 `usp_stream::pipeline::tlc_congestion_loop` 对每条 `CongestionLoop` 轨迹核对运行时限速比例、缓冲上限和 WAN 发送器配置。
- MobileGesture.ZeroStuckButtonsOnInterrupt 在 `crates/unbezel-core/src/mobile_gesture.rs` 实现纯 Rust 确定的 UU 风格全屏鼠标手势状态机 `MobileGestureMachine`（默认 `Pointer` / `DirectTouch` 双模式、80ms 双指扩散率与质心位移消歧、1.0x–4.0x GPU 缩放、拖拽锁、粘滞修饰键与只读门禁）。`tlc_mobile_gesture` 通过 BFS 最短见证路径逐边重放 `MobileGesture.tla` 全部 840 条 TLC 转换，核对全部 5 类外部中断与进入 `view_only` 时的原子成对抬键/清零与单活手势约束。
- MobileLifecycle.NoGpuSubmitAfterDetach 新增 `crates/unbezel-runtime/tests/tlc_mobile_lifecycle.rs`，通过 BFS 逐边重放 `MobileLifecycle.tla` 全部 1,385 条 TLC 转换驱动真实 `HeadlessMobilePresenter`、`UspStreamRequest`、`DeskEngine` 与 `MobileGestureMachine`，核对 `detach_sync()` 同步栅栏阻断后台 GPU 提交、`FirstFrameGate` 首帧前阻断盲操、过期会话 `StreamStop` 不停新会话以及漫游/路径升级严格保持显示与控制参数。
- PrivacyCurtain.SameSpaceHandoffNeverLocks 新增 `crates/unbezel-runtime/src/hub/tests/privacy_curtain.rs`，通过 BFS 逐边重放 `PrivacyCurtain.tla` 全部 37 条 TLC 转换驱动真实 `DeskHubRuntime`，核对隐私黑屏持有者独占、`Esc×3` 本机物理逃逸优先且不锁屏、同个人空间成员接力抢占绝不误触 `lock_on_disconnect` 以及断连/崩溃 RAII 撤幕并按策略锁屏；同时 `hub.rs::handle_incoming_input_text` 修复无副作用精确活跃代次校验并通过 `ControlLease.tla` 扩展 4,616 边逐边重放。
- Presentation.Visible 移动端（iOS Metal / Android GLES3）通过 `ViewerPresentationHandle::register_mobile_gpu_presenter` 与 `ViewerPresentationReader::active_mobile_gpu_presenter` 挂载零拷贝 `MobileSurfacePresenter`，接收管线仅在 `attached` 门禁为真时直呈解码帧、脏矩形与硬件光标，解绑或注销后立即停止移动端提交并保持既有桌面原始画面与只读降级路径不变。重放在 `crates/unbezel-runtime/src/usp_stream/pipeline.rs::tlc_presentation` 中增加对 `ViewerPresentationHandle::register_mobile_gpu_presenter`、`ViewerPresentationReader::active_mobile_gpu_presenter` 与 `unregister_mobile_gpu_presenter` 的回归断言，核对挂载可见、解绑门禁阻断与注销清理均不污染既有可见画面。
- MobileLifecycle.NoGpuSubmitAfterDetach 在 `AndroidGlesPresenter` 增加 RAII `EglCurrentGuard` 跨线程自动解绑、`IosMetalPresenter`/`AndroidGlesPresenter`/`HeadlessMobilePresenter` 补充静态 0 B/f 桌面轻量零拷贝缓存重绘 `re_present_cached_frame`、`PlatformVsyncTracker::report_vblank_delta` 对齐 `monotonic_now_us()` 纪元并修复 iOS `CADisplayLink` 主队列异步销毁 UAF；所有缓存重绘与帧提交仍严格受 `attached` 与 `detach_sync()` 同步栅栏约束。重放在 `crates/unbezel-runtime/tests/tlc_mobile_lifecycle.rs::tlc_mobile_lifecycle` 末尾增加静态缩放/旋转/光标缓存重绘在 `detach_sync()` 后严格归零阻断的回归断言。
- HybridRoi.Canvas 视频区域改为覆盖全部变化，每条区域消息带上总数并发两遍。模型新增事件 9（两个区域只到了一个）与故障对照 `partial`：凑不齐时整帧显示视频，不得在未收到的区域留下旧像素。重放逐条核对，并补充丢消息后整屏显示、重发补齐后恢复局部显示的断言。
- EncoderRecovery.CleanSkip 未提交的空输出不改变观看端画布，仍可继续局部视频。重放逐步核对空输出与已发出的帧都不会终止局部视频，只有编码失败和关键帧请求会；整屏视频终止局部视频由 `video_regions` 的单元测试核对。
- CongestionLoop.LocalOnly 本地预算改为用同一批包的离开与确认时刻判断，只在送达明显变慢、自身流量排队或被限速丢包时收紧。重放仍检查持续积压时编码预算的边界，以及网络目标和节流速率不受影响。
- CongestionLoop.LocalOnly 直连局域网也改用同一批包的离开与确认时刻判断。观看端自身的处理延迟对应模型中的本地积压，不得降低码率；包在路径上排队对应公网拥塞，必须降低。重放把每条轨迹再送入一个不限速的直连发送器，逐步核对这两点，并检查观看端持续繁忙时仅靠少量流量也能恢复。
- ClockDomain.SameEpoch 送达计时使用包离开的时刻，与采集时间戳同属进程单调时钟。重放增加离开时刻不早于采集时刻的断言。
- Presentation.Visible 画面稳定后，被视频覆盖的区域先恢复无损，其余图块最后复核。重放增加局部视频在原尺寸与缩放两种读回下只替换自身区域的断言。
- HybridRoi.Canvas 视频帧的元数据多带一个恢复标记，只用于结束恢复计时，不参与区域与底图的合成。重放的每张视频帧都带上该标记，画布与遮罩的核对结果不变。
- VideoRecovery.Escalate 新增模型。多块的恢复帧解码失败时，接收端以前把它当普通帧处理，反复要同样的恢复帧，画面定住到下一张关键帧才恢复。现在恢复帧失败就作废已确认参考并要关键帧，持续 1 秒仍未恢复也改要关键帧。
