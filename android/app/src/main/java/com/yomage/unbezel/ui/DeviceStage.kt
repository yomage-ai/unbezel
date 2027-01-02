package com.yomage.unbezel.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.DarkMode
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.DpSize
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

/** One screen on the stage. This phone has no [key] and cannot be selected. */
internal data class StageScreen(
    val key: String?,
    val name: String,
    val kind: String,
    val standby: Boolean = false,
    val screenOff: Boolean = false,
    val streaming: Boolean = false,
)

private val Glass = Brush.linearGradient(
    0f to Color(0xFF0F2BB8),
    0.45f to Color(0xFF284EF5),
    1f to Color(0xFF8FB0FF),
)
private val StandbyGlass = Brush.linearGradient(
    0f to Color(0xFF334155),
    0.5f to Color(0xFF475569),
    1f to Color(0xFF7B93C9),
)
private val Seam = Color(0xFFAFC0FF)

private fun sizeOf(kind: String): DpSize = when (kind) {
    "mobile" -> DpSize(44.dp, 82.dp)
    "mac" -> DpSize(96.dp, 64.dp)
    else -> DpSize(122.dp, 78.dp)
}

/**
 * Shows which devices are connected and which one the row below acts on. Positions are arranged on
 * the desktop. The phone only receives the roster, so this order carries no layout.
 */
@Composable
internal fun DeviceStage(
    screens: List<StageScreen>,
    selectedKey: String?,
    onSelect: (String) -> Unit,
    hint: (@Composable () -> Unit)? = null,
) {
    val shape = RoundedCornerShape(16.dp)
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(shape)
            .background(UnbezelColors.canvasBg)
            .stageBackdrop()
            .border(BorderStroke(1.dp, UnbezelColors.border), shape)
            .heightIn(min = 172.dp)
            .padding(vertical = 18.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(14.dp, Alignment.CenterVertically),
    ) {
        Row(
            modifier = Modifier
                .horizontalScroll(rememberScrollState())
                .padding(horizontal = 16.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            screens.forEachIndexed { index, screen ->
                if (index > 0) {
                    Spacer(
                        modifier = Modifier
                            .padding(horizontal = 4.dp)
                            .size(width = 10.dp, height = 3.dp)
                            .background(Seam, RoundedCornerShape(2.dp)),
                    )
                }
                ScreenFrame(screen, selected = screen.key != null && screen.key == selectedKey, onSelect = onSelect)
            }
        }
        hint?.invoke()
    }
}

@Composable
private fun ScreenFrame(screen: StageScreen, selected: Boolean, onSelect: (String) -> Unit) {
    val outer = RoundedCornerShape(12.dp)
    val glass = RoundedCornerShape(8.dp)
    val key = screen.key
    Box(
        modifier = Modifier
            .border(2.dp, if (selected) UnbezelColors.cobalt else Color.Transparent, outer)
            .clip(outer)
            .then(if (key == null) Modifier else Modifier.selectable(selected = selected, onClick = { onSelect(key) }))
            .padding(4.dp),
    ) {
        Box(
            modifier = Modifier
                .size(sizeOf(screen.kind))
                .softShadow(6.dp, glass)
                .clip(glass)
                .background(if (screen.standby) StandbyGlass else Glass)
                .then(
                    if (screen.screenOff) {
                        Modifier.background(Color(0xFF0F131C).copy(alpha = 0.55f))
                    } else {
                        Modifier
                    },
                )
                .border(3.dp, Color(0xFF171B26), glass)
                .padding(horizontal = 6.dp, vertical = 5.dp),
        ) {
            if (screen.streaming) {
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .size(8.dp)
                        .clip(CircleShape)
                        .background(StageColors.ok)
                        .border(1.dp, Color.White.copy(alpha = 0.9f), CircleShape),
                )
            } else if (screen.screenOff) {
                Icon(
                    imageVector = Icons.Rounded.DarkMode,
                    contentDescription = "已息屏",
                    tint = Color.White.copy(alpha = 0.88f),
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .size(11.dp),
                )
            } else if (screen.standby) {
                Box(
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .size(7.dp)
                        .clip(CircleShape)
                        .background(Color.White.copy(alpha = 0.85f))
                        .border(1.dp, UnbezelColors.cobalt.copy(alpha = 0.85f), CircleShape),
                )
            }
            Text(
                text = screen.name,
                style = MaterialTheme.typography.labelSmall.copy(fontSize = 10.sp, fontWeight = FontWeight.SemiBold),
                color = Color.White,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.align(Alignment.BottomStart),
            )
        }
    }
}

/** The desktop canvas: a light dot grid with a cobalt glow in the middle. */
private fun Modifier.stageBackdrop(): Modifier = drawBehind {
    val step = 18.dp.toPx()
    val dot = Color(0xFFC9D2E6)
    var y = step / 2
    while (y < size.height) {
        var x = step / 2
        while (x < size.width) {
            drawCircle(dot, radius = 1.dp.toPx(), center = Offset(x, y))
            x += step
        }
        y += step
    }
    drawRect(
        Brush.radialGradient(
            colors = listOf(Color(0x2E284EF5), Color(0x00284EF5)),
            center = Offset(size.width / 2, size.height * 0.55f),
            radius = (size.width * 0.45f).coerceAtLeast(1f),
        ),
    )
}
