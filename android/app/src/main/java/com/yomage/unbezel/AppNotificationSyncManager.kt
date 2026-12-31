package com.yomage.unbezel

import android.app.Notification
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.SystemClock
import android.service.notification.StatusBarNotification
import androidx.core.content.edit
import org.json.JSONObject
import java.security.MessageDigest
import java.util.Locale
import java.util.concurrent.Executor
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.ThreadPoolExecutor
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference

/**
 * Privacy-first, metadata-only cross-device app notification payload.
 * Intentionally carries NO notification title, message text, sender, or conversation content.
 */
data class AppNotificationMetadata(
    val notificationId: String,
    val appId: String,
    val appName: String,
    val unreadCount: Int?,
    val timestampMs: Long,
)

/**
 * Dismiss event emitted when a previously forwarded notification is cleared on Android.
 */
data class AppNotificationDismiss(
    val notificationId: String,
    val appId: String,
    val timestampMs: Long,
)

/**
 * User-facing installed application entry for the Settings allowlist picker.
 */
data class InstalledAppEntry(
    val packageName: String,
    val label: String,
    val isRecommended: Boolean = false,
)

/**
 * Transport boundary for sending metadata-only app notifications and dismissals
 * to online Personal devices. Wave 1 defaults to [NoOpNotificationTransport];
 * Wave 2 wires a native JNI implementation backed by `UnbezelNative`.
 */
interface NotificationTransport {
    /**
     * Publishes a metadata-only app notification to online Personal devices.
     * Returns true when accepted/dispatched by the transport.
     */
    fun publishAppNotification(notification: AppNotificationMetadata): Boolean

    /**
     * Dismisses a previously forwarded notification on online Personal devices.
     * Returns true when accepted/dispatched by the transport.
     */
    fun dismissAppNotification(dismiss: AppNotificationDismiss): Boolean
}

object NoOpNotificationTransport : NotificationTransport {
    override fun publishAppNotification(notification: AppNotificationMetadata): Boolean = false
    override fun dismissAppNotification(dismiss: AppNotificationDismiss): Boolean = false
}

/**
 * Production JNI-backed [NotificationTransport] dispatching metadata-only notifications and
 * dismissals in strict FIFO order on a single background daemon thread (`unbezel-notify-push`).
 *
 * Gated on [UnbezelState.isConnected] and strictly privacy-preserving (never logs app names,
 * notification IDs, or summaries).
 */
class NativeNotificationTransport(
    private val isConnected: () -> Boolean = { UnbezelState.isConnected },
    private val publishNative: (AppNotificationMetadata) -> String = { meta ->
        UnbezelNative.nativePublishDeviceNotification(
            notificationId = meta.notificationId,
            appId = meta.appId,
            appName = meta.appName,
            unreadCount = meta.unreadCount ?: 0,
            timestampMs = meta.timestampMs,
        )
    },
    private val dismissNative: (AppNotificationDismiss) -> String = { dismiss ->
        UnbezelNative.nativeDismissDeviceNotification(
            notificationId = dismiss.notificationId,
            appId = dismiss.appId,
            timestampMs = dismiss.timestampMs,
        )
    },
    private val executor: Executor = defaultExecutor,
    private val onPublishFailed: ((String) -> Unit)? = { notificationId ->
        AppNotificationSyncManager.forgetForwardedById(notificationId)
    },
) : NotificationTransport {
    override fun publishAppNotification(notification: AppNotificationMetadata): Boolean {
        if (!isConnected()) return false
        val syncResult = AtomicReference<Boolean?>(null)
        val submitted = runCatching {
            executor.execute {
                val ok = if (isConnected()) {
                    parseOkJson(runCatching { publishNative(notification) }.getOrNull())
                } else {
                    false
                }
                syncResult.set(ok)
                if (!ok) {
                    onPublishFailed?.invoke(notification.notificationId)
                }
            }
        }.isSuccess
        if (!submitted) return false
        return syncResult.get() ?: true
    }

    override fun dismissAppNotification(dismiss: AppNotificationDismiss): Boolean {
        if (!isConnected()) return false
        val syncResult = AtomicReference<Boolean?>(null)
        val submitted = runCatching {
            executor.execute {
                val ok = if (isConnected()) {
                    parseOkJson(runCatching { dismissNative(dismiss) }.getOrNull())
                } else {
                    false
                }
                syncResult.set(ok)
            }
        }.isSuccess
        if (!submitted) return false
        return syncResult.get() ?: true
    }

    companion object {
        private const val MAX_QUEUED_EVENTS = 64

        internal val defaultExecutor: Executor = ThreadPoolExecutor(
            1,
            1,
            0L,
            TimeUnit.MILLISECONDS,
            LinkedBlockingQueue(MAX_QUEUED_EVENTS),
        ) { runnable ->
            Thread(runnable, "unbezel-notify-push").apply { isDaemon = true }
        }

        val shared: NativeNotificationTransport = NativeNotificationTransport()

        internal fun parseOkJson(raw: String?): Boolean {
            if (raw.isNullOrBlank()) return false
            return runCatching { JSONObject(raw).optBoolean("ok", false) }.getOrDefault(false)
        }
    }
}

/**
 * Coordinates opt-in, privacy-first, metadata-only ("不用抓全文") cross-device app alerts.
 *
 * Privacy invariant: this manager NEVER reads `Notification.extras`, `EXTRA_TITLE`,
 * `EXTRA_TEXT`, `EXTRA_BIG_TEXT`, `MessagingStyle`, or `tickerText`. Only the hashed
 * notification key, package name, app display label, optional positive count, and
 * timestamp are extracted.
 */
object AppNotificationSyncManager {
    private const val PREFS_NAME = MainActivity.PREFS_NAME
    const val KEY_APP_NOTIFY_SYNC = "app_notify_sync"
    const val KEY_APP_NOTIFY_ALLOWLIST = "app_notify_allowlist"

    const val MAX_NOTIFICATION_ID_BYTES = 128
    const val MAX_APP_ID_BYTES = 128
    const val MAX_APP_NAME_BYTES = 64

    internal const val DEFAULT_DEBOUNCE_WINDOW_MS = 2_500L
    internal const val OTP_SUPPRESS_WINDOW_MS = 15_000L
    private const val MAX_DEBOUNCE_ENTRIES = 128
    private const val MAX_TRACKED_NOTIFICATIONS = 256
    private const val MAX_OTP_HANDLED_KEYS = 64

    internal val recommendedAppPackages: List<String> = listOf(
        "com.tencent.mm",
        "com.tencent.wework",
        "com.ss.android.lark",
        "com.larksuite.suite",
        "com.alibaba.android.rimet",
        "com.tencent.mobileqq",
        "com.tencent.tim",
        "org.telegram.messenger",
        "org.telegram.messenger.web",
        "com.whatsapp",
        "com.Slack",
        "com.microsoft.teams",
        "com.discord",
        "jp.naver.line.android",
        "org.thoughtcrime.securesms",
        "com.google.android.gm",
        "com.microsoft.office.outlook",
        "com.tencent.androidqqmail",
        "com.netease.mail",
        "com.google.android.apps.messaging",
    )

    private val recommendedRank: Map<String, Int> =
        recommendedAppPackages.withIndex().associate { (idx, pkg) -> pkg to idx }

    private data class ForwardedRecord(
        val notificationId: String,
        val appId: String,
    )

    private val stateLock = Any()
    private val lastSentAtByPackage = LinkedHashMap<String, Long>()
    private val forwardedByKey = LinkedHashMap<String, ForwardedRecord>()
    private val otpHandledKeys = LinkedHashMap<String, Long>()

    @Volatile
    var transport: NotificationTransport = NativeNotificationTransport.shared

    @Volatile
    internal var debounceWindowMs: Long = DEFAULT_DEBOUNCE_WINDOW_MS

    fun isEnabled(context: Context): Boolean =
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_APP_NOTIFY_SYNC, false)

    fun setEnabled(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit { putBoolean(KEY_APP_NOTIFY_SYNC, enabled) }
        if (!enabled) {
            synchronized(stateLock) {
                forwardedByKey.clear()
                lastSentAtByPackage.clear()
            }
        }
    }

    fun getAllowedPackages(context: Context): Set<String> {
        val raw = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getStringSet(KEY_APP_NOTIFY_ALLOWLIST, null)
            ?: return emptySet()
        // Never leak or mutate the live SharedPreferences set instance.
        return raw.mapNotNull { it.trim().takeIf(String::isNotEmpty) }.toSet()
    }

    fun setAllowedPackages(context: Context, packages: Set<String>) {
        val sanitized = packages.mapNotNull { it.trim().takeIf(String::isNotEmpty) }.toSet()
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit { putStringSet(KEY_APP_NOTIFY_ALLOWLIST, HashSet(sanitized)) }
    }

    fun setPackageAllowed(context: Context, packageName: String, allowed: Boolean): Set<String> {
        val trimmed = packageName.trim()
        if (trimmed.isEmpty()) return getAllowedPackages(context)
        val updated = LinkedHashSet(getAllowedPackages(context))
        if (allowed) {
            updated.add(trimmed)
        } else {
            updated.remove(trimmed)
        }
        setAllowedPackages(context, updated)
        return updated.toSet()
    }

    fun isPackageAllowed(context: Context, packageName: String?): Boolean {
        val pkg = packageName?.trim().orEmpty()
        if (pkg.isEmpty()) return false
        return pkg in getAllowedPackages(context)
    }

    fun isNotificationListenerEnabled(context: Context): Boolean =
        OtpSyncManager.isNotificationListenerEnabled(context)

    /**
     * Enumerates user-facing installed apps with launcher activities (excluding Unbezel itself),
     * prioritizing common IM and workplace communication apps first, followed by remaining apps
     * sorted alphabetically by friendly label.
     */
    fun queryInstalledUserApps(context: Context): List<InstalledAppEntry> {
        return queryInstalledUserApps(context.packageManager, context.packageName)
    }

    internal fun queryInstalledUserApps(
        packageManager: PackageManager,
        selfPackageName: String,
    ): List<InstalledAppEntry> {
        val launcherIntent = Intent(Intent.ACTION_MAIN).apply {
            addCategory(Intent.CATEGORY_LAUNCHER)
        }
        val resolved = runCatching {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                packageManager.queryIntentActivities(
                    launcherIntent,
                    PackageManager.ResolveInfoFlags.of(0L),
                )
            } else {
                @Suppress("DEPRECATION")
                packageManager.queryIntentActivities(launcherIntent, 0)
            }
        }.getOrDefault(emptyList())

        val seen = LinkedHashMap<String, InstalledAppEntry>()
        for (info in resolved) {
            val pkg = info.activityInfo?.packageName?.trim().orEmpty()
            if (pkg.isEmpty() || pkg == selfPackageName || pkg in seen) continue
            val rawLabel = runCatching { info.loadLabel(packageManager)?.toString() }.getOrNull()
                ?.trim()
                .takeIf { !it.isNullOrEmpty() }
                ?: resolveAppName(packageManager, pkg)
            val cleanLabel = sanitizeBoundedUtf8(rawLabel, MAX_APP_NAME_BYTES).ifEmpty { pkg }
            seen[pkg] = InstalledAppEntry(
                packageName = pkg,
                label = cleanLabel,
                isRecommended = pkg in recommendedRank,
            )
        }

        return seen.values.sortedWith(
            compareBy<InstalledAppEntry>(
                { recommendedRank[it.packageName] ?: Int.MAX_VALUE },
                { it.label.lowercase(Locale.getDefault()) },
                { it.packageName },
            )
        )
    }

    /**
     * Records that a notification key was already handled as an SMS OTP so we never emit
     * a duplicate generic app notification or spurious dismiss for it.
     */
    fun markHandledAsOtp(sbnKey: String?, nowMs: Long = SystemClock.elapsedRealtime()) {
        val key = sbnKey?.trim().orEmpty()
        if (key.isEmpty()) return
        synchronized(stateLock) {
            pruneOtpKeysLocked(nowMs)
            otpHandledKeys.remove(key)
            otpHandledKeys[key] = nowMs
            while (otpHandledKeys.size > MAX_OTP_HANDLED_KEYS) {
                val oldest = otpHandledKeys.entries.firstOrNull()?.key ?: break
                otpHandledKeys.remove(oldest)
            }
            forwardedByKey.remove(key)
        }
    }

    /**
     * Processes an incoming Android status bar notification and forwards metadata-only alert
     * information when opt-in, allowlist, filtering, OTP dedup, and per-package debounce allow.
     *
     * Returns true if a metadata alert was dispatched to [transport].
     */
    fun onNotificationPosted(
        context: Context,
        sbn: StatusBarNotification,
        activeNotifications: Array<StatusBarNotification>? = null,
        handledAsOtp: Boolean = false,
        nowMs: Long = SystemClock.elapsedRealtime(),
        wallTimeMs: Long = System.currentTimeMillis(),
    ): Boolean {
        val notification = sbn.notification ?: return false
        val rawKey = stableRawKey(sbn)
        if (handledAsOtp) {
            markHandledAsOtp(rawKey, nowMs)
            return false
        }

        val appCtx = context.applicationContext ?: context
        if (!isEnabled(appCtx)) return false

        val pkg = sbn.packageName?.trim().orEmpty()
        if (pkg.isEmpty() || pkg == appCtx.packageName) return false

        if (isOngoingOrForeground(sbn.isOngoing, notification.flags)) return false
        if (isGroupSummary(notification.flags)) return false
        if (!isPackageAllowed(appCtx, pkg)) return false

        val sanitizedAppId = sanitizeIdentifierUtf8(pkg, MAX_APP_ID_BYTES)
        if (sanitizedAppId.isEmpty()) return false

        val notificationId = buildNotificationId(rawKey)
        val nextRecord = ForwardedRecord(
            notificationId = notificationId,
            appId = sanitizedAppId,
        )

        // Atomically verify OTP/debounce gates and reserve both per-package debounce and
        // forwarded tracking before invoking transport outside stateLock so concurrent Binder
        // threads cannot bypass the 2.5s debounce window or race with async failure/dismiss.
        var prevSentAt: Long? = null
        var prevRecord: ForwardedRecord? = null
        synchronized(stateLock) {
            pruneOtpKeysLocked(nowMs)
            val otpAt = otpHandledKeys[rawKey]
            if (otpAt != null && nowMs - otpAt in 0 until OTP_SUPPRESS_WINDOW_MS) {
                return false
            }

            pruneDebounceLocked(nowMs)
            val window = debounceWindowMs
            val existingSent = lastSentAtByPackage[sanitizedAppId]
            if (window > 0L && existingSent != null && nowMs - existingSent in 0 until window) {
                return false
            }

            prevSentAt = lastSentAtByPackage.remove(sanitizedAppId)
            lastSentAtByPackage[sanitizedAppId] = nowMs
            while (lastSentAtByPackage.size > MAX_DEBOUNCE_ENTRIES) {
                val oldest = lastSentAtByPackage.entries.firstOrNull()?.key ?: break
                lastSentAtByPackage.remove(oldest)
            }

            prevRecord = forwardedByKey.remove(rawKey)
            forwardedByKey[rawKey] = nextRecord
            while (forwardedByKey.size > MAX_TRACKED_NOTIFICATIONS) {
                val oldest = forwardedByKey.entries.firstOrNull()?.key ?: break
                forwardedByKey.remove(oldest)
            }
        }

        val appName = resolveAppName(appCtx.packageManager, pkg)
        val activeCount = countActiveNotificationsForPackage(pkg, activeNotifications)
        val positiveNumber = notification.number.takeIf { it > 0 }
        val unreadCount = listOfNotNull(positiveNumber, activeCount).maxOrNull()
        val timestampMs = sbn.postTime.takeIf { it > 0L } ?: wallTimeMs

        val metadata = AppNotificationMetadata(
            notificationId = notificationId,
            appId = sanitizedAppId,
            appName = appName,
            unreadCount = unreadCount,
            timestampMs = timestampMs,
        )

        val dispatched = runCatching {
            transport.publishAppNotification(metadata)
        }.getOrDefault(false)

        if (!dispatched) {
            synchronized(stateLock) {
                if (lastSentAtByPackage[sanitizedAppId] == nowMs) {
                    val priorSent = prevSentAt
                    if (priorSent != null) {
                        lastSentAtByPackage[sanitizedAppId] = priorSent
                    } else {
                        lastSentAtByPackage.remove(sanitizedAppId)
                    }
                }
                if (forwardedByKey[rawKey] == nextRecord) {
                    val priorRec = prevRecord
                    if (priorRec != null) {
                        forwardedByKey[rawKey] = priorRec
                    } else {
                        forwardedByKey.remove(rawKey)
                    }
                }
            }
        }
        return dispatched
    }

    /**
     * Emits a dismiss event if [sbn] was previously forwarded as a cross-device app alert.
     *
     * Returns true if a dismiss event was dispatched to [transport].
     */
    fun onNotificationRemoved(
        context: Context,
        sbn: StatusBarNotification,
        wallTimeMs: Long = System.currentTimeMillis(),
    ): Boolean {
        val rawKey = stableRawKey(sbn)
        val record = synchronized(stateLock) {
            otpHandledKeys.remove(rawKey)
            forwardedByKey.remove(rawKey)
        } ?: return false

        val appCtx = context.applicationContext ?: context
        if (!isEnabled(appCtx)) return false

        val dismiss = AppNotificationDismiss(
            notificationId = record.notificationId,
            appId = record.appId,
            timestampMs = wallTimeMs,
        )
        return runCatching {
            transport.dismissAppNotification(dismiss)
        }.getOrDefault(false)
    }

    internal fun isOngoingOrForeground(isOngoing: Boolean, flags: Int): Boolean {
        return isOngoing ||
            (flags and Notification.FLAG_ONGOING_EVENT) != 0 ||
            (flags and Notification.FLAG_FOREGROUND_SERVICE) != 0
    }

    internal fun isGroupSummary(flags: Int): Boolean {
        return (flags and Notification.FLAG_GROUP_SUMMARY) != 0
    }

    internal fun countActiveNotificationsForPackage(
        packageName: String,
        activeNotifications: Array<StatusBarNotification>?,
    ): Int? {
        if (activeNotifications == null) return null
        var count = 0
        for (item in activeNotifications) {
            if (item.packageName != packageName) continue
            val n = item.notification ?: continue
            if (isOngoingOrForeground(item.isOngoing, n.flags)) continue
            if (isGroupSummary(n.flags)) continue
            count++
        }
        return count.takeIf { it > 0 }
    }

    internal fun resolveAppName(packageManager: PackageManager, packageName: String): String {
        val rawLabel = runCatching {
            val appInfo = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                packageManager.getApplicationInfo(
                    packageName,
                    PackageManager.ApplicationInfoFlags.of(0L),
                )
            } else {
                @Suppress("DEPRECATION")
                packageManager.getApplicationInfo(packageName, 0)
            }
            packageManager.getApplicationLabel(appInfo)?.toString()
        }.getOrNull()
        val candidate = rawLabel?.trim().takeIf { !it.isNullOrEmpty() } ?: packageName
        return sanitizeBoundedUtf8(candidate, MAX_APP_NAME_BYTES)
            .ifEmpty { sanitizeBoundedUtf8(packageName, MAX_APP_NAME_BYTES) }
    }

    /**
     * Hashes the Android notification key into a deterministic, fixed-size ASCII token.
     * Hashing keeps `notificationId` bounded (36 bytes <= 128 B) and prevents leaking
     * conversation/contact tags that some apps embed in `StatusBarNotification.key`.
     */
    internal fun buildNotificationId(rawKey: String): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest(rawKey.toByteArray(Charsets.UTF_8))
        val hex = StringBuilder(36)
        hex.append("and-")
        for (i in 0 until 16) {
            val b = digest[i].toInt() and 0xFF
            hex.append(HEX_CHARS[b ushr 4])
            hex.append(HEX_CHARS[b and 0x0F])
        }
        return hex.toString()
    }

    internal fun isForbiddenNotifyChar(ch: Char): Boolean {
        return Character.isISOControl(ch) ||
            ch == '\u2028' ||
            ch == '\u2029' ||
            ch == '\u200E' ||
            ch == '\u200F' ||
            ch in '\u202A'..'\u202E' ||
            ch in '\u2066'..'\u2069' ||
            ch == '\uFEFF'
    }

    internal fun sanitizeIdentifierUtf8(raw: String, maxBytes: Int): String {
        if (maxBytes <= 0 || raw.isEmpty()) return ""
        val cleaned = StringBuilder(raw.length)
        for (ch in raw) {
            if (!isForbiddenNotifyChar(ch)) {
                cleaned.append(ch)
            }
        }
        return truncateUtf8Bytes(cleaned.toString().trim(), maxBytes).trimEnd()
    }

    internal fun sanitizeBoundedUtf8(raw: String, maxBytes: Int): String {
        if (maxBytes <= 0 || raw.isEmpty()) return ""
        val cleaned = StringBuilder(raw.length)
        var prevSpace = false
        for (ch in raw) {
            when {
                ch == '\r' || ch == '\n' || ch == '\t' || ch == '\u2028' || ch == '\u2029' -> {
                    if (!prevSpace && cleaned.isNotEmpty()) {
                        cleaned.append(' ')
                        prevSpace = true
                    }
                }
                isForbiddenNotifyChar(ch) -> {
                    // Drop C0/C1 controls, bidi overrides, and BOM completely.
                }
                ch.isWhitespace() -> {
                    if (!prevSpace && cleaned.isNotEmpty()) {
                        cleaned.append(' ')
                        prevSpace = true
                    }
                }
                else -> {
                    cleaned.append(ch)
                    prevSpace = false
                }
            }
        }
        return truncateUtf8Bytes(cleaned.toString().trim(), maxBytes).trimEnd()
    }

    private fun truncateUtf8Bytes(trimmed: String, maxBytes: Int): String {
        if (trimmed.toByteArray(Charsets.UTF_8).size <= maxBytes) return trimmed

        val out = StringBuilder(trimmed.length)
        var usedBytes = 0
        var i = 0
        while (i < trimmed.length) {
            val cp = trimmed.codePointAt(i)
            val charCount = Character.charCount(cp)
            val cpBytes = when {
                cp <= 0x7F -> 1
                cp <= 0x7FF -> 2
                cp <= 0xFFFF -> 3
                else -> 4
            }
            if (usedBytes + cpBytes > maxBytes) break
            out.appendCodePoint(cp)
            usedBytes += cpBytes
            i += charCount
        }
        return out.toString()
    }

    internal fun forgetForwardedById(notificationId: String) {
        if (notificationId.isBlank()) return
        synchronized(stateLock) {
            val iter = forwardedByKey.entries.iterator()
            while (iter.hasNext()) {
                if (iter.next().value.notificationId == notificationId) {
                    iter.remove()
                }
            }
        }
    }

    internal fun resetForTest() {
        synchronized(stateLock) {
            lastSentAtByPackage.clear()
            forwardedByKey.clear()
            otpHandledKeys.clear()
        }
        debounceWindowMs = DEFAULT_DEBOUNCE_WINDOW_MS
        transport = NoOpNotificationTransport
    }

    internal fun trackedCountForTest(): Int = synchronized(stateLock) { forwardedByKey.size }

    private fun stableRawKey(sbn: StatusBarNotification): String {
        val key = sbn.key?.trim().orEmpty()
        if (key.isNotEmpty()) return key
        return "${sbn.packageName.orEmpty()}:${sbn.id}:${sbn.tag.orEmpty()}"
    }

    private fun pruneDebounceLocked(nowMs: Long) {
        val window = debounceWindowMs
        val iter = lastSentAtByPackage.entries.iterator()
        while (iter.hasNext()) {
            val entry = iter.next()
            val age = nowMs - entry.value
            if (age < 0L || age >= window) {
                iter.remove()
            }
        }
    }

    private fun pruneOtpKeysLocked(nowMs: Long) {
        val iter = otpHandledKeys.entries.iterator()
        while (iter.hasNext()) {
            val entry = iter.next()
            val age = nowMs - entry.value
            if (age < 0L || age >= OTP_SUPPRESS_WINDOW_MS) {
                iter.remove()
            }
        }
    }

    private val HEX_CHARS = charArrayOf(
        '0', '1', '2', '3', '4', '5', '6', '7',
        '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
    )
}
