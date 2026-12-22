package com.yomage.unbezel.ui

import android.graphics.Bitmap
import android.net.Uri
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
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
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.draw.shadow
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.R
import com.yomage.unbezel.TableCardUi
import com.yomage.unbezel.TableUploadUi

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

private val ArtHeight = 112.dp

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
        Column(
            modifier = Modifier.fillMaxWidth()
                .background(if (selected) UnbezelColors.cobaltSoft else Color.Transparent, RoundedCornerShape(12.dp))
                .padding(4.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            // Keep the action row and drag target level while the object tilts.
            val angle = if (selecting) 0f else (Math.floorMod(card.key.hashCode(), 9) - 4) * 0.65f
            CardFace(card, preview, angle)
            when {
                selecting -> SelectionRow(card, selected)
                card.fraction != null -> ProgressRow(card)
                else -> PrimaryRow(card, onPrimaryAction, onMenu)
            }
        }
        if (card.fresh) NewMark(Modifier.align(Alignment.TopEnd))
    }
}

@Composable
private fun CardFace(card: TableCardUi, preview: Bitmap?, angle: Float) {
    val link = remember(card.link) { card.link.takeIf { it.isNotBlank() }?.let(Uri::parse) }
    val artwork = when {
        card.kind == "note" -> R.drawable.table_note
        card.isText || card.count > 1 -> null
        else -> when (card.name.substringAfterLast('.', "").lowercase()) {
            "pdf", "doc", "docx", "md", "txt", "rtf", "pages", "ppt", "pptx", "xls", "xlsx", "csv" -> R.drawable.table_book
            "mp3", "wav", "flac", "m4a", "aac", "ogg" -> R.drawable.table_cassette
            "mp4", "mov", "mkv", "webm", "avi", "m4v" -> R.drawable.table_film
            else -> null
        }
    }
    Box(
        modifier = Modifier.fillMaxWidth().height(ArtHeight),
        contentAlignment = Alignment.Center,
    ) {
        val paper = Modifier.rotate(angle).shadow(4.dp, RoundedCornerShape(2.dp), clip = false)
        when {
            preview != null -> {
                Column(
                    modifier = paper.background(Color(0xFFFFFDF8)).padding(5.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                ) {
                    Image(
                        bitmap = remember(preview) { preview.asImageBitmap() },
                        contentDescription = card.name,
                        contentScale = ContentScale.Fit,
                        modifier = Modifier.heightIn(max = 83.dp)
                            .aspectRatio(preview.width.toFloat() / preview.height),
                    )
                    Text(card.name.substringBeforeLast('.'), style = MaterialTheme.typography.labelSmall,
                        maxLines = 1, overflow = TextOverflow.Ellipsis, color = Color(0xFF332D26))
                }
                Box(Modifier.align(Alignment.TopCenter).rotate(angle - 3f)
                    .size(46.dp, 11.dp).background(Color(0xBFE0D2AF)))
            }
            artwork != null -> {
                val painter = painterResource(artwork)
                Box(modifier = paper.aspectRatio(painter.intrinsicSize.width / painter.intrinsicSize.height)) {
                    Image(painter, contentDescription = null, modifier = Modifier.fillMaxSize())
                    val note = artwork == R.drawable.table_note
                    val book = artwork == R.drawable.table_book
                    val film = artwork == R.drawable.table_film
                    val label = when {
                        note -> card.text
                        book -> card.name.substringBeforeLast('.')
                        else -> card.name
                    }
                    Text(
                        text = label,
                        color = if (book || film) Color.White else Color(0xFF30271F),
                        style = if (note) MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Serif)
                            else MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Bold),
                        maxLines = if (note) 4 else if (book) 2 else 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = when {
                            note -> Modifier.padding(start = 11.dp, end = 11.dp, top = 27.dp, bottom = 21.dp)
                            book -> Modifier.padding(horizontal = 9.dp, vertical = 19.dp)
                            film -> Modifier.align(Alignment.BottomCenter).padding(bottom = 11.dp, start = 6.dp, end = 6.dp)
                            else -> Modifier.align(Alignment.TopCenter).padding(horizontal = 24.dp, vertical = 9.dp)
                        },
                    )
                    if (note) {
                        Text(if (card.mine) "我" else card.owner, maxLines = 1, overflow = TextOverflow.Ellipsis,
                            color = Color(0xFF705824), style = MaterialTheme.typography.labelSmall,
                            modifier = Modifier.align(Alignment.BottomEnd).padding(horizontal = 9.dp, vertical = 6.dp))
                    }
                }
            }
            else -> Column(
                modifier = paper.fillMaxWidth(0.9f).background(Color(0xFFFFFCF4))
                    .padding(horizontal = 9.dp, vertical = 12.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                Icon(
                    imageVector = iconForKind(card.kind),
                    contentDescription = null,
                    tint = Color(0xFF284EF5),
                    modifier = Modifier.size(26.dp),
                )
                Text(link?.host ?: card.name, style = MaterialTheme.typography.labelMedium,
                    color = Color(0xFF252423), textAlign = TextAlign.Center,
                    maxLines = if (link == null) 2 else 1, overflow = TextOverflow.Ellipsis)
                link?.encodedPath?.takeIf { it.length > 1 }?.let { path ->
                    Text(path, style = MaterialTheme.typography.labelSmall, color = Color(0xFF625B51),
                        maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
            }
        }
        if (card.count > 1) {
            Text("${card.count} 项", style = MaterialTheme.typography.labelSmall, color = Color.White,
                modifier = Modifier.align(Alignment.TopStart)
                    .background(Color.Black.copy(alpha = 0.65f), RoundedCornerShape(12.dp))
                    .padding(horizontal = 7.dp, vertical = 3.dp))
        }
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

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun PrimaryRow(card: TableCardUi, onClick: () -> Unit, onMenu: () -> Unit) {
    val color = if (card.offline) TablePaper.muted else UnbezelColors.cobalt
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = 48.dp)
            .combinedClickable(enabled = !card.offline, role = Role.Button, onClick = onClick, onLongClick = onMenu)
            .padding(horizontal = 12.dp),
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
private fun ProgressRow(card: TableCardUi) {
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
            color = UnbezelColors.cobalt,
            trackColor = UnbezelColors.cobalt.copy(alpha = 0.25f),
        )
        Text(
            text = card.progressText.orEmpty(),
            style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
            color = TablePaper.muted,
            maxLines = 1,
        )
    }
}

@Composable
private fun SelectionRow(card: TableCardUi, selected: Boolean) {
    val color = if (selected) UnbezelColors.cobalt else TablePaper.muted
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
    Column(modifier = Modifier.fillMaxWidth().padding(12.dp)) {
        Box(modifier = Modifier.fillMaxWidth().height(ArtHeight), contentAlignment = Alignment.Center) {
            CircularProgressIndicator(modifier = Modifier.size(28.dp), strokeWidth = 3.dp)
        }
        Text(
            text = upload.name,
            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
            color = Color(0xFF24221C),
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.padding(top = 8.dp),
        )
        Text(
            text = if (upload.count > 1) "${upload.statusText} · ${upload.count} 个文件" else upload.statusText,
            style = MaterialTheme.typography.labelSmall,
            color = TablePaper.muted,
            maxLines = 1,
        )
    }
}
