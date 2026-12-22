package com.yomage.unbezel.ui

import android.graphics.Bitmap
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculatePan
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.yomage.unbezel.ImageFiles
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.TableCardUi
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/** Full-screen view of one card. Swipe sideways for the others, in table order. */
@OptIn(ExperimentalFoundationApi::class)
@Composable
internal fun TableCardViewer(
    cards: List<TableCardUi>,
    initialKey: String,
    previews: Map<String, Bitmap>,
    actions: TableCardActions,
    onPrimaryAction: (TableCardUi) -> Unit,
    onSaveAs: (TableCardUi) -> Unit,
    onRecall: (TableCardUi) -> Unit,
    onDismiss: () -> Unit,
) {
    if (cards.isEmpty()) return
    val pager = rememberPagerState(
        initialPage = cards.indexOfFirst { it.key == initialKey }.coerceAtLeast(0),
    ) { cards.size }
    val card = cards[pager.currentPage.coerceIn(cards.indices)]
    var zoomed by remember { mutableStateOf(false) }

    // Showing a picture is the request to see it. Larger files wait for an explicit tap.
    val settled = cards.getOrNull(pager.settledPage)
    LaunchedEffect(settled?.key) {
        zoomed = false
        if (settled != null && settled.autoFetch) MobileActions.tableTakeCard(settled.circle, settled.key)
    }

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false),
    ) {
        Surface(color = UnbezelColors.canvasBg, modifier = Modifier.fillMaxSize()) {
            Column(modifier = Modifier.systemBarsPadding()) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(modifier = Modifier.weight(1f).padding(vertical = 6.dp)) {
                        Text(
                            text = card.name,
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            text = card.metaText,
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    IconButton(onClick = onDismiss) {
                        Icon(Icons.Rounded.Close, contentDescription = "关闭", tint = UnbezelColors.ink)
                    }
                }
                HorizontalPager(
                    state = pager,
                    key = { cards.getOrNull(it)?.key ?: it },
                    userScrollEnabled = !zoomed,
                    modifier = Modifier.weight(1f).fillMaxWidth(),
                ) { page ->
                    cards.getOrNull(page)?.let {
                        CardPage(it, previews[it.key], actions, onZoomed = { value -> zoomed = value })
                    }
                }
                ViewerActions(card, actions, onPrimaryAction, onSaveAs, onRecall)
            }
        }
    }
}

@Composable
private fun CardPage(
    card: TableCardUi,
    preview: Bitmap?,
    actions: TableCardActions,
    onZoomed: (Boolean) -> Unit,
) {
    val files = card.localFiles
    when {
        card.isText -> SelectionContainer(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(rememberScrollState())
                .padding(20.dp),
        ) {
            Text(card.text, style = MaterialTheme.typography.bodyLarge, color = UnbezelColors.ink)
        }
        files.size > 1 -> LazyColumn(
            modifier = Modifier.fillMaxSize().padding(horizontal = 16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            items(files, key = { it.path }) { file -> FileRow(file, onOpen = { actions.open(file) }) }
        }
        else -> {
            val file = files.singleOrNull()?.takeIf(ImageFiles::isImage)
            val original = file?.let { rememberImage(it, 2560) }
            val bitmap = original ?: preview
            if (bitmap != null) {
                ZoomableImage(bitmap, card.name, onZoomed)
            } else {
                Column(
                    modifier = Modifier.fillMaxSize().padding(32.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp, Alignment.CenterVertically),
                ) {
                    Icon(
                        iconForKind(card.kind),
                        contentDescription = null,
                        tint = UnbezelColors.cobalt,
                        modifier = Modifier.size(64.dp),
                    )
                    if (card.note.isNotEmpty()) {
                        Text(card.note, style = MaterialTheme.typography.bodyMedium, color = UnbezelColors.muted)
                    }
                }
            }
        }
    }
}

@Composable
private fun FileRow(file: File, onOpen: () -> Unit) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(UnbezelColors.cardSurface)
            .clickable(onClickLabel = "打开", onClick = onOpen),
    ) {
        val image = if (ImageFiles.isImage(file)) rememberImage(file, 1080) else null
        if (image != null) {
            Image(
                bitmap = remember(image) { image.asImageBitmap() },
                contentDescription = file.name,
                contentScale = ContentScale.FillWidth,
                modifier = Modifier.fillMaxWidth(),
            )
        }
        Row(
            modifier = Modifier.heightIn(min = 48.dp).padding(horizontal = 12.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            if (image == null) {
                Icon(Icons.Rounded.Description, contentDescription = null, tint = UnbezelColors.cobalt)
            }
            Text(
                text = file.name,
                style = MaterialTheme.typography.bodyMedium,
                color = UnbezelColors.ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun rememberImage(file: File, maxSide: Int): Bitmap? =
    produceState<Bitmap?>(initialValue = null, file.path) {
        value = withContext(Dispatchers.IO) { ImageFiles.decode(file, maxSide) }
    }.value

/** Pinch or double-tap to zoom. While zoomed, dragging pans the picture and not the pager. */
@Composable
private fun ZoomableImage(bitmap: Bitmap, description: String, onZoomed: (Boolean) -> Unit) {
    var scale by remember { mutableFloatStateOf(1f) }
    var offset by remember { mutableStateOf(Offset.Zero) }

    fun zoomTo(nextScale: Float, nextOffset: Offset, width: Int, height: Int) {
        scale = nextScale.coerceIn(1f, 6f)
        val limitX = width * (scale - 1f) / 2f
        val limitY = height * (scale - 1f) / 2f
        offset = Offset(
            nextOffset.x.coerceIn(-limitX, limitX),
            nextOffset.y.coerceIn(-limitY, limitY),
        )
        onZoomed(scale > 1f)
    }

    Image(
        bitmap = remember(bitmap) { bitmap.asImageBitmap() },
        contentDescription = description,
        contentScale = ContentScale.Fit,
        modifier = Modifier
            .fillMaxSize()
            .clipToBounds()
            .pointerInput(Unit) {
                detectTapGestures(
                    onDoubleTap = { zoomTo(if (scale > 1f) 1f else 2.5f, Offset.Zero, size.width, size.height) },
                )
            }
            .pointerInput(Unit) {
                awaitEachGesture {
                    awaitFirstDown(requireUnconsumed = false)
                    do {
                        val event = awaitPointerEvent()
                        val pinching = event.changes.count { it.pressed } >= 2
                        if (pinching || scale > 1f) {
                            val pan = event.calculatePan()
                            val change = event.calculateZoom()
                            if (pan != Offset.Zero || change != 1f) {
                                zoomTo(scale * change, offset + pan, size.width, size.height)
                                event.changes.forEach { it.consume() }
                            }
                        }
                    } while (event.changes.any { it.pressed })
                }
            }
            .graphicsLayer {
                scaleX = scale
                scaleY = scale
                translationX = offset.x
                translationY = offset.y
            },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ViewerActions(
    card: TableCardUi,
    actions: TableCardActions,
    onPrimaryAction: (TableCardUi) -> Unit,
    onSaveAs: (TableCardUi) -> Unit,
    onRecall: (TableCardUi) -> Unit,
) {
    val files = card.localFiles
    Column(modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp)) {
        if (card.fraction != null) {
            LinearProgressIndicator(
                progress = { card.fraction.toFloat().coerceIn(0f, 1f) },
                modifier = Modifier.fillMaxWidth(),
            )
            Text(
                text = card.progressText.orEmpty(),
                style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
                color = UnbezelColors.muted,
                modifier = Modifier.padding(top = 4.dp),
            )
        } else if (card.offline) {
            Text(card.statusLabel, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
        }
        FlowRow(
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalArrangement = Arrangement.Center,
        ) {
            when {
                card.isText -> {
                    Button(onClick = { onPrimaryAction(card) }) { Text(card.primaryActionLabel) }
                    if (card.kind == "link") TextButton(onClick = { actions.copy(card) }) { Text("复制") }
                }
                files.isEmpty() -> if (!card.offline && card.fraction == null) {
                    Button(onClick = { onPrimaryAction(card) }) { Text(card.primaryActionLabel) }
                }
                else -> {
                    Button(onClick = { actions.share(files) }) { Text("分享") }
                    if (files.size == 1) {
                        TextButton(onClick = { actions.open(files.first()) }) { Text("用其他应用打开") }
                    }
                    if (actions.canSaveToGallery && files.any(ImageFiles::isImage)) {
                        TextButton(onClick = { actions.saveToGallery(files) }) { Text("存到相册") }
                    }
                    TextButton(onClick = { onSaveAs(card) }) { Text("另存") }
                }
            }
            if (card.mine) {
                TextButton(onClick = { onRecall(card) }) { Text("撤回", color = UnbezelColors.err) }
            }
        }
    }
}
