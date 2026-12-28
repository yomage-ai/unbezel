package com.yomage.unbezel

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import androidx.core.app.NotificationCompat
import androidx.core.app.RemoteInput

/**
 * Handles inline notification direct-reply (`RemoteInput`) for Android 11+ Wireless Debugging
 * 6-digit pairing code entry without leaving Android's pairing code dialog.
 */
class AdbPairingNotificationReceiver : BroadcastReceiver() {
    companion object {
        const val ACTION_SUBMIT_CODE = "com.yomage.unbezel.ADB_PAIR_SUBMIT_CODE"
        const val KEY_PAIRING_CODE = "pairing_code"
        const val EXTRA_PAIRING_PORT = "pairing_port"
        private const val CHANNEL_ID = "unbezel_adb_pairing"
        private const val NOTIF_ID = 1042

        /**
         * Parses direct-reply text from the pairing notification:
         * - `"123456"` (when mDNS already resolved `fallbackPort`)
         * - `"37891 123456"` or `"37891:123456"` or `"192.168.1.2:37891 123456"` (works even
         *   before mDNS resolves a port or if the dialog port changed).
         */
        internal fun parsePairingReplyInput(raw: String, fallbackPort: Int?): Pair<Int, String>? {
            val trimmed = raw.trim()
            if (trimmed.isEmpty()) return null
            val tokens = trimmed.split(Regex("[\\s,，;；]+")).filter { it.isNotEmpty() }
            if (tokens.size == 1) {
                val single = tokens[0]
                // Support "37891:123456" or "37891-123456"
                val pairMatch = Regex("^(\\d{1,5})[:：\\-/](\\d{6})$").matchEntire(single)
                if (pairMatch != null) {
                    val p = pairMatch.groupValues[1].toIntOrNull()
                    val c = pairMatch.groupValues[2]
                    if (p != null && p in 1..65535) return p to c
                }
                val digits = single.filter { it.isDigit() }
                if (digits.length == 6 && fallbackPort != null && fallbackPort in 1..65535) {
                    return fallbackPort to digits
                }
                return null
            }

            // Two or more tokens: extract port (supporting "192.168.1.2:37891" or "37891") and 6-digit code.
            var parsedPort: Int? = null
            var parsedCode: String? = null
            for (tok in tokens) {
                val hostPort = tok.substringAfterLast(':', missingDelimiterValue = "")
                if (hostPort.isNotEmpty() && hostPort.all { it.isDigit() } && hostPort.length in 1..5) {
                    val p = hostPort.toIntOrNull()
                    if (p != null && p in 1..65535 && parsedPort == null) {
                        parsedPort = p
                        continue
                    }
                }
                val digits = tok.filter { it.isDigit() }
                if (digits.length == 6 && parsedCode == null) {
                    parsedCode = digits
                } else if (digits.length in 1..5 && parsedPort == null) {
                    val p = digits.toIntOrNull()
                    if (p != null && p in 1..65535) parsedPort = p
                }
            }
            val effectivePort = parsedPort ?: fallbackPort
            if (effectivePort != null && effectivePort in 1..65535 && parsedCode != null) {
                return effectivePort to parsedCode
            }
            return null
        }

        fun ensureChannel(context: Context) {
            val nm = context.getSystemService(NotificationManager::class.java)
            val channel = NotificationChannel(
                CHANNEL_ID,
                "增强模式无线调试配对",
                NotificationManager.IMPORTANCE_HIGH,
            ).apply {
                description = "用于在系统「无线调试」页面直接输入 6 位配对码"
            }
            nm.createNotificationChannel(channel)
        }

        fun showPairingNotification(context: Context, pairingPort: Int?) {
            ensureChannel(context)
            val nm = context.getSystemService(NotificationManager::class.java)
            val hasPort = pairingPort != null && pairingPort in 1..65535
            val remoteInput = RemoteInput.Builder(KEY_PAIRING_CODE)
                .setLabel(if (hasPort) "输入 6 位配对码" else "输入 端口 配对码（例: 37891 123456）")
                .build()
            val replyIntent = Intent(context, AdbPairingNotificationReceiver::class.java).apply {
                action = ACTION_SUBMIT_CODE
                if (hasPort) {
                    putExtra(EXTRA_PAIRING_PORT, pairingPort)
                }
            }
            val replyPending = PendingIntent.getBroadcast(
                context,
                NOTIF_ID,
                replyIntent,
                PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
            )
            val action = NotificationCompat.Action.Builder(
                R.mipmap.unbezel,
                "输入配对码",
                replyPending,
            ).addRemoteInput(remoteInput).build()

            val builder = NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.mipmap.unbezel)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .addAction(action)

            if (hasPort) {
                builder
                    .setContentTitle("已发现本机配对端口 $pairingPort")
                    .setContentText("保持弹窗打开，点下方「输入配对码」直接填入 6 位数字即可")
            } else {
                builder
                    .setContentTitle("等待输入无线调试配对码")
                    .setContentText("在「无线调试」点「使用配对码配对设备」后，不要关闭弹窗，直接在此输入「端口 配对码」")
            }

            runCatching { nm.notify(NOTIF_ID, builder.build()) }
        }

        fun showPairingResult(context: Context, ok: Boolean, message: String) {
            ensureChannel(context)
            val nm = context.getSystemService(NotificationManager::class.java)
            val notif = NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.mipmap.unbezel)
                .setContentTitle(if (ok) "Unbezel 增强模式已就绪" else "无线调试配对未完成")
                .setContentText(message)
                .setStyle(NotificationCompat.BigTextStyle().bigText(message))
                .setAutoCancel(true)
                .setOngoing(false)
                .setPriority(NotificationCompat.PRIORITY_HIGH)
                .build()
            runCatching { nm.notify(NOTIF_ID, notif) }
        }

        fun cancelNotification(context: Context) {
            val nm = context.getSystemService(NotificationManager::class.java)
            runCatching { nm.cancel(NOTIF_ID) }
        }
    }

    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != ACTION_SUBMIT_CODE) return
        val results = RemoteInput.getResultsFromIntent(intent)
        val rawInput = results?.getCharSequence(KEY_PAIRING_CODE)?.toString()?.trim().orEmpty()
        val extraPort = intent.getIntExtra(EXTRA_PAIRING_PORT, 0).takeIf { it in 1..65535 }
        val livePort = EnhancedShellManager.status.value.pairingPort?.takeIf { it in 1..65535 }
        val fallbackPort = livePort ?: extraPort

        val parsed = parsePairingReplyInput(rawInput, fallbackPort)
        if (parsed == null) {
            val hint = if (fallbackPort == null) {
                "尚未自动发现端口，请输入「端口 配对码」（例如 37891 123456）并保持系统配对弹窗打开"
            } else {
                "格式不正确：请输入 6 位配对码（或「端口 配对码」）"
            }
            UnbezelState.appendLog("warn", "通知栏配对输入无法解析: $hint")
            showPairingResult(context, false, hint)
            return
        }

        val (effectivePort, code) = parsed
        val pendingResult = goAsync()
        EnhancedShellManager.pairAndStartAsync(
            context = context.applicationContext,
            port = effectivePort,
            pairingCode = code,
        ) { ok, msg ->
            showPairingResult(context, ok, msg)
            pendingResult.finish()
        }
    }
}
