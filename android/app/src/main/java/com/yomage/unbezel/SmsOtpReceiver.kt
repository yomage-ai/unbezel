package com.yomage.unbezel

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.provider.Telephony
import java.util.concurrent.atomic.AtomicInteger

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
        val texts = grouped.values.map { it.toString().trim() }.filter { it.isNotEmpty() }
        if (texts.isEmpty()) return

        val pendingResult = goAsync()
        val remaining = AtomicInteger(texts.size)
        for (fullText in texts) {
            OtpSyncManager.handleIncomingMessage(context, fullText, "sms") {
                if (remaining.decrementAndGet() == 0) {
                    runCatching { pendingResult.finish() }
                }
            }
        }
    }
}
