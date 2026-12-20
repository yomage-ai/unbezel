package com.yomage.unbezel

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.graphics.BitmapFactory
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.SystemClock
import android.util.Base64
import androidx.core.app.NotificationCompat
import androidx.core.content.edit
import org.json.JSONObject
import java.io.File
import java.util.Locale
import kotlin.concurrent.thread

/**
 * Foreground Service keeping the Rust QUIC 3-lane runtime, NSD discovery, and clipboard sync alive.
 */
class UnbezelService : Service(), UnbezelCallback {
    companion object {
        const val EXTRA_ROUTE = "personal_route"
        const val ACTION_START_LISTEN = "com.yomage.unbezel.START_LISTEN"
        const val ACTION_CONNECT = "com.yomage.unbezel.CONNECT"
        const val ACTION_RESUME = "com.yomage.unbezel.RESUME"
        const val ACTION_RETRY = "com.yomage.unbezel.RETRY"
        const val ACTION_AUTO = "com.yomage.unbezel.AUTO"
        const val ACTION_FORGET = "com.yomage.unbezel.FORGET"
        const val ACTION_STOP = "com.yomage.unbezel.STOP"
        const val ACTION_SET_ALLOW_AGENT = "com.yomage.unbezel.SET_ALLOW_AGENT"
        const val ACTION_PUSH_CLIPBOARD = "com.yomage.unbezel.PUSH_CLIPBOARD"
        const val ACTION_PULL_CLIPBOARD = "com.yomage.unbezel.PULL_CLIPBOARD"
        const val ACTION_SEND_FILE = "com.yomage.unbezel.SEND_FILE"
        const val ACTION_TAKE_SHELF = "com.yomage.unbezel.TAKE_SHELF"
        const val ACTION_DISMISS_SHELF = "com.yomage.unbezel.DISMISS_SHELF"
        const val ACTION_RESPOND_INBOUND = "com.yomage.unbezel.RESPOND_INBOUND"
        const val ACTION_REFRESH_DISCOVERY = "com.yomage.unbezel.REFRESH_DISCOVERY"
        const val ACTION_REQUEST_REMOTE_SCREENSHOT = "com.yomage.unbezel.REQUEST_REMOTE_SCREENSHOT"
        const val ACTION_REMOTE_CLICK = "com.yomage.unbezel.REMOTE_CLICK"
        const val ACTION_REMOTE_SCROLL = "com.yomage.unbezel.REMOTE_SCROLL"
        const val ACTION_REMOTE_TYPE_TEXT = "com.yomage.unbezel.REMOTE_TYPE_TEXT"

        const val EXTRA_ROLE = "role"
        const val EXTRA_ALLOW_AGENT = "allow_agent"
        const val EXTRA_TARGET = "target"
        const val EXTRA_EXPECTED_FP = "expected_fp"
        const val EXTRA_REMEMBER_TRUST = "remember_trust"
        const val EXTRA_FILE_PATH = "file_path"
        const val EXTRA_PAYLOAD_ID = "payload_id"
        const val EXTRA_REQ_ID = "req_id"
        const val EXTRA_APPROVE = "approve"
        const val EXTRA_MAX_WIDTH = "max_width"
        const val EXTRA_REMOTE_X = "remote_x"
        const val EXTRA_REMOTE_Y = "remote_y"
        const val EXTRA_REMOTE_BUTTON = "remote_button"
        const val EXTRA_REMOTE_COUNT = "remote_count"
        const val EXTRA_REMOTE_DX = "remote_dx"
        const val EXTRA_REMOTE_DY = "remote_dy"
        const val EXTRA_REMOTE_TEXT = "remote_text"

        private const val PREFS_NAME = "unbezel_prefs"
        private const val KEY_TRUSTED_FPS = "trusted_fingerprints"
        private const val CHANNEL_ID = "unbezel_live"
        private const val NOTIF_ID = 1001
        private const val SHELF_TIMEOUT_MS = 60_000L
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var nsdManager: NsdDiscoveryManager? = null
    private var wifiLock: WifiManager.WifiLock? = null
    @Volatile private var initializedRole: String? = null
    @Volatile private var engineGeneration = 0L
    private var lastWrittenClip: String = ""
    @Volatile
    private var lastAccessibilityWarnAtMs: Long = 0L
    private val prefs by lazy { getSharedPreferences(PREFS_NAME, MODE_PRIVATE) }
    private var activeConnectAttemptId = 0L
    private var rememberConnection = false
    private var listening = false
    private var resumeAllowed = true
    private var retryStep = 0
    private var lastTarget = ""
    private val retry = Runnable { restoreComputer(false) }
    private var personalPort = 0
    private var personalProtocol = 0
    private var nearby: List<DiscoveredDesktopPeer>? = null

    private fun advertisePersonal() {
        if (!listening && personalPort > 0) {
            nsdManager?.registerService(deviceId, UnbezelState.fingerprint, personalPort, personalProtocol, tables = true)
        }
    }

    private val discoveryObserver: () -> Unit = {
        val peers = UnbezelState.snapshotPeers()
        if (personalPort > 0 && peers != nearby) {
            nearby = peers
            PersonalDevices.nearby(peers)
        }
        val saved = UnbezelState.computer
        if (!PersonalDevices.history && !PersonalDevices.pairing && saved != null && saved.canRetry && resumeAllowed && !listening &&
            (UnbezelState.mode == "idle" || (UnbezelState.recovering && UnbezelState.mode == "connecting"))) {
            val found = discovered(saved)
            if (found != null && found.addr != lastTarget) restoreComputer(false)
        }
    }

    private fun discovered(saved: SavedComputer) = UnbezelState.snapshotPeers().firstOrNull {
        it.id == saved.id && it.fingerprint.equals(saved.code, ignoreCase = true)
    }

    private fun saveComputer(computer: SavedComputer) {
        computer.save(prefs)
        UnbezelState.computer = computer
        UnbezelState.notifyChanged()
    }

    private fun scheduleRecovery(immediate: Boolean = false) {
        if (PersonalDevices.history || PersonalDevices.pairing) return
        mainHandler.removeCallbacks(retry)
        if (UnbezelState.computer?.canRetry != true || !resumeAllowed || listening ||
            UnbezelState.mode != "idle") return
        val delays = longArrayOf(2000, 5000, 10000, 20000, 30000)
        val delay = if (immediate) 900L else delays[retryStep.coerceAtMost(delays.lastIndex)]
        if (!immediate) retryStep++
        mainHandler.postDelayed(retry, delay)
    }

    private fun restoreComputer(manual: Boolean) {
        if (PersonalDevices.history || PersonalDevices.pairing) return
        val saved = UnbezelState.computer ?: return
        if (listening || saved.identityChanged || (!manual && (!resumeAllowed || !saved.canRetry))) return
        if (UnbezelState.mode != "idle" && !(UnbezelState.recovering && UnbezelState.mode == "connecting")) return
        if (manual) {
            saveComputer(saved.copy(paused = false))
            retryStep = 0
        }
        val addr = discovered(saved)?.addr ?: saved.address
        dial(addr, saved.pin, saved.id, remember = true, automatic = !manual)
    }

    private fun dial(target: String, fp: String, id: String, remember: Boolean, automatic: Boolean) {
        if (PersonalDevices.history || PersonalDevices.pairing) return
        mainHandler.removeCallbacks(retry)
        listening = false
        UnbezelState.recovering = automatic
        resumeAllowed = id.isNotEmpty()
        rememberConnection = remember
        lastTarget = target
        val attempt = ++activeConnectAttemptId
        ensureNativeInit(if (prefs.getBoolean("control_role", true)) "control" else "pocket")
        val response = JSONObject(UnbezelNative.nativeConnect(target, "top",
            prefs.getBoolean("allow_agent", false), fp, id, attempt))
        if (response.optBoolean("ok")) {
            UnbezelState.mode = "connecting"
            UnbezelState.notifyChanged()
        } else {
            UnbezelState.mode = "idle"
            UnbezelState.recovering = false
            if (!automatic) UnbezelState.emitNotice("error", response.optString("error"))
            scheduleRecovery()
            UnbezelState.notifyChanged()
        }
    }

    private val shelfTimeouts = HashMap<Long, Runnable>()
    private val deviceId: String by lazy {
        val raw = (Build.MODEL ?: "android").lowercase(Locale.US).replace(Regex("[^a-z0-9]+"), "-")
        // Retain the advertised ID of existing installations. New phones of the
        // same model must be able to discover one another.
        prefs.getString("installation_id", null) ?: run {
            val downloads = getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: filesDir
            val base = "android-${raw.take(12).trim('-')}"
            val id = if (File(downloads, "unbezel-identity.json").exists()) base
                else "$base-${java.util.UUID.randomUUID().toString().take(6)}"
            prefs.edit { putString("installation_id", id) }
            id
        }
    }

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
        val text = readLocalClipboardText()
        val echo = text == lastWrittenClip
        lastWrittenClip = ""
        if (!echo && text.isNotEmpty() && PersonalDevices.connected) {
            UnbezelNative.nativePushClipboard(text)
        }
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        UnbezelState.computer = SavedComputer.load(prefs)?.takeIf {
            it.code in prefs.getStringSet(KEY_TRUSTED_FPS, emptySet()).orEmpty()
        }
        UnbezelState.addListener(discoveryObserver)
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.addPrimaryClipChangedListener(clipListener)
        nsdManager = NsdDiscoveryManager(this, deviceId).apply { startDiscovery() }
        try {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            } else {
                @Suppress("DEPRECATION")
                WifiManager.WIFI_MODE_FULL_HIGH_PERF
            }
            wifiLock = wm.createWifiLock(mode, "unbezel-low-latency").apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Throwable) {
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        startForegroundCompat(buildNotificationText(), UnbezelState.mode != "idle")
        val role = intent?.getStringExtra(EXTRA_ROLE) ?: if (prefs.getBoolean("control_role", true)) "control" else "pocket"
        val allowAgent = intent?.getBooleanExtra(EXTRA_ALLOW_AGENT, false) ?: false

        if (initializedRole == null || intent?.action == null) ensureNativeInit(role)
        if (initializedRole == null) return START_STICKY
        if (PersonalDevices.history && intent?.action in setOf(
                ACTION_START_LISTEN, ACTION_AUTO, ACTION_RETRY, ACTION_CONNECT, ACTION_FORGET,
                ACTION_RESPOND_INBOUND, ACTION_STOP)) return START_STICKY
        val target = intent?.getStringExtra(EXTRA_ROUTE)
        if (PersonalDevices.history && intent?.action in setOf(ACTION_REQUEST_REMOTE_SCREENSHOT,
                ACTION_REMOTE_CLICK, ACTION_REMOTE_SCROLL, ACTION_REMOTE_TYPE_TEXT) &&
            (target == null || target != PersonalDevices.viewTarget)) return START_STICKY
        when (intent?.action) {
            null, ACTION_RESUME -> {
                PersonalDevices.command("refresh")
                if (UnbezelState.mode == "connected") UnbezelNative.nativeCheckConnection()
                else scheduleRecovery(immediate = true)
            }
            ACTION_RETRY -> restoreComputer(true)
            ACTION_AUTO -> UnbezelState.computer?.let { saved ->
                val enabled = !saved.automatic
                saveComputer(saved.copy(automatic = enabled, paused = false))
                resumeAllowed = enabled
                if (!enabled && UnbezelState.recovering && UnbezelState.mode == "connecting") {
                    ++activeConnectAttemptId
                    UnbezelNative.nativeStop()
                    UnbezelState.mode = "idle"
                    UnbezelState.recovering = false
                    refreshNotification()
                }
                scheduleRecovery(immediate = true)
            }
            ACTION_START_LISTEN -> {
                mainHandler.removeCallbacks(retry)
                ++activeConnectAttemptId
                UnbezelState.recovering = false
                listening = true
                resumeAllowed = false
                ensureNativeInit(role)
                val trustedCsv = getTrustedFingerprintsCsv()
                val raw = UnbezelNative.nativeStartListen(0, "top", allowAgent, trustedCsv)
                val obj = JSONObject(raw)
                if (obj.optBoolean("ok")) {
                    val port = obj.optInt("port", 0)
                    val fp = obj.optString("fingerprint", "")
                    val addr = obj.optString("addr", "")
                    UnbezelState.listenAddr = addr
                    UnbezelState.fingerprint = fp
                    if (port > 0) nsdManager?.registerService(deviceId, fp, port)
                    UnbezelState.emitNotice("ok", "已开启监听：$addr")
                    refreshNotification()
                } else {
                    val err = obj.optString("error")
                    listening = false
                    resumeAllowed = true
                    scheduleRecovery()
                    UnbezelState.appendLog("error", "启动监听失败: $err")
                    UnbezelState.emitNotice("error", "启动监听失败：$err")
                }
            }
            ACTION_CONNECT -> {
                val rawTarget = intent.getStringExtra(EXTRA_TARGET) ?: ""
                val isPairingUri = rawTarget.trim().startsWith("unbezel://", ignoreCase = true)
                val (target, uriFp) = parseTargetUri(rawTarget)
                val expectedFp = intent.getStringExtra(EXTRA_EXPECTED_FP)
                    ?.trim()
                    ?.ifEmpty { null }
                    ?: uriFp
                val rememberTrust = intent.getBooleanExtra(EXTRA_REMEMBER_TRUST, false)

                if (isPairingUri && expectedFp.isNullOrEmpty()) {
                    UnbezelState.emitNotice("error", "配对链接缺少配对码（fp），已拒绝未校验连接")
                    return START_STICKY
                }
                if (rememberTrust && expectedFp.isNullOrEmpty()) {
                    UnbezelState.emitNotice("error", "缺少预期配对码，无法直接保存信任")
                    return START_STICKY
                }

                val saved = UnbezelState.computer
                val known = saved != null && (saved.code.equals(expectedFp, true) ||
                    (expectedFp.isNullOrBlank() && saved.address == target))
                if (known) {
                    if (saved.identityChanged) {
                        UnbezelState.emitNotice("error", "设备身份已变化，请取消配对后重新核对")
                        return START_STICKY
                    }
                    dial(target, saved.pin, saved.id, remember = true, automatic = false)
                } else {
                    val trusted = expectedFp?.uppercase(Locale.US) in
                        prefs.getStringSet(KEY_TRUSTED_FPS, emptySet()).orEmpty()
                    dial(target, expectedFp.orEmpty(), "", rememberTrust || trusted, automatic = false)
                }
            }
            ACTION_RESPOND_INBOUND -> {
                val reqId = intent.getLongExtra(EXTRA_REQ_ID, -1L)
                val approve = intent.getBooleanExtra(EXTRA_APPROVE, false)
                val remember = intent.getBooleanExtra(EXTRA_REMEMBER_TRUST, false)
                val cur = UnbezelState.pendingInbound
                if (reqId >= 0L && cur != null && cur.reqId == reqId) {
                    if (approve && remember && cur.fingerprint.isNotEmpty()) {
                        persistTrustedFingerprint(cur.fingerprint)
                    }
                    UnbezelNative.nativeRespondInbound(reqId, approve, remember)
                    UnbezelState.pendingInbound = null
                    UnbezelState.notifyChanged()
                    refreshNotification()
                }
            }
            ACTION_STOP, ACTION_FORGET -> {
                mainHandler.removeCallbacks(retry)
                UnbezelState.computer?.let { saved ->
                    if (intent.action == ACTION_FORGET) {
                        val trusted = prefs.getStringSet(KEY_TRUSTED_FPS, emptySet()).orEmpty()
                        prefs.edit().remove(SavedComputer.KEY).remove("last_target")
                            .putStringSet(KEY_TRUSTED_FPS, trusted - saved.code).apply()
                        UnbezelState.computer = null
                    } else if (resumeAllowed) saveComputer(saved.copy(paused = true))
                }
                resumeAllowed = false
                UnbezelState.recovering = false
                listening = false
                ++activeConnectAttemptId
                cancelAllShelfTimeouts()
                advertisePersonal()
                UnbezelNative.nativeStop()
                UnbezelAccessibilityService.instance?.hideCursor()
                UnbezelState.mode = "idle"
                UnbezelState.peerLabel = ""
                UnbezelState.peerName = ""
                UnbezelState.peerPlatform = ""
                UnbezelState.peerId = ""
                UnbezelState.connectionHint = ""
                UnbezelState.clearRemotePreview()
                mainHandler.post { MobileBoard.legacy.clear() }
                UnbezelState.listenAddr = ""
                UnbezelState.rttMs = null
                UnbezelState.pendingInbound = null
                UnbezelState.clearParkedShelf()
                UnbezelState.notifyChanged()
                UnbezelState.emitNotice("info", "已断开连接并停止监听")
                refreshNotification()
            }
            ACTION_SET_ALLOW_AGENT -> {
                ensureNativeInit(role)
                UnbezelNative.nativeSetAllowAgent(allowAgent)
            }
            ACTION_PUSH_CLIPBOARD -> {
                if (!PersonalDevices.connected) {
                    UnbezelState.emitNotice("warn", "请先连接电脑后再推送剪贴板")
                    return START_STICKY
                }
                val text = readLocalClipboardText()
                if (text.isNotEmpty()) {
                    UnbezelNative.nativePushClipboard(text)
                    UnbezelState.clipboardStatus = "已共享到在线设备（${text.length} 字）"
                    UnbezelState.appendLog("ok", "已推送本机剪贴板（${text.length} 字）")
                    UnbezelState.emitNotice("ok", "已共享到在线设备（${text.length} 字）")
                    UnbezelState.notifyChanged()
                } else {
                    UnbezelState.clipboardStatus = "本机剪贴板为空（仅支持文本）"
                    UnbezelState.appendLog("warn", "当前 Android 剪贴板为空")
                    UnbezelState.emitNotice("warn", "当前手机剪贴板为空")
                    UnbezelState.notifyChanged()
                }
            }
            ACTION_PULL_CLIPBOARD -> {
                if (PersonalDevices.history) {
                    PersonalDevices.clipboard?.let { PersonalDevices.command("paste", "token" to it) }
                    return START_STICKY
                }
                if (UnbezelState.mode != "connected") {
                    UnbezelState.emitNotice("warn", "请先连接电脑后再拉取剪贴板")
                    return START_STICKY
                }
                UnbezelNative.nativeRequestRemotePaste()
                UnbezelState.clipboardStatus = "正在从电脑复制…"
                UnbezelState.appendLog("info", "已请求拉取桌面端剪贴板...")
                UnbezelState.emitNotice("info", "正在从电脑复制剪贴板...")
                UnbezelState.notifyChanged()
            }
            ACTION_SEND_FILE -> {
                if (PersonalDevices.history) {
                    val path = intent.getStringExtra(EXTRA_FILE_PATH)
                    if (target != null && target == PersonalDevices.fileTarget && path != null) {
                        PersonalDevices.command("file", "target" to target, "path" to path)
                    } else UnbezelState.emitNotice("error", "接收设备已变更，文件未发送")
                    return START_STICKY
                }
                if (UnbezelState.mode != "connected") {
                    UnbezelState.emitNotice("warn", "请先连接电脑后再发送文件")
                    return START_STICKY
                }
                val path = intent.getStringExtra(EXTRA_FILE_PATH) ?: ""
                if (path.isNotEmpty()) {
                    val fileName = File(path).name
                    UnbezelNative.nativeSendFile(path)
                    UnbezelState.appendLog("info", "已发送文件至中转架: $fileName")
                    UnbezelState.emitNotice("ok", "已将「$fileName」发往电脑，请在电脑端点击接收")
                }
            }
            ACTION_TAKE_SHELF -> {
                val payloadId = intent.getLongExtra(EXTRA_PAYLOAD_ID, -1L)
                if (payloadId >= 0L) {
                    val cur = UnbezelState.snapshotParkedShelf().find { it.payloadId == payloadId }
                    if (cur?.expired == true) {
                        UnbezelState.emitNotice("warn", "发送方此前已断开，请让对方重新发送")
                        return START_STICKY
                    }
                    if (!PersonalDevices.connected) {
                        UnbezelState.expireParkedShelf("发送方已断开，请让对方重新发送")
                        UnbezelState.emitNotice("error", "当前未连接电脑，无法接收文件")
                        return START_STICKY
                    }
                    UnbezelState.markParkedReceiving(payloadId)
                    scheduleShelfTimeout(payloadId)
                    if (PersonalDevices.history) PersonalDevices.command("take", "token" to payloadId)
                    else UnbezelNative.nativeTakeShelfItem(payloadId)
                    UnbezelState.emitNotice("info", "开始接收文件...")
                }
            }
            ACTION_DISMISS_SHELF -> {
                val payloadId = intent.getLongExtra(EXTRA_PAYLOAD_ID, -1L)
                if (payloadId >= 0L) {
                    cancelShelfTimeout(payloadId)
                    UnbezelState.removeParkedShelf(payloadId)
                }
            }
            ACTION_REFRESH_DISCOVERY -> {
                ensureNativeInit(role)
                UnbezelState.lanIp = UnbezelNative.nativeDetectLanIp().ifBlank { UnbezelState.lanIp }
                nsdManager?.stopAll()
                nsdManager = NsdDiscoveryManager(this, deviceId).apply { startDiscovery() }
                advertisePersonal()
                PersonalDevices.command("refresh")
                UnbezelState.notifyChanged()
            }
            ACTION_REQUEST_REMOTE_SCREENSHOT -> {
                if (PersonalDevices.history && target != null) {
                    UnbezelState.remoteError = null
                    UnbezelState.isLoadingScreenshot = PersonalDevices.command("screen", "target" to target,
                        "request" to ++PersonalDevices.screenRequest)
                    UnbezelState.notifyChanged()
                    return START_STICKY
                }
                if (UnbezelState.mode != "connected") {
                    UnbezelState.remoteError = "请先连接到 Mac 或 Windows"
                    UnbezelState.isLoadingScreenshot = false
                    UnbezelState.notifyChanged()
                    return START_STICKY
                }
                val maxWidth = intent.getIntExtra(EXTRA_MAX_WIDTH, 1280)
                UnbezelState.isLoadingScreenshot = true
                UnbezelState.remoteError = null
                UnbezelState.notifyChanged()
                val res = JSONObject(UnbezelNative.nativeRequestRemoteScreenshot(maxWidth))
                if (!res.optBoolean("ok")) {
                    UnbezelState.isLoadingScreenshot = false
                    UnbezelState.remoteError = res.optString("error", "截图请求失败")
                    UnbezelState.notifyChanged()
                }
            }
            ACTION_REMOTE_CLICK -> {
                if (!PersonalDevices.viewOnly && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                    val x = intent.getFloatExtra(EXTRA_REMOTE_X, 0f)
                    val y = intent.getFloatExtra(EXTRA_REMOTE_Y, 0f)
                    val button = intent.getIntExtra(EXTRA_REMOTE_BUTTON, 0)
                    val count = intent.getIntExtra(EXTRA_REMOTE_COUNT, 1)
                    if (PersonalDevices.history && target != null) {
                        PersonalDevices.command("click", "target" to target, "x" to x, "y" to y, "button" to button, "count" to count)
                    } else UnbezelNative.nativeRemoteClick(x, y, button, count)
                }
            }
            ACTION_REMOTE_SCROLL -> {
                if (!PersonalDevices.viewOnly && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                    val dx = intent.getFloatExtra(EXTRA_REMOTE_DX, 0f)
                    val dy = intent.getFloatExtra(EXTRA_REMOTE_DY, 0f)
                    if (PersonalDevices.history && target != null) {
                        PersonalDevices.command("scroll", "target" to target, "dx" to dx, "dy" to dy)
                    } else UnbezelNative.nativeRemoteScroll(dx, dy)
                }
            }
            ACTION_REMOTE_TYPE_TEXT -> {
                if (!PersonalDevices.viewOnly && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                    val text = intent.getStringExtra(EXTRA_REMOTE_TEXT).orEmpty()
                    if (text.isNotEmpty()) {
                        if (PersonalDevices.history && target != null) {
                            PersonalDevices.command("text", "target" to target, "text" to text)
                        } else UnbezelNative.nativeRemoteTypeText(text)
                        UnbezelState.appendLog("info", "已发送文本输入（${text.length} 字）")
                    }
                }
            }
            else -> ensureNativeInit(role)
        }
        return START_STICKY
    }

    override fun onDestroy() {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.removePrimaryClipChangedListener(clipListener)
        try {
            wifiLock?.takeIf { it.isHeld }?.release()
        } catch (_: Throwable) {
        }
        wifiLock = null
        UnbezelState.recovering = false
        UnbezelState.removeListener(discoveryObserver)
        mainHandler.removeCallbacks(retry)
        ++activeConnectAttemptId
        listening = false
        UnbezelState.mode = "idle"
        nsdManager?.stopAll()
        shutdownEngine()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun parseTargetUri(raw: String): Pair<String, String?> {
        val trimmed = raw.trim()
        if (trimmed.startsWith("unbezel://", ignoreCase = true)) {
            val uri = android.net.Uri.parse(trimmed)
            val host = uri.host.orEmpty()
            val port = uri.port
            val addr = if (host.isNotEmpty() && port > 0) {
                "$host:$port"
            } else {
                trimmed.substring("unbezel://".length).substringBefore('?').substringBefore('/').trim()
            }
            val fp = uri.getQueryParameter("fp")?.trim()?.ifEmpty { null }
            return Pair(addr, fp)
        }
        return Pair(trimmed, null)
    }

    private fun scheduleShelfTimeout(payloadId: Long) {
        mainHandler.post {
            shelfTimeouts.remove(payloadId)?.let { mainHandler.removeCallbacks(it) }
            val r = Runnable {
                shelfTimeouts.remove(payloadId)
                UnbezelState.markParkedFailed(payloadId, "接收超时，请检查连接后点击重试")
                UnbezelState.emitNotice("error", "文件接收超时，请在列表中点击重试")
            }
            shelfTimeouts[payloadId] = r
            mainHandler.postDelayed(r, SHELF_TIMEOUT_MS)
        }
    }

    private fun cancelShelfTimeout(payloadId: Long) {
        mainHandler.post {
            shelfTimeouts.remove(payloadId)?.let { mainHandler.removeCallbacks(it) }
        }
    }

    private fun cancelAllShelfTimeouts() {
        mainHandler.post {
            for (r in shelfTimeouts.values) mainHandler.removeCallbacks(r)
            shelfTimeouts.clear()
        }
    }

    private fun getTrustedFingerprintsCsv(): String {
        val set = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
            .getStringSet(KEY_TRUSTED_FPS, emptySet()) ?: emptySet()
        return set.joinToString(",")
    }

    private fun persistTrustedFingerprint(fp: String) {
        val clean = fp.trim().uppercase(Locale.US)
        if (clean.isEmpty()) return
        val prefs = getSharedPreferences(PREFS_NAME, MODE_PRIVATE)
        val updated = HashSet(prefs.getStringSet(KEY_TRUSTED_FPS, emptySet()) ?: emptySet())
        if (updated.add(clean)) {
            prefs.edit().putStringSet(KEY_TRUSTED_FPS, updated).apply()
        }
    }

    private fun shutdownEngine() {
        initializedRole = null
        personalPort = 0
        AppUpdater.removeListener(updateReporter)
        lastUpdateReport = null
        cancelAllShelfTimeouts()
        UnbezelNative.nativeShutdown()
        ++engineGeneration
        UnbezelAccessibilityService.instance?.hideCursor()
        PersonalDevices.stop()
    }

    private fun ensureNativeInit(role: String) {
        if (initializedRole == role) return
        if (initializedRole != null) {
            if (UnbezelState.mode != "idle" || PersonalDevices.pairing || PersonalDevices.pending != null) return
            // The role is advertised in the signed connection's Hello. Reopen
            // this device's sessions so peers learn its new input capability.
            nsdManager?.unregisterService()
            shutdownEngine()
        }
        val dm = resources.displayMetrics
        val widthPx = dm.widthPixels.coerceAtLeast(1)
        val heightPx = dm.heightPixels.coerceAtLeast(1)
        val physWMm = if (dm.xdpi > 40f) (widthPx / dm.xdpi) * 25.4f else 70f
        val physHMm = if (dm.ydpi > 40f) (heightPx / dm.ydpi) * 25.4f else 150f
        val inboxDir = File(
            getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: filesDir,
            "Unbezel"
        ).apply { mkdirs() }

        val raw = UnbezelNative.nativeInit(
            deviceId = deviceId,
            widthPx = widthPx,
            heightPx = heightPx,
            physWMm = physWMm,
            physHMm = physHMm,
            scaleFactor = dm.density,
            role = role,
            inboxDir = inboxDir.absolutePath,
            callback = this
        )
        val obj = JSONObject(raw)
        if (obj.optBoolean("ok")) {
            initializedRole = role
            UnbezelState.localDeviceId = deviceId
            UnbezelState.localDeviceName = Build.MODEL.orEmpty().ifBlank { "Android" }
            UnbezelState.displaySummary = "${widthPx}×${heightPx}px · ${physWMm.toInt()}×${physHMm.toInt()}mm"
            UnbezelState.lanIp = UnbezelNative.nativeDetectLanIp().ifBlank { "未检测到局域网 IP" }
            UnbezelState.fingerprint = obj.optString("fingerprint", "")
            val info = obj.getJSONObject("personal")
            PersonalDevices.history = info.getBoolean("history")
            personalPort = info.getInt("port")
            AppUpdater.addListener(updateReporter)
            personalProtocol = info.getInt("protocol")
            nearby = null
            UnbezelNative.nativeSetAllowAgent(prefs.getBoolean("allow_agent", false))
            advertisePersonal()
            UnbezelState.notifyChanged()
        } else {
            UnbezelState.emitNotice("error", "无法读取本机身份或启动服务，请检查存储和网络")
            UnbezelState.appendLog("error", "原生引擎初始化失败: ${obj.optString("error")}")
        }
    }

    private fun readLocalClipboardText(): String {
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val clip = cm.primaryClip ?: return ""
        if (clip.itemCount == 0) return ""
        return clip.getItemAt(0).coerceToText(this)?.toString() ?: ""
    }

    private fun createNotificationChannel() {
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Unbezel 跨屏连接",
            NotificationManager.IMPORTANCE_LOW
        )
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(channel)
    }

    private fun buildNotificationText(): String {
        PersonalDevices.pending?.let { return "「${it.name}」请求加入我的设备，请核对配对码" }
        if (PersonalDevices.history) return PersonalDevices.count
        val pending = UnbezelState.pendingInbound
        if (pending != null) {
            return "新设备「${pending.deviceId}」请求接入，请点击核对"
        }
        return when (UnbezelState.mode) {
            "connected" -> {
                val rtt = UnbezelState.rttMs?.let { String.format(Locale.US, " · %.1fms", it) } ?: ""
                "已连接 ${UnbezelState.peerLabel}$rtt"
            }
            "listening" -> "正在监听 ${UnbezelState.listenAddr}，等待电脑连接"
            "connecting" -> "正在连接桌面设备..."
            else -> "后台待命中，点此打开 Unbezel"
        }
    }

    private fun buildNotification(text: String, showStopAction: Boolean): Notification {
        val pending = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Unbezel")
            .setContentText(text)
            .setSmallIcon(R.mipmap.unbezel)
            .setContentIntent(pending)
            .setOngoing(true)

        if (showStopAction) {
            val stopIntent = Intent(this, UnbezelService::class.java).apply {
                action = ACTION_STOP
            }
            val stopPending = PendingIntent.getService(
                this,
                1,
                stopIntent,
                PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
            )
            builder.addAction(0, "断开连接", stopPending)
        }
        return builder.build()
    }

    private fun startForegroundCompat(text: String, showStopAction: Boolean) {
        val notif = buildNotification(text, showStopAction)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } else {
            startForeground(NOTIF_ID, notif)
        }
    }

    private fun refreshNotification() {
        mainHandler.post {
            try {
                val nm = getSystemService(NotificationManager::class.java)
                nm.notify(NOTIF_ID, buildNotification(buildNotificationText(), UnbezelState.mode != "idle"))
            } catch (_: Throwable) {
            }
        }
    }

    // --- UnbezelCallback invoked from Rust JNI threads ---

    override fun onMobileTable(json: String) {
        mainHandler.post {
            if (UnbezelState.mode == "connected") MobileBoard.legacy.applyEvent(JSONObject(json))
        }
    }

    override fun onStateJson(json: String) {
        val generation = engineGeneration
        mainHandler.post {
            if (initializedRole != null && generation == engineGeneration) applyConnectionState(json)
        }
    }

    private var lastUpdateReport: String? = null
    private val updateReporter: (AppUpdateState) -> Unit = { state ->
        if (personalPort > 0 && state === AppUpdater.state) {
            val stage = when (state) {
                AppUpdateState.Idle -> "idle"
                AppUpdateState.Checking -> "checking"
                is AppUpdateState.UpToDate -> "up_to_date"
                is AppUpdateState.Available, is AppUpdateState.ReadyToInstall -> "available"
                is AppUpdateState.Downloading -> "downloading"
                is AppUpdateState.Failed -> "failed"
            }
            val next = when (state) {
                is AppUpdateState.Available -> state.release.version
                is AppUpdateState.ReadyToInstall -> state.release.version
                else -> null
            }
            val key = "$stage/${AppUpdater.reportedAt}/$next"
            if (key != lastUpdateReport) {
                val info = JSONObject().put("current", AppUpdater.currentAppVersion(this).trimStart('v', 'V'))
                    .put("stage", stage).put("channel", AppUpdater.channel).put("at_ms", AppUpdater.reportedAt)
                    .put("available", next ?: JSONObject.NULL).put("installable", false)
                if (PersonalDevices.command("report_update", "info" to info)) lastUpdateReport = key
            }
        }
    }

    private fun handlePersonal(obj: JSONObject) {
        when (obj.getString("event")) {
            "table" -> {
                val payload = obj.getJSONObject("payload")
                if (payload.optString("event") == "staged") {
                    val file = java.io.File(payload.getString("path"))
                    val dir = file.parentFile
                    if (dir != null && dir.parentFile == java.io.File(cacheDir, "UnbezelTable") &&
                        runCatching { java.util.UUID.fromString(dir.name) }.isSuccess) {
                        file.delete()
                        dir.delete()
                    }
                } else {
                    MobileBoard.local.applyEvent(payload)
                    if (payload.optString("event") == "saved") {
                        val paths = payload.getJSONArray("paths")
                        val hashes = payload.optJSONArray("hashes")
                        for (index in 0 until paths.length()) {
                            val file = File(paths.getString(index))
                            val hash = hashes?.getString(index) ?: payload.getString("hash")
                            UnbezelState.addReceivedFile(file.name, file.path, file.length(), hash)
                        }
                    }
                }
            }
            "check_update" -> AppUpdater.checkForUpdates(this, manual = false)
            "roster" -> {
                val migrating = !PersonalDevices.history && obj.getBoolean("history")
                if (migrating || obj.getBoolean("pairing")) {
                    mainHandler.removeCallbacks(retry)
                    ++activeConnectAttemptId
                    UnbezelState.mode = "idle"
                    UnbezelState.recovering = false
                    UnbezelState.peerId = ""
                    UnbezelState.peerName = ""
                    UnbezelState.pendingInbound = null
                    if (listening) {
                        listening = false
                        advertisePersonal()
                    }
                    if (!PersonalDevices.history) {
                        cancelAllShelfTimeouts()
                        UnbezelState.clearRemotePreview()
                        UnbezelState.clearParkedShelf()
                        MobileBoard.legacy.clear()
                    }
                }
                PersonalDevices.applyRoster(obj)
                refreshNotification()
                UnbezelState.notifyChanged()
            }
            "offer" -> {
                val token = obj.getLong("token")
                PersonalDevices.offers[token] = obj.getString("route")
                onShelfParked(token, obj.getString("source"), obj.getString("name"), obj.getLong("bytes"), obj.getInt("count"))
            }
            "file" -> onFileReceived(obj.optLong("token", -1), obj.getString("name"), obj.getString("path"),
                obj.getLong("bytes"), obj.getString("hash"))
            "screen" -> if (PersonalDevices.isCurrentScreen(obj)) onRemoteScreenshotJson(obj.toString())
            "input" -> if (obj.optString("route") == PersonalDevices.viewTarget) onRemoteActionResultJson(obj.toString())
            "sent" -> if (obj.optBoolean("ok")) UnbezelState.emitNotice("ok", "文件已发出，等待对方接收")
                else UnbezelState.emitNotice("error", obj.optString("message"))
            "error" -> UnbezelState.emitNotice("error", obj.getString("message"))
        }
    }

    private fun applyConnectionState(json: String) {
        try {
            val prevMode = UnbezelState.mode
            val obj = JSONObject(json)
            if (obj.optString("type") == "personal") {
                handlePersonal(obj)
                return
            }
            if (PersonalDevices.history) return
            val newMode = obj.optString("mode", "idle")
            val attemptId = obj.optLong("attempt_id", 0L)
            if (attemptId == 0L && !listening) return
            if (attemptId != 0L && attemptId != activeConnectAttemptId) return
            UnbezelState.mode = newMode
            if (obj.has("listen_addr")) {
                UnbezelState.listenAddr = obj.optString("listen_addr", "")
            }
            val peerObj = obj.optJSONObject("peer")
            UnbezelState.peerId = peerObj?.optString("id").orEmpty()
            if (prevMode == "connected" && newMode != "connected") {
                mainHandler.post { MobileBoard.legacy.clear() }
                UnbezelState.clearRemotePreview()
            }
            if (peerObj != null) {
                val name = peerTitle(peerObj.optString("name").ifBlank { UnbezelState.peerId })
                val plat = peerObj.optString("platform").let { if (it.equals("macos", ignoreCase = true)) "macOS" else it }
                UnbezelState.peerName = name
                UnbezelState.peerPlatform = plat
                UnbezelState.peerLabel = "$name ($plat)"
            } else {
                UnbezelState.peerName = ""
                UnbezelState.peerPlatform = ""
                UnbezelState.peerLabel = ""
            }
            UnbezelState.rttMs = if (obj.has("rtt_ms")) obj.optDouble("rtt_ms") else null
            if (newMode == "connected" && prevMode != "connected") {
                retryStep = 0
                UnbezelState.recovering = false
                UnbezelState.connectionHint = ""
                val pin = obj.optString("peer_pin")
                if (attemptId > 0L && rememberConnection && pin.length == 64 && UnbezelState.peerId.isNotBlank()) {
                    val old = UnbezelState.computer?.takeIf { it.pin == pin }
                    val saved = SavedComputer(
                        id = UnbezelState.peerId,
                        name = UnbezelState.peerName.ifBlank { UnbezelState.peerId },
                        address = obj.getString("target"),
                        pin = pin,
                        platform = UnbezelState.peerPlatform.ifBlank { "Desktop" },
                        automatic = old?.automatic ?: true
                    )
                    persistTrustedFingerprint(saved.code)
                    resumeAllowed = true
                    saveComputer(saved)
                }
            } else if (newMode == "idle") {
                if (attemptId == 0L) listening = false
                if (obj.optBoolean("mismatch") && resumeAllowed) {
                    UnbezelState.computer?.let { saveComputer(it.copy(identityChanged = true)) }
                    UnbezelState.connectionHint = "设备身份已变化。请核对配对码，取消配对后重新连接。"
                }
                if (!UnbezelState.recovering && obj.has("error")) {
                    val err = obj.optString("error")
                    if (err.isNotBlank()) {
                        UnbezelState.connectionHint = err
                        UnbezelState.emitNotice("error", err)
                    }
                }
                UnbezelState.recovering = false
                scheduleRecovery()
                cancelAllShelfTimeouts()
                UnbezelState.expireParkedShelf("连接已断开，请让发送方重新发送")
            }
            if (prevMode != "connected" && newMode == "connected" && UnbezelState.peerLabel.isNotEmpty()) {
                UnbezelState.emitNotice("ok", "已连接 ${UnbezelState.peerLabel}")
            }
            UnbezelState.notifyChanged()
            refreshNotification()
        } catch (_: Throwable) {
        }
    }

    override fun onLog(level: String, message: String) {
        UnbezelState.appendLog(level, message)
        if (level == "error") {
            UnbezelState.emitNotice("error", message)
        }
        if ((level == "warn" || level == "error") &&
            (message.contains("bulk", ignoreCase = true) || message.contains("shelf", ignoreCase = true))
        ) {
            UnbezelState.markReceivingFailed(message)
        }
    }

    override fun onPointerMove(xPx: Float, yPx: Float, visible: Boolean) {
        if (initializedRole != "control") return
        val acc = UnbezelAccessibilityService.instance
        if (acc != null) {
            acc.movePointer(xPx, yPx, visible)
            return
        }
        if (visible) {
            val now = SystemClock.elapsedRealtime()
            if (now - lastAccessibilityWarnAtMs >= 15_000L) {
                lastAccessibilityWarnAtMs = now
                UnbezelState.appendLog("warn", "收到电脑跨屏鼠标，但无障碍服务未开启，无法显示光标")
                UnbezelState.emitNotice("warn", "无障碍服务未开启，跨屏鼠标无法显示，请前往无障碍设置开启 Unbezel")
            }
        }
    }

    override fun onMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean) {
        if (initializedRole != "control") return
        UnbezelAccessibilityService.instance?.handleMouseButton(xPx, yPx, button, down)
    }

    override fun onScroll(xPx: Float, yPx: Float, dx: Float, dy: Float) {
        if (initializedRole != "control") return
        UnbezelAccessibilityService.instance?.handleScroll(xPx, yPx, dx, dy)
    }

    override fun onKey(keyName: String, down: Boolean) {
        if (initializedRole != "control") return
        UnbezelAccessibilityService.instance?.handleKey(keyName, down)
    }

    override fun onTypeText(text: String) {
        if (initializedRole != "control") return
        UnbezelAccessibilityService.instance?.handleTypeText(text)
    }

    override fun onClipboardWrite(text: String) {
        mainHandler.post {
            lastWrittenClip = text
            UnbezelState.lastRemoteClipboard = text
            UnbezelState.clipboardStatus = "已写入本机剪贴板（${text.length} 字）"
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText("Unbezel", text))
            UnbezelState.emitNotice("ok", "已写入本机剪贴板（${text.length} 字）")
            UnbezelState.notifyChanged()
        }
    }

    override fun onRemoteScreenshotJson(json: String) {
        thread {
            runCatching {
                val obj = JSONObject(json)
                val ok = obj.optBoolean("ok", false)
                if (ok) {
                    val b64 = obj.optString("png_base64", "")
                    val bytes = Base64.decode(b64, Base64.DEFAULT)
                    val bmp = BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                    val lw = obj.optDouble("logical_width", bmp?.width?.toDouble() ?: 0.0).toFloat()
                    val lh = obj.optDouble("logical_height", bmp?.height?.toDouble() ?: 0.0).toFloat()
                    mainHandler.post {
                        if (!PersonalDevices.isCurrentScreen(obj)) return@post
                        UnbezelState.isLoadingScreenshot = false
                        if (bmp != null) {
                            UnbezelState.remoteScreenshot = bmp
                            UnbezelState.remoteLogicalWidth = lw
                            UnbezelState.remoteLogicalHeight = lh
                            UnbezelState.remoteError = null
                        } else {
                            UnbezelState.remoteError = "解码远端画面失败"
                        }
                        UnbezelState.notifyChanged()
                    }
                } else {
                    val err = obj.optString("error", "对端未开启允许远端截屏或获取失败")
                    mainHandler.post {
                        if (!PersonalDevices.isCurrentScreen(obj)) return@post
                        UnbezelState.isLoadingScreenshot = false
                        UnbezelState.remoteScreenshot = null
                        UnbezelState.remoteError = err
                        UnbezelState.notifyChanged()
                    }
                }
            }.onFailure { t ->
                mainHandler.post {
                    val failed = runCatching { JSONObject(json) }.getOrNull()
                    if (failed != null && !PersonalDevices.isCurrentScreen(failed)) return@post
                    UnbezelState.isLoadingScreenshot = false
                    UnbezelState.remoteError = t.message ?: "处理远端画面失败"
                    UnbezelState.notifyChanged()
                }
            }
        }
    }

    override fun onRemoteActionResultJson(json: String) {
        mainHandler.post {
            runCatching {
                val obj = JSONObject(json)
                val ok = obj.optBoolean("ok", false)
                if (PersonalDevices.history && obj.optString("route") != PersonalDevices.viewTarget) return@post
                if (!ok) {
                    val err = obj.optString("error", "")
                    if (err.isNotBlank()) {
                        UnbezelState.remoteError = err
                        UnbezelState.appendLog("warn", "远端操控被拒绝或失败: $err")
                        UnbezelState.notifyChanged()
                    }
                }
            }
        }
    }

    override fun onFocusLost() {
        UnbezelAccessibilityService.instance?.hideCursor()
    }

    override fun onScreenshotRequest(requestId: Long, maxWidth: Int) {
        val acc = UnbezelAccessibilityService.instance
        if (acc == null) {
            UnbezelNative.nativeCompleteScreenshot(
                requestId,
                null,
                0,
                0,
                "请先在 Android 系统设置中开启 Unbezel 无障碍服务"
            )
            return
        }
        acc.captureScreenAsync(requestId, maxWidth)
    }

    override fun onShelfParked(
        payloadId: Long,
        source: String,
        fileSummary: String,
        totalBytes: Long,
        fileCount: Int
    ) {
        UnbezelState.addParkedShelf(
            ParkedShelfItem(payloadId, source, fileSummary, totalBytes, fileCount = fileCount.coerceAtLeast(1))
        )
        UnbezelState.emitNotice("info", "收到来自 $source 的文件「$fileSummary」，请点击接收")
    }

    override fun onFileReceived(
        payloadId: Long,
        relativePath: String,
        savedPath: String,
        bytes: Long,
        blake3: String
    ) {
        val complete = UnbezelState.recordParkedFileLanded(payloadId)
        if (complete) {
            if (PersonalDevices.history) PersonalDevices.offers.remove(payloadId)
            cancelShelfTimeout(payloadId)
        } else {
            // Refresh progress-based stall timer while remaining files in batch are landing.
            scheduleShelfTimeout(payloadId)
        }
        UnbezelState.addReceivedFile(relativePath, savedPath, bytes, blake3)
        UnbezelState.appendLog("ok", "文件已保存: $savedPath ($bytes B)")
        UnbezelState.emitNotice("ok", "已接收「$relativePath」，点击列表项即可打开")
    }

    override fun onInboundPending(
        reqId: Long,
        deviceId: String,
        platform: String,
        fingerprint: String,
        remoteAddr: String
    ) {
        UnbezelState.pendingInbound =
            PendingInboundRequest(reqId, deviceId, platform, fingerprint, remoteAddr)
        UnbezelState.notifyChanged()
        UnbezelState.emitNotice("warn", "新设备「$deviceId」（配对码 $fingerprint）请求接入，请在顶部确认")
        refreshNotification()
    }

    override fun onInboundCleared(reqId: Long) {
        if (UnbezelState.pendingInbound?.reqId == reqId) {
            UnbezelState.pendingInbound = null
            UnbezelState.notifyChanged()
            refreshNotification()
        }
    }
}
