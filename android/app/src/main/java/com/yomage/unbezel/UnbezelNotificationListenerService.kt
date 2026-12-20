package com.yomage.unbezel

import android.app.Notification
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import androidx.core.app.NotificationCompat

/**
 * Optional fallback OTP detector using Notification Listener access for OEM ROMs
 * (MIUI/HyperOS, ColorOS, OriginOS, HarmonyOS) that restrict standard SMS broadcasts
 * for notification-class verification messages.
 */
class UnbezelNotificationListenerService : NotificationListenerService() {
    override fun onListenerConnected() {
        super.onListenerConnected()
        UnbezelState.notificationListenerConnected = true
        UnbezelState.appendLog("ok", "短信通知监听服务已连接")
        UnbezelState.notifyChanged()
    }

    override fun onListenerDisconnected() {
        UnbezelState.notificationListenerConnected = false
        UnbezelState.appendLog("warn", "短信通知监听服务已断开")
        UnbezelState.notifyChanged()
        super.onListenerDisconnected()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        val status = sbn ?: return
        if (status.isOngoing) return
        if (!OtpSyncManager.isEnabled(this)) return
        if (!OtpSyncManager.isSmsNotificationPackage(this, status.packageName)) return

        val notification = status.notification ?: return
        val text = extractNotificationText(notification)
        if (text.isEmpty() || OtpSyncManager.isLikelyRedactedNotification(text)) {
            UnbezelState.appendLog(
                "warn",
                "收到短信通知（${status.packageName}），但系统隐藏了敏感通知内容，请在系统权限管理中为 Unbezel 开启「通知类短信」"
            )
            UnbezelState.notifyChanged()
            return
        }
        OtpSyncManager.handleIncomingMessage(this, text, "notification")
    }

    private fun extractNotificationText(notification: Notification): String {
        val extras = notification.extras ?: return ""
        val parts = ArrayList<String>(4)

        val title = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString()?.trim().orEmpty()
        if (title.isNotEmpty()) parts.add(title)

        val bigText = extras.getCharSequence(Notification.EXTRA_BIG_TEXT)?.toString()?.trim().orEmpty()
        val bodyText = extras.getCharSequence(Notification.EXTRA_TEXT)?.toString()?.trim().orEmpty()
        if (bigText.isNotEmpty()) {
            parts.add(bigText)
        } else if (bodyText.isNotEmpty()) {
            parts.add(bodyText)
        }

        val messagingStyle = NotificationCompat.MessagingStyle
            .extractMessagingStyleFromNotification(notification)
        val latestMessage = messagingStyle?.messages?.lastOrNull()?.text?.toString()?.trim().orEmpty()
        if (latestMessage.isNotEmpty() && parts.none { it.contains(latestMessage) }) {
            parts.add(latestMessage)
        }

        return parts.joinToString("\n").trim()
    }
}
