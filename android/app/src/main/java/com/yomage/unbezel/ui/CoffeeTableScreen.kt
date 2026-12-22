package com.yomage.unbezel.ui

import android.content.ClipboardManager
import android.content.Context
import android.graphics.Bitmap
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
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
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.StickyNote2
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.Coffee
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.GridView
import androidx.compose.material.icons.rounded.KeyboardArrowDown
import androidx.compose.material.icons.rounded.MoreHoriz
import androidx.compose.material.icons.rounded.PhotoLibrary
import androidx.compose.material.icons.rounded.Share
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Badge
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.CoffeeTableUiSnapshot
import com.yomage.unbezel.ImageFiles
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.TableCardUi
import com.yomage.unbezel.TableNotifications
import com.yomage.unbezel.TablePartyUi
import java.io.File
import java.util.UUID
import kotlinx.coroutines.delay

private class MenuEntry(val label: String, val action: () -> Unit)

/** Table UI state that outlives a tab switch. */
class CoffeeTableController(spatial: Boolean = false) {
    var selecting by mutableStateOf(false)
        private set
    var selectedKeys by mutableStateOf(emptySet<String>())
    var spatial by mutableStateOf(spatial)
    var noteDraft by mutableStateOf("")
    private var circle = ""

    fun select(keys: Set<String> = emptySet()) {
        selecting = true
        selectedKeys = keys
    }

    fun stopSelecting() {
        selecting = false
        selectedKeys = emptySet()
    }

    fun toggle(key: String) {
        selectedKeys = if (key in selectedKeys) selectedKeys - key else selectedKeys + key
    }

    /** A draft or selection made for one table must never reach another. */
    fun enter(circleId: String) {
        if (circleId == circle) return
        circle = circleId
        noteDraft = ""
        stopSelecting()
    }
}

@Composable
fun CoffeeTableScreen(
    table: CoffeeTableUiSnapshot,
    previews: Map<String, Bitmap>,
    controller: CoffeeTableController,
    onPickPhotos: (circleId: String) -> Unit,
    onPickFiles: (circleId: String) -> Unit,
    onSaveFileAs: (file: File) -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    val cols = if (LocalConfiguration.current.smallestScreenWidthDp >= 600) 3 else 2
    val circle = table.activeCircleId
    val unread = table.circles.firstOrNull { it.id == circle }?.unread ?: 0
    val actions = remember(context) { TableCardActions(context, onShowMessage) }

    var showCreateDialog by remember { mutableStateOf(false) }
    var showNote by remember(circle) { mutableStateOf(false) }
    var showTableMenu by remember { mutableStateOf(false) }
    var showMembersDialog by remember(circle) { mutableStateOf(false) }
    var showInviteDialog by remember(circle) { mutableStateOf(false) }
    var removePartyTarget by remember(circle) { mutableStateOf<TablePartyUi?>(null) }
    var recallTarget by remember(circle) { mutableStateOf<TableCardUi?>(null) }
    var viewerKey by remember(circle) { mutableStateOf<String?>(null) }
    var contextMenuCard by remember(circle) { mutableStateOf<TableCardUi?>(null) }
    var fileChooseAction by remember(circle) { mutableStateOf<Pair<TableCardUi, (File) -> Unit>?>(null) }
    // Opening your own file first unpacks the local original, then continues here.
    var openWhenReady by remember(circle) { mutableStateOf<String?>(null) }

    LaunchedEffect(circle) { controller.enter(circle) }

    // Seen on this device means shown in this view. The "new" marks stay until the user leaves.
    LaunchedEffect(circle, unread) {
        if (circle.isNotEmpty()) TableNotifications.cancel(context, circle)
        if (unread > 0) MobileActions.tableMarkSeen(circle, done = false)
    }
    DisposableEffect(circle) {
        onDispose { if (circle.isNotEmpty()) MobileActions.tableMarkSeen(circle, done = true) }
    }

    LaunchedEffect(table.cards) {
        val selectable = table.cards.filter { it.selectable }.map { it.key }.toSet()
        controller.selectedKeys = controller.selectedKeys.intersect(selectable)
        if (controller.selecting && selectable.isEmpty()) controller.stopSelecting()
        if (viewerKey != null && table.cards.isEmpty()) viewerKey = null
        openWhenReady?.let { key ->
            val card = table.cards.firstOrNull { it.key == key }
            if (card == null || card.failed) {
                openWhenReady = null
            } else if (card.files.isNotEmpty()) {
                openWhenReady = null
                actions.open(card.localFiles.first())
            }
        }
    }

    LaunchedEffect(table.message) {
        if (table.message.isNotBlank()) {
            delay(4000L)
            MobileActions.tableSetMessage(null, "")
        }
    }

    BackHandler(enabled = controller.selecting) { controller.stopSelecting() }

    fun chooseCardFile(card: TableCardUi, action: (File) -> Unit) {
        val files = card.localFiles
        if (files.size == 1) action(files.first())
        else if (files.size > 1) fileChooseAction = card to action
    }

    fun take(card: TableCardUi) {
        MobileActions.tableTakeCard(card.circle, card.key)
    }

    fun primaryAction(card: TableCardUi) {
        when {
            card.circle != circle || card.offline || card.fraction != null -> Unit
            card.kind == "link" -> actions.openLink(card)
            card.kind == "note" -> actions.copy(card)
            card.files.isNotEmpty() ->
                if (card.kind == "file") actions.open(card.localFiles.first()) else viewerKey = card.key
            else -> {
                if (card.mine) {
                    if (card.kind == "file") openWhenReady = card.key else viewerKey = card.key
                }
                take(card)
            }
        }
    }

    fun tap(card: TableCardUi) {
        if (!controller.selecting) viewerKey = card.key
        else if (card.selectable) controller.toggle(card.key)
    }

    Box(modifier = Modifier.fillMaxSize()) {
        when {
            !table.ready || (table.cards.isEmpty() && table.uploads.isEmpty()) ->
                EmptyTable(table, onCreate = { showCreateDialog = true })
            controller.spatial -> TableSpaceView(
                cards = table.cards,
                previews = previews,
                selecting = controller.selecting,
                selectedKeys = controller.selectedKeys,
                onClick = ::tap,
                onMenu = { contextMenuCard = it },
                onPrimaryAction = ::primaryAction,
                onMove = { card, x, y -> MobileActions.tableMoveCard(card.circle, card.key, x, y) },
                insets = ControlInsets,
            )
            else -> LazyVerticalGrid(
                columns = GridCells.Fixed(cols),
                contentPadding = ControlInsets,
                horizontalArrangement = Arrangement.spacedBy(16.dp),
                verticalArrangement = Arrangement.spacedBy(20.dp),
                modifier = Modifier.fillMaxSize().padding(horizontal = 16.dp),
            ) {
                items(table.uploads, key = { "upload:${it.id}" }) { TableUploadTile(it) }
                items(table.cards, key = { it.key }) { card ->
                    TableCardTile(
                        card = card,
                        preview = previews[card.key],
                        selecting = controller.selecting,
                        selected = card.key in controller.selectedKeys,
                        onClick = { tap(card) },
                        onMenu = { contextMenuCard = card },
                        onPrimaryAction = { primaryAction(card) },
                    )
                }
                item(key = "hint", span = { GridItemSpan(maxLineSpan) }) { AudienceHint(table.footerHint) }
            }
        }

        Column(
            modifier = Modifier.align(Alignment.TopCenter).fillMaxWidth(),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Row(
                modifier = Modifier.fillMaxWidth().padding(horizontal = 14.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (controller.selecting) {
                    PaperCapsule {
                        Text(
                            text = "已选择 ${controller.selectedKeys.size} 项",
                            style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                            color = TablePaper.ink,
                            modifier = Modifier.padding(horizontal = 18.dp),
                        )
                    }
                    Spacer(modifier = Modifier.weight(1f))
                    PaperCapsule {
                        TextButton(onClick = { controller.stopSelecting() }) { Text("取消") }
                    }
                } else {
                    Box(modifier = Modifier.weight(1f)) {
                        TableNameCapsule(table, otherUnread = table.unreadTotal > unread)
                    }
                    if (table.ready) {
                        MembersCapsule(
                            table = table,
                            onOpen = { showMembersDialog = true },
                            onInvite = {
                                if (table.inviteCandidates.isEmpty()) onShowMessage("附近没有可邀请的设备")
                                else showInviteDialog = true
                            },
                        )
                        PaperCapsule {
                            IconButton(onClick = { showTableMenu = true }) {
                                Icon(Icons.Rounded.MoreHoriz, contentDescription = "茶几选项", tint = TablePaper.ink)
                            }
                        }
                    }
                }
            }
            val status = table.message.ifBlank {
                table.uploads.firstOrNull()?.takeIf { controller.spatial }
                    ?.let { "${it.statusText} ${it.name}" }.orEmpty()
            }
            if (status.isNotBlank()) {
                Surface(
                    shape = RoundedCornerShape(12.dp),
                    color = UnbezelColors.ink,
                    shadowElevation = 4.dp,
                    modifier = Modifier.padding(horizontal = 16.dp),
                ) {
                    Text(
                        text = status,
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.canvasBg,
                        modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp),
                    )
                }
            }
        }

        if (table.ready) {
            PaperCapsule(
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(horizontal = 14.dp, vertical = 12.dp)
                    .widthIn(max = 480.dp),
            ) {
                Row(
                    modifier = Modifier.fillMaxWidth().padding(4.dp),
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    if (controller.selecting) {
                        val chosen = table.cards.filter { it.key in controller.selectedKeys }
                        val missing = chosen.filter { it.files.isEmpty() && it.fraction == null }
                        DockButton(
                            label = "分享",
                            icon = Icons.Rounded.Share,
                            enabled = chosen.isNotEmpty() && chosen.all { it.files.isNotEmpty() },
                            modifier = Modifier.weight(1f),
                        ) {
                            actions.share(chosen.flatMap { it.localFiles })
                            controller.stopSelecting()
                        }
                        DockButton(
                            label = "下载（${missing.size}）",
                            icon = Icons.Rounded.Download,
                            primary = true,
                            enabled = missing.isNotEmpty(),
                            modifier = Modifier.weight(1f),
                        ) {
                            missing.forEach(::take)
                            controller.stopSelecting()
                        }
                    } else {
                        // Arranging moves the cards for everyone, so it is offered only where that shows.
                        if (controller.spatial) {
                            DockButton("整理", Icons.Rounded.GridView, Modifier.weight(1f)) {
                                MobileActions.tableArrange(circle)
                            }
                        }
                        DockButton("便签", Icons.AutoMirrored.Rounded.StickyNote2, Modifier.weight(1f)) {
                            showNote = true
                        }
                        DockButton("照片", Icons.Rounded.PhotoLibrary, Modifier.weight(1f)) { onPickPhotos(circle) }
                        DockButton("放文件", Icons.Rounded.Folder, Modifier.weight(1.3f), primary = true) {
                            onPickFiles(circle)
                        }
                    }
                }
            }
        }
    }

    if (showTableMenu && table.ready) {
        val entries = buildList<MenuEntry> {
            add(MenuEntry(if (controller.spatial) "切换到网格视图" else "切换到空间视图") {
                controller.spatial = !controller.spatial
            })
            if (table.manages) {
                add(MenuEntry("邀请附近的人") {
                    if (table.inviteCandidates.isEmpty()) onShowMessage("附近没有可邀请的设备")
                    else showInviteDialog = true
                })
            }
            add(MenuEntry("茶几成员") { showMembersDialog = true })
            add(MenuEntry("刷新") { MobileActions.tableRefresh() })
            add(MenuEntry("新建茶几") { showCreateDialog = true })
            table.members.firstOrNull { it.mine }?.let { mine ->
                add(MenuEntry(if (table.manages) "解散茶几" else "退出茶几") { removePartyTarget = mine })
            }
        }
        OptionListDialog(
            title = table.activeCircleTitle,
            options = entries.map { it.label },
            onDismiss = { showTableMenu = false },
            onPick = { idx ->
                showTableMenu = false
                entries[idx].action()
            },
        )
    }

    if (showNote) {
        NoteSheet(
            title = table.activeCircleTitle,
            draft = controller.noteDraft,
            onDraftChange = { controller.noteDraft = it },
            onDismiss = { showNote = false },
            onPost = {
                val posted = MobileActions.tablePostNote(circle, controller.noteDraft, UUID.randomUUID().toString())
                if (posted) {
                    controller.noteDraft = ""
                    showNote = false
                }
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

    viewerKey?.let { key ->
        TableCardViewer(
            cards = table.cards,
            initialKey = key,
            previews = previews,
            actions = actions,
            onPrimaryAction = ::primaryAction,
            onSaveAs = { chooseCardFile(it, onSaveFileAs) },
            onRecall = { recallTarget = it },
            onDismiss = { viewerKey = null },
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

    contextMenuCard?.let { card ->
        val entries = buildList<MenuEntry> {
            when {
                card.kind == "link" -> add(MenuEntry("打开链接") { actions.openLink(card) })
                card.isText || card.offline || card.fraction != null -> Unit
                card.files.isEmpty() -> add(MenuEntry(card.primaryActionLabel) { primaryAction(card) })
                else -> {
                    add(MenuEntry("打开") { chooseCardFile(card, actions::open) })
                    add(MenuEntry("分享") { actions.share(card.localFiles) })
                    add(MenuEntry("另存到本机") { chooseCardFile(card, onSaveFileAs) })
                    if (actions.canSaveToGallery && card.localFiles.any(ImageFiles::isImage)) {
                        add(MenuEntry("存到相册") { actions.saveToGallery(card.localFiles) })
                    }
                }
            }
            add(MenuEntry(if (card.isText) "复制" else "复制文件名") { actions.copy(card) })
            if (card.selectable) add(MenuEntry("多选") { controller.select(setOf(card.key)) })
            if (card.mine) add(MenuEntry("撤回") { recallTarget = card })
        }
        OptionListDialog(
            title = card.name,
            detail = card.metaText,
            options = entries.map { it.label },
            onDismiss = { contextMenuCard = null },
            onPick = { idx ->
                contextMenuCard = null
                entries[idx].action()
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
}

/** Room for the floating header and dock. */
private val ControlInsets = PaddingValues(top = 80.dp, bottom = 92.dp)

private val AvatarColors = listOf(
    Color(0xFFC2410C),
    Color(0xFF067647),
    Color(0xFF7A4E7E),
    Color(0xFF93370D),
    Color(0xFF1E6A8D),
)

@Composable
private fun TableNameCapsule(table: CoffeeTableUiSnapshot, otherUnread: Boolean) {
    var menuOpen by remember { mutableStateOf(false) }
    PaperCapsule {
        Row(
            modifier = Modifier
                .clickable(enabled = table.canSwitchCircle, onClickLabel = "切换茶几") { menuOpen = true }
                .heightIn(min = 48.dp)
                .padding(start = 18.dp, end = if (table.canSwitchCircle) 10.dp else 18.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            Text(
                text = table.activeCircleTitle,
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.Bold),
                color = TablePaper.ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f, fill = false),
            )
            if (table.canSwitchCircle) {
                if (otherUnread) Badge(containerColor = UnbezelColors.cobalt)
                Icon(
                    imageVector = Icons.Rounded.KeyboardArrowDown,
                    contentDescription = null,
                    tint = TablePaper.muted,
                    modifier = Modifier.size(20.dp),
                )
            }
        }
        DropdownMenu(expanded = menuOpen, onDismissRequest = { menuOpen = false }) {
            table.circles.forEach { circle ->
                val active = circle.id == table.activeCircleId
                DropdownMenuItem(
                    text = {
                        Text(
                            text = circle.title,
                            fontWeight = if (active) FontWeight.Bold else FontWeight.Normal,
                            color = if (active) UnbezelColors.cobalt else UnbezelColors.ink,
                        )
                    },
                    trailingIcon = {
                        if (circle.unread > 0) Badge(containerColor = UnbezelColors.cobalt) { Text("${circle.unread}") }
                    },
                    onClick = {
                        menuOpen = false
                        MobileActions.tableSelectCircle(circle.id)
                    },
                )
            }
        }
    }
}

@Composable
private fun MembersCapsule(table: CoffeeTableUiSnapshot, onOpen: () -> Unit, onInvite: () -> Unit) {
    val shown = table.members.take(3)
    PaperCapsule {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Row(
                modifier = Modifier
                    .clickable(onClickLabel = "查看茶几成员", onClick = onOpen)
                    .heightIn(min = 48.dp)
                    .padding(start = 11.dp, end = if (table.manages) 2.dp else 11.dp)
                    .clearAndSetSemantics { contentDescription = "${table.members.size} 位成员" },
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy((-8).dp),
            ) {
                shown.forEach { member ->
                    Avatar(
                        text = if (member.mine) "我" else initialOf(member.label),
                        color = if (member.mine) UnbezelColors.cobalt
                        else AvatarColors[member.id.hashCode().mod(AvatarColors.size)],
                    )
                }
                if (table.members.size > shown.size) {
                    Avatar("+${table.members.size - shown.size}", TablePaper.muted)
                }
            }
            if (table.manages) {
                IconButton(onClick = onInvite, modifier = Modifier.size(width = 40.dp, height = 48.dp)) {
                    Icon(
                        imageVector = Icons.Rounded.Add,
                        contentDescription = "邀请附近的人",
                        tint = TablePaper.ink,
                        modifier = Modifier.size(20.dp),
                    )
                }
            }
        }
    }
}

private fun initialOf(name: String): String {
    val trimmed = name.trim()
    return if (trimmed.isEmpty()) "?" else String(Character.toChars(trimmed.codePointAt(0)))
}

@Composable
private fun Avatar(text: String, color: Color) {
    Box(
        modifier = Modifier
            .size(28.dp)
            .clip(CircleShape)
            .background(TablePaper.floating)
            .padding(2.dp)
            .clip(CircleShape)
            .background(color),
        contentAlignment = Alignment.Center,
    ) {
        Text(
            text = text,
            style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
            color = Color.White,
            maxLines = 1,
        )
    }
}

@Composable
private fun AudienceHint(text: String) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelSmall,
        color = TablePaper.muted,
        textAlign = TextAlign.Center,
        modifier = Modifier.fillMaxWidth(),
    )
}

@Composable
private fun DockButton(
    label: String,
    icon: ImageVector,
    modifier: Modifier = Modifier,
    primary: Boolean = false,
    enabled: Boolean = true,
    onClick: () -> Unit,
) {
    val color = (if (primary) Color.White else TablePaper.ink).copy(alpha = if (enabled) 1f else 0.5f)
    val fill = when {
        !primary -> Color.Transparent
        enabled -> UnbezelColors.cobalt
        else -> UnbezelColors.cobalt.copy(alpha = 0.5f)
    }
    Row(
        modifier = modifier
            .clip(RoundedCornerShape(24.dp))
            .background(fill)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick)
            .heightIn(min = 48.dp)
            .padding(horizontal = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(5.dp, Alignment.CenterHorizontally),
    ) {
        Icon(icon, contentDescription = null, tint = color, modifier = Modifier.size(18.dp))
        Text(
            text = label,
            style = MaterialTheme.typography.labelLarge.copy(fontWeight = FontWeight.SemiBold),
            color = color,
            maxLines = 1,
        )
    }
}

@Composable
private fun EmptyTable(table: CoffeeTableUiSnapshot, onCreate: () -> Unit) {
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
            color = TablePaper.ink,
            textAlign = TextAlign.Center,
        )
        Spacer(modifier = Modifier.height(6.dp))
        Text(
            text = table.emptySubtitle,
            style = MaterialTheme.typography.bodyMedium,
            color = TablePaper.muted,
            textAlign = TextAlign.Center,
        )
        if (table.ready) {
            Spacer(modifier = Modifier.height(16.dp))
            AudienceHint(table.footerHint)
        } else {
            Spacer(modifier = Modifier.height(16.dp))
            Button(onClick = onCreate) {
                Icon(Icons.Rounded.Add, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(modifier = Modifier.width(6.dp))
                Text("新建茶几")
            }
        }
    }
}

/** Closing the sheet keeps the draft. It is dropped only after posting or switching tables. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun NoteSheet(
    title: String,
    draft: String,
    onDraftChange: (String) -> Unit,
    onDismiss: () -> Unit,
    onPost: () -> Unit,
) {
    val context = LocalContext.current
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = UnbezelColors.cardSurface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .imePadding()
                .navigationBarsPadding()
                .padding(start = 20.dp, end = 20.dp, bottom = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                text = "写便签到「$title」",
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            OutlinedTextField(
                value = draft,
                onValueChange = onDraftChange,
                placeholder = { Text("输入或粘贴文字、链接") },
                minLines = 4,
                maxLines = 10,
                modifier = Modifier.fillMaxWidth(),
            )
            Row(verticalAlignment = Alignment.CenterVertically) {
                TextButton(
                    onClick = {
                        val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                        val text = clipboard.primaryClip?.takeIf { it.itemCount > 0 }
                            ?.getItemAt(0)?.coerceToText(context)?.toString().orEmpty()
                        onDraftChange(draft + text)
                    },
                ) { Text("粘贴") }
                Spacer(modifier = Modifier.weight(1f))
                Button(onClick = onPost, enabled = draft.isNotBlank()) { Text("放到茶几") }
            }
        }
    }
}

@Composable
private fun OptionListDialog(
    title: String,
    detail: String = "",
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
                if (detail.isNotBlank()) {
                    Text(detail, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
                }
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
