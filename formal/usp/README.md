# USP 远程串流形式化验证

在仓库根目录运行

```sh
python3 scripts/verify-usp.py
```

需要 Python 3、Java 和仓库使用的 Rust 工具链。首次运行会从 TLA+ 官方 GitHub Release 下载 v1.7.4 的 `tla2tools.jar`，校验 SHA-256 后缓存到 `target/usp-verification/`。离线时可将同版本 JAR 放在该目录，并提前准备好 Cargo 依赖。脚本在临时目录运行 TLC，不启动应用，也不需要连接其他设备。

同一命令运行十二个阶段，包括[画面提交与恢复](#第一阶段画面提交与恢复)、[分包、重组、丢包反馈与 FEC 矩阵](#第二阶段传输与纠删码)、[长时参考帧恢复](#第三阶段长时参考帧恢复)、[会话生命周期与传输切换](#第四阶段会话生命周期与传输切换)、[控制权与键鼠焦点](#第五阶段控制权与键鼠焦点)、[动态分辨率、DPI 与异步解码](#第六阶段动态分辨率dpi-与异步解码)、[混合编码与发送端提交](#第七阶段混合编码与发送端提交)、[图块历史缓存与渐进细化](#第八阶段图块历史缓存与渐进细化)、[串流权限与撤权](#第九阶段串流权限与撤权)、[QUIC 数据报限速、缓冲背压与细化字节预算](#第十阶段quic-数据报限速缓冲背压与细化字节预算)、[串流与交互边界](#第十一阶段串流与交互边界)和[移动端远控生命周期、手势状态机与隐私黑屏](#第十二阶段移动端远控生命周期手势状态机与隐私黑屏)。回归测试随工作区测试运行。依赖 TLC 导出表的测试由脚本单独执行；传入 `--models-only` 可仅执行全部 TLA+ 模型与负对照检查。[本地和发布门禁](#本地和发布门禁)都会调用此脚本。

## 第一阶段画面提交与恢复

1. 脚本分别启用四条有问题的旧规则。每次 TLC 必须找到指定类型的反例。模型语法错误、工具失败、未发现预期反例都会使脚本失败。
2. 用 [Desktop.cfg](Desktop.cfg) 中的 `fixed` 规则遍历 [Desktop.tla](Desktop.tla) 的可达状态，检查三个不变量和一个活性性质。
3. TLC 从可达状态导出输入、接收判断及处理后的状态。脚本去重后运行 [DesktopCommit](../../crates/unbezel-stream/src/desktop.rs) 的 `tlc_transitions` 测试，逐行检查五种判断和后继状态。该测试需要导出表，普通 `cargo test` 会跳过。脚本核对实际检查行数，匹配到零个测试也会失败。
4. 运行串流库单元测试和[真实收发链路回归测试](../../crates/unbezel-stream/tests/desktop_commit.rs)。后者在内存中转发或丢弃 QUIC 数据报，使用项目的编码器、分包器、重组器、合成器和反馈处理逻辑。

旧规则是独立的负对照，每次仅打开一种缺陷。修复前已经在 Rust 收发链路上复现下列四种行为。日志保存在 `target/usp-verification/`，文件名对应模式，完整的修复后检查见 `fixed.log`，转换表见 `transitions.txt`。

| 模式 | 可复现的事件 | 预期违反的性质 | Rust 回归测试 |
| --- | --- | --- | --- |
| `orphan` | 首块缺少一个符号，尾块先完成，被当作首张画面发布 | `Complete` | `orphan_tail_waits_for_the_missing_first_symbol_then_commits_once` |
| `rewind` | 新关键帧已经显示，迟到的旧关键帧又覆盖了它 | `Monotonic` | `older_keyframe_cannot_rewind_a_newer_commit` |
| `partial` | 多块画面只收到首块，读者已经能看到部分新像素 | `Complete` | `unfinished_frame_keeps_the_previous_canvas` |
| `tail` | 尾块缺失，桌面静止，接收端一直等不到下一包 | `Recovery` | `missing_final_symbol_recovers_without_more_traffic` |

### 桌面模型的边界

模型用两个像素、十个块描述一条发送轨迹，包含分块关键帧、滚动复制与补丁、一次 24 位编号回绕、已解码的视频 IDR、分辨率切换和恢复帧。接收端可以按任意顺序反复看到符合当前分辨率阶段的块，块也可以永不到达。额外的 `Broken` 动作注入编号连续但采集标记不同的续块。独立的 `Image` 表给出每个合法帧尾对应的完整画面。

- `Complete` 要求可见像素始终等于最近一次完整提交的画面。未提交的写入只影响工作画布。
- `Monotonic` 用发送轨迹中的位置比较新旧，独立检查接收端的 24 位序号判断。
- `Geometry` 要求分辨率切换后，只有新阶段的画面能作为增量基准。模型中的可见画面表示最后一次发布的内容，窗口在切换期间的显示方式不在检查范围内。
- `Recovery` 要求检测到缺口或未完成画面后，最终重新获得完整基准并结束等待。前提是接收端持续轮询、超时与重试得到调度，反复请求后最终能收到可解码的新关键帧。允许请求丢失。完全断网，或整张更新全部丢失且没有任何后续信号时，无法保证恢复。

模型假定同一会话中可比较的块号相距小于半个序号空间，发送端正确标记关键帧和帧尾，分辨率切换按有效块号生效。检查从 FEC 重组后的块开始，重排队列用可重复提交的候选块表示，丢块与解码失败可触发放弃当前画面。计时器抽象为事件，不验证具体毫秒上限。

状态表覆盖接收判断、成功解码后的状态推进和断链失效。FEC 算法、队列容量、像素编解码细节、系统调度、硬件解码和发送端拥塞退避没有在此模型中展开。针对这些边界，Rust 测试额外检查了首块不全、整段尾块丢失、首次恢复请求丢失、解码失败回滚、迟到的视频回调和 WAN 退避时的参考画面。有限状态检查的结论仅适用于上述模型和假设。

## 第二阶段传输与纠删码

[分包模型](Fec.tla)、[反馈模型](Feedback.tla)和[重组环模型](Ring.tla)各自检查一组性质。每个负对照只启用一条旧规则。脚本要求 TLC 报告对应的不变量被违反，随后检查修复后的状态空间并将用例导入 [Rust 收发测试](../../crates/unbezel-stream/tests/fec_contract.rs)。第二阶段日志和转换表位于 `target/usp-verification/phase2/`，例如 `Fec-prefix.log`、`Fec-fixed.log` 和 `Fec.txt`。

| 旧规则 | 反例 | 修复后的要求 |
| --- | --- | --- |
| `prefix` | 两个输入切片只有一个字节有效，收到的 `CD` 变为 `01 00 CD` | 按实际发送的 K、M 确定是否带长度前缀 |
| `hole` | 第一个切片为空，独立视频块从切片 1 开始，被识别为续块 | 单块的非空切片从 0 连续编号 |
| `count` | K=2、M=1，只收到校验符号，错误信息却报告收到 0 个 | 不足 K 时报告全部已到达的不同符号数 |
| `truncate` | 重排窗口为 0，从 65534 前进 258，实际丢失 257 个包，只统计 256 个 | 滑动窗口限制近期统计的长度，累计值记录全部已确定的丢包 |
| `disabled` | 校验上限为 0，首次丢包时用下界 1、上界 0 限制推荐值，导致 panic | 禁用校验时始终推荐 0 个校验符号 |
| `reuse` | 两个槽位从位置 0 前进到 3，旧槽 0 中的字节仍可读 | 越出接收窗口即失效，同时汇报被淘汰的未完成块 |
| `reversal` | 位置依次为 0、1、2²³。最后一步相对最新块只前进 2²³−1，却被旧槽判为过期 | 只相对最新位置作回绕比较，过期槽不能否决新块 |

### 模型与代码的对应关系

- `Fec` 使用两个输入切片，每个长度取 0、1、62、63、64 或 65 字节，排除全空组合。单个包的载荷上限为 64 字节，M 取 0 到 2。模型探索丢包、重复与任意到达顺序，要求收到 K 个不同符号时恰好完成一次。导出的 2,008 个状态按符号集合去重。Rust 用真实分包器和内存 QUIC 数据报，按逆序投递并重复每个到达包，核对完成时机、重建字节和接收计数。
- `Feedback` 以 65534 为首包，使用 4 种重排窗口、3 种校验上限和窗口、位图、长突发的边界步长。138 组输入核对累计收发数、突发长度、SACK 位图与校验推荐范围。另有 Rust 用例将长突发的批量更新与逐包更新比较，浮点估计使用容差。
- `Ring` 采用两个槽位、每块一个符号，让候选块在 11 个逻辑位置间到达。每次与当前最新位置相距小于半个序号空间，允许跨越 24 位回绕。使用未回绕的逻辑位置作为参照，导出 127 个状态转换，Rust 逐条检查接收判断、最新位置和两个槽的归属。多块同时淘汰另有回归用例。

### 为什么足够的符号能唯一恢复原文

以下推导只覆盖已知擦除位置、未损坏的符号和相同的补零长度。每列对应一个源符号，K 最大为 128，M 最大为 64。若缺少 r 个源符号且已收到至少 K 个不同符号，必能选出 r 行校验。减去已知源符号的贡献后，只需解一个 r 阶方阵。

在 GF(256) 上加减都用异或。校验矩阵元素为 `(128 + y) / (x + y)`，此处加号表示域加法，x 的取值为 128 到 191，y 为 0 到 127。分母和列缩放因子均非零。[矩阵验证代码](../../crates/unbezel-stream-core/tests/fec_certificate.rs) 以单位向量作为输入，将编码器输出、实际系数表和该公式逐项核对，共 8,192 项。

去掉非零行列缩放后，任意方形子矩阵的元素均为 `1 / (x + y)`。将所有坐标同时异或主元行的坐标，主元行坐标变为 0，主元列坐标记作 t。剩余的行坐标 u、列坐标 v 与 t 互异且非零。消去第一个主元后，剩余元素满足

```text
1/(u+v) + t/((u+t)·v) = [u/(u+t)] · [1/(u+v)] · [(v+t)/v]
```

左右两个因子各自只依赖行或列，且都非零。剩余矩阵仍是非零行列缩放的同类矩阵。一阶矩阵的元素非零，按阶数归纳，所有选出的方阵均可逆。该推导覆盖协议支持的全部 K 和 M。

机器检查穷举域运算的 256³ 个三元组，以及消元恒等式中 16,386,810 个有序三元组。阶数归纳由上面的数学推导给出。对实际 Rust 解码器，额外穷举 K=1…8、M=0…4 的全部 15,810 种接收掩码，核对分离缓冲区和连续缓冲区两种接口、缺失标志及步长填充字节。更大参数还由现有的边界测试和属性测试覆盖。

这些检查各自有独立边界。矩阵可逆性保证方程存在唯一解。分包、重组和反馈模型使用上述有限状态空间，Rust 重放覆盖导出的输入，未穷举任意网络轨迹、所有缓冲区长度或平台实现。硬件编解码、实时调度和真实网络质量仍需单独验证。

## 第三阶段长时参考帧恢复

[Ltr.tla](Ltr.tla) 描述发送端选择长时参考帧（LTR）的过程。[Rust 回归测试](../../crates/unbezel-stream/tests/ltr_contract.rs) 通过公开接口还原 TLC 的事件序列。四个负对照各自启用一条旧规则，必须出现预期的反例。

| 模式 | 反例 | 必须满足的性质 |
| --- | --- | --- |
| `implicit` | 首帧被正常解码，但接收端没有确认保留，发送端却将其选入已确认集合 | `Explicit` 只接受明确的 LTR 保留确认 |
| `cut` | 首帧后遇到场景切换，旧槽仍在，迟到的确认可以重新启用旧参考 | `Current` 只保留本次 IDR 开始后的候选和已确认帧 |
| `fallback` | 连续两个候选帧，第二个丢失，恢复退回 IDR 时第一个候选仍在 | `Current` |
| `external` | 编码器自行输出 IDR，发送端仍按普通 P 帧管理旧槽 | `Current` |

模型还检查 `Protected` 和 `Capacity`。恢复帧引用的源必须已确认、未超龄、早于当前帧，且不能在同一步被覆盖。候选和已确认集合互斥，合计不能超过槽位容量。接收端另外通过实际反馈包回归测试检查解码器清空缓存后不再发送旧的 `LTR_ACK_VALID`。

模型使用两个槽位、最多四个逻辑帧、每条路径最多七次操作。它在每帧尝试刷新，允许立即回收尚未确认的候选，参考帧年龄上限取无限制或两帧。帧号依次为 `0xFFFFFF`、`0`、`1`、`2`，可覆盖 24 位回绕。操作包括发送、切换场景、丢失最新未确认帧、解码器重置、普通解码反馈、显式保留反馈和编码器自行输出 IDR。

TLC 用 `VIEW` 合并具有相同状态和深度的历史。每条转移导出一个可重放的路径。当前模型有 482 个不同状态，导出的 3,220 条转移必须逐条通过 Rust 检查。重放核对候选集合、确认集合、是否等待恢复、下一步编码指令和实际引用的帧号。表中路径以十进制保存，转成十六进制后从左到右读取，每一位表示一次操作。例如 `21` 转为 `0x15`，表示发送首帧后只收到解码确认。

模型假定同一会话的反馈不会跨越整轮序号复用，编码器和解码器遵守各自报告的保留语义。这里验证控制器的引用决策，硬件内部参考缓冲区的实际内容仍需设备测试。

## 第四阶段会话生命周期与传输切换

[观看端和收包队列](../../crates/unbezel-runtime/src/usp_stream.rs)与[控制消息处理](../../crates/unbezel-runtime/src/hub.rs)共同决定哪个会话能使用传输资源。修复前，下面六条负对照都产生了预期的 TLC 反例，且对应的 [Rust 回归用例](../../crates/unbezel-runtime/src/usp_stream/contracts.rs) 均失败。修复后，同一组用例必须通过。负对照仍然需要复现指定的性质违反。

| 模型与旧规则 | 反例 | 修复后的要求 |
| --- | --- | --- |
| MediaInbox · `try` | A 被 B 替换，B 首包入队，A 非阻塞读取拿走该包 | `OnlyCurrent` 在持锁状态下先核对当前代，再出队 |
| MediaInbox · `timed` | 同一交错发生在带超时的读取中 | 每次唤醒都重新核对归属，过期读取返回 `Closed`，队列不变 |
| Session · `duplicate` | 同一会话收到两次 Accept，第二次被当成过期消息，Hub 会向正在运行的对端发送 Stop | `NoSelfStop` 同设备、同编号的重复确认保持现状 |
| RelayOffer · `superseded` | 两个中继准备任务先后启动，旧任务晚到时仍可安装发送器 | `LatestOnly` 只有当前连接上最新且未取消的准备任务能生效一次 |
| RelayOffer · `forgotten` | Stop 取消准备任务，随后 16 个其他 Stop 使旧集合清空，迟到的完成回调重新生效 | 每个对端只记录当前准备任务，取消后无需保留历史 Stop |
| RelayOffer · `unannounced` | UBR3 建立失败，QUIC 回退提示入队失败，发送端仍可继续确认 | `AgreedTransport` 需要提示时，入队失败必须中止协商 |

### 覆盖范围与实现核对

- [MediaInbox](MediaInbox.tla) 探索两个本地读取代、最多两个排队包、替换、迟到的释放、两种读取和永久关闭。12 个状态导出 74 条转换。Rust 核对返回值、剩余包数和队列归属。另测真实 2048 包容量下的淘汰和并发唤醒。计时等待抽象为每次持锁后的决策。
- [Session](Session.tla) 探索同一对端先后两次观看请求。允许替换、确认、拒绝、本地和远端停止、切换备用传输、发送失败、超时、断线与异步回收。15 个状态导出 154 条转换。Rust 从初态沿转换表广度优先构建最短前缀，每条转换都在新的管理器上重放。使用两个内存传输对象表示主备路径，实际执行协商、一次性回复、接收线程启动和停止。检查每个请求的答复、活动会话、所选传输、需要通知对端的 Stop 和线程停止信号。回收时有界等待工作线程数回落。
- [RelayOffer](RelayOffer.tla) 允许两个异步准备任务按任意顺序返回，区分 UBR3 成功、QUIC 回退成功和回退通知失败。21 个状态导出 137 条转换。每条路径的操作以十六进制位编码。Rust 重放任务的启动、取消、完成与回退通知，另测重复使用相同会话编号时的本地任务代号。
- `ExactlyOnce` 按请求分别检查回复次数。`Settles` 要求每个待处理请求最终得到结果，已停止的工作线程最终完成回收。前提是超时扫描得到调度，且停止后的线程能退出并得到回收。终止可以是失败或取消。该性质不承诺任意网络状况下都能建立串流。

队列归属指本地读取者是否仍拥有队列。模型没有给网络包增加会话标识，也不判定切换后才到达的旧网络包来自哪一代。中继模型假定控制消息按序可靠传送，连接断开后旧连接回调由连接代号过滤，准备任务各自最多回调一次。真实中继服务、操作系统线程调度、硬件采集和任意数量并发请求不在穷举范围内。工作区的 [USP 端到端测试](../../crates/unbezel-runtime/tests/usp_stream_e2e.rs) 另外覆盖本机回环协商、撤权、断连与清理。

日志和转换表位于 `target/usp-verification/phase4/`。例如 `MediaInbox-try.log` 保存旧读取顺序的反例，`MediaInbox-fixed.log` 和 `MediaInbox.txt` 保存修复后检查结果和重放输入。

## 第五阶段控制权与键鼠焦点

控制端决定把键鼠发给谁，被控端决定谁能注入输入。同一设备从实体跨屏切到滑入画面时，控制端会先发抬键和 `ReleaseAllInputs`，再发新位置。被控端必须让原持有者在整个过程中保有控制权。只有离开焦点、撤权、被替换或超时等结束事件才能关闭相应的控制代。

### 反例

| 模型与旧规则 | 可触发的事件 | 修复后检查的性质 |
| --- | --- | --- |
| ControlLease · `key`、`button` | 收到离开消息后，普通按键或鼠标按下又获得控制权 | `FreshGrant` 仅允许更新的入口获权，`OnlyHolder` 仅允许持有者注入 |
| ControlLease · `echo`、`motion` | A 进入，B 接管，A 的重复入口或迟到位移抢回控制 | 替换或本机撤权后，旧入口和普通输入均不能重新获权 |
| ControlLease · `busy` | 共享设备已有 A，B 的入口被拒绝，但 B 的输入代仍为活动状态 | `Exclusive` 要求被拒绝的入口失效，A 退出后 B 需要重新进入 |
| ControlLease · `handoff` | A 控制期间清空按键，租约被一同释放 | `Handoff` 要求保留持有者，清键期间也不能被其他设备插入 |
| ControlLease · `timeout` | 按键期间控制端失联，持有者被清除，名称却仍保留 | `Metadata` 要求持有者与租约信息一致 |
| ControlLease · `bad_text` | 离焦、被抢占或撤权后，迟到的旧代次 `InputText` 跳过代次校验重新获权 | `FreshGrant` 要求 `InputText` 与键鼠共享同一代次与活跃租约门禁 |
| ControlLease · `no_evict` | `Personal` 模式新控制者抢占时未向被抢占者送达 `ControlBusy`，旧端仍保持本地捕获 | `EvictionDelivered` 要求抢占时同步通知旧端释放本地捕获态 |
| ControlLease · `ping_pong` | 被抢占端未释放捕获，凭旧代次/回声入口反向抢回控制形成乒乓 | `NoPingPong` 禁止被抢占端未经新代次意图抢回控制权 |
| ControlLease · `revoke_leak` | 撤销远程访问权限后仅停流未清控制租约，留出盲操窗口 | `RevokeClearsLease` 要求撤权同一拍同步释放租约、按键与本地捕获 |
| InputFocus · `local` | 独立窗口捕获键盘时显式切回本机，窗口继续持有键鼠 | `LocalWins` 要求清除窗口目标、键鼠捕获和按下状态 |
| InputFocus · `unlock` | 相对鼠标锁定时按下左键，再关闭键盘捕获，鼠标仍按住 | `UnlockClean` 要求同时释放相对拖动，普通窗口仍允许仅用鼠标拖动 |
| InputFocus · `failed` | 滑入画面或独立窗口失去实体跨屏能力，尝试放回原屏后仍持有焦点 | `LocalWins` 要求交接失败时退回本机 |
| InputFocus · `bg_stuck` | 移动端在相对锁拖动/按键期间退到后台，焦点回本机但按键/鼠标键未释放 | `UnlockClean` 要求 `AppDidEnterBackground` 必清全部按键、鼠标键与相对锁定 |
| InputFocus · `evict_stuck` | 收到 `ControlBusy` 抢占回收后仅清引擎焦点，未清移动端 `FastInputController` 路由状态 | `LocalWins` 要求抢占回收同步清空控制端本地状态并回退本机 |
| InputFocus · `stale_delta` | 退出相对锁定或退后台后仍发出 UU 风格相对位移 `PointerDelta` | `NoStaleDelta` 要求仅实体跨屏或相对锁定激活期间才允许发出 `PointerDelta` |

### 覆盖范围与实现核对

- [ControlLease](ControlLease.tla) 穷举个人与共享两种模式、两个控制端、每端两代入口、可靠消息与快速定位先后到达、重复、离开、显式撤权、心跳静默和共享空闲超时。基础 `fixed` 模式共 114 个状态，导出 2,706 条转换供[Hub 重放](../../crates/unbezel-runtime/src/hub/tests/focus_contract.rs)逐条验证。扩展 `extended` 模式进一步纳入 `Personal` 抢占回收（`ControlBusy`）、租约受控 `InputText`（双代次）与权限撤销/重授权，共 164 个状态、导出 4,616 条转换（`phase5/ControlLease-extended.txt`），验证 `EvictionDelivered`、`NoPingPong` 与 `RevokeClearsLease`。
- [InputFocus](InputFocus.tla) 覆盖本机、实体跨屏、独立窗口（含移动端 `RemoteWindow`）和滑入画面，分别跟踪键盘捕获、相对鼠标锁定（UU 风格 `PointerDelta` 模拟）、一个按键和一个按钮。基础 `fixed` 模式共 25 个状态，导出 310 条转换供[引擎重放](../../crates/unbezel-core/tests/input_focus.rs)逐条检查。扩展 `extended` 模式纳入 `AppDidEnterBackground`、`ControlBusy` 抢占回收与相对位移发射校验，共 25 个状态、导出 366 条转换（`phase5/InputFocus-extended.txt`），验证 `LocalWins`、`UnlockClean`、`Ownership` 与 `NoStaleDelta`。
- TLC 用 `VIEW` 合并等价状态，保留到每个状态的一条最短前缀，导出其所有后继，包含状态未变的操作。日志和重放表在 `target/usp-verification/phase5/`。路径字段按操作顺序编码，ControlLease 用 32 进制，InputFocus 用 18 进制，操作编号见各模型。例如 `InputFocus-unlock.log` 中的路径 `1497` 解码为 `4, 11, 3`，依次为锁定、鼠标按下和关闭键盘捕获。

模型只对已观察到入口或离开序号的连接检查普通输入。没有发送过序号的旧版未签名连接仍可按原有方式开始控制，另有 Rust 回归测试。普通键鼠事件不携带代号，同一对端重新进入后，接收端无法仅凭事件内容识别上一代延迟到达的普通输入。模型假定序号距离小于半个序号空间，超时抽象为已触发的检查。模型没有穷举任意数量的设备和组合键，也不验证操作系统输入钩子、驱动释放是否成功或真实网络时延。

## 第六阶段动态分辨率、DPI 与异步解码

同一个画面发送前可以连续修改显示配置。接收端先比较 24 位生效帧号，帧号相同时再比较 16 位包序号。两个序号都按回绕规则比较。宽、高和缩放作为一次配置更新处理。仅改变 DPI 也会通知查看器重新计算逻辑尺寸。本阶段有 10 个负对照，修复后的 3 个模型共 69 个不同状态，导出 191 条转换。

### 反例与修复

| 模型与负对照 | 触发路径 | 修复后检查的性质 |
| --- | --- | --- |
| Resolution · `size` | 同一生效帧先到 128×96，后到旧的 64×64 | `Current` 要求保留最新尺寸与缩放 |
| Resolution · `dpi` | 帧号、尺寸相同，包号 0 的 200% 先到，包号 65535 的 150% 后到 | 缩放保持 200% |
| Resolution · `scale` | 只改 DPI 时，尺寸变更计数为零，查看器继续用初始逻辑尺寸 | `Visible` 要求纯缩放也可见，重复包不重复计数 |
| Resolution · `idle` | 接收端已收到 125% 的缩放，最后一帧之后不再有新画面，查看器仍按 100% 映射坐标 | `Idle` 要求沿用同一帧的像素更新逻辑尺寸。只要像素尺寸变过，旧缓存就失效 |
| ResolutionRetry · `once` | 配置报文丢失后桌面静止，网络恢复也没有新报文 | `Recovery` 要求最终收到最新配置并停止重发 |
| ResolutionRetry · `latest` | 确认包总在下一次重发后返回，第一版修复只认最后一次发送，导致重发无法停止 | 同一配置允许确认跨过一次重试。更换配置时清掉旧记录 |
| DecodeEpoch · `resize`、`error`、`warm` | 分辨率切换、解码器错误清空或跨会话复用后，新旧提交的帧号和采集时间戳相同，旧回调抢走新提交的元数据 | `Current` 与 `Pending` 要求仅匹配当前提交的输出可发布，迟到回调不得消耗新提交 |
| DecodeEpoch · `delta` | 已确认 64×64 关键帧后，解码器返回 192×128 的增量帧。旧逻辑先改尺寸、推进帧号并确认长期参考帧，随后才判失步 | `Geometry` 要求先校验尺寸，冲突时冻结画面、停止确认参考帧并请求关键帧 |

### 覆盖范围与实现核对

- [Resolution](Resolution.tla) 以四个配置覆盖同帧更新、跨帧更新、重复与乱序。11 个状态、44 条转换。[接收端重放](../../crates/unbezel-stream/src/receiver/tests/display.rs) 将真实控制包送入解析路径，帧号跨过 `0xFFFFFF → 0`，包号跨过 `65535 → 0`，同时检查合成器尺寸、缩放、变更次数与旧帧可否复用。
- [ResolutionRetry](ResolutionRetry.tla) 穷举最多两次配置更新及报文丢失、确认丢失、确认迟到、定时重试与网络恢复。30 个状态、87 条转换。[发送端重放](../../crates/unbezel-stream/src/sender/tests/display.rs) 用两条内存 QUIC 链路独立控制两个方向，触发实际的反馈轮询和 SACK 处理。超时通过设置到期时间模拟。首次重试间隔 250 毫秒，之后倍增至最多 2 秒。只记录当前配置最近两次成功发送的包号。
- [DecodeEpoch](DecodeEpoch.tla) 允许同一线上帧号在两次提交中复用，回调任意排序、重复或迟到。28 个状态、60 条转换。重放用模拟解码器保留清空前的提交编号，在接收端检查输出像素、待处理元数据、画布尺寸、下一帧号与 LTR 确认。每个画面的所有切片共用本地 64 位编号，公开输出恢复原始线上帧号。
- [桌面运行时回环测试](../../crates/unbezel-runtime/src/usp_stream.rs) 从 640×360 开始，将缩放改为 200%，确认逻辑尺寸变为 320×180，再切到 800×450，确认逻辑尺寸变为 400×225。另一个测试通过内存 QUIC 只发一帧 64×64 的画面，之后只发送 125% 的缩放通知，检查查看器收到 51×51 的逻辑尺寸、相同帧号和相同像素缓冲。

TLC 为每个等价状态保留一条最短前缀，导出每条后继转换。日志与重放表位于 `target/usp-verification/phase6/`。Resolution 路径按五进制编码，另两个模型按八进制编码。例如 `Resolution-dpi.log` 中的路径 `17` 解码为 `3, 2`。前两组模型分别检查排序与重试，未穷举两者和全部媒体事件的笛卡尔积。

### 假设与边界

- 同一会话的帧号、同帧控制包序号之间的距离各小于对应序号空间的一半。确认包不能延迟到同一包号跨整轮复用。接收端按画面进度保留最近 4096 帧范围内的配置记录，空闲时间不会清除顺序信息。
- 恢复性质假设配置最终稳定，发送端持续轮询，收发双方最终得到调度，且网络最终允许控制包及其确认送达，确认最多跨一次重试。SACK 只确认报文送达。画面恢复还依赖有效关键帧及成功解码。
- 解码器须原样返回对应提交的编号，未完成回调存活期间编号不重复。测试覆盖接收端对回调的处理，无法证明硬件驱动内部的输出归属或真实显示器的模式切换。

## 第七阶段混合编码与发送端提交

发送端要区分三件事。编码器产出了什么，哪些包已经交给传输层，查看器能否显示整帧。提交成功以传输层接受最后一个包为准。网络仍可能丢包，查看器必须保留上一张完整画面，等缺口修复后再更新。

### 反例与修复

下列十种旧行为分别触发 TLC 反例，并在修改发送逻辑前用 [Rust 测试](../../crates/unbezel-stream/src/sender/tests/commit.rs) 复现。每种负对照单独启用，脚本会核对失败的性质。

| 负对照 | TLC 反例 | 修复后的要求 |
| --- | --- | --- |
| HybridCommit · `gpu` | `22`，GPU 已显示图 1，CPU 采到图 2，先把图 2 设为差分基准导致零发包 | CPU 缺少有效基准时完整重发 |
| HybridCommit · `busy` | `24`，切回 CPU 时 WAN 队列已满，未发送的图 2 却成了基准 | 退避先于修改基准，保留重试标记 |
| HybridCommit · `skip` | `1239`，图 2 发出后，回到图 1 的最后一次变化被推迟，网络恢复后可以永远停在图 2 | 空闲时重试最新画面 |
| VideoCommit · `empty`、`hollow` | `3` 没有切片，`9` 只有空的关键帧切片，零发包仍占用帧号 | 无有效载荷时不分配帧号、不提交 LTR、不计为成功 |
| VideoCommit · `unmet` | `2`，编码器收到关键帧请求却先返回排队的 P 帧 | 丢弃依赖旧参考的输出，继续请求 IDR |
| VideoCommit · `prefix`、`delta` | `5` 只发出 IDR 的第一个包，或 `16` 在一次成功后只发出 P 帧的第一个包 | 已经开始发送的块号不能回退。清除失效的参考，保留关键帧请求 |
| VideoCommit · `error` | `14`，成功一帧后编码器报错，原调度器仍推进参考状态 | 撤销此次调度，强制下一次视频恢复从 IDR 开始 |
| VideoCommit · `consume` | `8`，外部编码器只读取请求就解除了恢复要求 | 一次性通知与等待关键帧的状态分开，直到完整发送才解除 |

### 覆盖范围与实现核对

- [HybridCommit](HybridCommit.tla) 从已显示的 CPU 桌面或 GPU 关键帧开始，检查 50 个状态、235 条转换。`Aligned` 约束没有缺口时的有效基准，`Frozen` 约束缺口期间的可见画面，`Recovery` 要求故障停止后最终与最新采集一致。重放用两张 64×64 图、模拟 GPU 表面、合成编解码器和真实 USP 收发路径。关闭历史缓存与自动视频分区，禁止校验包自动修复故意丢弃的尾包。核对基准、重试、关键帧标记、发布时机和逐字节像素。另用默认分区与缓存配置检查推迟的画面优先于静态细化，且桌面关键帧恢复后仍拒收依赖损坏视频链的 P 帧。
- [VideoCommit](VideoCommit.tla) 检查 27 个状态、225 条转换。`NoPhantom` 以模 3 计数器分别核对开始发送与分配编号的次数、完整发送与参考调度的次数。`CleanStart` 禁止在必须恢复时发送 P 帧，`Obligation` 要求请求状态与独立记录的恢复需求一致。Rust 在单块、跨块两种配置下从 `0xFFFFFF` 起步，检查实际块号回绕、包数、关键帧标志与 LTR 统计。外部编码路径重放适用的事件，另测失败后收到迟到 P 帧再收到完整 IDR。
- [运行时回归](../../crates/unbezel-runtime/src/usp_stream/sender_commit.rs) 给发送循环两次采集，随后只返回超时。第二帧遇到拥塞或临时发送错误时，用包头时间戳确认补发的是第二次采集，分别核对增量帧和关键帧。模拟外部编码器第一次只返回 P 帧，确认冷却后再次请求并发送 IDR。

日志和转换表位于 `target/usp-verification/phase7/`。路径十进制每位表示一个操作，HybridCommit 首位是初始路径，编号见各模型的 `Step` 注释。TLC 对每个等价状态保留一条最短前缀并导出每条后继转换。两个模型共导出 460 条用例。

### 假设与边界

`Recovery` 假设画面最终稳定、链路恢复、会话持续、最新采集仍可用，且可观察的缺口最终触发反馈，空闲重试得到调度并能成功编码。重放显式注入关键帧请求。完全无信号的整帧丢失、缓存释放后才到达的请求、永久故障和具体恢复时限不在保证范围内。视频模型假设编码器正确标识有载荷的 IDR，检查发送侧安全性。测试未穷举真实硬件编解码、驱动时序、图块历史缓存或渐进细化与所有故障的组合。

## 第八阶段图块历史缓存与渐进细化

[TileHistory](TileHistory.tla) 检查回退到视频后，发送端能否准确判断接收端还存有哪些图块。[Settle](Settle.tla) 检查有损视频留下的像素误差是否始终在待修复列表中，并且在画面静止或持续局部稀疏打字时仍能收敛到无损。七条负对照都先在 TLC 中触发，再用修复前的 Rust 实现复现。

### 反例与修复

| 模型与旧行为 | TLC 路径和后果 | 修复 |
| --- | --- | --- |
| TileHistory · `overflow` | `7`，同一帧反复写入两个槽位，撤销日志已满时又写另一个槽位。回滚后发送端命中，接收端却找不到图块 | 按槽位保存首次覆盖前的值。1,024 个备份足以覆盖任意次数的重复写入 |
| TileHistory · `clone` | `6`，克隆空日志后容量为零，第一次写入就无法撤销 | 固定大小的备份区随缓存一起克隆。回滚同时恢复写指针、插入计数和淘汰计数 |
| Settle · `tight` | `12`，全屏视频后左侧只改一个像素。旧实现只发这一点，左侧其余误差从待修复列表消失 | 从视频转回无损更新的脏图块必须完整覆盖 |
| Settle · `blit` | `54`，左侧有损，滚动把左侧复制到右侧。原计划只修复左侧 | 检查复制源覆盖的每个图块。源不可靠时重新计算目标区的差异，同帧其余安全复制保留 |
| Settle · `stale` | `42`，关闭自动滚动检测时，上一帧的移动提示在下一帧被再次发出。再编辑一次可改坏右侧像素 | 只使用本次提示或本次检测产生的移动 |
| Settle · `region` | `8`，只有左侧在动，实际编码和显示覆盖整帧。细化结束后右侧仍有误差 | 硬件视频整帧发送成功后，将全部覆盖区域纳入渐进细化 |
| Settle · `starve` | 重运动结束后仅左侧持续局部打字，旧规则见任意脏块即清空 `ready`，右侧有损图块永远无法修复（违反 `Recovery`） | 仅在滚动复制或脏图块超过稀疏阈值时推迟细化，局部打字允许静止区域并发推进无损细化 |

### 覆盖范围与实现核对

- **历史缓存模型**用四种图块、三个有效槽位和可容纳三个等长图块的环形区。发送端按槽位和写入年龄选择要淘汰的内容，接收端独立维护按时间排序的写入记录。`Mirrored` 要求命中、插入、覆盖、环绕、重置或放弃整帧后，两端可用条目及其年龄一致。59 个状态导出 356 条转换。[Rust 重放](../../crates/unbezel-stream/tests/refinement/history.rs) 用 128×64 图块和 96 KiB 环形区，在真实的 512 组双路缓存上核对槽号、标签和完整像素。溢出路径放大到 1,025 次插入。[零分配测试](../../crates/unbezel-stream-hybrid/tests/zero_alloc.rs) 还覆盖一帧内写遍全部槽位三次再回滚。
- **渐进细化模型**用左右两个图块，静止或局部打字两拍后每次最多修复一块。`Tracked` 要求仍有像素误差的图块都在待修复集合里，`Queue` 要求就绪集合只包含待修复图块，`CurrentMove` 排除过期移动。`Recovery` 要求重运动稳定后即使左侧持续稀疏打字，最终也没有像素误差和待修复任务。28 个状态导出 130 条转换。[Rust 重放](../../crates/unbezel-stream/tests/refinement.rs) 走真实分类、无损编解码、历史引用和合成器，逐行核对画面、每次细化的区域和复制次数。每条路径末尾继续提供空闲帧，确认像素完全一致并回到零字节空闲。
- [整帧视频回环](../../crates/unbezel-stream/tests/refinement/routing.rs) 通过内存 QUIC 在 USP 发送端和接收端之间传输数据。合成编码器给左右两侧都引入可观察的色差，检查只有左侧运动时右侧也能恢复。另测复制源仅有一列与有损图块相交、历史引用在接收端中止画面后失效，以及新关键帧重建画布。

TLC 保留每个等价状态的一条最短前缀，导出其所有后继转换。路径按十进制逐位表示操作，定义见各模型的 `Step` 注释。第八阶段的 486 条重放和日志位于 `target/usp-verification/phase8/`。

### 假设与边界

缓存模型假设两端像素格式、容量和已提交写入顺序一致，内容指纹能区分模型内的图块。它覆盖同组不同内容的替换，未穷举任意长度的图块、指纹冲突或计数器溢出。细化模型假设功能已启用、采集画面和网络最终稳定、空闲处理得到调度，且无损更新能送达。拥塞期间的暂停抽象为状态不变。两个模型分别穷举，不能据此推断真实显卡的编解码质量、恢复耗时上限或全部网络事件组合。

## 第九阶段串流权限与撤权

远程查看要求本机开启代理总开关，并且查看设备的有效策略允许截屏。设备可以继承全局策略，也可以单独授权或禁用。一次请求从受理到发送须持续持有权限。只要中途失去权限，重新授权后就要发起新请求。

### 反例与修复

| 模型与负对照 | 事件顺序 | 修复前 Rust 复现 |
| --- | --- | --- |
| [StreamPermission](StreamPermission.tla) · `snapshot` | 接收请求 → 撤权 → 重新授权 → 中继准备完成 | 旧请求仍然创建了发送器。现在 Hub 在处理撤权命令时取走待处理令牌，迟到的回调无法再用它启动串流 |
| [SenderRevocation](SenderRevocation.tla) · `probe` | 发送线程已启动 → 平台能力探测时撤权 → 尝试启动采集 | 模拟平台记录到一次外部编码采集启动。现在每次启动前检查停止标志，采集返回后再检查，必要时立即释放 |
| SenderRevocation · `frame` | 通过帧级检查 → 首个分包入队时收到停止信号 → 继续分包 | 关闭音频和光标的 640×360 合成画面共提交了 22 包。修复后只有已经获准的首包进入传输层 |
| StreamPermission · `coupled_agent` | 关闭自动化 `allow_agent` 误将个人空间远程桌面权限一并撤销 | `DecoupledAccess` 要求个人空间远程访问权限与自动化 `allow_agent` 独立生效 |
| StreamPermission · `blind_lease` | 撤销远程访问权限作废了待处理 `RelayOffer`，却残留活跃控制租约 | `LeaseRevokedWithPermission` 要求撤权同拍同步清空控制租约 |
| SenderRevocation · `keep_lease` | 撤权关闭发送线程 `WorkerStop`，但未同步清空该对端控制租约 | `LeaseClearedOnRevoke` 要求撤权后控制租约必须归零 |
| SenderRevocation · `agent_kills_remote` | 关闭自动化 `allow_agent` 误停正在运行的个人空间远控发送器 | `OtherPeerIsolated` 要求自动化开关与同空间其他对端撤权均不误杀当前合法远控发送器 |

其余四个负对照防止扩大撤权范围（`allPeers`）、检查后迟交 `StreamAccept`（`checkedEarlier`）、重新打开旧线程（`reopen`）和撤权后永不释放（`leak`）。每个负对照均须触发指定性质。负对照数量与已在旧版 Rust 复现的缺陷数量分别统计。

### 覆盖范围与实现核对

- [StreamPermission.cfg](StreamPermission.cfg) 检查一次中继准备期间总开关、全局截屏、设备覆盖和另一设备撤权的组合。基础 `fixed` 模式 21 个状态导出 168 条转换供[Hub 重放](../../crates/unbezel-runtime/src/hub/tests/revocation.rs)验证。扩展 `extended` 模式纳入独立 `agent_auto` 开关与活跃控制租约，共 60 个状态、导出 576 条转换（`phase9/StreamPermission-extended.txt`），验证 `ContinuousGrant`、`PreserveValid`、`DecoupledAccess` 与 `LeaseRevokedWithPermission`。
- [SenderRevocation.cfg](SenderRevocation.cfg) 检查单个发送线程从能力探测、采集、应答、逐包提交到退出。基础 `fixed` 模式 16 个状态导出 38 条转换供[发送端重放](../../crates/unbezel-runtime/src/usp_stream/revocation.rs)验证。扩展 `extended` 模式纳入同步租约清理、独立自动化开关与同空间他端隔离，共 32 个状态、导出 140 条转换（`phase9/SenderRevocation-extended.txt`），验证 `NoCapture`、`NoAccept`、`NoMedia`、`LeaseClearedOnRevoke`、`OtherPeerIsolated` 与活性 `Recovery`。
- 日志和 206 条重放记录位于 `target/usp-verification/phase9/`。表中首列为十进制路径，每位对应模型注释中的操作。每个可达状态保留一条最短前缀，导出所有后继转换。

### 假设与边界

[停止信号](../../crates/unbezel-runtime/src/usp_stream/worker_stop.rs) 仅对所属线程生效。撤权先置位，再等待当前正在进行的非阻塞入队结束。控制应答和每个数据包都在同一把锁内检查并提交，覆盖 UDP、中继和 QUIC 的视频、音频、光标及重传。撤权返回后，旧发送器不能再提交。已经入队或在途的数据仍可能抵达。采集准入点是调用平台前的最后一次检查，已获准的系统调用可以晚于撤权返回，其结果仍须通过提交检查。线程清理依赖公平调度和平台调用最终返回。模型不保证具体退出时限、实际录屏权限、物理网络的送达顺序或跨会话网络包隔离。

## 第十阶段QUIC 数据报限速、缓冲背压与细化字节预算

DirectWan P2P 与中继回退共用 RFC 9221 QUIC 不可靠数据报通道。Quinn 的 `send_datagram` 在发送缓冲区写满时会静默淘汰队首尚未发出的旧数据报并仍返回 `Ok(())`。若缺少发送队列限速、真实队列深度汇报、Quinn 缓冲区余量守卫或无损细化单帧字节上限，单张大关键帧或高熵细化突发就会在离开本机前自相淘汰，触发持续丢包与关键帧死循环。

### 反例与修复

| 模型与负对照 | 触发路径与后果 | 修复后检查的性质 |
| --- | --- | --- |
| [QuicPacing](QuicPacing.tla) · `unpaced` | 4 包关键帧直接同步写入 3 包容量的 QUIC 发送缓冲，队首数据报被静默淘汰 | `NoSelfEviction` 要求经有界优先队列与限速线程发包，大帧不会淘汰自身前序包 |
| QuicPacing · `headroom` | 限速线程不核对 `send_buffer_space()`，QUIC 缓冲区满时仍继续写入导致静默淘汰 | `NoSelfEviction` 要求发包前检查剩余发送缓冲余量（并为 KVM/紧急控制包预留余量） |
| QuicPacing · `blind` | 传输层 `tx_queue_len()` 恒返回 0，WAN 背压失效，连续增量帧撑爆发送队列 | `NoQueueOverflow` 要求真实汇报队列深度并在达到背压水位时推迟非关键帧与细化 |
| QuicPacing · `oversize` | `SettleRefine` 仅按图块数不按字节截断，单拍突发超过预算 | `BoundedSettle` 要求严格按单帧字节上限发送，超额图块保留待修复状态留待下一拍 |

### 覆盖范围与实现核对

- [QuicPacing.cfg](QuicPacing.cfg) 以 4 包优先队列、3 包静默淘汰 QUIC 缓冲、水位 2 的背压与 2 包细化字节上限穷举关键帧、增量帧、细化、限速出队、线缆排空与稳定化。102 个状态导出 428 条转换，路径以八进制编码。`Recovery` 要求稳定后队列、QUIC 缓冲与待细化图块全部排空。
- [Rust 重放](../../crates/unbezel-stream/tests/quic_pacing.rs) 在模拟 Quinn `make_space_for` 静默队首淘汰语义的后端上，同时驱动真实的 [QuicDatagramFallback](../../crates/unbezel-stream-transport/src/fallback.rs)、真实的 `UspSender::should_defer_wan_frame` 背压判定与真实的 `HybridEncoder` 字节预算细化路径，逐条核对零淘汰、零队列溢出、队列深度与最终像素无损一致。
- [真实 Quinn 回环测试](../../crates/unbezel-stream-transport/src/fallback.rs) 在 2 MiB 数据报缓冲与 `MicrosecondPacer` 下连续发送 3 帧 200 KiB 突发（510 个数据报），核对 100% 完整送达且零队列丢弃。日志和转换表位于 `target/usp-verification/phase10/`。

### 假设与边界

模型验证发送端队列背压、缓冲余量守卫与单帧细化字节上限的协同安全性，假设 QUIC 拥塞窗口最终排空发送缓冲且单图块编码尺寸不超过安全上限。真实公网链路丢包、抖动和端到端带宽估计仍需结合实机抓包与性能门禁验证。

## 第十一阶段串流与交互边界

[变更覆盖检查](coverage.md) 先核对实现变更、形式性质和对应的 Rust 重放。下面八个模型合计 24 个故障对照。修复模型导出 690 条记录，其中拥塞反馈表由发送器和传输层各读一次，计数只算一次。全部 31 个模型当前共重放 19,461 条记录。模型日志和表位于 `target/usp-verification/phase11/`。

| 模型 | 记录 | 检查内容和界限 |
| --- | ---: | --- |
| [HybridRoi](HybridRoi.tla) | 420 | 两个半屏、三帧和一个迟到的清除命令。检查区域只能随对应帧生效、跳帧后禁用旧桌面基准、切换区域前写回旧像素。重放还跨越 24 位回绕。 |
| [EncoderRecovery](EncoderRecovery.tla) | 17 | 区分硬件明确确认未污染参考链的 P 帧跳过和来源不明的空输出。故障停止且编码继续时，最终恢复普通帧。Rust 还检查恢复后两次采集都发送数据，第二次为 P 帧。 |
| [VideoRecovery](VideoRecovery.tla) | 42 | 画面断档后先要一张基于已确认参考的恢复帧。恢复帧自己也解不出时，说明解码器已丢掉参考，必须立即要关键帧，再要同样的恢复帧只会一直定住。重放对单块和多块的帧各跑一遍，解码器按缺少的参考画面报错。恢复帧反复丢失时由 1 秒时限兜底，该时限由单元测试核对。 |
| [PriorityReorder](PriorityReorder.tla) | 40 | 两组各 96 个包和两个可抢先、重复或逆序的高优先级包。批量数据收完后允许超时，核对回绕、延后记账、SACK 缺口和累计丢包。 |
| [ClockDomain](ClockDomain.tla) | 56 | 对照开机与进程时钟，覆盖未来时间、500 ms 边界、长时间暂停和饱和减法。Rust 另检查 32 位线缆时间回绕后的细化间隔。 |
| [CongestionLoop](CongestionLoop.tla) | 35 | 500 ms 反馈周期，区分本地排队和公网拥塞。2 至 3.2 Mbps 的离散配置下检查 1.25 倍限速、Quinn 缓冲不超过 14 ms 等价字节量，以及稳定后恢复。该上限只适用于模型中的速率范围。 |
| [EdgeResistance](EdgeResistance.tla) | 32 | 100 ms 采样间隔，持续外推、减小推力、停留和退回。重放四条边、系统坐标仍为旧值、已更新和读取失败三种情况，调用 Windows 位移计算与阻力追踪器，不移动系统指针。 |
| [Presentation](Presentation.tla) | 48 | GPU 表面和 CPU 像素分别保存帧代。检查桌面与视频切换、读回失败、缩放及重绘的可见性和帧代。重放使用可注入失败的表面，不包含系统合成器最终扫描输出。 |

例如，`HybridRoi` 的路径 `147` 先暂存第 1 帧左半屏区域，再提交该帧，最后收到第 0 帧清除包。旧实现会清掉第 1 帧仍在使用的区域。现在[接收端回归](../../crates/unbezel-stream/src/receiver/tests/pipeline.rs)直接检查区域、延迟表面和两侧像素，普通工作区测试也会运行这个用例。

TLC 穷举上述有限状态，用 `VIEW` 去掉仅供重放的路径编号。重放逐条核对导出的代表路径，不能据此推出任意长度输入下 Rust 与模型等价。活性结论依赖故障最终停止、正常动作得到调度等公平性假设。

### 动态链路和画质回归

- [带宽阶跃测试](../../crates/unbezel-stream/src/sender/tests/commit.rs)给真实发送器提供 20 秒逻辑时间和 1,200 次模拟采集。前 5 秒注入拥塞并每三次跳过一次，要求每半秒至少发送 20 帧，降至 2.1 Mbps 以下，拥塞解除后 10 秒内恢复到 8 Mbps，整段只发一个 IDR。逻辑帧率不代表设备实测吞吐。
- [画质测试](../../crates/unbezel-stream/tests/visual_quality.rs)逐步比较 H.264 解码画面和渐进无损修复期间的灰阶、色块、渐变与文字。按 8 位通道计，色块内最大误差上限 4，相邻行平均误差跳变上限 3，渐变与文字的整数平均绝对误差上限分别为 4 和 8。最后必须逐像素无损。所有平台运行 1 级和 12 级偏移对照。macOS 默认运行硬件往返，Windows 实机运行以下命令。

```sh
cargo test --locked -p unbezel-stream --test visual_quality native_video_to_lossless_has_no_moving_color_boundary -- --exact --include-ignored --nocapture
```

### 双向真机验收

仅在有录屏授权的专用测试桌面上运行。预先使用[隔离实例工具](../../.claude/skills/verify-unbezel/SKILL.md)准备已配对、已授权查看且 Hub 已就绪的 Mac 和 Windows 实例。两端使用同一构建，设备名分别为 `verify-mac-<run>`、`verify-win-<run>`，每轮换一个小写字母数字后缀。采集脚本检查本机身份和空闲状态，不负责配对、开启权限或操作系统键鼠。采集时在发送端交替显示清晰静态文本、连续大面积滚动和静止后的局部编辑，重复两次。两个方向依次采集，各约 20 秒。

```sh
# Mac 接收 Windows
python3 scripts/usp_devices.py --collect verify-mac-abc123
# Windows 接收 Mac
python scripts/usp_devices.py --collect verify-win-abc123
# 在拥有两个诊断包的测试机上校验，参数按接收端排序
python3 scripts/usp_devices.py --check mac-viewer.zip win-viewer.zip
```

如使用发布构建，采集时追加 `--profile release`。诊断包留在各自实例的证据目录，可能含设备信息，请勿公开。没有两台设备时，普通门禁明确输出 `NOT RUN`。在要求真机验收的任务中设置 `USP_REQUIRE_DEVICES=1`，并将 `USP_DEVICE_MAC_ZIP` 和 `USP_DEVICE_WIN_ZIP` 指向本轮两个诊断包。强制模式缺任何一个包或普通模式只提供单侧都会失败。

[证据检查](../../scripts/usp_devices.py)匹配系统、版本、收发身份、两个不同的会话编号和原生采集及硬件编码日志。合成源、回退采集和缺少记录的旧包均不计入。每向要求首帧不超过 3 秒，覆盖至少 10 秒、120 个视频事件、2 个桌面事件和 2 次模式切换。至少 100 个连续视频帧间隔的 P95 不超过 80 ms，最大不超过 500 ms。视频关键帧占比须大于零且不超过 25%。这些是实验室回归阈值，需要按实际设备和链路校准。诊断包检查不能证明两端来自同一源码提交，也不测量玻璃到玻璃延迟或物理显示器的最终色彩。

## 第十二阶段移动端远控生命周期、手势状态机与隐私黑屏

本阶段为移动端零拷贝 GPU 远控、UU 风格全屏鼠标模拟手势与个人空间同空间接力隐私黑屏建立独立形式化规约，共 3 个模型、13 个负对照，导出 2,262 条转换表至 `target/usp-verification/phase12/`（供后续 Wave 2 运行时与移动端 Rust 重放对接）。

### 反例与安全性质

| 模型与负对照 | 反例场景 | 修复后检查的性质 |
| --- | --- | --- |
| [MobileLifecycle](MobileLifecycle.tla) · `async_detach` | 退后台或解绑 Surface 时未等待在途 GPU 提交同步 Drain 即进入 `Background` / `Detached` | `NoGpuSubmitAfterDetach` 禁止在 `Background` 或 `Detached` 状态提交 GPU 渲染帧（杜绝 iOS `0xdead10cc` 与 Android `BufferQueue abandoned`） |
| MobileLifecycle · `blind_input` | 切换目标或路径升级后，在新会话首帧渲染确认前放行控制输入 | `NoBlindInputBeforeFirstFrame` 要求首帧门禁未开启前严禁盲操输入 |
| MobileLifecycle · `stale_stop` | 旧会话或旧网络的迟到 `StreamStop`/断连回调误停当前新会话 | `NewSessionNeverStoppedByStaleEvent` 要求迟到旧事件只能被丢弃 |
| MobileLifecycle · `reset_params` | Wi-Fi↔5G 触发 `UBRC` 重绑或 `Relay → DirectWan` 路径升级时丢失显示器编号/自适应分辨率/可控参数 | `UpgradePreservesParams` 要求重绑与路径升级严格保留既有查看参数 |
| [MobileGesture](MobileGesture.tla) · `dual_gesture` | 80ms 消歧或双指滚动期间同时激活捏合缩放，产生互斥手势并发 | `SingleActiveGesture` 要求同一时刻至多激活一种手势语义 |
| MobileGesture · `sticky_leak` | 切模式或退后台中断时清空手势态却遗漏粘滞修饰键 `sticky_mods` | `ZeroStuckButtonsOnInterrupt` 要求任意外部中断必清全部远端按键与本地粘滞修饰键 |
| MobileGesture · `orphan_drag` | 结束拖拽回到 `Idle` 却未配对发出左键抬起 | `DragAlwaysPaired` 要求任何 `LeftDrag`/`DragLocked` 退出都配对释放左键 |
| MobileGesture · `view_only_click` | 处于「仅查看」态仍放行右键/拖拽/滚轮/粘滞键注入 | `ViewOnlyBlocksMutation` 要求仅查看态只允许本地缩放平移，严禁任何远端变更输入 |
| [PrivacyCurtain](PrivacyCurtain.tla) · `stale_owner` | 同空间新控制者抢占接管后，旧控制者仍保留隐私遮罩所有权 | `ExclusiveCurtainHolder` 要求活跃遮罩至多归属当前活跃租约持有者 |
| PrivacyCurtain · `escape_locks` | 本机物理用户按 `Esc×3` 紧急撤幕时误触发 `lock_on_disconnect` 锁死实体屏幕 | `LocalEscapeAlwaysWins` 要求 `Esc×3` 必然撤幕、停控且绝不锁屏 |
| PrivacyCurtain · `handoff_locks` | 桌面 A 与手机 C 同个人空间接力抢占时误触发断开自动锁屏 | `SameSpaceHandoffNeverLocks` 要求同空间无缝接力绝不误锁屏 |
| PrivacyCurtain · `orphan_curtain`、`skip_lock` | 全部断开或进程崩溃后残留隐私遮罩，或已武装 `lock_on_disconnect` 却跳过锁屏 | `NoOrphanCurtainOnDisconnect` 要求断连/崩溃必撤遮罩，并在武装且非逃逸/非接力时必锁屏 |

### 覆盖范围与假设

- [MobileLifecycle](MobileLifecycle.tla) 穷举前后台三态（`Foreground`/`Resigning`/`Background`）、GPU Surface 三态（`Detached`/`Attached`/`Draining`）、在途 GPU 命令缓冲、`Relay`/`DirectWan` 与 `UBRC` 1-RTT 重绑、两代会话、`FirstFrameGate`、迟到停流与参数保持。共 301 个状态、导出 1,385 条转换。
- [MobileGesture](MobileGesture.tla) 穷举全屏默认鼠标模拟（`PointerMode`）与直接触控（`DirectTouchMode`）双模式、「仅查看」开关、8 类多指手势（含 `PendingDisambig80ms`、`DragLocked`、`ThreeFingerSwitch`）、左右鼠标键、粘滞修饰键及 5 类外部中断（`SwitchMode`、`AppBackground`、`ControlEvicted`、`TargetSwitch`、`KeyboardToggle`）。共 92 个状态、导出 840 条转换。
- [PrivacyCurtain](PrivacyCurtain.tla) 穷举同空间双控制者（如桌面 A 与手机 C）、本机物理用户、隐私遮罩归属、`lock_on_disconnect` 武装策略、同空间抢占接力、`Esc×3` 逃逸、全部断连与异常崩溃 RAII 清理。共 8 个状态、导出 37 条转换。
- 上述模型验证状态机安全性与无死锁性，不穷举操作系统图形驱动内部队列、物理触摸采样率抖动或真实网络往返延迟。

## 本地和发布门禁

- [gate.sh](../../scripts/gate.sh) 和 [gate.ps1](../../scripts/gate.ps1) 首先运行 [verify-usp.py](../../scripts/verify-usp.py)。任何预期反例消失、修复模型违反性质、重放缺失或 Rust 测试失败都会阻止后续步骤。
- [USP 工作流](../../.github/workflows/usp.yml) 由 PR 和 `main` 的 CI 统一调用，也可手动触发。CI 以只读仓库权限执行，保存模型日志和重放表 14 天。是否强制合并前通过检查由仓库分支保护配置决定。
- [发布工作流](../../.github/workflows/release.yml) 通过 [发布检查脚本](../../scripts/release_gate.py) 核对同一提交的完整 CI 和 `verify-usp / formal` 结果，避免重复验证。单独上传 TestFlight 时若无可复用的完整 CI，则执行 `scripts/verify-usp.py`。发布任务只下载 `release-*` 构建产物。
- [test_gates.py](test_gates.py) 检查工作流依赖，并用退出码 37 模拟验证失败。可在 macOS 或 Linux 安装 PyYAML 后执行 `python3 formal/usp/test_gates.py -v`。PowerShell 测试需要 `pwsh`，CI 会检查该命令是否存在。本地常规验证不依赖 PyYAML。

查看失败时，先分辨日志中的模式名。负对照报告指定的性质违反属于预期结果，`fixed` 必须无错误。第三阶段的日志和表位于 `target/usp-verification/phase3/`，包括 `Ltr-fixed.log` 和 `Ltr.txt`。
