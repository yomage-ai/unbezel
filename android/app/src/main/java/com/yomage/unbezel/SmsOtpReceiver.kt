package com.yomage.unbezel

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.provider.Telephony

/**
 * Receives incoming SMS broadcasts when the user opts into automatic OTP sync,
 * reassembles multi-part PDUs, and delegates extraction & LAN delivery to [OtpSyncManager].
 */
class SmsOtpReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        if (intent?.action != Telephony.Sms.Intents.SMS_RECEIVED_ACTION) return
        if (!OtpSyncManager.isEnabled(context)) return

        val messages = Telephony.Sms.Intents.getMessagesFromIntent(intent)
        if (messages.isNullOrEmpty()) return

        val grouped = LinkedHashMap<String, StringBuilder>()
        for (sms in messages) {
            val body = sms.messageBody ?: continue
            val sender = sms.originatingAddress.orEmpty()
            grouped.getOrPut(sender) { StringBuilder() }.append(body)
        }
        for (body in grouped.values) {
            val fullText = body.toString().trim()
            if (fullText.isNotEmpty()) {
                OtpSyncManager.handleIncomingMessage(context, fullText, "sms")
            }
        }
    }
}
