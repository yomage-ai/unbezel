package com.yomage.unbezel

import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.content.pm.PackageManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import androidx.core.content.FileProvider
import org.json.JSONObject
import java.io.BufferedInputStream
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

data class AndroidReleaseInfo(
    val version: String,
    val pubDate: String,
    val notes: String,
    val url: String,
    val fallbackUrls: List<String>,
    val sha256: String,
    val size: Long
)

sealed class AppUpdateState {
    object Idle : AppUpdateState()
    object Checking : AppUpdateState()
    data class UpToDate(val currentVersion: String) : AppUpdateState()
    data class Available(val release: AndroidReleaseInfo) : AppUpdateState()
    data class Downloading(
        val release: AndroidReleaseInfo,
        val downloadedBytes: Long,
        val totalBytes: Long
    ) : AppUpdateState()
    data class ReadyToInstall(val release: AndroidReleaseInfo, val apkFile: File) : AppUpdateState()
    data class Failed(val message: String, val release: AndroidReleaseInfo? = null) : AppUpdateState()
}

object AppUpdater {
    const val MANIFEST_URL =
        "https://github.com/yomage-ai/unbezel/releases/latest/download/latest.json"
    const val RELEASE_PAGE_URL =
        "https://github.com/yomage-ai/unbezel/releases/latest"
    const val ACTION_INSTALL_RESULT = "com.yomage.unbezel.INSTALL_RESULT"

    private const val PLATFORM_KEY = "android-universal"
    private const val UPDATES_DIR = "updates"
    private const val PREFS_NAME = "unbezel_prefs"
    private const val KEY_SKIPPED_VERSION = "skipped_update_version"
    private const val CONNECT_TIMEOUT_MS = 15_000
    private const val READ_TIMEOUT_MS = 30_000
    private const val MAX_REDIRECTS = 8
    private const val MAX_MANIFEST_BYTES = 512 * 1024

    private val executor = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "unbezel-updater").apply { isDaemon = true }
    }
    private val mainHandler = Handler(Looper.getMainLooper())
    private val downloadCancelled = AtomicBoolean(false)
    private val installSubmitting = AtomicBoolean(false)

    @Volatile
    var state: AppUpdateState = AppUpdateState.Idle
        private set

    @Volatile
    var channel = "stable"
        private set
    @Volatile
    var reportedAt = System.currentTimeMillis()
        private set

    private val listeners = mutableSetOf<(AppUpdateState) -> Unit>()

    fun addListener(listener: (AppUpdateState) -> Unit) {
        synchronized(listeners) {
            listeners.add(listener)
        }
        mainHandler.post { listener(state) }
    }

    fun removeListener(listener: (AppUpdateState) -> Unit) {
        synchronized(listeners) {
            listeners.remove(listener)
        }
    }

    private fun publishState(newState: AppUpdateState) {
        if (newState !is AppUpdateState.Downloading || state !is AppUpdateState.Downloading) {
            reportedAt = System.currentTimeMillis()
        }
        state = newState
        val snapshot = synchronized(listeners) { listeners.toList() }
        mainHandler.post {
            for (l in snapshot) {
                l(newState)
            }
        }
    }

    fun currentAppVersion(context: Context): String {
        return try {
            val info = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                context.packageManager.getPackageInfo(
                    context.packageName,
                    PackageManager.PackageInfoFlags.of(0)
                )
            } else {
                @Suppress("DEPRECATION")
                context.packageManager.getPackageInfo(context.packageName, 0)
            }
            info.versionName?.trim().orEmpty().ifEmpty { "0.0.0" }
        } catch (_: Throwable) {
            "0.0.0"
        }
    }

    fun isVersionSkipped(context: Context, version: String): Boolean {
        val skipped = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getString(KEY_SKIPPED_VERSION, null)
            ?.trim()
            .orEmpty()
        return skipped.isNotEmpty() && normalizeVersion(skipped) == normalizeVersion(version)
    }

    fun skipVersion(context: Context, version: String) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit()
            .putString(KEY_SKIPPED_VERSION, normalizeVersion(version))
            .apply()
    }

    fun cleanupStaleApks(context: Context) {
        val current = normalizeVersion(currentAppVersion(context))
        val updatesDir = File(context.filesDir, UPDATES_DIR)
        executor.execute {
            if (!updatesDir.isDirectory) return@execute
            updatesDir.listFiles()?.forEach { file ->
                if (!file.isFile) return@forEach
                val name = file.name
                if (name.endsWith(".part")) {
                    file.delete()
                } else if (name.endsWith(".apk")) {
                    val ver = name.removePrefix("unbezel-").removeSuffix(".apk")
                    if (!isNewerVersion(ver, current)) {
                        file.delete()
                    }
                }
            }
        }
    }

    fun checkForUpdates(
        context: Context,
        manual: Boolean,
        onComplete: ((AppUpdateState) -> Unit)? = null
    ) {
        if (state is AppUpdateState.Checking || state is AppUpdateState.Downloading) {
            onComplete?.let { cb -> mainHandler.post { cb(state) } }
            return
        }
        val appCtx = context.applicationContext
        val currentVersion = currentAppVersion(appCtx)
        publishState(AppUpdateState.Checking)

        executor.execute {
            val resultState = try {
                val manifestText = fetchManifestJson(MANIFEST_URL)
                val release = parseRelease(manifestText)
                if (release == null) {
                    AppUpdateState.UpToDate(currentVersion)
                } else if (isNewerVersion(release.version, currentVersion)) {
                    val cachedApk = targetApkFile(appCtx, release.version)
                    if (cachedApk.isFile && verifySha256(cachedApk, release.sha256)) {
                        AppUpdateState.ReadyToInstall(release, cachedApk)
                    } else {
                        AppUpdateState.Available(release)
                    }
                } else {
                    AppUpdateState.UpToDate(currentVersion)
                }
            } catch (t: Throwable) {
                val msg = friendlyError(t)
                UnbezelState.appendLog("warn", "检查更新失败: $msg")
                AppUpdateState.Failed(msg)
            }

            if (resultState is AppUpdateState.Available) {
                UnbezelState.appendLog(
                    "info",
                    "发现新版本 v${resultState.release.version}（当前 v$currentVersion）"
                )
            } else if (manual && resultState is AppUpdateState.UpToDate) {
                UnbezelState.appendLog("info", "当前已是最新版本 v$currentVersion")
            }

            publishState(resultState)
            onComplete?.let { cb -> mainHandler.post { cb(resultState) } }
        }
    }

    fun startDownload(
        context: Context,
        release: AndroidReleaseInfo,
        onReady: ((File) -> Unit)? = null
    ) {
        if (state is AppUpdateState.Downloading) return
        val appCtx = context.applicationContext
        downloadCancelled.set(false)
        publishState(AppUpdateState.Downloading(release, 0L, release.size))

        executor.execute {
            val updatesDir = File(appCtx.filesDir, UPDATES_DIR).apply { mkdirs() }
            val finalApk = targetApkFile(appCtx, release.version)
            val partFile = File(updatesDir, "${finalApk.name}.part")

            if (finalApk.isFile && verifySha256(finalApk, release.sha256)) {
                publishState(AppUpdateState.ReadyToInstall(release, finalApk))
                onReady?.let { cb -> mainHandler.post { cb(finalApk) } }
                return@execute
            }

            val urls = buildList {
                add(release.url)
                addAll(release.fallbackUrls)
            }.distinct()

            var lastError: Throwable? = null
            for (candidateUrl in urls) {
                if (downloadCancelled.get()) break
                try {
                    partFile.delete()
                    downloadWithSha256(candidateUrl, partFile, release)
                    if (downloadCancelled.get()) {
                        partFile.delete()
                        break
                    }
                    if (finalApk.exists()) finalApk.delete()
                    if (!partFile.renameTo(finalApk)) {
                        partFile.copyTo(finalApk, overwrite = true)
                        partFile.delete()
                    }
                    UnbezelState.appendLog(
                        "ok",
                        "已下载并校验 v${release.version} 安装包（SHA-256 通过）"
                    )
                    publishState(AppUpdateState.ReadyToInstall(release, finalApk))
                    onReady?.let { cb -> mainHandler.post { cb(finalApk) } }
                    return@execute
                } catch (t: Throwable) {
                    partFile.delete()
                    if (downloadCancelled.get()) break
                    lastError = t
                    UnbezelState.appendLog("warn", "下载更新源失败，尝试回退: ${t.message}")
                }
            }

            if (downloadCancelled.get()) {
                UnbezelState.appendLog("info", "已取消下载 v${release.version}")
                publishState(AppUpdateState.Available(release))
            } else {
                val msg = friendlyError(lastError ?: IOException("下载失败"))
                UnbezelState.appendLog("error", "下载更新失败: $msg")
                publishState(AppUpdateState.Failed(msg, release))
            }
        }
    }

    fun cancelDownload() {
        downloadCancelled.set(true)
    }

    fun installApk(
        context: Context,
        apkFile: File,
        onError: ((String) -> Unit)? = null,
    ) {
        if (!apkFile.isFile) {
            onError?.let { cb -> mainHandler.post { cb("安装包已被清理，请重新下载") } }
            return
        }
        if (!installSubmitting.compareAndSet(false, true)) {
            return
        }
        val appCtx = context.applicationContext
        executor.execute {
            try {
                installApkViaSession(appCtx, apkFile)
            } catch (t: Throwable) {
                UnbezelState.appendLog("warn", "会话式安装启动失败，回退系统安装器: ${t.message}")
                mainHandler.post {
                    runCatching { appCtx.startActivity(buildInstallIntent(appCtx, apkFile)) }
                        .onFailure { fallbackErr ->
                            onError?.invoke("无法拉起系统安装程序：${fallbackErr.message}")
                        }
                }
            } finally {
                installSubmitting.set(false)
            }
        }
    }

    internal fun installApkViaSession(context: Context, apkFile: File): Int {
        val appCtx = context.applicationContext
        val installer = appCtx.packageManager.packageInstaller
        val size = apkFile.length().takeIf { it > 0L } ?: -1L
        val params = PackageInstaller.SessionParams(
            PackageInstaller.SessionParams.MODE_FULL_INSTALL,
        ).apply {
            setAppPackageName(appCtx.packageName)
            setInstallReason(PackageManager.INSTALL_REASON_USER)
            if (size > 0L) {
                setSize(size)
            }
        }

        val sessionId = installer.createSession(params)
        var committed = false
        try {
            installer.openSession(sessionId).use { session ->
                session.openWrite("base.apk", 0L, size).use { output ->
                    FileInputStream(apkFile).use { input ->
                        input.copyTo(output, 32 * 1024)
                    }
                    session.fsync(output)
                }
                val callbackIntent = Intent(appCtx, AppInstallResultReceiver::class.java).apply {
                    action = ACTION_INSTALL_RESULT
                }
                val flags = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                    PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE
                } else {
                    PendingIntent.FLAG_UPDATE_CURRENT
                }
                val pendingIntent = PendingIntent.getBroadcast(
                    appCtx,
                    sessionId,
                    callbackIntent,
                    flags,
                )
                session.commit(pendingIntent.intentSender)
                committed = true
            }
            return sessionId
        } finally {
            if (!committed) {
                runCatching { installer.abandonSession(sessionId) }
            }
        }
    }

    fun buildInstallIntent(context: Context, apkFile: File): Intent {
        val uri = FileProvider.getUriForFile(
            context,
            "${context.packageName}.fileprovider",
            apkFile
        )
        return Intent(Intent.ACTION_VIEW).apply {
            setDataAndType(uri, "application/vnd.android.package-archive")
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        }
    }

    fun normalizeVersion(raw: String): String {
        return raw.trim().removePrefix("v").removePrefix("V")
    }

    fun isNewerVersion(latestRaw: String, currentRaw: String): Boolean {
        val latest = parseSemver(latestRaw) ?: return false
        val current = parseSemver(currentRaw) ?: return false
        val maxLen = maxOf(latest.core.size, current.core.size)
        for (i in 0 until maxLen) {
            val l = latest.core.getOrElse(i) { 0 }
            val c = current.core.getOrElse(i) { 0 }
            if (l != c) return l > c
        }
        return when {
            latest.preRelease.isEmpty() && current.preRelease.isNotEmpty() -> true
            latest.preRelease.isNotEmpty() && current.preRelease.isEmpty() -> false
            latest.preRelease == current.preRelease -> false
            else -> latest.preRelease > current.preRelease
        }
    }

    private data class ParsedSemver(val core: List<Int>, val preRelease: String)

    private fun parseSemver(raw: String): ParsedSemver? {
        val cleaned = normalizeVersion(raw).substringBefore("+")
        if (cleaned.isEmpty()) return null
        val dashIdx = cleaned.indexOf('-')
        val corePart = if (dashIdx >= 0) cleaned.substring(0, dashIdx) else cleaned
        val prePart = if (dashIdx >= 0) cleaned.substring(dashIdx + 1) else ""
        val parts = corePart.split('.')
        if (parts.isEmpty()) return null
        val nums = parts.map { it.toIntOrNull() ?: return null }
        return ParsedSemver(nums, prePart)
    }

    private fun targetApkFile(context: Context, version: String): File {
        val safeVer = normalizeVersion(version).replace(Regex("[^0-9A-Za-z._-]"), "_")
        return File(File(context.filesDir, UPDATES_DIR), "unbezel-$safeVer.apk")
    }

    private fun fetchManifestJson(urlStr: String): String {
        val conn = openHttpsConnection(urlStr)
        try {
            val code = conn.responseCode
            if (code !in 200..299) {
                throw IOException("服务器返回 HTTP $code")
            }
            val bytes = conn.inputStream.use { input ->
                val out = java.io.ByteArrayOutputStream()
                val buf = ByteArray(8192)
                var total = 0
                while (true) {
                    val n = input.read(buf)
                    if (n < 0) break
                    total += n
                    if (total > MAX_MANIFEST_BYTES) {
                        throw IOException("更新清单体积过大")
                    }
                    out.write(buf, 0, n)
                }
                out.toByteArray()
            }
            return bytes.toString(Charsets.UTF_8)
        } finally {
            conn.disconnect()
        }
    }

    private fun parseRelease(jsonText: String): AndroidReleaseInfo? {
        val root = JSONObject(jsonText)
        channel = root.optString("channel", "stable").trim().ifBlank { "stable" }
        val version = normalizeVersion(root.optString("version", ""))
        if (version.isEmpty()) return null
        val pubDate = root.optString("pub_date", "").trim()
        val notes = root.optString("notes", "").trim()
        val platforms = root.optJSONObject("platforms") ?: return null
        val androidObj = platforms.optJSONObject(PLATFORM_KEY) ?: return null
        val url = androidObj.optString("url", "").trim()
        val sha256 = androidObj.optString("sha256", "").trim().lowercase(Locale.US)
        val size = androidObj.optLong("size", 0L)
        if (!url.startsWith("https://", ignoreCase = true)) {
            throw IOException("安装包地址未使用 HTTPS")
        }
        if (!Regex("^[0-9a-f]{64}$").matches(sha256)) {
            throw IOException("更新清单缺少有效的 SHA-256 校验值")
        }
        val fallbacks = mutableListOf<String>()
        val fbArray = androidObj.optJSONArray("fallback_urls")
        if (fbArray != null) {
            for (i in 0 until fbArray.length()) {
                val fb = fbArray.optString(i, "").trim()
                if (fb.startsWith("https://", ignoreCase = true)) {
                    fallbacks.add(fb)
                }
            }
        }
        return AndroidReleaseInfo(
            version = version,
            pubDate = pubDate,
            notes = notes,
            url = url,
            fallbackUrls = fallbacks,
            sha256 = sha256,
            size = size
        )
    }

    private fun downloadWithSha256(
        urlStr: String,
        targetPart: File,
        release: AndroidReleaseInfo
    ) {
        val conn = openHttpsConnection(urlStr)
        try {
            val code = conn.responseCode
            if (code !in 200..299) {
                throw IOException("下载返回 HTTP $code")
            }
            val contentLength = conn.contentLengthLong.takeIf { it > 0L } ?: release.size
            val digest = MessageDigest.getInstance("SHA-256")
            var downloaded = 0L
            var lastEmitTime = 0L

            BufferedInputStream(conn.inputStream, 32 * 1024).use { input ->
                FileOutputStream(targetPart).use { output ->
                    val buf = ByteArray(32 * 1024)
                    while (true) {
                        if (downloadCancelled.get()) {
                            return
                        }
                        val n = input.read(buf)
                        if (n < 0) break
                        output.write(buf, 0, n)
                        digest.update(buf, 0, n)
                        downloaded += n

                        val now = System.currentTimeMillis()
                        if (now - lastEmitTime >= 120L || (contentLength > 0 && downloaded >= contentLength)) {
                            lastEmitTime = now
                            publishState(AppUpdateState.Downloading(release, downloaded, contentLength))
                        }
                    }
                    output.fd.sync()
                }
            }

            if (downloadCancelled.get()) return
            val actualHex = digest.digest().joinToString("") { "%02x".format(it) }
            if (!actualHex.equals(release.sha256, ignoreCase = true)) {
                throw IOException("安装包校验失败（SHA-256 不匹配）")
            }
        } finally {
            conn.disconnect()
        }
    }

    private fun verifySha256(file: File, expectedHex: String): Boolean {
        return try {
            val digest = MessageDigest.getInstance("SHA-256")
            FileInputStream(file).use { input ->
                val buf = ByteArray(32 * 1024)
                while (true) {
                    val n = input.read(buf)
                    if (n < 0) break
                    digest.update(buf, 0, n)
                }
            }
            val actualHex = digest.digest().joinToString("") { "%02x".format(it) }
            actualHex.equals(expectedHex, ignoreCase = true)
        } catch (_: Throwable) {
            false
        }
    }

    private fun openHttpsConnection(initialUrl: String): HttpURLConnection {
        var currentUrl = initialUrl
        for (hop in 0..MAX_REDIRECTS) {
            val parsed = URL(currentUrl)
            if (!parsed.protocol.equals("https", ignoreCase = true)) {
                throw IOException("仅允许 HTTPS 更新链接")
            }
            val conn = (parsed.openConnection() as HttpURLConnection).apply {
                instanceFollowRedirects = false
                connectTimeout = CONNECT_TIMEOUT_MS
                readTimeout = READ_TIMEOUT_MS
                requestMethod = "GET"
                setRequestProperty("User-Agent", "Unbezel-Android-Updater")
                setRequestProperty("Accept", "*/*")
                setRequestProperty("Cache-Control", "no-cache")
            }
            val code = conn.responseCode
            if (code in listOf(301, 302, 303, 307, 308)) {
                val location = conn.getHeaderField("Location")
                conn.disconnect()
                if (location.isNullOrBlank()) {
                    throw IOException("重定向缺少 Location 头")
                }
                currentUrl = URL(parsed, location).toString()
                continue
            }
            return conn
        }
        throw IOException("更新链接重定向次数过多")
    }

    private fun friendlyError(t: Throwable): String {
        val msg = t.message?.trim().orEmpty()
        return when {
            msg.isNotEmpty() -> msg
            t is java.net.UnknownHostException -> "无法连接更新服务器，请检查网络"
            t is java.net.SocketTimeoutException -> "连接更新服务器超时"
            else -> "检查或下载更新失败"
        }
    }
}
