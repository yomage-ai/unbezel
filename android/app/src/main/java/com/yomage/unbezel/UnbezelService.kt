package com.yomage.unbezel

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.ClipData
import android.content.ClipDescription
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
import android.os.PersistableBundle
import android.os.SystemClock
import android.util.Base64
import android.util.DisplayMetrics
import android.view.WindowManager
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
        const val ACTION_RESUME = "com.yomage.unbezel.RESUME"
        const val ACTION_REFRESH_OTP = "com.yomage.unbezel.REFRESH_OTP"
        const val ACTION_SET_ALLOW_AGENT = "com.yomage.unbezel.SET_ALLOW_AGENT"
        const val ACTION_PUSH_CLIPBOARD = "com.yomage.unbezel.PUSH_CLIPBOARD"
        const val ACTION_PULL_CLIPBOARD = "com.yomage.unbezel.PULL_CLIPBOARD"
        const val ACTION_SEND_FILE = "com.yomage.unbezel.SEND_FILE"
        const val ACTION_TAKE_SHELF = "com.yomage.unbezel.TAKE_SHELF"
        const val ACTION_DISMISS_SHELF = "com.yomage.unbezel.DISMISS_SHELF"
        const val ACTION_REFRESH_DISCOVERY = "com.yomage.unbezel.REFRESH_DISCOVERY"
        const val ACTION_REQUEST_REMOTE_SCREENSHOT = "com.yomage.unbezel.REQUEST_REMOTE_SCREENSHOT"
        const val ACTION_REMOTE_CLICK = "com.yomage.unbezel.REMOTE_CLICK"
        const val ACTION_REMOTE_SCROLL = "com.yomage.unbezel.REMOTE_SCROLL"
        const val ACTION_REMOTE_TYPE_TEXT = "com.yomage.unbezel.REMOTE_TYPE_TEXT"

        const val EXTRA_ROLE = "role"
        const val EXTRA_ALLOW_AGENT = "allow_agent"
        const val EXTRA_FILE_PATH = "file_path"
        const val EXTRA_PAYLOAD_ID = "payload_id"
        const val EXTRA_MAX_WIDTH = "max_width"
        const val EXTRA_REMOTE_X = "remote_x"
        const val EXTRA_REMOTE_Y = "remote_y"
        const val EXTRA_REMOTE_BUTTON = "remote_button"
        const val EXTRA_REMOTE_COUNT = "remote_count"
        const val EXTRA_REMOTE_DX = "remote_dx"
        const val EXTRA_REMOTE_DY = "remote_dy"
        const val EXTRA_REMOTE_TEXT = "remote_text"

        private const val PREFS_NAME = "unbezel_prefs"
        private const val CHANNEL_ID = "unbezel_live"
        private const val NOTIF_ID = 1001
        private const val SHELF_TIMEOUT_MS = 60_000L
        private const val LOCAL_CLIP_BURST_DEBOUNCE_MS = 800L

        internal const val EXTRA_UNBEZEL_WRITE_ORIGIN = "com.yomage.unbezel.clipboard_write_origin"
        internal const val EXTRA_UNBEZEL_WRITE_ID = "com.yomage.unbezel.clipboard_write_id"
        private val processOriginToken: String = java.util.UUID.randomUUID().toString()
        private val nextWriteSeq = java.util.concurrent.atomic.AtomicLong(0L)

        internal fun shouldSuppressDuplicateLocalPublish(
            text: String,
            nowMs: Long,
            lastText: String,
            lastAtMs: Long
        ): Boolean = text == lastText && lastAtMs > 0L && (nowMs - lastAtMs) in 0L until LOCAL_CLIP_BURST_DEBOUNCE_MS

        internal fun buildOwnClip(label: String, text: String, sensitive: Boolean): ClipData {
            val clip = ClipData.newPlainText(label, text)
            val writeId = nextWriteSeq.incrementAndGet()
            val extras = PersistableBundle().apply {
                putString(EXTRA_UNBEZEL_WRITE_ORIGIN, processOriginToken)
                putLong(EXTRA_UNBEZEL_WRITE_ID, writeId)
                if (sensitive && Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true)
                }
            }
            clip.description.extras = extras
            return clip
        }

        internal fun isOwnClipboardDescription(desc: ClipDescription?): Boolean {
            val extras = desc?.extras ?: return false
            return extras.getString(EXTRA_UNBEZEL_WRITE_ORIGIN) == processOriginToken &&
                extras.getLong(EXTRA_UNBEZEL_WRITE_ID, 0L) > 0L
        }

        internal fun extractPublishableLocalClipboard(
            context: Context,
            cm: ClipboardManager,
            connected: Boolean
        ): String? {
            if (!connected) return null
            if (isOwnClipboardDescription(cm.primaryClipDescription)) return null
            val clip = cm.primaryClip ?: return null
            if (isOwnClipboardDescription(clip.description)) return null
            if (clip.itemCount == 0) return null
            val text = clip.getItemAt(0).coerceToText(context)?.toString().orEmpty()
            return text.ifEmpty { null }
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var nsdManager: NsdDiscoveryManager? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var smsInboxObserver: OtpSyncManager.SmsInboxObserver? = null
    private var lastPublishedClipText: String = ""
    private var lastPublishedClipAtMs: Long = 0L
    @Volatile private var initializedRole: String? = null
    @Volatile private var engineGeneration = 0L
    @Volatile
    private var lastAccessibilityWarnAtMs: Long = 0L
    private val prefs by lazy { getSharedPreferences(PREFS_NAME, MODE_PRIVATE) }
    private var personalPort = 0
    private var personalProtocol = 0
    private var nearby: List<DiscoveredDesktopPeer>? = null

    private fun advertisePersonal() {
        if (personalPort > 0) {
            nsdManager?.registerService(deviceId, UnbezelState.fingerprint, personalPort, personalProtocol)
        }
    }

    private val discoveryObserver: () -> Unit = {
        val peers = UnbezelState.snapshotPeers()
        if (personalPort > 0 && peers != nearby) {
            nearby = peers
            PersonalDevices.nearby(peers)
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
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val text = extractPublishableLocalClipboard(this, cm, PersonalDevices.connected)
        if (text != null) {
            val nowMs = SystemClock.elapsedRealtime()
            if (!shouldSuppressDuplicateLocalPublish(text, nowMs, lastPublishedClipText, lastPublishedClipAtMs)) {
                lastPublishedClipText = text
                lastPublishedClipAtMs = nowMs
                UnbezelNative.nativePushClipboard(text)
            }
        }
    }

    private fun refreshSmsInboxObserver() {
        val shouldObserve = OtpSyncManager.isEnabled(this) && OtpSyncManager.isReadSmsPermissionGranted(this)
        if (shouldObserve && smsInboxObserver == null) {
            runCatching {
                val observer = OtpSyncManager.SmsInboxObserver(applicationContext, mainHandler)
                contentResolver.registerContentObserver(
                    android.provider.Telephony.Sms.CONTENT_URI,
                    true,
                    observer
                )
                smsInboxObserver = observer
                UnbezelState.appendLog("ok", "已启用短信收件箱监听兜底")
            }
        } else if (!shouldObserve && smsInboxObserver != null) {
            runCatching {
                contentResolver.unregisterContentObserver(smsInboxObserver!!)
            }
            smsInboxObserver = null
        }
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        discardLegacyConnections(prefs)
        UnbezelState.addListener(discoveryObserver)
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.addPrimaryClipChangedListener(clipListener)
        refreshSmsInboxObserver()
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
        startForegroundCompat(buildNotificationText())
        val role = intent?.getStringExtra(EXTRA_ROLE) ?: if (prefs.getBoolean("control_role", true)) "control" else "pocket"
        val allowAgent = intent?.getBooleanExtra(EXTRA_ALLOW_AGENT, false) ?: false

        if (initializedRole == null || intent?.action == null) ensureNativeInit(role)
        if (initializedRole == null) return START_STICKY
        val target = intent?.getStringExtra(EXTRA_ROUTE)
        if (intent?.action in setOf(ACTION_REQUEST_REMOTE_SCREENSHOT,
                ACTION_REMOTE_CLICK, ACTION_REMOTE_SCROLL, ACTION_REMOTE_TYPE_TEXT) &&
            (target == null || target != PersonalDevices.viewTarget)) return START_STICKY
        when (intent?.action) {
            null, ACTION_RESUME -> {
                refreshSmsInboxObserver()
                PersonalDevices.command("refresh")
            }
            ACTION_REFRESH_OTP -> {
                refreshSmsInboxObserver()
            }
            ACTION_SET_ALLOW_AGENT -> {
                ensureNativeInit(role)
                UnbezelNative.nativeSetAllowAgent(allowAgent)
            }
            ACTION_PUSH_CLIPBOARD -> {
                if (!PersonalDevices.connected) {
                    UnbezelState.emitNotice("warn", "请先连接自己的设备")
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
                PersonalDevices.clipboard?.let { PersonalDevices.command("paste", "token" to it) }
            }
            ACTION_SEND_FILE -> {
                val path = intent.getStringExtra(EXTRA_FILE_PATH)
                if (target != null && target == PersonalDevices.fileTarget && path != null) {
                    PersonalDevices.command("file", "target" to target, "path" to path)
                } else UnbezelState.emitNotice("error", "接收设备已变更，文件未发送")
            }
            ACTION_TAKE_SHELF -> {
                val payloadId = intent.getLongExtra(EXTRA_PAYLOAD_ID, -1L)
                if (payloadId >= 0L) {
                    val cur = UnbezelState.snapshotParkedShelf().find { it.payloadId == payloadId }
                    if (cur == null || cur.expired || payloadId !in PersonalDevices.offers) {
                        UnbezelState.emitNotice("warn", "发送方此前已断开，请让对方重新发送")
                        return START_STICKY
                    }
                    if (!PersonalDevices.connected) {
                        UnbezelState.expireParkedShelf("发送方已断开，请让对方重新发送")
                        UnbezelState.emitNotice("error", "发送设备已离线，无法接收文件")
                        return START_STICKY
                    }
                    UnbezelState.markParkedReceiving(payloadId)
                    scheduleShelfTimeout(payloadId)
                    PersonalDevices.command("take", "token" to payloadId)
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
                if (target != null) {
                    UnbezelState.remoteError = null
                    UnbezelState.isLoadingScreenshot = PersonalDevices.command("screen", "target" to target,
                        "request" to ++PersonalDevices.screenRequest)
                    UnbezelState.notifyChanged()
                    return START_STICKY
                }
            }
            ACTION_REMOTE_CLICK -> {
                if (!PersonalDevices.viewOnly && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                    val x = intent.getFloatExtra(EXTRA_REMOTE_X, 0f)
                    val y = intent.getFloatExtra(EXTRA_REMOTE_Y, 0f)
                    val button = intent.getIntExtra(EXTRA_REMOTE_BUTTON, 0)
                    val count = intent.getIntExtra(EXTRA_REMOTE_COUNT, 1)
                    if (target != null) {
                        PersonalDevices.command("click", "target" to target, "x" to x, "y" to y, "button" to button, "count" to count)
                    }
                }
            }
            ACTION_REMOTE_SCROLL -> {
                if (!PersonalDevices.viewOnly && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                    val dx = intent.getFloatExtra(EXTRA_REMOTE_DX, 0f)
                    val dy = intent.getFloatExtra(EXTRA_REMOTE_DY, 0f)
                    if (target != null) {
                        PersonalDevices.command("scroll", "target" to target, "dx" to dx, "dy" to dy)
                    }
                }
            }
            ACTION_REMOTE_TYPE_TEXT -> {
                if (!PersonalDevices.viewOnly && PersonalDevices.preview && UnbezelState.remoteScreenshot != null) {
                    val text = intent.getStringExtra(EXTRA_REMOTE_TEXT).orEmpty()
                    if (text.isNotEmpty()) {
                        if (target != null) {
                            PersonalDevices.command("text", "target" to target, "text" to text)
                        }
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
        smsInboxObserver?.let { observer ->
            runCatching { contentResolver.unregisterContentObserver(observer) }
        }
        smsInboxObserver = null
        try {
            wifiLock?.takeIf { it.isHeld }?.release()
        } catch (_: Throwable) {
        }
        wifiLock = null
        UnbezelState.removeListener(discoveryObserver)
        nsdManager?.stopAll()
        shutdownEngine()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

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
            if (PersonalDevices.pairing || PersonalDevices.pending != null) return
            // The role is advertised in the signed connection's Hello. Reopen
            // this device's sessions so peers learn its new input capability.
            nsdManager?.unregisterService()
            shutdownEngine()
        }
        val dm = resources.displayMetrics
        val (widthPx, heightPx) = resolveRealDisplaySizePx(dm)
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

    private fun resolveRealDisplaySizePx(fallback: DisplayMetrics): Pair<Int, Int> {
        val wm = getSystemService(WINDOW_SERVICE) as? WindowManager
        if (wm != null) {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                val bounds = wm.maximumWindowMetrics.bounds
                if (bounds.width() > 0 && bounds.height() > 0) {
                    return bounds.width() to bounds.height()
                }
            } else {
                @Suppress("DEPRECATION")
                val realDm = DisplayMetrics()
                @Suppress("DEPRECATION")
                wm.defaultDisplay?.getRealMetrics(realDm)
                if (realDm.widthPixels > 0 && realDm.heightPixels > 0) {
                    return realDm.widthPixels to realDm.heightPixels
                }
            }
        }
        return fallback.widthPixels.coerceAtLeast(1) to fallback.heightPixels.coerceAtLeast(1)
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
        return PersonalDevices.count
    }

    private fun buildNotification(text: String): Notification {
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

        return builder.build()
    }

    private fun startForegroundCompat(text: String) {
        val notif = buildNotification(text)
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
                nm.notify(NOTIF_ID, buildNotification(buildNotificationText()))
            } catch (_: Throwable) {
            }
        }
    }

    // --- UnbezelCallback invoked from Rust JNI threads ---

    override fun onStateJson(json: String) {
        val generation = engineGeneration
        mainHandler.post {
            if (initializedRole != null && generation == engineGeneration) {
                val event = runCatching { JSONObject(json) }.getOrNull() ?: return@post
                if (event.optString("type") == "personal") handlePersonal(event)
            }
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
            "clipboard_inline" -> {
                val src = obj.optString("source", "设备")
                val sensitive = obj.optBoolean("sensitive", false)
                val len = obj.optInt("len", 0)
                val label = obj.optString("label", "").trim()
                val origin = if (label.isNotEmpty()) "$src · $label" else src
                if (sensitive) {
                    UnbezelState.appendLog("ok", "已自动复制来自 $origin 的验证码（$len 位）")
                } else {
                    UnbezelState.appendLog("ok", "已自动同步来自 $origin 的剪贴板（$len 字）")
                }
            }
            "error" -> UnbezelState.emitNotice("error", obj.getString("message"))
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

    override fun onClipboardWrite(text: String, sensitive: Boolean, autoSync: Boolean) {
        mainHandler.post {
            UnbezelState.lastRemoteClipboard = if (sensitive) {
                "验证码已复制到本机剪贴板（${text.length} 位）"
            } else {
                text
            }
            UnbezelState.clipboardStatus = when {
                sensitive && autoSync -> "已自动同步验证码到本机剪贴板（${text.length} 位）"
                sensitive -> "已手动拉取验证码到本机剪贴板（${text.length} 位）"
                autoSync -> "已自动同步到本机剪贴板（${text.length} 字）"
                else -> "已手动拉取到本机剪贴板（${text.length} 字）"
            }
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            val clip = buildOwnClip(
                label = if (sensitive) "Unbezel 验证码" else "Unbezel",
                text = text,
                sensitive = sensitive
            )
            cm.setPrimaryClip(clip)
            UnbezelState.emitNotice(
                "ok",
                when {
                    sensitive && autoSync -> "已同步验证码到本机剪贴板"
                    sensitive -> "已拉取验证码到本机剪贴板"
                    autoSync -> "已自动同步剪贴板（${text.length} 字）"
                    else -> "已拉取剪贴板到本机（${text.length} 字）"
                }
            )
            UnbezelState.notifyChanged()
        }
    }

    private fun onRemoteScreenshotJson(json: String) {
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

    private fun onRemoteActionResultJson(json: String) {
        mainHandler.post {
            runCatching {
                val obj = JSONObject(json)
                val ok = obj.optBoolean("ok", false)
                if (obj.optString("route") != PersonalDevices.viewTarget) return@post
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

    private fun onShelfParked(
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

    private fun onFileReceived(
        payloadId: Long,
        relativePath: String,
        savedPath: String,
        bytes: Long,
        blake3: String
    ) {
        val complete = UnbezelState.recordParkedFileLanded(payloadId)
        if (complete) {
            PersonalDevices.offers.remove(payloadId)
            cancelShelfTimeout(payloadId)
        } else {
            // Refresh progress-based stall timer while remaining files in batch are landing.
            scheduleShelfTimeout(payloadId)
        }
        UnbezelState.addReceivedFile(relativePath, savedPath, bytes, blake3)
        UnbezelState.appendLog("ok", "文件已保存: $savedPath ($bytes B)")
        UnbezelState.emitNotice("ok", "已接收「$relativePath」，点击列表项即可打开")
    }
}

internal fun discardLegacyConnections(prefs: android.content.SharedPreferences) {
    prefs.edit {
        remove("saved_computer")
        remove("last_target")
        remove("trusted_fingerprints")
    }
}
