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
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import androidx.core.app.NotificationCompat
import org.json.JSONObject
import java.io.File
import java.util.Locale

/**
 * Foreground Service keeping the Rust QUIC 3-lane runtime, NSD discovery, and clipboard sync alive.
 */
class UnbezelService : Service(), UnbezelCallback {
    companion object {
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

        const val EXTRA_ROLE = "role"
        const val EXTRA_ALLOW_AGENT = "allow_agent"
        const val EXTRA_TARGET = "target"
        const val EXTRA_EXPECTED_FP = "expected_fp"
        const val EXTRA_REMEMBER_TRUST = "remember_trust"
        const val EXTRA_FILE_PATH = "file_path"
        const val EXTRA_PAYLOAD_ID = "payload_id"
        const val EXTRA_REQ_ID = "req_id"
        const val EXTRA_APPROVE = "approve"

        private const val PREFS_NAME = "unbezel_prefs"
        private const val KEY_TRUSTED_FPS = "trusted_fingerprints"
        private const val CHANNEL_ID = "unbezel_live"
        private const val NOTIF_ID = 1001
        private const val SHELF_TIMEOUT_MS = 60_000L
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var nsdManager: NsdDiscoveryManager? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var initializedRole: String? = null
    private var lastWrittenClip: String = ""
    private val prefs by lazy { getSharedPreferences(PREFS_NAME, MODE_PRIVATE) }
    private var activeConnectAttemptId = 0L
    private var rememberConnection = false
    private var listening = false
    private var resumeAllowed = true
    private var retryStep = 0
    private var lastTarget = ""
    private val retry = Runnable { restoreComputer(false) }
    private val discoveryObserver: () -> Unit = {
        val saved = UnbezelState.computer
        if (saved != null && saved.canRetry && resumeAllowed && !listening &&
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
        mainHandler.removeCallbacks(retry)
        if (UnbezelState.computer?.canRetry != true || !resumeAllowed || listening ||
            UnbezelState.mode != "idle") return
        val delays = longArrayOf(2000, 5000, 10000, 20000, 30000)
        val delay = if (immediate) 900L else delays[retryStep.coerceAtMost(delays.lastIndex)]
        if (!immediate) retryStep++
        mainHandler.postDelayed(retry, delay)
    }

    private fun restoreComputer(manual: Boolean) {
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
        mainHandler.removeCallbacks(retry)
        listening = false
        UnbezelState.recovering = automatic
        resumeAllowed = id.isNotEmpty()
        rememberConnection = remember
        lastTarget = target
        val attempt = ++activeConnectAttemptId
        ensureNativeInit(if (prefs.getBoolean("control_role", true)) "control" else "pocket")
        nsdManager?.unregisterService()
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
        "android-${raw.take(12).trim('-')}"
    }

    private val clipListener = ClipboardManager.OnPrimaryClipChangedListener {
        val text = readLocalClipboardText()
        if (text.isNotEmpty() && text != lastWrittenClip) {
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
        val role = intent?.getStringExtra(EXTRA_ROLE) ?: "control"
        val allowAgent = intent?.getBooleanExtra(EXTRA_ALLOW_AGENT, false) ?: false

        when (intent?.action) {
            null, ACTION_RESUME -> {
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
                if (known && saved != null) {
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
                nsdManager?.unregisterService()
                UnbezelNative.nativeStop()
                UnbezelAccessibilityService.instance?.hideCursor()
                UnbezelState.mode = "idle"
                UnbezelState.peerLabel = ""
                UnbezelState.peerId = ""
                mainHandler.post { MobileBoard.clear() }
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
                if (UnbezelState.mode != "connected") {
                    UnbezelState.emitNotice("warn", "请先连接电脑后再推送剪贴板")
                    return START_STICKY
                }
                val text = readLocalClipboardText()
                if (text.isNotEmpty()) {
                    UnbezelNative.nativePushClipboard(text)
                    UnbezelState.appendLog("ok", "已推送本机剪贴板（${text.length} 字符）")
                    UnbezelState.emitNotice("ok", "已推送剪贴板（${text.length} 字符）")
                } else {
                    UnbezelState.appendLog("warn", "当前 Android 剪贴板为空")
                    UnbezelState.emitNotice("warn", "当前手机剪贴板为空")
                }
            }
            ACTION_PULL_CLIPBOARD -> {
                if (UnbezelState.mode != "connected") {
                    UnbezelState.emitNotice("warn", "请先连接电脑后再拉取剪贴板")
                    return START_STICKY
                }
                UnbezelNative.nativeRequestRemotePaste()
                UnbezelState.appendLog("info", "已请求拉取桌面端剪贴板...")
                UnbezelState.emitNotice("info", "正在拉取电脑端剪贴板...")
            }
            ACTION_SEND_FILE -> {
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
                    if (UnbezelState.mode != "connected") {
                        UnbezelState.expireParkedShelf("发送方已断开，请让对方重新发送")
                        UnbezelState.emitNotice("error", "当前未连接电脑，无法接收文件")
                        return START_STICKY
                    }
                    UnbezelState.markParkedReceiving(payloadId)
                    scheduleShelfTimeout(payloadId)
                    UnbezelNative.nativeTakeShelfItem(payloadId)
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
        UnbezelNative.nativeStop()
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

    private fun ensureNativeInit(role: String) {
        if (initializedRole == role) return
        if (initializedRole != null && UnbezelState.mode != "idle") return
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
            UnbezelState.fingerprint = obj.optString("fingerprint", "")
            UnbezelState.notifyChanged()
        } else {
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
            if (UnbezelState.mode == "connected") MobileBoard.applyEvent(JSONObject(json))
        }
    }

    override fun onStateJson(json: String) {
        mainHandler.post { applyConnectionState(json) }
    }

    private fun applyConnectionState(json: String) {
        try {
            val prevMode = UnbezelState.mode
            val obj = JSONObject(json)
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
            if (prevMode == "connected" && newMode != "connected") mainHandler.post { MobileBoard.clear() }
            UnbezelState.peerLabel = if (peerObj != null) {
                val name = peerTitle(peerObj.optString("name").ifBlank { UnbezelState.peerId })
                "$name (${peerObj.optString("platform")})"
            } else {
                ""
            }
            UnbezelState.rttMs = if (obj.has("rtt_ms")) obj.optDouble("rtt_ms") else null
            if (newMode == "connected" && prevMode != "connected") {
                retryStep = 0
                UnbezelState.recovering = false
                val pin = obj.optString("peer_pin")
                if (attemptId > 0L && rememberConnection && pin.length == 64 && UnbezelState.peerId.isNotBlank()) {
                    val old = UnbezelState.computer?.takeIf { it.pin == pin }
                    val saved = SavedComputer(UnbezelState.peerId, peerTitle(peerObj?.optString("name")
                        .orEmpty().ifBlank { UnbezelState.peerId }), obj.getString("target"), pin,
                        automatic = old?.automatic ?: true)
                    persistTrustedFingerprint(saved.code)
                    resumeAllowed = true
                    saveComputer(saved)
                }
            } else if (newMode == "idle") {
                if (attemptId == 0L) listening = false
                if (obj.optBoolean("mismatch") && resumeAllowed) {
                    UnbezelState.computer?.let { saveComputer(it.copy(identityChanged = true)) }
                }
                if (!UnbezelState.recovering && obj.has("error")) UnbezelState.emitNotice("error", obj.getString("error"))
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
        UnbezelAccessibilityService.instance?.movePointer(xPx, yPx, visible)
    }

    override fun onMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean) {
        UnbezelAccessibilityService.instance?.handleMouseButton(xPx, yPx, button, down)
    }

    override fun onScroll(xPx: Float, yPx: Float, dx: Float, dy: Float) {
        UnbezelAccessibilityService.instance?.handleScroll(xPx, yPx, dx, dy)
    }

    override fun onKey(keyName: String, down: Boolean) {
        UnbezelAccessibilityService.instance?.handleKey(keyName, down)
    }

    override fun onTypeText(text: String) {
        UnbezelAccessibilityService.instance?.handleTypeText(text)
    }

    override fun onClipboardWrite(text: String) {
        mainHandler.post {
            lastWrittenClip = text
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            cm.setPrimaryClip(ClipData.newPlainText("Unbezel", text))
            UnbezelState.emitNotice("ok", "剪贴板已同步到手机（${text.length} 字符）")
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
