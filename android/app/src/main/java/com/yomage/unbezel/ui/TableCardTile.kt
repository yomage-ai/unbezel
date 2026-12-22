package com.yomage.unbezel.ui

import android.graphics.Bitmap
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.OpenInNew
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material.icons.rounded.RadioButtonUnchecked
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.TableCardUi
import com.yomage.unbezel.TableUploadUi
import java.util.Locale

internal fun iconForKind(kind: String): ImageVector = when (kind) {
    "files" -> Icons.Rounded.Folder
    "image" -> Icons.Rounded.Image
    "link" -> Icons.Rounded.Link
    else -> Icons.Rounded.Description
}

internal fun primaryIcon(card: TableCardUi): ImageVector = when {
    card.kind == "note" -> Icons.Rounded.ContentCopy
    card.kind == "link" -> Icons.AutoMirrored.Rounded.OpenInNew
    card.failed -> Icons.Rounded.Refresh
    card.mine || card.files.isNotEmpty() -> Icons.AutoMirrored.Rounded.OpenInNew
    else -> Icons.Rounded.Download
}

/** The same objects the desktop table draws for each kind of content. */
private enum class CardLook { PHOTO, NOTE, BOOK, CASSETTE, PAPER }

private val BookTypes = setOf("pdf", "doc", "docx", "md", "txt", "rtf", "pages", "ppt", "pptx", "xls", "xlsx", "csv")
private val AudioTypes = setOf("mp3", "wav", "flac", "m4a", "aac", "ogg")

private val TableCardUi.extension get() = name.substringAfterLast('.', "").trim().lowercase(Locale.US)

private val TableCardUi.look
    get() = when {
        isText -> CardLook.NOTE
        kind == "image" -> CardLook.PHOTO
        kind == "files" -> CardLook.PAPER
        extension in BookTypes -> CardLook.BOOK
        extension in AudioTypes -> CardLook.CASSETTE
        else -> CardLook.PAPER
    }

@Immutable
private class CardStyle(
    val surface: Brush,
    val edge: Color,
    val shape: Shape,
    val title: Color,
    val meta: Color,
    val action: Color,
)

private val Cobalt = Color(0xFF284EF5)
private val Cream = Color(0xFFFFF9E1)

private val PhotoStyle = CardStyle(
    surface = Brush.verticalGradient(listOf(Color(0xFFFFFFFF), Color(0xFFF7F6F1))),
    edge = Color(0xFFDFD9CE),
    shape = RoundedCornerShape(4.dp),
    title = Color(0xFF1B1A18),
    meta = TablePaper.muted,
    action = Cobalt,
)
private val NoteStyle = CardStyle(
    surface = Brush.verticalGradient(0f to Color(0xFFF6DF7D), 0.18f to Color(0xFFFFF19D), 1f to Color(0xFFFFE67F)),
    edge = Color(0xFFE8D26E),
    shape = RoundedCornerShape(3.dp),
    title = TablePaper.ink,
    meta = Color(0xFF6F592B),
    action = Color(0xFF2F4CA9),
)
private val BookStyle = CardStyle(
    surface = Brush.verticalGradient(0f to Color(0xFF1B4FD4), 0.58f to Color(0xFF1646EA), 1f to Color(0xFF173FCA)),
    edge = Color(0xFF1335A8),
    shape = RoundedCornerShape(topStart = 4.dp, topEnd = 9.dp, bottomEnd = 9.dp, bottomStart = 4.dp),
    title = Cream,
    meta = Cream.copy(alpha = 0.85f),
    action = Color(0xFFFFDC71),
)
private val CassetteStyle = CardStyle(
    surface = Brush.verticalGradient(0f to Color(0xFF3B3937), 0.55f to Color(0xFF272625), 1f to Color(0xFF1D1C1B)),
    edge = Color(0xFF1D1C1B),
    shape = RoundedCornerShape(11.dp),
    title = Color(0xFFECE6D8),
    meta = Color(0xFFBDB6A6),
    action = Color(0xFFFDBA74),
)
private val PaperStyle = CardStyle(
    surface = Brush.verticalGradient(listOf(Color(0xFFFDFDF9), Color(0xFFF7F4EC))),
    edge = Color(0xFFDDD6C8),
    shape = RoundedCornerShape(10.dp),
    title = Color(0xFF24221C),
    meta = TablePaper.muted,
    action = Cobalt,
)

private fun styleOf(look: CardLook): CardStyle = when (look) {
    CardLook.PHOTO -> PhotoStyle
    CardLook.NOTE -> NoteStyle
    CardLook.BOOK -> BookStyle
    CardLook.CASSETTE -> CassetteStyle
    CardLook.PAPER -> PaperStyle
}

private val ArtHeight = 112.dp

/** A card keeps its own slight angle wherever it lies. */
private fun tiltOf(key: String): Float = (key.hashCode() % 4) * 0.4f

/**
 * Tapping the card shows it, tapping the bottom row runs the primary action.
 * [gesture] sits inside the click handler so it can consume the release first.
 */
@OptIn(ExperimentalFoundationApi::class)
@Composable
internal fun TableCardTile(
    card: TableCardUi,
    preview: Bitmap?,
    selecting: Boolean,
    selected: Boolean,
    onClick: () -> Unit,
    onMenu: () -> Unit,
    onPrimaryAction: () -> Unit,
    modifier: Modifier = Modifier,
    /** Replaces holding the card for its menu, such as dragging it in the spatial view. */
    gesture: Modifier? = null,
) {
    val look = card.look
    val style = styleOf(look)
    Box(
        modifier = modifier
            .fillMaxWidth()
            .combinedClickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClickLabel = "查看",
                onClick = onClick,
                onLongClick = onMenu.takeIf { gesture == null },
            )
            .then(gesture ?: Modifier),
    ) {
        // Tilted inside the gesture area, so a drag still follows the finger exactly.
        Box(modifier = Modifier.graphicsLayer { rotationZ = tiltOf(card.key) }) {
            if (card.kind == "files") SheetBehind(style)
            CardSurface(style, selected) {
                CardFace(card, look, style, preview)
                when {
                    selecting -> SelectionRow(card, selected, style)
                    card.fraction != null -> ProgressRow(card, style)
                    else -> PrimaryRow(card, style, onPrimaryAction, onMenu)
                }
            }
            when (look) {
                CardLook.PHOTO -> Tape(Modifier.align(Alignment.TopCenter))
                CardLook.NOTE -> Pin(Modifier.align(Alignment.TopCenter))
                else -> Unit
            }
            if (card.fresh) NewMark(Modifier.align(Alignment.TopEnd))
        }
    }
}

@Composable
private fun CardSurface(style: CardStyle, selected: Boolean, content: @Composable ColumnScope.() -> Unit) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .softShadow(8.dp, style.shape, TablePaper.shadow)
            .clip(style.shape)
            .background(style.surface)
            .border(
                width = if (selected) 3.dp else 1.dp,
                color = if (selected) UnbezelColors.cobalt else style.edge,
                shape = style.shape,
            ),
        content = content,
    )
}

@Composable
private fun CardFace(card: TableCardUi, look: CardLook, style: CardStyle, preview: Bitmap?) {
    when (look) {
        CardLook.PHOTO -> Column(modifier = Modifier.padding(start = 9.dp, end = 9.dp, top = 9.dp)) {
            Picture(preview, iconForKind(card.kind))
            Caption(card, style)
        }
        CardLook.NOTE -> Column(modifier = Modifier.padding(start = 14.dp, end = 14.dp, top = 28.dp)) {
            Text(
                text = card.text,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = if (card.kind == "link") style.action else style.title,
                maxLines = 5,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.heightIn(min = 96.dp),
            )
            PenStroke()
            Meta(card, style)
        }
        CardLook.BOOK -> Column(
            modifier = Modifier
                .drawBehind {
                    drawRect(Color(0xFF09185C).copy(alpha = 0.4f), size = Size(12.dp.toPx(), size.height))
                }
                .padding(start = 24.dp, end = 12.dp, top = 16.dp),
        ) {
            Column(
                modifier = Modifier.heightIn(min = ArtHeight + 13.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    text = card.extension.uppercase(Locale.US),
                    style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Bold),
                    color = style.action,
                )
                Text(
                    text = card.name.substringBeforeLast('.'),
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                    color = style.title,
                    maxLines = 3,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Meta(card, style)
        }
        CardLook.CASSETTE -> Column(modifier = Modifier.padding(start = 9.dp, end = 9.dp, top = 9.dp)) {
            Cassette(card.name.substringBeforeLast('.'))
            Caption(card, style)
        }
        CardLook.PAPER -> Column(modifier = Modifier.padding(start = 12.dp, end = 12.dp, top = 9.dp)) {
            Box(modifier = Modifier.fillMaxWidth().height(ArtHeight), contentAlignment = Alignment.Center) {
                Icon(
                    imageVector = iconForKind(card.kind),
                    contentDescription = null,
                    tint = style.action,
                    modifier = Modifier.size(44.dp),
                )
                val badge = if (card.kind == "files") "${card.count} 项" else card.extension.take(4).uppercase(Locale.US)
                if (badge.isNotEmpty()) {
                    Text(
                        text = badge,
                        style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Bold),
                        color = style.meta,
                        modifier = Modifier.align(Alignment.TopStart),
                    )
                }
            }
            Caption(card, style)
        }
    }
}

@Composable
private fun Picture(preview: Bitmap?, placeholder: ImageVector) {
    val image = remember(preview) { preview?.asImageBitmap() }
    Box(
        modifier = Modifier
            .fillMaxWidth()
            .height(ArtHeight)
            .clip(RoundedCornerShape(2.dp))
            .background(Color(0xFFECE8DD)),
        contentAlignment = Alignment.Center,
    ) {
        if (image != null) {
            Image(
                bitmap = image,
                contentDescription = null,
                contentScale = ContentScale.Crop,
                modifier = Modifier.fillMaxSize(),
            )
        } else {
            Icon(placeholder, contentDescription = null, tint = TablePaper.muted, modifier = Modifier.size(34.dp))
        }
    }
}

@Composable
private fun Caption(card: TableCardUi, style: CardStyle) {
    Text(
        text = card.name,
        style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
        color = style.title,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
        modifier = Modifier.padding(top = 8.dp),
    )
    Meta(card, style)
}

@Composable
private fun Meta(card: TableCardUi, style: CardStyle) {
    Text(
        text = card.metaText,
        style = MaterialTheme.typography.labelSmall,
        color = style.meta,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
    )
}

@Composable
private fun Cassette(title: String) {
    Column(
        modifier = Modifier.fillMaxWidth().height(ArtHeight),
        verticalArrangement = Arrangement.spacedBy(9.dp),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .height(58.dp)
                .clip(RoundedCornerShape(6.dp))
                .background(
                    Brush.verticalGradient(
                        0f to Color(0xFFFFF8DC),
                        0.50f to Color(0xFFFFF8DC),
                        0.51f to Color(0xFFFE8739),
                        0.86f to Color(0xFFF23213),
                        0.87f to Color(0xFFEDDBB8),
                        1f to Color(0xFFEDDBB8),
                    ),
                )
                .padding(horizontal = 7.dp, vertical = 5.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            Text(
                text = "A",
                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Bold),
                color = Color(0xFFFEF1D7),
                modifier = Modifier
                    .clip(RoundedCornerShape(3.dp))
                    .background(Color(0xFF27251F))
                    .padding(horizontal = 5.dp),
            )
            Text(
                text = title,
                style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                color = Color(0xFF1D1C1A),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Canvas(modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp).height(36.dp)) {
            drawRoundRect(Color(0xFF121211), cornerRadius = CornerRadius(size.height / 2))
            val teeth = Stroke(
                width = 4.dp.toPx(),
                pathEffect = PathEffect.dashPathEffect(floatArrayOf(4.dp.toPx(), 3.dp.toPx())),
            )
            listOf(size.height * 0.62f, size.width - size.height * 0.62f).forEach { x ->
                val center = Offset(x, size.height / 2)
                drawCircle(Color(0xFFEBDEC3), radius = 9.dp.toPx(), center = center, style = teeth)
                drawCircle(Color(0xFFEBDEC3), radius = 3.dp.toPx(), center = center)
            }
        }
    }
}

/** The blue pen line the desktop draws under every note. */
@Composable
private fun PenStroke() {
    Canvas(modifier = Modifier.padding(vertical = 5.dp).size(width = 76.dp, height = 6.dp)) {
        val line = Path().apply {
            moveTo(2f, size.height * 0.6f)
            cubicTo(size.width * 0.35f, 0f, size.width * 0.6f, 0f, size.width - 2f, size.height * 0.5f)
        }
        drawPath(line, Color(0xFF2F4CA9), style = Stroke(width = 2.dp.toPx(), cap = StrokeCap.Round))
    }
}

@Composable
private fun Tape(modifier: Modifier) {
    Box(
        modifier = modifier
            .offset(y = (-8).dp)
            .graphicsLayer { rotationZ = -3f }
            .size(width = 56.dp, height = 18.dp)
            .background(
                Brush.horizontalGradient(listOf(Color(0xD6D8CEB2), Color(0xD1ECE4CE), Color(0xD6DDD4B8))),
            ),
    )
}

@Composable
private fun Pin(modifier: Modifier) {
    Canvas(modifier = modifier.padding(top = 8.dp).size(14.dp)) {
        drawCircle(Color(0xFF6B3B0A).copy(alpha = 0.3f), center = center + Offset(1.dp.toPx(), 3.dp.toPx()))
        drawCircle(
            Brush.radialGradient(
                0f to Color(0xFFFFAC8F),
                0.45f to Color(0xFFEB431D),
                1f to Color(0xFFA81A06),
                center = Offset(size.width * 0.35f, size.height * 0.3f),
                radius = size.width * 0.8f,
            ),
        )
    }
}

@Composable
private fun NewMark(modifier: Modifier) {
    Text(
        text = "新",
        style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
        color = Color.White,
        modifier = modifier
            .offset(x = 5.dp, y = (-8).dp)
            .clip(RoundedCornerShape(9.dp))
            .background(UnbezelColors.cobalt)
            .padding(horizontal = 8.dp, vertical = 2.dp),
    )
}

/** Several files lie as a small stack. */
@Composable
private fun BoxScope.SheetBehind(style: CardStyle) {
    Box(
        modifier = Modifier
            .matchParentSize()
            .graphicsLayer { rotationZ = 2.5f }
            .clip(style.shape)
            .background(style.surface)
            .border(1.dp, style.edge, style.shape),
    )
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun PrimaryRow(card: TableCardUi, style: CardStyle, onClick: () -> Unit, onMenu: () -> Unit) {
    val color = if (card.offline) style.meta else style.action
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .combinedClickable(enabled = !card.offline, role = Role.Button, onClick = onClick, onLongClick = onMenu)
            .padding(start = if (card.look == CardLook.BOOK) 24.dp else 12.dp, end = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        if (!card.offline) {
            Icon(primaryIcon(card), contentDescription = null, tint = color, modifier = Modifier.size(18.dp))
        }
        Text(
            text = card.statusLabel,
            style = MaterialTheme.typography.labelLarge.copy(fontWeight = FontWeight.SemiBold),
            color = color,
            maxLines = 1,
        )
    }
}

@Composable
private fun ProgressRow(card: TableCardUi, style: CardStyle) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .padding(horizontal = 12.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp, Alignment.CenterVertically),
    ) {
        LinearProgressIndicator(
            progress = { (card.fraction ?: 0.0).toFloat().coerceIn(0f, 1f) },
            modifier = Modifier.fillMaxWidth(),
            color = style.action,
            trackColor = style.action.copy(alpha = 0.25f),
        )
        Text(
            text = card.progressText.orEmpty(),
            style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
            color = style.meta,
            maxLines = 1,
        )
    }
}

@Composable
private fun SelectionRow(card: TableCardUi, selected: Boolean, style: CardStyle) {
    val color = if (selected) style.action else style.meta
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .padding(horizontal = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        if (card.selectable) {
            Icon(
                imageVector = if (selected) Icons.Rounded.CheckCircle else Icons.Rounded.RadioButtonUnchecked,
                contentDescription = null,
                tint = color,
                modifier = Modifier.size(20.dp),
            )
        }
        Text(
            text = when {
                !card.selectable -> if (card.isText) "便签不能多选" else card.statusLabel
                selected -> "已选择"
                else -> "选择"
            },
            style = MaterialTheme.typography.labelLarge,
            color = color,
            maxLines = 1,
        )
    }
}

@Composable
internal fun TableUploadTile(upload: TableUploadUi) {
    CardSurface(PaperStyle, selected = false) {
        Column(modifier = Modifier.padding(12.dp)) {
            Box(modifier = Modifier.fillMaxWidth().height(ArtHeight), contentAlignment = Alignment.Center) {
                CircularProgressIndicator(modifier = Modifier.size(28.dp), strokeWidth = 3.dp)
            }
            Text(
                text = upload.name,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = PaperStyle.title,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.padding(top = 8.dp),
            )
            Text(
                text = if (upload.count > 1) "${upload.statusText} · ${upload.count} 个文件" else upload.statusText,
                style = MaterialTheme.typography.labelSmall,
                color = PaperStyle.meta,
                maxLines = 1,
            )
        }
    }
}
