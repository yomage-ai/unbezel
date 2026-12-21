package com.yomage.unbezel.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.Devices
import androidx.compose.material.icons.rounded.LaptopMac
import androidx.compose.material.icons.rounded.PhoneAndroid
import androidx.compose.material.icons.rounded.UnfoldMore
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.TargetOptionUi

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
    val okText: Color,
    val okSoft: Color,
    val warnText: Color,
    val warnSoft: Color,
    val err: Color,
    val errSoft: Color,
)

private val LightExtendedColors = UnbezelExtendedColors(
    cobalt = Color(0xFF284EF5),
    cobaltSoft = Color(0xFFE9EEFF),
    canvasBg = Color(0xFFF7F9FC),
    cardSurface = Color(0xFFFFFFFF),
    cardAlt = Color(0xFFF0F3F9),
    ink = Color(0xFF14161C),
    muted = Color(0xFF667085),
    border = Color(0xFFE5E9F0),
    okText = Color(0xFF067647),
    okSoft = Color(0xFFECFDF3),
    warnText = Color(0xFF93370D),
    warnSoft = Color(0xFFFFFAEB),
    err = Color(0xFFF04438),
    errSoft = Color(0xFFFEF3F2),
)

private val DarkExtendedColors = UnbezelExtendedColors(
    cobalt = Color(0xFF4F73FF),
    cobaltSoft = Color(0x2E4F73FF),
    canvasBg = Color(0xFF0B0E14),
    cardSurface = Color(0xFF161B24),
    cardAlt = Color(0xFF1E2534),
    ink = Color(0xFFF1F5F9),
    muted = Color(0xFF94A3B8),
    border = Color(0xFF252C3B),
    okText = Color(0xFF6CE9A6),
    okSoft = Color(0xFF163024),
    warnText = Color(0xFFFEC84B),
    warnSoft = Color(0xFF332712),
    err = Color(0xFFF97066),
    errSoft = Color(0xFF33191A),
)

val LocalUnbezelColors = staticCompositionLocalOf { LightExtendedColors }

val UnbezelColors: UnbezelExtendedColors
    @Composable get() = LocalUnbezelColors.current

@Composable
fun UnbezelTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    val ext = if (darkTheme) DarkExtendedColors else LightExtendedColors
    val colorScheme = if (darkTheme) {
        darkColorScheme(
            primary = ext.cobalt,
            onPrimary = Color.White,
            primaryContainer = ext.cobaltSoft,
            onPrimaryContainer = ext.cobalt,
            background = ext.canvasBg,
            onBackground = ext.ink,
            surface = ext.cardSurface,
            onSurface = ext.ink,
            surfaceVariant = ext.cardAlt,
            onSurfaceVariant = ext.muted,
            outline = ext.border,
            outlineVariant = ext.border,
            error = ext.err,
            onError = Color.White,
        )
    } else {
        lightColorScheme(
            primary = ext.cobalt,
            onPrimary = Color.White,
            primaryContainer = ext.cobaltSoft,
            onPrimaryContainer = ext.cobalt,
            background = ext.canvasBg,
            onBackground = ext.ink,
            surface = ext.cardSurface,
            onSurface = ext.ink,
            surfaceVariant = ext.cardAlt,
            onSurfaceVariant = ext.muted,
            outline = ext.border,
            outlineVariant = ext.border,
            error = ext.err,
            onError = Color.White,
        )
    }
    CompositionLocalProvider(LocalUnbezelColors provides ext) {
        MaterialTheme(
            colorScheme = colorScheme,
            content = content,
        )
    }
}

@Composable
fun UnbezelCard(
    modifier: Modifier = Modifier,
    containerColor: Color = UnbezelColors.cardSurface,
    borderColor: Color = UnbezelColors.border.copy(alpha = 0.7f),
    content: @Composable ColumnScope.() -> Unit,
) {
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(16.dp),
        color = containerColor,
        border = BorderStroke(1.dp, borderColor),
        shadowElevation = 0.dp,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
            content = content,
        )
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

@Composable
fun DeviceTargetPickerRow(
    label: String,
    selectedRoute: String?,
    selectedLabel: String,
    onlineTargets: List<TargetOptionUi>,
    dialogTitle: String,
    onSelect: (String) -> Unit,
) {
    var open by remember { mutableStateOf(false) }
    val enabled = onlineTargets.isNotEmpty()

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .clip(RoundedCornerShape(12.dp))
            .background(UnbezelColors.cardAlt)
            .clickable(enabled = enabled) { open = true }
            .padding(horizontal = 12.dp, vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
            color = UnbezelColors.ink,
        )
        Spacer(modifier = Modifier.width(12.dp))
        Text(
            text = selectedLabel,
            style = MaterialTheme.typography.bodyMedium,
            color = if (enabled) UnbezelColors.cobalt else UnbezelColors.muted,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
            textAlign = androidx.compose.ui.text.style.TextAlign.End,
        )
        Spacer(modifier = Modifier.width(4.dp))
        Icon(
            imageVector = Icons.Rounded.UnfoldMore,
            contentDescription = null,
            tint = if (enabled) UnbezelColors.cobalt else UnbezelColors.muted,
            modifier = Modifier.size(18.dp),
        )
    }

    LaunchedEffect(onlineTargets) {
        if (onlineTargets.isEmpty()) open = false
    }

    if (open && onlineTargets.isNotEmpty()) {
        AlertDialog(
            onDismissRequest = { open = false },
            title = { Text(dialogTitle) },
            text = {
                Column(
                    modifier = Modifier
                        .heightIn(max = 360.dp)
                        .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    onlineTargets.forEach { target ->
                        val active = target.route == selectedRoute
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 48.dp)
                                .clip(RoundedCornerShape(10.dp))
                                .background(if (active) UnbezelColors.cobaltSoft else Color.Transparent)
                                .clickable {
                                    open = false
                                    onSelect(target.route)
                                }
                                .padding(horizontal = 12.dp, vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Text(
                                text = target.label,
                                style = MaterialTheme.typography.bodyMedium.copy(
                                    fontWeight = if (active) FontWeight.SemiBold else FontWeight.Normal,
                                ),
                                color = if (active) UnbezelColors.cobalt else UnbezelColors.ink,
                                modifier = Modifier.weight(1f),
                            )
                            if (active) {
                                Icon(
                                    imageVector = Icons.Rounded.Check,
                                    contentDescription = null,
                                    tint = UnbezelColors.cobalt,
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }
                    }
                }
            },
            confirmButton = {},
            dismissButton = {
                TextButton(onClick = { open = false }) { Text("取消") }
            },
        )
    }
}
