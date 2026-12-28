package com.yomage.unbezel

import android.content.Context
import android.content.Intent
import android.os.Build
import android.provider.Settings
import android.util.Base64
import android.view.KeyEvent
import androidx.core.content.edit
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.json.JSONObject
import java.io.BufferedReader
import java.io.BufferedWriter
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.security.SecureRandom
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

enum class EnhancedShellStage {
    DISABLED,
    UNSUPPORTED_API,
    NEEDS_PAIRING,
    WAITING_WIRELESS_DEBUG,
    STARTING,
    READY,
}

data class EnhancedShellStatus(
    val enabledByUser: Boolean = false,
    val paired: Boolean = false,
    val stage: EnhancedShellStage = EnhancedShellStage.DISABLED,
    val uid: Int = -1,
    val pairingPort: Int? = null,
    val connectPort: Int? = null,
    val error: String? = null,
) {
    val isReady: Boolean
        get() = enabledByUser && stage == EnhancedShellStage.READY

    val accountLabel: String
        get() = when (uid) {
            0 -> "root (UID 0)"
            2000 -> "shell (UID 2000)"
            else -> if (uid >= 0) "UID $uid" else "未连接"
        }

    val summaryText: String
        get() = when {
            !enabledByUser -> "未开启 · 默认模式仅使用无障碍服务，免调试免 Root"
            stage == EnhancedShellStage.READY ->
                "已就绪 · $accountLabel（内置守护进程，无线调试可关闭）"
            stage == EnhancedShellStage.STARTING -> "正在启动内置增强守护进程…"
            stage == EnhancedShellStage.UNSUPPORTED_API ->
                "本机低于 Android 11，无线调试自启动需 Android 11+（支持 Root 一键启动）"
            stage == EnhancedShellStage.NEEDS_PAIRING ->
                when {
                    !error.isNullOrBlank() -> error
                    pairingPort != null ->
                        "已发现配对端口 $pairingPort · 请保持系统弹窗打开并在通知栏输入 6 位配对码"
                    else ->
                        "尚未配对 · 点击「去配对」后在通知栏直接输入配对码（无需切换回本应用）"
                }
            stage == EnhancedShellStage.WAITING_WIRELESS_DEBUG ->
                when {
                    !error.isNullOrBlank() -> error
                    connectPort != null ->
                        "已配对 · 检测到无线调试端口 $connectPort，点击「一键启动」"
                    else ->
                        "已配对 · 重启后打开一次系统「无线调试」即可自动拉起"
                }
            else -> error ?: "增强模式未就绪"
        }
}

/**
 * Self-contained Enhanced Mode manager (zero external Shizuku dependency).
 *
 * Bootstraps [UnbezelShellDaemon] into Android `shell` (UID 2000) via Android 11+ local Wireless
 * Debugging (or `root` UID 0 via `su` when rooted), then communicates strictly over a private,
 * token-authenticated abstract Unix domain socket (`LocalSocket`).
 */
object EnhancedShellManager {
    private const val PREFS_NAME = "unbezel_enhanced_shell"
    private const val KEY_PAIRED = "adb_paired"
    private const val KEY_SOCKET_NAME = "daemon_socket"
    private const val KEY_SOCKET_TOKEN = "daemon_token"

    private val ioExecutor = Executors.newCachedThreadPool { r ->
        Thread(r, "unbezel-enhanced-io").apply { isDaemon = true }
    }
    // Single-threaded FIFO executor guarantees strict Touch DOWN -> MOVE -> UP & Key ordering.
    private val inputExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "unbezel-enhanced-input").apply { isDaemon = true }
    }
    private val inputLock = Any()
    private var inputSocket: Socket? = null
    private var inputWriter: BufferedWriter? = null
    private val inputPendingDepth = AtomicInteger(0)
    private val inputMaxQueueDepth = AtomicInteger(0)
    private val inputSentCount = AtomicLong(0L)
    private val inputReconnectCount = AtomicLong(0L)
    private val inputMaxWaitUs = AtomicLong(0L)
    private val inputMaxWriteUs = AtomicLong(0L)
    private val lastInputDiagLogMs = AtomicLong(0L)

    @Volatile
    private var lastDaemonConnectError: String? = null
    private var modShift = false
    private var modCtrl = false
    private var modAlt = false
    private var modMeta = false
    private val rng = SecureRandom()

    private val _status = MutableStateFlow(EnhancedShellStatus())
    val status: StateFlow<EnhancedShellStatus> = _status.asStateFlow()

    @Volatile
    private var appContext: Context? = null

    @Volatile
    private var enabledByUser = false

    @Volatile
    private var pairingNotificationActive = false

    @Volatile
    private var autoStartAttemptedPort = -1

    @Volatile
    private var lastSelfUpgradeAttemptVersion = -1

    @Volatile
    private var onReadyChanged: ((Boolean) -> Unit)? = null

    private var discovery: LocalAdbDiscovery? = null

    fun isReady(): Boolean = _status.value.isReady

    /** Returns the active `(socketName, token)` when the enhanced daemon is ready, else `null`. */
    fun currentEndpoint(): Pair<String, String>? {
        val ctx = appContext ?: return null
        if (!isReady()) return null
        return currentSocketSession(ctx)
    }

    fun configure(
        context: Context,
        enabled: Boolean,
        onReadyCallback: ((Boolean) -> Unit)? = null,
    ) {
        val ctx = context.applicationContext
        appContext = ctx
        if (onReadyCallback != null) {
            onReadyChanged = onReadyCallback
        }
        enabledByUser = enabled
        if (!enabled) {
            pairingNotificationActive = false
            AdbPairingNotificationReceiver.cancelNotification(ctx)
            stopDiscovery()
            autoStartAttemptedPort = -1
            ioExecutor.execute {
                stopRunningDaemon(ctx)
                updateStatus(
                    paired = isPaired(ctx),
                    stage = EnhancedShellStage.DISABLED,
                    uid = -1,
                    pairingPort = null,
                    connectPort = null,
                    error = null,
                )
            }
            return
        }

        ensureDiscoveryStarted(ctx)
        refreshStatusAsync(ctx)
    }

    fun shutdown() {
        val ctx = appContext
        enabledByUser = false
        pairingNotificationActive = false
        closeInputSession()
        if (ctx != null) {
            AdbPairingNotificationReceiver.cancelNotification(ctx)
        }
        stopDiscovery()
        updateStatus(
            paired = ctx?.let { isPaired(it) } ?: false,
            stage = EnhancedShellStage.DISABLED,
            uid = -1,
            pairingPort = null,
            connectPort = null,
            error = null,
        )
    }

    fun refreshStatusAsync(context: Context = requireNotNull(appContext)) {
        val ctx = context.applicationContext
        appContext = ctx
        if (!enabledByUser) {
            updateStatus(isPaired(ctx), EnhancedShellStage.DISABLED, -1, null, null, null)
            return
        }
        ensureDiscoveryStarted(ctx)
        ioExecutor.execute {
            val initialPing = pingRunningDaemonInfo(ctx)
            if (initialPing != null && initialPing.uid >= 0) {
                var activePing = initialPing
                var upgraded = false
                if (needsDaemonUpgrade(initialPing)) {
                    val selfUpgraded = trySelfUpgradeRunningDaemon(ctx, initialPing)
                    if (selfUpgraded != null) {
                        activePing = selfUpgraded
                        upgraded = true
                    } else {
                        val connectPort = discovery?.connectPort?.value
                        if (isPaired(ctx) && connectPort != null && connectPort != autoStartAttemptedPort) {
                            autoStartAttemptedPort = connectPort
                            val (ok, _) = startViaWirelessAdbInternal(ctx, connectPort)
                            if (ok) return@execute
                        }
                    }
                }
                pairingNotificationActive = false
                AdbPairingNotificationReceiver.cancelNotification(ctx)
                updateStatus(
                    paired = true,
                    stage = EnhancedShellStage.READY,
                    uid = activePing.uid,
                    pairingPort = discovery?.pairingPort?.value,
                    connectPort = discovery?.connectPort?.value,
                    error = null,
                    forceNotifyReady = upgraded,
                )
                return@execute
            }

            val paired = isPaired(ctx)
            val connectPort = discovery?.connectPort?.value
            val pairingPort = discovery?.pairingPort?.value
            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
                updateStatus(
                    paired = paired,
                    stage = EnhancedShellStage.UNSUPPORTED_API,
                    uid = -1,
                    pairingPort = null,
                    connectPort = null,
                    error = null,
                )
                return@execute
            }
            if (paired && connectPort != null && connectPort != autoStartAttemptedPort) {
                autoStartAttemptedPort = connectPort
                startViaWirelessAdbInternal(ctx, connectPort)
                return@execute
            }
            updateStatus(
                paired = paired,
                stage = if (paired) EnhancedShellStage.WAITING_WIRELESS_DEBUG else EnhancedShellStage.NEEDS_PAIRING,
                uid = -1,
                pairingPort = pairingPort,
                connectPort = connectPort,
                error = null,
            )
        }
    }

    /**
     * Begins guided one-step wireless pairing: starts local mDNS watcher, posts the inline
     * `RemoteInput` notification, and opens Android's Wireless Debugging / Developer Options screen.
     */
    fun beginGuidedPairing(context: Context) {
        val ctx = context.applicationContext
        appContext = ctx
        ensureDiscoveryStarted(ctx)
        pairingNotificationActive = true
        AdbPairingNotificationReceiver.showPairingNotification(ctx, discovery?.pairingPort?.value)
        openWirelessDebuggingSettings(ctx)
    }

    fun openWirelessDebuggingSettings(context: Context) {
        val intents = listOf(
            Intent("android.settings.WIRELESS_DEBUGGING_SETTINGS"),
            Intent(Settings.ACTION_APPLICATION_DEVELOPMENT_SETTINGS),
            Intent(Settings.ACTION_SETTINGS),
        )
        for (intent in intents) {
            intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
            if (runCatching { context.startActivity(intent); true }.getOrDefault(false)) {
                return
            }
        }
    }

    /**
     * Pairs with local `adbd` on `127.0.0.1:<port>` using the 6-digit pairing code, then
     * waits briefly for `_adb-tls-connect._tcp.` and automatically launches [UnbezelShellDaemon].
     */
    fun pairAndStartAsync(
        context: Context,
        port: Int,
        pairingCode: String,
        onComplete: (Boolean, String) -> Unit,
    ) {
        val ctx = context.applicationContext
        appContext = ctx
        ensureDiscoveryStarted(ctx)
        ioExecutor.execute {
            updateStatus(
                paired = isPaired(ctx),
                stage = EnhancedShellStage.STARTING,
                uid = -1,
                pairingPort = port,
                connectPort = discovery?.connectPort?.value,
                error = null,
            )
            val keys = runCatching { AdbKeyStore.loadOrCreate(ctx) }.getOrElse { err ->
                val msg = "初始化本地密钥失败：${err.message}"
                updateStatus(false, EnhancedShellStage.NEEDS_PAIRING, -1, port, discovery?.connectPort?.value, msg)
                onComplete(false, msg)
                return@execute
            }

            val candidateHosts = buildCandidateHosts(
                discoveredHost = discovery?.pairingHost?.value,
                lanIp = runCatching { UnbezelNative.nativeDetectLanIp() }.getOrNull(),
            )
            var pairedOk = false
            var lastRawErr = ""
            for (host in candidateHosts) {
                val rawPair = UnbezelNative.nativeAdbWirelessPair(
                    host = host,
                    port = port,
                    pairingCode = pairingCode.trim(),
                    pkcs8Der = keys.pkcs8Der,
                    certDer = keys.certDer,
                    adbPubKey = keys.adbPubKey,
                )
                val pairObj = runCatching { JSONObject(rawPair) }.getOrNull()
                if (pairObj != null && pairObj.optBoolean("ok", false)) {
                    pairedOk = true
                    break
                }
                lastRawErr = pairObj?.optString("error").orEmpty().ifBlank { "配对失败，请核对端口与 6 位配对码" }
                if (!isTcpConnectError(lastRawErr)) {
                    break
                }
            }
            if (!pairedOk) {
                val err = formatWirelessPairError(port, lastRawErr)
                UnbezelState.appendLog("warn", "内置无线调试配对失败(port=$port, hosts=$candidateHosts): $lastRawErr")
                updateStatus(false, EnhancedShellStage.NEEDS_PAIRING, -1, discovery?.pairingPort?.value, discovery?.connectPort?.value, err)
                onComplete(false, err)
                return@execute
            }

            setPaired(ctx, true)
            pairingNotificationActive = false
            UnbezelState.appendLog("ok", "内置无线调试配对成功，正在自动启动增强守护进程…")

            // Wait up to 4 seconds for `_adb-tls-connect._tcp.` to appear (already present when Wireless Debugging is on).
            var connectPort = discovery?.connectPort?.value
            var waited = 0
            while (connectPort == null && waited < 4_000) {
                Thread.sleep(200)
                waited += 200
                connectPort = discovery?.connectPort?.value
            }

            if (connectPort == null) {
                val msg = "配对成功！请保持「无线调试」开启，然后点「一键启动」"
                updateStatus(true, EnhancedShellStage.WAITING_WIRELESS_DEBUG, -1, null, null, null)
                onComplete(true, msg)
                return@execute
            }

            val (startedOk, startMsg) = startViaWirelessAdbInternal(ctx, connectPort)
            onComplete(startedOk, startMsg)
        }
    }

    fun startViaWirelessAdbAsync(
        context: Context,
        explicitConnectPort: Int? = null,
        onComplete: (Boolean, String) -> Unit,
    ) {
        val ctx = context.applicationContext
        appContext = ctx
        ensureDiscoveryStarted(ctx)
        ioExecutor.execute {
            val port = explicitConnectPort ?: discovery?.connectPort?.value
            if (port == null || port !in 1..65535) {
                openWirelessDebuggingSettings(ctx)
                val msg = "未检测到本机无线调试端口，已跳转系统设置，请开启「无线调试」后返回"
                updateStatus(isPaired(ctx), EnhancedShellStage.WAITING_WIRELESS_DEBUG, -1, discovery?.pairingPort?.value, null, null)
                onComplete(false, msg)
                return@execute
            }
            val (ok, msg) = startViaWirelessAdbInternal(ctx, port)
            onComplete(ok, msg)
        }
    }

    fun startViaRootAsync(context: Context, onComplete: (Boolean, String) -> Unit) {
        val ctx = context.applicationContext
        appContext = ctx
        ioExecutor.execute {
            updateStatus(isPaired(ctx), EnhancedShellStage.STARTING, -1, null, null, null)
            val (socketName, token) = allocateFreshSocketSession(ctx)
            val launchCmd = buildDaemonLaunchCommand(ctx.applicationInfo.sourceDir, socketName, token)
            val spawned = runCatching {
                val proc = ProcessBuilder("su", "-c", launchCmd).start()
                proc.waitFor(5, TimeUnit.SECONDS)
            }.getOrDefault(false)
            if (!spawned) {
                val msg = "未检测到 Root（su）权限，请使用无线调试启动"
                updateStatus(
                    paired = isPaired(ctx),
                    stage = if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) {
                        EnhancedShellStage.UNSUPPORTED_API
                    } else if (isPaired(ctx)) {
                        EnhancedShellStage.WAITING_WIRELESS_DEBUG
                    } else {
                        EnhancedShellStage.NEEDS_PAIRING
                    },
                    uid = -1,
                    pairingPort = discovery?.pairingPort?.value,
                    connectPort = discovery?.connectPort?.value,
                    error = msg,
                )
                onComplete(false, msg)
                return@execute
            }
            val uid = waitForDaemonReady(ctx, maxWaitMs = 3_000L)
            if (uid >= 0) {
                UnbezelState.appendLog("ok", "内置增强守护进程已通过 Root 启动（UID=$uid）")
                updateStatus(true, EnhancedShellStage.READY, uid, null, null, null)
                onComplete(true, "已通过 Root 启动增强模式（UID=$uid）")
            } else {
                val msg = "Root 拉起守护进程未响应，请检查 su 授权"
                updateStatus(isPaired(ctx), EnhancedShellStage.NEEDS_PAIRING, -1, null, null, msg)
                onComplete(false, msg)
            }
        }
    }

    fun stopDaemonAsync(context: Context, onComplete: (() -> Unit)? = null) {
        val ctx = context.applicationContext
        ioExecutor.execute {
            stopRunningDaemon(ctx)
            autoStartAttemptedPort = -1
            updateStatus(
                paired = isPaired(ctx),
                stage = if (!enabledByUser) {
                    EnhancedShellStage.DISABLED
                } else if (isPaired(ctx)) {
                    EnhancedShellStage.WAITING_WIRELESS_DEBUG
                } else {
                    EnhancedShellStage.NEEDS_PAIRING
                },
                uid = -1,
                pairingPort = discovery?.pairingPort?.value,
                connectPort = discovery?.connectPort?.value,
                error = null,
            )
            onComplete?.invoke()
        }
    }

    private fun startViaWirelessAdbInternal(ctx: Context, connectPort: Int): Pair<Boolean, String> {
        updateStatus(true, EnhancedShellStage.STARTING, -1, discovery?.pairingPort?.value, connectPort, null)
        val keys = runCatching { AdbKeyStore.loadOrCreate(ctx) }.getOrElse { err ->
            val msg = "读取本地无线调试密钥失败：${err.message}"
            updateStatus(true, EnhancedShellStage.WAITING_WIRELESS_DEBUG, -1, null, connectPort, msg)
            return false to msg
        }

        // Stop any stale daemon first, then spawn a fresh one with a brand new random token.
        stopRunningDaemon(ctx)
        val (socketName, token) = allocateFreshSocketSession(ctx)
        val launchCmd = buildDaemonLaunchCommand(ctx.applicationInfo.sourceDir, socketName, token)

        val candidateHosts = buildCandidateHosts(
            discoveredHost = discovery?.connectHost?.value,
            lanIp = runCatching { UnbezelNative.nativeDetectLanIp() }.getOrNull(),
        )
        var execOk = false
        var lastErr = ""
        for (host in candidateHosts) {
            val rawExec = UnbezelNative.nativeAdbWirelessExec(
                host = host,
                port = connectPort,
                pkcs8Der = keys.pkcs8Der,
                certDer = keys.certDer,
                command = launchCmd,
            )
            val execObj = runCatching { JSONObject(rawExec) }.getOrNull()
            if (execObj != null && execObj.optBoolean("ok", false)) {
                execOk = true
                break
            }
            lastErr = execObj?.optString("error").orEmpty().ifBlank { "连接无线调试端口失败" }
            if (!isTcpConnectError(lastErr)) {
                break
            }
        }
        if (!execOk) {
            val err = lastErr.ifBlank { "连接无线调试端口失败" }
            UnbezelState.appendLog("warn", "内置无线调试拉起守护进程失败(port=$connectPort, hosts=$candidateHosts): $err")
            if (err.contains("鉴权失败") || err.contains("尚未配对")) {
                setPaired(ctx, false)
                updateStatus(false, EnhancedShellStage.NEEDS_PAIRING, -1, discovery?.pairingPort?.value, connectPort, err)
            } else {
                updateStatus(true, EnhancedShellStage.WAITING_WIRELESS_DEBUG, -1, discovery?.pairingPort?.value, connectPort, err)
            }
            return false to err
        }

        val uid = waitForDaemonReady(ctx, maxWaitMs = 4_000L)
        if (uid >= 0) {
            UnbezelState.appendLog("ok", "内置增强守护进程已就绪（UID=$uid），现可安全关闭无线调试")
            updateStatus(true, EnhancedShellStage.READY, uid, null, connectPort, null)
            return true to "增强模式已就绪（${if (uid == 0) "root" else "shell"} UID $uid），无线调试可关闭"
        }

        val lastConnErr = lastDaemonConnectError?.takeIf { it.isNotBlank() }
        val msg = if (lastConnErr != null) {
            "已发送启动命令但守护进程未响应（$lastConnErr），请重试"
        } else {
            "已发送启动命令但守护进程未响应，请重试"
        }
        UnbezelState.appendLog("warn", msg)
        updateStatus(true, EnhancedShellStage.WAITING_WIRELESS_DEBUG, -1, discovery?.pairingPort?.value, connectPort, msg)
        return false to msg
    }

    internal fun buildDaemonLaunchCommand(apkPath: String, endpoint: String, token: String): String {
        val safeApk = shellQuote(apkPath)
        val safeToken = shellQuote(token)
        val port = parseLoopbackTcpPort(endpoint)
        val targetArgs = if (port != null) {
            "--port $port"
        } else {
            "--socket ${shellQuote(endpoint)}"
        }
        return "CLASSPATH=$safeApk nohup app_process /system/bin com.yomage.unbezel.UnbezelShellDaemon " +
            "$targetArgs --token $safeToken >/data/local/tmp/unbezel_daemon.log 2>&1 </dev/null & sleep 0.3"
    }

    internal fun parseLoopbackTcpPort(endpoint: String): Int? {
        val trimmed = endpoint.trim()
        val rawPort = when {
            trimmed.startsWith("tcp://", ignoreCase = true) -> trimmed.substringAfterLast(':')
            trimmed.startsWith("127.0.0.1:") -> trimmed.substringAfterLast(':')
            else -> return null
        }
        return rawPort.toIntOrNull()?.takeIf { it in 1..65535 }
    }

    internal data class DaemonPingInfo(
        val uid: Int,
        val versionCode: Int,
        val daemonProtocol: Int,
    )

    internal fun needsDaemonUpgrade(
        ping: DaemonPingInfo,
        currentVersionCode: Int = BuildConfig.VERSION_CODE,
    ): Boolean = ping.uid >= 0 && ping.versionCode in 0 until currentVersionCode

    private fun allocateCandidateSocketSession(): Pair<String, String> {
        val port = runCatching {
            ServerSocket(0, 1, InetAddress.getByName("127.0.0.1")).use { it.localPort }
        }.getOrElse {
            39000 + rng.nextInt(10000)
        }
        val token = randomHex(24)
        return "tcp://127.0.0.1:$port" to token
    }

    private fun commitSocketSession(ctx: Context, endpoint: String, token: String) {
        ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit {
            putString(KEY_SOCKET_NAME, endpoint)
            putString(KEY_SOCKET_TOKEN, token)
        }
    }

    private fun allocateFreshSocketSession(ctx: Context): Pair<String, String> {
        val (endpoint, token) = allocateCandidateSocketSession()
        commitSocketSession(ctx, endpoint, token)
        return endpoint to token
    }

    private fun currentSocketSession(ctx: Context): Pair<String, String>? {
        val prefs = ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        val name = prefs.getString(KEY_SOCKET_NAME, null)?.takeIf { it.isNotBlank() } ?: return null
        val token = prefs.getString(KEY_SOCKET_TOKEN, null)?.takeIf { it.length >= 16 } ?: return null
        return name to token
    }

    private fun waitForDaemonReady(ctx: Context, maxWaitMs: Long): Int {
        var elapsed = 0L
        while (elapsed < maxWaitMs) {
            val uid = pingRunningDaemon(ctx)
            if (uid >= 0) return uid
            Thread.sleep(150L)
            elapsed += 150L
        }
        return -1
    }

    private fun pingEndpoint(endpoint: String, token: String): DaemonPingInfo? {
        val resp = callDaemonEndpoint(endpoint, token, JSONObject().apply { put("op", "ping") }, timeoutMs = 1_500)
            ?: return null
        if (!resp.optBoolean("ok", false)) return null
        val uid = resp.optInt("uid", -1)
        if (uid < 0) return null
        return DaemonPingInfo(
            uid = uid,
            versionCode = resp.optInt("version", 0),
            daemonProtocol = resp.optInt("daemon_protocol", 0),
        )
    }

    private fun pingRunningDaemonInfo(ctx: Context): DaemonPingInfo? {
        val (endpoint, token) = currentSocketSession(ctx) ?: return null
        return pingEndpoint(endpoint, token)
    }

    private fun pingRunningDaemon(ctx: Context): Int =
        pingRunningDaemonInfo(ctx)?.uid ?: -1

    /**
     * Zero-friction in-place daemon upgrade: uses the running older daemon's authenticated `exec`
     * RPC (already running as `shell` UID 2000 or `root` UID 0) to spawn the new APK's
     * [UnbezelShellDaemon] on a fresh loopback port + token, verifies it responds with the new
     * `BuildConfig.VERSION_CODE`, swaps SharedPreferences, and shuts down the old daemon — zero
     * Wireless Debugging required across APK upgrades!
     */
    private fun trySelfUpgradeRunningDaemon(ctx: Context, oldPing: DaemonPingInfo): DaemonPingInfo? {
        if (lastSelfUpgradeAttemptVersion == BuildConfig.VERSION_CODE) {
            return null
        }
        lastSelfUpgradeAttemptVersion = BuildConfig.VERSION_CODE
        val (oldEndpoint, oldToken) = currentSocketSession(ctx) ?: return null
        val (newEndpoint, newToken) = allocateCandidateSocketSession()
        val launchCmd = buildDaemonLaunchCommand(ctx.applicationInfo.sourceDir, newEndpoint, newToken)
        UnbezelState.appendLog(
            "info",
            "检测到旧版增强守护进程(v=${oldPing.versionCode} < ${BuildConfig.VERSION_CODE})，正在热升级至当前版本…",
        )
        val execReq = JSONObject().apply {
            put("op", "exec")
            put(
                "request",
                JSONObject().apply {
                    put("request_id", 1L)
                    put("command", launchCmd)
                    put("use_shell", true)
                    put("timeout_ms", 5_000L)
                },
            )
        }
        val execResp = callDaemonEndpoint(oldEndpoint, oldToken, execReq, timeoutMs = 6_000)
        if (execResp == null || !execResp.optBoolean("ok", false)) {
            UnbezelState.appendLog("warn", "增强守护进程热升级触发失败，暂时继续沿用现有守护进程")
            return null
        }

        var waited = 0L
        while (waited < 3_500L) {
            val newPing = pingEndpoint(newEndpoint, newToken)
            if (newPing != null && newPing.uid >= 0 && !needsDaemonUpgrade(newPing)) {
                commitSocketSession(ctx, newEndpoint, newToken)
                closeInputSession()
                ioExecutor.execute {
                    callDaemonEndpoint(
                        oldEndpoint,
                        oldToken,
                        JSONObject().apply { put("op", "shutdown") },
                        timeoutMs = 1_500,
                    )
                }
                UnbezelState.appendLog(
                    "ok",
                    "内置增强守护进程已热升级成功（${oldPing.versionCode} -> ${newPing.versionCode}, UID=${newPing.uid}）",
                )
                return newPing
            }
            Thread.sleep(150L)
            waited += 150L
        }
        UnbezelState.appendLog("warn", "新版增强守护进程启动超时，暂时继续沿用现有守护进程")
        return null
    }

    private fun stopRunningDaemon(ctx: Context) {
        closeInputSession()
        callDaemon(ctx, JSONObject().apply { put("op", "shutdown") }, timeoutMs = 1_500)
    }

    private fun openDaemonSocket(endpoint: String, timeoutMs: Int): Socket? {
        val port = parseLoopbackTcpPort(endpoint) ?: run {
            lastDaemonConnectError = "invalid daemon endpoint `$endpoint`"
            return null
        }
        val sock = Socket()
        return try {
            sock.tcpNoDelay = true
            sock.connect(InetSocketAddress("127.0.0.1", port), 1_500)
            sock.soTimeout = timeoutMs
            lastDaemonConnectError = null
            sock
        } catch (t: Throwable) {
            lastDaemonConnectError = "${t.javaClass.simpleName}: ${t.message}"
            runCatching { sock.close() }
            null
        }
    }

    private fun callDaemonEndpoint(
        endpoint: String,
        token: String,
        payload: JSONObject,
        timeoutMs: Int,
    ): JSONObject? {
        payload.put("token", token)
        val sock = openDaemonSocket(endpoint, timeoutMs) ?: return null
        return try {
            val writer = BufferedWriter(OutputStreamWriter(sock.outputStream, Charsets.UTF_8))
            val reader = BufferedReader(InputStreamReader(sock.inputStream, Charsets.UTF_8))
            writer.write(payload.toString())
            writer.newLine()
            writer.flush()
            val line = reader.readLine() ?: return null
            JSONObject(line)
        } catch (t: Throwable) {
            lastDaemonConnectError = "${t.javaClass.simpleName}: ${t.message}"
            null
        } finally {
            runCatching { sock.close() }
        }
    }

    private fun callDaemon(ctx: Context, payload: JSONObject, timeoutMs: Int): JSONObject? {
        val (endpoint, token) = currentSocketSession(ctx) ?: return null
        return callDaemonEndpoint(endpoint, token, payload, timeoutMs)
    }

    private fun ensureDiscoveryStarted(ctx: Context) {
        if (discovery != null) return
        val disc = LocalAdbDiscovery(
            context = ctx,
            onPairingPortChanged = { port ->
                if (pairingNotificationActive) {
                    AdbPairingNotificationReceiver.showPairingNotification(ctx, port)
                }
                val cur = _status.value
                if (enabledByUser && !cur.isReady) {
                    _status.value = cur.copy(pairingPort = port)
                }
            },
            onConnectPortChanged = { port ->
                val cur = _status.value
                if (enabledByUser && !cur.isReady) {
                    _status.value = cur.copy(connectPort = port)
                    if (cur.paired && port != null && port != autoStartAttemptedPort) {
                        autoStartAttemptedPort = port
                        ioExecutor.execute { startViaWirelessAdbInternal(ctx, port) }
                    }
                }
            },
        )
        discovery = disc
        disc.start()
    }

    private fun stopDiscovery() {
        discovery?.stop()
        discovery = null
    }

    private fun isPaired(ctx: Context): Boolean =
        ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).getBoolean(KEY_PAIRED, false)

    private fun setPaired(ctx: Context, paired: Boolean) {
        ctx.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE).edit {
            putBoolean(KEY_PAIRED, paired)
        }
    }

    private fun updateStatus(
        paired: Boolean,
        stage: EnhancedShellStage,
        uid: Int,
        pairingPort: Int?,
        connectPort: Int?,
        error: String?,
        forceNotifyReady: Boolean = false,
    ) {
        val prevReady = _status.value.isReady
        val next = EnhancedShellStatus(
            enabledByUser = enabledByUser,
            paired = paired,
            stage = stage,
            uid = uid,
            pairingPort = pairingPort,
            connectPort = connectPort,
            error = error,
        )
        _status.value = next
        if (!next.isReady) {
            closeInputSession()
        }
        if (prevReady != next.isReady || (forceNotifyReady && next.isReady)) {
            onReadyChanged?.invoke(next.isReady)
        }
    }

    private fun randomHex(byteCount: Int): String {
        val bytes = ByteArray(byteCount)
        rng.nextBytes(bytes)
        return bytes.joinToString("") { "%02x".format(it) }
    }

    // --- Privileged operations (identical surface to prior bridge, zero external apps) ---

    fun execCommandJson(requestJson: String): Result<String> {
        val ctx = appContext
        if (!isReady() || ctx == null) {
            return Result.failure(IllegalStateException("Android 增强模式未就绪"))
        }
        val reqObj = runCatching { JSONObject(requestJson) }.getOrElse {
            return Result.failure(it)
        }
        val timeoutMs = reqObj.optLong("timeout_ms", 30_000L).coerceIn(5_000L, 305_000L).toInt() + 5_000
        val resp = callDaemon(
            ctx = ctx,
            payload = JSONObject().apply {
                put("op", "exec")
                put("request", reqObj)
            },
            timeoutMs = timeoutMs,
        )
        if (resp == null) {
            refreshStatusAsync(ctx)
            return Result.failure(IllegalStateException("增强守护进程连接已断开"))
        }
        if (!resp.optBoolean("ok", false)) {
            return Result.failure(IllegalStateException(resp.optString("error", "exec failed")))
        }
        val resObj = resp.optJSONObject("result")
            ?: return Result.failure(IllegalStateException("empty exec result"))
        return Result.success(resObj.toString())
    }

    fun captureScreenPng(maxWidth: Int): Triple<Int, Int, ByteArray>? {
        val ctx = appContext
        if (!isReady() || ctx == null) return null
        val resp = callDaemon(
            ctx = ctx,
            payload = JSONObject().apply {
                put("op", "screencap")
                put("max_width", maxWidth)
            },
            timeoutMs = 8_000,
        ) ?: return null
        if (!resp.optBoolean("ok", false)) return null
        val b64 = resp.optString("png_base64", "")
        if (b64.isEmpty()) return null
        val bytes = runCatching { Base64.decode(b64, Base64.DEFAULT) }.getOrNull() ?: return null
        val w = resp.optInt("width", 1).coerceAtLeast(1)
        val h = resp.optInt("height", 1).coerceAtLeast(1)
        return Triple(w, h, bytes)
    }

    fun dumpUiTreeViaUiautomator(
        displayWidth: Int,
        displayHeight: Int,
        maxDepth: Int,
    ): Result<String> {
        val req = JSONObject().apply {
            put("request_id", 0)
            put(
                "command",
                "uiautomator dump /dev/stdout 2>/dev/null || (uiautomator dump /data/local/tmp/unbezel_ui.xml >/dev/null && cat /data/local/tmp/unbezel_ui.xml && rm -f /data/local/tmp/unbezel_ui.xml)",
            )
            put("use_shell", true)
            put("timeout_ms", 8_000)
        }.toString()
        val rawResp = execCommandJson(req).getOrElse { return Result.failure(it) }
        val respObj = runCatching { JSONObject(rawResp) }.getOrElse { return Result.failure(it) }
        val stdout = respObj.optString("stdout", "")
        if (!stdout.contains("<hierarchy") && !stdout.contains("<node")) {
            val err = respObj.optString("stderr").ifBlank { respObj.optString("error", "uiautomator dump empty") }
            return Result.failure(IllegalStateException("uiautomator dump failed: $err"))
        }
        return runCatching {
            AndroidUiAutomation.parseUiautomatorXmlToTreeJson(
                xml = stdout,
                displayWidth = displayWidth,
                displayHeight = displayHeight,
                maxDepth = maxDepth,
            )
        }
    }

    fun executeUiActionViaDaemon(actionJson: String): Pair<Boolean, String> {
        if (!isReady()) return false to "Android 增强模式未就绪"
        val obj = runCatching { JSONObject(actionJson) }.getOrNull()
            ?: return false to "invalid ui action json"
        if (obj.optString("kind") == "global_action") {
            val action = obj.optString("action")
            if (injectGlobalActionSync(action)) {
                return true to ""
            }
        }
        val cmd = when (obj.optString("kind")) {
            "global_action" -> when (obj.optString("action")) {
                "back" -> "input keyevent 4"
                "home" -> "input keyevent 3"
                "recents" -> "input keyevent 187"
                "notifications" -> "cmd statusbar expand-notifications"
                "quick_settings" -> "cmd statusbar expand-settings"
                "lock_screen" -> "input keyevent 223"
                "power_dialog" -> "input keyevent --longpress 26"
                "wake_screen" -> "input keyevent 224"
                else -> return false to "unknown global_action `${obj.optString("action")}`"
            }
            "open_app" -> {
                val pkg = obj.optString("package").trim()
                if (pkg.isBlank()) return false to "package name must not be empty"
                "monkey -p ${shellQuote(pkg)} -c android.intent.category.LAUNCHER 1"
            }
            "open_url" -> {
                val url = obj.optString("url").trim()
                if (url.isBlank()) return false to "url must not be empty"
                "am start -a android.intent.action.VIEW -d ${shellQuote(url)}"
            }
            else -> return false to "action `${obj.optString("kind")}` requires AccessibilityService"
        }
        return runSimpleShellCommand(cmd, 8_000L)
    }

    // --- Sub-millisecond persistent InputManager injection channel ---

    private fun updateMaxAtomicLong(target: AtomicLong, value: Long) {
        while (true) {
            val prev = target.get()
            if (value <= prev || target.compareAndSet(prev, value)) return
        }
    }

    private fun updateMaxAtomicInt(target: AtomicInteger, value: Int) {
        while (true) {
            val prev = target.get()
            if (value <= prev || target.compareAndSet(prev, value)) return
        }
    }

    private fun executeMeasuredInput(label: String, block: () -> Unit) {
        val enqueuedNs = System.nanoTime()
        val depth = inputPendingDepth.incrementAndGet()
        updateMaxAtomicInt(inputMaxQueueDepth, depth)
        inputExecutor.execute {
            val waitUs = ((System.nanoTime() - enqueuedNs) / 1_000L).coerceAtLeast(0L)
            updateMaxAtomicLong(inputMaxWaitUs, waitUs)
            val remaining = inputPendingDepth.decrementAndGet().coerceAtLeast(0)
            try {
                block()
            } finally {
                if (waitUs >= 15_000L || depth >= 8) {
                    val nowMs = System.currentTimeMillis()
                    val prev = lastInputDiagLogMs.get()
                    if (nowMs - prev >= 3_000L && lastInputDiagLogMs.compareAndSet(prev, nowMs)) {
                        UnbezelState.appendLog(
                            "warn",
                            "enhanced input spike ($label): queue_wait=${waitUs}us depth=$depth/$remaining max_q=${inputMaxQueueDepth.get()} max_write=${inputMaxWriteUs.get()}us sent=${inputSentCount.get()} reconnects=${inputReconnectCount.get()}",
                        )
                    }
                }
            }
        }
    }

    fun injectTouchAsync(action: String, xPx: Float, yPx: Float) {
        if (!isReady()) return
        executeMeasuredInput("touch:$action") {
            sendInputCommand(
                JSONObject().apply {
                    put("t", "touch")
                    put("a", action)
                    put("x", xPx.toDouble())
                    put("y", yPx.toDouble())
                },
            )
        }
    }

    fun injectScrollAsync(xPx: Float, yPx: Float, dx: Float, dy: Float) {
        if (!isReady()) return
        executeMeasuredInput("scroll") {
            sendInputCommand(
                JSONObject().apply {
                    put("t", "scroll")
                    put("x", xPx.toDouble())
                    put("y", yPx.toDouble())
                    put("dx", dx.toDouble())
                    put("dy", dy.toDouble())
                },
            )
        }
    }

    fun injectKeyAsync(keyName: String, down: Boolean) {
        if (!isReady()) return
        executeMeasuredInput("key") {
            when (keyName) {
                "ShiftLeft", "ShiftRight" -> modShift = down
                "ControlLeft", "ControlRight" -> modCtrl = down
                "AltLeft", "AltRight" -> modAlt = down
                "MetaLeft", "MetaRight" -> modMeta = down
            }
            val code = keyNameToAndroidKeyCode(keyName) ?: return@executeMeasuredInput
            var meta = 0
            if (modShift) meta = meta or KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON
            if (modCtrl) meta = meta or KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_LEFT_ON
            if (modAlt) meta = meta or KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON
            if (modMeta) meta = meta or KeyEvent.META_META_ON or KeyEvent.META_META_LEFT_ON
            sendInputCommand(
                JSONObject().apply {
                    put("t", "key")
                    put("code", code)
                    put("down", down)
                    put("meta", meta)
                },
            )
        }
    }

    fun injectGlobalActionAsync(action: String) {
        if (!isReady()) return
        inputExecutor.execute {
            injectGlobalActionSync(action)
        }
    }

    fun injectGlobalActionSync(action: String): Boolean {
        if (!isReady()) return false
        val (code, longPress) = when (action) {
            "back" -> KeyEvent.KEYCODE_BACK to false
            "home" -> KeyEvent.KEYCODE_HOME to false
            "recents" -> KeyEvent.KEYCODE_APP_SWITCH to false
            "wake_screen" -> KeyEvent.KEYCODE_WAKEUP to false
            "lock_screen" -> KeyEvent.KEYCODE_SLEEP to false
            "power_dialog" -> KeyEvent.KEYCODE_POWER to true
            else -> return false
        }
        return sendInputCommand(
            JSONObject().apply {
                put("t", "keycode")
                put("code", code)
                put("long", longPress)
            },
        )
    }

    fun injectTextAsync(text: String) {
        if (!isReady() || text.isEmpty()) return
        inputExecutor.execute {
            sendInputCommand(
                JSONObject().apply {
                    put("t", "text")
                    put("s", text)
                },
            )
        }
    }

    fun cancelAllInputAsync() {
        inputExecutor.execute {
            modShift = false
            modCtrl = false
            modAlt = false
            modMeta = false
            if (isReady()) {
                sendInputCommand(JSONObject().apply { put("t", "cancel_all") })
            }
        }
    }

    private fun closeInputSession() {
        synchronized(inputLock) {
            runCatching { inputWriter?.close() }
            runCatching { inputSocket?.close() }
            inputWriter = null
            inputSocket = null
        }
    }

    private fun sendInputCommand(cmd: JSONObject): Boolean {
        val ctx = appContext ?: return false
        synchronized(inputLock) {
            repeat(2) {
                val writer = ensureInputSessionLocked(ctx) ?: return false
                try {
                    val t0 = System.nanoTime()
                    writer.write(cmd.toString())
                    writer.newLine()
                    writer.flush()
                    val writeUs = ((System.nanoTime() - t0) / 1_000L).coerceAtLeast(0L)
                    updateMaxAtomicLong(inputMaxWriteUs, writeUs)
                    inputSentCount.incrementAndGet()
                    return true
                } catch (_: Throwable) {
                    inputReconnectCount.incrementAndGet()
                    closeInputSessionLocked()
                }
            }
            return false
        }
    }

    private fun ensureInputSessionLocked(ctx: Context): BufferedWriter? {
        inputWriter?.let { return it }
        val connectStartNs = System.nanoTime()
        val (endpoint, token) = currentSocketSession(ctx) ?: return null
        val sock = openDaemonSocket(endpoint, timeoutMs = 3_000) ?: return null
        return try {
            val writer = BufferedWriter(OutputStreamWriter(sock.outputStream, Charsets.UTF_8))
            val reader = BufferedReader(InputStreamReader(sock.inputStream, Charsets.UTF_8))
            writer.write(
                JSONObject().apply {
                    put("token", token)
                    put("op", "input_session")
                }.toString(),
            )
            writer.newLine()
            writer.flush()
            val ack = reader.readLine()?.let { runCatching { JSONObject(it) }.getOrNull() }
            if (ack == null || !ack.optBoolean("ok", false)) {
                runCatching { sock.close() }
                return null
            }
            sock.soTimeout = 0
            inputSocket = sock
            inputWriter = writer
            val connectUs = ((System.nanoTime() - connectStartNs) / 1_000L).coerceAtLeast(0L)
            UnbezelState.appendLog(
                "info",
                "enhanced input_session connected (${connectUs}us, reconnects=${inputReconnectCount.get()})",
            )
            writer
        } catch (_: Throwable) {
            runCatching { sock.close() }
            null
        }
    }

    private fun closeInputSessionLocked() {
        runCatching { inputWriter?.close() }
        runCatching { inputSocket?.close() }
        inputWriter = null
        inputSocket = null
    }

    fun tryInjectKeyNameAsync(keyName: String) {
        if (!isReady()) return
        injectKeyAsync(keyName, down = true)
        injectKeyAsync(keyName, down = false)
    }

    fun tryInputTextAsync(text: String) {
        injectTextAsync(text)
    }

    fun tryTapAsync(xPx: Float, yPx: Float) {
        if (!isReady()) return
        injectTouchAsync("down", xPx, yPx)
        injectTouchAsync("up", xPx, yPx)
    }

    private fun runSimpleShellCommand(command: String, timeoutMs: Long): Pair<Boolean, String> {
        val req = JSONObject().apply {
            put("request_id", 0)
            put("command", command)
            put("use_shell", true)
            put("timeout_ms", timeoutMs)
        }.toString()
        val raw = execCommandJson(req).getOrElse { return false to (it.message ?: "enhanced exec failed") }
        val obj = runCatching { JSONObject(raw) }.getOrNull() ?: return false to "invalid exec response"
        val ok = obj.optString("outcome") == "completed" && obj.optInt("exit_code", -1) == 0
        val err = obj.optString("error").ifBlank { obj.optString("stderr") }
        return ok to if (ok) "" else err.ifBlank { "command exited with ${obj.optInt("exit_code", -1)}" }
    }

    internal fun buildCandidateHosts(discoveredHost: String?, lanIp: String?): List<String> {
        val ordered = LinkedHashSet<String>()
        LocalAdbDiscovery.normalizeIp(discoveredHost)?.let { ordered.add(it) }
        ordered.add("127.0.0.1")
        LocalAdbDiscovery.normalizeIp(lanIp)?.let { ordered.add(it) }
        ordered.add("::1")
        return ordered.toList()
    }

    internal fun isTcpConnectError(err: String): Boolean =
        err.contains("Connection refused", ignoreCase = true) ||
            err.contains("os error 111", ignoreCase = true) ||
            err.contains("ECONNREFUSED", ignoreCase = true) ||
            err.contains("连接无线调试配对端口") ||
            err.contains("连接无线调试端口")

    internal fun formatWirelessPairError(port: Int, rawError: String): String {
        if (rawError.contains("Connection refused", ignoreCase = true) ||
            rawError.contains("os error 111", ignoreCase = true) ||
            rawError.contains("ECONNREFUSED", ignoreCase = true)
        ) {
            return "连接端口 $port 被拒绝：切换回本应用时系统会自动关闭配对弹窗并回收端口。请保持系统「使用配对码配对设备」弹窗打开，直接下拉通知栏输入（或用分屏/小窗）"
        }
        return rawError
    }

    internal fun shellQuote(raw: String): String =
        "'" + raw.replace("'", "'\"'\"'") + "'"

    internal fun keyNameToAndroidKeyCode(name: String): Int? = when (name) {
        "Escape" -> KeyEvent.KEYCODE_BACK
        "Home" -> KeyEvent.KEYCODE_HOME
        "Enter", "NumpadEnter" -> KeyEvent.KEYCODE_ENTER
        "Tab" -> KeyEvent.KEYCODE_TAB
        "Space" -> KeyEvent.KEYCODE_SPACE
        "Backspace" -> KeyEvent.KEYCODE_DEL
        "Delete" -> KeyEvent.KEYCODE_FORWARD_DEL
        "ArrowUp" -> KeyEvent.KEYCODE_DPAD_UP
        "ArrowDown" -> KeyEvent.KEYCODE_DPAD_DOWN
        "ArrowLeft" -> KeyEvent.KEYCODE_DPAD_LEFT
        "ArrowRight" -> KeyEvent.KEYCODE_DPAD_RIGHT
        "PageUp" -> KeyEvent.KEYCODE_PAGE_UP
        "PageDown" -> KeyEvent.KEYCODE_PAGE_DOWN
        "End" -> KeyEvent.KEYCODE_MOVE_END
        "Insert" -> KeyEvent.KEYCODE_INSERT
        "ShiftLeft" -> KeyEvent.KEYCODE_SHIFT_LEFT
        "ShiftRight" -> KeyEvent.KEYCODE_SHIFT_RIGHT
        "ControlLeft" -> KeyEvent.KEYCODE_CTRL_LEFT
        "ControlRight" -> KeyEvent.KEYCODE_CTRL_RIGHT
        "AltLeft" -> KeyEvent.KEYCODE_ALT_LEFT
        "AltRight" -> KeyEvent.KEYCODE_ALT_RIGHT
        "MetaLeft" -> KeyEvent.KEYCODE_META_LEFT
        "MetaRight" -> KeyEvent.KEYCODE_META_RIGHT
        "Minus" -> KeyEvent.KEYCODE_MINUS
        "Equal" -> KeyEvent.KEYCODE_EQUALS
        "BracketLeft" -> KeyEvent.KEYCODE_LEFT_BRACKET
        "BracketRight" -> KeyEvent.KEYCODE_RIGHT_BRACKET
        "Backslash" -> KeyEvent.KEYCODE_BACKSLASH
        "Semicolon" -> KeyEvent.KEYCODE_SEMICOLON
        "Quote" -> KeyEvent.KEYCODE_APOSTROPHE
        "Backquote" -> KeyEvent.KEYCODE_GRAVE
        "Comma" -> KeyEvent.KEYCODE_COMMA
        "Period" -> KeyEvent.KEYCODE_PERIOD
        "Slash" -> KeyEvent.KEYCODE_SLASH
        "CapsLock" -> KeyEvent.KEYCODE_CAPS_LOCK
        else -> {
            if (name.startsWith("Key") && name.length == 4 && name[3] in 'A'..'Z') {
                KeyEvent.KEYCODE_A + (name[3] - 'A')
            } else if (name.startsWith("Digit") && name.length == 6 && name[5] in '0'..'9') {
                KeyEvent.KEYCODE_0 + (name[5] - '0')
            } else {
                null
            }
        }
    }
}
