package com.yomage.unbezel.ui

import android.content.ClipboardManager
import android.content.Context
import android.graphics.Bitmap
import android.os.SystemClock
import android.view.KeyEvent as AndroidKeyEvent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.focusable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.pointer.PointerEventType
import androidx.compose.ui.input.pointer.PointerType
import androidx.compose.ui.input.pointer.isBackPressed
import androidx.compose.ui.input.pointer.isForwardPressed
import androidx.compose.ui.input.pointer.isPrimaryPressed
import androidx.compose.ui.input.pointer.isSecondaryPressed
import androidx.compose.ui.input.pointer.isTertiaryPressed
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.RemoteScreenshotFrame
import com.yomage.unbezel.UnbezelNative
import com.yomage.unbezel.UnbezelState
import com.yomage.unbezel.WorkspaceShortcuts
import com.yomage.unbezel.WorkspaceSwitcherItemUi
import kotlinx.coroutines.delay
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max

/**
 * 100% Full-Screen Edge-to-Edge Immersive (`#0F131C`) UU-Style Remote Desktop Stage.
 *
 * Strictly NEVER splits top/bottom in portrait or landscape:
 * - Zero-copy `SurfaceView` + GLES3 (`AndroidGlesPresenter`) + 120 Hz `Choreographer` VSync PLL.
 * - Default mode = UU-style full-screen virtual mouse emulation (`Pointer` / `trackpad`), with
 *   1-tap switching to `DirectTouch` (`direct`), aligned 1:1 with `MobileGesture.tla`.
 * - Auto-hiding HUD (2.5 s) leaving a `48×4` top immersion handle + draggable edge-snapping UU
 *   floating ball (lighting a shield badge when privacy curtain is active).
 * - In-stream Personal Space Collaboration Capsule (send photos/files to active desktop inbox,
 *   push+paste / pull clipboard, quick Shared Coffee Table drawer without disconnecting stream).
 * - Soft-keyboard cursor focus auto-zoom (~2.0× above keyboard) + secure lock-screen unlock bar.
 */
@Composable
fun RemoteScreen(
    snapshot: MobileUiSnapshot,
    screenshot: RemoteScreenshotFrame?,
    tablePreviews: Map<String, Bitmap>,
    isTablet: Boolean,
    onSendPhotosToCurrentDesktop: (route: String) -> Unit,
    onSendFilesToCurrentDesktop: (route: String) -> Unit,
    onPickPhotosForTable: (circleId: String) -> Unit,
    onPickFilesForTable: (circleId: String) -> Unit,
    onShowMessage: (String) -> Unit,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    val density = LocalDensity.current
    val config = LocalConfiguration.current
    val haptics = LocalHapticFeedback.current

    val remote = snapshot.remote
    val stream = remote.stream
    val videoSurfaceAttached by UnbezelState.videoSurfaceAttached.collectAsState()

    // Full-screen immersion + FLAG_KEEP_SCREEN_ON
    RemoteWindowImmersionEffect()

    // Viewport zoom/pan & GPU 2.2x loupe state (1.0x..4.0x)
    var viewport by remember { mutableStateOf(ViewportTransformState()) }
    var preKeyboardViewport by remember { mutableStateOf<ViewportTransformState?>(null) }

    // Floating HUD & panels (all overlay the 100% full-screen stage; never split the screen)
    var hudVisible by remember { mutableStateOf(true) }
    var hudTouchToken by remember { mutableIntStateOf(0) }
    var showControlPanel by remember { mutableStateOf(false) }
    var showDisplayPopover by remember { mutableStateOf(false) }
    var showQualitySheet by remember { mutableStateOf(false) }
    var showQuickTableSheet by remember { mutableStateOf(false) }
    var showShortcutBar by remember { mutableStateOf(false) }
    var typing by remember { mutableStateOf(false) }
    var lockBarDismissedForLockState by remember { mutableStateOf(false) }
    var dismissedFeedbackText by remember { mutableStateOf<String?>(null) }

    // Gesture assistance toggles & monitor switch toast
    var dragLock by remember { mutableStateOf(false) }
    var loupeEnabled by remember { mutableStateOf(false) }
    var externalMouseDetected by remember { mutableStateOf(false) }
    var monitorToastText by remember { mutableStateOf<String?>(null) }
    var monitorToastSeq by remember { mutableIntStateOf(0) }

    // Sticky modifiers (aligned with MobileGesture.tla)
    var stickyCtrl by remember { mutableStateOf(false) }
    var stickyAlt by remember { mutableStateOf(false) }
    var stickyShift by remember { mutableStateOf(false) }
    var stickyMeta by remember { mutableStateOf(false) }

    // Tracked normalized cursor fallback (0..1) for PNG fallback & edge-following
    var cursorX by remember { mutableFloatStateOf(0.5f) }
    var cursorY by remember { mutableFloatStateOf(0.5f) }
    var stagePxSize by remember { mutableStateOf(IntSize.Zero) }
    var switcherHighlightIdx by remember { mutableIntStateOf(-1) }

    // Double-tap tracking across consecutive gestures
    var lastTapTimeMs by remember { mutableLongStateOf(0L) }
    var lastTapPos by remember { mutableStateOf(Offset.Zero) }

    val gestureMachine = remember { MobileGestureController(MobileGestureMode.Pointer) }
    val stageFocusRequester = remember { FocusRequester() }
    val doubleEscape = remember { RemoteInputHelpers.DoubleEscapeDetector() }
    val heldHardwareKeys = remember { mutableSetOf<String>() }

    // Default mode = Pointer ("trackpad" / UU mouse emulation); 1-tap switch to "direct"
    val trackpadMode = stream.pointerMode != "direct"
    val activeRoute = remote.viewTarget
    val routeToken = remember(remote.routeToken, activeRoute, snapshot.personal.members) {
        if (remote.routeToken != 0L) {
            remote.routeToken
        } else {
            snapshot.personal.members.firstOrNull {
                it.route != null && it.route == activeRoute
            }?.routeToken ?: 0L
        }
    }
    val activeSwitcher = snapshot.workspaceSwitcher.firstOrNull { it.active }
    val isMacTarget = activeSwitcher?.platformKind == "mac"
    val effectiveViewOnly = remote.viewOnly || remote.userViewOnly
    val displayCount = max(remote.displays.size, remote.monitorCount).coerceAtLeast(1)

    val srcWidth = when {
        stream.width > 0 -> stream.width
        remote.logicalWidth > 10f -> remote.logicalWidth.toInt()
        screenshot != null -> screenshot.bitmap.width
        else -> 1920
    }
    val srcHeight = when {
        stream.height > 0 -> stream.height
        remote.logicalHeight > 10f -> remote.logicalHeight.toInt()
        screenshot != null -> screenshot.bitmap.height
        else -> 1080
    }
    val remoteLogicalW = if (remote.logicalWidth > 10f) remote.logicalWidth else srcWidth.toFloat()
    val remoteLogicalH = if (remote.logicalHeight > 10f) remote.logicalHeight else srcHeight.toFloat()

    val displayFrame = screenshot?.takeIf { frame ->
        frame.route == activeRoute && (
            !frame.isUspLive ||
                stream.sessionId == 0L ||
                frame.sessionId == 0L ||
                frame.sessionId == stream.sessionId
            )
    }
    val confirmedPngFrame = displayFrame?.takeIf {
        !it.isUspLive &&
            remote.interactive &&
            remote.frameSeq > 0L &&
            it.frameSeq == remote.frameSeq
    }

    // FirstFrameGate: unlocks input once either zero-copy GPU surface or PNG fallback confirms frame 1.
    val canControl = RemoteInputHelpers.canControlRemote(
        activeRoute = activeRoute,
        viewOnly = effectiveViewOnly,
        interactive = remote.interactive,
        streamConnecting = stream.connecting,
        streamWaking = stream.waking,
        streamSessionId = stream.sessionId,
        frame = displayFrame,
        remoteFrameSeq = remote.frameSeq,
        videoSurfaceAttached = videoSurfaceAttached,
        streamActive = stream.active,
        remoteHasFrame = remote.hasFrame,
    )

    // Record recent desktop for Dynamic App Shortcuts & Quick Settings Tile.
    LaunchedEffect(remote.viewTargetFingerprint, remote.viewTargetLabel) {
        val fp = remote.viewTargetFingerprint
        if (!fp.isNullOrBlank()) {
            WorkspaceShortcuts.recordRecentDesktop(context, fp, remote.viewTargetLabel)
        }
    }

    // Sync gestureMachine mode & viewOnly strictly with authoritative Rust snapshot.
    LaunchedEffect(trackpadMode) {
        gestureMachine.setMode(if (trackpadMode) MobileGestureMode.Pointer else MobileGestureMode.DirectTouch)
    }
    LaunchedEffect(effectiveViewOnly) {
        gestureMachine.setViewOnly(effectiveViewOnly)
    }

    // Sync relative pointer lock automatically when Pointer mode is active & controllable
    // (and release while soft keyboard or lock-screen password bar is open, re-engaging on close).
    val lockBarVisible = remote.screenLocked && canControl && !lockBarDismissedForLockState
    LaunchedEffect(trackpadMode, canControl, routeToken, typing, lockBarVisible) {
        if (routeToken != 0L) {
            UnbezelState.setRelativeLock(
                routeToken,
                locked = trackpadMode && canControl && !typing && !lockBarVisible,
            )
        }
    }

    val bumpHudTimer: () -> Unit = {
        hudTouchToken += 1
    }

    // 2.5s auto-hide for full-screen HUD (pauses while panels, sheets, keyboard, or lock bar are open).
    LaunchedEffect(
        hudVisible,
        hudTouchToken,
        showControlPanel,
        showDisplayPopover,
        showQualitySheet,
        showQuickTableSheet,
        typing,
        lockBarVisible,
        stream.connecting,
        stream.waking,
    ) {
        if (hudVisible &&
            !showControlPanel &&
            !showDisplayPopover &&
            !showQualitySheet &&
            !showQuickTableSheet &&
            !typing &&
            !lockBarVisible &&
            !stream.connecting &&
            !stream.waking
        ) {
            delay(RemoteInputHelpers.HUD_AUTO_HIDE_MS)
            hudVisible = false
        }
    }

    // Auto-clear monitor switch toast after 1 second.
    LaunchedEffect(monitorToastSeq) {
        if (monitorToastText != null) {
            delay(1_050L)
            monitorToastText = null
        }
    }

    // Reset lock-bar dismissal when lock state toggles.
    LaunchedEffect(remote.screenLocked) {
        if (!remote.screenLocked) {
            lockBarDismissedForLockState = false
        }
    }

    val releaseStickyModifiersOnly: () -> Unit = {
        val route = activeRoute
        if (stickyCtrl) {
            stickyCtrl = false
            route?.let { UnbezelNative.nativeSendKey(it, "ControlLeft", false) }
        }
        if (stickyAlt) {
            stickyAlt = false
            route?.let { UnbezelNative.nativeSendKey(it, "AltLeft", false) }
        }
        if (stickyShift) {
            stickyShift = false
            route?.let { UnbezelNative.nativeSendKey(it, "ShiftLeft", false) }
        }
        if (stickyMeta) {
            stickyMeta = false
            route?.let { UnbezelNative.nativeSendKey(it, "MetaLeft", false) }
        }
    }

    // Zero stuck keys: unified interrupt handler strictly aligned with MobileGesture.tla.
    val interruptAndReleaseAll: (MobileGestureInterrupt) -> Unit = { reason ->
        gestureMachine.interrupt(reason)
        heldHardwareKeys.clear()
        stickyCtrl = false
        stickyAlt = false
        stickyShift = false
        stickyMeta = false
        dragLock = false
        if (viewport.magnifierActive) {
            viewport = viewport.copy(magnifierActive = false)
        }
        if (routeToken != 0L) {
            UnbezelState.setRelativeLock(routeToken, false)
        }
        UnbezelState.releaseAllRemoteInput()
    }

    val releaseAllSimple: () -> Unit = {
        interruptAndReleaseAll(MobileGestureInterrupt.AppBackground)
    }

    // Release all inputs on exit, background, eviction, viewOnly downgrade, or target switch.
    DisposableEffect(Unit) {
        onDispose {
            heldHardwareKeys.clear()
            if (routeToken != 0L) UnbezelState.setRelativeLock(routeToken, false)
            UnbezelState.releaseAllRemoteInput()
        }
    }
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_STOP) {
                interruptAndReleaseAll(MobileGestureInterrupt.AppBackground)
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    // Immediately release inputs if control is evicted by another device (`controlHolderLabel`).
    LaunchedEffect(remote.controlHolderLabel) {
        if (!remote.controlHolderLabel.isNullOrBlank()) {
            interruptAndReleaseAll(MobileGestureInterrupt.ControlEvicted)
        }
    }

    LaunchedEffect(canControl, effectiveViewOnly) {
        if (!canControl || effectiveViewOnly) {
            typing = false
            interruptAndReleaseAll(MobileGestureInterrupt.ControlEvicted)
            UnbezelNative.nativeSetRemoteControl(null, keyboardCapture = false)
        } else if (activeRoute != null) {
            UnbezelNative.nativeSetRemoteControl(activeRoute, keyboardCapture = isTablet && !typing)
        }
    }

    LaunchedEffect(activeRoute) {
        typing = false
        preKeyboardViewport = null
        viewport = ViewportTransformState()
        gestureMachine.syncZoom(1.0f)
        interruptAndReleaseAll(MobileGestureInterrupt.TargetSwitch)
        doubleEscape.reset()
        switcherHighlightIdx = -1
        if (activeRoute != null && canControl) {
            UnbezelNative.nativeSetRemoteControl(activeRoute, keyboardCapture = isTablet)
        } else {
            UnbezelNative.nativeSetRemoteControl(null, keyboardCapture = false)
        }
    }

    // Keep hardware keyboard focus on the stage when soft IME box is closed.
    LaunchedEffect(typing, activeRoute) {
        if (!typing) {
            runCatching { stageFocusRequester.requestFocus() }
        }
    }

    // Soft-keyboard focus auto-zoom (~2.0x centered on remote cursor above keyboard, restored on close).
    LaunchedEffect(typing) {
        if (typing) {
            preKeyboardViewport = viewport
            val hwCursor = UnbezelState.getLatestCursorMeta()
            val focusNx = if (hwCursor != null && remoteLogicalW > 10f) {
                (hwCursor.x / remoteLogicalW).coerceIn(0f, 1f)
            } else {
                cursorX
            }
            val focusNy = if (hwCursor != null && remoteLogicalH > 10f) {
                (hwCursor.y / remoteLogicalH).coerceIn(0f, 1f)
            } else {
                cursorY
            }
            val dstW = stagePxSize.width.coerceAtLeast(1)
            val dstH = stagePxSize.height.coerceAtLeast(1)
            viewport = RemoteInputHelpers.computeKeyboardFocusViewport(
                cursorNormX = focusNx,
                cursorNormY = focusNy,
                srcWidth = srcWidth,
                srcHeight = srcHeight,
                dstWidth = dstW,
                dstHeight = dstH,
                targetZoom = max(viewport.zoom, 2.0f),
            )
            gestureMachine.syncZoom(viewport.zoom)
        } else {
            val prev = preKeyboardViewport
            if (prev != null) {
                preKeyboardViewport = null
                viewport = prev
                gestureMachine.syncZoom(prev.zoom)
            }
        }
    }

    // Legacy PNG screenshot fallback if USP live stream cannot start.
    LaunchedEffect(activeRoute, remote.canPreview, stream.active, stream.connecting, stream.waking, remote.hasFrame, remote.isLoading) {
        if (activeRoute != null &&
            remote.canPreview &&
            !stream.active &&
            !stream.connecting &&
            !stream.waking &&
            !remote.hasFrame &&
            !remote.isLoading
        ) {
            delay(1_200L)
            val latest = UnbezelState.snapshot.value.remote
            if (latest.viewTarget == activeRoute &&
                latest.canPreview &&
                !latest.stream.active &&
                !latest.stream.connecting &&
                !latest.stream.waking &&
                !latest.hasFrame &&
                !latest.isLoading
            ) {
                MobileActions.requestScreenshot()
            }
        }
    }

    val switchToTarget: (WorkspaceSwitcherItemUi) -> Unit = { item ->
        interruptAndReleaseAll(MobileGestureInterrupt.TargetSwitch)
        MobileActions.switchWorkspaceTarget(target = item.targetKey)
    }

    val selectDisplayIndex: (Int) -> Unit = { nextIdx ->
        val safeIdx = ((nextIdx % displayCount) + displayCount) % displayCount
        showDisplayPopover = false
        interruptAndReleaseAll(MobileGestureInterrupt.TargetSwitch)
        MobileActions.startRemoteStream(
            route = activeRoute,
            mode = stream.mode,
            displayIndex = safeIdx,
        )
        val disp = remote.displays.firstOrNull { it.index == safeIdx }
        monitorToastText = disp?.name?.takeIf { it.isNotBlank() }?.let { "$it (${safeIdx + 1}/$displayCount)" }
            ?: "显示器 ${safeIdx + 1} / $displayCount"
        monitorToastSeq += 1
    }

    val cycleDisplay: (MonitorSwitchDirection) -> Unit = { dir ->
        if (displayCount > 1) {
            val delta = if (dir == MonitorSwitchDirection.Next) 1 else -1
            selectDisplayIndex(stream.displayIndex + delta)
        }
    }

    // Low-latency relative & absolute remote input dispatch helpers
    val sendRelativeDelta: (Float, Float) -> Unit = { dxPx, dyPx ->
        val route = activeRoute
        if (route != null && canControl) {
            val (rdx, rdy) = RemoteInputHelpers.scalePointerDelta(
                dxPx = dxPx,
                dyPx = dyPx,
                viewportWidthPx = stagePxSize.width.toFloat(),
                viewportHeightPx = stagePxSize.height.toFloat(),
                remoteLogicalWidth = remoteLogicalW,
                remoteLogicalHeight = remoteLogicalH,
                zoom = viewport.zoom,
            )
            if (routeToken != 0L && stream.active) {
                UnbezelState.sendPointerDelta(routeToken, rdx, rdy)
            } else {
                val (nx, ny) = RemoteInputHelpers.applyTrackpadDelta(
                    cursorX,
                    cursorY,
                    dxPx,
                    dyPx,
                    stagePxSize.width.toFloat(),
                    stagePxSize.height.toFloat(),
                )
                cursorX = nx
                cursorY = ny
                UnbezelNative.nativeSendPointerMove(route, nx, ny)
            }
            // Refresh tracked cursor norm & apply smooth edge-following pan when zoomed > 1.0x!
            val hw = UnbezelState.getLatestCursorMeta()
            val curNx = if (hw != null && remoteLogicalW > 10f) {
                (hw.x / remoteLogicalW).coerceIn(0f, 1f)
            } else {
                (cursorX + rdx / remoteLogicalW.coerceAtLeast(1f)).coerceIn(0f, 1f)
            }
            val curNy = if (hw != null && remoteLogicalH > 10f) {
                (hw.y / remoteLogicalH).coerceIn(0f, 1f)
            } else {
                (cursorY + rdy / remoteLogicalH.coerceAtLeast(1f)).coerceIn(0f, 1f)
            }
            cursorX = curNx
            cursorY = curNy
            if (viewport.isZoomed) {
                viewport = RemoteInputHelpers.followCursorAtEdge(
                    current = viewport,
                    cursorNormX = curNx,
                    cursorNormY = curNy,
                    srcWidth = srcWidth,
                    srcHeight = srcHeight,
                    dstWidth = stagePxSize.width.coerceAtLeast(1),
                    dstHeight = stagePxSize.height.coerceAtLeast(1),
                )
            }
        }
    }

    val sendRelativeButton: (Int, Boolean) -> Unit = { button, down ->
        val route = activeRoute
        if (route != null && canControl) {
            if (routeToken != 0L && stream.active) {
                UnbezelState.sendRelativeMouseButton(routeToken, button, down)
            } else {
                UnbezelNative.nativeSendMouseButton(route, cursorX, cursorY, button, down)
            }
        }
    }

    val sendRelativeClick: (Int, Int) -> Unit = { button, count ->
        val route = activeRoute
        if (route != null && canControl) {
            if (stream.active || displayFrame?.isUspLive == true) {
                repeat(count.coerceIn(1, 2)) {
                    sendRelativeButton(button, true)
                    sendRelativeButton(button, false)
                }
            } else if (confirmedPngFrame != null) {
                MobileActions.remoteClick(
                    expectedRoute = confirmedPngFrame.route,
                    frameSeq = confirmedPngFrame.frameSeq,
                    normalizedX = cursorX,
                    normalizedY = cursorY,
                    button = button,
                    count = count,
                )
            }
        }
    }

    val sendAbsoluteClick: (Float, Float, Int, Int) -> Unit = { nx, ny, button, count ->
        val route = activeRoute
        if (route != null && canControl) {
            cursorX = nx
            cursorY = ny
            if (stream.active || displayFrame?.isUspLive == true) {
                UnbezelNative.nativeSendPointerMove(route, nx, ny)
                repeat(count.coerceIn(1, 2)) {
                    UnbezelNative.nativeSendMouseButton(route, nx, ny, button, true)
                    UnbezelNative.nativeSendMouseButton(route, nx, ny, button, false)
                }
            } else if (confirmedPngFrame != null) {
                MobileActions.remoteClick(
                    expectedRoute = confirmedPngFrame.route,
                    frameSeq = confirmedPngFrame.frameSeq,
                    normalizedX = nx,
                    normalizedY = ny,
                    button = button,
                    count = count,
                )
            }
        }
    }

    val sendScroll: (Float, Float, Float, Float) -> Unit = { nx, ny, dx, dy ->
        val route = activeRoute
        if (route != null && canControl) {
            if (trackpadMode && routeToken != 0L && stream.active) {
                UnbezelState.sendRelativeScroll(routeToken, dx, dy)
            } else if (stream.active || displayFrame?.isUspLive == true) {
                UnbezelNative.nativeSendScroll(route, nx, ny, dx, dy)
            } else if (confirmedPngFrame != null) {
                MobileActions.remoteScroll(confirmedPngFrame.route, confirmedPngFrame.frameSeq, dx, dy)
            }
        }
    }

    val dispatchShortcutKey: (String) -> Unit = { key ->
        val route = activeRoute
        if (route != null && canControl) {
            val mods = buildList {
                if (stickyCtrl) add("ControlLeft")
                if (stickyAlt) add("AltLeft")
                if (stickyShift) add("ShiftLeft")
                if (stickyMeta) add("MetaLeft")
            }
            if (mods.isEmpty()) {
                UnbezelNative.nativeSendKey(route, key, true)
                UnbezelNative.nativeSendKey(route, key, false)
            } else {
                releaseStickyModifiersOnly()
                UnbezelNative.nativeSendHotkey(route, mods.joinToString(","), key)
            }
        }
    }

    val dispatchHotkey: (List<String>, String) -> Unit = { mods, key ->
        val route = activeRoute
        if (route != null && canControl) {
            releaseStickyModifiersOnly()
            UnbezelNative.nativeSendHotkey(route, mods.joinToString(","), key)
        }
    }

    val toggleStickyModifier: (String, Boolean, (Boolean) -> Unit) -> Unit = { code, current, setter ->
        val route = activeRoute
        val next = !current
        setter(next)
        gestureMachine.toggleStickyModifier(code)
        if (route != null && canControl) {
            UnbezelNative.nativeSendKey(route, code, next)
        }
    }

    val toggleKeyboard: () -> Unit = {
        interruptAndReleaseAll(MobileGestureInterrupt.KeyboardToggle)
        UnbezelNative.nativeSetRemoteControl(activeRoute.takeIf { canControl }, keyboardCapture = false)
        typing = !typing
        showControlPanel = false
        bumpHudTimer()
    }

    val pushClipboardAndPaste: () -> Unit = {
        val route = activeRoute
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val text = cm.primaryClip?.takeIf { it.itemCount > 0 }
            ?.getItemAt(0)?.coerceToText(context)?.toString().orEmpty()
        if (text.isEmpty()) {
            onShowMessage("手机剪贴板为空")
        } else {
            val pushed = runCatching { UnbezelNative.nativePushClipboard(text, manual = true) }.getOrDefault(false)
            MobileActions.reportClipboardPush(ok = pushed, charCount = if (pushed) text.length else 0)
            if (pushed && route != null && canControl) {
                val mod = if (isMacTarget) "MetaLeft" else "ControlLeft"
                UnbezelNative.nativeSendHotkey(route, mod, "KeyV")
                onShowMessage("已推送剪贴板并粘贴到桌面")
            } else {
                onShowMessage(if (pushed) "已推送手机剪贴板" else "剪贴板推送失败")
            }
        }
    }

    val submitSecureLockPassword: (String) -> Unit = { pwd ->
        val route = activeRoute
        if (route != null && canControl) {
            for (ch in pwd) {
                val mapped = RemoteInputHelpers.mapAsciiCharToKeyCode(ch)
                if (mapped != null) {
                    val (code, needsShift) = mapped
                    if (needsShift) {
                        UnbezelNative.nativeSendHotkey(route, "ShiftLeft", code)
                    } else {
                        UnbezelNative.nativeSendKey(route, code, true)
                        UnbezelNative.nativeSendKey(route, code, false)
                    }
                } else {
                    UnbezelState.sendInputText(ch.toString())
                }
            }
            UnbezelNative.nativeSendKey(route, "Enter", true)
            UnbezelNative.nativeSendKey(route, "Enter", false)
        }
    }

    val screenPosToRemoteUv: (Offset) -> Pair<Float, Float> = { pos ->
        val w = stagePxSize.width.coerceAtLeast(1)
        val h = stagePxSize.height.coerceAtLeast(1)
        val proj = RemoteInputHelpers.computeViewportProjection(
            transform = viewport,
            srcWidth = srcWidth,
            srcHeight = srcHeight,
            dstWidth = w,
            dstHeight = h,
        )
        proj.screenToSourceUvClamped(pos.x / w.toFloat(), pos.y / h.toFloat())
    }

    // ============================================================================================
    // Root 100% Full-Screen Edge-to-Edge `#0F131C` Stage (NEVER splits top/bottom!)
    // ============================================================================================
    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(StageColors.background)
            .onSizeChanged { stagePxSize = it }
            .focusRequester(stageFocusRequester)
            .focusable()
            .onPreviewKeyEvent { keyEvent ->
                val native = keyEvent.nativeKeyEvent
                val isDown = keyEvent.type == KeyEventType.KeyDown
                val isUp = keyEvent.type == KeyEventType.KeyUp
                if (!isDown && !isUp) return@onPreviewKeyEvent false

                // Option / Alt + Space: cycle workspace switcher immediately.
                if (isDown && native.keyCode == AndroidKeyEvent.KEYCODE_SPACE && native.isAltPressed) {
                    val items = snapshot.workspaceSwitcher
                    if (items.size > 1) {
                        val cur = items.indexOfFirst { it.active }.coerceAtLeast(0)
                        val nextIdx = (cur + 1) % items.size
                        switcherHighlightIdx = nextIdx
                        switchToTarget(items[nextIdx])
                        return@onPreviewKeyEvent true
                    }
                }

                // Esc × 2 within 400ms: release all input and exit viewer cleanly.
                if (isDown && native.keyCode == AndroidKeyEvent.KEYCODE_ESCAPE && native.repeatCount == 0) {
                    if (doubleEscape.onEscapePressed(SystemClock.elapsedRealtime())) {
                        interruptAndReleaseAll(MobileGestureInterrupt.AppBackground)
                        onBack()
                        return@onPreviewKeyEvent true
                    }
                }

                val canonical = RemoteInputHelpers.mapAndroidKeyCodeToCanonical(native.keyCode)
                if (canonical != null) {
                    if (isUp && heldHardwareKeys.remove(canonical)) {
                        activeRoute?.let { route ->
                            UnbezelNative.nativeSendKey(route, canonical, false)
                        }
                        return@onPreviewKeyEvent true
                    }
                    if (!typing && !lockBarVisible && canControl && activeRoute != null && isDown) {
                        heldHardwareKeys.add(canonical)
                        UnbezelNative.nativeSendKey(activeRoute, canonical, true)
                        return@onPreviewKeyEvent true
                    }
                }
                false
            },
    ) {
        // 1. Full-Screen Zero-Copy `SurfaceView` (GLES3 + AMediaCodec + 120Hz Hardware Cursor + GPU Loupe)
        ZeroCopyRemoteVideoSurface(
            modifier = Modifier.fillMaxSize(),
            viewport = viewport,
            onReleaseAllInput = releaseAllSimple,
        )

        // 2. Legacy PNG Screenshot Fallback (only shown when live USP stream is not active)
        val pngFallbackBitmap = remember(displayFrame, stream.active) {
            if (!stream.active && displayFrame != null && !displayFrame.isUspLive) {
                displayFrame.bitmap.asImageBitmap()
            } else {
                null
            }
        }
        if (pngFallbackBitmap != null) {
            Image(
                bitmap = pngFallbackBitmap,
                contentDescription = "远端静态画面",
                contentScale = ContentScale.Fit,
                modifier = Modifier
                    .fillMaxSize()
                    .graphicsLayer {
                        val z = viewport.zoom
                        scaleX = z
                        scaleY = z
                        translationX = (0.5f - viewport.panX) * size.width * (z - 1f)
                        translationY = (0.5f - viewport.panY) * size.height * (z - 1f)
                    },
            )
        }

        // 3. Full-Screen Multi-Touch UU Gesture + Hardware Mouse Passthrough Layer
        Box(
            modifier = Modifier
                .fillMaxSize()
                // Hardware mouse hover / clicks / wheel (tablets & Chromebooks; hides local synthetic dot)
                .pointerInput(activeRoute, canControl, viewport, srcWidth, srcHeight) {
                    var prevButtons = 0
                    var lastMouseNx = cursorX
                    var lastMouseNy = cursorY
                    val releaseHeldMouseButtons: () -> Unit = {
                        if (prevButtons != 0) {
                            val route = activeRoute
                            if (route != null) {
                                for (btnIdx in 0..4) {
                                    if ((prevButtons and (1 shl btnIdx)) != 0) {
                                        UnbezelNative.nativeSendMouseButton(route, lastMouseNx, lastMouseNy, btnIdx, false)
                                    }
                                }
                            }
                            prevButtons = 0
                        }
                    }
                    try {
                        awaitPointerEventScope {
                            while (true) {
                                val event = awaitPointerEvent()
                                val route = activeRoute
                                if (route == null || !canControl || size.width <= 0 || size.height <= 0) {
                                    releaseHeldMouseButtons()
                                    continue
                                }
                                val change = event.changes.firstOrNull() ?: continue
                                if (change.type != PointerType.Mouse) continue

                                externalMouseDetected = true
                                val (nx, ny) = screenPosToRemoteUv(change.position)
                                cursorX = nx
                                cursorY = ny
                                lastMouseNx = nx
                                lastMouseNy = ny

                                when (event.type) {
                                    PointerEventType.Move, PointerEventType.Enter -> {
                                        UnbezelNative.nativeSendPointerMove(route, nx, ny)
                                    }
                                    PointerEventType.Exit -> releaseHeldMouseButtons()
                                    PointerEventType.Scroll -> {
                                        val delta = change.scrollDelta
                                        if (delta != Offset.Zero) {
                                            UnbezelNative.nativeSendScroll(route, nx, ny, -delta.x * 3f, -delta.y * 3f)
                                            change.consume()
                                        }
                                    }
                                    PointerEventType.Press, PointerEventType.Release -> {
                                        val mask = (if (event.buttons.isPrimaryPressed) 1 else 0) or
                                            (if (event.buttons.isSecondaryPressed) 2 else 0) or
                                            (if (event.buttons.isTertiaryPressed) 4 else 0) or
                                            (if (event.buttons.isBackPressed) 8 else 0) or
                                            (if (event.buttons.isForwardPressed) 16 else 0)
                                        val diff = mask xor prevButtons
                                        for (btnIdx in 0..4) {
                                            val bit = 1 shl btnIdx
                                            if ((diff and bit) != 0) {
                                                val down = (mask and bit) != 0
                                                UnbezelNative.nativeSendMouseButton(route, nx, ny, btnIdx, down)
                                            }
                                        }
                                        prevButtons = mask
                                        change.consume()
                                    }
                                }
                            }
                        }
                    } finally {
                        releaseHeldMouseButtons()
                    }
                }
                // Full-screen UU Touch Gesture Engine (`Pointer` default vs `DirectTouch`, 80ms disambig)
                .pointerInput(activeRoute, canControl, trackpadMode, effectiveViewOnly, loupeEnabled, routeToken, srcWidth, srcHeight, displayCount) {
                    val threeFingerThresholdPx = with(density) { RemoteInputHelpers.THREE_FINGER_SWIPE_THRESHOLD_PX.dp.toPx() }
                    awaitEachGesture {
                        val firstDown = awaitFirstDown(requireUnconsumed = false)
                        if (firstDown.type == PointerType.Mouse) return@awaitEachGesture
                        if (size.width <= 0 || size.height <= 0) return@awaitEachGesture

                        // Dismiss floating control panel if user taps back onto the canvas
                        if (showControlPanel) showControlPanel = false
                        if (showDisplayPopover) showDisplayPopover = false

                        val downPos = firstDown.position
                        val downTime = SystemClock.elapsedRealtime()
                        val isDoubleTapHoldCandidate = trackpadMode &&
                            canControl &&
                            !effectiveViewOnly &&
                            (downTime - lastTapTimeMs) in 1L..RemoteInputHelpers.DOUBLE_TAP_WINDOW_MS &&
                            hypot((downPos.x - lastTapPos.x).toDouble(), (downPos.y - lastTapPos.y).toDouble()) < 54.0

                        var maxPointers = 1
                        var firstFingerMoved = 0f
                        var lastSinglePos = downPos
                        var primaryPointerId = firstDown.id

                        // Multi-finger tracking
                        var secondDownTimeMs = 0L
                        var secondFingerPos = Offset.Zero
                        var secondFingerMoved = 0f
                        var twoFingerDisambigStarted = false
                        var twoFingerResolvedPinch = false
                        var twoFingerResolvedScroll = false
                        var pinchStartDist = 1f
                        var pinchStartZoom = viewport.zoom
                        var lastTwoCentroid: Offset? = null
                        var comboRightClickFired = false

                        // Three-finger tracking
                        var threeFingerStartCentroid: Offset? = null
                        var threeFingerSwipeFired = false

                        // Active drag & loupe tracking
                        var leftDragActive = false
                        var directRightClickFired = false
                        var gpuLoupeActive = false

                        val startPairedLeftDrag: (Offset?) -> Unit = { absStartPos ->
                            if (!leftDragActive && canControl && !effectiveViewOnly) {
                                val actions = gestureMachine.startLeftDrag()
                                if (actions.isNotEmpty()) {
                                    leftDragActive = true
                                    if (trackpadMode) {
                                        sendRelativeButton(0, true)
                                    } else if (absStartPos != null) {
                                        val (nx, ny) = screenPosToRemoteUv(absStartPos)
                                        activeRoute?.let { r ->
                                            UnbezelNative.nativeSendPointerMove(r, nx, ny)
                                            UnbezelNative.nativeSendMouseButton(r, nx, ny, 0, true)
                                        }
                                    }
                                }
                            }
                        }

                        val endPairedLeftDrag: (Offset) -> Unit = { endPos ->
                            if (leftDragActive) {
                                leftDragActive = false
                                gestureMachine.endDrag()
                                if (trackpadMode) {
                                    sendRelativeButton(0, false)
                                } else {
                                    val (nx, ny) = screenPosToRemoteUv(endPos)
                                    activeRoute?.let { r ->
                                        UnbezelNative.nativeSendPointerMove(r, nx, ny)
                                        UnbezelNative.nativeSendMouseButton(r, nx, ny, 0, false)
                                    }
                                }
                            }
                        }

                        if (!trackpadMode && loupeEnabled && canControl && !effectiveViewOnly) {
                            val (nx, ny) = screenPosToRemoteUv(downPos)
                            gpuLoupeActive = true
                            viewport = viewport.copy(magnifierActive = true, magnifierX = nx, magnifierY = ny, magnifierZoom = 2.2f)
                        }

                        try {
                            while (true) {
                                // Time-bounded wait for stationary long-press haptic & trigger
                                // (320ms Pointer drag / 400ms DirectTouch right-click) without needing finger jitter!
                                val canAwaitLongPress = maxPointers == 1 &&
                                    canControl &&
                                    !effectiveViewOnly &&
                                    !leftDragActive &&
                                    !dragLock &&
                                    !directRightClickFired &&
                                    !gpuLoupeActive &&
                                    firstFingerMoved < 16f
                                val event = if (canAwaitLongPress) {
                                    val threshold = if (trackpadMode) {
                                        RemoteInputHelpers.POINTER_LONG_PRESS_DRAG_MS
                                    } else {
                                        RemoteInputHelpers.DIRECT_LONG_PRESS_RIGHT_CLICK_MS
                                    }
                                    val remaining = (downTime + threshold) - SystemClock.elapsedRealtime()
                                    if (remaining > 0L) {
                                        withTimeoutOrNull(remaining) { awaitPointerEvent() }
                                    } else {
                                        null
                                    }
                                } else {
                                    awaitPointerEvent()
                                }

                                if (event == null) {
                                    // Stationary long-press deadline reached cleanly!
                                    val nowHold = SystemClock.elapsedRealtime()
                                    if (trackpadMode) {
                                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                                        startPairedLeftDrag(null)
                                    } else {
                                        directRightClickFired = true
                                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                                        gestureMachine.directLongPressRightClick(nowHold - downTime)
                                        val (nx, ny) = screenPosToRemoteUv(lastSinglePos)
                                        sendAbsoluteClick(nx, ny, 1, 1)
                                        gestureMachine.gestureLift()
                                    }
                                    continue
                                }

                                val now = SystemClock.elapsedRealtime()
                                val activePointers = event.changes.filter { it.pressed }
                                if (activePointers.size > maxPointers) {
                                    maxPointers = activePointers.size
                                }

                                // ---- ALL FINGERS LIFTED ----
                                if (activePointers.isEmpty()) {
                                    val endPos = event.changes.firstOrNull()?.position ?: lastSinglePos
                                    val elapsed = now - downTime

                                    if (gpuLoupeActive) {
                                        gpuLoupeActive = false
                                        val lx = viewport.magnifierX
                                        val ly = viewport.magnifierY
                                        viewport = viewport.copy(magnifierActive = false)
                                        if (canControl && !effectiveViewOnly && !directRightClickFired) {
                                            sendAbsoluteClick(lx, ly, 0, 1)
                                        }
                                    } else if (leftDragActive) {
                                        endPairedLeftDrag(endPos)
                                    } else if (maxPointers >= 3) {
                                        if (!threeFingerSwipeFired && elapsed < 360L) {
                                            // Three-finger tap -> toggle soft keyboard!
                                            gestureMachine.threeFingerTapToggleKeyboard()
                                            toggleKeyboard()
                                        } else {
                                            gestureMachine.gestureLift()
                                        }
                                    } else if (maxPointers == 2 && !twoFingerResolvedPinch && !twoFingerResolvedScroll && !comboRightClickFired) {
                                        // Two-finger tap -> Right click!
                                        if (elapsed < 350L && canControl && !effectiveViewOnly) {
                                            gestureMachine.resolveRightClick()
                                            gestureMachine.gestureLift()
                                            if (trackpadMode) {
                                                sendRelativeClick(1, 1)
                                            } else {
                                                val (nx, ny) = screenPosToRemoteUv(downPos)
                                                sendAbsoluteClick(nx, ny, 1, 1)
                                            }
                                        } else {
                                            gestureMachine.gestureLift()
                                        }
                                    } else if (maxPointers == 1 && !directRightClickFired && firstFingerMoved < 18f && elapsed < 300L) {
                                        if (canControl && !effectiveViewOnly) {
                                            val isDouble = (now - lastTapTimeMs) in 1L..RemoteInputHelpers.DOUBLE_TAP_WINDOW_MS &&
                                                hypot((downPos.x - lastTapPos.x).toDouble(), (downPos.y - lastTapPos.y).toDouble()) < 54.0
                                            lastTapTimeMs = if (isDouble) 0L else now
                                            lastTapPos = downPos
                                            gestureMachine.tapClick(0)
                                            // Tap 1 already sent click #1 immediately for zero tap latency; on live USP
                                            // streams Tap 2 sends click #2 (forming a true OS double-click, never a triple-click!).
                                            val clickCount = if (isDouble && !stream.active && displayFrame?.isUspLive != true) 2 else 1
                                            if (trackpadMode) {
                                                sendRelativeClick(0, clickCount)
                                            } else {
                                                val (nx, ny) = screenPosToRemoteUv(downPos)
                                                sendAbsoluteClick(nx, ny, 0, clickCount)
                                            }
                                        }
                                    } else {
                                        gestureMachine.gestureLift()
                                    }
                                    break
                                }

                                // ---- THREE FINGERS: horizontal swipe -> switch monitor; tap -> soft keyboard ----
                                if (activePointers.size >= 3) {
                                    if (leftDragActive) endPairedLeftDrag(lastSinglePos)
                                    if (gpuLoupeActive) {
                                        gpuLoupeActive = false
                                        viewport = viewport.copy(magnifierActive = false)
                                    }
                                    val c = Offset(
                                        (activePointers[0].position.x + activePointers[1].position.x + activePointers[2].position.x) / 3f,
                                        (activePointers[0].position.y + activePointers[1].position.y + activePointers[2].position.y) / 3f,
                                    )
                                    val startC = threeFingerStartCentroid
                                    if (startC == null) {
                                        threeFingerStartCentroid = c
                                    } else if (!threeFingerSwipeFired) {
                                        val dx = c.x - startC.x
                                        if (abs(dx) >= threeFingerThresholdPx) {
                                            threeFingerSwipeFired = true
                                            val dir = if (dx > 0f) MonitorSwitchDirection.Next else MonitorSwitchDirection.Previous
                                            gestureMachine.threeFingerSwipeMonitor(dx)
                                            cycleDisplay(dir)
                                        }
                                    }
                                    activePointers.forEach { it.consume() }
                                    continue
                                }

                                // ---- TWO FINGERS: 80ms disambig (PinchZoom vs Scroll vs UU hold+tap RightClick) ----
                                if (activePointers.size == 2) {
                                    if (leftDragActive) endPairedLeftDrag(lastSinglePos)
                                    if (gpuLoupeActive) {
                                        gpuLoupeActive = false
                                        viewport = viewport.copy(magnifierActive = false)
                                    }
                                    val p0 = activePointers[0]
                                    val p1 = activePointers[1]
                                    val dist = hypot((p1.position.x - p0.position.x).toDouble(), (p1.position.y - p0.position.y).toDouble()).toFloat().coerceAtLeast(1f)
                                    val centroid = Offset((p0.position.x + p1.position.x) * 0.5f, (p0.position.y + p1.position.y) * 0.5f)

                                    if (!twoFingerDisambigStarted) {
                                        twoFingerDisambigStarted = true
                                        secondDownTimeMs = now
                                        val second = if (p0.id == primaryPointerId) p1 else p0
                                        secondFingerPos = second.position
                                        secondFingerMoved = 0f
                                        pinchStartDist = dist
                                        pinchStartZoom = viewport.zoom
                                        lastTwoCentroid = centroid
                                        gestureMachine.beginTwoFingerDisambig(p0.position.x, p0.position.y, p1.position.x, p1.position.y, now)
                                    } else {
                                        val second = if (p0.id == primaryPointerId) p1 else p0
                                        secondFingerMoved += hypot(
                                            (second.position.x - secondFingerPos.x).toDouble(),
                                            (second.position.y - secondFingerPos.y).toDouble(),
                                        ).toFloat()
                                        secondFingerPos = second.position

                                        if (!twoFingerResolvedPinch && !twoFingerResolvedScroll) {
                                            val actions = gestureMachine.updateTwoFingerDisambig(
                                                x1 = p0.position.x,
                                                y1 = p0.position.y,
                                                x2 = p1.position.x,
                                                y2 = p1.position.y,
                                                nowMs = now,
                                                viewportWidthPx = size.width.toFloat(),
                                                viewportHeightPx = size.height.toFloat(),
                                            )
                                            for (act in actions) {
                                                when (act) {
                                                    is MobileGestureAction.ViewportZoom -> {
                                                        twoFingerResolvedPinch = true
                                                        viewport = viewport.copy(zoom = act.zoom).clamped()
                                                    }
                                                    is MobileGestureAction.Scroll -> {
                                                        twoFingerResolvedScroll = true
                                                        val (sx, sy) = screenPosToRemoteUv(centroid)
                                                        sendScroll(sx, sy, act.dx / 22f, act.dy / 22f)
                                                    }
                                                    is MobileGestureAction.ViewportPan -> {
                                                        twoFingerResolvedScroll = true
                                                        if (viewport.isZoomed) {
                                                            viewport = viewport.copy(
                                                                panX = viewport.panX - act.dxNorm / size.width.toFloat(),
                                                                panY = viewport.panY - act.dyNorm / size.height.toFloat(),
                                                            ).clamped()
                                                        }
                                                    }
                                                    else -> Unit
                                                }
                                            }
                                        } else if (twoFingerResolvedPinch) {
                                            val nextZoom = (pinchStartZoom * (dist / pinchStartDist))
                                                .coerceIn(RemoteInputHelpers.MIN_VIEWPORT_ZOOM, RemoteInputHelpers.MAX_VIEWPORT_ZOOM)
                                            val prevC = lastTwoCentroid ?: centroid
                                            val panDx = (centroid.x - prevC.x) / size.width.toFloat()
                                            val panDy = (centroid.y - prevC.y) / size.height.toFloat()
                                            val anchorSx = (prevC.x / size.width.toFloat()).coerceIn(0f, 1f)
                                            val anchorSy = (prevC.y / size.height.toFloat()).coerceIn(0f, 1f)
                                            gestureMachine.updatePinchZoom(nextZoom, anchorSx, anchorSy)
                                            viewport = RemoteInputHelpers.computeAnchoredZoomTransform(
                                                current = viewport,
                                                nextZoom = nextZoom,
                                                anchorScreenX = anchorSx,
                                                anchorScreenY = anchorSy,
                                                panDeltaScreenX = panDx,
                                                panDeltaScreenY = panDy,
                                                srcWidth = srcWidth,
                                                srcHeight = srcHeight,
                                                dstWidth = size.width,
                                                dstHeight = size.height,
                                            )
                                        } else if (twoFingerResolvedScroll) {
                                            val prevC = lastTwoCentroid ?: centroid
                                            val dx = centroid.x - prevC.x
                                            val dy = centroid.y - prevC.y
                                            if (abs(dx) > 0.4f || abs(dy) > 0.4f) {
                                                if (effectiveViewOnly) {
                                                    if (viewport.isZoomed) {
                                                        viewport = viewport.copy(
                                                            panX = viewport.panX - dx / size.width.toFloat(),
                                                            panY = viewport.panY - dy / size.height.toFloat(),
                                                        ).clamped()
                                                    }
                                                } else if (!trackpadMode && viewport.isZoomed) {
                                                    // DirectTouch zoomed two-finger pan
                                                    viewport = viewport.copy(
                                                        panX = viewport.panX - dx / size.width.toFloat(),
                                                        panY = viewport.panY - dy / size.height.toFloat(),
                                                    ).clamped()
                                                } else {
                                                    val (sx, sy) = screenPosToRemoteUv(centroid)
                                                    sendScroll(sx, sy, dx / 20f, dy / 20f)
                                                }
                                            }
                                        }
                                        lastTwoCentroid = centroid
                                    }
                                    activePointers.forEach { it.consume() }
                                    continue
                                }

                                // ---- SINGLE FINGER ACTIVE ----
                                // Detect UU 1-finger-hold + 2nd-finger-tap right-click combo!
                                if (twoFingerDisambigStarted &&
                                    !twoFingerResolvedPinch &&
                                    !twoFingerResolvedScroll &&
                                    !comboRightClickFired &&
                                    (now - secondDownTimeMs) < 300L &&
                                    secondFingerMoved < 22f
                                ) {
                                    comboRightClickFired = true
                                    twoFingerDisambigStarted = false
                                    lastTwoCentroid = null
                                    if (canControl && !effectiveViewOnly) {
                                        haptics.performHapticFeedback(HapticFeedbackType.TextHandleMove)
                                        gestureMachine.resolveRightClick()
                                        gestureMachine.gestureLift()
                                        if (trackpadMode) {
                                            sendRelativeClick(1, 1)
                                        } else {
                                            val (nx, ny) = screenPosToRemoteUv(activePointers[0].position)
                                            sendAbsoluteClick(nx, ny, 1, 1)
                                        }
                                    }
                                    lastSinglePos = activePointers[0].position
                                    activePointers[0].consume()
                                    continue
                                }

                                if (twoFingerDisambigStarted) {
                                    // Transitioning back from 2 fingers to 1 finger after scroll/pinch: re-anchor cleanly.
                                    twoFingerDisambigStarted = false
                                    lastTwoCentroid = null
                                    lastSinglePos = activePointers[0].position
                                    primaryPointerId = activePointers[0].id
                                    activePointers[0].consume()
                                    continue
                                }

                                val p = activePointers[0]
                                val dx = p.position.x - lastSinglePos.x
                                val dy = p.position.y - lastSinglePos.y
                                val stepDist = hypot(dx.toDouble(), dy.toDouble()).toFloat()
                                firstFingerMoved += stepDist
                                lastSinglePos = p.position
                                val elapsed = now - downTime

                                if (effectiveViewOnly) {
                                    // View-only: single-finger pans zoomed viewport only (zero remote mutation).
                                    if (viewport.isZoomed && (abs(dx) > 0.3f || abs(dy) > 0.3f)) {
                                        viewport = viewport.copy(
                                            panX = viewport.panX - dx / size.width.toFloat(),
                                            panY = viewport.panY - dy / size.height.toFloat(),
                                        ).clamped()
                                    }
                                    p.consume()
                                    continue
                                }

                                if (trackpadMode) {
                                    // Pointer Mode (UU virtual mouse emulation)
                                    // 1) Double-tap second-finger hold + move -> left drag!
                                    if (isDoubleTapHoldCandidate && !leftDragActive && firstFingerMoved >= 8f) {
                                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                                        startPairedLeftDrag(null)
                                    }
                                    // 2) Long-press >= 320ms stationary -> haptic + left drag!
                                    if (!leftDragActive &&
                                        !dragLock &&
                                        firstFingerMoved < 16f &&
                                        elapsed >= RemoteInputHelpers.POINTER_LONG_PRESS_DRAG_MS
                                    ) {
                                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                                        startPairedLeftDrag(null)
                                    }
                                    if (abs(dx) > 0.15f || abs(dy) > 0.15f) {
                                        sendRelativeDelta(dx, dy)
                                    }
                                } else {
                                    // DirectTouch Mode (absolute inverse-projected coordinates)
                                    val (nx, ny) = screenPosToRemoteUv(p.position)
                                    if (gpuLoupeActive) {
                                        viewport = viewport.copy(
                                            magnifierActive = true,
                                            magnifierX = nx,
                                            magnifierY = ny,
                                            magnifierZoom = 2.2f,
                                        )
                                        activeRoute?.let { r -> UnbezelNative.nativeSendPointerMove(r, nx, ny) }
                                    } else if (!leftDragActive && !directRightClickFired && firstFingerMoved < 14f &&
                                        elapsed >= RemoteInputHelpers.DIRECT_LONG_PRESS_RIGHT_CLICK_MS
                                    ) {
                                        // Stationary >= 400ms long press -> Right-click (or activate GPU 2.2x loupe if user drags)
                                        directRightClickFired = true
                                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                                        gestureMachine.directLongPressRightClick(elapsed)
                                        sendAbsoluteClick(nx, ny, 1, 1)
                                        gestureMachine.gestureLift()
                                    } else if (directRightClickFired && stepDist > 2.5f) {
                                        // Micro-drag after long-press switches into GPU 2.2x precision loupe targeting
                                        gpuLoupeActive = true
                                        viewport = viewport.copy(
                                            magnifierActive = true,
                                            magnifierX = nx,
                                            magnifierY = ny,
                                            magnifierZoom = 2.2f,
                                        )
                                        activeRoute?.let { r -> UnbezelNative.nativeSendPointerMove(r, nx, ny) }
                                    } else if (!directRightClickFired && firstFingerMoved >= 14f) {
                                        if (!leftDragActive) {
                                            startPairedLeftDrag(downPos)
                                        }
                                        cursorX = nx
                                        cursorY = ny
                                        activeRoute?.let { r -> UnbezelNative.nativeSendPointerMove(r, nx, ny) }
                                    }
                                }
                                p.consume()
                            }
                        } finally {
                            if (gpuLoupeActive) {
                                viewport = viewport.copy(magnifierActive = false)
                            }
                            if (leftDragActive) {
                                endPairedLeftDrag(lastSinglePos)
                            }
                        }
                    }
                },
        ) {
            // Synthetic cursor dot ONLY when GPU zero-copy surface is NOT attached (PNG fallback)
            // and NO external hardware mouse is connected (zero double cursors!).
            if (!videoSurfaceAttached && !externalMouseDetected && (trackpadMode || dragLock) &&
                stagePxSize.width > 0 && stagePxSize.height > 0 && pngFallbackBitmap != null
            ) {
                val cobalt = UnbezelColors.cobalt
                Canvas(modifier = Modifier.fillMaxSize()) {
                    val proj = RemoteInputHelpers.computeViewportProjection(
                        viewport,
                        srcWidth,
                        srcHeight,
                        size.width.toInt(),
                        size.height.toInt(),
                    )
                    val (sx, sy) = proj.sourceToScreenUv(cursorX, cursorY)
                    val cx = sx * size.width
                    val cy = sy * size.height
                    drawCircle(Color.Black.copy(alpha = 0.45f), radius = 9.dp.toPx(), center = Offset(cx, cy))
                    drawCircle(if (dragLock) Color(0xFFF59E0B) else cobalt, radius = 6.5.dp.toPx(), center = Offset(cx, cy))
                    drawCircle(Color.White, radius = 2.5.dp.toPx(), center = Offset(cx, cy))
                }
            }
        }

        // 4. Empty / Disconnected / Screen-Off Stage Placeholder (only when no active stream & no PNG frame)
        val hasVisual = (stream.active && remote.hasFrame) || pngFallbackBitmap != null
        if (!hasVisual && !stream.connecting && !stream.waking) {
            Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(12.dp),
                modifier = Modifier
                    .align(Alignment.Center)
                    .padding(24.dp),
            ) {
                Icon(
                    imageVector = Icons.Rounded.DesktopWindows,
                    contentDescription = null,
                    tint = StageColors.muted,
                    modifier = Modifier.size(40.dp),
                )
                Text(
                    text = when {
                        !remote.canPreview -> "设备已断开，请返回或切换其他工作空间"
                        remote.targetScreenOff -> "远端屏幕已休眠，可点击下方按钮唤醒"
                        remote.isLoading -> "正在读取画面…"
                        stream.active -> "等待远端推送首帧画面…"
                        else -> "轻点顶部栏刷新，重新建立画面连接"
                    },
                    style = MaterialTheme.typography.bodyMedium,
                    color = StageColors.muted,
                    textAlign = TextAlign.Center,
                )
                if (remote.targetScreenOff) {
                    Button(
                        onClick = {
                            MobileActions.wakeRemoteDisplay(
                                target = activeRoute ?: remote.viewTargetFingerprint,
                                openStream = true,
                            )
                        },
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) {
                        Icon(Icons.Rounded.PowerSettingsNew, contentDescription = null, modifier = Modifier.size(18.dp))
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("唤醒远端屏幕", fontWeight = FontWeight.SemiBold)
                    }
                }
            }
        }

        // 5. Connecting / Waking Overlay (`正在接通工作区…` / `正在唤醒远端屏幕…`)
        if (stream.connecting || stream.waking) {
            Box(
                modifier = Modifier
                    .fillMaxSize()
                    .background(StageColors.background.copy(alpha = 0.86f)),
                contentAlignment = Alignment.Center,
            ) {
                Column(
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(14.dp),
                    modifier = Modifier.padding(24.dp),
                ) {
                    CircularProgressIndicator(
                        color = UnbezelColors.cobalt,
                        strokeWidth = 3.dp,
                        modifier = Modifier.size(36.dp),
                    )
                    Text(
                        text = stream.transitionLabel.ifBlank {
                            if (stream.waking) "正在唤醒远端屏幕…" else "正在接通工作区…"
                        },
                        style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                        color = StageColors.text,
                    )
                    OutlinedButton(
                        onClick = {
                            interruptAndReleaseAll(MobileGestureInterrupt.AppBackground)
                            onBack()
                        },
                        shape = RoundedCornerShape(10.dp),
                        border = BorderStroke(1.dp, StageColors.controlBorder),
                        colors = ButtonDefaults.outlinedButtonColors(contentColor = StageColors.text),
                        modifier = Modifier.heightIn(min = 46.dp),
                    ) {
                        Text("取消")
                    }
                }
            }
        }

        // 6. Top Immersion Handle (when HUD hidden) OR Floating Top HUD (auto-hides after 2.5s)
        if (!hudVisible) {
            TopImmersionHandle(
                modifier = Modifier.align(Alignment.TopCenter),
                onExpand = {
                    hudVisible = true
                    bumpHudTimer()
                },
            )
        }
        AnimatedVisibility(
            visible = hudVisible,
            enter = slideInVertically { -it } + fadeIn(),
            exit = slideOutVertically { -it } + fadeOut(),
            modifier = Modifier.align(Alignment.TopCenter),
        ) {
            RemoteTopHudOverlay(
                snapshot = snapshot,
                canControl = canControl,
                videoSurfaceAttached = videoSurfaceAttached,
                switcherHighlightIdx = switcherHighlightIdx,
                onBack = {
                    interruptAndReleaseAll(MobileGestureInterrupt.AppBackground)
                    onBack()
                },
                onSwitchTarget = {
                    bumpHudTimer()
                    switchToTarget(it)
                },
                onOpenDisplays = {
                    bumpHudTimer()
                    showDisplayPopover = !showDisplayPopover
                },
                onOpenQualitySheet = {
                    bumpHudTimer()
                    showQualitySheet = true
                },
                onToggleAudio = {
                    bumpHudTimer()
                    MobileActions.setRemoteAudioMuted(!stream.audioMuted)
                },
                onWakeScreen = {
                    bumpHudTimer()
                    MobileActions.wakeRemoteDisplay(
                        target = activeRoute ?: remote.viewTargetFingerprint,
                        openStream = true,
                    )
                },
                onRefresh = {
                    bumpHudTimer()
                    if (stream.active) {
                        MobileActions.startRemoteStream(
                            route = activeRoute,
                            mode = stream.mode,
                            displayIndex = stream.displayIndex,
                        )
                    } else {
                        MobileActions.requestScreenshot()
                    }
                },
                onCollapseHud = { hudVisible = false },
            )
        }

        // 7. Mini 2D Multi-Display Spatial Popover (anchored below top HUD when `屏 1/2` tapped)
        AnimatedVisibility(
            visible = showDisplayPopover && displayCount > 1,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier
                .align(Alignment.TopCenter)
                .padding(top = if (snapshot.workspaceSwitcher.size > 1) 104.dp else 64.dp, start = 14.dp, end = 14.dp),
        ) {
            Surface(
                color = Color(0xFF141A26).copy(alpha = 0.96f),
                border = BorderStroke(1.dp, StageColors.controlBorder),
                shape = RoundedCornerShape(16.dp),
                shadowElevation = 10.dp,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = "切换远端显示器",
                        style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = StageColors.text,
                    )
                    MiniMultiDisplayMap(
                        displays = remote.displays,
                        monitorCount = displayCount,
                        activeDisplayIndex = stream.displayIndex,
                        darkSurface = true,
                        onSelectDisplay = selectDisplayIndex,
                    )
                }
            }
        }

        // 8. Input Elevation Feedback / Control Preemption Amber Banner
        val bannerText = when {
            !remote.inputFeedback.isNullOrBlank() && remote.inputFeedback != dismissedFeedbackText -> remote.inputFeedback
            !remote.error.isNullOrBlank() -> remote.error
            else -> null
        }
        if (bannerText != null && !stream.connecting && !stream.waking) {
            RemoteWarningBanner(
                text = bannerText,
                modifier = Modifier
                    .align(Alignment.TopCenter)
                    .padding(top = if (hudVisible) 108.dp else 28.dp),
                onDismiss = { dismissedFeedbackText = remote.inputFeedback },
            )
        }

        // 9. 1-Second Lightweight Monitor-Switch Toast Pill
        AnimatedVisibility(
            visible = monitorToastText != null,
            enter = fadeIn(),
            exit = fadeOut(),
            modifier = Modifier.align(Alignment.Center),
        ) {
            Surface(
                shape = RoundedCornerShape(20.dp),
                color = Color(0xFF0F131C).copy(alpha = 0.88f),
                border = BorderStroke(1.dp, UnbezelColors.cobalt),
            ) {
                Text(
                    text = monitorToastText.orEmpty(),
                    style = MaterialTheme.typography.labelLarge.copy(fontWeight = FontWeight.SemiBold),
                    color = Color.White,
                    modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
                )
            }
        }

        // 10. UU-Style Draggable Edge-Snapping Floating Ball (always reachable on edge!)
        if (stagePxSize.width > 0 && stagePxSize.height > 0 && !stream.connecting && !stream.waking) {
            DraggableFloatingBall(
                containerSize = stagePxSize,
                trackpadMode = trackpadMode,
                privacyCurtainActive = remote.privacyCurtainActive,
                dragLockActive = dragLock,
                viewOnly = effectiveViewOnly,
                panelOpen = showControlPanel,
                onTogglePanel = {
                    showControlPanel = !showControlPanel
                    if (showControlPanel) {
                        hudVisible = true
                        bumpHudTimer()
                    }
                },
            )
        }

        // 11. Bottom Floating Stack (Personal Space Panel / Shortcut Bar / IME Bar / Secure Lock Bar)
        Column(
            modifier = Modifier
                .align(Alignment.BottomCenter)
                .fillMaxWidth()
                .imePadding(),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            AnimatedVisibility(
                visible = showControlPanel,
                enter = slideInVertically { it } + fadeIn(),
                exit = slideOutVertically { it } + fadeOut(),
            ) {
                PersonalSpaceControlPanel(
                    snapshot = snapshot,
                    canControl = canControl,
                    trackpadMode = trackpadMode,
                    effectiveViewOnly = effectiveViewOnly,
                    dragLock = dragLock,
                    loupeEnabled = loupeEnabled,
                    showShortcutBar = showShortcutBar,
                    typing = typing,
                    isZoomed = viewport.isZoomed,
                    zoomLevel = viewport.zoom,
                    onTogglePointerMode = {
                        interruptAndReleaseAll(MobileGestureInterrupt.SwitchMode)
                        val next = if (trackpadMode) "direct" else "trackpad"
                        MobileActions.setPointerMode(next)
                        bumpHudTimer()
                    },
                    onToggleViewOnly = {
                        val nextVo = !effectiveViewOnly
                        if (nextVo) interruptAndReleaseAll(MobileGestureInterrupt.ControlEvicted)
                        MobileActions.setRemoteViewOnly(nextVo)
                        bumpHudTimer()
                    },
                    onToggleAudio = {
                        MobileActions.setRemoteAudioMuted(!stream.audioMuted)
                        bumpHudTimer()
                    },
                    onToggleKeyboard = toggleKeyboard,
                    onToggleShortcutBar = {
                        showShortcutBar = !showShortcutBar
                        bumpHudTimer()
                    },
                    onToggleDragLock = {
                        val next = !dragLock
                        dragLock = next
                        if (next) {
                            gestureMachine.startLeftDrag()
                            gestureMachine.lockDrag()
                            sendRelativeButton(0, true)
                        } else {
                            gestureMachine.endDrag()
                            sendRelativeButton(0, false)
                        }
                        bumpHudTimer()
                    },
                    onToggleLoupe = {
                        loupeEnabled = !loupeEnabled
                        if (!loupeEnabled && viewport.magnifierActive) {
                            viewport = viewport.copy(magnifierActive = false)
                        }
                        bumpHudTimer()
                    },
                    onResetZoom = {
                        viewport = ViewportTransformState()
                        gestureMachine.syncZoom(1.0f)
                        bumpHudTimer()
                    },
                    onSendPhotosToDesktop = {
                        val route = activeRoute ?: return@PersonalSpaceControlPanel
                        showControlPanel = false
                        onSendPhotosToCurrentDesktop(route)
                    },
                    onSendFilesToDesktop = {
                        val route = activeRoute ?: return@PersonalSpaceControlPanel
                        showControlPanel = false
                        onSendFilesToCurrentDesktop(route)
                    },
                    onPushClipboardAndPaste = {
                        showControlPanel = false
                        pushClipboardAndPaste()
                    },
                    onPullDesktopClipboard = {
                        showControlPanel = false
                        MobileActions.pullClipboard()
                        onShowMessage("正在拉取桌面剪贴板…")
                    },
                    onOpenQuickCoffeeTable = {
                        showControlPanel = false
                        MobileActions.tableRefresh()
                        showQuickTableSheet = true
                    },
                    onOpenQualitySheet = {
                        showControlPanel = false
                        showQualitySheet = true
                    },
                    onDismiss = { showControlPanel = false },
                )
            }

            if (showShortcutBar && !effectiveViewOnly) {
                RemoteShortcutBar(
                    enabled = canControl,
                    isMacTarget = isMacTarget,
                    stickyCtrl = stickyCtrl,
                    stickyAlt = stickyAlt,
                    stickyShift = stickyShift,
                    stickyMeta = stickyMeta,
                    onKey = dispatchShortcutKey,
                    onHotkey = dispatchHotkey,
                    onToggleCtrl = { toggleStickyModifier("ControlLeft", stickyCtrl) { stickyCtrl = it } },
                    onToggleAlt = { toggleStickyModifier("AltLeft", stickyAlt) { stickyAlt = it } },
                    onToggleShift = { toggleStickyModifier("ShiftLeft", stickyShift) { stickyShift = it } },
                    onToggleMeta = { toggleStickyModifier("MetaLeft", stickyMeta) { stickyMeta = it } },
                    onReleaseAll = { interruptAndReleaseAll(MobileGestureInterrupt.AppBackground) },
                )
            }

            if (typing && !effectiveViewOnly) {
                RemoteImeInputBar(
                    enabled = canControl,
                    onSendText = { payload ->
                        if (stream.active) {
                            UnbezelState.sendInputText(payload)
                        } else if (confirmedPngFrame != null) {
                            MobileActions.remoteTypeText(confirmedPngFrame.route, confirmedPngFrame.frameSeq, payload)
                        } else {
                            MobileActions.sendRemoteInputText(payload)
                        }
                    },
                    onSendBackspace = {
                        activeRoute?.let { r ->
                            UnbezelNative.nativeSendKey(r, "Backspace", true)
                            UnbezelNative.nativeSendKey(r, "Backspace", false)
                        }
                    },
                    onSendEnter = {
                        activeRoute?.let { r ->
                            UnbezelNative.nativeSendKey(r, "Enter", true)
                            UnbezelNative.nativeSendKey(r, "Enter", false)
                        }
                    },
                    onClose = { typing = false },
                )
            }

            if (lockBarVisible && !typing) {
                SecureLockScreenBar(
                    isMacTarget = isMacTarget,
                    enabled = canControl,
                    onSubmitKeyByKey = submitSecureLockPassword,
                    onSendBackspace = {
                        activeRoute?.let { r ->
                            UnbezelNative.nativeSendKey(r, "Backspace", true)
                            UnbezelNative.nativeSendKey(r, "Backspace", false)
                        }
                    },
                    onSendEnter = {
                        activeRoute?.let { r ->
                            UnbezelNative.nativeSendKey(r, "Enter", true)
                            UnbezelNative.nativeSendKey(r, "Enter", false)
                        }
                    },
                    onSendWindowsSas = {
                        dispatchHotkey(listOf("ControlLeft", "AltLeft"), "Delete")
                    },
                    onDismiss = { lockBarDismissedForLockState = true },
                )
            }
        }
    }

    // 12. Security & Quality Bottom Sheet
    if (showQualitySheet) {
        RemoteQualityAndSecuritySheet(
            remote = remote,
            isTablet = isTablet,
            videoSurfaceAttached = videoSurfaceAttached,
            viewportWidthDp = config.screenWidthDp,
            viewportHeightDp = config.screenHeightDp,
            density = density.density,
            onSelectDisplay = { idx ->
                showQualitySheet = false
                selectDisplayIndex(idx)
            },
            onDismiss = { showQualitySheet = false },
        )
    }

    // 13. In-Stream Lightweight Shared Coffee Table Drawer
    if (showQuickTableSheet) {
        InStreamCoffeeTableSheet(
            table = snapshot.table,
            previews = tablePreviews,
            onPickPhotosForTable = { circleId ->
                showQuickTableSheet = false
                onPickPhotosForTable(circleId)
            },
            onPickFilesForTable = { circleId ->
                showQuickTableSheet = false
                onPickFilesForTable(circleId)
            },
            onDismiss = { showQuickTableSheet = false },
        )
    }
}
