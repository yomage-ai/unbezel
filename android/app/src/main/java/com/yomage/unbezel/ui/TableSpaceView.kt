package com.yomage.unbezel.ui

import android.graphics.Bitmap
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectDragGesturesAfterLongPress
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.FitScreen
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChanged
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import com.yomage.unbezel.TableCardUi

private const val CANVAS_WIDTH = 650f
private const val CARD_WIDTH = 166f
private const val CARD_HEIGHT = 230f
private const val CARD_SCALE = 0.86f
private const val MIN_ZOOM = 0.45f
private const val MAX_ZOOM = 2.5f

/** The shared arrangement. Hold a card to pick it up, release it in place for its menu. */
@Composable
internal fun TableSpaceView(
    cards: List<TableCardUi>,
    previews: Map<String, Bitmap>,
    selecting: Boolean,
    selectedKeys: Set<String>,
    onClick: (TableCardUi) -> Unit,
    onMenu: (TableCardUi) -> Unit,
    onPrimaryAction: (TableCardUi) -> Unit,
    onMove: (TableCardUi, x: Float, y: Float) -> Unit,
    /** Space covered by the floating controls. */
    insets: PaddingValues,
) {
    val ordered = remember(cards) { cards.sortedBy { it.layer } }
    var draggedKey by remember { mutableStateOf<String?>(null) }
    var dragged by remember { mutableStateOf(Offset.Zero) }
    val haptics = LocalHapticFeedback.current

    BoxWithConstraints(modifier = Modifier.fillMaxSize()) {
        val fit = (maxWidth.value / CANVAS_WIDTH).coerceIn(MIN_ZOOM, MAX_ZOOM)
        var zoom by remember { mutableFloatStateOf(fit) }
        val top = insets.calculateTopPadding()
        val bottom = insets.calculateBottomPadding()
        val canvasHeight = maxOf(
            (maxHeight - top - bottom).value,
            ((ordered.maxOfOrNull { it.spatialY } ?: 0f) + CARD_HEIGHT * CARD_SCALE + 80f) * zoom,
        )

        Box(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .horizontalScroll(rememberScrollState())
                .pointerInput(Unit) {
                    awaitEachGesture {
                        awaitFirstDown(requireUnconsumed = false)
                        do {
                            val event = awaitPointerEvent()
                            if (event.changes.count { it.pressed } >= 2) {
                                val change = event.calculateZoom()
                                if (change != 1f && change.isFinite()) {
                                    zoom = (zoom * change).coerceIn(MIN_ZOOM, MAX_ZOOM)
                                    event.changes.forEach { if (it.positionChanged()) it.consume() }
                                }
                            }
                        } while (event.changes.any { it.pressed })
                    }
                },
        ) {
            Box(
                modifier = Modifier
                    .padding(top = top, bottom = bottom)
                    .width((CANVAS_WIDTH * zoom).dp)
                    .height(canvasHeight.dp),
            ) {
                ordered.forEach { card ->
                    key(card.key) {
                        val current by rememberUpdatedState(card)
                        val lifted = draggedKey == card.key
                        val x = card.spatialX + if (lifted) dragged.x else 0f
                        val y = card.spatialY + if (lifted) dragged.y else 0f
                        TableCardTile(
                            card = card,
                            preview = previews[card.key],
                            selecting = selecting,
                            selected = card.key in selectedKeys,
                            onClick = { onClick(card) },
                            onMenu = { onMenu(card) },
                            onPrimaryAction = { onPrimaryAction(card) },
                            modifier = Modifier
                                .zIndex(if (lifted) 1f else 0f)
                                .offset(x = (x * zoom).dp, y = (y * zoom).dp)
                                .width(CARD_WIDTH.dp)
                                .graphicsLayer {
                                    transformOrigin = TransformOrigin(0f, 0f)
                                    scaleX = CARD_SCALE * zoom
                                    scaleY = CARD_SCALE * zoom
                                    alpha = if (lifted) 0.92f else 1f
                                },
                            gesture = if (selecting) null else Modifier.pointerInput(card.key) {
                                detectDragGesturesAfterLongPress(
                                    onDragStart = {
                                        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
                                        dragged = Offset.Zero
                                        draggedKey = card.key
                                    },
                                    onDrag = { change, amount ->
                                        change.consume()
                                        // Pointer distances are measured before the layer's scale.
                                        dragged += amount * (CARD_SCALE / density)
                                    },
                                    onDragEnd = {
                                        val offset = dragged
                                        if (offset.getDistance() < viewConfiguration.touchSlop / density) {
                                            onMenu(current)
                                        } else {
                                            onMove(current, current.spatialX + offset.x, current.spatialY + offset.y)
                                        }
                                        draggedKey = null
                                        dragged = Offset.Zero
                                    },
                                    onDragCancel = {
                                        draggedKey = null
                                        dragged = Offset.Zero
                                    },
                                )
                            },
                        )
                    }
                }
            }
        }

        PaperCapsule(
            minHeight = 40.dp,
            modifier = Modifier
                .align(Alignment.BottomEnd)
                .padding(end = 14.dp, bottom = bottom),
        ) {
            IconButton(onClick = { zoom = fit }) {
                Icon(Icons.Rounded.FitScreen, contentDescription = "适应屏幕", tint = TablePaper.ink)
            }
        }
    }
}
