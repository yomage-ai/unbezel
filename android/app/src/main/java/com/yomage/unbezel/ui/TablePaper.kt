package com.yomage.unbezel.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp

/** Warm paper colours of the desktop's full-screen table. */
internal object TablePaper {
    val bar = Color(0xFFFFFDF8)
    val floating = Color(0xFFFFFEFA)
    val edge = Color(0xFFE5DDCB)
    val ink = Color(0xFF2B271D)
    val muted = Color(0xFF6F6A62)
    val shadow = Color(0xFF3A2914)
}

/** Paper with light falling in from the upper left, as in `paint_full_tabletop_backdrop`. */
internal fun Modifier.tablePaper(): Modifier = drawBehind {
    drawRect(
        Brush.linearGradient(
            0f to Color(0xFFEAE6DC),
            0.34f to Color(0xFFF7F4EC),
            0.68f to Color(0xFFF2EFE7),
            1f to Color(0xFFE8E4DA),
        ),
    )
    drawRect(
        Brush.radialGradient(
            colors = listOf(Color(0xB8FFFDF7), Color(0x00FFFDF7)),
            center = Offset(size.width * 0.25f, size.height * 0.12f),
            radius = size.maxDimension.coerceAtLeast(1f) * 0.6f,
        ),
    )
}

/** A control floating above the table. */
@Composable
internal fun PaperCapsule(
    modifier: Modifier = Modifier,
    minHeight: Dp = 48.dp,
    content: @Composable BoxScope.() -> Unit,
) {
    val shape = RoundedCornerShape(28.dp)
    Surface(
        shape = shape,
        color = TablePaper.floating,
        border = BorderStroke(1.dp, TablePaper.edge),
        modifier = modifier.softShadow(6.dp, shape, TablePaper.shadow),
    ) {
        Box(
            modifier = Modifier.heightIn(min = minHeight),
            contentAlignment = Alignment.Center,
            content = content,
        )
    }
}
