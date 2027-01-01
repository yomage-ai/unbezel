package com.yomage.unbezel.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.provider.Settings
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
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.MoreHoriz
import androidx.compose.material.icons.rounded.PhoneAndroid
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.Visibility
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.NearbyPeerUi
import com.yomage.unbezel.PendingInvitationUi
import com.yomage.unbezel.PersonalMemberUi
import com.yomage.unbezel.PersonalUiSnapshot
import com.yomage.unbezel.UpdatePlanUi
import kotlin.math.roundToInt

/**
 * The stage shows and selects, the rows act. Without a choice the first online device is shown
 * selected, but a file or screen target is only set by pressing that device's own button.
 */
@Composable
fun DevicesScreen(
    snapshot: MobileUiSnapshot,
    deviceName: String,
    controlRoleEnabled: Boolean,
    accessibilityConnected: Boolean,
    onRescanNearby: () -> Unit,
    onSendFile: (route: String) -> Unit,
    onViewScreen: (member: PersonalMemberUi) -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    val personal = snapshot.personal
    var pairingPeer by remember { mutableStateOf<NearbyPeerUi?>(null) }
    var removeMember by remember { mutableStateOf<PersonalMemberUi?>(null) }
    var showAddDevice by remember { mutableStateOf(false) }
    var showUpdatePlan by remember { mutableStateOf<UpdatePlanUi?>(null) }
    var chosen by rememberSaveable { mutableStateOf<String?>(null) }
    var pendingFileMemberFingerprint by remember { mutableStateOf<String?>(null) }

    val selected = personal.members.firstOrNull { it.fingerprint == chosen }
        ?: personal.members.firstOrNull { it.reachable }
        ?: personal.members.firstOrNull { it.route != null }
    val copyCode = {
        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.setPrimaryClip(ClipData.newPlainText("Unbezel 配对码", snapshot.fingerprint))
        onShowMessage("已复制本机配对码")
    }
    // The invitation is answered on this page, so the sheet must not cover it.
    LaunchedEffect(personal.pending?.token) {
        if (personal.pending != null) showAddDevice = false
    }
    // Auto-open the file picker once an on-demand WAN dial completes.
    LaunchedEffect(personal.members, pendingFileMemberFingerprint) {
        val pendingFp = pendingFileMemberFingerprint ?: return@LaunchedEffect
        val member = personal.members.firstOrNull { it.fingerprint == pendingFp }
        if (member == null || !member.reachable || member.paused) {
            pendingFileMemberFingerprint = null
        } else if (member.route != null) {
            pendingFileMemberFingerprint = null
            onSendFile(member.route)
        }
    }
    val thisDevice = StageScreen(key = null, name = "本机", kind = "mobile")

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(start = 14.dp, end = 14.dp, top = 4.dp, bottom = 20.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (personal.blocked) {
            item(key = "blocked") {
                NoticeCard(
                    title = "名册未能保存，已暂停连接",
                    text = "重新保存后会自动恢复连接。",
                    action = "重新保存",
                    onAction = { MobileActions.retrySpace() },
                )
            }
        }
        personal.pending?.let { invitation ->
            item(key = "pending") { InvitationCard(invitation) }
        }
        if (controlRoleEnabled && !accessibilityConnected) {
            item(key = "accessibility") {
                NoticeCard(
                    title = "跨屏操控需开启无障碍服务",
                    text = "开启后即可用电脑鼠标和键盘控制本机。",
                    action = "去开启",
                    onAction = { context.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) },
                )
            }
        }

        item(key = "stage") {
            if (personal.joined) {
                DeviceStage(
                    screens = personal.members.filter { it.reachable }
                        .map {
                            StageScreen(
                                key = it.fingerprint,
                                name = it.displayName,
                                kind = it.platformKind,
                                standby = it.wanReachable && !it.online,
                                screenOff = it.screenOff,
                                streaming = it.streaming,
                            )
                        } + thisDevice,
                    selectedKey = selected?.fingerprint,
                    onSelect = { chosen = it },
                )
            } else {
                DeviceStage(
                    screens = listOf(StageScreen(key = null, name = "你的电脑", kind = "windows"), thisDevice),
                    selectedKey = null,
                    onSelect = {},
                    hint = {
                        Text(
                            text = "在同一局域网的电脑、手机或平板上打开 Unbezel",
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                            textAlign = TextAlign.Center,
                            modifier = Modifier.padding(horizontal = 16.dp),
                        )
                    },
                )
            }
        }

        if (personal.joined) {
            item(key = "my_devices") {
                MyDevicesCard(
                    personal = personal,
                    selected = selected,
                    pendingFileMemberFingerprint = pendingFileMemberFingerprint,
                    onSelect = {
                        chosen = it.fingerprint
                        pendingFileMemberFingerprint = null
                    },
                    onAddDevice = { showAddDevice = true },
                    onOpenUpdates = { showUpdatePlan = it },
                    onSendFile = { member ->
                        val route = member.route
                        if (route != null) {
                            onSendFile(route)
                        } else if (member.wanReachable) {
                            pendingFileMemberFingerprint = member.fingerprint
                            MobileActions.connectWanPeer(member.fingerprint, openStream = false)
                            onShowMessage("正在接通「${member.displayName}」，接通后将打开文件选择器")
                        }
                    },
                    onViewScreen = onViewScreen,
                    onSendWakeOnLan = { member ->
                        val peerKey = member.peerId?.takeIf { it.isNotBlank() } ?: member.fingerprint
                        if (MobileActions.sendWakeOnLan(peerKey)) {
                            onShowMessage("已向「${member.displayName}」发送局域网唤醒 (WoL)")
                        }
                    },
                    onRequestRemove = { removeMember = it },
                )
            }
        } else {
            item(key = "nearby") {
                UnbezelCard {
                    NearbyPeers(personal, snapshot.nearbyPeers, onRescanNearby, onSelectPair = { pairingPeer = it })
                }
            }
        }

        item(key = "this_device") {
            ThisDeviceRow(deviceName, snapshot.fingerprint, onCopyCode = copyCode)
        }
    }

    if (showAddDevice) {
        AddDeviceSheet(
            snapshot = snapshot,
            onCopyCode = copyCode,
            onRescan = onRescanNearby,
            onSelectPair = {
                showAddDevice = false
                pairingPeer = it
            },
            onDismiss = { showAddDevice = false },
        )
    }

    pairingPeer?.let { peer ->
        AlertDialog(
            onDismissRequest = { pairingPeer = null },
            title = { Text("加入我的设备？") },
            text = {
                Text(
                    "请在「${peer.displayName}」上核对配对码 ${peer.fingerprint}。" +
                        "加入后将同步剪贴板，可互传文件并使用支持的画面和键鼠功能。请仅添加自己的设备。"
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        pairingPeer = null
                        MobileActions.pairPeer(
                            id = peer.id,
                            code = peer.fingerprint,
                            addr = peer.addr,
                        )
                    },
                ) { Text("加入我的设备") }
            },
            dismissButton = {
                TextButton(onClick = { pairingPeer = null }) { Text("取消") }
            },
        )
    }

    removeMember?.let { member ->
        AlertDialog(
            onDismissRequest = { removeMember = null },
            title = { Text("移除「${member.displayName}」？") },
            text = { Text(snapshot.personal.removeMemberWarning) },
            confirmButton = {
                Button(
                    colors = ButtonDefaults.buttonColors(containerColor = UnbezelColors.err),
                    onClick = {
                        removeMember = null
                        MobileActions.removeMember(member.fingerprint)
                    },
                ) { Text("移除") }
            },
            dismissButton = {
                TextButton(onClick = { removeMember = null }) { Text("取消") }
            },
        )
    }

    showUpdatePlan?.let { plan ->
        AlertDialog(
            onDismissRequest = { showUpdatePlan = null },
            title = { Text("设备更新") },
            text = {
                Column(modifier = Modifier.verticalScroll(rememberScrollState())) {
                    Text(
                        text = plan.details,
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.ink,
                    )
                }
            },
            confirmButton = {
                if (plan.targets.isNotEmpty()) {
                    Button(
                        onClick = {
                            showUpdatePlan = null
                            MobileActions.installUpdates(plan.targets)
                        },
                    ) { Text("更新 ${plan.targets.size} 台设备") }
                }
            },
            dismissButton = {
                TextButton(onClick = { showUpdatePlan = null }) { Text("关闭") }
            },
        )
    }
}

@Composable
private fun NoticeCard(title: String, text: String, action: String, onAction: () -> Unit) {
    UnbezelCard(
        containerColor = UnbezelColors.warnSoft,
        borderColor = UnbezelColors.warnText.copy(alpha = 0.25f),
    ) {
        Row(
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            SoftIconBadge(
                icon = Icons.Rounded.WarningAmber,
                tint = UnbezelColors.warnText,
                background = UnbezelColors.warnText.copy(alpha = 0.12f),
            )
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = title,
                    style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.warnText,
                )
                Text(
                    text = text,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.warnText,
                )
            }
            TextButton(onClick = onAction) { Text(action, fontWeight = FontWeight.SemiBold) }
        }
    }
}

@Composable
private fun InvitationCard(invitation: PendingInvitationUi) {
    UnbezelCard(borderColor = UnbezelColors.cobalt) {
        Text(
            text = "「${invitation.name}」请求加入我的设备",
            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
            color = UnbezelColors.ink,
        )
        PairingCode(invitation.code)
        Text(
            text = "请核对两端配对码。加入后将同步剪贴板，可互传文件并使用设备支持的画面和键鼠功能。请仅添加自己的设备。",
            style = MaterialTheme.typography.bodySmall,
            color = UnbezelColors.muted,
        )
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            ActionButton("拒绝", icon = null, primary = false, modifier = Modifier.weight(1f)) {
                MobileActions.respondPair(invitation.token, accept = false)
            }
            ActionButton("加入我的设备", icon = null, primary = true, modifier = Modifier.weight(1f)) {
                MobileActions.respondPair(invitation.token, accept = true)
            }
        }
    }
}

@Composable
private fun PairingCode(code: String) {
    Text(
        text = code,
        style = MaterialTheme.typography.titleMedium.copy(
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.SemiBold,
        ),
        color = UnbezelColors.ink,
        textAlign = TextAlign.Center,
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(UnbezelColors.cardAlt)
            .padding(horizontal = 12.dp, vertical = 14.dp),
    )
}

@Composable
private fun MyDevicesCard(
    personal: PersonalUiSnapshot,
    selected: PersonalMemberUi?,
    pendingFileMemberFingerprint: String?,
    onSelect: (PersonalMemberUi) -> Unit,
    onAddDevice: () -> Unit,
    onOpenUpdates: (UpdatePlanUi) -> Unit,
    onSendFile: (member: PersonalMemberUi) -> Unit,
    onViewScreen: (member: PersonalMemberUi) -> Unit,
    onSendWakeOnLan: (member: PersonalMemberUi) -> Unit,
    onRequestRemove: (PersonalMemberUi) -> Unit,
) {
    UnbezelCard {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = "我的设备",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                Text(
                    text = personal.deviceCountText,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                )
            }
            FilledTonalButton(
                onClick = onAddDevice,
                shape = RoundedCornerShape(10.dp),
                contentPadding = PaddingValues(horizontal = 12.dp),
            ) {
                Icon(Icons.Rounded.Add, contentDescription = null, modifier = Modifier.size(18.dp))
                Spacer(modifier = Modifier.width(4.dp))
                Text("添加设备", fontWeight = FontWeight.SemiBold)
            }
        }

        personal.updates?.let { plan ->
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(12.dp))
                    .background(UnbezelColors.cobaltSoft)
                    .clickable { onOpenUpdates(plan) }
                    .heightIn(min = 48.dp)
                    .padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = plan.summary,
                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                    color = UnbezelColors.cobalt,
                    modifier = Modifier.weight(1f),
                )
                Icon(Icons.Rounded.ChevronRight, contentDescription = null, tint = UnbezelColors.cobalt)
            }
        }

        if (personal.members.isEmpty()) {
            Text(
                text = "还没有其他设备。添加自己的电脑、手机或平板后即可互传。",
                style = MaterialTheme.typography.bodyMedium,
                color = UnbezelColors.muted,
            )
        }
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            personal.members.forEach { member ->
                key(member.fingerprint) {
                    val active = member.fingerprint == selected?.fingerprint
                    MemberRow(
                        member = member,
                        active = active,
                        onSelect = { onSelect(member) },
                        onSendWakeOnLan = { onSendWakeOnLan(member) },
                        onRemove = { onRequestRemove(member) },
                    )
                    val viewLabel = member.viewActionLabel.ifBlank { if (member.streaming) "回到画面" else "进入画面" }
                    if (active && member.reachable) {
                        val dialingForFile = pendingFileMemberFingerprint == member.fingerprint
                        Row(
                            modifier = Modifier.padding(top = 4.dp, bottom = 6.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            ActionButton(
                                label = if (dialingForFile) "接通中…" else "发文件",
                                icon = Icons.Rounded.ArrowUpward,
                                primary = !member.streaming,
                                modifier = Modifier.weight(1f),
                            ) {
                                onSendFile(member)
                            }
                            ActionButton(
                                label = viewLabel,
                                icon = Icons.Rounded.Visibility,
                                primary = member.streaming,
                                modifier = Modifier.weight(1f),
                            ) {
                                onViewScreen(member)
                            }
                        }
                    } else if (active && !member.reachable && !member.paused && member.wolSupported) {
                        Row(
                            modifier = Modifier.padding(top = 4.dp, bottom = 6.dp),
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            ActionButton(
                                label = "唤醒电脑 (WoL)",
                                icon = Icons.Rounded.PowerSettingsNew,
                                primary = true,
                                modifier = Modifier.weight(1f),
                            ) {
                                onSendWakeOnLan(member)
                            }
                        }
                    }
                }
            }
        }

        if (personal.pairing) WaitingRow("等待另一台设备确认…")
        if (personal.remaining > 0) {
            Text(
                text = "还有 ${personal.remaining} 台设备待同步",
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.muted,
            )
        }
        if (personal.message.isNotBlank()) {
            Text(
                text = personal.message,
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.muted,
            )
        }
    }
}

@Composable
private fun MemberRow(
    member: PersonalMemberUi,
    active: Boolean,
    onSelect: () -> Unit,
    onSendWakeOnLan: () -> Unit,
    onRemove: () -> Unit,
) {
    var menuExpanded by remember { mutableStateOf(false) }
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(if (active) UnbezelColors.cobaltSoft else Color.Transparent)
            .selectable(selected = active, onClick = onSelect)
            .heightIn(min = 56.dp)
            .padding(start = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        SoftIconBadge(
            icon = platformIconForKind(member.platformKind),
            tint = when {
                member.online || member.wanReachable -> UnbezelColors.cobalt
                else -> UnbezelColors.muted
            },
            background = when {
                active -> UnbezelColors.cardSurface
                member.online || member.wanReachable -> UnbezelColors.cobaltSoft
                else -> UnbezelColors.cardAlt
            },
        )
        Column(modifier = Modifier.weight(1f).padding(vertical = 6.dp)) {
            Text(
                text = member.displayName,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = if (member.reachable) UnbezelColors.ink else UnbezelColors.muted,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = "${member.statusText} · ${member.platformLabel}",
                style = MaterialTheme.typography.bodySmall,
                color = when {
                    member.online && !member.paused -> UnbezelColors.okText
                    member.wanReachable && !member.paused -> UnbezelColors.cobalt
                    else -> UnbezelColors.muted
                },
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Box {
            IconButton(onClick = { menuExpanded = true }) {
                Icon(
                    imageVector = Icons.Rounded.MoreHoriz,
                    contentDescription = "管理${member.displayName}",
                    tint = UnbezelColors.muted,
                )
            }
            DropdownMenu(expanded = menuExpanded, onDismissRequest = { menuExpanded = false }) {
                Text(
                    text = "配对码 ${member.code}",
                    style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                    color = UnbezelColors.muted,
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
                )
                if (member.connectionPathLabel.isNotBlank() || member.rttMs != null) {
                    val pathLine = buildString {
                        if (member.connectionPathLabel.isNotBlank()) append(member.connectionPathLabel)
                        member.rttMs?.let { rtt ->
                            if (!member.connectionPathLabel.contains("ms", ignoreCase = true)) {
                                if (isNotEmpty()) append(" · ")
                                append("${rtt.roundToInt()} ms")
                            }
                        }
                    }
                    Text(
                        text = pathLine,
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                        modifier = Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                    )
                }
                if (member.screenOff && member.reachable) {
                    DropdownMenuItem(
                        text = { Text("唤醒远端屏幕") },
                        onClick = {
                            menuExpanded = false
                            MobileActions.wakeRemoteDisplay(
                                target = member.route ?: member.fingerprint,
                                openStream = false,
                            )
                        },
                    )
                }
                if (!member.reachable && !member.paused && member.wolSupported) {
                    DropdownMenuItem(
                        text = { Text("唤醒电脑 (WoL)") },
                        onClick = {
                            menuExpanded = false
                            onSendWakeOnLan()
                        },
                    )
                }
                DropdownMenuItem(
                    text = { Text(if (member.paused) "恢复连接" else "暂停连接") },
                    onClick = {
                        menuExpanded = false
                        MobileActions.pauseMember(member.fingerprint, paused = !member.paused)
                    },
                )
                DropdownMenuItem(
                    text = { Text("移除设备") },
                    onClick = {
                        menuExpanded = false
                        onRemove()
                    },
                )
            }
        }
    }
}

@Composable
private fun WaitingRow(text: String) {
    Row(
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        CircularProgressIndicator(modifier = Modifier.size(18.dp), strokeWidth = 2.dp)
        Text(text, style = MaterialTheme.typography.bodyMedium, color = UnbezelColors.ink)
    }
}

/** Name, visibility aid and pairing code of this phone, like the desktop's status bar. */
@Composable
private fun ThisDeviceRow(deviceName: String, code: String, onCopyCode: () -> Unit) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .clickable(enabled = code.isNotBlank(), onClickLabel = "复制配对码", onClick = onCopyCode)
            .heightIn(min = 48.dp)
            .padding(horizontal = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(
            imageVector = Icons.Rounded.PhoneAndroid,
            contentDescription = null,
            tint = UnbezelColors.muted,
            modifier = Modifier.size(18.dp),
        )
        Text(
            text = deviceName.ifBlank { "本机" },
            style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.SemiBold),
            color = UnbezelColors.ink,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.weight(1f),
        )
        Text("配对码", style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
        Text(
            text = code.ifBlank { "生成中…" },
            style = MaterialTheme.typography.bodySmall.copy(
                fontFamily = FontFamily.Monospace,
                fontWeight = FontWeight.SemiBold,
            ),
            color = UnbezelColors.ink,
        )
        if (code.isNotBlank()) {
            Icon(
                imageVector = Icons.Rounded.ContentCopy,
                contentDescription = null,
                tint = UnbezelColors.muted,
                modifier = Modifier.size(16.dp),
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun AddDeviceSheet(
    snapshot: MobileUiSnapshot,
    onCopyCode: () -> Unit,
    onRescan: () -> Unit,
    onSelectPair: (NearbyPeerUi) -> Unit,
    onDismiss: () -> Unit,
) {
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        containerColor = UnbezelColors.cardSurface,
    ) {
        Column(
            modifier = Modifier
                .fillMaxWidth()
                .verticalScroll(rememberScrollState())
                .navigationBarsPadding()
                .padding(start = 20.dp, end = 20.dp, bottom = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(
                text = "添加设备",
                style = MaterialTheme.typography.titleLarge.copy(fontWeight = FontWeight.Bold),
                color = UnbezelColors.ink,
            )
            Text(
                text = "在另一台设备上核对本机配对码",
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.muted,
            )
            if (snapshot.fingerprint.isNotBlank()) {
                Box(modifier = Modifier.clickable(onClickLabel = "复制配对码", onClick = onCopyCode)) {
                    PairingCode(snapshot.fingerprint)
                }
            }
            NearbyPeers(snapshot.personal, snapshot.nearbyPeers, onRescan, onSelectPair)
        }
    }
}

@Composable
private fun NearbyPeers(
    personal: PersonalUiSnapshot,
    peers: List<NearbyPeerUi>,
    onRescan: () -> Unit,
    onSelectPair: (NearbyPeerUi) -> Unit,
) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        Text(
            text = "附近设备",
            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
            color = UnbezelColors.ink,
            modifier = Modifier.weight(1f),
        )
        TextButton(onClick = onRescan) { Text("重新扫描", fontWeight = FontWeight.SemiBold) }
    }
    if (personal.pairing) WaitingRow("等待另一台设备确认…")
    if (!personal.joined && personal.message.isNotBlank()) {
        Text(personal.message, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
    }
    if (peers.isEmpty()) {
        WaitingRow("正在查找附近设备…")
        Text(
            text = "请在另一台设备上打开 Unbezel，并连接同一网络",
            style = MaterialTheme.typography.bodySmall,
            color = UnbezelColors.muted,
        )
    }
    peers.forEach { peer ->
        key(peer.id) {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                SoftIconBadge(icon = platformIconForKind(peer.platformKind))
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = peer.displayName,
                        style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = peer.subtitle,
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                FilledTonalButton(
                    onClick = { onSelectPair(peer) },
                    enabled = peer.canPair,
                    shape = RoundedCornerShape(10.dp),
                    contentPadding = PaddingValues(horizontal = 12.dp),
                    modifier = Modifier.heightIn(min = 48.dp),
                ) { Text("加入我的设备", fontWeight = FontWeight.SemiBold) }
            }
        }
    }
}
