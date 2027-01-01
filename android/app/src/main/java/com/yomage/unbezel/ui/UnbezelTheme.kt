package com.yomage.unbezel.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBars
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.Devices
import androidx.compose.material.icons.rounded.LaptopMac
import androidx.compose.material.icons.rounded.PhoneAndroid
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.R

@Immutable
data class UnbezelExtendedColors(
    val cobalt: Color,
    val cobaltSoft: Color,
    val canvasBg: Color,
    val cardSurface: Color,
    val cardAlt: Color,
    val ink: Color,
    val muted: Color,
    val border: Color,
    val borderStrong: Color,
    val okText: Color,
    val okSoft: Color,
    val warnText: Color,
    val warnSoft: Color,
    val err: Color,
    val errSoft: Color,
)

/** Same values as `unbezel_theme` on the desktop, which is light in every system appearance. */
private val BrandColors = UnbezelExtendedColors(
    cobalt = Color(0xFF284EF5),
    cobaltSoft = Color(0xFFE9EEFF),
    canvasBg = Color(0xFFF7F9FC),
    cardSurface = Color(0xFFFFFFFF),
    cardAlt = Color(0xFFF0F3F9),
    ink = Color(0xFF14161C),
    muted = Color(0xFF667085),
    border = Color(0xFFE5E9F0),
    borderStrong = Color(0xFFD0D5DD),
    okText = Color(0xFF067647),
    okSoft = Color(0xFFECFDF3),
    warnText = Color(0xFF93370D),
    warnSoft = Color(0xFFFFFAEB),
    err = Color(0xFFF04438),
    errSoft = Color(0xFFFEF3F2),
)

/** The remote screen is the one dark surface, like the desktop's remote window stage (`#0F131C`). */
internal object StageColors {
    val background = Color(0xFF0F131C)
    val control = Color(0xFF1A202E)
    val controlBorder = Color(0xFF2F384E)
    val text = Color(0xFFFFFFFF)
    val muted = Color(0xFF94A3B8)
    val ok = Color(0xFF6CE9A6)
    val warn = Color(0xFFFEC84B)
}

val LocalUnbezelColors = staticCompositionLocalOf { BrandColors }

val UnbezelColors: UnbezelExtendedColors
    @Composable get() = LocalUnbezelColors.current

@Composable
fun UnbezelTheme(content: @Composable () -> Unit) {
    val ext = BrandColors
    val colorScheme = lightColorScheme(
        primary = ext.cobalt,
        onPrimary = Color.White,
        primaryContainer = ext.cobaltSoft,
        onPrimaryContainer = ext.cobalt,
        secondaryContainer = ext.cobaltSoft,
        onSecondaryContainer = ext.cobalt,
        background = ext.canvasBg,
        onBackground = ext.ink,
        surface = ext.cardSurface,
        onSurface = ext.ink,
        surfaceVariant = ext.cardAlt,
        onSurfaceVariant = ext.muted,
        surfaceContainer = ext.cardSurface,
        surfaceContainerHigh = ext.cardSurface,
        surfaceContainerHighest = ext.cardAlt,
        outline = ext.borderStrong,
        outlineVariant = ext.border,
        error = ext.err,
        onError = Color.White,
    )
    CompositionLocalProvider(LocalUnbezelColors provides ext) {
        MaterialTheme(
            colorScheme = colorScheme,
            content = content,
        )
    }
}

/** A tinted shadow. Android 8 has no shadow colours and falls back to plain black. */
internal fun Modifier.softShadow(elevation: Dp, shape: Shape, color: Color = Color(0xFF0F172A)): Modifier =
    shadow(
        elevation = elevation,
        shape = shape,
        clip = false,
        ambientColor = color.copy(alpha = 0.28f),
        spotColor = color.copy(alpha = 0.28f),
    )

@Composable
fun UnbezelCard(
    modifier: Modifier = Modifier,
    containerColor: Color = UnbezelColors.cardSurface,
    borderColor: Color = UnbezelColors.border.copy(alpha = 0.7f),
    content: @Composable ColumnScope.() -> Unit,
) {
    val shape = RoundedCornerShape(16.dp)
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .softShadow(6.dp, shape),
        shape = shape,
        color = containerColor,
        border = BorderStroke(1.dp, borderColor),
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(14.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
            content = content,
        )
    }
}

/** Fixed top row of a page. [title] defaults to the brand logo. */
@Composable
internal fun PageHeader(
    title: String? = null,
    leading: (@Composable () -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit = {},
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(UnbezelColors.canvasBg)
            .windowInsetsPadding(WindowInsets.statusBars)
            .heightIn(min = 56.dp)
            .padding(start = if (leading == null) 18.dp else 4.dp, end = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        leading?.invoke()
        Box(modifier = Modifier.weight(1f)) {
            if (title == null) {
                Image(
                    painter = painterResource(R.drawable.unbezel_logo),
                    contentDescription = "Unbezel",
                    modifier = Modifier.size(width = 128.dp, height = 28.dp),
                )
            } else {
                Text(
                    text = title,
                    style = MaterialTheme.typography.titleLarge.copy(fontWeight = FontWeight.Bold),
                    color = UnbezelColors.ink,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        actions()
    }
}

/** The one main action of a card, or a neutral action beside it. */
@Composable
internal fun ActionButton(
    label: String,
    icon: ImageVector?,
    primary: Boolean,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    val shape = RoundedCornerShape(10.dp)
    val sized = modifier.heightIn(min = 48.dp)
    val body: @Composable RowScope.() -> Unit = {
        if (icon != null) {
            Icon(icon, contentDescription = null, modifier = Modifier.padding(end = 6.dp).size(18.dp))
        }
        Text(label, fontWeight = FontWeight.SemiBold, maxLines = 1)
    }
    if (primary) {
        Button(onClick = onClick, modifier = sized, enabled = enabled, shape = shape, content = body)
    } else {
        OutlinedButton(onClick = onClick, modifier = sized, enabled = enabled, shape = shape, content = body)
    }
}

@Composable
fun SoftIconBadge(
    icon: ImageVector,
    contentDescription: String? = null,
    tint: Color = UnbezelColors.cobalt,
    background: Color = UnbezelColors.cobaltSoft,
    modifier: Modifier = Modifier,
) {
    Box(
        modifier = modifier
            .size(36.dp)
            .clip(RoundedCornerShape(10.dp))
            .background(background),
        contentAlignment = Alignment.Center,
    ) {
        Icon(
            imageVector = icon,
            contentDescription = contentDescription,
            tint = tint,
            modifier = Modifier.size(20.dp),
        )
    }
}

fun platformIconForKind(kind: String): ImageVector = when (kind) {
    "windows" -> Icons.Rounded.Computer
    "mac" -> Icons.Rounded.LaptopMac
    "mobile" -> Icons.Rounded.PhoneAndroid
    else -> Icons.Rounded.Devices
}
