package com.yomage.unbezel

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.hardware.display.DisplayManager
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Environment
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PersistableBundle
import android.os.PowerManager
import android.os.SystemClock
import android.util.Base64
import android.util.DisplayMetrics
import android.view.Display
import android.view.Surface
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import androidx.core.content.edit
import org.json.JSONObject
import java.io.File
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Foreground Service keeping the Rust QUIC 3-lane runtime, NSD discovery, and clipboard sync alive.
 * Delegates all mobile UI state projection to `crates/unbezel-mobile`.
 */
class UnbezelService : Service(), UnbezelCallback {
    companion object {
        const val EXTRA_ROUTE = "personal_route"
        const val ACTION_RESUME = "com.yomage.unbezel.RESUME"
        const val ACTION_REFRESH_OTP = "com.yomage.unbezel.REFRESH_OTP"
        const val ACTION_SET_ALLOW_AGENT = "com.yomage.unbezel.SET_ALLOW_AGENT"
        const val ACTION_SYNC_PERMISSIONS = "com.yomage.unbezel.SYNC_PERMISSIONS"
        const val ACTION_PUSH_CLIPBOARD = "com.yomage.unbezel.PUSH_CLIPBOARD"
        const val ACTION_SEND_FILE = "com.yomage.unbezel.SEND_FILE"
        const val ACTION_TAKE_SHELF = "com.yomage.unbezel.TAKE_SHELF"
        const val ACTION_REFRESH_DISCOVERY = "com.yomage.unbezel.REFRESH_DISCOVERY"
        const val ACTION_SET_FOREGROUND = "com.yomage.unbezel.SET_FOREGROUND"

        const val EXTRA_ROLE = "role"
        const val EXTRA_ALLOW_AGENT = "allow_agent"
        const val EXTRA_FILE_PATH = "file_path"
        const val EXTRA_PAYLOAD_ID = "payload_id"
        const val EXTRA_FOREGROUND = "foreground"

        private const val NETWORK_CHANGE_DEBOUNCE_MS = 300L

        internal fun isHeadphoneOutputType(type: Int): Boolean {
            if (type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
                type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES ||
                type == AudioDeviceInfo.TYPE_BLUETOOTH_A2DP ||
                type == AudioDeviceInfo.TYPE_USB_HEADSET
            ) {
                return true
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                (type == AudioDeviceInfo.TYPE_BLE_HEADSET || type == AudioDeviceInfo.TYPE_BLE_SPEAKER)
            ) {
                return true
            }
            return false
        }

        private const val PREFS_NAME = "unbezel_prefs"
        private const val CHANNEL_ID = "unbezel_live"
        private const val NOTIF_ID = 1001
        private const val LOCAL_CLIP_BURST_DEBOUNCE_MS = 800L
        internal const val OWN_CLIP_ECHO_WINDOW_MS = 10_000L
        private const val MAX_RECENT_OWN_WRITES = 8

        internal const val EXTRA_UNBEZEL_WRITE_ORIGIN = "com.yomage.unbezel.clipboard_write_origin"
        internal const val EXTRA_UNBEZEL_WRITE_ID = "com.yomage.unbezel.clipboard_write_id"
        private val processOriginToken: String = java.util.UUID.randomUUID().toString()
        private val nextWriteSeq = java.util.concurrent.atomic.AtomicLong(0L)

        private data class OwnClipboardWriteRecord(
            val digestHex: String,
            val recordedAtMs: Long,
        )

        private val ownClipLock = Any()
        private var ownWriteDepth: Int = 0
        private var ownWriteGeneration: Long = 0L
        private val recentOwnWrites = ArrayDeque<OwnClipboardWriteRecord>()
        private var matchedOwnDigestHex: String = ""
        private var matchedOwnClipTimestamp: Long = 0L

        private fun sha256Hex(text: String): String {
            val digest = MessageDigest.getInstance("SHA-256").digest(text.toByteArray(Charsets.UTF_8))
            val hex = "0123456789abcdef"
            val chars = CharArray(digest.size * 2)
            for (i in digest.indices) {
                val v = digest[i].toInt() and 0xFF
                chars[i * 2] = hex[v ushr 4]
                chars[i * 2 + 1] = hex[v and 0x0F]
            }
            return String(chars)
        }

        private fun pruneExpiredOwnWritesLocked(nowMs: Long) {
            while (recentOwnWrites.isNotEmpty()) {
                val age = nowMs - recentOwnWrites.first().recordedAtMs
                if (age < 0L || age >= OWN_CLIP_ECHO_WINDOW_MS) {
                    recentOwnWrites.removeFirst()
                } else {
                    break
                }
            }
        }

        private fun appendOwnWriteLocked(digestHex: String, nowMs: Long) {
            pruneExpiredOwnWritesLocked(nowMs)
            recentOwnWrites.removeAll { it.digestHex == digestHex }
            while (recentOwnWrites.size >= MAX_RECENT_OWN_WRITES) {
                recentOwnWrites.removeFirst()
            }
            recentOwnWrites.addLast(OwnClipboardWriteRecord(digestHex, nowMs))
            ownWriteGeneration += 1L
        }

        internal fun clearOwnClipboardState() {
            synchronized(ownClipLock) {
                recentOwnWrites.clear()
                matchedOwnDigestHex = ""
                matchedOwnClipTimestamp = 0L
                ownWriteGeneration += 1L
            }
        }

        internal fun resetClipboardGuardForTest() {
            synchronized(ownClipLock) {
                ownWriteDepth = 0
                ownWriteGeneration = 0L
                recentOwnWrites.clear()
                matchedOwnDigestHex = ""
                matchedOwnClipTimestamp = 0L
            }
        }

        internal fun recordOwnClipboardWrite(
            text: String,
            nowMs: Long = SystemClock.elapsedRealtime()
        ) {
            if (text.isEmpty()) return
            val digestHex = sha256Hex(text)
            synchronized(ownClipLock) {
                appendOwnWriteLocked(digestHex, nowMs)
            }
        }

        internal fun writeOwnClipboard(
            cm: ClipboardManager,
            label: String,
            text: String,
            sensitive: Boolean,
            nowMs: Long = SystemClock.elapsedRealtime()
        ) {
            val clip = buildOwnClip(label, text, sensitive)
            val digestHex = sha256Hex(text)
            synchronized(ownClipLock) {
                ownWriteDepth += 1
                appendOwnWriteLocked(digestHex, nowMs)
                matchedOwnDigestHex = digestHex
                matchedOwnClipTimestamp = 0L
            }
            try {
                cm.setPrimaryClip(clip)
                val ts = runCatching { cm.primaryClipDescription?.timestamp ?: 0L }.getOrDefault(0L)
                if (ts > 0L) {
                    synchronized(ownClipLock) {
                        if (matchedOwnDigestHex == digestHex) {
                            matchedOwnClipTimestamp = ts
                        }
                    }
                }
            } finally {
                synchronized(ownClipLock) {
                    ownWriteDepth = (ownWriteDepth - 1).coerceAtLeast(0)
                }
            }
        }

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

        private sealed interface ClipReadOutcome {
            data object OwnTagged : ClipReadOutcome
            data object EmptyOrUnreadable : ClipReadOutcome
            data class ExternalText(val text: String, val timestamp: Long) : ClipReadOutcome
        }

        private fun readClipOutcome(context: Context, cm: ClipboardManager): ClipReadOutcome {
            val desc = cm.primaryClipDescription ?: return ClipReadOutcome.EmptyOrUnreadable
            if (isOwnClipboardDescription(desc)) return ClipReadOutcome.OwnTagged
            val clip = cm.primaryClip ?: return ClipReadOutcome.EmptyOrUnreadable
            if (isOwnClipboardDescription(clip.description)) return ClipReadOutcome.OwnTagged
            if (clip.itemCount == 0) return ClipReadOutcome.EmptyOrUnreadable
            val text = clip.getItemAt(0).coerceToText(context)?.toString().orEmpty()
            if (text.isEmpty()) return ClipReadOutcome.EmptyOrUnreadable
            val clipTs = clip.description?.timestamp ?: desc.timestamp
            return ClipReadOutcome.ExternalText(text, clipTs)
        }

        internal fun extractPublishableLocalClipboard(
            context: Context,
            cm: ClipboardManager,
            connected: Boolean
        ): String? {
            if (!connected) return null
            return when (val outcome = readClipOutcome(context, cm)) {
                is ClipReadOutcome.ExternalText -> outcome.text
                ClipReadOutcome.OwnTagged, ClipReadOutcome.EmptyOrUnreadable -> null
            }
        }
    }

    internal class LocalClipboardPublishGuard {
        private var lastPublishedClipText: String = ""
        private var lastPublishedClipAtMs: Long = 0L
        private var lastPublishedClipTimestamp: Long = 0L
        private var observedOwnWriteGen: Long = 0L

        fun reset() {
            lastPublishedClipText = ""
            lastPublishedClipAtMs = 0L
            lastPublishedClipTimestamp = 0L
            observedOwnWriteGen = 0L
        }

        fun resolvePublishable(
            context: Context,
            cm: ClipboardManager,
            connected: Boolean,
            nowMs: Long = SystemClock.elapsedRealtime()
        ): String? {
            if (synchronized(ownClipLock) { ownWriteDepth > 0 }) return null
            if (!connected) {
                // Without reading `primaryClip` (no privacy toast), invalidate fallback own-write
                // suppression if the clipboard changed to a non-Unbezel clip or was cleared while
                // disconnected so a later explicit copy after reconnect is never dropped.
                if (!isOwnClipboardDescription(cm.primaryClipDescription)) {
                    clearOwnClipboardState()
                    reset()
                }
                return null
            }
            val (text, clipTs) = when (val outcome = readClipOutcome(context, cm)) {
                ClipReadOutcome.OwnTagged -> return null
                ClipReadOutcome.EmptyOrUnreadable -> {
                    clearOwnClipboardState()
                    reset()
                    return null
                }
                is ClipReadOutcome.ExternalText -> outcome.text to outcome.timestamp
            }
            val digestHex = sha256Hex(text)
            val (isOwnTextEcho, ownGen) = synchronized(ownClipLock) {
                pruneExpiredOwnWritesLocked(nowMs)
                val matchesRecentWindow = recentOwnWrites.any { it.digestHex == digestHex }
                val matchesExactStrippedClip =
                    clipTs > 0L &&
                        clipTs == matchedOwnClipTimestamp &&
                        matchedOwnDigestHex == digestHex
                if (matchesRecentWindow || matchesExactStrippedClip) {
                    if (clipTs > 0L) {
                        matchedOwnDigestHex = digestHex
                        matchedOwnClipTimestamp = clipTs
                    }
                    true to ownWriteGeneration
                } else {
                    recentOwnWrites.clear()
                    matchedOwnDigestHex = ""
                    matchedOwnClipTimestamp = 0L
                    false to ownWriteGeneration
                }
            }
            if (isOwnTextEcho) return null
            if (ownGen != observedOwnWriteGen) {
                // An Unbezel write replaced the clipboard since our last local publish; drop stale
                // local dedup state so a genuine re-copy of earlier text is not suppressed.
                lastPublishedClipText = ""
                lastPublishedClipAtMs = 0L
                lastPublishedClipTimestamp = 0L
                observedOwnWriteGen = ownGen
            }
            if (text == lastPublishedClipText && clipTs > 0L && clipTs == lastPublishedClipTimestamp) {
                return null
            }
            if (shouldSuppressDuplicateLocalPublish(text, nowMs, lastPublishedClipText, lastPublishedClipAtMs)) {
                if (clipTs > 0L) {
                    lastPublishedClipTimestamp = clipTs
                }
                return null
            }
            lastPublishedClipText = text
            lastPublishedClipAtMs = nowMs
            lastPublishedClipTimestamp = clipTs
            return text
        }
    }

    private val mainHandler = Handler(Looper.getMainLooper())
    private val decodeExecutor = Executors.newFixedThreadPool(2) { r ->
        Thread(r, "unbezel-media-decode").apply { isDaemon = true }
    }
    private val uspFrameExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "unbezel-usp-frame").apply { isDaemon = true }
    }
    private data class PendingUspFrame(
        val bitmap: Bitmap,
        val seq: Long,
        val sessionId: Long,
        val logicalWidth: Int,
        val logicalHeight: Int,
    )

    private val uspPullScheduled = AtomicBoolean(false)
    private var uspRgbaBuffer: ByteBuffer? = null
    private val uspMetaOut = IntArray(9)
    @Volatile private var lastUspFrameSeq: Long = 0L
    @Volatile private var pendingUspFrame: PendingUspFrame? = null
    private var nsdManager: NsdDiscoveryManager? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var smsInboxObserver: OtpSyncManager.SmsInboxObserver? = null
    private val clipboardPublishGuard = LocalClipboardPublishGuard()
    @Volatile private var initializedRole: String? = null
    @Volatile private var currentEngineId: Long = 0L
    @Volatile private var engineGeneration = 0L
    @Volatile private var lastAccessibilityWarnAtMs: Long = 0L
    @Volatile private var enhancedTouchDown = false
    private val prefs by lazy { getSharedPreferences(PREFS_NAME, MODE_PRIVATE) }
    private var personalPort = 0
    private var personalProtocol = 0
    private var nearby: List<DiscoveredDesktopPeer>? = null
    private var lastShortcutMembersKey: String = ""

    private val networkInterfaceEpoch = AtomicLong(0L)
    private var networkCallbackRegistered = false
    private var networkInitialSignalSeen = false
    private val networkChangeDebouncer = Runnable {
        if (initializedRole == null) return@Runnable
        val epoch = networkInterfaceEpoch.incrementAndGet()
        UnbezelState.lanIp = UnbezelNative.nativeDetectLanIp().ifBlank { UnbezelState.lanIp }
        MobileActions.notifyNetworkChanged(epoch)
    }

    private fun scheduleNetworkChangeNotification() {
        if (!networkInitialSignalSeen) {
            networkInitialSignalSeen = true
            return
        }
        mainHandler.removeCallbacks(networkChangeDebouncer)
        mainHandler.postDelayed(networkChangeDebouncer, NETWORK_CHANGE_DEBOUNCE_MS)
    }

    private val networkCallback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = scheduleNetworkChangeNotification()
        override fun onLost(network: Network) = scheduleNetworkChangeNotification()
        override fun onCapabilitiesChanged(network: Network, networkCapabilities: NetworkCapabilities) =
            scheduleNetworkChangeNotification()
        override fun onLinkPropertiesChanged(network: Network, linkProperties: LinkProperties) =
            scheduleNetworkChangeNotification()
    }

    private var audioCallbackRegistered = false
    private val audioDeviceCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
            if (addedDevices.isNullOrEmpty()) return
            val hasHeadphones = addedDevices.any { it.isSink && isHeadphoneOutputType(it.type) }
            if (!hasHeadphones) return
            if (!prefs.getBoolean(MainActivity.KEY_AUTO_UNMUTE_HEADPHONES, false)) return
            val stream = UnbezelState.snapshot.value.remote.stream
            if (stream.active && stream.audioSupported && stream.audioMuted) {
                if (MobileActions.setRemoteAudioMuted(false)) {
                    UnbezelState.emitNotice("info", "已连接耳机，自动开启远端声音")
                }
            }
        }
    }

    private fun advertisePersonal() {
        if (personalPort > 0) {
            nsdManager?.registerService(deviceId, UnbezelState.fingerprint, personalPort, personalProtocol)
        }
    }

    private val discoveryObserver: () -> Unit = {
        val peers = UnbezelState.snapshotPeers()
        if (personalPort > 0 && peers != nearby) {
            nearby = peers
            MobileActions.setNearbyPeers(peers)
        }
    }

    private val deviceId: String by lazy {
        val raw = (Build.MODEL ?: "android").lowercase(Locale.US).replace(Regex("[^a-z0-9]+"), "-")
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
        val text = clipboardPublishGuard.resolvePublishable(
            context = this,
            cm = cm,
            connected = UnbezelState.isConnected,
        )
        if (text != null) {
            UnbezelNative.nativePushClipboard(text, manual = false)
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
            runCatching { contentResolver.unregisterContentObserver(smsInboxObserver!!) }
            smsInboxObserver = null
        }
    }

    private data class Screen(
        val widthPx: Int,
        val heightPx: Int,
        val physWMm: Float,
        val physHMm: Float,
        val density: Float,
        val active: Boolean
    ) {
        val summary get() = "${widthPx}×${heightPx}px · ${physWMm.toInt()}×${physHMm.toInt()}mm"
    }

    private var reportedScreen: Screen? = null

    private val displayListener = object : DisplayManager.DisplayListener {
        override fun onDisplayAdded(displayId: Int) = Unit
        override fun onDisplayRemoved(displayId: Int) = Unit
        override fun onDisplayChanged(displayId: Int) {
            if (displayId == Display.DEFAULT_DISPLAY) reportScreen()
        }
    }

    private val screenPowerReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) = reportScreen()
    }

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
        getSystemService(DisplayManager::class.java)
            .registerDisplayListener(displayListener, mainHandler)
        ContextCompat.registerReceiver(
            this,
            screenPowerReceiver,
            IntentFilter(Intent.ACTION_SCREEN_ON).apply { addAction(Intent.ACTION_SCREEN_OFF) },
            ContextCompat.RECEIVER_NOT_EXPORTED
        )
        discardLegacyConnections(prefs)
        UnbezelState.addListener(discoveryObserver)
        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        cm.addPrimaryClipChangedListener(clipListener)
        refreshSmsInboxObserver()
        runCatching {
            val cmNet = getSystemService(ConnectivityManager::class.java)
            cmNet?.registerDefaultNetworkCallback(networkCallback)
            networkCallbackRegistered = cmNet != null
        }
        runCatching {
            val am = getSystemService(AudioManager::class.java)
            am?.registerAudioDeviceCallback(audioDeviceCallback, mainHandler)
            audioCallbackRegistered = am != null
        }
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
        startForegroundCompat(UnbezelState.snapshot.value.notificationText)
        val role = intent?.getStringExtra(EXTRA_ROLE)
            ?: if (prefs.getBoolean("control_role", true)) "control" else "pocket"
        val allowAgent = intent?.getBooleanExtra(EXTRA_ALLOW_AGENT, false) ?: false

        if (initializedRole == null || intent?.action == null) ensureNativeInit(role)
        if (initializedRole == null) return START_STICKY

        when (intent?.action) {
            null, ACTION_RESUME -> {
                refreshSmsInboxObserver()
                if (prefs.getBoolean(MainActivity.KEY_ENHANCED_MODE, false)) {
                    EnhancedShellManager.refreshStatusAsync(applicationContext)
                }
                MobileActions.setAppForeground(UnbezelState.appVisible)
                MobileActions.refresh()
            }
            ACTION_SET_FOREGROUND -> {
                val fg = intent.getBooleanExtra(EXTRA_FOREGROUND, UnbezelState.appVisible)
                MobileActions.setAppForeground(fg)
            }
            ACTION_REFRESH_OTP -> refreshSmsInboxObserver()
            ACTION_SET_ALLOW_AGENT -> {
                ensureNativeInit(role)
                prefs.edit { putBoolean(MainActivity.KEY_ALLOW_AGENT, allowAgent) }
                syncRemotePermissionsToNative()
            }
            ACTION_SYNC_PERMISSIONS -> {
                ensureNativeInit(role)
                syncRemotePermissionsToNative()
            }
            ACTION_PUSH_CLIPBOARD -> {
                if (!UnbezelState.isConnected) {
                    UnbezelState.emitNotice("warn", "请先连接自己的设备")
                    return START_STICKY
                }
                val text = readLocalClipboardText()
                if (text.isNotEmpty()) {
                    val pushed = UnbezelNative.nativePushClipboard(text, manual = true)
                    MobileActions.reportClipboardPush(
                        ok = pushed,
                        charCount = if (pushed) text.length else 0
                    )
                } else {
                    MobileActions.reportClipboardPush(ok = false, charCount = 0)
                }
            }
            ACTION_SEND_FILE -> {
                val target = intent.getStringExtra(EXTRA_ROUTE).orEmpty()
                val path = intent.getStringExtra(EXTRA_FILE_PATH).orEmpty()
                MobileActions.sendFile(expectedTarget = target, path = path)
            }
            ACTION_TAKE_SHELF -> {
                val payloadId = intent.getLongExtra(EXTRA_PAYLOAD_ID, -1L)
                if (payloadId >= 0L) {
                    MobileActions.takeShelf(payloadId)
                }
            }
            ACTION_REFRESH_DISCOVERY -> {
                ensureNativeInit(role)
                UnbezelState.lanIp = UnbezelNative.nativeDetectLanIp().ifBlank { UnbezelState.lanIp }
                nsdManager?.stopAll()
                nsdManager = NsdDiscoveryManager(this, deviceId).apply { startDiscovery() }
                advertisePersonal()
                MobileActions.refresh()
            }
            else -> ensureNativeInit(role)
        }
        return START_STICKY
    }

    override fun onDestroy() {
        mainHandler.removeCallbacks(networkChangeDebouncer)
        if (networkCallbackRegistered) {
            runCatching { getSystemService(ConnectivityManager::class.java)?.unregisterNetworkCallback(networkCallback) }
            networkCallbackRegistered = false
        }
        if (audioCallbackRegistered) {
            runCatching { getSystemService(AudioManager::class.java)?.unregisterAudioDeviceCallback(audioDeviceCallback) }
            audioCallbackRegistered = false
        }
        getSystemService(DisplayManager::class.java).unregisterDisplayListener(displayListener)
        unregisterReceiver(screenPowerReceiver)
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
        EnhancedShellManager.shutdown()
        shutdownEngine()
        uspFrameExecutor.shutdownNow()
        decodeExecutor.shutdownNow()
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun shutdownEngine() {
        initializedRole = null
        reportedScreen = null
        currentEngineId = 0L
        personalPort = 0
        AppUpdater.removeListener(updateReporter)
        lastUpdateReport = null
        enhancedTouchDown = false
        lastUspFrameSeq = 0L
        pendingUspFrame = null
        clearOwnClipboardState()
        clipboardPublishGuard.reset()
        UnbezelNative.nativeReleaseAllInput()
        UnbezelNative.nativeSetEnhancedDaemonEndpoint("", "")
        UnbezelNative.nativeShutdown()
        ++engineGeneration
        UnbezelAccessibilityService.instance?.hideCursor()
        UnbezelState.resetRuntimeSnapshot(preserveReceivedFiles = true)
    }

    private fun syncInboxFilesAsync(inboxDir: File, generation: Long) {
        decodeExecutor.execute {
            val fmt = SimpleDateFormat("HH:mm:ss", Locale.US)
            val files = runCatching {
                inboxDir.walkTopDown()
                    .filter { it.isFile && !it.isHidden && !it.name.endsWith(".part") && !it.name.startsWith(".") }
                    .sortedByDescending { it.lastModified() }
                    .take(20)
                    .map { f ->
                        mapOf<String, Any?>(
                            "name" to f.name,
                            "saved_path" to f.absolutePath,
                            "bytes" to f.length(),
                            "blake3" to "",
                            "time_text" to fmt.format(Date(f.lastModified())),
                        )
                    }
                    .toList()
            }.getOrDefault(emptyList())
            if (files.isNotEmpty() && generation == engineGeneration && initializedRole != null) {
                MobileActions.syncReceivedFiles(files)
            }
        }
    }

    private fun ensureNativeInit(role: String) {
        if (initializedRole == role) return
        if (initializedRole != null) {
            val personal = UnbezelState.snapshot.value.personal
            if (personal.pairing || personal.pending != null) return
            nsdManager?.unregisterService()
            shutdownEngine()
        }
        val screen = currentScreen()
        val inboxDir = File(
            getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: filesDir,
            "Unbezel"
        ).apply { mkdirs() }

        val raw = UnbezelNative.nativeInit(
            deviceId = deviceId,
            widthPx = screen.widthPx,
            heightPx = screen.heightPx,
            physWMm = screen.physWMm,
            physHMm = screen.physHMm,
            scaleFactor = screen.density,
            role = role,
            inboxDir = inboxDir.absolutePath,
            callback = this
        )
        val obj = JSONObject(raw)
        if (obj.optBoolean("ok")) {
            initializedRole = role
            currentEngineId = obj.optLong("engine_id", 0L)
            UnbezelState.localDeviceId = deviceId
            UnbezelState.localDeviceName = Build.MODEL.orEmpty().ifBlank { "Android" }
            reportScreen()
            UnbezelState.lanIp = UnbezelNative.nativeDetectLanIp().ifBlank { "未检测到局域网 IP" }
            UnbezelState.fingerprint = obj.optString("fingerprint", "")
            val info = obj.getJSONObject("personal")
            personalPort = info.getInt("port")
            personalProtocol = info.getInt("protocol")
            obj.optJSONObject("snapshot")?.let { snapJson ->
                runCatching {
                    MobileJson.decodeFromString(MobileUiSnapshot.serializer(), snapJson.toString())
                }.onSuccess { UnbezelState.updateSnapshot(it) }
            }
            AppUpdater.addListener(updateReporter)
            nearby = null
            syncRemotePermissionsToNative()
            MobileActions.setAppForeground(UnbezelState.appVisible)
            if (prefs.getBoolean(MainActivity.KEY_AWAY_DESKTOP_NOTIFICATIONS, false)) {
                MobileActions.setAwayDesktopNotifications(true)
            }
            advertisePersonal()
            val peers = UnbezelState.snapshotPeers()
            if (peers.isNotEmpty()) {
                nearby = peers
                MobileActions.setNearbyPeers(peers)
            }
            syncInboxFilesAsync(inboxDir, engineGeneration)
        } else {
            UnbezelState.emitNotice("error", "无法读取本机身份或启动服务，请检查存储和网络")
            UnbezelState.appendLog("error", "原生引擎初始化失败: ${obj.optString("error")}")
        }
    }

    /** Tells the engine, and through it the computers, about the screen as it is now. */
    private fun reportScreen() {
        if (initializedRole == null) return
        val screen = currentScreen()
        if (screen == reportedScreen) return
        reportedScreen = screen
        UnbezelState.displaySummary = screen.summary
        UnbezelNative.nativeSetScreen(
            widthPx = screen.widthPx,
            heightPx = screen.heightPx,
            physWMm = screen.physWMm,
            physHMm = screen.physHMm,
            scaleFactor = screen.density,
            active = screen.active
        )
    }

    private fun currentScreen(): Screen {
        val display = getSystemService(DisplayManager::class.java).getDisplay(Display.DEFAULT_DISPLAY)
        val dm = DisplayMetrics().apply { setTo(resources.displayMetrics) }
        @Suppress("DEPRECATION")
        display?.getRealMetrics(dm)
        // The densities describe the panel in its natural orientation, while the pixel size
        // follows the rotation. Swapping them keeps the millimetres identical after a turn.
        val turned = display?.rotation == Surface.ROTATION_90 || display?.rotation == Surface.ROTATION_270
        val xdpi = if (turned) dm.ydpi else dm.xdpi
        val ydpi = if (turned) dm.xdpi else dm.ydpi
        val widthPx = dm.widthPixels.coerceAtLeast(1)
        val heightPx = dm.heightPixels.coerceAtLeast(1)
        val known = xdpi > 40f && ydpi > 40f
        val upright = widthPx <= heightPx
        return Screen(
            widthPx = widthPx,
            heightPx = heightPx,
            physWMm = if (known) widthPx / xdpi * 25.4f else if (upright) 70f else 150f,
            physHMm = if (known) heightPx / ydpi * 25.4f else if (upright) 150f else 70f,
            density = dm.density,
            // False while an always-on display shows the time: input would go nowhere.
            active = getSystemService(PowerManager::class.java).isInteractive
        )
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

    private fun buildNotification(text: String): Notification {
        val pending = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Unbezel")
            .setContentText(text)
            .setSmallIcon(R.mipmap.unbezel)
            .setContentIntent(pending)
            .setOngoing(true)
            .build()
    }

    private fun startForegroundCompat(text: String) {
        val notif = buildNotification(text)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE)
        } else {
            startForeground(NOTIF_ID, notif)
        }
    }

    private fun refreshNotification(text: String) {
        mainHandler.post {
            try {
                val nm = getSystemService(NotificationManager::class.java)
                nm.notify(NOTIF_ID, buildNotification(text))
            } catch (_: Throwable) {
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
                val info = mapOf(
                    "current" to AppUpdater.currentAppVersion(this).trimStart('v', 'V'),
                    "stage" to stage,
                    "channel" to AppUpdater.channel,
                    "at_ms" to AppUpdater.reportedAt,
                    "available" to next,
                    "installable" to false,
                )
                if (MobileActions.reportUpdate(info)) lastUpdateReport = key
            }
        }
    }

    // --- UnbezelCallback invoked from Rust JNI threads ---

    override fun onStateJson(json: String) {
        val generation = engineGeneration
        mainHandler.post {
            if (initializedRole == null || generation != engineGeneration) return@post
            val event = runCatching { JSONObject(json) }.getOrNull() ?: return@post
            val eventEngineId = event.optLong("engine_id", 0L)
            if (eventEngineId > 0L && currentEngineId > 0L && eventEngineId != currentEngineId) {
                return@post
            }
            when (event.optString("type")) {
                "ui_snapshot" -> {
                    val snapObj = event.optJSONObject("snapshot") ?: return@post
                    runCatching {
                        MobileJson.decodeFromString(MobileUiSnapshot.serializer(), snapObj.toString())
                    }.onSuccess { snap ->
                        val prevTarget = UnbezelState.snapshot.value.remote.viewTarget
                        if (UnbezelState.updateSnapshot(snap)) {
                            refreshNotification(snap.notificationText)
                            val shortcutKey = snap.personal.members.joinToString("|") {
                                "${it.fingerprint}:${it.displayName}:${it.paused}:${it.reachable}:${it.online}:${it.platformKind}"
                            }
                            if (shortcutKey != lastShortcutMembersKey) {
                                lastShortcutMembersKey = shortcutKey
                                WorkspaceShortcuts.refreshDynamicShortcuts(this, snap.personal.members)
                            }
                            if (snap.remote.viewTarget != prevTarget && prevTarget != null) {
                                pendingUspFrame = null
                            }
                            promotePendingUspFrameIfReady(snap)
                        }
                    }
                }
                "remote_frame" -> {
                    val route = event.optString("route", "")
                    val reqId = event.optLong("request_id", -1L)
                    val frameSeq = event.optLong("frame_seq", 0L)
                    val b64 = event.optString("png_base64", "")
                    val expectedEngineId = currentEngineId
                    if (route.isEmpty() || frameSeq <= 0L) return@post
                    decodeExecutor.execute {
                        val bmp = if (b64.isEmpty()) null else runCatching {
                            val bytes = Base64.decode(b64, Base64.DEFAULT)
                            BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                        }.getOrNull()
                        mainHandler.post {
                            if (generation != engineGeneration || currentEngineId != expectedEngineId) return@post
                            val remote = UnbezelState.snapshot.value.remote
                            if (remote.viewTarget != route || remote.requestSeq != reqId) return@post
                            if (bmp != null) {
                                UnbezelState.setRemoteScreenshot(RemoteScreenshotFrame(bmp, route, frameSeq))
                                MobileActions.confirmRemoteFrame(route, reqId, frameSeq)
                            } else {
                                UnbezelState.setRemoteScreenshot(null)
                                MobileActions.failRemoteFrame(route, reqId, frameSeq, "画面解码失败，请点击刷新重试")
                            }
                        }
                    }
                }
                "clear_remote_frame" -> {
                    pendingUspFrame = null
                    UnbezelState.setRemoteScreenshot(null)
                }
                "table_preview" -> {
                    val key = event.optString("key", "")
                    val b64 = event.optString("image_base64", "")
                    val expectedEngineId = currentEngineId
                    if (key.isNotEmpty() && b64.isNotEmpty()) {
                        decodeExecutor.execute {
                            val bmp = runCatching {
                                val bytes = Base64.decode(b64, Base64.DEFAULT)
                                BitmapFactory.decodeByteArray(bytes, 0, bytes.size)
                            }.getOrNull()
                            if (bmp != null) {
                                mainHandler.post {
                                    if (generation == engineGeneration && currentEngineId == expectedEngineId) {
                                        UnbezelState.putTablePreview(key, bmp)
                                    }
                                }
                            }
                        }
                    }
                }
                "notice" -> {
                    val level = event.optString("level", "info")
                    val message = event.optString("message", "")
                    UnbezelState.emitNotice(level, message)
                    maybePostAwayDesktopNotificationFromNotice(message)
                }
                "away_desktop_notification" -> {
                    val snap = UnbezelState.snapshot.value
                    if (!UnbezelState.appVisible && snap.awayDesktopNotificationsEnabled) {
                        val target = event.optString("target", "").ifBlank {
                            event.optString("fingerprint", "")
                        }
                        val sourceName = event.optString("source_name", "个人桌面")
                        val appName = event.optString("app_name", "重要提醒")
                        val resolved = target.ifBlank {
                            snap.personal.members.firstOrNull {
                                it.displayName.equals(sourceName, ignoreCase = true)
                            }?.let { it.route ?: it.fingerprint }.orEmpty()
                        }
                        if (resolved.isNotBlank()) {
                            DesktopNotifications.showAwayAlert(this, resolved, sourceName, appName)
                        }
                    }
                }
                "staged_cleanup" -> {
                    val path = event.optString("path", "")
                    if (path.isNotEmpty()) {
                        val file = File(path)
                        val dir = file.parentFile
                        if (dir != null && dir.parentFile == File(cacheDir, "UnbezelTable") &&
                            runCatching { java.util.UUID.fromString(dir.name) }.isSuccess
                        ) {
                            file.delete()
                            dir.delete()
                        }
                    }
                }
                "table_arrived" -> if (!UnbezelState.appVisible) {
                    TableNotifications.show(
                        this,
                        circle = event.optString("circle"),
                        title = event.optString("title"),
                        message = event.optString("message"),
                    )
                }
                "check_update" -> AppUpdater.checkForUpdates(this, manual = false)
                "listener" -> {
                    val port = event.optInt("port", 0)
                    if (port in 1..65535) {
                        personalPort = port
                        advertisePersonal()
                    }
                }
                "relay_uri_exported" -> {
                    val uri = event.optString("uri", "")
                    if (uri.isNotBlank()) {
                        runCatching {
                            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                            writeOwnClipboard(cm, "Unbezel 跨网配置", uri, sensitive = true)
                            UnbezelState.emitNotice("ok", "已复制跨网配置链接")
                        }.onFailure {
                            UnbezelState.emitNotice("error", "复制跨网配置链接失败")
                        }
                    }
                }
            }
        }
    }

    private fun promotePendingUspFrameIfReady(snap: MobileUiSnapshot) {
        val pending = pendingUspFrame ?: return
        val remote = snap.remote
        val streamBusy = remote.stream.active || remote.stream.connecting || remote.stream.waking
        val sessionMismatch = remote.stream.sessionId > 0L &&
            pending.sessionId > 0L &&
            remote.stream.sessionId != pending.sessionId
        if (!streamBusy || sessionMismatch) {
            pendingUspFrame = null
            return
        }
        val target = remote.viewTarget ?: return
        pendingUspFrame = null
        if (UnbezelState.remoteScreenshot.value == null) {
            if (pending.seq > lastUspFrameSeq) {
                lastUspFrameSeq = pending.seq
            }
            UnbezelState.setRemoteScreenshot(
                RemoteScreenshotFrame(
                    bitmap = pending.bitmap,
                    route = target,
                    frameSeq = pending.seq,
                    isUspLive = true,
                    logicalWidth = pending.logicalWidth,
                    logicalHeight = pending.logicalHeight,
                    sessionId = pending.sessionId,
                ),
            )
        }
    }

    private fun maybePostAwayDesktopNotificationFromNotice(message: String) {
        if (UnbezelState.appVisible) return
        val snap = UnbezelState.snapshot.value
        if (!snap.awayDesktopNotificationsEnabled) return
        val sepIdx = message.indexOf(" · ")
        if (sepIdx <= 0) return
        val sourceName = message.substring(0, sepIdx).trim()
        val appMeta = message.substring(sepIdx + 3).trim()
        if (sourceName.isEmpty() || appMeta.isEmpty()) return
        val matched = snap.personal.members.firstOrNull { m ->
            !m.paused && m.platformKind != "mobile" && m.displayName.equals(sourceName, ignoreCase = true)
        } ?: return
        val targetKey = matched.route ?: matched.fingerprint
        DesktopNotifications.showAwayAlert(this, targetKey, matched.displayName, appMeta)
    }

    override fun onUspFrameReady(
        sessionId: Long,
        frameId: Int,
        width: Int,
        height: Int,
        logicalWidth: Int,
        logicalHeight: Int,
    ) {
        if (initializedRole == null) return
        // Zero-copy SurfaceView + EGL/GLES3 presentation is active: never copy RGBA8 to CPU Bitmap.
        if (UnbezelState.videoSurfaceAttached.value) return
        if (!uspPullScheduled.compareAndSet(false, true)) return
        val generation = engineGeneration
        val expectedEngineId = currentEngineId
        runCatching {
            uspFrameExecutor.execute {
                uspPullScheduled.set(false)
                if (initializedRole == null || generation != engineGeneration || currentEngineId != expectedEngineId) {
                    return@execute
                }
                var buf = uspRgbaBuffer
                var seq = UnbezelNative.nativeCopyLatestUspFrame(buf, uspMetaOut)
                if (seq < 0L) {
                    val needed = (-seq).coerceAtMost(64L * 1024L * 1024L).toInt()
                    if (needed <= 0) return@execute
                    buf = ByteBuffer.allocateDirect(needed)
                    uspRgbaBuffer = buf
                    seq = UnbezelNative.nativeCopyLatestUspFrame(buf, uspMetaOut)
                }
                if (seq <= 0L || seq == lastUspFrameSeq || buf == null) return@execute
                val frameW = uspMetaOut[1]
                val frameH = uspMetaOut[2]
                val logicalW = uspMetaOut[3].takeIf { it > 0 } ?: frameW
                val logicalH = uspMetaOut[4].takeIf { it > 0 } ?: frameH
                val byteLen = uspMetaOut[6]
                val frameSessionId = (uspMetaOut[7].toLong() and 0xFFFF_FFFFL) or (uspMetaOut[8].toLong() shl 32)
                if (frameW <= 0 || frameH <= 0 || byteLen < frameW * frameH * 4) return@execute

                // Reject stale frames from a superseded stream session before decoding.
                val preRemote = UnbezelState.snapshot.value.remote
                if (preRemote.stream.sessionId > 0L && frameSessionId > 0L && frameSessionId != preRemote.stream.sessionId) {
                    return@execute
                }

                val bmp = runCatching {
                    buf.position(0)
                    buf.limit(frameW * frameH * 4)
                    Bitmap.createBitmap(frameW, frameH, Bitmap.Config.ARGB_8888).apply {
                        copyPixelsFromBuffer(buf)
                    }
                }.getOrNull() ?: return@execute

                if (generation != engineGeneration || currentEngineId != expectedEngineId) return@execute
                val remote = UnbezelState.snapshot.value.remote
                if (remote.stream.sessionId > 0L && frameSessionId > 0L && frameSessionId != remote.stream.sessionId) {
                    return@execute
                }
                val route = remote.viewTarget
                if (route != null) {
                    // Only advance lastUspFrameSeq once viewTarget & session are verified,
                    // preventing frame 1 drops on static desktops or cross-session bleed.
                    lastUspFrameSeq = seq
                    pendingUspFrame = null
                    UnbezelState.setRemoteScreenshot(
                        RemoteScreenshotFrame(
                            bitmap = bmp,
                            route = route,
                            frameSeq = seq,
                            isUspLive = true,
                            logicalWidth = logicalW,
                            logicalHeight = logicalH,
                            sessionId = frameSessionId,
                        ),
                    )
                } else if (remote.stream.active || remote.stream.connecting || remote.stream.waking) {
                    // Buffer frame 1 until the authoritative ui_snapshot attaches viewTarget.
                    pendingUspFrame = PendingUspFrame(
                        bitmap = bmp,
                        seq = seq,
                        sessionId = frameSessionId,
                        logicalWidth = logicalW,
                        logicalHeight = logicalH,
                    )
                }
            }
        }.onFailure {
            uspPullScheduled.set(false)
        }
    }

    override fun onLog(level: String, message: String) {
        UnbezelState.appendLog(level, message, mirrorToNative = false)
        if (level == "error") {
            UnbezelState.emitNotice("error", message)
        }
    }

    override fun onPointerMove(xPx: Float, yPx: Float, visible: Boolean) {
        if (initializedRole != "control") return
        val enhancedReady = EnhancedShellManager.isReady()
        if (enhancedReady && enhancedTouchDown) {
            EnhancedShellManager.injectTouchAsync("move", xPx, yPx)
        }
        val acc = UnbezelAccessibilityService.instance
        if (acc != null) {
            acc.movePointer(xPx, yPx, visible)
            return
        }
        if (visible && !enhancedReady) {
            val now = SystemClock.elapsedRealtime()
            if (now - lastAccessibilityWarnAtMs >= 15_000L) {
                lastAccessibilityWarnAtMs = now
                UnbezelState.appendLog("warn", "收到电脑跨屏鼠标，但无障碍服务未开启，无法显示光标")
                UnbezelState.emitNotice("warn", "无障碍服务未开启，跨屏鼠标无法显示，请前往无障碍设置开启 Unbezel")
            }
        }
    }

    private fun syncEnhancedDaemonEndpointToNative(ready: Boolean) {
        val endpoint = if (ready) EnhancedShellManager.currentEndpoint() else null
        if (endpoint != null) {
            UnbezelNative.nativeSetEnhancedDaemonEndpoint(endpoint.first, endpoint.second)
        } else {
            UnbezelNative.nativeSetEnhancedDaemonEndpoint("", "")
        }
    }

    private fun syncRemotePermissionsToNative() {
        val allowAgent = prefs.getBoolean(MainActivity.KEY_ALLOW_AGENT, false)
        val allowFileAccess = prefs.getBoolean(MainActivity.KEY_ALLOW_FILE_ACCESS, false)
        val enhancedEnabled = prefs.getBoolean(MainActivity.KEY_ENHANCED_MODE, false)
        val allowCommandExec = enhancedEnabled && prefs.getBoolean(MainActivity.KEY_ALLOW_COMMAND_EXEC, false)

        EnhancedShellManager.configure(applicationContext, enabled = enhancedEnabled) { ready ->
            if (initializedRole != null) {
                syncEnhancedDaemonEndpointToNative(ready)
                UnbezelNative.nativeSetEnhancedModeReady(ready)
                pushRemotePermissionPolicy(
                    allowAgent = prefs.getBoolean(MainActivity.KEY_ALLOW_AGENT, false),
                    allowFileAccess = prefs.getBoolean(MainActivity.KEY_ALLOW_FILE_ACCESS, false),
                    allowCommandExec = prefs.getBoolean(MainActivity.KEY_ENHANCED_MODE, false) &&
                        prefs.getBoolean(MainActivity.KEY_ALLOW_COMMAND_EXEC, false),
                    enhancedReady = ready,
                )
            }
        }
        val readyNow = EnhancedShellManager.isReady()
        syncEnhancedDaemonEndpointToNative(readyNow)
        pushRemotePermissionPolicy(
            allowAgent = allowAgent,
            allowFileAccess = allowFileAccess,
            allowCommandExec = allowCommandExec,
            enhancedReady = readyNow,
        )
    }

    private fun pushRemotePermissionPolicy(
        allowAgent: Boolean,
        allowFileAccess: Boolean,
        allowCommandExec: Boolean,
        enhancedReady: Boolean,
    ) {
        if (initializedRole == null) return
        val roots = org.json.JSONArray()
        val inboxDir = File(
            getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS) ?: filesDir,
            "Unbezel"
        ).apply { mkdirs() }
        roots.put(inboxDir.absolutePath)
        if (allowFileAccess) {
            val publicDownloads = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
            if (publicDownloads != null && publicDownloads.exists()) {
                roots.put(publicDownloads.absolutePath)
            }
        }
        UnbezelNative.nativeSetRemotePermissions(
            allowAgent = allowAgent,
            fileRead = allowFileAccess,
            fileWrite = allowFileAccess,
            commandExec = allowCommandExec,
            enhancedReady = enhancedReady,
            allowedRootsJson = roots.toString(),
        )
    }

    override fun onMouseButton(xPx: Float, yPx: Float, button: Int, down: Boolean) {
        if (initializedRole != "control") return
        if (EnhancedShellManager.isReady()) {
            when (button) {
                0 -> {
                    enhancedTouchDown = down
                    EnhancedShellManager.injectTouchAsync(if (down) "down" else "up", xPx, yPx)
                }
                1, 3 -> if (down) {
                    EnhancedShellManager.injectGlobalActionAsync("back")
                }
                2 -> if (down) {
                    EnhancedShellManager.injectGlobalActionAsync("home")
                }
            }
            return
        }
        UnbezelAccessibilityService.instance?.handleMouseButton(xPx, yPx, button, down)
    }

    override fun onScroll(xPx: Float, yPx: Float, dx: Float, dy: Float) {
        if (initializedRole != "control") return
        if (EnhancedShellManager.isReady()) {
            EnhancedShellManager.injectScrollAsync(xPx, yPx, dx, dy)
            return
        }
        UnbezelAccessibilityService.instance?.handleScroll(xPx, yPx, dx, dy)
    }

    override fun onKey(keyName: String, down: Boolean) {
        if (initializedRole != "control") return
        if (EnhancedShellManager.isReady()) {
            EnhancedShellManager.injectKeyAsync(keyName, down)
            return
        }
        UnbezelAccessibilityService.instance?.handleKey(keyName, down)
    }

    override fun onTypeText(text: String) {
        if (initializedRole != "control") return
        if (EnhancedShellManager.isReady()) {
            val isPureAscii = text.all { it.code in 0x20..0x7E }
            if (!isPureAscii) {
                // Record synchronously before the UID 2000 shell daemon writes the system clipboard,
                // because the shell process cannot attach our processOriginToken to ClipDescription.extras.
                recordOwnClipboardWrite(text)
                // Populate local clipboard tagged as own-origin (no echo back to desktop) as backup
                // before the daemon injects KEYCODE_PASTE.
                mainHandler.post {
                    runCatching {
                        val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                        writeOwnClipboard(cm, "Unbezel", text, sensitive = false)
                    }
                }
            }
            EnhancedShellManager.injectTextAsync(text)
            return
        }
        UnbezelAccessibilityService.instance?.handleTypeText(text)
    }

    override fun onClipboardWrite(text: String, sensitive: Boolean, autoSync: Boolean) {
        mainHandler.post {
            val cm = getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
            writeOwnClipboard(
                cm = cm,
                label = if (sensitive) "Unbezel 验证码" else "Unbezel",
                text = text,
                sensitive = sensitive
            )
        }
    }

    override fun onFocusLost() {
        if (enhancedTouchDown) {
            enhancedTouchDown = false
        }
        if (EnhancedShellManager.isReady()) {
            EnhancedShellManager.cancelAllInputAsync()
        }
        UnbezelAccessibilityService.instance?.hideCursor()
    }

    override fun onScreenshotRequest(requestId: Long, maxWidth: Int) {
        val acc = UnbezelAccessibilityService.instance
        if (acc != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            acc.captureScreenAsync(requestId, maxWidth) { accErr ->
                if (EnhancedShellManager.isReady()) {
                    captureScreenWithDaemonAsync(requestId, maxWidth, accErr)
                } else {
                    UnbezelNative.nativeCompleteScreenshot(requestId, null, 0, 0, accErr)
                }
            }
            return
        }
        if (EnhancedShellManager.isReady()) {
            captureScreenWithDaemonAsync(
                requestId,
                maxWidth,
                "请先在 Android 系统设置中开启 Unbezel 无障碍服务或启用内置增强模式",
            )
            return
        }
        UnbezelNative.nativeCompleteScreenshot(
            requestId,
            null,
            0,
            0,
            "请先在 Android 系统设置中开启 Unbezel 无障碍服务（Android 11+），或开启内置增强模式"
        )
    }

    private fun captureScreenWithDaemonAsync(requestId: Long, maxWidth: Int, fallbackErr: String) {
        decodeExecutor.execute {
            val captured = EnhancedShellManager.captureScreenPng(maxWidth)
            if (captured != null) {
                val (w, h, bytes) = captured
                UnbezelNative.nativeCompleteScreenshot(requestId, bytes, w, h, "")
            } else {
                UnbezelNative.nativeCompleteScreenshot(
                    requestId,
                    null,
                    0,
                    0,
                    "$fallbackErr（增强模式 screencap 回退亦失败）",
                )
            }
        }
    }

    override fun onUiTreeRequest(requestId: Long, maxDepth: Int, includeInvisible: Boolean) {
        val acc = UnbezelAccessibilityService.instance
        if (acc != null) {
            acc.dumpUiTreeAsync(requestId, maxDepth, includeInvisible)
            return
        }
        if (EnhancedShellManager.isReady()) {
            val screen = currentScreen()
            decodeExecutor.execute {
                val res = EnhancedShellManager.dumpUiTreeViaUiautomator(
                    displayWidth = screen.widthPx,
                    displayHeight = screen.heightPx,
                    maxDepth = maxDepth,
                )
                res.onSuccess { json ->
                    UnbezelNative.nativeCompleteUiTree(requestId, json, "")
                }.onFailure { err ->
                    UnbezelNative.nativeCompleteUiTree(
                        requestId,
                        null,
                        err.message ?: "Enhanced UI tree dump failed",
                    )
                }
            }
            return
        }
        UnbezelNative.nativeCompleteUiTree(
            requestId,
            null,
            "请先在 Android 系统设置中开启 Unbezel 无障碍服务（或启用内置增强模式）",
        )
    }

    override fun onUiActionRequest(requestId: Long, actionJson: String) {
        val parsedKind = runCatching { JSONObject(actionJson).optString("kind") }.getOrDefault("")
        val parsedGlobal = runCatching { JSONObject(actionJson).optString("action") }.getOrDefault("")

        // When Enhanced Mode is active, global hardware keys execute sub-millisecond via InputManager
        // (working even on lock screens and without requiring AccessibilityService).
        if (parsedKind == "global_action" &&
            parsedGlobal in setOf("back", "home", "recents", "wake_screen", "lock_screen", "power_dialog")
        ) {
            if (EnhancedShellManager.isReady()) {
                decodeExecutor.execute {
                    val (ok, err) = EnhancedShellManager.executeUiActionViaDaemon(actionJson)
                    UnbezelNative.nativeCompleteUiAction(requestId, ok, err)
                }
                return
            } else if (parsedGlobal == "wake_screen") {
                UnbezelNative.nativeCompleteUiAction(
                    requestId,
                    false,
                    "唤醒息屏需要启用 Android 内置增强模式",
                )
                return
            }
        }

        val acc = UnbezelAccessibilityService.instance
        if (acc != null) {
            if (parsedKind == "open_app" || parsedKind == "open_url") {
                decodeExecutor.execute {
                    val obj = runCatching { JSONObject(actionJson) }.getOrNull()
                    val directErr = when (parsedKind) {
                        "open_app" -> AndroidUiAutomation.launchAppByPackage(
                            this,
                            obj?.optString("package").orEmpty().trim(),
                        )
                        "open_url" -> AndroidUiAutomation.openUrlIntent(
                            this,
                            obj?.optString("url").orEmpty().trim(),
                        )
                        else -> "unsupported"
                    }
                    if (directErr == null) {
                        UnbezelNative.nativeCompleteUiAction(requestId, true, "")
                    } else if (EnhancedShellManager.isReady()) {
                        val (ok, err) = EnhancedShellManager.executeUiActionViaDaemon(actionJson)
                        UnbezelNative.nativeCompleteUiAction(requestId, ok, err)
                    } else {
                        UnbezelNative.nativeCompleteUiAction(requestId, false, directErr)
                    }
                }
                return
            }
            acc.performUiActionAsync(requestId, actionJson)
            return
        }

        if (EnhancedShellManager.isReady()) {
            decodeExecutor.execute {
                val (ok, err) = EnhancedShellManager.executeUiActionViaDaemon(actionJson)
                UnbezelNative.nativeCompleteUiAction(requestId, ok, err)
            }
            return
        }

        UnbezelNative.nativeCompleteUiAction(
            requestId,
            false,
            "请先在 Android 系统设置中开启 Unbezel 无障碍服务（或启用内置增强模式）",
        )
    }

    override fun onCommandExecRequest(requestId: Long, requestJson: String) {
        val enhancedEnabled = prefs.getBoolean(MainActivity.KEY_ENHANCED_MODE, false)
        val allowCmd = prefs.getBoolean(MainActivity.KEY_ALLOW_COMMAND_EXEC, false)
        if (!enhancedEnabled || !allowCmd) {
            UnbezelNative.nativeCompleteCommandExec(
                requestId,
                null,
                "user_denied: 手机端未开启增强模式远程命令执行（Shell）",
            )
            return
        }
        if (!EnhancedShellManager.isReady()) {
            UnbezelNative.nativeCompleteCommandExec(
                requestId,
                null,
                "os_permission_missing: 内置增强守护进程未启动",
            )
            return
        }
        decodeExecutor.execute {
            EnhancedShellManager.execCommandJson(requestJson)
                .onSuccess { resJson ->
                    UnbezelNative.nativeCompleteCommandExec(requestId, resJson, "")
                }
                .onFailure { err ->
                    UnbezelNative.nativeCompleteCommandExec(
                        requestId,
                        null,
                        err.message ?: "Enhanced daemon command exec failed",
                    )
                }
        }
    }
}

/** Starts or resumes the engine with the saved role and permissions. */
internal fun Context.startUnbezelService(action: String?, extras: (Intent.() -> Unit)? = null) {
    val prefs = getSharedPreferences(MainActivity.PREFS_NAME, Context.MODE_PRIVATE)
    val role = if (prefs.getBoolean(MainActivity.KEY_CONTROL_ROLE, true)) "control" else "pocket"
    val intent = Intent(this, UnbezelService::class.java).apply {
        this.action = action
        putExtra(UnbezelService.EXTRA_ROLE, role)
        putExtra(UnbezelService.EXTRA_ALLOW_AGENT, prefs.getBoolean(MainActivity.KEY_ALLOW_AGENT, false))
        extras?.invoke(this)
    }
    ContextCompat.startForegroundService(this, intent)
}

internal fun discardLegacyConnections(prefs: android.content.SharedPreferences) {
    prefs.edit {
        remove("saved_computer")
        remove("last_target")
        remove("trusted_fingerprints")
    }
}
