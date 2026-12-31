package com.yomage.unbezel

import android.app.Notification
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import androidx.core.app.NotificationCompat

/**
 * System Notification Listener serving two opt-in capabilities:
 * 1. Fallback SMS OTP detection on OEM ROMs that suppress standard SMS broadcasts.
 * 2. Privacy-first, metadata-only cross-device app notification alerts (NO message body capture).
 */
class UnbezelNotificationListenerService : NotificationListenerService() {
    override fun onListenerConnected() {
        super.onListenerConnected()
        UnbezelState.notificationListenerConnected = true
        UnbezelState.appendLog("ok", "系统通知监听服务已连接")
        UnbezelState.notifyChanged()
    }

    override fun onListenerDisconnected() {
        UnbezelState.notificationListenerConnected = false
        UnbezelState.appendLog("warn", "系统通知监听服务已断开")
        UnbezelState.notifyChanged()
        super.onListenerDisconnected()
    }

    override fun onNotificationPosted(sbn: StatusBarNotification?) {
        val status = sbn ?: return
        val notification = status.notification ?: return
        if (AppNotificationSyncManager.isOngoingOrForeground(status.isOngoing, notification.flags)) {
            return
        }

        val handledAsOtp = maybeHandleOtpNotification(status, notification)
        if (handledAsOtp) {
            AppNotificationSyncManager.markHandledAsOtp(status.key)
            return
        }

        if (!AppNotificationSyncManager.isEnabled(this)) return
        if (!AppNotificationSyncManager.isPackageAllowed(this, status.packageName)) return

        val active = runCatching { activeNotifications }.getOrNull()
        AppNotificationSyncManager.onNotificationPosted(
            context = this,
            sbn = status,
            activeNotifications = active,
            handledAsOtp = false,
        )
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification?) {
        val status = sbn ?: return
        AppNotificationSyncManager.onNotificationRemoved(
            context = this,
            sbn = status,
        )
    }

    /**
     * Existing OTP fallback path: only inspects notification text for recognized SMS packages
     * when the user explicitly opted into SMS OTP auto-sync. Never invoked for general apps.
     */
    private fun maybeHandleOtpNotification(
        status: StatusBarNotification,
        notification: Notification,
    ): Boolean {
        if (!OtpSyncManager.isEnabled(this)) return false
        if (!OtpSyncManager.isSmsNotificationPackage(this, status.packageName)) return false

        val text = extractOtpNotificationText(notification)
        if (text.isEmpty() || OtpSyncManager.isLikelyRedactedNotification(text)) {
            UnbezelState.appendLog(
                "warn",
                "收到短信通知（${status.packageName}），但系统隐藏了敏感通知内容，请在系统权限管理中为 Unbezel 开启「通知类短信」"
            )
            UnbezelState.notifyChanged()
            // Avoid emitting a duplicate generic SMS alert if SMS broadcast/DB just handled an OTP.
            return OtpSyncManager.wasOtpRecentlyHandled()
        }
        return OtpSyncManager.handleIncomingMessage(this, text, "notification")
    }

    private fun extractOtpNotificationText(notification: Notification): String {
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
