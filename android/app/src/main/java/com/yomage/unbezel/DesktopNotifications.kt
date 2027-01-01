package com.yomage.unbezel

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import androidx.core.app.NotificationCompat

/**
 * Privacy-first away desktop metadata alert notifications.
 * Only carries source desktop name and app metadata — never message content — and deep-links
 * directly into [MainActivity] -> `RemoteScreen` for the originating personal desktop.
 */
object DesktopNotifications {
    private const val CHANNEL_ID = "unbezel_away_desktop"
    private const val NOTIFICATION_ID = 2002

    fun showAwayAlert(
        context: Context,
        targetKey: String,
        sourceName: String,
        appMetadata: String,
    ) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        manager.createNotificationChannel(
            NotificationChannel(
                CHANNEL_ID,
                "离席电脑重要提醒",
                NotificationManager.IMPORTANCE_DEFAULT,
            ),
        )
        val openIntent = Intent(context, MainActivity::class.java)
            .setAction(MainActivity.ACTION_OPEN_REMOTE)
            .putExtra(MainActivity.EXTRA_OPEN_TAB, MainActivity.TAB_DEVICES)
            .putExtra(MainActivity.EXTRA_OPEN_REMOTE_TARGET, targetKey)
            .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP)

        val pending = PendingIntent.getActivity(
            context,
            ("remote:$targetKey").hashCode(),
            openIntent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val title = sourceName.ifBlank { "个人桌面" }
        val body = if (appMetadata.isNotBlank()) {
            "$appMetadata · 轻点立即进入远程画面"
        } else {
            "收到新提醒 · 轻点立即进入远程画面"
        }
        val notification = NotificationCompat.Builder(context, CHANNEL_ID)
            .setContentTitle(title)
            .setContentText(body)
            .setSmallIcon(R.mipmap.unbezel)
            .setContentIntent(pending)
            .setAutoCancel(true)
            .setCategory(NotificationCompat.CATEGORY_STATUS)
            .build()
        runCatching { manager.notify("away:$targetKey", NOTIFICATION_ID, notification) }
    }

    fun cancelForTarget(context: Context, targetKey: String) {
        context.getSystemService(NotificationManager::class.java)?.cancel("away:$targetKey", NOTIFICATION_ID)
    }
}
