package com.yomage.unbezel

import android.Manifest
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.pm.PackageManager
import android.database.ContentObserver
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings
import android.provider.Telephony
import androidx.core.content.ContextCompat
import androidx.core.content.edit
import org.json.JSONObject
import kotlin.concurrent.thread

data class ExtractedOtpInfo(
    val code: String,
    val sender: String?
)

/**
 * Coordinates opt-in SMS verification code detection, short-window deduplication,
 * sensitive local clipboard writes, and immediate 1-RTT delivery to online Personal devices.
 */
object OtpSyncManager {
    private const val PREFS_NAME = "unbezel_prefs"
    private const val KEY_OTP_AUTO_SYNC = "otp_auto_sync"
    private const val DEDUP_WINDOW_MS = 10_000L
    private const val OTP_RECENT_HANDLED_WINDOW_MS = 5_000L
    private const val MAX_DEDUP_ENTRIES = 32
    private const val SMS_DB_FRESHNESS_MS = 60_000L

    private val knownSmsPackages = setOf(
        "com.google.android.apps.messaging",
        "com.android.mms",
        "com.android.messaging",
        "com.samsung.android.messaging",
        "com.miui.mms",
        "com.xiaomi.mms",
        "com.oplus.mms",
        "com.coloros.mms",
        "com.oneplus.mms",
        "com.vivo.message",
        "com.huawei.message",
        "com.hihonor.mms",
        "com.sonyericsson.conversations",
        "com.motorola.messaging"
    )

    private val mainHandler by lazy { Handler(Looper.getMainLooper()) }
    private val dedupLock = Any()
    private val recentCodes = LinkedHashMap<String, Long>()
    @Volatile
    private var lastOtpHandledAtMs: Long = Long.MIN_VALUE
    @Volatile
    internal var otpExtractorOverride: ((String) -> ExtractedOtpInfo?)? = null

    fun isEnabled(context: Context): Boolean =
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .getBoolean(KEY_OTP_AUTO_SYNC, false)

    fun setEnabled(context: Context, enabled: Boolean) {
        context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
            .edit { putBoolean(KEY_OTP_AUTO_SYNC, enabled) }
    }

    fun isSmsPermissionGranted(context: Context): Boolean =
        ContextCompat.checkSelfPermission(context, Manifest.permission.RECEIVE_SMS) ==
            PackageManager.PERMISSION_GRANTED

    fun isReadSmsPermissionGranted(context: Context): Boolean =
        ContextCompat.checkSelfPermission(context, Manifest.permission.READ_SMS) ==
            PackageManager.PERMISSION_GRANTED

    fun isXiaomiRom(): Boolean {
        val m = Build.MANUFACTURER.orEmpty()
        val b = Build.BRAND.orEmpty()
        return m.equals("xiaomi", ignoreCase = true) ||
            b.equals("xiaomi", ignoreCase = true) ||
            b.equals("redmi", ignoreCase = true) ||
            b.equals("poco", ignoreCase = true)
    }

    fun isNotificationListenerEnabled(context: Context): Boolean {
        val enabled = Settings.Secure.getString(
            context.contentResolver,
            "enabled_notification_listeners"
        ) ?: return false
        val target = ComponentName(context, UnbezelNotificationListenerService::class.java)
            .flattenToString()
        val shortTarget = ComponentName(context, UnbezelNotificationListenerService::class.java)
            .flattenToShortString()
        return enabled.split(':').any { it.equals(target, ignoreCase = true) || it.equals(shortTarget, ignoreCase = true) }
    }

    fun isSmsNotificationPackage(context: Context, packageName: String?): Boolean {
        if (packageName.isNullOrBlank()) return false
        val defaultSms = runCatching { Telephony.Sms.getDefaultSmsPackage(context) }.getOrNull()
        return isSmsPackageName(packageName, defaultSms)
    }

    internal fun isSmsPackageName(packageName: String, defaultSmsPackage: String?): Boolean {
        if (!defaultSmsPackage.isNullOrBlank() && packageName == defaultSmsPackage) return true
        return packageName in knownSmsPackages
    }

    internal fun isLikelyRedactedNotification(text: String): Boolean {
        val lower = text.lowercase()
        return lower.contains("sensitive notification content hidden") ||
            lower.contains("sensitive content hidden") ||
            text.contains("敏感通知内容已隐藏") ||
            text.contains("隐藏了敏感通知") ||
            text.contains("已隐藏敏感内容")
    }

    internal fun shouldProcessCode(code: String, nowMs: Long = SystemClock.elapsedRealtime()): Boolean {
        if (code.isBlank()) return false
        synchronized(dedupLock) {
            val iter = recentCodes.entries.iterator()
            while (iter.hasNext()) {
                val entry = iter.next()
                val age = nowMs - entry.value
                if (age < 0L || age >= DEDUP_WINDOW_MS) {
                    iter.remove()
                }
            }
            val prev = recentCodes[code]
            if (prev != null && nowMs - prev in 0 until DEDUP_WINDOW_MS) {
                return false
            }
            recentCodes[code] = nowMs
            while (recentCodes.size > MAX_DEDUP_ENTRIES) {
                val oldestKey = recentCodes.entries.firstOrNull()?.key ?: break
                recentCodes.remove(oldestKey)
            }
            return true
        }
    }

    internal fun resetDedupForTest() {
        synchronized(dedupLock) {
            recentCodes.clear()
        }
        lastOtpHandledAtMs = Long.MIN_VALUE
        otpExtractorOverride = null
    }

    internal fun wasOtpRecentlyHandled(
        nowMs: Long = SystemClock.elapsedRealtime(),
        windowMs: Long = OTP_RECENT_HANDLED_WINDOW_MS,
    ): Boolean {
        val last = lastOtpHandledAtMs
        if (last == Long.MIN_VALUE) return false
        val age = nowMs - last
        return age in 0 until windowMs
    }

    internal fun recordOtpHandledAt(nowMs: Long = SystemClock.elapsedRealtime()) {
        lastOtpHandledAtMs = nowMs
    }

    fun extractOtp(rawText: String): ExtractedOtpInfo? {
        if (rawText.isBlank()) return null
        otpExtractorOverride?.let { return it(rawText) }
        val json = runCatching { JSONObject(UnbezelNative.nativeExtractOtp(rawText)) }.getOrNull()
            ?: return null
        if (!json.optBoolean("found", false)) return null
        val code = json.optString("code", "").trim()
        if (code.isEmpty()) return null
        val sender = json.optString("sender", "").trim().ifEmpty { null }
        return ExtractedOtpInfo(code = code, sender = sender)
    }

    /**
     * Handles an incoming SMS/notification text for OTP extraction and sync.
     *
     * Returns true when [rawText] matched an OTP verification message (whether freshly
     * dispatched or deduplicated within the short OTP window), allowing callers such as
     * [UnbezelNotificationListenerService] to avoid emitting a duplicate generic app alert.
     */
    fun handleIncomingMessage(
        context: Context,
        rawText: String,
        sourceTag: String,
        onComplete: (() -> Unit)? = null
    ): Boolean {
        val appCtx = context.applicationContext ?: context
        if (!isEnabled(appCtx)) {
            onComplete?.invoke()
            return false
        }
        val extracted = extractOtp(rawText)
        if (extracted == null) {
            mainHandler.post {
                // Never log raw SMS text or digits; only length and intake channel for diagnosis.
                UnbezelState.appendLog(
                    "info",
                    "收到短信（来源=$sourceTag，${rawText.length} 字），未匹配到验证码规则"
                )
                UnbezelState.notifyChanged()
            }
            onComplete?.invoke()
            return false
        }
        recordOtpHandledAt()
        if (!shouldProcessCode(extracted.code)) {
            mainHandler.post {
                UnbezelState.appendLog(
                    "info",
                    "跳过 10 秒内重复验证码（来源=$sourceTag，${extracted.code.length} 位）"
                )
                UnbezelState.notifyChanged()
            }
            onComplete?.invoke()
            return true
        }

        val senderLabel = extracted.sender.orEmpty()

        // Always copy locally on Android with sensitive flag so it is ready on-device too.
        writeSensitiveClipboard(appCtx, extracted.code)

        if (!UnbezelState.isConnected) {
            mainHandler.post {
                UnbezelState.clipboardStatus = "已复制验证码（${extracted.code.length} 位，暂无在线设备）"
                UnbezelState.appendLog(
                    "info",
                    "已复制短信验证码（${extracted.code.length} 位，来源=$sourceTag，当前离线不补发）"
                )
                UnbezelState.notifyChanged()
            }
            onComplete?.invoke()
            return true
        }

        thread(name = "unbezel-otp-push", isDaemon = true) {
            try {
                val raw = runCatching {
                    UnbezelNative.nativePushOtp(extracted.code, senderLabel)
                }.getOrNull()
                val obj = raw?.let { runCatching { JSONObject(it) }.getOrNull() }
                val sent = obj?.optInt("sent", 0) ?: 0
                val err = obj?.optString("error", "").orEmpty().trim()
                mainHandler.post {
                    if (sent > 0) {
                        UnbezelState.clipboardStatus =
                            "已自动同步验证码到 $sent 台设备（${extracted.code.length} 位）"
                        UnbezelState.appendLog(
                            "ok",
                            "已自动复制并同步短信验证码（${extracted.code.length} 位 -> $sent 台设备，来源=$sourceTag）"
                        )
                        UnbezelState.emitNotice("ok", "已自动同步验证码到 $sent 台设备")
                    } else if (err.isNotEmpty()) {
                        UnbezelState.clipboardStatus = "已复制验证码（${extracted.code.length} 位）"
                        UnbezelState.appendLog(
                            "warn",
                            "已复制短信验证码，但同步失败（来源=$sourceTag）：$err"
                        )
                    } else {
                        UnbezelState.clipboardStatus = "已复制验证码（${extracted.code.length} 位）"
                        UnbezelState.appendLog(
                            "info",
                            "已复制短信验证码（来源=$sourceTag，无已确认的在线个人设备）"
                        )
                    }
                    UnbezelState.notifyChanged()
                }
            } finally {
                onComplete?.invoke()
            }
        }
        return true
    }

    fun writeSensitiveClipboard(context: Context, text: String) {
        mainHandler.post {
            runCatching {
                val cm = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                UnbezelService.writeOwnClipboard(cm, "Unbezel 验证码", text, sensitive = true)
            }
        }
    }

    /**
     * Fallback observer watching `content://sms` when the user has granted `READ_SMS`.
     * Captures newly inserted inbox SMS rows on ROMs where `SMS_RECEIVED` broadcasts are
     * suppressed, while initializing its cursor at registration time so historical SMS
     * are never replayed.
     */
    class SmsInboxObserver(
        private val appContext: Context,
        handler: Handler
    ) : ContentObserver(handler) {
        @Volatile
        private var lastSeenId: Long = queryLatestInboxId()

        private fun queryLatestInboxId(): Long = runCatching {
            appContext.contentResolver.query(
                Telephony.Sms.Inbox.CONTENT_URI,
                arrayOf(Telephony.Sms._ID),
                null,
                null,
                "${Telephony.Sms._ID} DESC LIMIT 1"
            )?.use { cursor ->
                if (cursor.moveToFirst()) cursor.getLong(0) else 0L
            } ?: 0L
        }.getOrDefault(0L)

        override fun onChange(selfChange: Boolean) {
            super.onChange(selfChange)
            if (!isEnabled(appContext) || !isReadSmsPermissionGranted(appContext)) return
            val minDate = System.currentTimeMillis() - SMS_DB_FRESHNESS_MS
            val prevId = lastSeenId
            val freshBodies = ArrayList<String>(2)
            var newestId = prevId
            runCatching {
                appContext.contentResolver.query(
                    Telephony.Sms.Inbox.CONTENT_URI,
                    arrayOf(Telephony.Sms._ID, Telephony.Sms.BODY, Telephony.Sms.DATE),
                    "${Telephony.Sms._ID} > ? AND ${Telephony.Sms.DATE} >= ?",
                    arrayOf(prevId.toString(), minDate.toString()),
                    "${Telephony.Sms._ID} ASC"
                )?.use { cursor ->
                    while (cursor.moveToNext()) {
                        val id = cursor.getLong(0)
                        val body = cursor.getString(1)?.trim().orEmpty()
                        if (id > newestId) newestId = id
                        if (body.isNotEmpty()) freshBodies.add(body)
                    }
                }
            }
            if (newestId > prevId) {
                lastSeenId = newestId
            }
            for (body in freshBodies) {
                handleIncomingMessage(appContext, body, "sms_db")
            }
        }
    }
}
