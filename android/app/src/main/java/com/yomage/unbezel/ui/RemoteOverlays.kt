package com.yomage.unbezel.ui

import android.graphics.Bitmap
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.automirrored.rounded.VolumeOff
import androidx.compose.material.icons.automirrored.rounded.VolumeUp
import androidx.compose.material.icons.rounded.AdminPanelSettings
import androidx.compose.material.icons.rounded.AttachFile
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.Mouse
import androidx.compose.material.icons.rounded.PanTool
import androidx.compose.material.icons.rounded.PhotoLibrary
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.Shield
import androidx.compose.material.icons.rounded.TableRestaurant
import androidx.compose.material.icons.rounded.TouchApp
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material.icons.rounded.VisibilityOff
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material.icons.rounded.ZoomOutMap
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
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import android.view.KeyEvent as AndroidKeyEvent
import com.yomage.unbezel.CoffeeTableUiSnapshot
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.RemoteDisplayUi
import com.yomage.unbezel.RemoteUiSnapshot
import com.yomage.unbezel.WorkspaceSwitcherItemUi
import kotlin.math.max
import kotlin.math.min
import kotlin.math.roundToInt

/**
 * Symmetric top-center `48×4` minimal immersion handle matching DESIGN.md.
 * Tapping or swiping down expands the translucent full-screen HUD.
 */
@Composable
internal fun TopImmersionHandle(
    modifier: Modifier = Modifier,
    onExpand: () -> Unit,
) {
    var dragAccum by remember { mutableFloatStateOf(0f) }
    Box(
        modifier = modifier
            .clip(RoundedCornerShape(bottomStart = 16.dp, bottomEnd = 16.dp))
            .clickable(onClick = onExpand)
            .pointerInput(Unit) {
                detectVerticalDragGestures(
                    onDragStart = { dragAccum = 0f },
                    onVerticalDrag = { _, dragAmount ->
                        dragAccum += dragAmount
                        if (dragAccum > 18f) {
                            dragAccum = 0f
                            onExpand()
                        }
                    },
                )
            }
            .padding(horizontal = 24.dp, vertical = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        Box(
            modifier = Modifier
                .size(width = 48.dp, height = 4.dp)
                .clip(RoundedCornerShape(2.dp))
                .background(Color.White.copy(alpha = 0.55f)),
        )
    }
}

/**
 * UU-style translucent edge-snapping floating ball (`48dp`), freely draggable along screen edges
 * and snapping smoothly to the nearest left or right edge on release.
 * Displays a glowing shield badge whenever remote privacy curtain is active.
 */
@Composable
internal fun DraggableFloatingBall(
    containerSize: IntSize,
    trackpadMode: Boolean,
    privacyCurtainActive: Boolean,
    dragLockActive: Boolean,
    viewOnly: Boolean,
    panelOpen: Boolean,
    onTogglePanel: () -> Unit,
) {
    val density = LocalDensity.current
    val ballSizeDp = 48.dp
    val ballPx = with(density) { ballSizeDp.toPx() }
    val edgeMarginPx = with(density) { 10.dp.toPx() }
    val topSafePx = with(density) { 64.dp.toPx() }
    val bottomSafePx = with(density) { 64.dp.toPx() }

    var onRightEdge by remember { mutableStateOf(true) }
    var yFraction by remember { mutableFloatStateOf(0.55f) }
    var isDragging by remember { mutableStateOf(false) }
    var dragX by remember { mutableFloatStateOf(0f) }
    var dragY by remember { mutableFloatStateOf(0f) }

    val maxX = (containerSize.width - ballPx - edgeMarginPx).coerceAtLeast(edgeMarginPx)
    val maxY = (containerSize.height - ballPx - bottomSafePx).coerceAtLeast(topSafePx)
    val snappedX = if (onRightEdge) maxX else edgeMarginPx
    val snappedY = (topSafePx + (maxY - topSafePx) * yFraction).coerceIn(topSafePx, maxY)

    val posX = if (isDragging) dragX.coerceIn(edgeMarginPx, maxX) else snappedX
    val posY = if (isDragging) dragY.coerceIn(topSafePx, maxY) else snappedY

    val ballBg = when {
        panelOpen -> UnbezelColors.cobalt.copy(alpha = 0.94f)
        dragLockActive -> Color(0xFFD97706).copy(alpha = 0.88f)
        viewOnly -> Color(0xFF1E2534).copy(alpha = 0.82f)
        else -> Color(0xFF161C2A).copy(alpha = 0.82f)
    }
    val borderColor = when {
        privacyCurtainActive -> StageColors.ok
        panelOpen -> Color.White.copy(alpha = 0.6f)
        dragLockActive -> Color(0xFFFBBF24)
        else -> UnbezelColors.cobalt.copy(alpha = 0.78f)
    }

    Box(
        modifier = Modifier
            .offset { IntOffset(posX.roundToInt(), posY.roundToInt()) }
            .size(ballSizeDp)
            .pointerInput(containerSize) {
                detectDragGestures(
                    onDragStart = {
                        isDragging = true
                        dragX = snappedX
                        dragY = snappedY
                    },
                    onDragEnd = {
                        isDragging = false
                        val center = dragX + ballPx * 0.5f
                        onRightEdge = center >= containerSize.width * 0.5f
                        val span = (maxY - topSafePx).coerceAtLeast(1f)
                        yFraction = ((dragY - topSafePx) / span).coerceIn(0f, 1f)
                    },
                    onDragCancel = { isDragging = false },
                    onDrag = { change, amount ->
                        change.consume()
                        dragX += amount.x
                        dragY += amount.y
                    },
                )
            },
    ) {
        Surface(
            onClick = onTogglePanel,
            shape = CircleShape,
            color = ballBg,
            border = BorderStroke(1.5.dp, borderColor),
            shadowElevation = 6.dp,
            modifier = Modifier.fillMaxSize(),
        ) {
            Box(contentAlignment = Alignment.Center) {
                Icon(
                    imageVector = when {
                        panelOpen -> Icons.Rounded.Close
                        viewOnly -> Icons.Rounded.Visibility
                        trackpadMode -> Icons.Rounded.Mouse
                        else -> Icons.Rounded.TouchApp
                    },
                    contentDescription = "打开控制悬浮面板",
                    tint = Color.White,
                    modifier = Modifier.size(22.dp),
                )
            }
        }
        if (privacyCurtainActive) {
            Box(
                modifier = Modifier
                    .align(Alignment.TopEnd)
                    .size(18.dp)
                    .clip(CircleShape)
                    .background(StageColors.ok)
                    .border(1.5.dp, StageColors.background, CircleShape),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Rounded.Shield,
                    contentDescription = "隐私黑屏已开启",
                    tint = Color(0xFF064E3B),
                    modifier = Modifier.size(11.dp),
                )
            }
        }
    }
}

/** Translucent floating top HUD strip: Workspace Switcher + Header + `屏 1/2` pill + Telemetry + Audio. */
@Composable
internal fun RemoteTopHudOverlay(
    snapshot: MobileUiSnapshot,
    canControl: Boolean,
    videoSurfaceAttached: Boolean,
    switcherHighlightIdx: Int,
    onBack: () -> Unit,
    onSwitchTarget: (WorkspaceSwitcherItemUi) -> Unit,
    onOpenDisplays: () -> Unit,
    onOpenQualitySheet: () -> Unit,
    onToggleAudio: () -> Unit,
    onWakeScreen: () -> Unit,
    onRefresh: () -> Unit,
    onCollapseHud: () -> Unit,
) {
    val remote = snapshot.remote
    val stream = remote.stream
    val displayCount = max(remote.displays.size, remote.monitorCount).coerceAtLeast(1)

    Surface(
        color = StageColors.background.copy(alpha = 0.86f),
        border = BorderStroke(0.5.dp, StageColors.controlBorder.copy(alpha = 0.8f)),
        shape = RoundedCornerShape(bottomStart = 16.dp, bottomEnd = 16.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.fillMaxWidth().padding(top = 6.dp, bottom = 6.dp)) {
            if (snapshot.workspaceSwitcher.size > 1) {
                WorkspaceSwitcherStrip(
                    items = snapshot.workspaceSwitcher,
                    highlightIndex = switcherHighlightIdx,
                    onSelect = onSwitchTarget,
                )
            }

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 46.dp)
                    .padding(horizontal = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                IconButton(onClick = onBack) {
                    Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "退出画面", tint = StageColors.text)
                }

                Column(modifier = Modifier.weight(1f).padding(end = 6.dp)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(5.dp),
                    ) {
                        Text(
                            text = if (remote.canPreview || stream.connecting || stream.waking) {
                                remote.viewTargetLabel
                            } else {
                                "工作空间画面"
                            },
                            style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                            color = StageColors.text,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f, fill = false),
                        )
                        if (remote.privacyCurtainActive) {
                            Icon(
                                imageVector = Icons.Rounded.Shield,
                                contentDescription = "隐私黑屏已开启",
                                tint = StageColors.ok,
                                modifier = Modifier.size(14.dp),
                            )
                        }
                    }
                    val statusLine = when {
                        stream.connecting || stream.waking -> stream.transitionLabel.ifBlank {
                            if (stream.waking) "正在唤醒远端屏幕…" else "正在接通工作区…"
                        }
                        !remote.canPreview -> "设备已断开"
                        !remote.controlHolderLabel.isNullOrBlank() -> "已被 ${remote.controlHolderLabel} 控制"
                        remote.userViewOnly || remote.viewOnly -> "仅查看"
                        else -> remote.controlStatusLabel.ifBlank { if (canControl) "可控制" else "等待首帧…" }
                    }
                    Text(
                        text = statusLine,
                        style = MaterialTheme.typography.labelSmall,
                        color = when {
                            stream.connecting || stream.waking -> Color(0xFF93C5FD)
                            !remote.controlHolderLabel.isNullOrBlank() -> StageColors.warn
                            canControl -> StageColors.ok
                            else -> StageColors.muted
                        },
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }

                // Multi-display top-bar pill (`屏 1/2`) matching iOS parity!
                if (displayCount > 1) {
                    val activeDisp = (stream.displayIndex + 1).coerceIn(1, displayCount)
                    Surface(
                        onClick = onOpenDisplays,
                        shape = RoundedCornerShape(14.dp),
                        color = UnbezelColors.cobalt.copy(alpha = 0.25f),
                        border = BorderStroke(1.dp, UnbezelColors.cobalt.copy(alpha = 0.8f)),
                        modifier = Modifier.padding(end = 4.dp).heightIn(min = 34.dp),
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 9.dp, vertical = 5.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            Icon(
                                imageVector = Icons.Rounded.DesktopWindows,
                                contentDescription = "切换远端显示器",
                                tint = Color(0xFF93C5FD),
                                modifier = Modifier.size(13.dp),
                            )
                            Text(
                                text = "屏 $activeDisp/$displayCount",
                                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                                color = StageColors.text,
                            )
                        }
                    }
                }

                // Telemetry / Quality pill
                val telemetryText = when {
                    stream.active && stream.fps > 0.5f -> {
                        val fps = stream.fps.roundToInt()
                        val rtt = stream.rttMs.roundToInt()
                        if (rtt > 0) "${fps}fps·${rtt}ms" else "${fps}fps"
                    }
                    stream.active && videoSurfaceAttached -> "GPU实时"
                    stream.active -> "实时流"
                    else -> "画质"
                }
                Surface(
                    onClick = onOpenQualitySheet,
                    shape = RoundedCornerShape(14.dp),
                    color = StageColors.control,
                    border = BorderStroke(1.dp, StageColors.controlBorder),
                    modifier = Modifier.padding(end = 4.dp).heightIn(min = 34.dp),
                ) {
                    Row(
                        modifier = Modifier.padding(horizontal = 9.dp, vertical = 5.dp),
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
                            contentDescription = "安全与画质",
                            tint = StageColors.muted,
                            modifier = Modifier.size(13.dp),
                        )
                    }
                }

                if (remote.targetScreenOff) {
                    IconButton(onClick = onWakeScreen, modifier = Modifier.size(38.dp)) {
                        Icon(
                            imageVector = Icons.Rounded.PowerSettingsNew,
                            contentDescription = "唤醒远端屏幕",
                            tint = StageColors.warn,
                            modifier = Modifier.size(20.dp),
                        )
                    }
                }

                if (stream.active) {
                    IconButton(
                        onClick = onToggleAudio,
                        enabled = stream.audioSupported,
                        modifier = Modifier.size(38.dp),
                    ) {
                        val muted = !stream.audioSupported || stream.audioMuted
                        Icon(
                            imageVector = if (muted) {
                                Icons.AutoMirrored.Rounded.VolumeOff
                            } else {
                                Icons.AutoMirrored.Rounded.VolumeUp
                            },
                            contentDescription = if (muted) "开启远端声音" else "静音",
                            tint = if (muted) StageColors.muted else StageColors.ok,
                            modifier = Modifier.size(20.dp),
                        )
                    }
                }

                IconButton(
                    onClick = onRefresh,
                    enabled = remote.canPreview && !remote.isLoading,
                    modifier = Modifier.size(38.dp),
                ) {
                    if (remote.isLoading) {
                        CircularProgressIndicator(
                            modifier = Modifier.size(16.dp),
                            strokeWidth = 2.dp,
                            color = StageColors.text,
                        )
                    } else {
                        Icon(
                            imageVector = Icons.Rounded.Refresh,
                            contentDescription = "刷新画面",
                            tint = if (remote.canPreview) StageColors.text else StageColors.muted,
                            modifier = Modifier.size(19.dp),
                        )
                    }
                }
            }

            // Tap handle at bottom of top HUD to collapse immediately.
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable(onClick = onCollapseHud)
                    .padding(top = 2.dp, bottom = 2.dp),
                contentAlignment = Alignment.Center,
            ) {
                Box(
                    modifier = Modifier
                        .size(width = 40.dp, height = 3.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(Color.White.copy(alpha = 0.25f)),
                )
            }
        }
    }
}

/** Mini 2D Multi-Display spatial map consuming `remote.displays` with primary label & resolution. */
@Composable
internal fun MiniMultiDisplayMap(
    displays: List<RemoteDisplayUi>,
    monitorCount: Int,
    activeDisplayIndex: Int,
    darkSurface: Boolean = true,
    onSelectDisplay: (Int) -> Unit,
) {
    val effectiveDisplays = remember(displays, monitorCount) {
        if (displays.isNotEmpty()) {
            displays
        } else {
            val count = monitorCount.coerceAtLeast(1)
            (0 until count).map { idx ->
                RemoteDisplayUi(
                    index = idx,
                    name = "显示器 ${idx + 1}",
                    width = 1920,
                    height = 1080,
                    x = idx * 1920,
                    y = 0,
                    isPrimary = idx == 0,
                    scaleFactor = 1f,
                )
            }
        }
    }

    val minX = effectiveDisplays.minOf { it.x }
    val minY = effectiveDisplays.minOf { it.y }
    val maxX = effectiveDisplays.maxOf { it.x + it.width.coerceAtLeast(640) }
    val maxY = effectiveDisplays.maxOf { it.y + it.height.coerceAtLeast(480) }
    val totalW = (maxX - minX).coerceAtLeast(640).toFloat()
    val totalH = (maxY - minY).coerceAtLeast(480).toFloat()

    val boxBg = if (darkSurface) Color(0xFF141A27) else UnbezelColors.cardAlt
    val borderCol = if (darkSurface) StageColors.controlBorder else UnbezelColors.border

    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        BoxWithConstraints(
            modifier = Modifier
                .fillMaxWidth()
                .height(106.dp)
                .clip(RoundedCornerShape(12.dp))
                .background(boxBg)
                .border(1.dp, borderCol, RoundedCornerShape(12.dp))
                .padding(10.dp),
        ) {
            val density = LocalDensity.current
            val availW = with(density) { maxWidth.toPx() }.coerceAtLeast(1f)
            val availH = with(density) { maxHeight.toPx() }.coerceAtLeast(1f)
            val scale = min(availW / totalW, availH / totalH)
            val offsetX = (availW - totalW * scale) * 0.5f
            val offsetY = (availH - totalH * scale) * 0.5f

            effectiveDisplays.forEach { disp ->
                val active = disp.index == activeDisplayIndex
                val dw = (disp.width.coerceAtLeast(640) * scale).coerceAtLeast(48f)
                val dh = (disp.height.coerceAtLeast(480) * scale).coerceAtLeast(36f)
                val dx = offsetX + (disp.x - minX) * scale
                val dy = offsetY + (disp.y - minY) * scale

                Surface(
                    onClick = { onSelectDisplay(disp.index) },
                    shape = RoundedCornerShape(7.dp),
                    color = if (active) UnbezelColors.cobalt else if (darkSurface) StageColors.control else Color.White,
                    border = BorderStroke(
                        width = if (active) 2.dp else 1.dp,
                        color = if (active) Color(0xFF93C5FD) else borderCol,
                    ),
                    modifier = Modifier
                        .offset { IntOffset(dx.roundToInt(), dy.roundToInt()) }
                        .size(
                            width = with(density) { (dw - 3f).coerceAtLeast(42f).toDp() },
                            height = with(density) { (dh - 3f).coerceAtLeast(32f).toDp() },
                        ),
                ) {
                    Column(
                        modifier = Modifier.fillMaxSize().padding(horizontal = 4.dp, vertical = 2.dp),
                        verticalArrangement = Arrangement.Center,
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        val badge = if (disp.isPrimary) "主屏 ${disp.index + 1}" else "屏 ${disp.index + 1}"
                        Text(
                            text = badge,
                            style = MaterialTheme.typography.labelSmall.copy(
                                fontWeight = FontWeight.Bold,
                                fontSize = 10.sp,
                            ),
                            color = if (active) Color.White else if (darkSurface) StageColors.text else UnbezelColors.ink,
                            maxLines = 1,
                        )
                        if (disp.width > 0 && disp.height > 0) {
                            Text(
                                text = "${disp.width}×${disp.height}",
                                style = MaterialTheme.typography.labelSmall.copy(
                                    fontFamily = FontFamily.Monospace,
                                    fontSize = 9.sp,
                                ),
                                color = if (active) Color.White.copy(alpha = 0.85f) else UnbezelColors.muted,
                                maxLines = 1,
                            )
                        }
                    }
                }
            }
        }

        // Quick pill chips with full display name & primary label
        Row(
            modifier = Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            effectiveDisplays.forEach { disp ->
                val active = disp.index == activeDisplayIndex
                val title = buildString {
                    append(disp.name.ifBlank { "显示器 ${disp.index + 1}" })
                    if (disp.isPrimary) append(" · 主屏")
                }
                Surface(
                    onClick = { onSelectDisplay(disp.index) },
                    shape = RoundedCornerShape(10.dp),
                    color = if (active) UnbezelColors.cobalt else if (darkSurface) StageColors.control else UnbezelColors.cardAlt,
                    border = BorderStroke(1.dp, if (active) UnbezelColors.cobalt else borderCol),
                    modifier = Modifier.heightIn(min = 38.dp),
                ) {
                    Text(
                        text = title,
                        style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = if (active) Color.White else if (darkSurface) StageColors.text else UnbezelColors.ink,
                        modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp),
                    )
                }
            }
        }
    }
}

/**
 * Translucent floating Personal Space Control Panel expanded by tapping the UU floating ball:
 * mode switcher, live controllable/view-only toggle, audio, keyboard, shortcut bar, drag-lock /
 * loupe, zoom reset, AND the in-stream「个人空间协同胶囊」.
 */
@Composable
internal fun PersonalSpaceControlPanel(
    snapshot: MobileUiSnapshot,
    canControl: Boolean,
    trackpadMode: Boolean,
    effectiveViewOnly: Boolean,
    dragLock: Boolean,
    loupeEnabled: Boolean,
    showShortcutBar: Boolean,
    typing: Boolean,
    isZoomed: Boolean,
    zoomLevel: Float,
    onTogglePointerMode: () -> Unit,
    onToggleViewOnly: () -> Unit,
    onToggleAudio: () -> Unit,
    onToggleKeyboard: () -> Unit,
    onToggleShortcutBar: () -> Unit,
    onToggleDragLock: () -> Unit,
    onToggleLoupe: () -> Unit,
    onResetZoom: () -> Unit,
    onSendPhotosToDesktop: () -> Unit,
    onSendFilesToDesktop: () -> Unit,
    onPushClipboardAndPaste: () -> Unit,
    onPullDesktopClipboard: () -> Unit,
    onOpenQuickCoffeeTable: () -> Unit,
    onOpenQualitySheet: () -> Unit,
    onDismiss: () -> Unit,
) {
    val remote = snapshot.remote
    val stream = remote.stream

    Surface(
        color = Color(0xFF141A26).copy(alpha = 0.94f),
        border = BorderStroke(1.dp, StageColors.controlBorder),
        shape = RoundedCornerShape(18.dp),
        shadowElevation = 12.dp,
        modifier = Modifier
            .widthIn(max = 420.dp)
            .fillMaxWidth()
            .padding(horizontal = 12.dp, vertical = 8.dp),
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            // Row 1: Core Control Controls
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                PanelActionTile(
                    label = if (trackpadMode) "指针模式" else "触控模式",
                    icon = if (trackpadMode) Icons.Rounded.Mouse else Icons.Rounded.TouchApp,
                    active = trackpadMode,
                    enabled = !effectiveViewOnly,
                    modifier = Modifier.weight(1f),
                    onClick = onTogglePointerMode,
                )
                PanelActionTile(
                    label = if (effectiveViewOnly) "仅查看" else "可控制",
                    icon = if (effectiveViewOnly) Icons.Rounded.VisibilityOff else Icons.Rounded.Visibility,
                    active = !effectiveViewOnly,
                    enabled = remote.canPreview,
                    modifier = Modifier.weight(1f),
                    onClick = onToggleViewOnly,
                )
                PanelActionTile(
                    label = if (!stream.audioSupported || stream.audioMuted) "已静音" else "声音开",
                    icon = if (!stream.audioSupported || stream.audioMuted) {
                        Icons.AutoMirrored.Rounded.VolumeOff
                    } else {
                        Icons.AutoMirrored.Rounded.VolumeUp
                    },
                    active = stream.audioSupported && !stream.audioMuted,
                    enabled = stream.active && stream.audioSupported,
                    modifier = Modifier.weight(1f),
                    onClick = onToggleAudio,
                )
                PanelActionTile(
                    label = "键盘",
                    icon = Icons.Rounded.Keyboard,
                    active = typing,
                    enabled = canControl || typing,
                    modifier = Modifier.weight(1f),
                    onClick = onToggleKeyboard,
                )
            }

            // Row 2: Assistance & HUD Tools
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                PanelActionTile(
                    label = "快捷键",
                    icon = Icons.Rounded.Tune,
                    active = showShortcutBar,
                    enabled = canControl,
                    modifier = Modifier.weight(1f),
                    onClick = onToggleShortcutBar,
                )
                if (trackpadMode) {
                    PanelActionTile(
                        label = if (dragLock) "拖拽中" else "拖拽锁",
                        icon = Icons.Rounded.PanTool,
                        active = dragLock,
                        enabled = canControl,
                        modifier = Modifier.weight(1f),
                        onClick = onToggleDragLock,
                    )
                } else {
                    PanelActionTile(
                        label = "放大镜",
                        icon = Icons.Rounded.Search,
                        active = loupeEnabled,
                        enabled = canControl,
                        modifier = Modifier.weight(1f),
                        onClick = onToggleLoupe,
                    )
                }
                PanelActionTile(
                    label = if (isZoomed) "${String.format("%.1f", zoomLevel)}×复位" else "画质安全",
                    icon = if (isZoomed) Icons.Rounded.ZoomOutMap else Icons.Rounded.Shield,
                    active = isZoomed || remote.privacyCurtainActive,
                    enabled = true,
                    modifier = Modifier.weight(1f),
                    onClick = if (isZoomed) onResetZoom else onOpenQualitySheet,
                )
                PanelActionTile(
                    label = if (isZoomed) "画质安全" else "收起",
                    icon = if (isZoomed) Icons.Rounded.Shield else Icons.Rounded.Close,
                    active = isZoomed && remote.privacyCurtainActive,
                    enabled = true,
                    modifier = Modifier.weight(1f),
                    onClick = if (isZoomed) onOpenQualitySheet else onDismiss,
                )
            }

            HorizontalDivider(color = StageColors.controlBorder.copy(alpha = 0.7f))

            // Row 3: In-Stream Personal Space Collaboration Capsule (ZERO stream interruption!)
            Text(
                text = "个人空间协同（不中断串流 · 直投当前桌面）",
                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                color = StageColors.muted,
            )
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                CollabCapsuleButton(
                    label = "发照片",
                    icon = Icons.Rounded.PhotoLibrary,
                    enabled = remote.viewTarget != null,
                    onClick = onSendPhotosToDesktop,
                )
                CollabCapsuleButton(
                    label = "发文件",
                    icon = Icons.Rounded.AttachFile,
                    enabled = remote.viewTarget != null,
                    onClick = onSendFilesToDesktop,
                )
                CollabCapsuleButton(
                    label = "推送剪贴板并粘贴",
                    icon = Icons.Rounded.ContentPaste,
                    enabled = snapshot.clipboard.canShare && canControl,
                    onClick = onPushClipboardAndPaste,
                )
                CollabCapsuleButton(
                    label = "拉取桌面剪贴板",
                    icon = Icons.Rounded.ContentCopy,
                    enabled = snapshot.clipboard.canPullText,
                    onClick = onPullDesktopClipboard,
                )
                CollabCapsuleButton(
                    label = "共享茶几",
                    icon = Icons.Rounded.TableRestaurant,
                    enabled = snapshot.table.loaded,
                    onClick = onOpenQuickCoffeeTable,
                )
            }
        }
    }
}

@Composable
private fun PanelActionTile(
    label: String,
    icon: ImageVector,
    active: Boolean,
    enabled: Boolean,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    Surface(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(12.dp),
        color = if (active) UnbezelColors.cobalt else StageColors.control,
        border = BorderStroke(1.dp, if (active) UnbezelColors.cobalt else StageColors.controlBorder),
        modifier = modifier.height(52.dp).semantics { selected = active },
    ) {
        Column(
            modifier = Modifier.fillMaxSize().padding(horizontal = 4.dp),
            verticalArrangement = Arrangement.Center,
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = label,
                tint = if (!enabled) StageColors.muted.copy(alpha = 0.5f) else Color.White,
                modifier = Modifier.size(18.dp),
            )
            Spacer(modifier = Modifier.height(2.dp))
            Text(
                text = label,
                style = MaterialTheme.typography.labelSmall.copy(
                    fontSize = 11.sp,
                    fontWeight = FontWeight.SemiBold,
                ),
                color = if (!enabled) StageColors.muted.copy(alpha = 0.5f) else Color.White,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun CollabCapsuleButton(
    label: String,
    icon: ImageVector,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    Surface(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(20.dp),
        color = if (enabled) UnbezelColors.cobalt.copy(alpha = 0.22f) else StageColors.control.copy(alpha = 0.5f),
        border = BorderStroke(
            1.dp,
            if (enabled) UnbezelColors.cobalt.copy(alpha = 0.7f) else StageColors.controlBorder.copy(alpha = 0.4f),
        ),
        modifier = Modifier.heightIn(min = 38.dp),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 11.dp, vertical = 7.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(5.dp),
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = if (enabled) Color(0xFF93C5FD) else StageColors.muted.copy(alpha = 0.5f),
                modifier = Modifier.size(15.dp),
            )
            Text(
                text = label,
                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                color = if (enabled) Color.White else StageColors.muted.copy(alpha = 0.5f),
                maxLines = 1,
            )
        }
    }
}

/**
 * Security, Privacy Curtain, Adaptive Display (phone-safe aspect clamping), Quality Mode,
 * Mini 2D Multi-Display Map, and Live Telemetry Sheet.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun RemoteQualityAndSecuritySheet(
    remote: RemoteUiSnapshot,
    isTablet: Boolean,
    videoSurfaceAttached: Boolean,
    viewportWidthDp: Int,
    viewportHeightDp: Int,
    density: Float,
    onSelectDisplay: (Int) -> Unit,
    onDismiss: () -> Unit,
) {
    val stream = remote.stream
    val activeRoute = remote.viewTarget
    val displayCount = max(remote.displays.size, remote.monitorCount).coerceAtLeast(1)

    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = UnbezelColors.cardSurface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .padding(horizontal = 20.dp, vertical = 10.dp),
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            Text(
                text = "安全与画质",
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                color = UnbezelColors.ink,
            )

            // 1. Privacy Curtain & Disconnect Auto-Lock (Session-level)
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            Icons.Rounded.Shield,
                            contentDescription = null,
                            tint = if (remote.privacyCurtainActive) UnbezelColors.okText else UnbezelColors.cobalt,
                            modifier = Modifier.size(18.dp),
                        )
                        Text(
                            text = "远控时开启隐私黑屏",
                            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                        )
                    }
                    Text(
                        text = if (remote.privacyCurtainSupported) {
                            if (remote.privacyCurtainActive) {
                                "已开启隐私黑屏遮罩（被控端连续按 Esc × 3 可物理退出）。"
                            } else {
                                "在被控端物理显示器叠加隐私遮罩，防止旁观者窥屏，断开自动撤除。"
                            }
                        } else {
                            "当前对端尚未开启远控隐私黑屏支持（可在电脑「设置 → 远程访问」配置）。"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }
                Switch(
                    checked = remote.privacyMaskDisplay || remote.privacyCurtainActive,
                    enabled = remote.canPreview && remote.privacyCurtainSupported,
                    onCheckedChange = { mask ->
                        MobileActions.setRemotePrivacyCurtain(
                            maskDisplay = mask,
                            lockOnDisconnect = remote.privacyLockOnDisconnect,
                        )
                    },
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = "断开远控后自动锁屏",
                        style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                    Text(
                        text = "会话结束或断线时自动锁定远端电脑屏幕，保护离席安全。",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }
                Switch(
                    checked = remote.privacyLockOnDisconnect,
                    enabled = remote.canPreview && remote.privacyCurtainSupported,
                    onCheckedChange = { lock ->
                        MobileActions.setRemotePrivacyCurtain(
                            maskDisplay = remote.privacyMaskDisplay || remote.privacyCurtainActive,
                            lockOnDisconnect = lock,
                        )
                    },
                )
            }

            HorizontalDivider(color = UnbezelColors.border)

            // 2. Stream Quality Mode (`智能混合` default / `清晰桌面` / `流畅视频`)
            Text(
                text = "画质模式",
                style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.muted,
            )
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                val currentMode = when (stream.mode) {
                    "", "hybrid_adaptive" -> "hybrid"
                    "lossless" -> "sharp"
                    else -> stream.mode
                }
                listOf(
                    "hybrid" to "智能混合",
                    "sharp" to "清晰桌面",
                    "video" to "流畅视频",
                ).forEach { (id, label) ->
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
                        modifier = Modifier.weight(1f).heightIn(min = 46.dp),
                        contentPadding = PaddingValues(horizontal = 6.dp),
                    ) {
                        Text(label, maxLines = 1, fontWeight = FontWeight.SemiBold)
                    }
                }
            }

            HorizontalDivider(color = UnbezelColors.border)

            // 3. Phone-safe Aspect-Clamped `适配本屏尺寸`
            val safeSpec = remember(viewportWidthDp, viewportHeightDp, density, isTablet) {
                RemoteInputHelpers.computeSafeAdaptiveDisplay(
                    viewportWidthDp = viewportWidthDp,
                    viewportHeightDp = viewportHeightDp,
                    density = density,
                    isTablet = isTablet,
                )
            }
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
                        text = if (isTablet) {
                            "按平板比例协商 ${safeSpec.width}×${safeSpec.height} HiDPI，断开后自动还原。"
                        } else {
                            "手机端安全夹紧至 ${safeSpec.width}×${safeSpec.height}（16:9 HiDPI），避免窄竖屏错位，断开自动还原。"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }
                Switch(
                    checked = stream.adaptiveResolution,
                    enabled = remote.canPreview,
                    onCheckedChange = { enabled ->
                        MobileActions.setAdaptiveDisplay(
                            enabled = enabled,
                            width = safeSpec.width,
                            height = safeSpec.height,
                            scaleFactor = safeSpec.scaleFactor,
                            displayIndex = stream.displayIndex,
                        )
                    },
                )
            }

            // 4. Remote Audio
            HorizontalDivider(color = UnbezelColors.border)
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = "远端声音（AAudio 低延迟）",
                        style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                    Text(
                        text = if (stream.audioSupported) {
                            if (stream.audioMuted) "默认静音，开启后在本机播放电脑声音。" else "正在播放远端声音。"
                        } else {
                            "当前会话暂不支持远端音频。"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }
                Switch(
                    checked = stream.audioSupported && !stream.audioMuted,
                    enabled = stream.audioSupported && stream.active,
                    onCheckedChange = { unmuted -> MobileActions.setRemoteAudioMuted(!unmuted) },
                )
            }

            // 5. Multi-Display Mini 2D Map
            if (displayCount > 1) {
                HorizontalDivider(color = UnbezelColors.border)
                Text(
                    text = "多显示器（三指左右轻扫也可快速切屏）",
                    style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.muted,
                )
                MiniMultiDisplayMap(
                    displays = remote.displays,
                    monitorCount = displayCount,
                    activeDisplayIndex = stream.displayIndex,
                    darkSurface = false,
                    onSelectDisplay = onSelectDisplay,
                )
            }

            // 6. Real-Time Telemetry Diagnostics
            HorizontalDivider(color = UnbezelColors.border)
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
                if (stream.codec.isNotBlank()) {
                    if (isNotEmpty()) append(" · ")
                    append(stream.codec)
                }
                if (stream.transport.isNotBlank()) {
                    if (isNotEmpty()) append(" · ")
                    append(stream.transport)
                }
                if (videoSurfaceAttached) {
                    if (isNotEmpty()) append(" · ")
                    append("GLES3 零拷贝")
                }
                if (isEmpty()) append("等待实时流首帧…")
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
                        onDismiss()
                        MobileActions.requestScreenshot()
                    },
                    enabled = remote.canPreview,
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier.weight(1f).heightIn(min = 46.dp),
                ) { Text("刷新静态帧") }
                TextButton(
                    onClick = onDismiss,
                    modifier = Modifier.heightIn(min = 46.dp),
                ) { Text("关闭") }
            }
        }
    }
}

/**
 * Lightweight in-stream Shared Coffee Table sheet so users can drop notes/files or fetch cards
 * during an active remote desktop session without interrupting the stream.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun InStreamCoffeeTableSheet(
    table: CoffeeTableUiSnapshot,
    previews: Map<String, Bitmap>,
    onPickPhotosForTable: (circleId: String) -> Unit,
    onPickFilesForTable: (circleId: String) -> Unit,
    onDismiss: () -> Unit,
) {
    var noteDraft by remember { mutableStateOf("") }
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = Color(0xFFFAF8F3),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 18.dp, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = table.activeCircleTitle.ifBlank { "共享茶几" },
                        style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                        color = UnbezelColors.ink,
                    )
                    Text(
                        text = "不中断远控串流 · ${table.cards.size} 项内容",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }
                TextButton(onClick = { MobileActions.tableRefresh() }) { Text("刷新") }
                TextButton(onClick = onDismiss) { Text("收起") }
            }

            if (table.ready && table.activeCircleId.isNotBlank()) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedTextField(
                        value = noteDraft,
                        onValueChange = { noteDraft = it },
                        placeholder = { Text("快速写便签放到茶几…") },
                        singleLine = true,
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.weight(1f),
                    )
                    Button(
                        onClick = {
                            val text = noteDraft.trim()
                            if (text.isNotEmpty()) {
                                noteDraft = ""
                                MobileActions.tablePostNote(
                                    circle = table.activeCircleId,
                                    text = text,
                                    requestId = "quick-${System.currentTimeMillis()}",
                                )
                            }
                        },
                        enabled = noteDraft.isNotBlank(),
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.heightIn(min = 52.dp),
                    ) { Text("放入") }
                }

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    OutlinedButton(
                        onClick = { onPickPhotosForTable(table.activeCircleId) },
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.weight(1f).heightIn(min = 44.dp),
                    ) {
                        Icon(Icons.Rounded.PhotoLibrary, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("放照片")
                    }
                    Button(
                        onClick = { onPickFilesForTable(table.activeCircleId) },
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier.weight(1f).heightIn(min = 44.dp),
                    ) {
                        Icon(Icons.Rounded.AttachFile, contentDescription = null, modifier = Modifier.size(16.dp))
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("放文件")
                    }
                }
            }

            if (table.cards.isEmpty()) {
                Text(
                    text = if (table.ready) table.emptySubtitle else table.emptyTitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                    modifier = Modifier.padding(vertical = 12.dp),
                )
            } else {
                LazyColumn(
                    modifier = Modifier.fillMaxWidth().heightIn(max = 260.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    items(table.cards.take(12), key = { it.key }) { card ->
                        Surface(
                            shape = RoundedCornerShape(12.dp),
                            color = Color.White,
                            border = BorderStroke(1.dp, UnbezelColors.border),
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Row(
                                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
                                val thumb = previews[card.key]
                                if (thumb != null) {
                                    val thumbBmp = remember(thumb) { thumb.asImageBitmap() }
                                    Image(
                                        bitmap = thumbBmp,
                                        contentDescription = card.name,
                                        contentScale = ContentScale.Crop,
                                        modifier = Modifier
                                            .size(40.dp)
                                            .clip(RoundedCornerShape(8.dp)),
                                    )
                                }
                                Column(modifier = Modifier.weight(1f)) {
                                    Text(
                                        text = card.name.ifBlank { card.text.take(40) },
                                        style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                                        color = UnbezelColors.ink,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    Text(
                                        text = card.metaText.ifBlank { card.owner },
                                        style = MaterialTheme.typography.bodySmall,
                                        color = UnbezelColors.muted,
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                }
                                if (card.primaryActionLabel.isNotBlank() && card.kind != "note" && !card.offline) {
                                    OutlinedButton(
                                        onClick = { MobileActions.tableTakeCard(card.circle, card.key) },
                                        shape = RoundedCornerShape(8.dp),
                                        contentPadding = PaddingValues(horizontal = 10.dp, vertical = 4.dp),
                                    ) { Text(card.primaryActionLabel) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/**
 * Full-featured collapsible Shortcut Bar with sticky modifiers (Ctrl/Alt/Shift/Cmd|Win),
 * Launcher, App Switcher, Task Manager, Arrows, expandable F1–F12 row, Lock Screen,
 * Windows SAS (`Ctrl+Alt+Del`), and Emergency Release All Keys.
 */
@Composable
internal fun RemoteShortcutBar(
    enabled: Boolean,
    isMacTarget: Boolean,
    stickyCtrl: Boolean,
    stickyAlt: Boolean,
    stickyShift: Boolean,
    stickyMeta: Boolean,
    onKey: (String) -> Unit,
    onHotkey: (List<String>, String) -> Unit,
    onToggleCtrl: () -> Unit,
    onToggleAlt: () -> Unit,
    onToggleShift: () -> Unit,
    onToggleMeta: () -> Unit,
    onReleaseAll: () -> Unit,
) {
    var showFnKeys by remember { mutableStateOf(false) }
    val primaryMod = if (isMacTarget) "MetaLeft" else "ControlLeft"

    Surface(
        color = Color(0xFF141A26).copy(alpha = 0.92f),
        border = BorderStroke(0.5.dp, StageColors.controlBorder),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(modifier = Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState())
                    .padding(horizontal = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                ShortcutChip("Esc", enabled = enabled) { onKey("Escape") }
                ShortcutChip("Tab", enabled = enabled) { onKey("Tab") }
                ShortcutChip("Ctrl", enabled = enabled, active = stickyCtrl, onClick = onToggleCtrl)
                ShortcutChip(if (isMacTarget) "Opt" else "Alt", enabled = enabled, active = stickyAlt, onClick = onToggleAlt)
                ShortcutChip("Shift", enabled = enabled, active = stickyShift, onClick = onToggleShift)
                ShortcutChip(if (isMacTarget) "Cmd" else "Win", enabled = enabled, active = stickyMeta, onClick = onToggleMeta)
                ShortcutChip(if (isMacTarget) "启动台" else "开始", enabled = enabled) {
                    if (isMacTarget) onHotkey(listOf("MetaLeft"), "Space") else onKey("MetaLeft")
                }
                ShortcutChip(if (isMacTarget) "Cmd+Tab" else "Alt+Tab", enabled = enabled) {
                    onHotkey(listOf(if (isMacTarget) "MetaLeft" else "AltLeft"), "Tab")
                }
                ShortcutChip("任务管理", enabled = enabled) {
                    if (isMacTarget) {
                        onHotkey(listOf("MetaLeft", "AltLeft"), "Escape")
                    } else {
                        onHotkey(listOf("ControlLeft", "ShiftLeft"), "Escape")
                    }
                }
                ShortcutChip("复制", enabled = enabled) { onHotkey(listOf(primaryMod), "KeyC") }
                ShortcutChip("粘贴", enabled = enabled) { onHotkey(listOf(primaryMod), "KeyV") }
                ShortcutChip("撤销", enabled = enabled) { onHotkey(listOf(primaryMod), "KeyZ") }
                ShortcutChip("↑", enabled = enabled) { onKey("ArrowUp") }
                ShortcutChip("↓", enabled = enabled) { onKey("ArrowDown") }
                ShortcutChip("←", enabled = enabled) { onKey("ArrowLeft") }
                ShortcutChip("→", enabled = enabled) { onKey("ArrowRight") }
                ShortcutChip("F1–F12", enabled = enabled, active = showFnKeys) { showFnKeys = !showFnKeys }
                ShortcutChip("锁屏", enabled = enabled) {
                    if (isMacTarget) {
                        onHotkey(listOf("ControlLeft", "MetaLeft"), "KeyQ")
                    } else {
                        onHotkey(listOf("MetaLeft"), "KeyL")
                    }
                }
                if (!isMacTarget) {
                    ShortcutChip("Ctrl+Alt+Del", enabled = enabled) {
                        onHotkey(listOf("ControlLeft", "AltLeft"), "Delete")
                    }
                }
                ShortcutChip("释放全部按键", enabled = true, onClick = onReleaseAll)
            }

            if (showFnKeys) {
                Spacer(modifier = Modifier.height(6.dp))
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .horizontalScroll(rememberScrollState())
                        .padding(horizontal = 10.dp),
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    for (n in 1..12) {
                        ShortcutChip("F$n", enabled = enabled) { onKey("F$n") }
                    }
                    ShortcutChip("Home", enabled = enabled) { onKey("Home") }
                    ShortcutChip("End", enabled = enabled) { onKey("End") }
                    ShortcutChip("PgUp", enabled = enabled) { onKey("PageUp") }
                    ShortcutChip("PgDn", enabled = enabled) { onKey("PageDown") }
                    ShortcutChip("Del", enabled = enabled) { onKey("Delete") }
                }
            }
        }
    }
}

@Composable
private fun ShortcutChip(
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
            disabledContainerColor = StageColors.control.copy(alpha = 0.45f),
            disabledContentColor = StageColors.muted,
        ),
        modifier = Modifier.height(38.dp).semantics { selected = active },
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold, fontSize = 12.sp),
            maxLines = 1,
        )
    }
}

/**
 * Floating soft-keyboard text bar routing through `nativeSendInputText` (`ControlMessage::InputText`)
 * with reliable empty-field Backspace and Enter passthrough via a zero-width sentinel character.
 */
@Composable
internal fun RemoteImeInputBar(
    enabled: Boolean,
    onSendText: (String) -> Unit,
    onSendBackspace: () -> Unit,
    onSendEnter: () -> Unit,
    onClose: () -> Unit,
) {
    val sentinel = "\u200B"
    var fieldValue by remember { mutableStateOf(sentinel) }
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { runCatching { focus.requestFocus() } }

    Surface(
        color = Color(0xFF141A26).copy(alpha = 0.95f),
        border = BorderStroke(0.5.dp, StageColors.controlBorder),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 10.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedTextField(
                value = fieldValue,
                onValueChange = { next ->
                    if (next.isEmpty()) {
                        // User pressed Backspace when input was logically empty -> forward remote Backspace!
                        onSendBackspace()
                        fieldValue = sentinel
                    } else if (!next.startsWith(sentinel)) {
                        fieldValue = sentinel + next
                    } else {
                        fieldValue = next
                    }
                },
                placeholder = { Text("输入文字发送至桌面（空时退格/回车透传）", fontSize = 12.sp) },
                singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                keyboardActions = KeyboardActions(
                    onSend = {
                        val payload = fieldValue.removePrefix(sentinel)
                        if (payload.isNotEmpty()) {
                            fieldValue = sentinel
                            onSendText(payload)
                        } else {
                            onSendEnter()
                        }
                    },
                ),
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
                modifier = Modifier
                    .weight(1f)
                    .focusRequester(focus)
                    .onPreviewKeyEvent { ev ->
                        if (ev.type == KeyEventType.KeyDown) {
                            val payload = fieldValue.removePrefix(sentinel)
                            if (payload.isEmpty() && ev.nativeKeyEvent.keyCode == AndroidKeyEvent.KEYCODE_DEL) {
                                onSendBackspace()
                                return@onPreviewKeyEvent true
                            }
                            if (payload.isEmpty() &&
                                (ev.nativeKeyEvent.keyCode == AndroidKeyEvent.KEYCODE_ENTER ||
                                    ev.nativeKeyEvent.keyCode == AndroidKeyEvent.KEYCODE_NUMPAD_ENTER)
                            ) {
                                onSendEnter()
                                return@onPreviewKeyEvent true
                            }
                        }
                        false
                    },
            )
            Button(
                onClick = {
                    val payload = fieldValue.removePrefix(sentinel)
                    if (payload.isNotEmpty()) {
                        fieldValue = sentinel
                        onSendText(payload)
                    } else {
                        onSendEnter()
                    }
                },
                enabled = enabled,
                shape = RoundedCornerShape(10.dp),
                modifier = Modifier.heightIn(min = 48.dp),
            ) {
                val hasText = fieldValue.removePrefix(sentinel).isNotEmpty()
                Text(if (hasText) "发送" else "回车")
            }
            IconButton(onClick = onClose, modifier = Modifier.size(40.dp)) {
                Icon(Icons.Rounded.Close, contentDescription = "关闭键盘", tint = StageColors.muted)
            }
        }
    }
}

/**
 * Security-hardened Lock-Screen Unlock Bar automatically surfaced when `remote.screenLocked == true`.
 * Disables IME suggestions/autocorrect and sends each character key-by-key via standard keycodes,
 * plus provides a Windows `安全选项 (Ctrl+Alt+Del)` SAS button.
 */
@Composable
internal fun SecureLockScreenBar(
    isMacTarget: Boolean,
    enabled: Boolean,
    onSubmitKeyByKey: (String) -> Unit,
    onSendBackspace: () -> Unit,
    onSendEnter: () -> Unit,
    onSendWindowsSas: () -> Unit,
    onDismiss: () -> Unit,
) {
    var password by remember { mutableStateOf("") }
    Surface(
        color = Color(0xFF141A26).copy(alpha = 0.96f),
        border = BorderStroke(1.dp, UnbezelColors.cobalt.copy(alpha = 0.7f)),
        shape = RoundedCornerShape(topStart = 16.dp, topEnd = 16.dp),
        modifier = Modifier.fillMaxWidth(),
    ) {
        Column(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 10.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Icon(Icons.Rounded.Lock, contentDescription = null, tint = StageColors.warn, modifier = Modifier.size(16.dp))
                Text(
                    text = "远端已锁屏 · 安全逐键解锁（禁用联想与剪贴板）",
                    style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = StageColors.text,
                    modifier = Modifier.weight(1f),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                if (!isMacTarget) {
                    Surface(
                        onClick = onSendWindowsSas,
                        enabled = enabled,
                        shape = RoundedCornerShape(8.dp),
                        color = UnbezelColors.cobalt.copy(alpha = 0.25f),
                        border = BorderStroke(1.dp, UnbezelColors.cobalt),
                    ) {
                        Row(
                            modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(4.dp),
                        ) {
                            Icon(
                                Icons.Rounded.AdminPanelSettings,
                                contentDescription = null,
                                tint = Color(0xFF93C5FD),
                                modifier = Modifier.size(14.dp),
                            )
                            Text(
                                text = "Ctrl+Alt+Del",
                                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                                color = StageColors.text,
                            )
                        }
                    }
                }
                IconButton(onClick = onDismiss, modifier = Modifier.size(28.dp)) {
                    Icon(Icons.Rounded.Close, contentDescription = "隐藏锁屏解锁条", tint = StageColors.muted, modifier = Modifier.size(16.dp))
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                OutlinedTextField(
                    value = password,
                    onValueChange = { password = it },
                    placeholder = { Text("输入电脑锁屏密码", fontSize = 13.sp) },
                    singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(
                        autoCorrectEnabled = false,
                        keyboardType = KeyboardType.Password,
                        imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(
                        onDone = {
                            if (password.isNotEmpty()) {
                                val pwd = password
                                password = ""
                                onSubmitKeyByKey(pwd)
                            } else {
                                onSendEnter()
                            }
                        },
                    ),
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
                    modifier = Modifier
                        .weight(1f)
                        .onPreviewKeyEvent { ev ->
                            if (ev.type == KeyEventType.KeyDown &&
                                password.isEmpty() &&
                                ev.nativeKeyEvent.keyCode == AndroidKeyEvent.KEYCODE_DEL
                            ) {
                                onSendBackspace()
                                true
                            } else {
                                false
                            }
                        },
                )
                Button(
                    onClick = {
                        if (password.isNotEmpty()) {
                            val pwd = password
                            password = ""
                            onSubmitKeyByKey(pwd)
                        } else {
                            onSendEnter()
                        }
                    },
                    enabled = enabled,
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier.heightIn(min = 48.dp),
                ) {
                    Text(if (password.isNotEmpty()) "解锁" else "回车")
                }
            }
        }
    }
}

/** Dismissible amber banner surfacing Windows UIPI elevation hints (`inputFeedback`) or control preemption. */
@Composable
internal fun RemoteWarningBanner(
    text: String,
    modifier: Modifier = Modifier,
    onDismiss: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(12.dp),
        color = Color(0xFF451A03).copy(alpha = 0.92f),
        border = BorderStroke(1.dp, StageColors.warn.copy(alpha = 0.65f)),
        modifier = modifier.padding(horizontal = 14.dp),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Icon(
                imageVector = Icons.Rounded.WarningAmber,
                contentDescription = null,
                tint = StageColors.warn,
                modifier = Modifier.size(18.dp),
            )
            Text(
                text = text,
                style = MaterialTheme.typography.bodySmall,
                color = Color(0xFFFEF3C7),
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            IconButton(onClick = onDismiss, modifier = Modifier.size(26.dp)) {
                Icon(Icons.Rounded.Close, contentDescription = "关闭提示", tint = StageColors.warn, modifier = Modifier.size(15.dp))
            }
        }
    }
}

@Composable
internal fun WorkspaceSwitcherStrip(
    items: List<WorkspaceSwitcherItemUi>,
    highlightIndex: Int,
    onSelect: (WorkspaceSwitcherItemUi) -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .horizontalScroll(rememberScrollState())
            .padding(horizontal = 10.dp, vertical = 4.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        items.forEachIndexed { idx, item ->
            val selected = item.active || idx == highlightIndex
            val bg = if (selected) UnbezelColors.cobalt else StageColors.control
            val border = if (selected) UnbezelColors.cobalt else StageColors.controlBorder
            Row(
                modifier = Modifier
                    .heightIn(min = 34.dp)
                    .clip(RoundedCornerShape(18.dp))
                    .background(bg)
                    .border(1.dp, border, RoundedCornerShape(18.dp))
                    .clickable { onSelect(item) }
                    .padding(horizontal = 10.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(5.dp),
            ) {
                Box(
                    modifier = Modifier
                        .size(6.dp)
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
                    modifier = Modifier.size(14.dp),
                )
                Text(
                    text = item.displayName,
                    style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                    color = Color.White,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}
