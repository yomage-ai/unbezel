package com.yomage.unbezel.ui

import android.content.Intent
import android.webkit.MimeTypeMap
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.AddCircleOutline
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.Inbox
import androidx.compose.material.icons.rounded.Share
import androidx.compose.material.icons.rounded.UploadFile
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.ReceivedFileUi
import java.io.File
import java.util.Locale

@Composable
fun WorkspaceScreen(
    snapshot: MobileUiSnapshot,
    clipboardStatusText: String,
    onPushClipboard: () -> Unit,
    onPickFileToSend: (expectedTarget: String) -> Unit,
    onTakeShelf: (Long) -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        item(key = "clipboard") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(
                        imageVector = Icons.Rounded.ContentPaste,
                        contentDescription = null,
                        tint = UnbezelColors.cobalt,
                        modifier = Modifier.size(20.dp),
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text(
                        text = "剪贴板",
                        style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                }

                Text(
                    text = clipboardStatusText,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Button(
                        onClick = onPushClipboard,
                        enabled = snapshot.clipboard.canShare,
                        modifier = Modifier
                            .weight(1f)
                            .heightIn(min = 44.dp),
                        shape = RoundedCornerShape(10.dp),
                    ) {
                        Text("共享到设备")
                    }
                    OutlinedButton(
                        onClick = { MobileActions.pullClipboard() },
                        enabled = snapshot.clipboard.canPullText,
                        modifier = Modifier
                            .weight(1f)
                            .heightIn(min = 44.dp),
                        shape = RoundedCornerShape(10.dp),
                    ) {
                        Text("复制到本机")
                    }
                }

                if (snapshot.clipboard.lastRemoteText.isNotEmpty()) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .background(UnbezelColors.cardAlt)
                            .padding(10.dp),
                        verticalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        Text(
                            text = "最近同步内容",
                            style = MaterialTheme.typography.labelSmall,
                            color = UnbezelColors.muted,
                        )
                        SelectionContainer {
                            Text(
                                text = snapshot.clipboard.lastRemoteText,
                                style = MaterialTheme.typography.bodyMedium,
                                color = UnbezelColors.ink,
                                maxLines = 4,
                                overflow = TextOverflow.Ellipsis,
                            )
                        }
                    }
                }
            }
        }

        item(key = "send_file") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(
                        imageVector = Icons.Rounded.UploadFile,
                        contentDescription = null,
                        tint = UnbezelColors.cobalt,
                        modifier = Modifier.size(20.dp),
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text(
                        text = "发文件",
                        style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                }

                DeviceTargetPickerRow(
                    label = "接收设备",
                    selectedRoute = snapshot.files.fileTarget,
                    selectedLabel = snapshot.files.fileTargetLabel,
                    onlineTargets = snapshot.personal.onlineTargets,
                    dialogTitle = "选择接收设备",
                    onSelect = { route -> MobileActions.selectFileTarget(route) },
                )

                if (snapshot.personal.message.isNotBlank()) {
                    Text(
                        text = snapshot.personal.message,
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }

                Button(
                    onClick = {
                        val target = snapshot.files.fileTarget ?: return@Button
                        onPickFileToSend(target)
                    },
                    enabled = snapshot.files.canSendFile,
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = 46.dp),
                    shape = RoundedCornerShape(10.dp),
                ) {
                    Icon(
                        imageVector = Icons.Rounded.AddCircleOutline,
                        contentDescription = null,
                        modifier = Modifier.size(18.dp),
                    )
                    Spacer(modifier = Modifier.width(6.dp))
                    Text("选择文件")
                }
            }
        }

        if (snapshot.files.parkedItems.isNotEmpty()) {
            item(key = "parked_files") {
                UnbezelCard {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(
                            imageVector = Icons.Rounded.Inbox,
                            contentDescription = null,
                            tint = UnbezelColors.cobalt,
                            modifier = Modifier.size(20.dp),
                        )
                        Spacer(modifier = Modifier.width(8.dp))
                        Text(
                            text = "待接收文件",
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                        )
                    }

                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        snapshot.files.parkedItems.forEach { item ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clip(RoundedCornerShape(12.dp))
                                    .background(UnbezelColors.cardAlt)
                                    .padding(horizontal = 12.dp, vertical = 10.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(10.dp),
                            ) {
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
                                Button(
                                    onClick = {
                                        if (item.expired) {
                                            MobileActions.dismissShelf(item.payloadId)
                                        } else {
                                            onTakeShelf(item.payloadId)
                                        }
                                    },
                                    enabled = item.canAct,
                                    shape = RoundedCornerShape(10.dp),
                                    contentPadding = PaddingValues(horizontal = 14.dp, vertical = 6.dp),
                                ) {
                                    Text(item.actionLabel)
                                }
                            }
                        }
                    }
                }
            }
        }

        item(key = "received_files") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(
                        imageVector = Icons.Rounded.Folder,
                        contentDescription = null,
                        tint = UnbezelColors.cobalt,
                        modifier = Modifier.size(20.dp),
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text(
                        text = "已接收文件",
                        style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                }

                if (snapshot.files.receivedFiles.isEmpty()) {
                    Text(
                        text = "暂无已接收文件",
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.muted,
                    )
                } else {
                    Text(
                        text = "已保存到本机 Unbezel 下载目录，点击即可打开或分享。",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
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
}

@Composable
private fun ReceivedFileRow(
    item: ReceivedFileUi,
    onOpen: () -> Unit,
    onShare: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(UnbezelColors.cardAlt)
            .clickable(onClick = onOpen)
            .padding(start = 12.dp, top = 8.dp, bottom = 8.dp, end = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(
            imageVector = Icons.Rounded.Download,
            contentDescription = null,
            tint = UnbezelColors.cobalt,
            modifier = Modifier.size(20.dp),
        )
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = item.name,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            val meta = if (item.timeText.isNotEmpty()) "${item.sizeText} · ${item.timeText}" else item.sizeText
            Text(
                text = meta,
                style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                color = UnbezelColors.muted,
                maxLines = 1,
            )
        }
        IconButton(onClick = onShare) {
            Icon(
                imageVector = Icons.Rounded.Share,
                contentDescription = "分享 ${item.name}",
                tint = UnbezelColors.cobalt,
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
