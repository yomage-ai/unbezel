package com.yomage.unbezel.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.os.Build
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.CheckCircle
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Coffee
import androidx.compose.material.icons.rounded.Description
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.GridView
import androidx.compose.material.icons.rounded.KeyboardArrowDown
import androidx.compose.material.icons.rounded.Layers
import androidx.compose.material.icons.rounded.RadioButtonUnchecked
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChanged
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.FileProvider
import com.yomage.unbezel.CoffeeTableUiSnapshot
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.TableCardUi
import com.yomage.unbezel.TablePartyUi
import com.yomage.unbezel.UnbezelState
import java.io.File
import java.util.Locale
import java.util.UUID
import kotlin.concurrent.thread

/** External actions triggered from the shared TopAppBar while the Coffee Table tab is active. */
class CoffeeTableController {
    var selecting by mutableStateOf(false)
    var selectedKeys by mutableStateOf(emptySet<String>())
    var pendingOptionsRequest by mutableStateOf(false)
        private set

    fun toggleSelect() {
        selecting = !selecting
        selectedKeys = emptySet()
    }

    fun requestOptions() {
        pendingOptionsRequest = true
    }

    fun consumeOptionsRequest(): Boolean {
        if (!pendingOptionsRequest) return false
        pendingOptionsRequest = false
        return true
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
fun CoffeeTableScreen(
    table: CoffeeTableUiSnapshot,
    previews: Map<String, Bitmap>,
    controller: CoffeeTableController,
    onPickUpload: (circleId: String, mimeTypes: Array<String>) -> Unit,
    onSaveFileAs: (file: File) -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    val config = LocalConfiguration.current
    val cols = if (config.smallestScreenWidthDp >= 600) 3 else 2

    var spatial by remember { mutableStateOf(false) }
    var zoom by remember { mutableFloatStateOf(1f) }
    var circleMenuOpen by remember { mutableStateOf(false) }
    var showCreateDialog by remember { mutableStateOf(false) }
    var showNoteDialog by remember { mutableStateOf(false) }
    var showTableMenu by remember { mutableStateOf(false) }
    var showMembersDialog by remember { mutableStateOf(false) }
    var showInviteDialog by remember { mutableStateOf(false) }
    var removePartyTarget by remember { mutableStateOf<TablePartyUi?>(null) }
    var recallTarget by remember { mutableStateOf<TableCardUi?>(null) }
    var previewCardKey by remember { mutableStateOf<String?>(null) }
    var contextMenuCard by remember { mutableStateOf<TableCardUi?>(null) }
    var fileChooseAction by remember { mutableStateOf<Pair<TableCardUi, (File) -> Unit>?>(null) }
    var targetCircleForNote by remember { mutableStateOf("") }

    // Clear selection, preview, and dialogs whenever active circle changes.
    LaunchedEffect(table.activeCircleId) {
        controller.selecting = false
        controller.selectedKeys = emptySet()
        previewCardKey = null
        showNoteDialog = false
        removePartyTarget = null
        recallTarget = null
        contextMenuCard = null
    }

    // Prune removed cards from selection & preview.
    LaunchedEffect(table.cards) {
        val validKeys = table.cards.map { it.key }.toSet()
        controller.selectedKeys = controller.selectedKeys.intersect(validKeys)
        if (!table.hasOnlineFiles && controller.selecting) {
            controller.selecting = false
        }
        if (previewCardKey != null && previewCardKey !in validKeys) {
            previewCardKey = null
        }
    }

    // React once to TopAppBar "+" button without re-opening on tab re-entry.
    LaunchedEffect(controller.pendingOptionsRequest) {
        if (controller.consumeOptionsRequest()) {
            if (table.ready) showTableMenu = true else showCreateDialog = true
        }
    }

    fun copyToClipboard(value: String) {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("共享茶几", value))
        MobileActions.tableSetMessage(table.activeCircleId, "已复制")
    }

    fun openFile(file: File) {
        runCatching {
            val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", file)
            val mime = context.contentResolver.getType(uri)
                ?: MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase(Locale.US))
                ?: "*/*"
            context.startActivity(
                Intent(Intent.ACTION_VIEW)
                    .setDataAndType(uri, mime)
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION),
            )
        }.onFailure { onShowMessage("无法打开，可长按另存或分享") }
    }

    fun shareFile(file: File) {
        runCatching {
            val uri = FileProvider.getUriForFile(context, "${context.packageName}.fileprovider", file)
            val mime = MimeTypeMap.getSingleton()
                .getMimeTypeFromExtension(file.extension.lowercase(Locale.US)) ?: "*/*"
            val intent = Intent(Intent.ACTION_SEND).apply {
                type = mime
                putExtra(Intent.EXTRA_STREAM, uri)
                addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            }
            context.startActivity(Intent.createChooser(intent, "分享 ${file.name}"))
        }.onFailure { onShowMessage("无法分享文件") }
    }

    fun chooseCardFile(card: TableCardUi, action: (File) -> Unit) {
        val files = card.files.map(::File)
        if (files.size == 1) action(files.first())
        else if (files.size > 1) fileChooseAction = card to action
    }

    fun takeCard(card: TableCardUi) {
        if (card.circle != table.activeCircleId || card.offline) return
        if (card.text.isNotEmpty()) {
            copyToClipboard(card.text)
            return
        }
        if (card.files.isNotEmpty()) {
            chooseCardFile(card, ::openFile)
        } else if (card.fraction == null) {
            MobileActions.tableTakeCard(card.circle, card.key)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
    ) {
        if (table.ready) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Box(modifier = Modifier.weight(1f)) {
                    Row(
                        modifier = Modifier
                            .clip(RoundedCornerShape(8.dp))
                            .clickable(enabled = table.canSwitchCircle) { circleMenuOpen = true }
                            .padding(horizontal = 4.dp, vertical = 6.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = table.activeCircleTitle,
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = if (table.canSwitchCircle) UnbezelColors.cobalt else UnbezelColors.ink,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                        if (table.canSwitchCircle) {
                            Icon(
                                imageVector = Icons.Rounded.KeyboardArrowDown,
                                contentDescription = "切换茶几",
                                tint = UnbezelColors.cobalt,
                                modifier = Modifier.size(20.dp),
                            )
                        }
                    }
                    DropdownMenu(
                        expanded = circleMenuOpen,
                        onDismissRequest = { circleMenuOpen = false },
                    ) {
                        table.circles.forEach { c ->
                            DropdownMenuItem(
                                text = {
                                    Text(
                                        text = c.title,
                                        fontWeight = if (c.id == table.activeCircleId) FontWeight.Bold else FontWeight.Normal,
                                        color = if (c.id == table.activeCircleId) UnbezelColors.cobalt else UnbezelColors.ink,
                                    )
                                },
                                onClick = {
                                    circleMenuOpen = false
                                    MobileActions.tableSelectCircle(c.id)
                                },
                            )
                        }
                    }
                }

                SingleChoiceSegmentedButtonRow {
                    SegmentedButton(
                        selected = !spatial,
                        onClick = { spatial = false },
                        shape = SegmentedButtonDefaults.itemShape(index = 0, count = 2),
                        icon = {},
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.GridView,
                            contentDescription = "网格视图",
                            modifier = Modifier.size(18.dp),
                        )
                    }
                    SegmentedButton(
                        selected = spatial,
                        onClick = { spatial = true },
                        shape = SegmentedButtonDefaults.itemShape(index = 1, count = 2),
                        icon = {},
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Layers,
                            contentDescription = "空间视图",
                            modifier = Modifier.size(18.dp),
                        )
                    }
                }
            }
        }

        if (table.message.isNotBlank()) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 4.dp)
                    .clip(RoundedCornerShape(10.dp))
                    .background(UnbezelColors.cobaltSoft)
                    .padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = table.message,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.cobalt,
                    modifier = Modifier.weight(1f),
                )
                IconButton(
                    onClick = { MobileActions.tableSetMessage(null, "") },
                    modifier = Modifier.size(28.dp),
                ) {
                    Icon(
                        imageVector = Icons.Rounded.Close,
                        contentDescription = "关闭提示",
                        tint = UnbezelColors.cobalt,
                        modifier = Modifier.size(16.dp),
                    )
                }
            }
        }

        Box(modifier = Modifier.weight(1f).fillMaxWidth()) {
            when {
                !table.ready || table.cards.isEmpty() -> {
                    Column(
                        modifier = Modifier
                            .fillMaxSize()
                            .padding(32.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.Center,
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Coffee,
                            contentDescription = null,
                            tint = UnbezelColors.cobalt,
                            modifier = Modifier.size(44.dp),
                        )
                        Spacer(modifier = Modifier.height(12.dp))
                        Text(
                            text = table.emptyTitle,
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                            textAlign = TextAlign.Center,
                        )
                        Spacer(modifier = Modifier.height(6.dp))
                        Text(
                            text = table.emptySubtitle,
                            style = MaterialTheme.typography.bodyMedium,
                            color = UnbezelColors.muted,
                            textAlign = TextAlign.Center,
                        )
                        if (!table.ready) {
                            Spacer(modifier = Modifier.height(16.dp))
                            Button(onClick = { showCreateDialog = true }) {
                                Icon(Icons.Rounded.Add, contentDescription = null, modifier = Modifier.size(18.dp))
                                Spacer(modifier = Modifier.width(6.dp))
                                Text("新建茶几")
                            }
                        }
                    }
                }
                spatial -> {
                    val ordered = remember(table.cards) { table.cards.sortedBy { it.layer } }
                    val scaledCardW = 166f * 0.86f * zoom
                    val scaledCardH = 210f * 0.86f * zoom
                    val canvasW = maxOf(650f * zoom, (ordered.maxOfOrNull { it.spatialX * zoom + scaledCardW } ?: 0f) + 24f)
                    val canvasH = maxOf(360f, (ordered.maxOfOrNull { it.spatialY * zoom + scaledCardH } ?: 0f) + 64f)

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
                                            val zoomChange = event.calculateZoom()
                                            if (zoomChange != 1f && zoomChange.isFinite()) {
                                                zoom = (zoom * zoomChange).coerceIn(0.45f, 2.5f)
                                                event.changes.forEach {
                                                    if (it.positionChanged()) it.consume()
                                                }
                                            }
                                        }
                                    } while (event.changes.any { it.pressed })
                                }
                            },
                    ) {
                        Box(
                            modifier = Modifier
                                .width(canvasW.dp)
                                .height(canvasH.dp),
                        ) {
                            ordered.forEach { card ->
                                Box(
                                    modifier = Modifier
                                        .offset(x = (card.spatialX * zoom).dp, y = (card.spatialY * zoom).dp)
                                        .width(166.dp)
                                        .graphicsLayer {
                                            transformOrigin = TransformOrigin(0f, 0f)
                                            scaleX = 0.86f * zoom
                                            scaleY = 0.86f * zoom
                                        },
                                ) {
                                    TableCardTile(
                                        card = card,
                                        preview = previews[card.key],
                                        selecting = controller.selecting,
                                        selected = card.key in controller.selectedKeys,
                                        onClick = {
                                            if (controller.selecting) {
                                                if (card.text.isEmpty() && card.online) {
                                                    controller.selectedKeys = if (card.key in controller.selectedKeys) {
                                                        controller.selectedKeys - card.key
                                                    } else {
                                                        controller.selectedKeys + card.key
                                                    }
                                                }
                                            } else if (previews[card.key] != null || card.text.isNotEmpty() || card.files.isNotEmpty()) {
                                                previewCardKey = card.key
                                            } else {
                                                takeCard(card)
                                            }
                                        },
                                        onLongClick = { contextMenuCard = card },
                                        onPrimaryAction = { takeCard(card) },
                                    )
                                }
                            }
                        }
                    }
                }
                else -> {
                    LazyVerticalGrid(
                        columns = GridCells.Fixed(cols),
                        contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                        modifier = Modifier.fillMaxSize(),
                    ) {
                        items(table.cards, key = { it.key }) { card ->
                            TableCardTile(
                                card = card,
                                preview = previews[card.key],
                                selecting = controller.selecting,
                                selected = card.key in controller.selectedKeys,
                                onClick = {
                                    if (controller.selecting) {
                                        if (card.text.isEmpty() && card.online) {
                                            controller.selectedKeys = if (card.key in controller.selectedKeys) {
                                                controller.selectedKeys - card.key
                                            } else {
                                                controller.selectedKeys + card.key
                                            }
                                        }
                                    } else if (previews[card.key] != null || card.text.isNotEmpty() || card.files.isNotEmpty()) {
                                        previewCardKey = card.key
                                    } else {
                                        takeCard(card)
                                    }
                                },
                                onLongClick = { contextMenuCard = card },
                                onPrimaryAction = { takeCard(card) },
                            )
                        }
                    }
                }
            }
        }

        if (controller.selecting) {
            Button(
                onClick = {
                    table.cards
                        .filter { it.key in controller.selectedKeys && it.files.isEmpty() }
                        .forEach(::takeCard)
                    controller.selectedKeys = emptySet()
                    controller.selecting = false
                },
                enabled = controller.selectedKeys.isNotEmpty(),
                shape = RoundedCornerShape(12.dp),
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 10.dp)
                    .heightIn(min = 46.dp),
            ) {
                Text("下载所选文件（${controller.selectedKeys.size}）")
            }
        } else if (table.ready) {
            Text(
                text = table.footerHint,
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.muted,
                textAlign = TextAlign.Center,
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 16.dp, vertical = 8.dp),
            )
        }
    }

    // Table "+" menu dialog
    if (showTableMenu && table.ready) {
        val itemsList = buildList<Pair<String, () -> Unit>> {
            add("照片" to { onPickUpload(table.activeCircleId, arrayOf("image/*")) })
            add("文件" to { onPickUpload(table.activeCircleId, arrayOf("*/*")) })
            add("便签" to {
                targetCircleForNote = table.activeCircleId
                showNoteDialog = true
            })
            if (table.manages) {
                add("邀请附近的人" to {
                    if (table.inviteCandidates.isEmpty()) onShowMessage("附近没有可邀请的设备")
                    else showInviteDialog = true
                })
            }
            add("茶几成员" to { showMembersDialog = true })
            add("新建茶几" to { showCreateDialog = true })
            table.members.firstOrNull { it.mine }?.let { mine ->
                val label = if (table.manages) "解散茶几" else "退出茶几"
                add(label to { removePartyTarget = mine })
            }
        }
        OptionListDialog(
            title = table.activeCircleTitle,
            options = itemsList.map { it.first },
            onDismiss = { showTableMenu = false },
            onPick = { idx ->
                showTableMenu = false
                itemsList[idx].second()
            },
        )
    }

    if (showCreateDialog) {
        var name by remember { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { showCreateDialog = false },
            title = { Text("新建茶几") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text("先在自己的设备间共享，之后可邀请其他人。", style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
                    OutlinedTextField(
                        value = name,
                        onValueChange = { name = it },
                        placeholder = { Text("茶几名称") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            },
            confirmButton = {
                Button(
                    enabled = name.isNotBlank(),
                    onClick = {
                        showCreateDialog = false
                        MobileActions.tableCreate(name.trim())
                    },
                ) { Text("创建") }
            },
            dismissButton = {
                TextButton(onClick = { showCreateDialog = false }) { Text("取消") }
            },
        )
    }

    if (showNoteDialog) {
        var noteText by remember { mutableStateOf("") }
        AlertDialog(
            onDismissRequest = { showNoteDialog = false },
            title = { Text("放便签") },
            text = {
                OutlinedTextField(
                    value = noteText,
                    onValueChange = { noteText = it },
                    placeholder = { Text("输入或粘贴文字、链接") },
                    minLines = 3,
                    maxLines = 6,
                    modifier = Modifier.fillMaxWidth(),
                )
            },
            confirmButton = {
                Button(
                    enabled = noteText.isNotBlank(),
                    onClick = {
                        val dest = targetCircleForNote
                        val payload = noteText
                        showNoteDialog = false
                        MobileActions.tablePostNote(
                            circle = dest,
                            text = payload,
                            requestId = UUID.randomUUID().toString(),
                        )
                    },
                ) { Text("放到茶几") }
            },
            dismissButton = {
                TextButton(onClick = { showNoteDialog = false }) { Text("取消") }
            },
        )
    }

    if (showInviteDialog) {
        val candidates = table.inviteCandidates
        OptionListDialog(
            title = "邀请附近的人",
            options = candidates.map { it.label },
            onDismiss = { showInviteDialog = false },
            onPick = { idx ->
                showInviteDialog = false
                val peer = candidates[idx]
                MobileActions.tableInvite(table.activeCircleId, peer.fingerprint, peer.addr)
            },
        )
    }

    if (showMembersDialog) {
        OptionListDialog(
            title = "茶几成员",
            options = table.members.map { it.displayLabel },
            onDismiss = { showMembersDialog = false },
            onPick = { idx ->
                showMembersDialog = false
                val m = table.members[idx]
                if (m.canRemove) removePartyTarget = m
            },
        )
    }

    removePartyTarget?.let { member ->
        val title = if (member.mine) {
            if (table.manages) "解散茶几" else "退出茶几"
        } else {
            "移出「${member.label}」"
        }
        val msg = if (member.id == member.circle) {
            "所有成员将失去访问权。已下载的文件会保留。"
        } else {
            "这会影响该成员的所有个人设备。已下载的文件会保留。"
        }
        AlertDialog(
            onDismissRequest = { removePartyTarget = null },
            title = { Text(title) },
            text = { Text(msg) },
            confirmButton = {
                Button(
                    colors = ButtonDefaults.buttonColors(containerColor = UnbezelColors.err),
                    onClick = {
                        removePartyTarget = null
                        MobileActions.tableLeaveParty(member.circle, member.id)
                    },
                ) { Text("确认") }
            },
            dismissButton = {
                TextButton(onClick = { removePartyTarget = null }) { Text("取消") }
            },
        )
    }

    recallTarget?.let { card ->
        AlertDialog(
            onDismissRequest = { recallTarget = null },
            title = { Text("撤回这条内容？") },
            confirmButton = {
                Button(
                    colors = ButtonDefaults.buttonColors(containerColor = UnbezelColors.err),
                    onClick = {
                        recallTarget = null
                        MobileActions.tableRecallCard(card.circle, card.key)
                    },
                ) { Text("撤回") }
            },
            dismissButton = {
                TextButton(onClick = { recallTarget = null }) { Text("取消") }
            },
        )
    }

    // Long-press card context menu
    contextMenuCard?.let { card ->
        val actions = buildList<Pair<String, () -> Unit>> {
            add((if (card.text.isEmpty()) "复制文件名" else "复制便签") to {
                copyToClipboard(card.text.ifBlank { card.name })
            })
            if (card.mine) {
                add("撤回" to { recallTarget = card })
            }
            if (card.text.isEmpty() && card.online) {
                add("多选" to {
                    controller.selecting = true
                    controller.selectedKeys = controller.selectedKeys + card.key
                })
            }
            if (card.files.isNotEmpty()) {
                add("分享" to { chooseCardFile(card, ::shareFile) })
                add("另存到本机" to { chooseCardFile(card, onSaveFileAs) })
                if (Build.VERSION.SDK_INT >= 29 && card.files.size == 1 && previews[card.key] != null) {
                    add("保存到相册" to { savePhotoToGallery(context, File(card.files.first())) })
                }
            } else if (card.text.isEmpty() && card.online) {
                add("下载" to { takeCard(card) })
            }
        }
        OptionListDialog(
            title = card.name,
            options = actions.map { it.first },
            onDismiss = { contextMenuCard = null },
            onPick = { idx ->
                contextMenuCard = null
                actions[idx].second()
            },
        )
    }

    fileChooseAction?.let { (card, action) ->
        val files = card.files.map(::File)
        OptionListDialog(
            title = "选择文件",
            options = files.map { it.name },
            onDismiss = { fileChooseAction = null },
            onPick = { idx ->
                fileChooseAction = null
                action(files[idx])
            },
        )
    }

    // Card preview dialog
    previewCardKey?.let { key ->
        val card = table.cards.firstOrNull { it.key == key }
        if (card != null) {
            val previewBmp = remember(card.files, previews[card.key]) {
                card.files.firstOrNull()?.let { path ->
                    val f = File(path)
                    if (f.isFile) BitmapFactory.decodeFile(f.path) else null
                } ?: previews[card.key]
            }
            AlertDialog(
                onDismissRequest = { previewCardKey = null },
                title = { Text(card.name, maxLines = 2, overflow = TextOverflow.Ellipsis) },
                text = {
                    Column(
                        modifier = Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        previewBmp?.let { bmp ->
                            Image(
                                bitmap = bmp.asImageBitmap(),
                                contentDescription = card.name,
                                contentScale = ContentScale.Fit,
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(max = 260.dp)
                                    .clip(RoundedCornerShape(10.dp)),
                            )
                        }
                        if (card.text.isNotEmpty()) {
                            SelectionContainer {
                                Text(
                                    text = card.text,
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = UnbezelColors.ink,
                                )
                            }
                        }
                        if (card.note.isNotEmpty()) {
                            Text(
                                text = card.note,
                                style = MaterialTheme.typography.bodySmall,
                                color = UnbezelColors.muted,
                            )
                        }
                        if (card.offline) {
                            Text(
                                text = "来源设备离线",
                                style = MaterialTheme.typography.bodySmall,
                                color = UnbezelColors.muted,
                            )
                        }
                        if (card.files.isNotEmpty()) {
                            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (Build.VERSION.SDK_INT >= 29 && card.files.size == 1 && previewBmp != null) {
                                    TextButton(onClick = { savePhotoToGallery(context, File(card.files.first())) }) {
                                        Text("保存到相册")
                                    }
                                }
                                TextButton(onClick = { chooseCardFile(card, ::shareFile) }) {
                                    Text("分享")
                                }
                            }
                        }
                    }
                },
                confirmButton = {
                    if (!card.offline) {
                        Button(
                            onClick = {
                                previewCardKey = null
                                takeCard(card)
                            },
                        ) { Text(card.primaryActionLabel) }
                    }
                },
                dismissButton = {
                    TextButton(onClick = { previewCardKey = null }) { Text("完成") }
                },
            )
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun TableCardTile(
    card: TableCardUi,
    preview: Bitmap?,
    selecting: Boolean,
    selected: Boolean,
    onClick: () -> Unit,
    onLongClick: () -> Unit,
    onPrimaryAction: () -> Unit,
) {
    Surface(
        shape = RoundedCornerShape(16.dp),
        color = UnbezelColors.cardSurface,
        border = if (selected) BorderStroke(2.dp, UnbezelColors.cobalt) else BorderStroke(1.dp, UnbezelColors.border.copy(alpha = 0.7f)),
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(16.dp))
            .combinedClickable(onClick = onClick, onLongClick = onLongClick),
    ) {
        Column(modifier = Modifier.padding(10.dp)) {
            Box(
                modifier = Modifier
                    .fillMaxWidth()
                    .height(90.dp)
                    .clip(RoundedCornerShape(10.dp))
                    .background(UnbezelColors.cobaltSoft),
                contentAlignment = Alignment.Center,
            ) {
                val bmp = remember(preview) { preview?.asImageBitmap() }
                when {
                    bmp != null -> {
                        Image(
                            bitmap = bmp,
                            contentDescription = card.name,
                            contentScale = ContentScale.Fit,
                            modifier = Modifier.fillMaxSize(),
                        )
                    }
                    card.text.isNotEmpty() -> {
                        Text(
                            text = card.text,
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.ink,
                            maxLines = 4,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier
                                .fillMaxSize()
                                .padding(8.dp),
                        )
                    }
                    else -> {
                        Icon(
                            imageVector = if (card.count > 1) Icons.Rounded.Folder else Icons.Rounded.Description,
                            contentDescription = null,
                            tint = UnbezelColors.cobalt,
                            modifier = Modifier.size(34.dp),
                        )
                    }
                }
            }

            Spacer(modifier = Modifier.height(8.dp))
            Text(
                text = card.name,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = card.metaText,
                style = MaterialTheme.typography.labelSmall,
                color = UnbezelColors.muted,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )

            Spacer(modifier = Modifier.height(6.dp))
            if (!selecting && card.fraction != null) {
                LinearProgressIndicator(
                    progress = { card.fraction.toFloat().coerceIn(0f, 1f) },
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(modifier = Modifier.height(2.dp))
                Text(
                    text = card.progressText.orEmpty(),
                    style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
                    color = UnbezelColors.muted,
                    maxLines = 1,
                )
            } else if (selecting) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    if (card.text.isNotEmpty()) {
                        Text("便签", style = MaterialTheme.typography.labelMedium, color = UnbezelColors.muted)
                    } else {
                        Icon(
                            imageVector = if (selected) Icons.Rounded.CheckCircle else Icons.Rounded.RadioButtonUnchecked,
                            contentDescription = null,
                            tint = if (selected) UnbezelColors.cobalt else UnbezelColors.muted,
                            modifier = Modifier.size(16.dp),
                        )
                        Text(
                            text = if (selected) "已选择" else "选择",
                            style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = if (selected) UnbezelColors.cobalt else UnbezelColors.muted,
                        )
                    }
                }
            } else {
                Text(
                    text = card.statusLabel,
                    style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = if (card.offline) UnbezelColors.muted else UnbezelColors.cobalt,
                    maxLines = 1,
                    modifier = Modifier.clickable(enabled = !card.offline, onClick = onPrimaryAction),
                )
            }
        }
    }
}

@Composable
private fun OptionListDialog(
    title: String,
    options: List<String>,
    onDismiss: () -> Unit,
    onPick: (Int) -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(title, maxLines = 2, overflow = TextOverflow.Ellipsis) },
        text = {
            Column(
                modifier = Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(2.dp),
            ) {
                options.forEachIndexed { idx, label ->
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 46.dp)
                            .clip(RoundedCornerShape(8.dp))
                            .clickable { onPick(idx) }
                            .padding(horizontal = 10.dp, vertical = 10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = label,
                            style = MaterialTheme.typography.bodyMedium,
                            color = if (label.startsWith("移出 ") || label == "撤回" || label == "解散茶几" || label == "退出茶几") {
                                UnbezelColors.err
                            } else {
                                UnbezelColors.ink
                            },
                        )
                    }
                }
            }
        },
        confirmButton = {},
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("取消") }
        },
    )
}

private fun savePhotoToGallery(context: Context, file: File) = thread {
    val ok = runCatching {
        val mime = MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase(Locale.US))
        require(mime != null && mime.startsWith("image/"))
        val values = ContentValues().apply {
            put(MediaStore.Images.Media.DISPLAY_NAME, file.name)
            put(MediaStore.Images.Media.MIME_TYPE, mime)
            put(MediaStore.Images.Media.RELATIVE_PATH, "Pictures/Unbezel")
            put(MediaStore.Images.Media.IS_PENDING, 1)
        }
        val dest = requireNotNull(
            context.contentResolver.insert(MediaStore.Images.Media.EXTERNAL_CONTENT_URI, values),
        )
        try {
            requireNotNull(context.contentResolver.openOutputStream(dest)).use { out ->
                file.inputStream().use { it.copyTo(out) }
            }
            val ready = ContentValues().apply { put(MediaStore.Images.Media.IS_PENDING, 0) }
            require(context.contentResolver.update(dest, ready, null, null) > 0)
        } catch (e: Exception) {
            context.contentResolver.delete(dest, null, null)
            throw e
        }
    }.isSuccess
    UnbezelState.emitNotice(if (ok) "ok" else "error", if (ok) "已保存到相册" else "保存失败，请尝试另存到本机")
}
