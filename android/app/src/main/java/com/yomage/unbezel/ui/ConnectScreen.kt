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
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.Devices
import androidx.compose.material.icons.rounded.MoreVert
import androidx.compose.material.icons.rounded.Radar
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.NearbyPeerUi
import com.yomage.unbezel.PersonalMemberUi
import com.yomage.unbezel.UpdatePlanUi

@Composable
fun ConnectScreen(
    snapshot: MobileUiSnapshot,
    controlRoleEnabled: Boolean,
    accessibilityConnected: Boolean,
    onRescanNearby: () -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    var pairingPeer by remember { mutableStateOf<NearbyPeerUi?>(null) }
    var removeMember by remember { mutableStateOf<PersonalMemberUi?>(null) }
    var showLeaveDialog by remember { mutableStateOf(false) }
    var showUpdatePlan by remember { mutableStateOf<UpdatePlanUi?>(null) }

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        if (controlRoleEnabled && !accessibilityConnected) {
            item(key = "accessibility_banner") {
                UnbezelCard(
                    containerColor = UnbezelColors.warnSoft,
                    borderColor = UnbezelColors.warnText.copy(alpha = 0.25f),
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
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
                                text = "跨屏操控需开启无障碍服务",
                                style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                                color = UnbezelColors.warnText,
                            )
                            Text(
                                text = "开启后即可用电脑鼠标和键盘控制本机。",
                                style = MaterialTheme.typography.bodySmall,
                                color = UnbezelColors.warnText.copy(alpha = 0.85f),
                            )
                        }
                        TextButton(
                            onClick = {
                                context.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS))
                            },
                        ) {
                            Text("去开启", fontWeight = FontWeight.SemiBold)
                        }
                    }
                }
            }
        }

        item(key = "personal_devices") {
            PersonalDevicesCardView(
                snapshot = snapshot,
                onCopyCode = { code ->
                    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                    cm.setPrimaryClip(ClipData.newPlainText("Unbezel 配对码", code))
                    onShowMessage("已复制本机配对码")
                },
                onOpenUpdates = { showUpdatePlan = it },
                onRequestRemove = { removeMember = it },
                onRequestLeave = { showLeaveDialog = true },
            )
        }

        item(key = "nearby_peers") {
            NearbyPeersCardView(
                peers = snapshot.nearbyPeers,
                onRescan = onRescanNearby,
                onSelectPair = { pairingPeer = it },
            )
        }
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

    if (showLeaveDialog) {
        AlertDialog(
            onDismissRequest = { showLeaveDialog = false },
            title = { Text("本机退出个人空间？") },
            text = { Text(snapshot.personal.leaveSpaceWarning) },
            confirmButton = {
                Button(
                    colors = ButtonDefaults.buttonColors(containerColor = UnbezelColors.err),
                    onClick = {
                        showLeaveDialog = false
                        MobileActions.leaveSpace()
                    },
                ) { Text("退出") }
            },
            dismissButton = {
                TextButton(onClick = { showLeaveDialog = false }) { Text("取消") }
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
private fun PersonalDevicesCardView(
    snapshot: MobileUiSnapshot,
    onCopyCode: (String) -> Unit,
    onOpenUpdates: (UpdatePlanUi) -> Unit,
    onRequestRemove: (PersonalMemberUi) -> Unit,
    onRequestLeave: () -> Unit,
) {
    val personal = snapshot.personal
    val codeText = snapshot.fingerprint.ifBlank { "生成中…" }
    var expandedMenuFingerprint by remember { mutableStateOf<String?>(null) }

    LaunchedEffect(personal.members) {
        val current = expandedMenuFingerprint
        if (current != null && personal.members.none { it.fingerprint == current }) {
            expandedMenuFingerprint = null
        }
    }

    UnbezelCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(
                imageVector = Icons.Rounded.Devices,
                contentDescription = null,
                tint = UnbezelColors.cobalt,
                modifier = Modifier.size(20.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(
                text = "我的设备",
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                modifier = Modifier.weight(1f),
            )
            if (personal.joined) {
                Text(
                    text = personal.deviceCountText,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                )
            }
        }

        if (personal.joined && personal.updates != null) {
            val plan = personal.updates
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = 48.dp)
                    .clip(RoundedCornerShape(12.dp))
                    .background(UnbezelColors.cobaltSoft)
                    .clickable { onOpenUpdates(plan) }
                    .padding(horizontal = 12.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = plan.summary,
                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                    color = UnbezelColors.cobalt,
                    modifier = Modifier.weight(1f),
                )
                Icon(
                    imageVector = Icons.Rounded.ChevronRight,
                    contentDescription = null,
                    tint = UnbezelColors.cobalt,
                )
            }
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(10.dp))
                .background(UnbezelColors.cardAlt)
                .clickable(enabled = snapshot.fingerprint.isNotBlank()) { onCopyCode(snapshot.fingerprint) }
                .padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                text = "本机配对码",
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.muted,
            )
            Spacer(modifier = Modifier.width(10.dp))
            Text(
                text = codeText,
                style = MaterialTheme.typography.bodyMedium.copy(
                    fontFamily = FontFamily.Monospace,
                    fontWeight = FontWeight.SemiBold,
                ),
                color = UnbezelColors.ink,
                modifier = Modifier.weight(1f),
            )
            if (snapshot.fingerprint.isNotBlank()) {
                Icon(
                    imageVector = Icons.Rounded.ContentCopy,
                    contentDescription = "复制配对码",
                    tint = UnbezelColors.muted,
                    modifier = Modifier.size(16.dp),
                )
            }
        }

        when {
            personal.blocked -> {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = "名册未能保存，已暂停连接。",
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.warnText,
                    )
                    OutlinedButton(onClick = { MobileActions.retrySpace() }) {
                        Text("重新保存")
                    }
                }
            }
            personal.pending != null -> {
                val inv = personal.pending
                HorizontalDivider(color = UnbezelColors.border)
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = "「${inv.name}」请求加入我的设备",
                        style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                    Text(
                        text = "对方配对码  ${inv.code}",
                        style = MaterialTheme.typography.bodyMedium.copy(
                            fontFamily = FontFamily.Monospace,
                            fontWeight = FontWeight.Medium,
                        ),
                        color = UnbezelColors.cobalt,
                    )
                    Text(
                        text = "请核对两端配对码。加入后将同步剪贴板，可互传文件并使用设备支持的画面和键鼠功能。请仅添加自己的设备。",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        OutlinedButton(
                            onClick = { MobileActions.respondPair(inv.token, accept = false) },
                            modifier = Modifier.weight(1f),
                        ) { Text("拒绝") }
                        Button(
                            onClick = { MobileActions.respondPair(inv.token, accept = true) },
                            modifier = Modifier.weight(1f),
                        ) { Text("加入我的设备") }
                    }
                }
            }
            personal.pairing -> {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    CircularProgressIndicator(modifier = Modifier.size(18.dp), strokeWidth = 2.dp)
                    Text(
                        text = "等待另一台设备确认…",
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.ink,
                    )
                }
            }
            !personal.joined -> {
                Text(
                    text = "在同一局域网打开 Unbezel，从附近设备中选择自己的设备。",
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                )
            }
        }

        personal.members.forEach { member ->
            key(member.fingerprint) {
                HorizontalDivider(color = UnbezelColors.border)
                PersonalMemberRow(
                    member = member,
                    menuExpanded = expandedMenuFingerprint == member.fingerprint,
                    onMenuExpandedChange = { open ->
                        expandedMenuFingerprint = if (open) member.fingerprint else null
                    },
                    onTogglePause = {
                        MobileActions.pauseMember(member.fingerprint, paused = !member.paused)
                    },
                    onRemove = { onRequestRemove(member) },
                )
            }
        }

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

        if (personal.joined) {
            TextButton(
                onClick = onRequestLeave,
                colors = ButtonDefaults.textButtonColors(contentColor = UnbezelColors.err),
                contentPadding = PaddingValues(horizontal = 4.dp, vertical = 4.dp),
            ) {
                Text("本机退出个人空间")
            }
        }
    }
}

@Composable
private fun PersonalMemberRow(
    member: PersonalMemberUi,
    menuExpanded: Boolean,
    onMenuExpandedChange: (Boolean) -> Unit,
    onTogglePause: () -> Unit,
    onRemove: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        SoftIconBadge(
            icon = platformIconForKind(member.platformKind),
            tint = if (member.online) UnbezelColors.cobalt else UnbezelColors.muted,
            background = if (member.online) UnbezelColors.cobaltSoft else UnbezelColors.cardAlt,
        )
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = member.displayName,
                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                text = "${member.statusText} · ${member.code}",
                style = MaterialTheme.typography.bodySmall,
                color = if (member.online) UnbezelColors.okText else UnbezelColors.muted,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        Box {
            IconButton(onClick = { onMenuExpandedChange(true) }) {
                Icon(
                    imageVector = Icons.Rounded.MoreVert,
                    contentDescription = "管理${member.displayName}",
                    tint = UnbezelColors.muted,
                )
            }
            DropdownMenu(expanded = menuExpanded, onDismissRequest = { onMenuExpandedChange(false) }) {
                DropdownMenuItem(
                    text = { Text(if (member.paused) "恢复连接" else "暂停连接") },
                    onClick = {
                        onMenuExpandedChange(false)
                        onTogglePause()
                    },
                )
                DropdownMenuItem(
                    text = { Text("移除设备", color = UnbezelColors.err) },
                    onClick = {
                        onMenuExpandedChange(false)
                        onRemove()
                    },
                )
            }
        }
    }
}

@Composable
private fun NearbyPeersCardView(
    peers: List<NearbyPeerUi>,
    onRescan: () -> Unit,
    onSelectPair: (NearbyPeerUi) -> Unit,
) {
    UnbezelCard {
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(
                imageVector = Icons.Rounded.Radar,
                contentDescription = null,
                tint = UnbezelColors.cobalt,
                modifier = Modifier.size(20.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(
                text = "附近设备",
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
                modifier = Modifier.weight(1f),
            )
            TextButton(onClick = onRescan) {
                Text("重新扫描", fontWeight = FontWeight.Medium)
            }
        }

        if (peers.isEmpty()) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                CircularProgressIndicator(modifier = Modifier.size(20.dp), strokeWidth = 2.dp)
                Column {
                    Text(
                        text = "正在查找附近设备…",
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.ink,
                    )
                    Text(
                        text = "请在另一台设备上打开 Unbezel，并连接同一网络",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                }
            }
        } else {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                peers.forEach { peer ->
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(12.dp))
                            .background(UnbezelColors.cardAlt)
                            .padding(10.dp),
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
                        Button(
                            onClick = { onSelectPair(peer) },
                            enabled = peer.canPair,
                            shape = RoundedCornerShape(10.dp),
                            contentPadding = PaddingValues(horizontal = 12.dp, vertical = 8.dp),
                            modifier = Modifier.heightIn(min = 44.dp),
                        ) {
                            Text("加入我的设备", style = MaterialTheme.typography.labelLarge)
                        }
                    }
                }
            }
        }
    }
}
