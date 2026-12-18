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

/**
 * Foreground Service keeping the Rust QUIC 3-lane runtime, NSD discovery, and clipboard sync alive.
 */
class UnbezelService : Service(), UnbezelCallback {
    companion object {
        const val ACTION_START_LISTEN = "com.yomage.unbezel.START_LISTEN"
        const val ACTION_CONNECT = "com.yomage.unbezel.CONNECT"
        const val ACTION_STOP = "com.yomage.unbezel.STOP"
        const val ACTION_PUSH_CLIPBOARD = "com.yomage.unbezel.PUSH_CLIPBOARD"
        const val ACTION_PULL_CLIPBOARD = "com.yomage.unbezel.PULL_CLIPBOARD"
        const val ACTION_SEND_FILE = "com.yomage.unbezel.SEND_FILE"

        const val EXTRA_ROLE = "role"
        const val EXTRA_ALLOW_AGENT = "allow_agent"
        const val EXTRA_TARGET = "target"
        const val EXTRA_FILE_PATH = "file_path"

        private const val CHANNEL_ID = "unbezel_live"
        private const val NOTIF_ID = 1001
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private var nsdManager: NsdDiscoveryManager? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var initializedRole: String? = null
    private var lastWrittenClip: String = ""
    private val deviceId: String by lazy {
        val raw = (Build.MODEL ?: "android").lowercase().replace(Regex("[^a-z0-9]+"), "-")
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
        startForegroundCompat("Unbezel 桌面空间运行中")
        val role = intent?.getStringExtra(EXTRA_ROLE) ?: "control"
        val allowAgent = intent?.getBooleanExtra(EXTRA_ALLOW_AGENT, true) ?: true

        when (intent?.action) {
            ACTION_START_LISTEN -> {
                ensureNativeInit(role)
                val raw = UnbezelNative.nativeStartListen(0, "top", allowAgent)
                val obj = JSONObject(raw)
                if (obj.optBoolean("ok")) {
                    val port = obj.optInt("port", 0)
                    val fp = obj.optString("fingerprint", "")
                    val addr = obj.optString("addr", "")
                    UnbezelState.listenAddr = addr
                    UnbezelState.fingerprint = fp
                    if (port > 0) nsdManager?.registerService(deviceId, fp, port)
                } else {
                    UnbezelState.appendLog("error", "启动监听失败: ${obj.optString("error")}")
                }
            }
            ACTION_CONNECT -> {
                val target = intent.getStringExtra(EXTRA_TARGET) ?: ""
                ensureNativeInit(role)
                nsdManager?.unregisterService()
                val raw = UnbezelNative.nativeConnect(target, "top", allowAgent)
                val obj = JSONObject(raw)
                if (!obj.optBoolean("ok")) {
                    UnbezelState.appendLog("error", "连接失败: ${obj.optString("error")}")
                }
            }
            ACTION_STOP -> {
                nsdManager?.unregisterService()
                UnbezelNative.nativeStop()
                UnbezelAccessibilityService.instance?.hideCursor()
                UnbezelState.mode = "idle"
                UnbezelState.peerLabel = ""
                UnbezelState.listenAddr = ""
                UnbezelState.notifyChanged()
            }
            ACTION_PUSH_CLIPBOARD -> {
                val text = readLocalClipboardText()
                if (text.isNotEmpty()) {
                    UnbezelNative.nativePushClipboard(text)
                    UnbezelState.appendLog("ok", "已推送本机剪贴板（${text.length} 字符）")
                } else {
                    UnbezelState.appendLog("warn", "当前 Android 剪贴板为空")
                }
            }
            ACTION_PULL_CLIPBOARD -> {
                UnbezelNative.nativeRequestRemotePaste()
                UnbezelState.appendLog("info", "已请求拉取桌面端剪贴板...")
            }
            ACTION_SEND_FILE -> {
                val path = intent.getStringExtra(EXTRA_FILE_PATH) ?: ""
                if (path.isNotEmpty()) {
                    UnbezelNative.nativeSendFile(path)
                    UnbezelState.appendLog("info", "已将文件放入空间中转架: ${File(path).name}")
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
        nsdManager?.stopAll()
        UnbezelNative.nativeStop()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun ensureNativeInit(role: String) {
        if (initializedRole == role) return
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

    private fun startForegroundCompat(text: String) {
        val pending = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        val notif: Notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Unbezel 桌面空间")
            .setContentText(text)
            .setSmallIcon(R.mipmap.unbezel)
            .setContentIntent(pending)
            .setOngoing(true)
            .build()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } else {
            startForeground(NOTIF_ID, notif)
        }
    }

    // --- UnbezelCallback invoked from Rust JNI threads ---

    override fun onStateJson(json: String) {
        try {
            val obj = JSONObject(json)
            UnbezelState.mode = obj.optString("mode", "idle")
            if (obj.has("listen_addr")) {
                UnbezelState.listenAddr = obj.optString("listen_addr", "")
            }
            val peerObj = obj.optJSONObject("peer")
            UnbezelState.peerLabel = if (peerObj != null) {
                "${peerObj.optString("id")} (${peerObj.optString("platform")})"
            } else {
                ""
            }
            UnbezelState.rttMs = if (obj.has("rtt_ms")) obj.optDouble("rtt_ms") else null
            UnbezelState.notifyChanged()
        } catch (_: Throwable) {
        }
    }

    override fun onLog(level: String, message: String) {
        UnbezelState.appendLog(level, message)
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

    override fun onFileReceived(relativePath: String, savedPath: String, bytes: Long, blake3: String) {
        UnbezelState.appendLog("ok", "文件已保存: $savedPath ($bytes B)")
    }
}
