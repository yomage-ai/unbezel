package com.yomage.unbezel.ui

import android.content.Intent
import android.webkit.MimeTypeMap
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.Image
import androidx.compose.material.icons.rounded.Share
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.key
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import com.yomage.unbezel.ClipboardUiSnapshot
import com.yomage.unbezel.ImageFiles
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.ParkedShelfUi
import com.yomage.unbezel.ReceivedFileUi
import java.io.File
import java.util.Locale

/** Same order as the desktop: files waiting for a decision, the clipboard, then what has arrived. */
@Composable
fun TransfersScreen(
    snapshot: MobileUiSnapshot,
    clipboardStatusText: String,
    onPushClipboard: () -> Unit,
    onTakeShelf: (Long) -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(start = 14.dp, end = 14.dp, top = 4.dp, bottom = 20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (snapshot.files.parkedItems.isNotEmpty()) {
            item(key = "parked_files") { ParkedCard(snapshot.files.parkedItems, onTakeShelf) }
        }
        item(key = "clipboard") {
            ClipboardCard(snapshot.clipboard, clipboardStatusText, onPushClipboard)
        }
        item(key = "received_files") {
            UnbezelCard {
                Text(
                    text = "已接收",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                if (snapshot.files.receivedFiles.isEmpty()) {
                    Text(
                        text = "收到的文件会显示在这里，并保存到本机 Unbezel 下载目录",
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.muted,
                    )
                }
                Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    snapshot.files.receivedFiles.forEach { file ->
                        ReceivedFileRow(
                            item = file,
                            onOpen = { openReceivedFile(context, file, onShowMessage) },
                            onShare = { shareReceivedFile(context, file, onShowMessage) },
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun ParkedCard(items: List<ParkedShelfUi>, onTake: (Long) -> Unit) {
    UnbezelCard(borderColor = UnbezelColors.cobalt) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(
                text = "待接收",
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
            )
            Text("${items.size} 项", style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
        }
        items.forEach { item ->
            key(item.payloadId) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    SoftIconBadge(icon = Icons.Rounded.Description)
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = item.summary,
                            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                            maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                        Text(
                            text = item.subtitle,
                            style = MaterialTheme.typography.bodySmall,
                            color = if (!item.error.isNullOrEmpty() || item.expired) UnbezelColors.err else UnbezelColors.muted,
                        )
                    }
                }
                ActionButton(
                    label = item.actionLabel,
                    icon = if (item.expired) null else Icons.Rounded.Download,
                    primary = !item.expired,
                    enabled = item.canAct,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    if (item.expired) MobileActions.dismissShelf(item.payloadId) else onTake(item.payloadId)
                }
            }
        }
    }
}

@Composable
private fun ClipboardCard(clipboard: ClipboardUiSnapshot, statusText: String, onPush: () -> Unit) {
    UnbezelCard {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            SoftIconBadge(
                icon = Icons.Rounded.ContentPaste,
                tint = UnbezelColors.okText,
                background = UnbezelColors.okSoft,
            )
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = "剪贴板",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                Text(
                    text = statusText,
                    style = MaterialTheme.typography.bodySmall,
                    color = if (clipboard.canShare) UnbezelColors.okText else UnbezelColors.muted,
                )
            }
        }
        if (clipboard.lastRemoteText.isNotEmpty()) {
            SelectionContainer {
                Text(
                    text = clipboard.lastRemoteText,
                    style = MaterialTheme.typography.bodyMedium,
                    color = UnbezelColors.ink,
                    maxLines = 4,
                    overflow = TextOverflow.Ellipsis,
                    modifier = Modifier
                        .fillMaxWidth()
                        .clip(RoundedCornerShape(10.dp))
                        .background(UnbezelColors.cardAlt)
                        .padding(horizontal = 12.dp, vertical = 10.dp),
                )
            }
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            ActionButton(
                label = "共享到设备",
                icon = Icons.Rounded.ArrowUpward,
                primary = false,
                enabled = clipboard.canShare,
                modifier = Modifier.weight(1f),
                onClick = onPush,
            )
            ActionButton(
                label = "复制到本机",
                icon = Icons.Rounded.ContentCopy,
                primary = false,
                enabled = clipboard.canPullText,
                modifier = Modifier.weight(1f),
            ) { MobileActions.pullClipboard() }
        }
    }
}

@Composable
private fun ReceivedFileRow(item: ReceivedFileUi, onOpen: () -> Unit, onShare: () -> Unit) {
    val image = ImageFiles.isImage(File(item.savedPath))
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .clickable(onClickLabel = "打开", onClick = onOpen)
            .heightIn(min = 56.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        SoftIconBadge(icon = if (image) Icons.Rounded.Image else Icons.Rounded.Description)
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = item.name,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = if (item.timeText.isNotEmpty()) "${item.sizeText} · ${item.timeText}" else item.sizeText,
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.muted,
                maxLines = 1,
            )
        }
        IconButton(onClick = onShare) {
            Icon(
                imageVector = Icons.Rounded.Share,
                contentDescription = "分享 ${item.name}",
                tint = UnbezelColors.muted,
            )
        }
    }
}

private fun openReceivedFile(
    context: android.content.Context,
    item: ReceivedFileUi,
    onShowMessage: (String) -> Unit,
) {
    val file = File(item.savedPath)
    if (!file.exists()) {
        onShowMessage("文件不存在或已被移除")
        return
    }
    runCatching {
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", file)
        val mime = MimeTypeMap.getSingleton()
            .getMimeTypeFromExtension(file.extension.lowercase(Locale.US)) ?: "*/*"
        val viewIntent = Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, mime)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        context.startActivity(Intent.createChooser(viewIntent, "打开 ${item.name}"))
    }.onFailure { onShowMessage("无法打开文件：${it.message}") }
}

private fun shareReceivedFile(
    context: android.content.Context,
    item: ReceivedFileUi,
    onShowMessage: (String) -> Unit,
) {
    val file = File(item.savedPath)
    if (!file.exists()) {
        onShowMessage("文件不存在或已被移除")
        return
    }
    runCatching {
        val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", file)
        val mime = MimeTypeMap.getSingleton()
            .getMimeTypeFromExtension(file.extension.lowercase(Locale.US)) ?: "*/*"
        val intent = Intent(Intent.ACTION_SEND).apply {
            type = mime
            putExtra(Intent.EXTRA_STREAM, uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        context.startActivity(Intent.createChooser(intent, "分享 ${item.name}"))
    }.onFailure { onShowMessage("无法分享文件：${it.message}") }
}
