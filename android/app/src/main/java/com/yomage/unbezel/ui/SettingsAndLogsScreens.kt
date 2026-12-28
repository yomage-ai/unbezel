package com.yomage.unbezel.ui

import android.Manifest
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import android.content.pm.PackageManager
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.BatteryChargingFull
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.ExpandLess
import androidx.compose.material.icons.rounded.ExpandMore
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Security
import androidx.compose.material.icons.rounded.Sms
import androidx.compose.material.icons.rounded.SystemUpdate
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import com.yomage.unbezel.AppUpdateState
import com.yomage.unbezel.AppUpdater
import com.yomage.unbezel.EnhancedShellManager
import com.yomage.unbezel.EnhancedShellStage
import com.yomage.unbezel.EnhancedShellStatus
import com.yomage.unbezel.LocalDeviceInfo
import com.yomage.unbezel.LogEntryItem
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.OtpSyncManager
import java.util.Locale

@Composable
fun SettingsScreen(
    snapshot: MobileUiSnapshot,
    deviceInfo: LocalDeviceInfo,
    accessibilityConnected: Boolean,
    notificationListenerConnected: Boolean,
    enhancedStatus: EnhancedShellStatus,
    updateState: AppUpdateState,
    controlRole: Boolean,
    allowAgent: Boolean,
    allowFileAccess: Boolean,
    enhancedMode: Boolean,
    allowCommandExec: Boolean,
    onControlRoleChange: (Boolean) -> Unit,
    onAllowAgentChange: (Boolean) -> Unit,
    onAllowFileAccessChange: (Boolean) -> Unit,
    onEnhancedModeChange: (Boolean) -> Unit,
    onAllowCommandExecChange: (Boolean) -> Unit,
    onEnhancedPrimaryAction: () -> Unit,
    onManualPairSubmit: (port: Int, code: String) -> Unit,
    onEnhancedRootStart: () -> Unit,
    onEnhancedStopDaemon: () -> Unit,
    onOtpAutoSyncChange: (Boolean) -> Unit,
    onRefreshOtpService: () -> Unit,
    onUpdateActionClick: () -> Unit,
    onOpenLogs: () -> Unit,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    var permTick by remember { mutableIntStateOf(0) }
    var otpEnabled by remember { mutableStateOf(OtpSyncManager.isEnabled(context)) }
    var deviceInfoExpanded by remember { mutableStateOf(false) }
    var showManualPairDialog by remember { mutableStateOf(false) }
    var manualPortInput by remember { mutableStateOf("") }
    var manualCodeInput by remember { mutableStateOf("") }

    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                permTick++
                otpEnabled = OtpSyncManager.isEnabled(context)
                if (enhancedMode) {
                    EnhancedShellManager.refreshStatusAsync(context)
                }
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    val notifPermLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { granted ->
        if (!granted) {
            onShowMessage("未授予通知权限：请开启通知权限（否则配对弹窗内无法从通知栏直接输入配对码），或使用分屏/小窗手动输入")
        }
        onEnhancedPrimaryAction()
    }

    val smsPermLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { results ->
        permTick++
        onRefreshOtpService()
        val anyGranted = results[Manifest.permission.RECEIVE_SMS] == true ||
            results[Manifest.permission.READ_SMS] == true ||
            OtpSyncManager.isSmsPermissionGranted(context)
        if (anyGranted) {
            if (OtpSyncManager.isXiaomiRom()) {
                onShowMessage("已授予基础短信权限，小米/澎湃 OS 请再点右侧「权限设置」允许「通知类短信」")
            } else {
                onShowMessage("已获得短信读取权限，收到验证码将自动同步")
            }
        } else {
            onShowMessage("未授予短信权限，你也可以开启下方的通知监听作为兜底")
        }
    }

    // Read permission state keyed on permTick so returning from Android Settings refreshes immediately.
    val smsOk = remember(permTick) { OtpSyncManager.isSmsPermissionGranted(context) }
    val readSmsOk = remember(permTick) { OtpSyncManager.isReadSmsPermissionGranted(context) }
    val notifOk = remember(permTick) { OtpSyncManager.isNotificationListenerEnabled(context) }
    val isXiaomi = remember { OtpSyncManager.isXiaomiRom() }
    val appVersion = remember { AppUpdater.currentAppVersion(context) }
    val canChangeRole = !snapshot.personal.pairing && snapshot.personal.pending == null

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        item(key = "remote_access") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Rounded.Security, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("跨屏控制与远程访问", style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink)
                }

                SettingsSwitchRow(
                    title = "允许电脑跨屏鼠标与键盘控制",
                    subtitle = "更改后本机将重新连接以更新可用能力。",
                    checked = controlRole,
                    enabled = canChangeRole,
                    onCheckedChange = onControlRoleChange,
                )

                HorizontalDivider(color = UnbezelColors.border)

                SettingsSwitchRow(
                    title = "允许远端截屏与 AI 操控",
                    subtitle = "默认模式支持截屏、点击、手势、应用拉起与界面控件树。传文件和同步剪贴板无需开启。",
                    checked = allowAgent,
                    enabled = true,
                    onCheckedChange = onAllowAgentChange,
                )

                HorizontalDivider(color = UnbezelColors.border)

                SettingsSwitchRow(
                    title = "允许远端文件读写",
                    subtitle = "允许 CLI / AI 向收件箱与下载目录推送或拉取文件（默认关闭）。",
                    checked = allowFileAccess,
                    enabled = true,
                    onCheckedChange = onAllowFileAccessChange,
                )

                HorizontalDivider(color = UnbezelColors.border)

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("无障碍服务（默认模式）", style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium), color = UnbezelColors.ink)
                        Text(
                            text = if (accessibilityConnected) "已开启 · 支持跨屏键鼠、手势、控件树与截屏" else "未开启 · 开启后无需调试即可接收跨屏操控",
                            style = MaterialTheme.typography.bodySmall,
                            color = if (accessibilityConnected) UnbezelColors.okText else UnbezelColors.warnText,
                        )
                    }
                    OutlinedButton(
                        onClick = { context.startActivity(Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)) },
                        shape = RoundedCornerShape(10.dp),
                    ) { Text(if (accessibilityConnected) "系统设置" else "去开启") }
                }

                HorizontalDivider(color = UnbezelColors.border)

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Icon(Icons.Rounded.BatteryChargingFull, contentDescription = null, tint = UnbezelColors.muted, modifier = Modifier.size(20.dp))
                    Column(modifier = Modifier.weight(1f)) {
                        Text("后台运行与电池优化", style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium), color = UnbezelColors.ink)
                        Text("保持局域网连接稳定，减少后台断联。", style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
                    }
                    OutlinedButton(
                        onClick = {
                            runCatching { context.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS)) }
                                .onFailure { openAppDetails(context) }
                        },
                        shape = RoundedCornerShape(10.dp),
                    ) { Text("去设置") }
                }
            }
        }

        item(key = "enhanced_mode") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Rounded.Terminal, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("增强模式（内置 · 无需外部工具）", style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink)
                }

                SettingsSwitchRow(
                    title = "启用增强模式",
                    subtitle = "无需安装任何外部工具。通过本机无线调试配对一次，即可在后台运行内置增强守护进程（解锁高速截屏、底层按键、息屏唤醒与远程 Shell）。",
                    checked = enhancedMode,
                    enabled = true,
                    onCheckedChange = onEnhancedModeChange,
                )

                HorizontalDivider(color = UnbezelColors.border)

                val statusColor = when {
                    !enhancedMode -> UnbezelColors.muted
                    enhancedStatus.isReady -> UnbezelColors.okText
                    else -> UnbezelColors.warnText
                }
                val primaryLabel = when (enhancedStatus.stage) {
                    EnhancedShellStage.NEEDS_PAIRING -> "去配对"
                    EnhancedShellStage.WAITING_WIRELESS_DEBUG -> "一键启动"
                    EnhancedShellStage.READY -> "刷新状态"
                    EnhancedShellStage.STARTING -> "启动中…"
                    else -> "检查状态"
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("内置增强守护进程", style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium), color = UnbezelColors.ink)
                        Text(
                            text = enhancedStatus.summaryText,
                            style = MaterialTheme.typography.bodySmall,
                            color = statusColor,
                        )
                    }
                    if (enhancedMode) {
                        OutlinedButton(
                            onClick = {
                                if (enhancedStatus.stage == EnhancedShellStage.NEEDS_PAIRING &&
                                    Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                                    ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
                                ) {
                                    notifPermLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                                } else {
                                    if (enhancedStatus.stage == EnhancedShellStage.NEEDS_PAIRING &&
                                        !NotificationManagerCompat.from(context).areNotificationsEnabled()
                                    ) {
                                        onShowMessage("检测到系统通知已关闭，建议开启通知权限以便直接在通知栏输入配对码")
                                    }
                                    onEnhancedPrimaryAction()
                                }
                            },
                            enabled = enhancedStatus.stage != EnhancedShellStage.STARTING,
                            shape = RoundedCornerShape(10.dp),
                        ) { Text(primaryLabel) }
                    }
                }

                if (enhancedMode) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (!enhancedStatus.isReady) {
                            OutlinedButton(
                                onClick = {
                                    manualPortInput = enhancedStatus.pairingPort?.toString().orEmpty()
                                    manualCodeInput = ""
                                    showManualPairDialog = true
                                },
                                shape = RoundedCornerShape(10.dp),
                            ) { Text("手动输入配对码") }
                            OutlinedButton(
                                onClick = onEnhancedRootStart,
                                shape = RoundedCornerShape(10.dp),
                            ) { Text("Root 启动") }
                        } else {
                            OutlinedButton(
                                onClick = onEnhancedStopDaemon,
                                shape = RoundedCornerShape(10.dp),
                            ) { Text("停止守护进程") }
                        }
                    }
                }

                HorizontalDivider(color = UnbezelColors.border)

                SettingsSwitchRow(
                    title = "允许远程命令执行（Shell）",
                    subtitle = if (enhancedMode && enhancedStatus.isReady) {
                        "以 ${enhancedStatus.accountLabel} 执行 CLI / MCP 远程命令（am、pm、logcat、dumpsys 等）。"
                    } else {
                        "需先启动内置增强守护进程（默认关闭）。"
                    },
                    checked = allowCommandExec,
                    enabled = enhancedMode && enhancedStatus.isReady,
                    onCheckedChange = onAllowCommandExecChange,
                )
            }
        }

        item(key = "sms_otp") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Rounded.Sms, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("短信验证码自动同步", style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink)
                }

                SettingsSwitchRow(
                    title = "收到短信验证码自动同步",
                    subtitle = "提取验证码并加密同步给在线个人设备，不写入剪贴板历史。",
                    checked = otpEnabled,
                    enabled = true,
                    onCheckedChange = { checked ->
                        otpEnabled = checked
                        onOtpAutoSyncChange(checked)
                        if (checked && !smsOk && !notifOk) {
                            smsPermLauncher.launch(arrayOf(Manifest.permission.RECEIVE_SMS, Manifest.permission.READ_SMS))
                        }
                    },
                )

                HorizontalDivider(color = UnbezelColors.border)

                val smsStatusText = when {
                    smsOk && readSmsOk && isXiaomi -> "已授权 · 小米/澎湃 OS 需在权限管理中同时允许「通知类短信」"
                    smsOk && readSmsOk -> "已授权 · 收到短信验证码时自动提取并同步"
                    smsOk -> "部分授权 · 建议再点右侧授予完整短信权限"
                    otpEnabled && !notifOk -> "未授权 · 请授权短信权限或开启下方通知监听"
                    else -> "未授权 · 开启后支持后台接收短信广播"
                }
                val smsStatusColor = when {
                    smsOk && readSmsOk -> UnbezelColors.okText
                    otpEnabled && !notifOk -> UnbezelColors.warnText
                    else -> UnbezelColors.muted
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("短信读取权限", style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium), color = UnbezelColors.ink)
                        Text(smsStatusText, style = MaterialTheme.typography.bodySmall, color = smsStatusColor)
                    }
                    OutlinedButton(
                        onClick = {
                            if (smsOk && readSmsOk) openSmsPermissionSettings(context)
                            else smsPermLauncher.launch(arrayOf(Manifest.permission.RECEIVE_SMS, Manifest.permission.READ_SMS))
                        },
                        shape = RoundedCornerShape(10.dp),
                    ) { Text(if (smsOk && readSmsOk) "权限设置" else "去授权") }
                }

                HorizontalDivider(color = UnbezelColors.border)

                val notifText = when {
                    notifOk && notificationListenerConnected -> "已开启且系统已连接 · 兼容国产系统拦截通知类短信的场景"
                    notifOk -> "已开启（等待系统连接，如未生效请关闭后重新开启）"
                    else -> "未开启 · 国产系统拦截验证码短信时可开启"
                }
                val notifColor = when {
                    notifOk && notificationListenerConnected -> UnbezelColors.okText
                    notifOk -> UnbezelColors.warnText
                    else -> UnbezelColors.muted
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text("通知监听兜底", style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium), color = UnbezelColors.ink)
                        Text(notifText, style = MaterialTheme.typography.bodySmall, color = notifColor)
                    }
                    OutlinedButton(
                        onClick = {
                            runCatching { context.startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)) }
                                .onFailure { openAppDetails(context) }
                        },
                        shape = RoundedCornerShape(10.dp),
                    ) { Text(if (notifOk) "系统设置" else "去开启") }
                }
            }
        }

        item(key = "app_update") {
            val (statusText, statusColor, btnLabel, btnEnabled, isPrimary) = when (updateState) {
                is AppUpdateState.Idle -> UpdateRowState("检查并下载应用内更新", UnbezelColors.muted, "检查更新", true, false)
                is AppUpdateState.Checking -> UpdateRowState("正在检查新版本...", UnbezelColors.muted, "检查中...", false, false)
                is AppUpdateState.UpToDate -> UpdateRowState("当前已是最新版本", UnbezelColors.okText, "检查更新", true, false)
                is AppUpdateState.Available -> UpdateRowState("发现新版本 v${updateState.release.version}", UnbezelColors.cobalt, "更新 v${updateState.release.version}", true, true)
                is AppUpdateState.Downloading -> {
                    val pct = if (updateState.totalBytes > 0L) ((updateState.downloadedBytes * 100L) / updateState.totalBytes).coerceIn(0L, 100L).toInt() else -1
                    val line = if (pct >= 0) "正在下载 v${updateState.release.version}（$pct%）" else "正在下载 v${updateState.release.version}（${formatByteSize(updateState.downloadedBytes)}）"
                    UpdateRowState(line, UnbezelColors.cobalt, if (pct >= 0) "下载 $pct%" else "下载中", true, true)
                }
                is AppUpdateState.ReadyToInstall -> UpdateRowState("v${updateState.release.version} 已就绪（校验通过）", UnbezelColors.okText, "立即安装", true, true)
                is AppUpdateState.Failed -> UpdateRowState("检查失败：${updateState.message}", UnbezelColors.warnText, if (updateState.release != null) "重试更新" else "重试", true, false)
            }
            UnbezelCard {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(10.dp),
                ) {
                    Icon(Icons.Rounded.SystemUpdate, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Column(modifier = Modifier.weight(1f)) {
                        Text("Unbezel v$appVersion", style = MaterialTheme.typography.titleSmall.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink)
                        Text(statusText, style = MaterialTheme.typography.bodySmall, color = statusColor)
                    }
                    if (isPrimary) {
                        Button(onClick = onUpdateActionClick, enabled = btnEnabled, shape = RoundedCornerShape(10.dp)) { Text(btnLabel) }
                    } else {
                        OutlinedButton(onClick = onUpdateActionClick, enabled = btnEnabled, shape = RoundedCornerShape(10.dp)) { Text(btnLabel) }
                    }
                }
            }
        }

        item(key = "device_info") {
            UnbezelCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable { deviceInfoExpanded = !deviceInfoExpanded },
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Icon(Icons.Rounded.Info, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("本机信息", style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink, modifier = Modifier.weight(1f))
                    Icon(
                        imageVector = if (deviceInfoExpanded) Icons.Rounded.ExpandLess else Icons.Rounded.ExpandMore,
                        contentDescription = null,
                        tint = UnbezelColors.muted,
                    )
                }
                if (deviceInfoExpanded) {
                    val rows = listOf(
                        Triple("设备名称", deviceInfo.deviceName.ifBlank { Build.MODEL.orEmpty() }, false),
                        Triple("设备 ID", deviceInfo.deviceId.ifBlank { "初始化中…" }, false),
                        Triple("本机配对码", deviceInfo.fingerprint.ifBlank { "生成中…" }, true),
                        Triple("局域网 IP", deviceInfo.lanIp.ifBlank { "未检测到局域网 IP" }, true),
                        Triple("屏幕规格", deviceInfo.displaySummary.ifBlank { "未知" }, false),
                    )
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        rows.forEachIndexed { idx, (label, value, mono) ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .clickable(enabled = label == "本机配对码" && deviceInfo.fingerprint.isNotBlank()) {
                                        val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                                        cm.setPrimaryClip(ClipData.newPlainText("Unbezel 配对码", value))
                                        onShowMessage("已复制本机配对码")
                                    }
                                    .padding(vertical = 2.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                Text(label, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted, modifier = Modifier.weight(1f))
                                Text(
                                    text = value,
                                    style = MaterialTheme.typography.bodySmall.copy(
                                        fontFamily = if (mono) FontFamily.Monospace else FontFamily.Default,
                                    ),
                                    color = UnbezelColors.ink,
                                )
                            }
                            if (idx < rows.lastIndex) HorizontalDivider(color = UnbezelColors.border)
                        }
                    }
                }
            }
        }

        item(key = "logs_entry") {
            UnbezelCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable(onClick = onOpenLogs),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Icon(Icons.Rounded.Terminal, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Spacer(modifier = Modifier.width(8.dp))
                    Text("运行日志", style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink, modifier = Modifier.weight(1f))
                    Icon(Icons.Rounded.ChevronRight, contentDescription = null, tint = UnbezelColors.muted)
                }
            }
        }
    }

    if (showManualPairDialog) {
        val parsedPort = manualPortInput.trim().toIntOrNull()
        val parsedCode = manualCodeInput.trim()
        val canSubmit = parsedPort != null && parsedPort in 1..65535 && parsedCode.length >= 6
        AlertDialog(
            onDismissRequest = { showManualPairDialog = false },
            title = {
                Text(
                    "无线调试配对",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
            },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    Text(
                        "注意：Android 离开系统「使用配对码配对设备」弹窗会立刻关闭该端口（报 Connection refused）。请优先点「去配对」后直接在通知栏输入；如需手动填写，请用分屏或悬浮小窗保持系统配对码弹窗打开。",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.warnText,
                    )
                    OutlinedTextField(
                        value = manualPortInput,
                        onValueChange = { input ->
                            val afterColon = input.substringAfterLast(':', missingDelimiterValue = input)
                            manualPortInput = afterColon.filter { it.isDigit() }.take(5)
                        },
                        label = { Text("配对端口（支持直接粘贴 IP:端口）") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                    OutlinedTextField(
                        value = manualCodeInput,
                        onValueChange = { input ->
                            manualCodeInput = input.filter { it.isDigit() }.take(6)
                        },
                        label = { Text("6 位配对码") },
                        singleLine = true,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        val port = parsedPort ?: return@Button
                        showManualPairDialog = false
                        onManualPairSubmit(port, parsedCode)
                    },
                    enabled = canSubmit,
                    shape = RoundedCornerShape(10.dp),
                ) {
                    Text("配对并启动")
                }
            },
            dismissButton = {
                TextButton(onClick = { showManualPairDialog = false }) {
                    Text("取消")
                }
            },
        )
    }
}

private data class UpdateRowState(
    val statusText: String,
    val statusColor: androidx.compose.ui.graphics.Color,
    val buttonLabel: String,
    val enabled: Boolean,
    val primary: Boolean,
)

@Composable
private fun SettingsSwitchRow(
    title: String,
    subtitle: String,
    checked: Boolean,
    enabled: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium), color = UnbezelColors.ink)
            Text(subtitle, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
        }
        Switch(checked = checked, onCheckedChange = onCheckedChange, enabled = enabled)
    }
}

@Composable
fun LogsScreen(logs: List<LogEntryItem>) {
    if (logs.isEmpty()) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .background(UnbezelColors.canvasBg)
                .padding(24.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center,
        ) {
            Text("暂无运行日志", style = MaterialTheme.typography.bodyMedium, color = UnbezelColors.muted)
        }
        return
    }

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(16.dp),
    ) {
        item {
            UnbezelCard {
                logs.forEachIndexed { idx, entry ->
                    Column(verticalArrangement = Arrangement.spacedBy(3.dp)) {
                        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                            Text(
                                text = entry.timestamp,
                                style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
                                color = UnbezelColors.muted,
                            )
                            val levelColor = when (entry.level.lowercase(Locale.US)) {
                                "ok" -> UnbezelColors.okText
                                "warn" -> UnbezelColors.warnText
                                "error" -> UnbezelColors.err
                                else -> UnbezelColors.cobalt
                            }
                            Text(
                                text = entry.level.uppercase(Locale.US),
                                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Bold),
                                color = levelColor,
                            )
                        }
                        SelectionContainer {
                            Text(
                                text = entry.message,
                                style = MaterialTheme.typography.bodySmall,
                                color = UnbezelColors.ink,
                            )
                        }
                    }
                    if (idx < logs.lastIndex) HorizontalDivider(color = UnbezelColors.border)
                }
            }
        }
    }
}

private fun openSmsPermissionSettings(context: Context) {
    if (OtpSyncManager.isXiaomiRom()) {
        val miui = Intent("miui.intent.action.APP_PERM_EDITOR").apply {
            putExtra("extra_pkgname", context.packageName)
        }
        if (runCatching { context.startActivity(miui) }.isSuccess) return
    }
    openAppDetails(context)
}

private fun openAppDetails(context: Context) {
    val intent = Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS).apply {
        data = Uri.fromParts("package", context.packageName, null)
    }
    context.startActivity(intent)
}
