package com.yomage.unbezel

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import androidx.core.app.NotificationCompat

/** Tells the user about new table content while the app is in the background. */
object TableNotifications {
    private const val CHANNEL_ID = "unbezel_table"
    private const val NOTIFICATION_ID = 2001

    /** [message] says who added how much. The content itself never reaches the lock screen. */
    fun show(context: Context, circle: String, title: String, message: String) {
        val manager = context.getSystemService(NotificationManager::class.java) ?: return
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "茶几新内容", NotificationManager.IMPORTANCE_DEFAULT),
        )
        val open = PendingIntent.getActivity(
            context,
            circle.hashCode(),
            Intent(context, MainActivity::class.java)
                .putExtra(MainActivity.EXTRA_OPEN_TAB, MainActivity.TAB_TABLE)
                .putExtra(MainActivity.EXTRA_TABLE_CIRCLE, circle)
                .addFlags(Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val notification = NotificationCompat.Builder(context, CHANNEL_ID)
            .setContentTitle(title)
            .setContentText(message)
            .setSmallIcon(R.mipmap.unbezel)
            .setContentIntent(open)
            .setAutoCancel(true)
            .build()
        runCatching { manager.notify(circle, NOTIFICATION_ID, notification) }
    }

    fun cancel(context: Context, circle: String) {
        context.getSystemService(NotificationManager::class.java)?.cancel(circle, NOTIFICATION_ID)
    }
}
