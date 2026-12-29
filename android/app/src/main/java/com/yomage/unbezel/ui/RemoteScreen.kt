package com.yomage.unbezel.ui

import android.graphics.Bitmap
import android.os.SystemClock
import android.view.KeyEvent as AndroidKeyEvent
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.focusable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.automirrored.rounded.VolumeOff
import androidx.compose.material.icons.automirrored.rounded.VolumeUp
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.Mouse
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.TouchApp
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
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
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.RemoteScreenshotFrame
import com.yomage.unbezel.UnbezelNative
import com.yomage.unbezel.WorkspaceSwitcherItemUi
import kotlinx.coroutines.delay
import kotlin.math.hypot
import kotlin.math.roundToInt

/**
 * Full-screen unified remote workspace viewer supporting live USP streaming (with automatic PNG
 * fallback), instant top `工作区切换条`, phone `直接触控` / `虚拟触控板` + `精准放大镜` +
 * collapsible `快捷键栏`, and tablet external hardware keyboard & mouse/trackpad passthrough.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun RemoteScreen(
    snapshot: MobileUiSnapshot,
    screenshot: RemoteScreenshotFrame?,
    isTablet: Boolean,
    onBack: () -> Unit,
) {
    val remote = snapshot.remote
    val stream = remote.stream
    val lifecycleOwner = LocalLifecycleOwner.current
    val density = LocalDensity.current
    val config = LocalConfiguration.current

    var rightClickMode by remember { mutableStateOf(false) }
    var dragLock by remember { mutableStateOf(false) }
    var loupeEnabled by remember { mutableStateOf(false) }
    var loupeActive by remember { mutableStateOf(false) }
    var loupeNormX by remember { mutableFloatStateOf(0.5f) }
    var loupeNormY by remember { mutableFloatStateOf(0.5f) }
    var showShortcutBar by remember { mutableStateOf(false) }
    var showQualitySheet by remember { mutableStateOf(false) }
    var typing by remember { mutableStateOf(false) }
    var textInput by remember { mutableStateOf("") }

    // Sticky modifiers held in shortcut bar.
    var stickyCtrl by remember { mutableStateOf(false) }
    var stickyAlt by remember { mutableStateOf(false) }
    var stickyMeta by remember { mutableStateOf(false) }

    // Trackpad virtual cursor normalized coordinates (0..1).
    var cursorX by remember { mutableFloatStateOf(0.5f) }
    var cursorY by remember { mutableFloatStateOf(0.5f) }
    var canvasPxSize by remember { mutableStateOf(IntSize.Zero) }
    var stagePxSize by remember { mutableStateOf(IntSize.Zero) }

    val stageFocusRequester = remember { FocusRequester() }
    val doubleEscape = remember { RemoteInputHelpers.DoubleEscapeDetector() }
    val heldHardwareKeys = remember { mutableSetOf<String>() }
    var switcherHighlightIdx by remember { mutableIntStateOf(-1) }

    val trackpadMode = stream.pointerMode == "trackpad"
    val activeRoute = remote.viewTarget
    val activeSwitcher = snapshot.workspaceSwitcher.firstOrNull { it.active }
    val isMacTarget = activeSwitcher?.platformKind == "mac"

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
    // Lock interactive input until at least one confirmed frame for the current route/session arrives.
    val canControl = RemoteInputHelpers.canControlRemote(
        activeRoute = activeRoute,
        viewOnly = remote.viewOnly,
        interactive = remote.interactive,
        streamConnecting = stream.connecting,
        streamWaking = stream.waking,
        streamSessionId = stream.sessionId,
        frame = displayFrame,
        remoteFrameSeq = remote.frameSeq,
    )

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
        if (stickyMeta) {
            stickyMeta = false
            route?.let { UnbezelNative.nativeSendKey(it, "MetaLeft", false) }
        }
    }

    val releaseHeldKeysAndStickyModifiers: () -> Unit = {
        val route = activeRoute
        if (heldHardwareKeys.isNotEmpty()) {
            val keys = heldHardwareKeys.toList()
            heldHardwareKeys.clear()
            if (route != null) {
                for (code in keys) {
                    UnbezelNative.nativeSendKey(route, code, false)
                }
            }
        }
        releaseStickyModifiersOnly()
    }

    val releaseAllAndClearModifiers: () -> Unit = {
        heldHardwareKeys.clear()
        stickyCtrl = false
        stickyAlt = false
        stickyMeta = false
        dragLock = false
        loupeActive = false
        UnbezelNative.nativeReleaseAllInput()
    }

    // Zero stuck keys: unconditionally release held keys/buttons on exit or app background.
    DisposableEffect(Unit) {
        onDispose {
            heldHardwareKeys.clear()
            UnbezelNative.nativeReleaseAllInput()
        }
    }
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_STOP) {
                releaseAllAndClearModifiers()
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    // Keep hardware keyboard focus on the viewer canvas whenever IME text box is closed.
    LaunchedEffect(typing, activeRoute) {
        if (!typing) {
            runCatching { stageFocusRequester.requestFocus() }
        }
    }

    // Release active drag-lock LMB immediately when switching out of virtual trackpad mode.
    LaunchedEffect(trackpadMode) {
        if (!trackpadMode && dragLock) {
            activeRoute?.let { route ->
                UnbezelNative.nativeSendMouseButton(route, cursorX, cursorY, 0, false)
            }
            dragLock = false
        }
    }

    // Immediately release all input whenever control is revoked or downgraded to view-only.
    LaunchedEffect(canControl, remote.viewOnly) {
        if (!canControl || remote.viewOnly) {
            typing = false
            releaseAllAndClearModifiers()
            UnbezelNative.nativeSetRemoteControl(null, keyboardCapture = false)
        } else if (activeRoute != null) {
            UnbezelNative.nativeSetRemoteControl(activeRoute, keyboardCapture = isTablet && !typing)
        }
    }

    // Reset transient UI state when switching targets.
    LaunchedEffect(activeRoute) {
        textInput = ""
        typing = false
        releaseAllAndClearModifiers()
        doubleEscape.reset()
        switcherHighlightIdx = -1
        if (activeRoute != null && canControl) {
            UnbezelNative.nativeSetRemoteControl(activeRoute, keyboardCapture = isTablet)
        } else {
            UnbezelNative.nativeSetRemoteControl(null, keyboardCapture = false)
        }
    }

    // Automatic PNG screenshot fallback for legacy peers or when USP stream fails to start.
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
            val latest = snapshot.remote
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
        releaseAllAndClearModifiers()
        MobileActions.switchWorkspaceTarget(target = item.targetKey)
    }

    val sendClickAt: (Float, Float, Int, Int) -> Unit = { nx, ny, button, count ->
        val route = activeRoute
        if (route != null && canControl) {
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

    val sendScrollAt: (Float, Float, Float, Float) -> Unit = { nx, ny, dx, dy ->
        val route = activeRoute
        if (route != null && canControl) {
            if (stream.active || displayFrame?.isUspLive == true) {
                UnbezelNative.nativeSendScroll(route, nx, ny, dx, dy)
            } else if (confirmedPngFrame != null) {
                MobileActions.remoteScroll(confirmedPngFrame.route, confirmedPngFrame.frameSeq, dx, dy)
            }
        }
    }

    val sendText: () -> Unit = {
        val route = activeRoute
        if (route != null && textInput.isNotEmpty() && canControl) {
            val payload = textInput
            textInput = ""
            val seq = confirmedPngFrame?.frameSeq ?: remote.frameSeq.coerceAtLeast(1L)
            MobileActions.remoteTypeText(route, seq, payload)
        }
    }

    val dispatchShortcutKey: (String) -> Unit = { key ->
        val route = activeRoute
        if (route != null && canControl) {
            val mods = buildList {
                if (stickyCtrl) add("ControlLeft")
                if (stickyAlt) add("AltLeft")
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
        if (route != null && canControl) {
            UnbezelNative.nativeSendKey(route, code, next)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(StageColors.background)
            .statusBarsPadding()
            .navigationBarsPadding()
            .imePadding()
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
                        releaseAllAndClearModifiers()
                        onBack()
                        return@onPreviewKeyEvent true
                    }
                }

                // Forward physical hardware keyboard events when IME text box is closed,
                // while always letting KeyUp release any key tracked in heldHardwareKeys.
                val canonical = RemoteInputHelpers.mapAndroidKeyCodeToCanonical(native.keyCode)
                if (canonical != null) {
                    if (isUp && heldHardwareKeys.remove(canonical)) {
                        activeRoute?.let { route ->
                            UnbezelNative.nativeSendKey(route, canonical, false)
                        }
                        return@onPreviewKeyEvent true
                    }
                    if (!typing && canControl && activeRoute != null && isDown) {
                        heldHardwareKeys.add(canonical)
                        UnbezelNative.nativeSendKey(activeRoute, canonical, true)
                        return@onPreviewKeyEvent true
                    }
                }
                false
            },
    ) {
        // 1. Top Workspace Switcher Strip (`工作区切换条`)
        if (snapshot.workspaceSwitcher.isNotEmpty()) {
            WorkspaceSwitcherStrip(
                items = snapshot.workspaceSwitcher,
                highlightIndex = switcherHighlightIdx,
                onSelect = switchToTarget,
            )
        }

        // 2. Viewer Header Bar
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 52.dp)
                .padding(horizontal = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            IconButton(
                onClick = {
                    releaseAllAndClearModifiers()
                    onBack()
                },
            ) {
                Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回", tint = StageColors.text)
            }
            Column(modifier = Modifier.weight(1f).padding(horizontal = 4.dp)) {
                Text(
                    text = if (remote.canPreview || stream.connecting || stream.waking) remote.viewTargetLabel else "工作空间画面",
                    style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                    color = StageColors.text,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = when {
                        stream.connecting || stream.waking -> stream.transitionLabel.ifBlank {
                            if (stream.waking) "正在唤醒远端屏幕…" else "正在接通工作区…"
                        }
                        !remote.canPreview -> "设备已断开"
                        else -> remote.controlStatusLabel.ifBlank { if (canControl) "可控制" else "仅查看" }
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color = when {
                        stream.connecting || stream.waking -> Color(0xFF93C5FD)
                        canControl -> StageColors.ok
                        else -> StageColors.muted
                    },
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }

            // Telemetry pill (fps · ms) opening quality / `适配本屏尺寸` sheet
            val telemetryText = when {
                stream.active && stream.fps > 0.5f -> {
                    val fps = stream.fps.roundToInt()
                    val rtt = stream.rttMs.roundToInt()
                    if (rtt > 0) "${fps}fps · ${rtt}ms" else "${fps}fps"
                }
                stream.active -> "实时流"
                displayFrame != null -> "静态帧"
                else -> "画质"
            }
            Surface(
                shape = RoundedCornerShape(16.dp),
                color = StageColors.control,
                border = BorderStroke(1.dp, StageColors.controlBorder),
                modifier = Modifier
                    .padding(end = 4.dp)
                    .heightIn(min = 36.dp)
                    .clip(RoundedCornerShape(16.dp))
                    .clickable { showQualitySheet = true },
            ) {
                Row(
                    modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Text(
                        text = telemetryText,
                        style = MaterialTheme.typography.labelSmall.copy(
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.SemiBold,
                        ),
                        color = StageColors.text,
                    )
                    Icon(
                        imageVector = Icons.Rounded.Tune,
                        contentDescription = "画质与屏幕适配",
                        tint = StageColors.muted,
                        modifier = Modifier.size(14.dp),
                    )
                }
            }

            if (remote.targetScreenOff) {
                IconButton(
                    onClick = {
                        MobileActions.wakeRemoteDisplay(
                            target = activeRoute ?: remote.viewTargetFingerprint,
                            openStream = true,
                        )
                    },
                ) {
                    Icon(
                        imageVector = Icons.Rounded.PowerSettingsNew,
                        contentDescription = "唤醒远端屏幕",
                        tint = StageColors.warn,
                    )
                }
            }

            if (stream.active) {
                IconButton(
                    onClick = { MobileActions.setStreamAudioMuted(!stream.audioMuted) },
                    enabled = stream.audioSupported,
                ) {
                    val mutedOrUnsupported = !stream.audioSupported || stream.audioMuted
                    Icon(
                        imageVector = if (mutedOrUnsupported) Icons.AutoMirrored.Rounded.VolumeOff else Icons.AutoMirrored.Rounded.VolumeUp,
                        contentDescription = when {
                            !stream.audioSupported -> "移动端暂不支持远端音频"
                            stream.audioMuted -> "取消静音"
                            else -> "静音"
                        },
                        tint = if (mutedOrUnsupported) StageColors.muted.copy(alpha = if (stream.audioSupported) 1f else 0.45f) else StageColors.text,
                    )
                }
            }

            IconButton(
                onClick = {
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
                enabled = remote.canPreview && !remote.isLoading,
            ) {
                if (remote.isLoading) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(18.dp),
                        strokeWidth = 2.dp,
                        color = StageColors.text,
                    )
                } else {
                    Icon(
                        imageVector = Icons.Rounded.Refresh,
                        contentDescription = "刷新画面",
                        tint = if (remote.canPreview) StageColors.text else StageColors.muted,
                    )
                }
            }
        }

        // 3. Remote Video / Screenshot Stage
        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
                .onSizeChanged { stagePxSize = it }
                .padding(horizontal = 8.dp),
            contentAlignment = Alignment.Center,
        ) {
            val imageBitmap = remember(displayFrame) { displayFrame?.bitmap?.asImageBitmap() }
            if (imageBitmap != null) {
                Box(
                    modifier = Modifier
                        .aspectRatio(imageBitmap.width.toFloat() / imageBitmap.height.coerceAtLeast(1))
                        .clip(RoundedCornerShape(8.dp))
                        .onSizeChanged { canvasPxSize = it }
                        // Hardware Mouse hover / buttons / wheel scroll (tablets & Chromebooks)
                        .pointerInput(activeRoute, canControl) {
                            var prevButtons = 0
                            var lastMouseX = cursorX
                            var lastMouseY = cursorY
                            val releaseHeldMouseButtons: () -> Unit = {
                                if (prevButtons != 0) {
                                    val route = activeRoute
                                    if (route != null) {
                                        for (btnIdx in 0..4) {
                                            if ((prevButtons and (1 shl btnIdx)) != 0) {
                                                UnbezelNative.nativeSendMouseButton(route, lastMouseX, lastMouseY, btnIdx, false)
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

                                        val nx = (change.position.x / size.width.toFloat()).coerceIn(0f, 1f)
                                        val ny = (change.position.y / size.height.toFloat()).coerceIn(0f, 1f)
                                        cursorX = nx
                                        cursorY = ny
                                        lastMouseX = nx
                                        lastMouseY = ny

                                        when (event.type) {
                                            PointerEventType.Move, PointerEventType.Enter -> {
                                                UnbezelNative.nativeSendPointerMove(route, nx, ny)
                                            }
                                            PointerEventType.Exit -> {
                                                releaseHeldMouseButtons()
                                            }
                                            PointerEventType.Scroll -> {
                                                val delta = change.scrollDelta
                                                if (delta != Offset.Zero) {
                                                    UnbezelNative.nativeSendScroll(
                                                        route,
                                                        nx,
                                                        ny,
                                                        -delta.x * 3f,
                                                        -delta.y * 3f,
                                                    )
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
                        // Touch gestures: Direct Touch (`直接触控`, with press-move-release drag) vs Virtual Trackpad (`虚拟触控板`) + Precision Loupe (`精准放大镜`)
                        .pointerInput(activeRoute, canControl, trackpadMode, rightClickMode, loupeEnabled, dragLock, confirmedPngFrame) {
                            awaitEachGesture {
                                val firstDown = awaitFirstDown(requireUnconsumed = false)
                                if (firstDown.type == PointerType.Mouse) return@awaitEachGesture
                                val route = activeRoute ?: return@awaitEachGesture
                                if (!canControl || size.width <= 0 || size.height <= 0) return@awaitEachGesture

                                val downPos = firstDown.position
                                val downTime = SystemClock.elapsedRealtime()
                                var maxPointers = 1
                                var movedDistance = 0f
                                var lastSinglePos = downPos
                                var lastTwoFingerMid: Offset? = null
                                var longPressLoupeStarted = false
                                var directDragButtonDown: Int? = null
                                val releaseDirectDrag: (Float, Float) -> Unit = { rx, ry ->
                                    val btn = directDragButtonDown
                                    if (btn != null) {
                                        directDragButtonDown = null
                                        UnbezelNative.nativeSendMouseButton(route, rx, ry, btn, false)
                                    }
                                }

                                if (loupeEnabled && !trackpadMode) {
                                    loupeNormX = (downPos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                    loupeNormY = (downPos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                    loupeActive = true
                                }

                                try {
                                    while (true) {
                                        val event = awaitPointerEvent()
                                        val activePointers = event.changes.filter { it.pressed }
                                        if (activePointers.size > maxPointers) {
                                            maxPointers = activePointers.size
                                        }
                                        if (activePointers.isEmpty()) {
                                            val endPos = event.changes.firstOrNull()?.position ?: lastSinglePos
                                            val endNx = (endPos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                            val endNy = (endPos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                            val elapsed = SystemClock.elapsedRealtime() - downTime
                                            if (directDragButtonDown != null) {
                                                UnbezelNative.nativeSendPointerMove(route, endNx, endNy)
                                                releaseDirectDrag(endNx, endNy)
                                            } else if (longPressLoupeStarted || (loupeEnabled && !trackpadMode)) {
                                                loupeActive = false
                                                sendClickAt(loupeNormX, loupeNormY, if (rightClickMode) 1 else 0, 1)
                                            } else if (maxPointers >= 2 && movedDistance < 24f && elapsed < 360L) {
                                                // Two-finger tap => Right click
                                                val tx = if (trackpadMode) cursorX else (downPos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                val ty = if (trackpadMode) cursorY else (downPos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                sendClickAt(tx, ty, 1, 1)
                                            } else if (maxPointers == 1 && movedDistance < 18f && elapsed < 350L) {
                                                // Single tap => Left click (or right click when toggle active)
                                                val tx = if (trackpadMode) cursorX else (downPos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                val ty = if (trackpadMode) cursorY else (downPos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                sendClickAt(tx, ty, if (rightClickMode) 1 else 0, 1)
                                            }
                                            break
                                        }

                                        if (activePointers.size >= 2) {
                                            loupeActive = false
                                            if (directDragButtonDown != null) {
                                                val curNx = (lastSinglePos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                val curNy = (lastSinglePos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                releaseDirectDrag(curNx, curNy)
                                            }
                                            val mid = Offset(
                                                (activePointers[0].position.x + activePointers[1].position.x) / 2f,
                                                (activePointers[0].position.y + activePointers[1].position.y) / 2f,
                                            )
                                            val prev = lastTwoFingerMid
                                            if (prev != null) {
                                                val dx = mid.x - prev.x
                                                val dy = mid.y - prev.y
                                                movedDistance += hypot(dx.toDouble(), dy.toDouble()).toFloat()
                                                if (kotlin.math.abs(dx) > 0.5f || kotlin.math.abs(dy) > 0.5f) {
                                                    val sx = if (trackpadMode) cursorX else (mid.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                    val sy = if (trackpadMode) cursorY else (mid.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                    sendScrollAt(sx, sy, dx / 22f, dy / 22f)
                                                }
                                            }
                                            lastTwoFingerMid = mid
                                            activePointers.forEach { it.consume() }
                                        } else {
                                            lastTwoFingerMid = null
                                            val p = activePointers[0]
                                            val dx = p.position.x - lastSinglePos.x
                                            val dy = p.position.y - lastSinglePos.y
                                            movedDistance += hypot(dx.toDouble(), dy.toDouble()).toFloat()
                                            lastSinglePos = p.position

                                            val elapsed = SystemClock.elapsedRealtime() - downTime
                                            if (!trackpadMode && !longPressLoupeStarted && directDragButtonDown == null && movedDistance < 14f && elapsed >= 380L) {
                                                longPressLoupeStarted = true
                                                loupeActive = true
                                            }

                                            if (trackpadMode) {
                                                val (nx, ny) = RemoteInputHelpers.applyTrackpadDelta(
                                                    cursorX = cursorX,
                                                    cursorY = cursorY,
                                                    dxPx = dx,
                                                    dyPx = dy,
                                                    viewportWidthPx = size.width.toFloat(),
                                                    viewportHeightPx = size.height.toFloat(),
                                                )
                                                cursorX = nx
                                                cursorY = ny
                                                loupeNormX = nx
                                                loupeNormY = ny
                                                UnbezelNative.nativeSendPointerMove(route, nx, ny)
                                            } else if (loupeActive) {
                                                val nx = (p.position.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                val ny = (p.position.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                loupeNormX = nx
                                                loupeNormY = ny
                                                cursorX = nx
                                                cursorY = ny
                                                UnbezelNative.nativeSendPointerMove(route, nx, ny)
                                            } else if (movedDistance >= 14f) {
                                                val nx = (p.position.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                val ny = (p.position.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                if (directDragButtonDown == null) {
                                                    val startNx = (downPos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                                    val startNy = (downPos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                                    val btn = if (rightClickMode) 1 else 0
                                                    directDragButtonDown = btn
                                                    UnbezelNative.nativeSendPointerMove(route, startNx, startNy)
                                                    UnbezelNative.nativeSendMouseButton(route, startNx, startNy, btn, true)
                                                }
                                                cursorX = nx
                                                cursorY = ny
                                                UnbezelNative.nativeSendPointerMove(route, nx, ny)
                                            }
                                            p.consume()
                                        }
                                    }
                                } finally {
                                    loupeActive = false
                                    if (directDragButtonDown != null) {
                                        val nx = (lastSinglePos.x / size.width.toFloat()).coerceIn(0f, 1f)
                                        val ny = (lastSinglePos.y / size.height.toFloat()).coerceIn(0f, 1f)
                                        releaseDirectDrag(nx, ny)
                                    }
                                }
                            }
                        },
                ) {
                    Image(
                        bitmap = imageBitmap,
                        contentDescription = "远端设备画面",
                        contentScale = ContentScale.Fit,
                        modifier = Modifier.fillMaxSize(),
                    )

                    // Render virtual cursor indicator when in trackpad mode or drag-lock.
                    if ((trackpadMode || dragLock) && canvasPxSize.width > 0 && canvasPxSize.height > 0) {
                        val cobaltColor = UnbezelColors.cobalt
                        Canvas(modifier = Modifier.fillMaxSize()) {
                            val cx = cursorX * size.width
                            val cy = cursorY * size.height
                            drawCircle(
                                color = Color.Black.copy(alpha = 0.45f),
                                radius = 10.dp.toPx(),
                                center = Offset(cx, cy),
                            )
                            drawCircle(
                                color = if (dragLock) Color(0xFFF59E0B) else cobaltColor,
                                radius = 7.5.dp.toPx(),
                                center = Offset(cx, cy),
                            )
                            drawCircle(
                                color = Color.White,
                                radius = 3.dp.toPx(),
                                center = Offset(cx, cy),
                            )
                        }
                    }

                    // Precision Loupe (`精准放大镜`) 2.2x zoomed crop above finger / cursor.
                    val loupeBitmap = displayFrame?.bitmap
                    if (loupeBitmap != null && (loupeActive || (loupeEnabled && trackpadMode)) && canvasPxSize.width > 0 && canvasPxSize.height > 0) {
                        PrecisionLoupeOverlay(
                            bitmap = loupeBitmap,
                            normX = if (trackpadMode) cursorX else loupeNormX,
                            normY = if (trackpadMode) cursorY else loupeNormY,
                            canvasSize = canvasPxSize,
                        )
                    }
                }
            } else if (!stream.connecting && !stream.waking) {
                Column(
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                    modifier = Modifier.padding(24.dp),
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
                            else -> "点右上角刷新，重新建立画面连接"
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

            // Connecting / Waking Overlay (`正在接通工作区…` / `正在唤醒远端屏幕…`)
            if (stream.connecting || stream.waking) {
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .background(StageColors.background.copy(alpha = 0.84f)),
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
                                releaseAllAndClearModifiers()
                                onBack()
                            },
                            shape = RoundedCornerShape(10.dp),
                            border = BorderStroke(1.dp, StageColors.controlBorder),
                            colors = ButtonDefaults.outlinedButtonColors(contentColor = StageColors.text),
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Text("取消")
                        }
                    }
                }
            }
        }

        // 4. Status / Error Hint Line
        val error = remote.error
        val hintText = when {
            !error.isNullOrBlank() -> error
            isTablet && canControl -> "支持外接键盘与鼠标 · Alt+Space 切换工作空间 · Esc×2 退出"
            trackpadMode && canControl -> "虚拟触控板：单指移动/轻点左键 · 双指轻点右键 · 双指滑动滚动"
            else -> remote.accessHint
        }
        Text(
            text = hintText,
            style = MaterialTheme.typography.labelSmall,
            color = if (error.isNullOrBlank()) StageColors.muted else StageColors.warn,
            textAlign = TextAlign.Center,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 6.dp),
        )

        // 5. Interactive Controls (Shortcut Bar + IME Text Row + Mode Bar)
        if (!remote.viewOnly) {
            if (showShortcutBar) {
                ShortcutBarRow(
                    enabled = canControl,
                    isMacTarget = isMacTarget,
                    stickyCtrl = stickyCtrl,
                    stickyAlt = stickyAlt,
                    stickyMeta = stickyMeta,
                    onKey = dispatchShortcutKey,
                    onHotkey = dispatchHotkey,
                    onToggleCtrl = { toggleStickyModifier("ControlLeft", stickyCtrl) { stickyCtrl = it } },
                    onToggleAlt = { toggleStickyModifier("AltLeft", stickyAlt) { stickyAlt = it } },
                    onToggleMeta = { toggleStickyModifier("MetaLeft", stickyMeta) { stickyMeta = it } },
                    onReleaseAll = releaseAllAndClearModifiers,
                )
            }

            if (typing) {
                TextRow(
                    text = textInput,
                    enabled = canControl,
                    onChange = { textInput = it },
                    onSend = sendText,
                )
            }

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(start = 10.dp, end = 10.dp, bottom = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                StageButton(
                    label = if (trackpadMode) "虚拟触控板" else "直接触控",
                    icon = if (trackpadMode) Icons.Rounded.Mouse else Icons.Rounded.TouchApp,
                    modifier = Modifier.weight(1.25f),
                    enabled = canControl,
                    on = trackpadMode,
                ) {
                    if (trackpadMode && dragLock) {
                        activeRoute?.let { route ->
                            UnbezelNative.nativeSendMouseButton(route, cursorX, cursorY, 0, false)
                        }
                        dragLock = false
                    }
                    val next = if (trackpadMode) "direct" else "trackpad"
                    MobileActions.setPointerMode(next)
                }

                StageButton(
                    label = "精准放大镜",
                    icon = Icons.Rounded.Search,
                    modifier = Modifier.weight(1.1f),
                    enabled = canControl,
                    on = loupeEnabled,
                ) {
                    loupeEnabled = !loupeEnabled
                    if (!loupeEnabled) loupeActive = false
                }

                if (trackpadMode) {
                    StageButton(
                        label = "拖拽",
                        icon = Icons.Rounded.TouchApp,
                        modifier = Modifier.weight(0.85f),
                        enabled = canControl,
                        on = dragLock,
                    ) {
                        val route = activeRoute ?: return@StageButton
                        val next = !dragLock
                        dragLock = next
                        UnbezelNative.nativeSendMouseButton(route, cursorX, cursorY, 0, next)
                    }
                } else {
                    StageButton(
                        label = "右键",
                        icon = Icons.Rounded.Mouse,
                        modifier = Modifier.weight(0.85f),
                        enabled = canControl,
                        on = rightClickMode,
                    ) {
                        rightClickMode = !rightClickMode
                    }
                }

                StageButton(
                    label = "快捷键栏",
                    icon = Icons.Rounded.Tune,
                    modifier = Modifier.weight(1.0f),
                    enabled = canControl,
                    on = showShortcutBar,
                ) {
                    showShortcutBar = !showShortcutBar
                }

                StageButton(
                    label = "键盘",
                    icon = Icons.Rounded.Keyboard,
                    modifier = Modifier.weight(0.85f),
                    enabled = canControl || typing,
                    on = typing,
                ) {
                    releaseHeldKeysAndStickyModifiers()
                    UnbezelNative.nativeReleaseAllInput()
                    UnbezelNative.nativeSetRemoteControl(
                        activeRoute.takeIf { canControl },
                        keyboardCapture = false,
                    )
                    typing = !typing
                }
            }
        }
    }

    if (showQualitySheet) {
        ModalBottomSheet(
            onDismissRequest = { showQualitySheet = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            containerColor = UnbezelColors.cardSurface,
        ) {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .navigationBarsPadding()
                    .padding(horizontal = 20.dp, vertical = 12.dp),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                Text(
                    text = "画面与屏幕适配",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                    color = UnbezelColors.ink,
                )

                // Adaptive display switch (`适配本屏尺寸`)
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = "适配本屏尺寸",
                            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                        )
                        Text(
                            text = "将远端分辨率临时适配本机视口，断开或切换工作空间后自动恢复原分辨率。",
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                        )
                    }
                    Switch(
                        checked = stream.adaptiveResolution,
                        enabled = remote.canPreview,
                        onCheckedChange = { enabled ->
                            val scale = density.density.coerceAtLeast(1f)
                            val logicalW = if (stagePxSize.width > 10) {
                                (stagePxSize.width / scale).roundToInt()
                            } else {
                                config.screenWidthDp
                            }.coerceAtLeast(320)
                            val logicalH = if (stagePxSize.height > 10) {
                                (stagePxSize.height / scale).roundToInt()
                            } else {
                                config.screenHeightDp
                            }.coerceAtLeast(320)
                            MobileActions.setAdaptiveDisplay(
                                enabled = enabled,
                                width = logicalW,
                                height = logicalH,
                                scaleFactor = scale,
                                displayIndex = stream.displayIndex,
                            )
                        },
                    )
                }

                HorizontalDivider(color = UnbezelColors.border)

                // Stream quality mode selector
                Text(
                    text = "传输模式",
                    style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.muted,
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    val currentMode = when (stream.mode) {
                        "", "lossless" -> "sharp"
                        else -> stream.mode
                    }
                    val modes = listOf(
                        "sharp" to "清晰桌面",
                        "hybrid" to "智能混合",
                        "video" to "流畅视频",
                    )
                    modes.forEach { (id, label) ->
                        val active = currentMode == id
                        Button(
                            onClick = {
                                MobileActions.startRemoteStream(
                                    route = activeRoute,
                                    mode = id,
                                    displayIndex = stream.displayIndex,
                                )
                            },
                            shape = RoundedCornerShape(10.dp),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = if (active) UnbezelColors.cobalt else UnbezelColors.cardAlt,
                                contentColor = if (active) Color.White else UnbezelColors.ink,
                            ),
                            modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                            contentPadding = PaddingValues(horizontal = 6.dp),
                        ) {
                            Text(label, maxLines = 1, fontWeight = FontWeight.SemiBold)
                        }
                    }
                }

                // Honest remote audio availability row
                HorizontalDivider(color = UnbezelColors.border)
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = "远端声音",
                            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                        )
                        Text(
                            text = if (stream.audioSupported) {
                                if (stream.audioMuted) "已静音，开启后在本机播放远端音频。" else "正在播放远端音频。"
                            } else {
                                "移动端暂不支持远端音频播放。"
                            },
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                        )
                    }
                    Switch(
                        checked = stream.audioSupported && !stream.audioMuted,
                        enabled = stream.audioSupported && stream.active,
                        onCheckedChange = { unmuted ->
                            MobileActions.setStreamAudioMuted(!unmuted)
                        },
                    )
                }

                // Multi-display picker
                if (remote.monitorCount > 1) {
                    HorizontalDivider(color = UnbezelColors.border)
                    Text(
                        text = "切换远端显示器",
                        style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.muted,
                    )
                    Row(
                        modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        for (idx in 0 until remote.monitorCount) {
                            val active = stream.displayIndex == idx
                            Button(
                                onClick = {
                                    MobileActions.startRemoteStream(
                                        route = activeRoute,
                                        mode = stream.mode,
                                        displayIndex = idx,
                                    )
                                },
                                shape = RoundedCornerShape(10.dp),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (active) UnbezelColors.cobalt else UnbezelColors.cardAlt,
                                    contentColor = if (active) Color.White else UnbezelColors.ink,
                                ),
                                modifier = Modifier.heightIn(min = 48.dp),
                            ) {
                                Text("显示器 ${idx + 1}", fontWeight = FontWeight.SemiBold)
                            }
                        }
                    }
                }

                HorizontalDivider(color = UnbezelColors.border)

                // Connection diagnostics
                val diagLine = buildString {
                    if (stream.width > 0 && stream.height > 0) append("${stream.width}×${stream.height}")
                    if (stream.fps > 0f) {
                        if (isNotEmpty()) append(" · ")
                        append("${stream.fps.roundToInt()} fps")
                    }
                    if (stream.rttMs > 0f) {
                        if (isNotEmpty()) append(" · ")
                        append("${stream.rttMs.roundToInt()} ms")
                    }
                    if (stream.bitrateKbps > 0) {
                        if (isNotEmpty()) append(" · ")
                        append("${stream.bitrateKbps} kbps")
                    }
                    if (stream.transport.isNotBlank()) {
                        if (isNotEmpty()) append(" · ")
                        append(stream.transport)
                    }
                    if (isEmpty()) append("当前未建立实时流（可点击下方刷新静态帧）")
                }
                Text(
                    text = diagLine,
                    style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                    color = UnbezelColors.muted,
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedButton(
                        onClick = {
                            showQualitySheet = false
                            MobileActions.requestScreenshot()
                        },
                        enabled = remote.canPreview,
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                    ) { Text("刷新静态帧") }
                    TextButton(
                        onClick = { showQualitySheet = false },
                        modifier = Modifier.heightIn(min = 48.dp),
                    ) { Text("关闭") }
                }
            }
        }
    }
}

@Composable
private fun WorkspaceSwitcherStrip(
    items: List<WorkspaceSwitcherItemUi>,
    highlightIndex: Int,
    onSelect: (WorkspaceSwitcherItemUi) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 10.dp, vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        items.forEachIndexed { idx, item ->
            val selected = item.active || idx == highlightIndex
            val bg = if (selected) UnbezelColors.cobalt else StageColors.control
            val border = if (selected) UnbezelColors.cobalt else StageColors.controlBorder
            Row(
                modifier = Modifier
                    .heightIn(min = 40.dp)
                    .clip(RoundedCornerShape(20.dp))
                    .background(bg)
                    .border(1.dp, border, RoundedCornerShape(20.dp))
                    .clickable { onSelect(item) }
                    .padding(horizontal = 12.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(
                            when {
                                item.online && !item.screenOff -> StageColors.ok
                                item.screenOff -> StageColors.warn
                                item.wanReachable -> Color(0xFF93C5FD)
                                else -> StageColors.muted
                            },
                        ),
                )
                Icon(
                    imageVector = platformIconForKind(item.platformKind),
                    contentDescription = null,
                    tint = Color.White,
                    modifier = Modifier.size(15.dp),
                )
                Text(
                    text = item.displayName,
                    style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = Color.White,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

@Composable
private fun PrecisionLoupeOverlay(
    bitmap: Bitmap,
    normX: Float,
    normY: Float,
    canvasSize: IntSize,
) {
    val loupeDiameterDp = 116.dp
    val density = LocalDensity.current
    val loupePx = with(density) { loupeDiameterDp.toPx() }
    val cx = normX * canvasSize.width
    val cy = normY * canvasSize.height
    val offsetX = (cx - loupePx / 2f).coerceIn(4f, (canvasSize.width - loupePx - 4f).coerceAtLeast(4f))
    val aboveY = cy - loupePx - 36f
    val offsetY = if (aboveY >= 4f) aboveY else (cy + 36f).coerceIn(4f, (canvasSize.height - loupePx - 4f).coerceAtLeast(4f))

    val cropped = remember(bitmap, normX, normY) {
        val bw = bitmap.width.coerceAtLeast(1)
        val bh = bitmap.height.coerceAtLeast(1)
        val cropW = (bw / 3.4f).roundToInt().coerceIn(48, bw)
        val cropH = cropW.coerceAtMost(bh)
        val left = (normX * bw - cropW / 2f).roundToInt().coerceIn(0, (bw - cropW).coerceAtLeast(0))
        val top = (normY * bh - cropH / 2f).roundToInt().coerceIn(0, (bh - cropH).coerceAtLeast(0))
        runCatching { Bitmap.createBitmap(bitmap, left, top, cropW, cropH).asImageBitmap() }.getOrNull()
    }

    if (cropped != null) {
        Box(
            modifier = Modifier
                .offset { IntOffset(offsetX.roundToInt(), offsetY.roundToInt()) }
                .size(loupeDiameterDp)
                .clip(CircleShape)
                .background(Color.Black)
                .border(2.5.dp, UnbezelColors.cobalt, CircleShape),
            contentAlignment = Alignment.Center,
        ) {
            Image(
                bitmap = cropped,
                contentDescription = "精准放大镜",
                contentScale = ContentScale.Crop,
                modifier = Modifier.fillMaxSize(),
            )
            val cobaltColor = UnbezelColors.cobalt
            Canvas(modifier = Modifier.fillMaxSize()) {
                val center = Offset(size.width / 2f, size.height / 2f)
                val arm = 10.dp.toPx()
                drawLine(cobaltColor, Offset(center.x - arm, center.y), Offset(center.x + arm, center.y), strokeWidth = 2.dp.toPx())
                drawLine(cobaltColor, Offset(center.x, center.y - arm), Offset(center.x, center.y + arm), strokeWidth = 2.dp.toPx())
                drawCircle(Color.White, radius = 2.dp.toPx(), center = center)
            }
        }
    }
}

@Composable
private fun ShortcutBarRow(
    enabled: Boolean,
    isMacTarget: Boolean,
    stickyCtrl: Boolean,
    stickyAlt: Boolean,
    stickyMeta: Boolean,
    onKey: (String) -> Unit,
    onHotkey: (List<String>, String) -> Unit,
    onToggleCtrl: () -> Unit,
    onToggleAlt: () -> Unit,
    onToggleMeta: () -> Unit,
    onReleaseAll: () -> Unit,
) {
    val primaryMod = if (isMacTarget) "MetaLeft" else "ControlLeft"
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 10.dp, vertical = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        ShortcutPill("Esc", enabled = enabled) { onKey("Escape") }
        ShortcutPill("Tab", enabled = enabled) { onKey("Tab") }
        ShortcutPill("Ctrl", enabled = enabled, active = stickyCtrl, onClick = onToggleCtrl)
        ShortcutPill("Alt", enabled = enabled, active = stickyAlt, onClick = onToggleAlt)
        ShortcutPill(if (isMacTarget) "Cmd" else "Win", enabled = enabled, active = stickyMeta, onClick = onToggleMeta)
        ShortcutPill(if (isMacTarget) "Cmd+Tab" else "Alt+Tab", enabled = enabled) {
            onHotkey(listOf(if (isMacTarget) "MetaLeft" else "AltLeft"), "Tab")
        }
        ShortcutPill("复制", enabled = enabled) { onHotkey(listOf(primaryMod), "KeyC") }
        ShortcutPill("粘贴", enabled = enabled) { onHotkey(listOf(primaryMod), "KeyV") }
        ShortcutPill("撤销", enabled = enabled) { onHotkey(listOf(primaryMod), "KeyZ") }
        ShortcutPill("锁屏", enabled = enabled) {
            if (isMacTarget) {
                onHotkey(listOf("ControlLeft", "MetaLeft"), "KeyQ")
            } else {
                onHotkey(listOf("MetaLeft"), "KeyL")
            }
        }
        if (!isMacTarget) {
            ShortcutPill("Ctrl+Alt+Del", enabled = enabled) {
                onHotkey(listOf("ControlLeft", "AltLeft"), "Delete")
            }
        }
        ShortcutPill("↑", enabled = enabled) { onKey("ArrowUp") }
        ShortcutPill("↓", enabled = enabled) { onKey("ArrowDown") }
        ShortcutPill("←", enabled = enabled) { onKey("ArrowLeft") }
        ShortcutPill("→", enabled = enabled) { onKey("ArrowRight") }
        ShortcutPill("释放按键", enabled = enabled, onClick = onReleaseAll)
    }
}

@Composable
private fun ShortcutPill(
    label: String,
    enabled: Boolean,
    active: Boolean = false,
    onClick: () -> Unit,
) {
    Button(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(8.dp),
        border = BorderStroke(1.dp, if (active) UnbezelColors.cobalt else StageColors.controlBorder),
        contentPadding = PaddingValues(horizontal = 10.dp, vertical = 0.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = if (active) UnbezelColors.cobalt else StageColors.control,
            contentColor = StageColors.text,
            disabledContainerColor = StageColors.control.copy(alpha = 0.5f),
            disabledContentColor = StageColors.muted,
        ),
        modifier = Modifier.height(40.dp).semantics { selected = active },
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold, fontSize = 12.sp),
            maxLines = 1,
        )
    }
}

@Composable
private fun TextRow(text: String, enabled: Boolean, onChange: (String) -> Unit, onSend: () -> Unit) {
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    Row(
        modifier = Modifier.fillMaxWidth().padding(start = 10.dp, end = 10.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        OutlinedTextField(
            value = text,
            onValueChange = onChange,
            placeholder = { Text("输入文字，发送到这台设备") },
            singleLine = true,
            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
            keyboardActions = KeyboardActions(onSend = { onSend() }),
            shape = RoundedCornerShape(10.dp),
            colors = OutlinedTextFieldDefaults.colors(
                focusedTextColor = StageColors.text,
                unfocusedTextColor = StageColors.text,
                cursorColor = StageColors.text,
                focusedContainerColor = StageColors.control,
                unfocusedContainerColor = StageColors.control,
                focusedBorderColor = UnbezelColors.cobalt,
                unfocusedBorderColor = StageColors.controlBorder,
                focusedPlaceholderColor = StageColors.muted,
                unfocusedPlaceholderColor = StageColors.muted,
            ),
            modifier = Modifier.weight(1f).focusRequester(focus),
        )
        Button(
            onClick = onSend,
            enabled = enabled && text.isNotEmpty(),
            shape = RoundedCornerShape(10.dp),
            modifier = Modifier.heightIn(min = 48.dp),
            colors = ButtonDefaults.buttonColors(
                disabledContainerColor = StageColors.control,
                disabledContentColor = StageColors.muted,
            ),
        ) { Text("发送") }
    }
}

/** [on] marks a mode that is currently active. */
@Composable
private fun StageButton(
    label: String,
    icon: ImageVector,
    modifier: Modifier,
    enabled: Boolean,
    on: Boolean = false,
    onClick: () -> Unit,
) {
    Button(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(10.dp),
        border = BorderStroke(1.dp, if (on) UnbezelColors.cobalt else StageColors.controlBorder),
        contentPadding = PaddingValues(horizontal = 4.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = if (on) UnbezelColors.cobalt else StageColors.control,
            contentColor = StageColors.text,
            disabledContainerColor = StageColors.control.copy(alpha = 0.6f),
            disabledContentColor = StageColors.muted,
        ),
        modifier = modifier.heightIn(min = 48.dp).semantics { selected = on },
    ) {
        Icon(icon, contentDescription = null, modifier = Modifier.padding(end = 3.dp).size(16.dp))
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}
