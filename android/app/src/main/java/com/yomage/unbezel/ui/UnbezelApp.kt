package com.yomage.unbezel.ui

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.provider.OpenableColumns
import android.util.Base64
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.rounded.Add
import androidx.compose.material.icons.rounded.Coffee
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Link
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.NavigationRailItemDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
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
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.AppUpdateState
import com.yomage.unbezel.AppUpdater
import com.yomage.unbezel.MainActivity
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.OtpSyncManager
import com.yomage.unbezel.UnbezelService
import com.yomage.unbezel.UnbezelState
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.io.File
import java.nio.ByteBuffer
import java.util.UUID
import kotlin.concurrent.thread
import kotlin.math.roundToInt

enum class MainTab(val index: Int, val label: String, val topTitle: String, val icon: ImageVector) {
    CONNECT(MainActivity.TAB_CONNECT, "连接", "Unbezel", Icons.Rounded.Link),
    TABLE(MainActivity.TAB_TABLE, "共享茶几", "共享茶几", Icons.Rounded.Coffee),
    WORKSPACE(MainActivity.TAB_WORKSPACE, "剪贴板与文件", "剪贴板与文件", Icons.Rounded.ContentPaste),
    REMOTE(MainActivity.TAB_REMOTE, "设备画面", "设备画面", Icons.Rounded.DesktopWindows),
}

private enum class AppScreen { MAIN, SETTINGS, LOGS }

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun UnbezelApp(
    initialTab: Int,
    navRequestTab: Int,
    navRequestSeq: Int,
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
    val otpClipboardOverride by UnbezelState.otpClipboardOverride.collectAsState()

    var activeTabIndex by rememberSaveable { mutableIntStateOf(initialTab) }
    var handledNavSeq by remember { mutableIntStateOf(0) }
    var screen by rememberSaveable { mutableStateOf(AppScreen.MAIN) }
    var controlRole by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_CONTROL_ROLE, true)) }
    var allowAgent by remember { mutableStateOf(prefs.getBoolean(MainActivity.KEY_ALLOW_AGENT, false)) }
    var updateState by remember { mutableStateOf(AppUpdater.state) }
    var copiedLogs by remember { mutableStateOf(false) }
    var lastPendingToken by rememberSaveable { mutableStateOf<Long?>(null) }

    // Configuration-change & tab-switch resilient picker targets held at the stable root.
    var lockedSendRecipient by rememberSaveable { mutableStateOf<String?>(null) }
    var pendingTableUploadCircle by rememberSaveable { mutableStateOf<String?>(null) }
    var pendingExportFilePath by rememberSaveable { mutableStateOf<String?>(null) }

    val tableController = remember { CoffeeTableController() }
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

    val tableUploadPickerLauncher = rememberLauncherForActivityResult(
        contract = ActivityResultContracts.OpenDocument(),
    ) { uri: Uri? ->
        val destCircle = pendingTableUploadCircle
        pendingTableUploadCircle = null
        if (uri != null && !destCircle.isNullOrBlank()) {
            uploadUriToCoffeeTable(context, uri, destCircle)
        }
    }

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
        if (navRequestSeq > handledNavSeq && navRequestTab in 0..3) {
            handledNavSeq = navRequestSeq
            screen = AppScreen.MAIN
            activeTabIndex = navRequestTab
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

    // Auto-switch to Connect tab when a new incoming pairing invitation arrives.
    LaunchedEffect(snapshot.personal.pending?.token) {
        val token = snapshot.personal.pending?.token
        if (token != null && token != lastPendingToken) {
            screen = AppScreen.MAIN
            activeTabIndex = MainTab.CONNECT.index
        }
        lastPendingToken = token
    }

    // Refresh table when switching to Coffee Table tab.
    LaunchedEffect(activeTabIndex, screen) {
        if (screen == AppScreen.MAIN && activeTabIndex == MainTab.TABLE.index) {
            MobileActions.tableRefresh()
        }
    }

    BackHandler(enabled = screen != AppScreen.MAIN) {
        screen = when (screen) {
            AppScreen.LOGS -> AppScreen.SETTINGS
            AppScreen.SETTINGS -> AppScreen.MAIN
            AppScreen.MAIN -> AppScreen.MAIN
        }
    }

    val activeTab = MainTab.entries.firstOrNull { it.index == activeTabIndex } ?: MainTab.CONNECT
    val isTablet = LocalConfiguration.current.screenWidthDp >= 600
    val hasUpdateDot = remember(updateState, updateController.skippedVersionTick) {
        val rel = when (val st = updateState) {
            is AppUpdateState.Available -> st.release
            is AppUpdateState.ReadyToInstall -> st.release
            else -> null
        }
        rel != null && !AppUpdater.isVersionSkipped(context, rel.version)
    }

    val topBar: @Composable () -> Unit = {
        TopAppBar(
            colors = TopAppBarDefaults.topAppBarColors(
                containerColor = UnbezelColors.cardSurface,
                titleContentColor = UnbezelColors.ink,
            ),
            navigationIcon = {
                if (screen != AppScreen.MAIN) {
                    IconButton(
                        onClick = {
                            screen = if (screen == AppScreen.LOGS) AppScreen.SETTINGS else AppScreen.MAIN
                        },
                    ) {
                        Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回")
                    }
                }
            },
            title = {
                Text(
                    text = when (screen) {
                        AppScreen.MAIN -> activeTab.topTitle
                        AppScreen.SETTINGS -> "设置"
                        AppScreen.LOGS -> "运行日志"
                    },
                    style = MaterialTheme.typography.titleLarge.copy(fontWeight = FontWeight.Bold),
                )
            },
            actions = {
                when {
                    screen == AppScreen.MAIN && activeTab == MainTab.CONNECT -> {
                        IconButton(onClick = { screen = AppScreen.SETTINGS }) {
                            Box {
                                Icon(Icons.Rounded.Settings, contentDescription = "设置", tint = UnbezelColors.ink)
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
                    screen == AppScreen.MAIN && activeTab == MainTab.TABLE -> {
                        if (snapshot.table.ready) {
                            IconButton(onClick = { MobileActions.tableRefresh() }) {
                                Icon(Icons.Rounded.Refresh, contentDescription = "刷新茶几", tint = UnbezelColors.ink)
                            }
                        }
                        if (snapshot.table.ready && snapshot.table.hasOnlineFiles) {
                            TextButton(onClick = { tableController.toggleSelect() }) {
                                Text(if (tableController.selecting) "取消" else "选择")
                            }
                        }
                        if (!tableController.selecting) {
                            IconButton(onClick = { tableController.requestOptions() }) {
                                Icon(Icons.Rounded.Add, contentDescription = "放到茶几或更多操作", tint = UnbezelColors.cobalt)
                            }
                        }
                    }
                    screen == AppScreen.LOGS -> {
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
                    }
                }
            },
        )
    }

    val contentBody: @Composable (Modifier) -> Unit = { modifier ->
        Box(modifier = modifier) {
            when (screen) {
                AppScreen.MAIN -> when (activeTab) {
                    MainTab.CONNECT -> ConnectScreen(
                        snapshot = snapshot,
                        controlRoleEnabled = controlRole,
                        accessibilityConnected = accessibilityConnected,
                        onRescanNearby = {
                            onSendServiceAction(UnbezelService.ACTION_REFRESH_DISCOVERY, null)
                            showMessage("正在重新扫描局域网设备…")
                        },
                        onShowMessage = showMessage,
                    )
                    MainTab.TABLE -> CoffeeTableScreen(
                        table = snapshot.table,
                        previews = tablePreviews,
                        controller = tableController,
                        onPickUpload = { circleId, mimeTypes ->
                            pendingTableUploadCircle = circleId
                            tableUploadPickerLauncher.launch(mimeTypes)
                        },
                        onSaveFileAs = { file ->
                            pendingExportFilePath = file.absolutePath
                            tableSaveAsLauncher.launch(file.name)
                        },
                        onShowMessage = showMessage,
                    )
                    MainTab.WORKSPACE -> WorkspaceScreen(
                        snapshot = snapshot,
                        clipboardStatusText = otpClipboardOverride ?: snapshot.clipboard.statusText,
                        onPushClipboard = { onSendServiceAction(UnbezelService.ACTION_PUSH_CLIPBOARD, null) },
                        onPickFileToSend = { expectedTarget ->
                            lockedSendRecipient = expectedTarget
                            sendFilePickerLauncher.launch(arrayOf("*/*"))
                        },
                        onTakeShelf = { payloadId ->
                            onSendServiceAction(UnbezelService.ACTION_TAKE_SHELF) {
                                putExtra(UnbezelService.EXTRA_PAYLOAD_ID, payloadId)
                            }
                        },
                        onShowMessage = showMessage,
                    )
                    MainTab.REMOTE -> RemoteScreen(
                        snapshot = snapshot,
                        screenshot = remoteScreenshot,
                    )
                }
                AppScreen.SETTINGS -> SettingsScreen(
                    snapshot = snapshot,
                    deviceInfo = deviceInfo,
                    accessibilityConnected = accessibilityConnected,
                    notificationListenerConnected = notificationListenerConnected,
                    updateState = updateState,
                    controlRole = controlRole,
                    allowAgent = allowAgent,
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
                        onSendServiceAction(UnbezelService.ACTION_SET_ALLOW_AGENT, null)
                        showMessage(if (checked) "已开启远端截屏与操控" else "已关闭远端截屏与操控")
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
                                    runCatching { context.startActivity(AppUpdater.buildInstallIntent(context, apk)) }
                                        .onFailure { showMessage("无法拉起系统安装程序：${it.message}") }
                                }
                            },
                        )
                    },
                    onOpenLogs = { screen = AppScreen.LOGS },
                    onShowMessage = showMessage,
                )
                AppScreen.LOGS -> LogsScreen(logs = logs)
            }
        }
    }

    if (isTablet) {
        Row(modifier = Modifier.fillMaxSize().background(UnbezelColors.canvasBg)) {
            NavigationRail(containerColor = UnbezelColors.cardSurface) {
                MainTab.entries.forEach { tab ->
                    val selected = screen == AppScreen.MAIN && activeTab == tab
                    NavigationRailItem(
                        selected = selected,
                        onClick = {
                            screen = AppScreen.MAIN
                            activeTabIndex = tab.index
                        },
                        icon = { Icon(tab.icon, contentDescription = tab.label) },
                        label = { Text(tab.label, maxLines = 1) },
                        colors = NavigationRailItemDefaults.colors(
                            selectedIconColor = UnbezelColors.cobalt,
                            selectedTextColor = UnbezelColors.cobalt,
                            indicatorColor = UnbezelColors.cobaltSoft,
                        ),
                    )
                }
            }
            Scaffold(
                topBar = topBar,
                snackbarHost = { SnackbarHost(snackbarHostState) },
                containerColor = UnbezelColors.canvasBg,
                modifier = Modifier.weight(1f),
            ) { innerPadding ->
                contentBody(Modifier.fillMaxSize().padding(innerPadding))
            }
        }
    } else {
        Scaffold(
            topBar = topBar,
            snackbarHost = { SnackbarHost(snackbarHostState) },
            containerColor = UnbezelColors.canvasBg,
            bottomBar = {
                if (screen == AppScreen.MAIN) {
                    NavigationBar(containerColor = UnbezelColors.cardSurface) {
                        MainTab.entries.forEach { tab ->
                            val selected = activeTab == tab
                            NavigationBarItem(
                                selected = selected,
                                onClick = { activeTabIndex = tab.index },
                                icon = { Icon(tab.icon, contentDescription = tab.label) },
                                label = { Text(tab.label, maxLines = 1) },
                                colors = NavigationBarItemDefaults.colors(
                                    selectedIconColor = UnbezelColors.cobalt,
                                    selectedTextColor = UnbezelColors.cobalt,
                                    indicatorColor = UnbezelColors.cobaltSoft,
                                ),
                            )
                        }
                    }
                }
            },
        ) { innerPadding ->
            contentBody(Modifier.fillMaxSize().padding(innerPadding))
        }
    }

    // Global incoming Shared Coffee Table invitation dialog (visible from any tab).
    snapshot.table.invitation?.let { invite ->
        AlertDialog(
            onDismissRequest = { MobileActions.tableRespondInvite(invite.token, accept = false) },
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

private fun uploadUriToCoffeeTable(context: Context, uri: Uri, destination: String) = thread {
    val result = runCatching {
        val name = context.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
            ?.use { if (it.moveToFirst()) it.getString(0) else null } ?: "file"
        require(name.isNotBlank() && name !in listOf(".", "..") && !name.contains('/') && !name.contains('\\'))
        val file = File(
            File(File(context.cacheDir, "UnbezelTable"), UUID.randomUUID().toString()).also { it.mkdirs() },
            name,
        )
        requireNotNull(context.contentResolver.openInputStream(uri)).use { input ->
            file.outputStream().use { input.copyTo(it) }
        }
        var thumbW: Int? = null
        var thumbH: Int? = null
        var thumbRgba: String? = null
        val opt = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        BitmapFactory.decodeFile(file.path, opt)
        if (opt.outWidth > 0 && opt.outHeight > 0) {
            opt.inJustDecodeBounds = false
            while (maxOf(opt.outWidth, opt.outHeight) / opt.inSampleSize.coerceAtLeast(1) > 352) {
                opt.inSampleSize = opt.inSampleSize.coerceAtLeast(1) * 2
            }
            BitmapFactory.decodeFile(file.path, opt)?.let { bmp ->
                val scale = minOf(1f, 176f / maxOf(bmp.width, bmp.height))
                val w = (bmp.width * scale).roundToInt().coerceAtLeast(1)
                val h = (bmp.height * scale).roundToInt().coerceAtLeast(1)
                val small = Bitmap.createScaledBitmap(bmp, w, h, true)
                val bytes = ByteBuffer.allocate(w * h * 4)
                small.copy(Bitmap.Config.ARGB_8888, false).copyPixelsToBuffer(bytes)
                thumbW = w
                thumbH = h
                thumbRgba = Base64.encodeToString(bytes.array(), Base64.NO_WRAP)
            }
        }
        StagedTableUpload(file.path, thumbW, thumbH, thumbRgba)
    }
    result.fold(
        onSuccess = { payload ->
            if (destination == UnbezelState.snapshot.value.table.activeCircleId) {
                MobileActions.tablePostFile(
                    circle = destination,
                    path = payload.path,
                    requestId = UUID.randomUUID().toString(),
                    width = payload.width,
                    height = payload.height,
                    rgba = payload.rgba,
                )
            }
        },
        onFailure = { UnbezelState.emitNotice("error", "读取文件失败") },
    )
}

private data class StagedTableUpload(
    val path: String,
    val width: Int?,
    val height: Int?,
    val rgba: String?,
)
