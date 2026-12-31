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

每个受影响的边界都要更新对应的实现重放。新增事件、状态、假设或性质时，同步修改模型和故障对照。现有抽象仍然成立时，可在下面另起一行，写明已有动作怎样覆盖新情况，以及实现重放增加了哪项断言。格式为 `- 模型名.性质名 说明`。脚本只认可本次差异新增的记录，评审人仍须核对说明和断言是否充分。

在仓库根目录运行 `python3 scripts/usp_coverage.py` 可快速检查相对于 HEAD 的改动，含暂存区和未跟踪的新文件。通过 `USP_COVERAGE_BASE` 指定完整提交哈希可检查已提交的变更。CI 对 PR 使用目标分支提交，对 main 推送使用推送前的提交。无 Git 元数据的本地源码包会明确报告跳过差异检查。

## 保留已有抽象的评审记录

- ClockDomain.SameEpoch 仍使用同一进程单调时钟。重放在跳过 1、2、17 和 60 个时隙后核对静止细化与上一次采集在 32 位回绕处的间隔。
- CongestionLoop.LocalOnly 本地积压只约束媒体产生量。重放在每条反馈轨迹末尾模拟两个拥塞窗口和一次恢复，检查编码预算边界、网络目标和节流速率。
- EncoderRecovery.CleanSkip 可信的空输出仍是模型中的跳帧事件。重放逐步检查只有成功提交的关键帧才增加视频关键帧计数，空输出、恢复请求和普通帧均不得增加计数。
- Presentation.Visible 呈现刷新继续沿用原始画面。重放核对来源、帧号和采集尺寸不变，并检查未完成的读回不会替换可见缓冲与尺寸。
