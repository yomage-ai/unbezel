# USP 变更和验证依据

[变更检查](../../scripts/usp_coverage.py) 同时读补丁的旧行和新行，按文件、Rust 函数或类型和字段识别下列边界。检查的范围是登记的实现位置。新模块、宏展开、原生驱动和运行环境仍需要评审。新增协议结构或字段找不到映射时，先登记它对应的性质。

| 变更 | 评审记录使用的性质 | 要更新的 Rust 重放 |
| --- | --- | --- |
| 视频区域、延迟合成 | `HybridRoi.Canvas` | [tlc_hybrid_roi 或 roi](../../crates/unbezel-stream/src/receiver/tests/pipeline.rs) |
| 编码器空输出、强制关键帧 | `EncoderRecovery.CleanSkip` | [tlc_encoder_recovery](../../crates/unbezel-stream/src/sender/tests/commit.rs) |
| 抢占、延后记账、SACK | `PriorityReorder.NoFalseLoss` | [tlc_priority_reorder](../../crates/unbezel-stream/src/receiver/tests/pipeline.rs) |
| 采集时钟和静止细化时间戳 | `ClockDomain.SameEpoch` | [tlc_clock_domain](../../crates/unbezel-stream-hw/src/clock_domain.rs) |
| 拥塞反馈、限速、Quinn 队列 | `CongestionLoop.LocalOnly` | [发送器](../../crates/unbezel-stream/src/sender/tests/commit.rs)或[传输层](../../crates/unbezel-stream-transport/src/fallback.rs)的 `tlc_congestion_loop` |
| Windows 边界位移、阻力计时 | `EdgeResistance.Direction` | [tlc_edge_resistance](../../crates/unbezel-runtime/src/usp_stream/pipeline.rs) |
| CPU 与 GPU 呈现、颜色转换 | `Presentation.Visible` | [tlc_presentation](../../crates/unbezel-runtime/src/usp_stream/pipeline.rs) |

### 移动端远控与个人空间扩展验证模型（Phase 5 / 9 扩展与 Phase 12）

下列模型已接入 `scripts/verify-usp.py` 经 TLC 全状态空间穷举与负例校验（基础重放表保持向后兼容，扩展表与 Phase 12 转换表随 Wave 2 移动端与运行时代码合入接入对应 Rust 重放及 `scripts/usp_coverage.py` 规则）：

| 模型 | 覆盖边界 | 核心性质 |
| --- | --- | --- |
| [ControlLease](ControlLease.tla)（`extended`） | `Personal` 模式抢占 `ControlBusy` 回收、租约受控 `InputText`、撤权同步清租约 | `Exclusive`、`FreshGrant`、`EvictionDelivered`、`NoPingPong`、`RevokeClearsLease` |
| [InputFocus](InputFocus.tla)（`extended`） | 移动端 `RemoteWindow` + `RelativeLock`（UU 风格 `PointerDelta`）、退后台与 `ControlBusy` 回收 | `LocalWins`、`UnlockClean`、`Ownership`、`NoStaleDelta` |
| [StreamPermission](StreamPermission.tla) / [SenderRevocation](SenderRevocation.tla)（`extended`） | 个人空间远程访问权限与 `allow_agent` 解耦、撤权同步清租约且隔离同空间他端 | `ContinuousGrant`、`PreserveValid`、`DecoupledAccess`、`LeaseRevokedWithPermission`、`LeaseClearedOnRevoke`、`OtherPeerIsolated`、`Recovery` |
| [MobileLifecycle](MobileLifecycle.tla) | 前后台切换、GPU Surface 同步 Drain 解绑、Wi-Fi↔5G `UBRC` 重绑 / `DirectWan` 路径升级与首帧门禁 | `NoGpuSubmitAfterDetach`、`NoBlindInputBeforeFirstFrame`、`NewSessionNeverStoppedByStaleEvent`、`UpgradePreservesParams` |
| [MobileGesture](MobileGesture.tla) | 全屏默认鼠标模拟 / 直接触控双模式、80ms 消歧、拖拽配对、粘滞修饰键与外部中断清零 | `SingleActiveGesture`、`ZeroStuckButtonsOnInterrupt`、`DragAlwaysPaired`、`ViewOnlyBlocksMutation` |
| [PrivacyCurtain](PrivacyCurtain.tla) | 隐私黑屏归属独占、本机 `Esc×3` 撤幕不锁屏、同空间无缝接力不误锁屏与断连/崩溃 RAII 锁屏 | `ExclusiveCurtainHolder`、`LocalEscapeAlwaysWins`、`SameSpaceHandoffNeverLocks`、`NoOrphanCurtainOnDisconnect` |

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
