# Unbezel 移动端远控桌面端架构与形式化验证总览（M0–M3）

[个人空间设计](personal-space.md) · [界面规范](../DESIGN.md) · [USP 协议 RFC](usp-protocol-rfc.md) · [性能预算](perf-budget.md) · [形式化验证](../formal/usp/README.md)

本文记录 Unbezel 手机与平板（iOS / iPadOS / Android）远程控制 macOS / Windows 桌面端从 **M0 到 M3** 的端到端架构设计、零破坏协议演进、零拷贝硬件渲染数据面、全屏手势状态机、TLA+ 形式化证明清单及性能 / CI 工程门禁。

---

## 一、个人空间设计融合与 M0–M3 分层总览

移动端远控并非独立于 Unbezel 之外的传统单会话远控工具，而是**个人空间（Personal Space）统一工作空间**在移动端的原生延展：沿用浅色主界面 + 深炭灰（`#0F131C`）全屏远控舞台、一套 Rust 签名名册与 mTLS QUIC + 0-RTT USP 串流栈。

| 里程碑 | 核心目标 | 关键落地点 |
| --- | --- | --- |
| **M0：控制面闭环与显式远控解耦** | 显式远控不受 2D 桌布物理重叠拦截、`Personal` 抢占防乒乓、租约受控 IME/Unicode 输入、权限解耦与同步撤权、周期 `ModifierSync` | `unbezel-proto`、`unbezel-core`、`unbezel-runtime` |
| **M1：零拷贝移动端硬件媒体面** | iOS `VideoToolbox` + `CAMetalLayer` Metal + `AudioQueue` + `CADisplayLink`；Android `AMediaCodec` + EGL/GLES3 + `AAudio` + `AChoreographer`；`detach_sync()` 同步栅栏 | `unbezel-stream-hw`、`unbezel-runtime::usp_stream`、`unbezel-ios`、`unbezel-android` |
| **M2：UU 全屏交互与网络/前后台韧性** | 全屏默认（不切上下屏）、UU 风格「指针模式（默认）/ 触控模式」+ 80 ms 双指消歧、可拖拽边缘悬浮球 + `48×4` 微把手 + 2.5 s 自动隐藏 HUD、前后台挂起续流与 Wi-Fi↔5G 1-RTT `UBRC` 原地漫游 | `unbezel-core::mobile_gesture`、`unbezel-transport::quic::relay`、`unbezel-mobile`、`ios/`、`android/` |
| **M3：个人空间协同、安全与工程门禁** | 画面内不退流「个人空间协同胶囊」、同空间接力不误锁屏隐私黑屏、多屏 2D 迷你示意图、手机安全 16:9 夹紧、同空间代理 WoL、离席元数据通知深链、零拷贝与手势微基准 + NDK/体积 CI 门禁 | `unbezel-runtime::hub`、`unbezel-perf`、`.github/workflows/{ci,nightly}.yml` |

### 核心运行时融合机制

1. **显式远控与 2D 布局重叠解耦**：`DeskEngine::can_remote_window_control` 与 `DeskHubRuntime::authorize_remote_input` 仅校验成员资格与连接状态，不再被 `layout.is_blocked` 拦截；`hub/screens.rs::project_screens` 不因缺少 2D 桌布坐标将移动端标为 `blocked`，并保护活跃移动端控制租约不受 2D 重叠释放误伤。
2. **`DeviceMode::Personal` 抢占防乒乓与同空间接力**：Personal 模式新控制者抢占时同步释放合成键、`entry_warp.force_revoke()` 并向被抢占者发送既有的 `ControlMessage::ControlBusy { holder, holder_label }`（零线缆破坏）；移动端消费 `ControlBusy` 时通过 `FastInputController::clear_target_without_remote_release` 仅清本地捕获状态而不向对端补发旧抬键干扰新控制者。被控端 `teardown_privacy_curtain_for_peer_ex` 与 `remove_peer_internal` 在同空间成员接力或仍有其他活跃同空间观看/控制者时不触发 `lock_on_disconnect`，本地 `Esc×3` 始终立即撤幕且不锁屏。
3. **权限拆分与撤权同拍闭环**：新增 `HubConfig::allow_remote_access: Option<bool>` / `AppConfig::allow_remote_access: Option<bool>`（默认 `None` 兼容旧配置），将个人空间远程桌面访问与自动化 `allow_agent` 彻底解耦；`enforce_usp_sender_permissions` 在停流并作废中继 offer 的同一 tick 内同步释放控制租约、`force_revoke()`、下发 `ControlBusy`、还原 `DisplayProfileGuard` 并撤除 `PrivacyCurtainGuard`，彻底闭合盲操窗口。
4. **前后台挂起与 Wi-Fi ↔ 5G 1-RTT 漫游**：废除串流活跃/挂起态 35 s 粗暴拆链。`SetAppForeground(false)` 瞬时 `release_all()` 并挂起媒体流同时保留控制链，回前台经 1.5 s `probe_peer_control` 快速探测实现毫秒续流；`NetworkChanged { interface_epoch }` 经 300 ms 去抖后优先调用 `RelaySocket::rebind_udp()` 完成 1-RTT `UBRC` 原地端口重绑（单调 `control_seq` 满足防重放），失败自动重建电路并按原显示器/画质/可控参数续流。
5. **个人空间协同与系统连续性**：画面内不退流「个人空间协同胶囊」支持直投相册/文件到桌面收件箱、一键推拉剪贴板与快开共享茶几；桌面端经 `TLV_TAG_WOL_MAC_ADDRS` 上报 MAC 地址以支持同空间直发或同网在线成员代理 UDP/9 魔术包（`WakeOnLan`）；离席桌面通知（`SetAwayDesktopNotifications`）默认严格关闭、仅同步应用名与任务类型元数据（剥离 `summary` 正文），点击深链直入全屏远控。

---

## 二、UU 风格全屏手势状态机（`unbezel-core::mobile_gesture`）

移动端竖屏与横屏默认均使用全屏深炭灰舞台，核心交互逻辑沉淀为纯 Rust、零 `tokio`/OS/UI 依赖、`#![forbid(unsafe_code)]` 的确定性状态机 [mobile_gesture.rs](../crates/unbezel-core/src/mobile_gesture.rs)：

- **双交互模式**：
  - `GestureMode::Pointer`（默认，UU 风格鼠标模拟）：单指相对移动（`PointerDelta` + 边缘跟随）、单指轻点/双击左键、单指长按拖动（`320 ms`）或双击按住拖动（`280 ms` 窗口）+ 拖拽锁（`DragLocked`）、双指轻点与一指按住另一指轻点右键、双指平行滑动滚轮、双指 `1.0×–4.0×` 捏合缩放、三指左右轻扫（`≥ 42 px`）切副屏、三指轻点呼键盘。
  - `GestureMode::DirectTouch`（一键切换，直接触控）：绝对坐标点按与短按拖动、定点长按（`≥ 450 ms`）右键、长按微移触发 GPU 2.2× 圆形精准放大镜。
  - 平板外接键鼠自动直通真实悬停、滚轮与物理键盘，仅渲染远端真硬件光标。
- **80 ms 双指消歧窗口（`DISAMBIG_WINDOW_MS = 80`）**：`PendingDisambig` 记录双指初始质心与指距；指距相对变化率 `≥ 8%`（`PINCH_SPREAD_RATIO_THRESHOLD = 0.08`）且扩散主导质心位移时确定性切入 `PinchZoom`；质心位移 `≥ 8 px`（`SCROLL_CENTROID_THRESHOLD_PX = 8.0`）且指距稳定时切入 `TwoFingerScroll`；超过 80 ms 窗口按确定性决胜规则收敛，杜绝多手势并发。
- **9 态互斥与中断原子清零**：`GestureState`（`Idle` / `PendingDisambig` / `PointerMove` / `LeftDrag` / `DragLocked` / `TwoFingerScroll` / `PinchZoom` / `RightClick` / `ThreeFingerSwitch`）满足严格单活约束；全部 5 类外部中断（`SwitchMode`、`AppBackground`、`ControlEvicted`、`TargetSwitch`、`KeyboardToggle`）及切换 `set_view_only(true)` 均在单次调用内原子配对释放所有按住的鼠标键与粘滞修饰键（`StickyModifiers`：`CTRL | ALT | SHIFT | META`）并同步 `ModifierSync { mask: 0 }`。

---

## 三、零破坏 v0.3.0 协议与跨语言 FFI 演进

全部线缆新增均严格向后兼容 v0.3.0 黄金语料库（[wire_golden.rs](../crates/unbezel-proto/tests/wire_golden.rs) 与 [storage_golden.rs](../crates/unbezel-runtime/tests/storage_golden.rs) 100% 字节一致）：

| 层次 | 新增/扩展项 | 兼容性与设计约束 |
| --- | --- | --- |
| **`ControlMessage`（尾部追加）** | Tag `73`：`InputText { generation, text }`；Tag `74`：`InputFeedback { code, message }`（含 Windows `SasElevationRequired`）；Tag `75`：`WakeOnLanRequest`；Tag `76`：`WakeOnLanResult` | 原有 Tag `0..=72` 零位移；旧对端不支持 `INPUT_TEXT` 时自动回退 |
| **`ControlCapabilities`** | Bit `19`：`INPUT_TEXT`；Bit `20`：`WAKE_ON_LAN`；Bit `21`：`PATH_HANDOFF`（仅桌面端声明，手机端连接升级的时机不变） | 按位协商，未声明的对端自动隐藏或降级 |
| **`v4` 握手 TLV** | `TLV_TAG_DISPLAY_METADATA`（`0x0003`，多屏 2D 坐标/缩放/主屏标记）；`TLV_TAG_WOL_MAC_ADDRS`（`0x0004`，个人空间 WoL MAC 列表） | 未知 TLV 按规范安全跳过 |
| **热路径零分配路由** | `route_token: u64` 查表 + `FastInputController` 相对指针/滚轮/按键直发 + 心跳周期 `ModifierSync` | 120 Hz 触摸位移零字符串/哈希分配，实时控制态由 `SetViewOnly` 独立门控 |
| **`unbezel-mobile` 控制面契约** | 新增 8 个 `MobileAction`（`set_remote_privacy_curtain`、`set_remote_view_only`、`set_remote_audio_muted`、`set_app_foreground`、`notify_network_changed`、`send_wake_on_lan`、`set_away_desktop_notifications`、`send_remote_input_text`）及扩展 `RemoteDisplayUi` / `RemoteUiSnapshot` 字段 | `MobileUiSnapshot` 严格维持纯元数据 JSON（`<= 16,384 B` 门控，零像素/位图/PCM），1:1 校验 `mobile_action_contract.json` |
| **iOS C-ABI & Android JNI** | iOS 新增 11 个 `unbezel_ios_*` 导出（Surface 附着/缩放/同步解绑、视口变换、`VBlank` 上报、相对锁/位移/键/滚轮、`InputText`、光标查询）；Android 新增 12 个 `native*` JNI 导出（含 OES 变换矩阵与 `ANativeWindow_fromSurface` 引用平衡） | 全部 `#[unsafe(no_mangle)]` 入口强制包裹 `catch_unwind`，`unbezel_ios.h` / `UnbezelNative.kt` 与 Rust 导出经 `static_invariants.rs` 1:1 符号与参数数锁死 |

---

## 四、零拷贝移动端硬件渲染与音频数据面

移动端媒体面建立在 `crates/unbezel-stream-hw` 的 100% Safe Rust 公共抽象与最小 OS 原生薄桥之上，杜绝任何 FFmpeg / WebRTC 等重 C 依赖：

```text
USP UDP / UBR3 / QUIC 媒体包
   └─► UspReceiver (Cauchy FEC + FrameRingReassembler + Hybrid Compositor + Cursor LRU)
         ├─► 视频帧 ──► iOS VideoToolbox (CVPixelBuffer/IOSurface) / Android AMediaCodec (SurfaceTexture OES)
         │                 └─► MobileGpuPresenter (单趟 Metal / GLES3 着色器):
         │                       • NV12 / P010 / YUV444 / samplerExternalOES + uOesTransform
         │                       • R8UI 混合无损瓦片遮罩 + 增量脏矩形 (replaceRegion / glTexSubImage2D)
         │                       • AMD FidelityFX CAS + 1.0–4.0× GPU 缩放平移 + 2.2× 圆形精准放大镜
         │                       • 独立 120 Hz 远端硬件光标 Alpha 叠加 (CursorUploadCache: 移动 0 上传)
         │                       • detach_sync() 同步排空在途 GPU 命令 (杜绝 0xdead10cc / BufferQueue abandoned)
         ├─► 音频帧 ──► Opus / ADPCM 解码 ──► AudioSpscRing (无锁 48 kHz 立体声 SPSC + 45 ms 裁剪, 默认静音)
         │                                     └─► iOS AudioQueue (apple_audio.m) / Android AAudio (AudioTrack 回退)
         └─► VSync  ──► iOS CADisplayLink (120 Hz ProMotion) / Android AChoreographer (API 29+ 64-bit)
                           └─► PlatformVsyncTracker / VsyncClockBridge ──► VsyncPll 闭环锁相
```

### 平台差异与关键工程守卫

| 平台 | 编解码与呈现栈 | 关键边界与防回归护栏 |
| --- | --- | --- |
| **iOS / iPadOS** | `ios_vt_metal.m` + `apple_audio.m`（与 macOS 共享纯 `AudioToolbox` SPSC 实现） | 剔除全部 macOS-only VT 规格键；进程内 `CVPixelBufferGetIOSurface`（零 `IOSurfaceLookup`）；纯 `CAMetalLayer` 单趟 Metal 合成；`detach_sync` 同步 `waitUntilCompleted`；Simulator 无 `IOSurface` 优雅降级；全部 ObjC 入口遵循 `@autoreleasepool` + `@try/@catch` + `-fobjc-arc` + 零 `dispatch_sync(main)`（经 `static_invariants.rs` 静态检查） |
| **Android** | `android.rs` + `android_gles.rs` + `android_audio.rs` + `android_vsync.rs` | `build.rs` 仅动态链接系统 NDK 库：`mediandk`、`aaudio`、`EGL`、`GLESv3`、`android`、`log`；`dlsym` 运行时探测 API 28+ `AMediaCodec_getName` 与 API 30+ `LOW_LATENCY`；支持 `SurfaceTexture` 零拷贝与字节缓冲回退；运动→静止切回无损时经离屏 FBO+PBO `read_last_frame_bgra_into` 单帧回读播种 `Compositor`；`detach_sync` 执行 `glFinish` + `eglMakeCurrent(NO_SURFACE)` + `eglDestroySurface` + `ANativeWindow_release`；`AAudio` 暴露 `needs_fallback()` 无缝降级 `AudioTrack` |
| **跨平台验证替身** | `HeadlessMobilePresenter` + `ViewportTransform` + `CursorUploadCache` + `AudioSpscRing` | 100% Safe Rust，在桌面 CI 与 `unbezel-perf` 直接验证 `NoGpuSubmitAfterDetach`、脏矩形上传计划、120 Hz 光标零上传去重与 45 ms 音频裁剪 |

---

## 五、TLA+ 形式化证明与 Rust 逐边重放清单

通过 `python3 scripts/verify-usp.py` 统一校验全仓 **30 份 TLA+ 形式化模型**（共 **19,277 条** Rust 逐边重放用例，0 死锁、0 遗留状态），其中针对移动端远控与个人空间共 **扩展 4 份（Phase 5 / 9）+ 新增 3 份（Phase 12）= 7 份模型**，新增 **24 个负对照反例**（全部精准触发预期不变量/活性违规）与 **7,960 条新增与扩展 Rust 逐边重放**（Phase 5/9 扩展 `5,698` 边 + Phase 12 移动端 `2,262` 边）：

| 模型 | 阶段 | 状态数 / 扩展或新增边数 | 核心验证不变量 / 活性 | 新增负例（24/24 精准命预期反例） | 绑定的真实 Rust 重放测试 |
| --- | --- | :---: | --- | --- | --- |
| [ControlLease.tla](../formal/usp/ControlLease.tla) | Phase 5（扩展） | `164` / `4,616` | `Exclusive`、`FreshGrant`、`OnlyHolder`、`Handoff`、`Metadata`、`EvictionDelivered`、`NoPingPong`、`RevokeClearsLease` | `bad_text`、`no_evict`、`ping_pong`、`revoke_leak`（4） | `unbezel-runtime`: `hub::tests::focus_contract::tlc_control_lease` |
| [InputFocus.tla](../formal/usp/InputFocus.tla) | Phase 5（扩展） | `25` / `366` | `LocalWins`、`UnlockClean`、`Ownership`、`NoStaleDelta` | `bg_stuck`、`evict_stuck`、`stale_delta`（3） | `unbezel-core`: `tests/input_focus.rs::tlc_input_focus` |
| [StreamPermission.tla](../formal/usp/StreamPermission.tla) | Phase 9（扩展） | `60` / `576` | `ContinuousGrant`、`PreserveValid`、`DecoupledAccess`、`LeaseRevokedWithPermission` | `coupled_agent`、`blind_lease`（2） | `unbezel-runtime`: `hub::tests::revocation::tlc_permissions` |
| [SenderRevocation.tla](../formal/usp/SenderRevocation.tla) | Phase 9（扩展） | `32` / `140` | `NoCapture`、`NoAccept`、`NoMedia`、`LeaseClearedOnRevoke`、`OtherPeerIsolated`、`Recovery` | `keep_lease`、`agent_kills_remote`（2） | `unbezel-runtime`: `hub::tests::revocation::tlc_permissions` |
| [MobileLifecycle.tla](../formal/usp/MobileLifecycle.tla) | Phase 12（**新增**） | `301` / `1,385` | `NoGpuSubmitAfterDetach`、`NoBlindInputBeforeFirstFrame`、`NewSessionNeverStoppedByStaleEvent`、`UpgradePreservesParams` | `async_detach`、`blind_input`、`stale_stop`、`reset_params`（4） | `unbezel-runtime`: `tests/tlc_mobile_lifecycle.rs::tlc_mobile_lifecycle` |
| [MobileGesture.tla](../formal/usp/MobileGesture.tla) | Phase 12（**新增**） | `92` / `840` | `SingleActiveGesture`、`ZeroStuckButtonsOnInterrupt`、`DragAlwaysPaired`、`ViewOnlyBlocksMutation` | `dual_gesture`、`sticky_leak`、`orphan_drag`、`view_only_click`（4） | `unbezel-core`: `tests/mobile_gesture_contract.rs::tlc_mobile_gesture` |
| [PrivacyCurtain.tla](../formal/usp/PrivacyCurtain.tla) | Phase 12（**新增**） | `8` / `37` | `ExclusiveCurtainHolder`、`LocalEscapeAlwaysWins`、`SameSpaceHandoffNeverLocks`、`NoOrphanCurtainOnDisconnect` | `stale_owner`、`escape_locks`、`handoff_locks`、`orphan_curtain`、`skip_lock`（5） | `unbezel-runtime`: `hub::tests::privacy_curtain::tlc_privacy_curtain` |

> **形式化重放直接捕获的真实缺陷**：在接入 `ControlLease.tla` 扩展 4,616 条逐边重放时，直接捕获 `crates/unbezel-runtime/src/hub.rs::handle_incoming_input_text` 对未完成 `FocusEnter` 的高代次 `InputText` 误触发租约抢占且旧代次可穿透注入的边界缺陷（命中 `ControlLease.tla::bad_text`），已改为无副作用精确活跃代次校验并通过全部 4,616 条转换回归。

---

## 六、性能门禁与 CI / Nightly 工程护栏

### 1. 移动端微基准与确定性门禁（`crates/unbezel-perf/src/mobile_gates.rs`）

所有新增指标均无缝融入 `GateReport` JSON 与 `unbezel-perf compare --anchor` 双锚点回归防漂移体系（向后兼容旧版 `baseline.json` / `anchor.json`）：

| 指标项（Metric） | 类型 | 单位 | Target | Hard Gate | 覆盖路径与防回归内容 |
| --- | --- | :---: | :---: | :---: | --- |
| `mobile.snapshot_json_bytes` | Deterministic | `B` | `<= 8,192` | **`<= 16,384`** | 多设备 + 中继典型 `MobileUiSnapshot` 紧凑 JSON 体积（防止 JNI / C-ABI 跨语言状态膨胀） |
| `mobile.zero_alloc_hot_path` | Deterministic | `allocs` | `<= 0` | **`<= 0`** | `CountingAlloc` 全路径零堆分配审计：`ViewportTransform::compute_projection`（1,000 次缩放/平移/放大镜映射）、`HeadlessMobilePresenter::update_cursor`（1,200 次 120 Hz 光标移动且 `cursor_upload_count == 1`）、`AudioSpscRing`（1,000 帧 48 kHz 立体声收发 + 45 ms 裁剪） |
| `mobile.projection_update_p99_us` | Release Gate | `us` | `<= 150` | **`<= 500`** | 500 轮连续 `MobileUiStore` 增量事件投影 + `serde_json` 序列化尾延迟 |
| `mobile.viewport_cursor_120hz_p99_us` | Release Gate | `us` | `<= 100` | **`<= 1,000`** | 10 秒（1,200 拍 @ 120 Hz）`ViewportTransform::compute_projection` 正反 UV 映射 + `HeadlessMobilePresenter::update_cursor` 批处理尾延迟（零冗余纹理上传） |
| `mobile.dirty_present_1080p_p50_us` | Release Gate | `us` | `<= 800` | **`<= 4,000`** | 1080p `HeadlessMobilePresenter::present_rgba_dirty` 增量 4 脏矩形呈现中位延迟（校验 `last_upload_was_partial == true` 与 `detach_sync` 阻断） |
| `mobile.audio_spsc_48khz_msps` | Release Gate | `Msps` | `>= 200.0` | **`>= 50.0`** | 48 kHz 立体声无锁 `AudioSpscRing` 持续 `push_pcm`/`pop_pcm` 吞吐（3 轮中位数，硬门禁 `>= 520×` 实时余量） |
| `mobile.gesture_120hz_p99_us` | Release Gate | `us` | `<= 150` | **`<= 1,500`** | 10 秒（1,200 事件 @ 120 Hz）`MobileGestureMachine` 混合热路径（相对移动、80 ms 双指消歧→缩放/滚轮、配对拖拽+拖拽锁、粘滞键与中断零残键清零）尾延迟 |

### 2. CI 与 Nightly 跨平台工程护栏

- **PR / `main` CI（`.github/workflows/ci.yml`）**：
  - `checks-android`：在 Robolectric 契约单测与 Gradle `assembleDebug` 之外，使用 Android NDK `aarch64-linux-android26-clang` 同时执行 `cargo clippy --locked -p unbezel-android --target aarch64-linux-android -- -D warnings` 与 **真实 `.so` 链接验证** `cargo build --locked -p unbezel-android --target aarch64-linux-android`，并通过 `llvm-readelf -d` 校验 `libmediandk.so`、`libaaudio.so`、`libEGL.so`、`libGLESv3.so`、`libandroid.so` 符号完整链接，彻底阻断未来 NDK 链接符号回归。
  - `checks-macos`：覆盖工作区 `clippy` / 测试、`./scripts/test-ios-contract.sh` Swift 快照契约校验、`unbezel-ios` 真机与 Simulator 双目标 `clippy`（`IPHONEOS_DEPLOYMENT_TARGET=16.0`），以及完整 iOS Simulator `libunbezel_ios.a` + `UnbezelCore.xcframework` + SwiftUI Xcode 编译。
  - `verify-usp / formal`：自动执行全部 30 份 TLA+ 模型、负对照反例、19,277 条 Rust 重放与 `usp_coverage.py` 边界变更门禁。
- **Nightly 稳定性与体积极限门禁（`.github/workflows/nightly.yml`）**：
  - 持续运行 Linux/macOS ASan + TSan（含 `unbezel-mobile` 并发与生命周期隔离）、Miri UB 检查（覆盖 `unbezel-core::mobile_gesture` 与 `unbezel-mobile::projection`）、Loom 弱内存序穷举、9 目标 libFuzzer（含 `fuzz_mobile_and_space`）与双锚点性能 + 长稳 soak 门禁。
  - **Release 体积与零重依赖红线**：强制校验 `unbezel-app <= 45 MB`、`libunbezel_ios.a <= 65 MB`、`libunbezel_android.so <= 45 MB`（`arm64-v8a` release，同步经 `llvm-readelf -d` 禁止链接 `libavcodec` / `libavformat` / `libwebrtc` 等重 C 媒体库）、`unbezel-relay <= 25 MB`、`unbezel-cli <= 35 MB`。
- **静态架构不变量（`crates/unbezel-core/tests/static_invariants.rs`）**：持续锁死全仓禁用 `target-cpu=native` 与非通用 SIMD flags、`Drop` 零锁 `.unwrap()`、iOS ObjC `@autoreleasepool`/`@try`/`-fobjc-arc`、移动端 FFI `catch_unwind` 与 1:1 符号契约，以及纯核心 crate 零 `tokio`/OS/UI 分层隔离。
