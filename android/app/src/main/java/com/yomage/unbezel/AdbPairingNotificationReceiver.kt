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
 * 6-digit pairing code entry, mirroring Shizuku's one-step notification UX without any external app.
 */
class AdbPairingNotificationReceiver : BroadcastReceiver() {
    companion object {
        const val ACTION_SUBMIT_CODE = "com.yomage.unbezel.ADB_PAIR_SUBMIT_CODE"
        const val KEY_PAIRING_CODE = "pairing_code"
        const val EXTRA_PAIRING_PORT = "pairing_port"
        private const val CHANNEL_ID = "unbezel_adb_pairing"
        private const val NOTIF_ID = 1042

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
            val builder = NotificationCompat.Builder(context, CHANNEL_ID)
                .setSmallIcon(R.mipmap.unbezel)
                .setOngoing(true)
                .setOnlyAlertOnce(true)
                .setPriority(NotificationCompat.PRIORITY_HIGH)

            if (pairingPort != null && pairingPort in 1..65535) {
                val remoteInput = RemoteInput.Builder(KEY_PAIRING_CODE)
                    .setLabel("输入 6 位配对码")
                    .build()
                val replyIntent = Intent(context, AdbPairingNotificationReceiver::class.java).apply {
                    action = ACTION_SUBMIT_CODE
                    putExtra(EXTRA_PAIRING_PORT, pairingPort)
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

                builder
                    .setContentTitle("已发现本机配对服务（端口 $pairingPort）")
                    .setContentText("点击下方「输入配对码」，直接填入屏幕上的 6 位数字即可自动激活")
                    .addAction(action)
            } else {
                builder
                    .setContentTitle("正在搜索本机无线调试配对服务…")
                    .setContentText("请在「无线调试」中点「使用配对码配对设备」，发现端口后可在此直接输入")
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
        val code = results?.getCharSequence(KEY_PAIRING_CODE)?.toString()?.trim().orEmpty()
        val port = intent.getIntExtra(EXTRA_PAIRING_PORT, 0)
        if (code.isEmpty()) {
            showPairingResult(context, false, "配对码为空，请重试")
            return
        }
        val effectivePort = if (port in 1..65535) port else (EnhancedShellManager.status.value.pairingPort ?: 0)
        if (effectivePort !in 1..65535) {
            showPairingResult(context, false, "未检测到配对端口，请保持「配对码弹窗」打开或回到 Unbezel 手动输入")
            return
        }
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
