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
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.BatteryChargingFull
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Cloud
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ExpandLess
import androidx.compose.material.icons.rounded.ExpandMore
import androidx.compose.material.icons.rounded.Headphones
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material.icons.rounded.NotificationsActive
import androidx.compose.material.icons.rounded.Search
import androidx.compose.material.icons.rounded.Security
import androidx.compose.material.icons.rounded.Sms
import androidx.compose.material.icons.rounded.SystemUpdate
import androidx.compose.material.icons.rounded.Terminal
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import com.yomage.unbezel.AppNotificationSyncManager
import com.yomage.unbezel.AppUpdateState
import com.yomage.unbezel.AppUpdater
import com.yomage.unbezel.EnhancedShellManager
import com.yomage.unbezel.EnhancedShellStage
import com.yomage.unbezel.EnhancedShellStatus
import com.yomage.unbezel.InstalledAppEntry
import com.yomage.unbezel.LocalDeviceInfo
import com.yomage.unbezel.LogEntryItem
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.OtpSyncManager
import com.yomage.unbezel.RelayUiSnapshot
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.util.Locale
import kotlin.math.roundToInt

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
    autoUnmuteHeadphones: Boolean,
    onControlRoleChange: (Boolean) -> Unit,
    onAllowAgentChange: (Boolean) -> Unit,
    onAllowFileAccessChange: (Boolean) -> Unit,
    onEnhancedModeChange: (Boolean) -> Unit,
    onAllowCommandExecChange: (Boolean) -> Unit,
    onAutoUnmuteHeadphonesChange: (Boolean) -> Unit,
    onAwayDesktopNotificationsChange: (Boolean) -> Unit,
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
    var showLeaveDialog by remember { mutableStateOf(false) }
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
        item(key = "wan_relay") {
            WanRelaySettingsCard(
                relay = snapshot.relay,
                onShowMessage = onShowMessage,
            )
        }

        item(key = "remote_preferences") {
            UnbezelCard {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(
                        Icons.Rounded.Headphones,
                        contentDescription = null,
                        tint = UnbezelColors.cobalt,
                        modifier = Modifier.size(20.dp),
                    )
                    Spacer(modifier = Modifier.width(8.dp))
                    Text(
                        text = "远控声音与离席提醒",
                        style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                }

                SettingsSwitchRow(
                    title = "连接耳机自动开启远端声音",
                    subtitle = "远控默认静音；开启后检测到有线/蓝牙耳机接入时自动开启远端电脑声音。",
                    checked = autoUnmuteHeadphones,
                    enabled = true,
                    onCheckedChange = onAutoUnmuteHeadphonesChange,
                )

                HorizontalDivider(color = UnbezelColors.border)

                SettingsSwitchRow(
                    title = "离席接收电脑重要提醒",
                    subtitle = "默认关闭。开启后在离席时仅推送电脑应用元数据提醒（绝不传输正文），点击通知直达该电脑远控画面。",
                    checked = snapshot.awayDesktopNotificationsEnabled,
                    enabled = true,
                    onCheckedChange = onAwayDesktopNotificationsChange,
                )
            }
        }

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

        item(key = "app_notify") {
            AppNotificationSettingsCard(
                notifAccessEnabled = notifOk,
                notificationListenerConnected = notificationListenerConnected,
                refreshTick = permTick,
                onShowMessage = onShowMessage,
            )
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
                    val memberPathRows = snapshot.personal.members
                        .filter { it.reachable || it.connectionPathLabel.isNotBlank() }
                        .map { m ->
                            val base = m.connectionPathLabel.ifBlank { m.statusText }
                            val detail = buildString {
                                append(base)
                                m.rttMs?.let { rtt ->
                                    if (!base.contains("ms", ignoreCase = true)) {
                                        append(" · ${rtt.roundToInt()} ms")
                                    }
                                }
                            }
                            Triple(m.displayName, detail, true)
                        }
                    val rows = listOf(
                        Triple("设备名称", deviceInfo.deviceName.ifBlank { Build.MODEL.orEmpty() }, false),
                        Triple("设备 ID", deviceInfo.deviceId.ifBlank { "初始化中…" }, false),
                        Triple("本机配对码", deviceInfo.fingerprint.ifBlank { "生成中…" }, true),
                        Triple("局域网 IP", deviceInfo.lanIp.ifBlank { "未检测到局域网 IP" }, true),
                        Triple("屏幕规格", deviceInfo.displaySummary.ifBlank { "未知" }, false),
                    ) + memberPathRows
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
            val reachableCount = snapshot.personal.members.count { it.reachable }
            UnbezelCard {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable(onClick = onOpenLogs),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Icon(Icons.Rounded.Terminal, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
                    Spacer(modifier = Modifier.width(8.dp))
                    Column(modifier = Modifier.weight(1f)) {
                        Text("网络与日志", style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold), color = UnbezelColors.ink)
                        Text(
                            text = if (reachableCount > 0) "$reachableCount 台设备可达 · 中继状态与运行日志" else "跨网路径诊断与运行日志",
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                        )
                    }
                    Icon(Icons.Rounded.ChevronRight, contentDescription = null, tint = UnbezelColors.muted)
                }
            }
        }

        if (snapshot.personal.joined) {
            item(key = "leave_space") {
                UnbezelCard {
                    Text(
                        text = "个人空间",
                        style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                        color = UnbezelColors.ink,
                    )
                    Text(
                        text = "退出后本机将停止与其他个人设备同步，已接收的本地文件会保留。",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                    OutlinedButton(
                        onClick = { showLeaveDialog = true },
                        shape = RoundedCornerShape(10.dp),
                        colors = ButtonDefaults.outlinedButtonColors(contentColor = UnbezelColors.err),
                        modifier = Modifier.fillMaxWidth().heightIn(min = 48.dp),
                    ) {
                        Text("本机退出个人空间", fontWeight = FontWeight.SemiBold)
                    }
                }
            }
        }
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

@Composable
private fun AppNotificationSettingsCard(
    notifAccessEnabled: Boolean,
    notificationListenerConnected: Boolean,
    refreshTick: Int,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    var appNotifyEnabled by remember(refreshTick) {
        mutableStateOf(AppNotificationSyncManager.isEnabled(context))
    }
    var allowedPackages by remember(refreshTick) {
        mutableStateOf(AppNotificationSyncManager.getAllowedPackages(context))
    }
    var installedApps by remember { mutableStateOf<List<InstalledAppEntry>?>(null) }
    var showAllowlistDialog by remember { mutableStateOf(false) }

    LaunchedEffect(showAllowlistDialog) {
        if (showAllowlistDialog) {
            installedApps = withContext(Dispatchers.IO) {
                AppNotificationSyncManager.queryInstalledUserApps(context)
            }
        }
    }
    LaunchedEffect(allowedPackages.isNotEmpty()) {
        if (installedApps == null && allowedPackages.isNotEmpty()) {
            installedApps = withContext(Dispatchers.IO) {
                AppNotificationSyncManager.queryInstalledUserApps(context)
            }
        }
    }

    val openNotificationListenerSettings: () -> Unit = {
        runCatching { context.startActivity(Intent(Settings.ACTION_NOTIFICATION_LISTENER_SETTINGS)) }
            .onFailure { openAppDetails(context) }
    }

    val selectedPreviewNames = remember(installedApps, allowedPackages) {
        val apps = installedApps ?: return@remember emptyList()
        val labelByPkg = apps.associate { it.packageName to it.label }
        allowedPackages.mapNotNull { labelByPkg[it] }.sorted().take(3)
    }

    UnbezelCard {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(
                Icons.Rounded.NotificationsActive,
                contentDescription = null,
                tint = UnbezelColors.cobalt,
                modifier = Modifier.size(20.dp),
            )
            Spacer(modifier = Modifier.width(8.dp))
            Text(
                text = "跨设备通知提醒",
                style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                color = UnbezelColors.ink,
            )
        }

        SettingsSwitchRow(
            title = "开启跨设备通知提醒",
            subtitle = "仅同步应用名称与未读提醒，不读取或发送消息正文，仅发往我的设备",
            checked = appNotifyEnabled,
            enabled = true,
            onCheckedChange = { checked ->
                appNotifyEnabled = checked
                AppNotificationSyncManager.setEnabled(context, checked)
                when {
                    checked && !notifAccessEnabled ->
                        onShowMessage("已开启跨设备通知提醒，请前往开启系统通知访问")
                    checked && allowedPackages.isEmpty() ->
                        onShowMessage("已开启跨设备通知提醒，请选择允许同步提醒的应用")
                    checked ->
                        onShowMessage("已开启跨设备通知提醒（已选 ${allowedPackages.size} 个应用）")
                    else ->
                        onShowMessage("已关闭跨设备通知提醒")
                }
            },
        )

        HorizontalDivider(color = UnbezelColors.border)

        val (badgeLabel, badgeBg, badgeFg, statusDesc) = when {
            notifAccessEnabled && notificationListenerConnected -> QuadStatus(
                label = "已开启 · 已连接",
                bg = UnbezelColors.okSoft,
                fg = UnbezelColors.okText,
                desc = "系统通知访问已连接，仅提取已选应用的名称与未读计数。",
            )
            notifAccessEnabled -> QuadStatus(
                label = "已开启 · 等待连接",
                bg = UnbezelColors.warnSoft,
                fg = UnbezelColors.warnText,
                desc = "已在系统设置授权，如长时间未生效请关闭后重新开启。",
            )
            else -> QuadStatus(
                label = "未开启",
                bg = if (appNotifyEnabled) UnbezelColors.warnSoft else UnbezelColors.cardAlt,
                fg = if (appNotifyEnabled) UnbezelColors.warnText else UnbezelColors.muted,
                desc = "需开启系统通知访问权限才能感知新提醒，仍不会读取消息正文。",
            )
        }

        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    text = "系统通知访问权限",
                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                    color = UnbezelColors.ink,
                    modifier = Modifier.weight(1f),
                )
                Surface(
                    shape = RoundedCornerShape(12.dp),
                    color = badgeBg,
                ) {
                    Text(
                        text = badgeLabel,
                        style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                        color = badgeFg,
                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
                    )
                }
                if (notifAccessEnabled) {
                    OutlinedButton(
                        onClick = openNotificationListenerSettings,
                        shape = RoundedCornerShape(10.dp),
                    ) { Text("系统设置") }
                }
            }

            Text(
                text = statusDesc,
                style = MaterialTheme.typography.bodySmall,
                color = if (!notifAccessEnabled && appNotifyEnabled) UnbezelColors.warnText else UnbezelColors.muted,
            )

            if (!notifAccessEnabled) {
                if (appNotifyEnabled) {
                    Button(
                        onClick = openNotificationListenerSettings,
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 44.dp),
                    ) {
                        Text("前往开启通知访问", fontWeight = FontWeight.SemiBold)
                    }
                } else {
                    OutlinedButton(
                        onClick = openNotificationListenerSettings,
                        shape = RoundedCornerShape(10.dp),
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 44.dp),
                    ) {
                        Text("前往开启通知访问")
                    }
                }
            }
        }

        HorizontalDivider(color = UnbezelColors.border)

        val allowlistSummary = when {
            allowedPackages.isEmpty() -> "已选 0 个应用 · 仅转发已勾选的应用提醒"
            selectedPreviewNames.isNotEmpty() -> {
                val suffix = if (allowedPackages.size > selectedPreviewNames.size) " 等" else ""
                "已选 ${allowedPackages.size} 个应用 · ${selectedPreviewNames.joinToString("、")}$suffix"
            }
            else -> "已选 ${allowedPackages.size} 个应用"
        }

        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 48.dp)
                .clickable { showAllowlistDialog = true },
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = "允许提醒的应用",
                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                    color = UnbezelColors.ink,
                )
                Text(
                    text = allowlistSummary,
                    style = MaterialTheme.typography.bodySmall,
                    color = if (appNotifyEnabled && allowedPackages.isEmpty()) UnbezelColors.warnText else UnbezelColors.muted,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            OutlinedButton(
                onClick = { showAllowlistDialog = true },
                shape = RoundedCornerShape(10.dp),
            ) {
                Text("选择应用")
            }
        }
    }

    if (showAllowlistDialog) {
        AppAllowlistPickerDialog(
            installedApps = installedApps,
            allowedPackages = allowedPackages,
            onTogglePackage = { pkg, checked ->
                allowedPackages = AppNotificationSyncManager.setPackageAllowed(context, pkg, checked)
            },
            onClearAll = {
                AppNotificationSyncManager.setAllowedPackages(context, emptySet())
                allowedPackages = emptySet()
            },
            onDismiss = { showAllowlistDialog = false },
        )
    }
}

private data class QuadStatus(
    val label: String,
    val bg: Color,
    val fg: Color,
    val desc: String,
)

@Composable
private fun AppAllowlistPickerDialog(
    installedApps: List<InstalledAppEntry>?,
    allowedPackages: Set<String>,
    onTogglePackage: (packageName: String, allowed: Boolean) -> Unit,
    onClearAll: () -> Unit,
    onDismiss: () -> Unit,
) {
    var searchQuery by remember { mutableStateOf("") }
    val filteredApps = remember(installedApps, searchQuery) {
        val list = installedApps ?: return@remember emptyList()
        val q = searchQuery.trim()
        if (q.isEmpty()) {
            list
        } else {
            list.filter { app ->
                app.label.contains(q, ignoreCase = true) ||
                    app.packageName.contains(q, ignoreCase = true)
            }
        }
    }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = UnbezelColors.cardSurface,
        title = {
            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    text = "选择允许提醒的应用",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                Text(
                    text = "仅同步应用名称与未读提醒，不读取消息正文",
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                )
            }
        },
        text = {
            Column(
                modifier = Modifier.fillMaxWidth(),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                OutlinedTextField(
                    value = searchQuery,
                    onValueChange = { searchQuery = it },
                    placeholder = { Text("搜索应用名称或包名") },
                    leadingIcon = {
                        Icon(
                            Icons.Rounded.Search,
                            contentDescription = null,
                            tint = UnbezelColors.muted,
                            modifier = Modifier.size(18.dp),
                        )
                    },
                    trailingIcon = {
                        if (searchQuery.isNotEmpty()) {
                            IconButton(onClick = { searchQuery = "" }) {
                                Icon(
                                    Icons.Rounded.Close,
                                    contentDescription = "清除搜索",
                                    tint = UnbezelColors.muted,
                                    modifier = Modifier.size(18.dp),
                                )
                            }
                        }
                    },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Surface(
                        shape = RoundedCornerShape(12.dp),
                        color = if (allowedPackages.isNotEmpty()) UnbezelColors.cobaltSoft else UnbezelColors.cardAlt,
                    ) {
                        Text(
                            text = "已选 ${allowedPackages.size} 个应用",
                            style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.SemiBold),
                            color = if (allowedPackages.isNotEmpty()) UnbezelColors.cobalt else UnbezelColors.muted,
                            modifier = Modifier.padding(horizontal = 10.dp, vertical = 4.dp),
                        )
                    }
                    if (allowedPackages.isNotEmpty()) {
                        TextButton(onClick = onClearAll) {
                            Text("清空已选")
                        }
                    }
                }

                when {
                    installedApps == null -> {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 160.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            CircularProgressIndicator(modifier = Modifier.size(28.dp), strokeWidth = 2.5.dp)
                        }
                    }
                    filteredApps.isEmpty() -> {
                        Box(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 120.dp),
                            contentAlignment = Alignment.Center,
                        ) {
                            Text(
                                text = if (searchQuery.isBlank()) "未找到可选择的应用" else "未找到匹配的应用",
                                style = MaterialTheme.typography.bodySmall,
                                color = UnbezelColors.muted,
                            )
                        }
                    }
                    else -> {
                        LazyColumn(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = 160.dp, max = 340.dp),
                        ) {
                            items(filteredApps, key = { it.packageName }) { app ->
                                val checked = app.packageName in allowedPackages
                                Row(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .heightIn(min = 48.dp)
                                        .clickable { onTogglePackage(app.packageName, !checked) }
                                        .padding(vertical = 4.dp),
                                    verticalAlignment = Alignment.CenterVertically,
                                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                                ) {
                                    Checkbox(
                                        checked = checked,
                                        onCheckedChange = { onTogglePackage(app.packageName, it) },
                                    )
                                    Column(modifier = Modifier.weight(1f)) {
                                        Row(
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(6.dp),
                                        ) {
                                            Text(
                                                text = app.label,
                                                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                                                color = UnbezelColors.ink,
                                                maxLines = 1,
                                                overflow = TextOverflow.Ellipsis,
                                                modifier = Modifier.weight(1f, fill = false),
                                            )
                                            if (app.isRecommended) {
                                                Surface(
                                                    shape = RoundedCornerShape(8.dp),
                                                    color = UnbezelColors.cobaltSoft,
                                                ) {
                                                    Text(
                                                        text = "常用",
                                                        style = MaterialTheme.typography.labelSmall,
                                                        color = UnbezelColors.cobalt,
                                                        modifier = Modifier.padding(horizontal = 6.dp, vertical = 1.dp),
                                                    )
                                                }
                                            }
                                        }
                                        Text(
                                            text = app.packageName,
                                            style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace),
                                            color = UnbezelColors.muted,
                                            maxLines = 1,
                                            overflow = TextOverflow.Ellipsis,
                                        )
                                    }
                                }
                                HorizontalDivider(color = UnbezelColors.border)
                            }
                        }
                    }
                }
            }
        },
        confirmButton = {
            Button(
                onClick = onDismiss,
                shape = RoundedCornerShape(10.dp),
            ) {
                Text("完成", fontWeight = FontWeight.SemiBold)
            }
        },
    )
}

@Composable
private fun WanRelaySettingsCard(
    relay: RelayUiSnapshot,
    onShowMessage: (String) -> Unit,
) {
    val context = LocalContext.current
    var mode by remember { mutableStateOf(relay.mode.ifBlank { "custom" }) }
    var controlAddr by remember { mutableStateOf(relay.controlAddr) }
    var tlsPin by remember { mutableStateOf(relay.tlsSha256Pin) }
    var nodeName by remember { mutableStateOf(relay.nodeName) }
    var bearerToken by remember { mutableStateOf("") }
    var showPrivacyDialog by remember { mutableStateOf(false) }
    var showImportDialog by remember { mutableStateOf(false) }
    var importUriInput by remember { mutableStateOf("") }

    LaunchedEffect(relay.mode, relay.controlAddr, relay.tlsSha256Pin, relay.nodeName) {
        mode = relay.mode.ifBlank { "custom" }
        controlAddr = relay.controlAddr
        tlsPin = relay.tlsSha256Pin
        nodeName = relay.nodeName
    }

    val savePreferences: (Boolean, Boolean, Boolean, Boolean) -> Unit = {
        enabled,
        onDemand,
        autoLan,
        p2p ->
        MobileActions.saveRelayConfig(
            enabled = enabled,
            mode = relay.mode.ifBlank { "custom" },
            controlAddr = relay.controlAddr.trim(),
            tlsSha256Pin = relay.tlsSha256Pin.trim(),
            nodeName = relay.nodeName.trim(),
            bearerToken = null,
            clearToken = false,
            onDemandOnly = onDemand,
            syncClipboardOverWan = true,
            autoUpgradeLan = autoLan,
            enableP2p = p2p,
        )
    }

    val saveCurrent: (Boolean, Boolean, Boolean, Boolean, Boolean) -> Unit = {
        enabled,
        onDemand,
        syncClip,
        autoLan,
        p2p ->
        MobileActions.saveRelayConfig(
            enabled = enabled,
            mode = mode,
            controlAddr = controlAddr.trim(),
            tlsSha256Pin = tlsPin.trim(),
            nodeName = nodeName.trim(),
            bearerToken = bearerToken.trim().takeIf { it.isNotEmpty() },
            clearToken = false,
            onDemandOnly = onDemand,
            syncClipboardOverWan = syncClip,
            autoUpgradeLan = autoLan,
            enableP2p = p2p,
        )
        if (bearerToken.isNotBlank()) bearerToken = ""
    }

    UnbezelCard {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Rounded.Cloud, contentDescription = null, tint = UnbezelColors.cobalt, modifier = Modifier.size(20.dp))
            Spacer(modifier = Modifier.width(8.dp))
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = "跨网连接",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                Text(
                    text = buildString {
                        append(relay.statusLabel.ifBlank { if (relay.enabled) "已启用" else "未启用" })
                        if (relay.onlinePeerCount > 0) append(" · ${relay.onlinePeerCount} 台跨网可达")
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = when (relay.state) {
                        "ready", "connected", "online" -> UnbezelColors.okText
                        "error", "auth_failed", "udp_blocked" -> UnbezelColors.err
                        "connecting", "standby" -> UnbezelColors.cobalt
                        else -> UnbezelColors.muted
                    },
                )
            }
            Switch(
                checked = relay.enabled,
                onCheckedChange = { checked ->
                    if (checked && !relay.enabled) {
                        showPrivacyDialog = true
                    } else {
                        savePreferences(
                            false,
                            relay.onDemandOnly,
                            relay.autoUpgradeLan,
                            relay.enableP2p,
                        )
                    }
                },
            )
        }

        // One-tap URI import / export row (`unbezel-relay://`)
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            OutlinedButton(
                onClick = {
                    val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                    val clip = cm.primaryClip?.takeIf { it.itemCount > 0 }
                        ?.getItemAt(0)?.coerceToText(context)?.toString().orEmpty().trim()
                    importUriInput = if (clip.startsWith("unbezel-relay://", ignoreCase = true)) clip else ""
                    showImportDialog = true
                },
                shape = RoundedCornerShape(10.dp),
                modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                contentPadding = PaddingValues(horizontal = 8.dp),
            ) {
                Icon(Icons.Rounded.Link, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(modifier = Modifier.width(4.dp))
                Text("导入配置链接", maxLines = 1)
            }
            OutlinedButton(
                onClick = { MobileActions.exportRelayUri() },
                enabled = relay.controlAddr.isNotBlank(),
                shape = RoundedCornerShape(10.dp),
                modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                contentPadding = PaddingValues(horizontal = 8.dp),
            ) {
                Icon(Icons.Rounded.ContentCopy, contentDescription = null, modifier = Modifier.size(16.dp))
                Spacer(modifier = Modifier.width(4.dp))
                Text("复制配置链接", maxLines = 1)
            }
        }

        // Mode switcher: Self-hosted vs Official (aligned with DESIGN.md)
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            listOf("custom" to "自建中继节点", "official" to "官方云服务（即将开放）").forEach { (id, label) ->
                val active = mode == id
                Button(
                    onClick = { mode = id },
                    shape = RoundedCornerShape(10.dp),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = if (active) UnbezelColors.cobalt else UnbezelColors.cardAlt,
                        contentColor = if (active) Color.White else UnbezelColors.ink,
                    ),
                    contentPadding = PaddingValues(horizontal = 8.dp),
                    modifier = Modifier.weight(1f).heightIn(min = 44.dp),
                ) { Text(label, fontWeight = FontWeight.SemiBold, maxLines = 1) }
            }
        }

        if (mode == "official") {
            Surface(
                shape = RoundedCornerShape(10.dp),
                color = UnbezelColors.cardAlt,
                modifier = Modifier.fillMaxWidth(),
            ) {
                Text(
                    text = "官方云服务即将开放。目前请切换至「自建中继节点」，并填写或一键导入 unbezel-relay:// 配置链接。",
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                    modifier = Modifier.padding(12.dp),
                )
            }
        } else {
            OutlinedTextField(
                value = controlAddr,
                onValueChange = { controlAddr = it },
                label = { Text("中继节点地址（host:port）") },
                placeholder = { Text("relay.example.com:443") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = tlsPin,
                onValueChange = { tlsPin = it },
                label = { Text("TLS 证书 SHA-256 指纹（可选）") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = bearerToken,
                onValueChange = { bearerToken = it },
                label = { Text(if (relay.hasToken) "访问令牌（已保存，留空保持不变）" else "访问令牌（Bearer Token）") },
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                modifier = Modifier.fillMaxWidth(),
            )

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Button(
                    onClick = {
                        saveCurrent(
                            relay.enabled,
                            relay.onDemandOnly,
                            relay.syncClipboardOverWan,
                            relay.autoUpgradeLan,
                            relay.enableP2p,
                        )
                        onShowMessage("已保存跨网连接配置")
                    },
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                ) { Text("保存配置", fontWeight = FontWeight.SemiBold) }

                OutlinedButton(
                    onClick = {
                        MobileActions.testRelayConnection(
                            controlAddr = controlAddr.trim().takeIf { it.isNotEmpty() },
                            tlsSha256Pin = tlsPin.trim().takeIf { it.isNotEmpty() },
                            bearerToken = bearerToken.trim().takeIf { it.isNotEmpty() },
                        )
                    },
                    enabled = !relay.probing && controlAddr.isNotBlank(),
                    shape = RoundedCornerShape(10.dp),
                    modifier = Modifier.weight(1f).heightIn(min = 48.dp),
                ) {
                    if (relay.probing) {
                        CircularProgressIndicator(modifier = Modifier.size(16.dp), strokeWidth = 2.dp)
                        Spacer(modifier = Modifier.width(6.dp))
                        Text("检测中…")
                    } else {
                        Text("检测连通性")
                    }
                }
            }
        }

        // Probe & runtime RTT pills
        val probe = relay.lastProbe
        if (probe != null || relay.tlsRttMs != null || relay.udpRttMs != null) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                val tlsMs = probe?.tlsRttMs ?: relay.tlsRttMs
                val udpMs = probe?.udpRttMs ?: relay.udpRttMs
                if (probe != null) {
                    RelayStatusPill(
                        text = if (probe.tlsOk) "TLS ${tlsMs?.roundToInt() ?: 0}ms" else "TLS 失败",
                        ok = probe.tlsOk,
                    )
                    RelayStatusPill(
                        text = if (probe.authOk) "鉴权通过" else "鉴权失败",
                        ok = probe.authOk,
                    )
                    RelayStatusPill(
                        text = if (probe.udpOk) "UDP ${udpMs?.roundToInt() ?: 0}ms" else "UDP 不可达",
                        ok = probe.udpOk,
                    )
                } else {
                    tlsMs?.let { RelayStatusPill(text = "TLS ${it.roundToInt()}ms", ok = true) }
                    udpMs?.let { RelayStatusPill(text = "UDP ${it.roundToInt()}ms", ok = true) }
                }
            }
        }
        val errText = probe?.error ?: relay.error
        if (!errText.isNullOrBlank()) {
            Text(
                text = errText,
                style = MaterialTheme.typography.bodySmall,
                color = UnbezelColors.err,
            )
        }

        HorizontalDivider(color = UnbezelColors.border)

        SettingsSwitchRow(
            title = "按需接通（默认）",
            subtitle = "平时仅保持轻量在线状态（跨网待机），点击进入画面时再自动建立数据通道。",
            checked = relay.onDemandOnly,
            enabled = true,
            onCheckedChange = {
                savePreferences(relay.enabled, it, relay.autoUpgradeLan, relay.enableP2p)
            },
        )
        HorizontalDivider(color = UnbezelColors.border)
        SettingsSwitchRow(
            title = "回到局域网自动切回直连",
            subtitle = "发现同局域网设备后自动升级为低延迟局域网直连。",
            checked = relay.autoUpgradeLan,
            enabled = true,
            onCheckedChange = {
                savePreferences(relay.enabled, relay.onDemandOnly, it, relay.enableP2p)
            },
        )
        HorizontalDivider(color = UnbezelColors.border)
        SettingsSwitchRow(
            title = "优先尝试 P2P 跨网直连",
            subtitle = "通过中继交换候选用地址，打洞成功后免中继转发，失败自动无缝回退中继。",
            checked = relay.enableP2p,
            enabled = true,
            onCheckedChange = {
                savePreferences(relay.enabled, relay.onDemandOnly, relay.autoUpgradeLan, it)
            },
        )
    }

    if (showPrivacyDialog) {
        AlertDialog(
            onDismissRequest = { showPrivacyDialog = false },
            title = { Text("启用跨网连接？") },
            text = {
                Text(
                    "启用后，本机将连接你配置的中继节点以汇报个人设备在线状态，并在跨网访问时转发端到端加密的 QUIC 与画面流量。" +
                        "中继节点无法解密你的剪贴板、文件或屏幕内容，但可看到设备在线时间与公网 IP。"
                )
            },
            confirmButton = {
                Button(
                    onClick = {
                        showPrivacyDialog = false
                        if (relay.controlAddr.isNotBlank()) {
                            savePreferences(
                                true,
                                relay.onDemandOnly,
                                relay.autoUpgradeLan,
                                relay.enableP2p,
                            )
                        } else {
                            saveCurrent(
                                true,
                                relay.onDemandOnly,
                                true,
                                relay.autoUpgradeLan,
                                relay.enableP2p,
                            )
                        }
                    },
                ) { Text("确认启用") }
            },
            dismissButton = {
                TextButton(onClick = { showPrivacyDialog = false }) { Text("取消") }
            },
        )
    }

    if (showImportDialog) {
        AlertDialog(
            onDismissRequest = { showImportDialog = false },
            title = { Text("导入跨网配置链接") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        "粘贴桌面端生成的 unbezel-relay:// 配置链接，将自动填入地址、证书指纹与令牌。",
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                    )
                    OutlinedTextField(
                        value = importUriInput,
                        onValueChange = { importUriInput = it },
                        label = { Text("unbezel-relay://...") },
                        singleLine = false,
                        maxLines = 4,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            },
            confirmButton = {
                Button(
                    enabled = importUriInput.trim().startsWith("unbezel-relay://", ignoreCase = true),
                    onClick = {
                        val uri = importUriInput.trim()
                        showImportDialog = false
                        MobileActions.importRelayUri(uri)
                    },
                ) { Text("导入") }
            },
            dismissButton = {
                TextButton(onClick = { showImportDialog = false }) { Text("取消") }
            },
        )
    }
}

@Composable
private fun RelayStatusPill(text: String, ok: Boolean) {
    Surface(
        shape = RoundedCornerShape(12.dp),
        color = if (ok) UnbezelColors.okSoft else UnbezelColors.errSoft,
    ) {
        Text(
            text = text,
            style = MaterialTheme.typography.labelSmall.copy(
                fontFamily = FontFamily.Monospace,
                fontWeight = FontWeight.SemiBold,
            ),
            color = if (ok) UnbezelColors.okText else UnbezelColors.err,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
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
fun LogsScreen(snapshot: MobileUiSnapshot, logs: List<LogEntryItem>) {
    val relay = snapshot.relay
    val members = snapshot.personal.members

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        item(key = "relay_diag") {
            UnbezelCard {
                Text(
                    text = "跨网中继状态",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                val relayRows = buildList {
                    add("状态" to relay.statusLabel.ifBlank { if (relay.enabled) "已启用" else "未启用" })
                    add("模式" to if (relay.mode == "official") "官方云服务（即将开放）" else "自建中继节点")
                    if (relay.controlAddr.isNotBlank()) add("控制地址" to relay.controlAddr)
                    relay.tlsRttMs?.let { add("TLS 延迟" to "${it.roundToInt()} ms") }
                    relay.udpRttMs?.let { add("UDP 延迟" to "${it.roundToInt()} ms") }
                    if (relay.enabled) add("跨网在线对端" to "${relay.onlinePeerCount} 台")
                }
                relayRows.forEachIndexed { idx, (label, value) ->
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(vertical = 2.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(label, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted, modifier = Modifier.weight(1f))
                        Text(
                            text = value,
                            style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                            color = UnbezelColors.ink,
                        )
                    }
                    if (idx < relayRows.lastIndex) HorizontalDivider(color = UnbezelColors.border)
                }
                if (!relay.error.isNullOrBlank()) {
                    Text(relay.error, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.err)
                }
            }
        }

        item(key = "member_paths") {
            UnbezelCard {
                Text(
                    text = "设备连接路径与延迟",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                if (members.isEmpty()) {
                    Text("尚未加入个人空间或暂无其他设备", style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
                } else {
                    members.forEachIndexed { idx, member ->
                        val base = member.connectionPathLabel.ifBlank {
                            if (member.wanReachable && !member.online) "跨网待机（按需接通）" else member.statusText
                        }
                        val detail = buildString {
                            append(base)
                            member.rttMs?.let { rtt ->
                                if (!base.contains("ms", ignoreCase = true)) {
                                    append(" · ${rtt.roundToInt()} ms")
                                }
                            }
                        }
                        Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Row(modifier = Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                                Text(
                                    text = member.displayName,
                                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                                    color = UnbezelColors.ink,
                                    modifier = Modifier.weight(1f),
                                )
                                Text(
                                    text = member.statusText,
                                    style = MaterialTheme.typography.bodySmall,
                                    color = if (member.online) UnbezelColors.okText else UnbezelColors.muted,
                                )
                            }
                            Text(
                                text = detail,
                                style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace),
                                color = UnbezelColors.muted,
                            )
                            if (!member.wanError.isNullOrBlank()) {
                                Text(member.wanError, style = MaterialTheme.typography.bodySmall, color = UnbezelColors.warnText)
                            }
                        }
                        if (idx < members.lastIndex) HorizontalDivider(color = UnbezelColors.border)
                    }
                }
            }
        }

        item(key = "runtime_logs") {
            UnbezelCard {
                Text(
                    text = "运行日志",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                if (logs.isEmpty()) {
                    Text("暂无运行日志", style = MaterialTheme.typography.bodySmall, color = UnbezelColors.muted)
                } else {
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
