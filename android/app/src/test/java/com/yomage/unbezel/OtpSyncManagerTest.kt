package com.yomage.unbezel

import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Context
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class OtpSyncManagerTest {
    @Before
    fun setUp() {
        OtpSyncManager.resetDedupForTest()
    }

    @Test
    fun dedupSuppressesDuplicateWithinWindowAndAllowsNewOrExpiredCode() {
        assertTrue(OtpSyncManager.shouldProcessCode("839201", nowMs = 1_000L))
        assertFalse(OtpSyncManager.shouldProcessCode("839201", nowMs = 5_000L))
        assertFalse(OtpSyncManager.shouldProcessCode("839201", nowMs = 10_999L))
        assertTrue(OtpSyncManager.shouldProcessCode("839201", nowMs = 11_000L))
        assertTrue(OtpSyncManager.shouldProcessCode("482910", nowMs = 11_500L))
        assertFalse(OtpSyncManager.shouldProcessCode("", nowMs = 12_000L))
    }

    @Test
    fun dedupHandlesInterleavedCodesWithoutOverwritingRecentEntry() {
        // SMS A -> SMS B -> delayed notification for SMS A within 10s must NOT republish A.
        assertTrue(OtpSyncManager.shouldProcessCode("111222", nowMs = 1_000L))
        assertTrue(OtpSyncManager.shouldProcessCode("333444", nowMs = 3_000L))
        assertFalse(OtpSyncManager.shouldProcessCode("111222", nowMs = 4_500L))
        assertFalse(OtpSyncManager.shouldProcessCode("333444", nowMs = 9_000L))
        // Once A's 10s window expires, A may be processed again while B is still deduplicated.
        assertTrue(OtpSyncManager.shouldProcessCode("111222", nowMs = 11_000L))
        assertFalse(OtpSyncManager.shouldProcessCode("333444", nowMs = 12_500L))
        assertTrue(OtpSyncManager.shouldProcessCode("333444", nowMs = 13_000L))
    }

    @Test
    fun smsPackageMatcherHonorsDefaultAndKnownOemPackages() {
        assertTrue(OtpSyncManager.isSmsPackageName("com.custom.sms", "com.custom.sms"))
        assertTrue(OtpSyncManager.isSmsPackageName("com.miui.mms", null))
        assertTrue(OtpSyncManager.isSmsPackageName("com.xiaomi.mms", null))
        assertTrue(OtpSyncManager.isSmsPackageName("com.google.android.apps.messaging", "com.android.mms"))
        assertFalse(OtpSyncManager.isSmsPackageName("com.tencent.mm", "com.android.mms"))
    }

    @Test
    fun detectsRedactedSensitiveNotificationsAndDebouncesDuplicateLocalClipBurst() {
        assertTrue(OtpSyncManager.isLikelyRedactedNotification("Sensitive notification content hidden"))
        assertTrue(OtpSyncManager.isLikelyRedactedNotification("敏感通知内容已隐藏"))
        assertFalse(OtpSyncManager.isLikelyRedactedNotification("【招商银行】验证码 839201"))

        assertTrue(
            UnbezelService.shouldSuppressDuplicateLocalPublish(
                text = "hello",
                nowMs = 1_200L,
                lastText = "hello",
                lastAtMs = 1_000L
            )
        )
        assertFalse(
            UnbezelService.shouldSuppressDuplicateLocalPublish(
                text = "hello",
                nowMs = 1_900L,
                lastText = "hello",
                lastAtMs = 1_000L
            )
        )
        assertFalse(
            UnbezelService.shouldSuppressDuplicateLocalPublish(
                text = "world",
                nowMs = 1_100L,
                lastText = "hello",
                lastAtMs = 1_000L
            )
        )
    }

    @Test
    fun consecutiveRemoteClipboardWritesWithDelayedAndDuplicateCallbacksDoNotEcho() {
        val ctx = RuntimeEnvironment.getApplication()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager

        // Consecutive remote writes A then B occur before either listener callback executes.
        val clipA = UnbezelService.buildOwnClip("Unbezel", "remote-A", sensitive = false)
        val clipB = UnbezelService.buildOwnClip("Unbezel 验证码", "839201", sensitive = true)
        assertTrue(clipB.description.extras?.getBoolean(ClipDescription.EXTRA_IS_SENSITIVE, false) == true)

        cm.setPrimaryClip(clipA)
        cm.setPrimaryClip(clipB)

        // Both delayed callbacks (and a duplicate callback) observe B; none may echo back as local copy.
        assertNull(UnbezelService.extractPublishableLocalClipboard(ctx, cm, connected = true))
        assertNull(UnbezelService.extractPublishableLocalClipboard(ctx, cm, connected = true))
        assertNull(UnbezelService.extractPublishableLocalClipboard(ctx, cm, connected = true))

        // An external user copy (even of the exact same text) lacks our process origin token and publishes.
        cm.setPrimaryClip(ClipData.newPlainText("user", "839201"))
        assertEquals("839201", UnbezelService.extractPublishableLocalClipboard(ctx, cm, connected = true))
        assertNull(UnbezelService.extractPublishableLocalClipboard(ctx, cm, connected = false))
    }
}
