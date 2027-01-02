package com.yomage.unbezel.ui

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import androidx.activity.compose.BackHandler
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.unit.dp
import androidx.core.view.WindowCompat
import com.yomage.unbezel.AppUpdateState
import com.yomage.unbezel.AppUpdater
import com.yomage.unbezel.EnhancedShellManager
import com.yomage.unbezel.EnhancedShellStage
import com.yomage.unbezel.MainActivity
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.OtpSyncManager
import com.yomage.unbezel.TableUploads
import com.yomage.unbezel.UnbezelNative
import com.yomage.unbezel.UnbezelService
import com.yomage.unbezel.UnbezelState
import com.yomage.unbezel.WorkspaceShortcuts
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.io.File
import java.util.UUID
import kotlin.concurrent.thread

private enum class AppScreen { MAIN, REMOTE, SETTINGS, LOGS }

@Composable
fun UnbezelApp(
    initialTab: Int,
    navRequestTab: Int,
    navRequestSeq: Int,
    requestedCircle: String?,
    onCircleOpened: () -> Unit,
    requestedRemoteTarget: String? = null,
    remoteRequestSeq: Int = 0,
    onRemoteTargetHandled: () -> Unit = {},
    onSendServiceAction: (action: String?, extras: (android.content.Intent.() -> Unit)?) -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val snackbarHostState = remember { SnackbarHostState() }
    val prefs = remember { context.getSharedPreferences(MainActivity.PREFS_NAME, Context.MODE_PRIVATE) }

    val snapshot by UnbezelState.snapshot.collectAsState()
    val deviceInfo by UnbezelState.deviceInfo.collectAsState()
    val remoteScreenshot by UnbezelState.remoteScreenshot.collectAsState()
    val tablePreviews by UnbezelState.tablePreviews.collectAsState()
    val logs by UnbezelState.logs.collectAsState()
    val accessibilityConnected by UnbezelState.accessibilityConnectedFlow.collectAsState()
    val notificationListenerConnected by UnbezelState.notificationListenerConnectedFlow.collectAsState()
    val enhancedStatus by EnhancedShellManager.status.collectAsState()
    val otpClipboardOverride by UnbezelState.otpClipboardOverride.collectAsState()

    var activeTabIndex by rememberSaveable { mutableIntStateOf(initialTab) }
    var handledNavSeq by remember { mutableIntStateOf(0) }
    var screen by rememberSaveable { mutableStateOf(AppScreen.MAIN) }
    var controlRole by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_CONTROL_ROLE, true)) }
    var allowAgent by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_ALLOW_AGENT, false)) }
    var allowFileAccess by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_ALLOW_FILE_ACCESS, false)) }
    var enhancedMode by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_ENHANCED_MODE, false)) }
    var allowCommandExec by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_ALLOW_COMMAND_EXEC, false)) }
    var autoUnmuteHeadphones by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_AUTO_UNMUTE_HEADPHONES, false)) }
    var updateState by remember { mutableStateOf(AppUpdater.state) }
    var copiedLogs by remember { mutableStateOf(false) }
    var lastPendingToken by rememberSaveable { mutableStateOf<Long?>(null) }

    // Configuration-change & tab-switch resilient picker targets held at the stable root.
    var lockedSendRecipient by rememberSaveable { mutableStateOf<String?>(null) }
    var lockedRemoteInboxRoute by rememberSaveable { mutableStateOf<String?>(null) }
    var pendingTableUploadCircle by rememberSaveable { mutableStateOf<String?>(null) }
    var pendingExportFilePath by rememberSaveable { mutableStateOf<String?>(null) }

    val isTablet = LocalConfiguration.current.screenWidthDp >= 600
    val largeScreen = LocalConfiguration.current.smallestScreenWidthDp >= 600
    val tableController = remember { CoffeeTableController(spatial = largeScreen) }
    val updateController = remember { UpdateUiController() }

    val showMessage: (String) -> Unit = { msg ->
        scope.launch { snackbarHostState.showSnackbar(msg, duration = SnackbarDuration.Short) }
    }

    val sendFilePickerLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenDocument(),
    ) { uri: Uri? ->
        val expected = lockedSendRecipient
        lockedSendRecipient = null
        uri ?: return@rememberLauncherForActivityResult
        if (expected.isNullOrBlank() || expected != UnbezelState.snapshot.value.files.fileTarget) {
            showMessage("接收设备已变更，文件未发送")
            return@rememberLauncherForActivityResult
        }
        thread {
            val staged = copyUriToOutgoingCache(context, uri)
            if (staged != null) {
                if (expected != UnbezelState.snapshot.value.files.fileTarget) {
                    staged.delete()
                    UnbezelState.emitNotice("warn", "接收设备已变更，文件未发送")
                } else {
                    onSendServiceAction(UnbezelService.ACTION_SEND_FILE) {
                        putExtra(UnbezelService.EXTRA_ROUTE, expected)
                        putExtra(UnbezelService.EXTRA_FILE_PATH, staged.absolutePath)
                    }
                }
            } else {
                UnbezelState.emitNotice("error", "读取文件失败")
            }
        }
    }

    val onRemoteInboxPicked: (List<Uri>) -> Unit = { uris ->
        val expected = lockedRemoteInboxRoute
        lockedRemoteInboxRoute = null
        if (uris.isNotEmpty() && !expected.isNullOrBlank()) {
            thread {
                var sentCount = 0
                for (uri in uris) {
                    val staged = copyUriToOutgoingCache(context, uri)
                    if (staged != null) {
                        if (expected != UnbezelState.snapshot.value.remote.viewTarget) {
                            staged.delete()
                            break
                        }
                        onSendServiceAction(UnbezelService.ACTION_SEND_FILE) {
                            putExtra(UnbezelService.EXTRA_ROUTE, expected)
                            putExtra(UnbezelService.EXTRA_FILE_PATH, staged.absolutePath)
                        }
                        sentCount += 1
                    }
                }
                if (sentCount > 0) {
                    UnbezelState.emitNotice("ok", "正在投递 $sentCount 项内容至当前桌面收件箱")
                } else {
                    UnbezelState.emitNotice("warn", "未能读取所选内容，文件未发送")
                }
            }
        }
    }
    val remoteInboxPhotoPicker = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.PickMultipleVisualMedia(),
        onResult = onRemoteInboxPicked,
    )
    val remoteInboxFilePicker = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenMultipleDocuments(),
        onResult = onRemoteInboxPicked,
    )

    val onTablePicked: (List<Uri>) -> Unit = { uris ->
        val circle = pendingTableUploadCircle
        pendingTableUploadCircle = null
        if (circle != null) TableUploads.start(context, uris, circle)
    }
    val tablePhotoPicker = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.PickMultipleVisualMedia(),
        onResult = onTablePicked,
    )
    val tableFilePicker = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenMultipleDocuments(),
        onResult = onTablePicked,
    )

    val tableSaveAsLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.CreateDocument("*/*"),
    ) { uri: Uri? ->
        val srcPath = pendingExportFilePath
        pendingExportFilePath = null
        if (uri != null && !srcPath.isNullOrBlank()) {
            val file = File(srcPath)
            thread {
                val ok = runCatching {
                    require(file.isFile)
                    requireNotNull(context.contentResolver.openOutputStream(uri)).use { out ->
                        file.inputStream().use { it.copyTo(out) }
                    }
                }.isSuccess
                UnbezelState.emitNotice(if (ok) "ok" else "error", if (ok) "已另存" else "保存失败")
            }
        }
    }

    // Only apply explicit new-intent tab navigation requests; preserve restored tab across rotation.
    LaunchedEffect(navRequestSeq) {
        if (navRequestSeq > handledNavSeq && navRequestTab in MainTab.entries.indices) {
            handledNavSeq = navRequestSeq
            screen = AppScreen.MAIN
            activeTabIndex = navRequestTab
        }
    }

    // A notification names its table. Select it once the engine has loaded the list.
    LaunchedEffect(requestedCircle, snapshot.table.loaded) {
        if (requestedCircle != null && snapshot.table.loaded) {
            MobileActions.tableSelectCircle(requestedCircle)
            onCircleOpened()
        }
    }

    // Deep-link from away desktop notification, Dynamic App Shortcut, or Quick Settings Tile.
    LaunchedEffect(requestedRemoteTarget, remoteRequestSeq, snapshot.personal.joined, snapshot.personal.members) {
        val rawTarget = requestedRemoteTarget ?: return@LaunchedEffect
        if (!snapshot.personal.joined) return@LaunchedEffect
        val members = snapshot.personal.members
        if (members.isEmpty()) return@LaunchedEffect
        val resolved = if (rawTarget == MainActivity.REMOTE_TARGET_RECENT) {
            val savedFp = WorkspaceShortcuts.getLastRemoteTarget(context)?.first
            members.firstOrNull { !it.paused && savedFp != null && it.fingerprint.equals(savedFp, ignoreCase = true) }
                ?: members.firstOrNull { !it.paused && it.platformKind != "mobile" && it.reachable }
                ?: members.firstOrNull { !it.paused && it.reachable }
        } else {
            members.firstOrNull {
                it.route == rawTarget ||
                    it.fingerprint.equals(rawTarget, ignoreCase = true) ||
                    it.peerId == rawTarget
            }
        }
        onRemoteTargetHandled()
        if (resolved != null) {
            val targetKey = resolved.route ?: resolved.fingerprint
            if (MobileActions.switchWorkspaceTarget(target = targetKey)) {
                screen = AppScreen.REMOTE
            }
        } else if (rawTarget != MainActivity.REMOTE_TARGET_RECENT) {
            if (MobileActions.switchWorkspaceTarget(target = rawTarget)) {
                screen = AppScreen.REMOTE
            }
        } else {
            showMessage("暂无可达的个人桌面设备")
        }
    }

    // Listen to AppUpdater state changes.
    DisposableEffect(Unit) {
        val listener: (AppUpdateState) -> Unit = { st -> updateState = st }
        AppUpdater.addListener(listener)
        onDispose { AppUpdater.removeListener(listener) }
    }

    // One-time silent update check after launch.
    LaunchedEffect(Unit) {
        if (AppUpdater.state is AppUpdateState.Idle) {
            delay(1500L)
            AppUpdater.checkForUpdates(context, manual = false) { result ->
                val release = when (result) {
                    is AppUpdateState.Available -> result.release
                    is AppUpdateState.ReadyToInstall -> result.release
                    else -> null
                }
                if (release != null && !AppUpdater.isVersionSkipped(context, release.version)) {
                    scope.launch {
                        val res = snackbarHostState.showSnackbar(
                            message = "发现新版本 v${release.version}",
                            actionLabel = "查看更新",
                            duration = SnackbarDuration.Long,
                        )
                        if (res == SnackbarResult.ActionPerformed) {
                            updateController.releaseDialog = release
                        }
                    }
                }
            }
        }
    }

    // Show notices from Rust & services as snackbars.
    LaunchedEffect(Unit) {
        UnbezelState.notices.collect { notice ->
            snackbarHostState.showSnackbar(
                message = notice.message,
                duration = if (notice.level == "error") SnackbarDuration.Long else SnackbarDuration.Short,
            )
        }
    }

    // Auto-switch to the devices tab when a new incoming pairing invitation arrives.
    LaunchedEffect(snapshot.personal.pending?.token) {
        val token = snapshot.personal.pending?.token
        if (token != null && token != lastPendingToken) {
            screen = AppScreen.MAIN
            activeTabIndex = MainTab.DEVICES.index
        }
        lastPendingToken = token
    }

    // Refresh table when switching to Coffee Table tab.
    LaunchedEffect(activeTabIndex, screen) {
        if (screen == AppScreen.MAIN && activeTabIndex == MainTab.TABLE.index) {
            MobileActions.tableRefresh()
        }
    }

    val exitRemote: () -> Unit = {
        UnbezelState.releaseAllRemoteInput()
        runCatching { UnbezelNative.nativeDetachVideoSurface() }
        UnbezelState.setVideoSurfaceAttached(false)
        MobileActions.stopRemoteStream()
        screen = AppScreen.MAIN
    }

    BackHandler(enabled = screen != AppScreen.MAIN) {
        when (screen) {
            AppScreen.LOGS -> screen = AppScreen.SETTINGS
            AppScreen.REMOTE -> exitRemote()
            AppScreen.SETTINGS, AppScreen.MAIN -> screen = AppScreen.MAIN
        }
    }

    val activeTab = MainTab.entries.firstOrNull { it.index == activeTabIndex } ?: MainTab.DEVICES
    val onTable = screen == AppScreen.MAIN && activeTab == MainTab.TABLE
    val onRemote = screen == AppScreen.REMOTE
    val badges = mapOf(
        MainTab.TABLE to snapshot.table.unreadTotal,
        MainTab.TRANSFERS to snapshot.files.parkedItems.size,
    )
    val openTab: (MainTab) -> Unit = { tab ->
        screen = AppScreen.MAIN
        activeTabIndex = tab.index
    }
    val hasUpdateDot = remember(updateState, updateController.skippedVersionTick) {
        val rel = when (val st = updateState) {
            is AppUpdateState.Available -> st.release
            is AppUpdateState.ReadyToInstall -> st.release
            else -> null
        }
        rel != null && !AppUpdater.isVersionSkipped(context, rel.version)
    }

    // Keep light bar appearance for main app screens; RemoteScreen manages full immersion itself.
    val view = LocalView.current
    SideEffect {
        if (!onRemote) {
            (view.context as? Activity)?.window?.let { window ->
                WindowCompat.getInsetsController(window, view).apply {
                    isAppearanceLightStatusBars = true
                    isAppearanceLightNavigationBars = true
                }
            }
        }
    }

    val settingsButton: @Composable () -> Unit = {
        IconButton(onClick = { screen = AppScreen.SETTINGS }) {
            Box {
                Icon(
                    Icons.Rounded.Tune,
                    contentDescription = if (hasUpdateDot) "设置，有新版本" else "设置",
                    tint = UnbezelColors.ink,
                )
                if (hasUpdateDot) {
                    Box(
                        modifier = Modifier
                            .size(8.dp)
                            .clip(CircleShape)
                            .background(UnbezelColors.cobalt)
                            .align(Alignment.TopEnd),
                    )
                }
            }
        }
    }
    val backTo: @Composable (AppScreen) -> Unit = { target ->
        IconButton(onClick = { screen = target }) {
            Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回", tint = UnbezelColors.ink)
        }
    }

    // The table and the remote screen draw their own floating or dark header.
    val topBar: @Composable () -> Unit = {
        when (screen) {
            AppScreen.MAIN -> when (activeTab) {
                MainTab.DEVICES -> PageHeader(actions = { settingsButton() })
                MainTab.TRANSFERS -> PageHeader(title = activeTab.label, actions = { settingsButton() })
                MainTab.TABLE -> Unit
            }
            AppScreen.REMOTE -> Unit
            AppScreen.SETTINGS -> PageHeader(title = "设置", leading = { backTo(AppScreen.MAIN) })
            AppScreen.LOGS -> PageHeader(
                title = "网络与日志",
                leading = { backTo(AppScreen.SETTINGS) },
                actions = {
                    TextButton(
                        onClick = {
                            val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                            cm.setPrimaryClip(ClipData.newPlainText("Unbezel Logs", UnbezelState.exportLogsText()))
                            copiedLogs = true
                            scope.launch {
                                delay(1500L)
                                copiedLogs = false
                            }
                        },
                    ) {
                        Text(if (copiedLogs) "已复制" else "复制日志")
                    }
                },
            )
        }
    }

    val contentBody: @Composable (Modifier) -> Unit = { modifier ->
        Box(modifier = modifier) {
            when (screen) {
                AppScreen.MAIN -> when (activeTab) {
                    MainTab.DEVICES -> DevicesScreen(
                        snapshot = snapshot,
                        deviceName = deviceInfo.deviceName,
                        controlRoleEnabled = controlRole,
                        accessibilityConnected = accessibilityConnected,
                        onRescanNearby = {
                            onSendServiceAction(UnbezelService.ACTION_REFRESH_DISCOVERY, null)
                            showMessage("正在重新扫描局域网设备…")
                        },
                        onSendFile = { route ->
                            // The recipient is fixed here, before the system picker covers the app.
                            if (MobileActions.selectFileTarget(route)) {
                                lockedSendRecipient = route
                                sendFilePickerLauncher.launch(arrayOf("*/*"))
                            }
                        },
                        onViewScreen = { member ->
                            val target = member.route ?: member.fingerprint
                            if (MobileActions.switchWorkspaceTarget(target = target)) {
                                screen = AppScreen.REMOTE
                            }
                        },
                        onShowMessage = showMessage,
                    )
                    MainTab.TABLE -> CoffeeTableScreen(
                        table = snapshot.table,
                        previews = tablePreviews,
                        controller = tableController,
                        onPickPhotos = { circleId ->
                            pendingTableUploadCircle = circleId
                            tablePhotoPicker.launch(
                                PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo),
                            )
                        },
                        onPickFiles = { circleId ->
                            pendingTableUploadCircle = circleId
                            tableFilePicker.launch(arrayOf("*/*"))
                        },
                        onSaveFileAs = { file ->
                            pendingExportFilePath = file.absolutePath
                            tableSaveAsLauncher.launch(file.name)
                        },
                        onShowMessage = showMessage,
                    )
                    MainTab.TRANSFERS -> TransfersScreen(
                        snapshot = snapshot,
                        clipboardStatusText = otpClipboardOverride ?: snapshot.clipboard.statusText,
                        onPushClipboard = { onSendServiceAction(UnbezelService.ACTION_PUSH_CLIPBOARD, null) },
                        onTakeShelf = { payloadId ->
                            onSendServiceAction(UnbezelService.ACTION_TAKE_SHELF) {
                                putExtra(UnbezelService.EXTRA_PAYLOAD_ID, payloadId)
                            }
                        },
                        onShowMessage = showMessage,
                    )
                }
                AppScreen.REMOTE -> RemoteScreen(
                    snapshot = snapshot,
                    screenshot = remoteScreenshot,
                    tablePreviews = tablePreviews,
                    isTablet = isTablet,
                    onSendPhotosToCurrentDesktop = { route ->
                        if (MobileActions.selectFileTarget(route)) {
                            lockedRemoteInboxRoute = route
                            remoteInboxPhotoPicker.launch(
                                PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo),
                            )
                        }
                    },
                    onSendFilesToCurrentDesktop = { route ->
                        if (MobileActions.selectFileTarget(route)) {
                            lockedRemoteInboxRoute = route
                            remoteInboxFilePicker.launch(arrayOf("*/*"))
                        }
                    },
                    onPickPhotosForTable = { circleId ->
                        pendingTableUploadCircle = circleId
                        tablePhotoPicker.launch(
                            PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageAndVideo),
                        )
                    },
                    onPickFilesForTable = { circleId ->
                        pendingTableUploadCircle = circleId
                        tableFilePicker.launch(arrayOf("*/*"))
                    },
                    onShowMessage = showMessage,
                    onBack = exitRemote,
                )
                AppScreen.SETTINGS -> SettingsScreen(
                    snapshot = snapshot,
                    deviceInfo = deviceInfo,
                    accessibilityConnected = accessibilityConnected,
                    notificationListenerConnected = notificationListenerConnected,
                    enhancedStatus = enhancedStatus,
                    updateState = updateState,
                    controlRole = controlRole,
                    allowAgent = allowAgent,
                    allowFileAccess = allowFileAccess,
                    enhancedMode = enhancedMode,
                    allowCommandExec = allowCommandExec,
                    autoUnmuteHeadphones = autoUnmuteHeadphones,
                    onControlRoleChange = { checked ->
                        controlRole = checked
                        prefs.edit().putBoolean(MainActivity.KEY_CONTROL_ROLE, checked).apply()
                        if (!snapshot.personal.pairing && snapshot.personal.pending == null) {
                            val reconnecting = snapshot.personal.canShare
                            onSendServiceAction(null, null)
                            showMessage(
                                when {
                                    reconnecting -> "跨屏控制已变更，本机正在重新连接"
                                    checked -> "已开启跨屏鼠标控制"
                                    else -> "已关闭跨屏鼠标控制"
                                },
                            )
                        } else {
                            showMessage("已保存，重新连接后生效")
                        }
                    },
                    onAllowAgentChange = { checked ->
                        allowAgent = checked
                        prefs.edit().putBoolean(MainActivity.KEY_ALLOW_AGENT, checked).apply()
                        onSendServiceAction(UnbezelService.ACTION_SYNC_PERMISSIONS, null)
                        showMessage(if (checked) "已开启远端截屏与操控" else "已关闭远端截屏与操控")
                    },
                    onAllowFileAccessChange = { checked ->
                        allowFileAccess = checked
                        prefs.edit().putBoolean(MainActivity.KEY_ALLOW_FILE_ACCESS, checked).apply()
                        onSendServiceAction(UnbezelService.ACTION_SYNC_PERMISSIONS, null)
                        showMessage(if (checked) "已允许远端读写授权目录文件" else "已关闭远端文件读写")
                    },
                    onEnhancedModeChange = { checked ->
                        enhancedMode = checked
                        prefs.edit().putBoolean(MainActivity.KEY_ENHANCED_MODE, checked).apply()
                        if (!checked && allowCommandExec) {
                            allowCommandExec = false
                            prefs.edit().putBoolean(MainActivity.KEY_ALLOW_COMMAND_EXEC, false).apply()
                        }
                        onSendServiceAction(UnbezelService.ACTION_SYNC_PERMISSIONS, null)
                        showMessage(
                            if (checked) "已启用内置增强模式" else "已切回默认模式（无障碍）",
                        )
                    },
                    onAllowCommandExecChange = { checked ->
                        allowCommandExec = checked
                        prefs.edit().putBoolean(MainActivity.KEY_ALLOW_COMMAND_EXEC, checked).apply()
                        onSendServiceAction(UnbezelService.ACTION_SYNC_PERMISSIONS, null)
                        showMessage(
                            if (checked) "已允许远端执行 Shell 命令" else "已关闭远程命令执行",
                        )
                    },
                    onAutoUnmuteHeadphonesChange = { checked ->
                        autoUnmuteHeadphones = checked
                        prefs.edit().putBoolean(MainActivity.KEY_AUTO_UNMUTE_HEADPHONES, checked).apply()
                        showMessage(if (checked) "已开启：连接耳机自动开启远端声音" else "已关闭耳机自动开声")
                    },
                    onAwayDesktopNotificationsChange = { checked ->
                        prefs.edit().putBoolean(MainActivity.KEY_AWAY_DESKTOP_NOTIFICATIONS, checked).apply()
                        MobileActions.setAwayDesktopNotifications(checked)
                        showMessage(if (checked) "已开启离席电脑重要提醒（仅元数据）" else "已关闭离席电脑提醒")
                    },
                    onEnhancedPrimaryAction = {
                        when (enhancedStatus.stage) {
                            EnhancedShellStage.NEEDS_PAIRING -> {
                                EnhancedShellManager.beginGuidedPairing(context)
                                showMessage("已发送通知栏输入框并跳转无线调试，请在通知栏直接填入 6 位配对码")
                            }
                            EnhancedShellStage.WAITING_WIRELESS_DEBUG -> {
                                EnhancedShellManager.startViaWirelessAdbAsync(context) { _, msg ->
                                    UnbezelState.emitNotice("info", msg)
                                }
                            }
                            EnhancedShellStage.READY -> {
                                EnhancedShellManager.refreshStatusAsync(context)
                                showMessage("正在刷新增强守护进程状态")
                            }
                            else -> {
                                EnhancedShellManager.refreshStatusAsync(context)
                                showMessage("正在检查本机无线调试状态")
                            }
                        }
                    },
                    onManualPairSubmit = { port, code ->
                        EnhancedShellManager.pairAndStartAsync(context, port, code) { ok, msg ->
                            UnbezelState.emitNotice(if (ok) "ok" else "error", msg)
                        }
                    },
                    onEnhancedRootStart = {
                        EnhancedShellManager.startViaRootAsync(context) { ok, msg ->
                            UnbezelState.emitNotice(if (ok) "ok" else "warn", msg)
                        }
                    },
                    onEnhancedStopDaemon = {
                        EnhancedShellManager.stopDaemonAsync(context) {
                            UnbezelState.emitNotice("info", "已停止增强守护进程")
                        }
                    },
                    onOtpAutoSyncChange = { checked ->
                        OtpSyncManager.setEnabled(context, checked)
                        onSendServiceAction(UnbezelService.ACTION_REFRESH_OTP, null)
                        if (checked) {
                            if (OtpSyncManager.isXiaomiRom()) {
                                showMessage("已开启，小米/澎湃 OS 请确认已允许「通知类短信」权限")
                            } else {
                                showMessage("已开启短信验证码自动同步")
                            }
                        } else {
                            showMessage("已关闭短信验证码自动同步")
                        }
                    },
                    onRefreshOtpService = {
                        onSendServiceAction(UnbezelService.ACTION_REFRESH_OTP, null)
                    },
                    onUpdateActionClick = {
                        updateController.handleActionClick(
                            context = context,
                            state = updateState,
                            onShowMessage = showMessage,
                            onRequestInstall = { apk ->
                                if (!context.packageManager.canRequestPackageInstalls()) {
                                    updateController.pendingUnknownSourcesApk = apk
                                } else {
                                    AppUpdater.installApk(context, apk) { err ->
                                        showMessage(err)
                                    }
                                }
                            },
                        )
                    },
                    onOpenLogs = { screen = AppScreen.LOGS },
                    onShowMessage = showMessage,
                )
                AppScreen.LOGS -> LogsScreen(snapshot = snapshot, logs = logs)
            }
        }
    }

    val page: @Composable (PaddingValues) -> Unit = { insets ->
        Box(modifier = Modifier.fillMaxSize().then(if (onTable) Modifier.tablePaper() else Modifier)) {
            contentBody(Modifier.fillMaxSize().padding(insets).consumeWindowInsets(insets))
        }
    }
    val pageColor = if (onRemote) StageColors.background else UnbezelColors.canvasBg

    if (onRemote) {
        // 100% Full-screen edge-to-edge immersive stage (NO tab rail, NO scaffold insets, NEVER split!).
        Box(modifier = Modifier.fillMaxSize().background(StageColors.background)) {
            contentBody(Modifier.fillMaxSize())
            SnackbarHost(
                hostState = snackbarHostState,
                modifier = Modifier.align(Alignment.BottomCenter).padding(bottom = 16.dp),
            )
        }
    } else if (isTablet) {
        Row(modifier = Modifier.fillMaxSize().background(pageColor)) {
            MainTabRail(
                active = activeTab.takeIf { screen == AppScreen.MAIN },
                badges = badges,
                onSelect = openTab,
            )
            Scaffold(
                topBar = topBar,
                snackbarHost = { SnackbarHost(snackbarHostState) },
                containerColor = pageColor,
                modifier = Modifier.weight(1f),
                content = page,
            )
        }
    } else {
        Scaffold(
            topBar = topBar,
            snackbarHost = { SnackbarHost(snackbarHostState) },
            containerColor = pageColor,
            bottomBar = {
                if (screen == AppScreen.MAIN) {
                    MainTabBar(active = activeTab, badges = badges, onPaper = onTable, onSelect = openTab)
                }
            },
            content = page,
        )
    }

    // Global incoming Shared Coffee Table invitation dialog (visible from any tab).
    snapshot.table.invitation?.let { invite ->
        AlertDialog(
            // Declining is final for this invitation, so a stray tap outside must not do it.
            onDismissRequest = {},
            title = { Text("加入「${invite.title}」？") },
            text = {
                Text(
                    "${invite.name} · ${invite.code}\n" +
                        "你的个人设备都可访问这张茶几。对方无法使用你的剪贴板、文件直传或设备控制。"
                )
            },
            confirmButton = {
                Button(onClick = { MobileActions.tableRespondInvite(invite.token, accept = true) }) {
                    Text("加入茶几")
                }
            },
            dismissButton = {
                TextButton(onClick = { MobileActions.tableRespondInvite(invite.token, accept = false) }) {
                    Text("拒绝")
                }
            },
        )
    }

    UpdateDialogsHost(
        controller = updateController,
        updateState = updateState,
        onShowMessage = showMessage,
    )
}

private fun copyUriToOutgoingCache(context: Context, uri: Uri): File? {
    return runCatching {
        var displayName = "shared_file.bin"
        context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor ->
                if (cursor.moveToFirst()) {
                    val idx = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                    if (idx >= 0) displayName = cursor.getString(idx) ?: displayName
                }
            }
        val safeName = displayName.replace(Regex("[^a-zA-Z0-9._\\-\\u4e00-\\u9fa5]"), "_")
        val dir = File(context.cacheDir, UUID.randomUUID().toString()).apply { mkdirs() }
        val dst = File(dir, safeName)
        context.contentResolver.openInputStream(uri)?.use { input ->
            dst.outputStream().use { output -> input.copyTo(output) }
        }
        dst
    }.onFailure {
        UnbezelState.appendLog("error", "读取所选文件失败: ${it.message}")
    }.getOrNull()
}
