package com.yomage.unbezel

import android.app.Notification
import android.content.ComponentName
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ActivityInfo
import android.content.pm.ApplicationInfo
import android.content.pm.PackageInfo
import android.os.Process
import android.service.notification.StatusBarNotification
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class AppNotificationSyncManagerTest {
    private class RecordingTransport(
        var acceptPublish: Boolean = true,
        var acceptDismiss: Boolean = true,
    ) : NotificationTransport {
        val published = mutableListOf<AppNotificationMetadata>()
        val dismissed = mutableListOf<AppNotificationDismiss>()

        override fun publishAppNotification(notification: AppNotificationMetadata): Boolean {
            if (!acceptPublish) return false
            published.add(notification)
            return true
        }

        override fun dismissAppNotification(dismiss: AppNotificationDismiss): Boolean {
            if (!acceptDismiss) return false
            dismissed.add(dismiss)
            return true
        }
    }

    private lateinit var transport: RecordingTransport

    @Before
    fun setUp() {
        AppNotificationSyncManager.resetForTest()
        OtpSyncManager.resetDedupForTest()
        val ctx = RuntimeEnvironment.getApplication()
        ctx.getSharedPreferences(MainActivity.PREFS_NAME, android.content.Context.MODE_PRIVATE)
            .edit()
            .clear()
            .commit()
        transport = RecordingTransport()
        AppNotificationSyncManager.transport = transport
    }

    @After
    fun tearDown() {
        AppNotificationSyncManager.resetForTest()
        OtpSyncManager.resetDedupForTest()
    }

    @Test
    fun optInIsOffByDefaultAndSuppressesAllNotifications() {
        val ctx = RuntimeEnvironment.getApplication()
        assertFalse(AppNotificationSyncManager.isEnabled(ctx))
        assertTrue(AppNotificationSyncManager.getAllowedPackages(ctx).isEmpty())

        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)
        val sbn = makeSbn(packageName = "com.tencent.mm", id = 1, number = 2)

        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, sbn, nowMs = 1_000L))
        assertTrue(transport.published.isEmpty())
    }

    @Test
    fun allowlistPersistsAndFiltersNonAllowedApps() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.ss.android.lark", true)

        assertEquals(
            setOf("com.tencent.mm", "com.ss.android.lark"),
            AppNotificationSyncManager.getAllowedPackages(ctx),
        )

        val blocked = makeSbn(packageName = "com.example.ads", id = 1)
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, blocked, nowMs = 1_000L))
        assertTrue(transport.published.isEmpty())

        val allowed = makeSbn(packageName = "com.tencent.mm", id = 2)
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, allowed, nowMs = 1_000L))
        assertEquals(1, transport.published.size)
        assertEquals("com.tencent.mm", transport.published[0].appId)

        // Removing from allowlist immediately stops further forwarding.
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", false)
        val next = makeSbn(packageName = "com.tencent.mm", id = 3)
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, next, nowMs = 10_000L))
        assertEquals(1, transport.published.size)
    }

    @Test
    fun filtersOngoingForegroundGroupSummaryAndSelfPackage() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setAllowedPackages(
            ctx,
            setOf("com.tencent.mm", ctx.packageName),
        )

        val ongoing = makeSbn(
            packageName = "com.tencent.mm",
            id = 1,
            flags = Notification.FLAG_ONGOING_EVENT,
        )
        val foreground = makeSbn(
            packageName = "com.tencent.mm",
            id = 2,
            flags = Notification.FLAG_FOREGROUND_SERVICE,
        )
        val groupSummary = makeSbn(
            packageName = "com.tencent.mm",
            id = 3,
            flags = Notification.FLAG_GROUP_SUMMARY,
        )
        val selfSbn = makeSbn(
            packageName = ctx.packageName,
            id = 4,
        )

        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, ongoing, nowMs = 1_000L))
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, foreground, nowMs = 2_000L))
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, groupSummary, nowMs = 3_000L))
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, selfSbn, nowMs = 4_000L))
        assertTrue(transport.published.isEmpty())
    }

    @Test
    fun extractsMetadataOnlyAndNeverLeaksNotificationBodiesOrKeys() {
        val ctx = RuntimeEnvironment.getApplication()
        installShadowApp(packageName = "com.tencent.mm", label = "微信")
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)

        val secretTitle = "PRIVATE_SENDER_ALICE"
        val secretText = "PRIVATE_BODY_PASSWORD_998877"
        val secretBigText = "PRIVATE_BIG_TEXT_BANK_BALANCE"
        val secretSubText = "PRIVATE_SUBTEXT_SECRET"
        val secretTicker = "PRIVATE_TICKER_LINE"
        val secretMsg = "PRIVATE_MESSAGING_STYLE_CONTENT"
        val secretTag = "chat_with_alice_13800138000"

        val sender = Person.Builder().setName(secretTitle).build()
        val notification = NotificationCompat.Builder(ctx, "im")
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(secretTitle)
            .setContentText(secretText)
            .setSubText(secretSubText)
            .setTicker(secretTicker)
            .setNumber(3)
            .setStyle(
                NotificationCompat.MessagingStyle(sender)
                    .addMessage(secretMsg, 1_700_000_000_000L, sender)
            )
            .build().apply {
                extras.putCharSequence(Notification.EXTRA_BIG_TEXT, secretBigText)
            }

        val sbn = makeSbn(
            packageName = "com.tencent.mm",
            id = 42,
            tag = secretTag,
            notification = notification,
            postTime = 1_700_000_123_456L,
        )

        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, sbn, nowMs = 1_000L))
        assertEquals(1, transport.published.size)
        val emitted = transport.published.single()

        assertEquals("com.tencent.mm", emitted.appId)
        assertEquals("微信", emitted.appName)
        assertEquals(3, emitted.unreadCount)
        assertEquals(1_700_000_123_456L, emitted.timestampMs)
        assertTrue(emitted.notificationId.startsWith("and-"))
        assertTrue(emitted.notificationId.toByteArray(Charsets.UTF_8).size <= AppNotificationSyncManager.MAX_NOTIFICATION_ID_BYTES)
        assertEquals(emitted.notificationId, AppNotificationSyncManager.buildNotificationId(sbn.key))

        val serialized = emitted.toString()
        for (secret in listOf(
            secretTitle,
            secretText,
            secretBigText,
            secretSubText,
            secretTicker,
            secretMsg,
            secretTag,
            "13800138000",
        )) {
            assertFalse("Secret '$secret' must never appear in metadata", serialized.contains(secret))
        }
    }

    @Test
    fun sanitizeBoundedUtf8StripsControlCharsC1BidiBomAndNeverSplitsMultiByteChars() {
        val raw = " \t微信\n\r\u0007\u0080\u0085\u009F\u200E\u200F\u202A\u202E\u2066\u2069\uFEFF 办公版\u2028通知\u2029 "
        assertEquals("微信 办公版 通知", AppNotificationSyncManager.sanitizeBoundedUtf8(raw, 64))
        // Non-whitespace controls are dropped cleanly rather than turned into spaces.
        assertEquals("SlackApp", AppNotificationSyncManager.sanitizeBoundedUtf8("Slack\u0007\u0085\u202EApp", 64))
        assertEquals(
            "com.example.app",
            AppNotificationSyncManager.sanitizeIdentifierUtf8(" com.example.\u0007\u0085\u202E\uFEFF\napp ", 128),
        )

        val longChinese = "测试应用名称".repeat(20) // 120 Chinese chars = 360 UTF-8 bytes
        val bounded = AppNotificationSyncManager.sanitizeBoundedUtf8(
            longChinese,
            AppNotificationSyncManager.MAX_APP_NAME_BYTES,
        )
        assertTrue(bounded.toByteArray(Charsets.UTF_8).size <= AppNotificationSyncManager.MAX_APP_NAME_BYTES)
        assertTrue(bounded.isNotEmpty())
        assertEquals(21, bounded.length) // 21 * 3 = 63 bytes <= 64
    }

    @Test
    fun unreadCountUsesPositiveNotificationNumberOrActiveCount() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)

        // Zero number + no active list -> null unreadCount.
        val singleNoActive = makeSbn(packageName = "com.tencent.mm", id = 1, number = 0)
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, singleNoActive, activeNotifications = null, nowMs = 1_000L))
        assertNull(transport.published.last().unreadCount)

        // Zero number + 2 active child notifications (plus ignored summary, ongoing, and other package) -> 2.
        val active = arrayOf(
            makeSbn(packageName = "com.tencent.mm", id = 10, number = 0),
            makeSbn(packageName = "com.tencent.mm", id = 11, number = 0),
            makeSbn(packageName = "com.tencent.mm", id = 12, flags = Notification.FLAG_GROUP_SUMMARY),
            makeSbn(packageName = "com.tencent.mm", id = 13, flags = Notification.FLAG_ONGOING_EVENT),
            makeSbn(packageName = "com.other.app", id = 14, number = 9),
        )
        val childWithActive = makeSbn(packageName = "com.tencent.mm", id = 11, number = 0)
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, childWithActive, activeNotifications = active, nowMs = 5_000L))
        assertEquals(2, transport.published.last().unreadCount)

        // Explicit positive notification.number larger than active count -> uses notification.number.
        val stacked = makeSbn(packageName = "com.tencent.mm", id = 20, number = 7)
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, stacked, activeNotifications = active, nowMs = 10_000L))
        assertEquals(7, transport.published.last().unreadCount)
    }

    @Test
    fun perPackageDebounceCoalescesRapidBurstsWithoutBlockingOtherPackages() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setAllowedPackages(
            ctx,
            setOf("com.tencent.mm", "com.ss.android.lark"),
        )

        val wx1 = makeSbn(packageName = "com.tencent.mm", id = 1, number = 1)
        val wx2 = makeSbn(packageName = "com.tencent.mm", id = 2, number = 2)
        val lark1 = makeSbn(packageName = "com.ss.android.lark", id = 1, number = 1)
        val wx3 = makeSbn(packageName = "com.tencent.mm", id = 3, number = 3)
        val wx4 = makeSbn(packageName = "com.tencent.mm", id = 4, number = 4)

        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, wx1, nowMs = 1_000L))
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, wx2, nowMs = 1_800L))
        // Different package passes immediately during WeChat debounce window.
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, lark1, nowMs = 2_000L))
        // Still 1ms inside default 2500ms window for WeChat.
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, wx3, nowMs = 3_499L))
        // Window expired at 1000 + 2500 = 3500ms.
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, wx4, nowMs = 3_500L))

        assertEquals(3, transport.published.size)
        assertEquals("com.tencent.mm", transport.published[0].appId)
        assertEquals("com.ss.android.lark", transport.published[1].appId)
        assertEquals("com.tencent.mm", transport.published[2].appId)
        assertEquals(4, transport.published[2].unreadCount)
    }

    @Test
    fun concurrentPostsForSamePackageCannotBypassDebounceToctou() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)

        val enteredFirstPublish = CountDownLatch(1)
        val releaseFirstPublish = CountDownLatch(1)
        val publishedIds = Collections.synchronizedList(mutableListOf<String>())
        AppNotificationSyncManager.transport = object : NotificationTransport {
            override fun publishAppNotification(notification: AppNotificationMetadata): Boolean {
                publishedIds.add(notification.notificationId)
                enteredFirstPublish.countDown()
                releaseFirstPublish.await(5, TimeUnit.SECONDS)
                return true
            }

            override fun dismissAppNotification(dismiss: AppNotificationDismiss): Boolean = true
        }

        val sbn1 = makeSbn(packageName = "com.tencent.mm", id = 1, number = 1)
        val sbn2 = makeSbn(packageName = "com.tencent.mm", id = 2, number = 2)

        val firstResult = AtomicBoolean(false)
        val t1 = Thread {
            firstResult.set(AppNotificationSyncManager.onNotificationPosted(ctx, sbn1, nowMs = 1_000L))
        }
        t1.start()
        assertTrue(enteredFirstPublish.await(5, TimeUnit.SECONDS))

        // While t1 is inside transport.publishAppNotification, a concurrent post for the same
        // package MUST be debounced rather than racing past the window.
        val secondResult = AppNotificationSyncManager.onNotificationPosted(ctx, sbn2, nowMs = 1_100L)
        releaseFirstPublish.countDown()
        t1.join(5_000L)

        assertTrue(firstResult.get())
        assertFalse(secondResult)
        assertEquals(1, publishedIds.size)
    }

    @Test
    fun dismissEmitsOnceForTrackedNotificationsAndIgnoresUntrackedOnes() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)

        val untracked = makeSbn(packageName = "com.tencent.mm", id = 99)
        assertFalse(AppNotificationSyncManager.onNotificationRemoved(ctx, untracked))
        assertTrue(transport.dismissed.isEmpty())

        val forwarded = makeSbn(packageName = "com.tencent.mm", id = 1, number = 1)
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, forwarded, nowMs = 1_000L))
        val expectedId = transport.published.single().notificationId

        // A debounced update to the same notification key keeps it tracked for dismiss.
        val debouncedUpdate = makeSbn(packageName = "com.tencent.mm", id = 1, number = 2)
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, debouncedUpdate, nowMs = 1_500L))

        assertTrue(AppNotificationSyncManager.onNotificationRemoved(ctx, forwarded, wallTimeMs = 2_000L))
        assertEquals(1, transport.dismissed.size)
        assertEquals(expectedId, transport.dismissed[0].notificationId)
        assertEquals("com.tencent.mm", transport.dismissed[0].appId)
        assertEquals(2_000L, transport.dismissed[0].timestampMs)

        // Removing a second time does not duplicate dismiss.
        assertFalse(AppNotificationSyncManager.onNotificationRemoved(ctx, forwarded, wallTimeMs = 3_000L))
        assertEquals(1, transport.dismissed.size)
    }

    @Test
    fun disablingSyncOrNoOpTransportClearsOrSkipsDismissTracking() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)

        // No-op / rejected publish must not track for later dismiss.
        transport.acceptPublish = false
        val rejected = makeSbn(packageName = "com.tencent.mm", id = 1)
        assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, rejected, nowMs = 1_000L))
        assertEquals(0, AppNotificationSyncManager.trackedCountForTest())
        assertFalse(AppNotificationSyncManager.onNotificationRemoved(ctx, rejected))

        // Accepted publish then user disables feature -> tracked cleared, no dismiss sent.
        transport.acceptPublish = true
        val accepted = makeSbn(packageName = "com.tencent.mm", id = 2)
        assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, accepted, nowMs = 5_000L))
        assertEquals(1, AppNotificationSyncManager.trackedCountForTest())

        AppNotificationSyncManager.setEnabled(ctx, false)
        assertEquals(0, AppNotificationSyncManager.trackedCountForTest())
        assertFalse(AppNotificationSyncManager.onNotificationRemoved(ctx, accepted))
        assertTrue(transport.dismissed.isEmpty())
    }

    @Test
    fun otpHandledFlagSuppressesGenericNotificationAndSubsequentUpdates() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.google.android.apps.messaging", true)

        val otpSbn = makeSbn(packageName = "com.google.android.apps.messaging", id = 7)
        assertFalse(
            AppNotificationSyncManager.onNotificationPosted(
                context = ctx,
                sbn = otpSbn,
                handledAsOtp = true,
                nowMs = 1_000L,
            )
        )
        // Even an immediate re-post of the same OTP notification key stays suppressed.
        assertFalse(
            AppNotificationSyncManager.onNotificationPosted(
                context = ctx,
                sbn = otpSbn,
                handledAsOtp = false,
                nowMs = 2_000L,
            )
        )
        assertTrue(transport.published.isEmpty())
        assertFalse(AppNotificationSyncManager.onNotificationRemoved(ctx, otpSbn))
        assertTrue(transport.dismissed.isEmpty())
    }

    @Test
    fun listenerServiceDeduplicatesOtpSmsWhileForwardingNormalSmsAndImAlerts() {
        val ctx = RuntimeEnvironment.getApplication()
        installShadowApp(packageName = "com.google.android.apps.messaging", label = "信息")
        installShadowApp(packageName = "com.tencent.mm", label = "微信")

        OtpSyncManager.setEnabled(ctx, true)
        OtpSyncManager.otpExtractorOverride = { raw ->
            if (raw.contains("验证码")) ExtractedOtpInfo(code = "839201", sender = "招商银行") else null
        }

        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setAllowedPackages(
            ctx,
            setOf("com.google.android.apps.messaging", "com.tencent.mm"),
        )

        val service = Robolectric.setupService(UnbezelNotificationListenerService::class.java)

        // 1. SMS notification containing an OTP -> handled by OtpSyncManager, NOT forwarded as generic alert.
        val otpNotif = NotificationCompat.Builder(ctx, "sms")
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle("招商银行")
            .setContentText("【招商银行】您的验证码是 839201，5分钟内有效")
            .build()
        val otpSbn = makeSbn(
            packageName = "com.google.android.apps.messaging",
            id = 101,
            notification = otpNotif,
        )
        service.onNotificationPosted(otpSbn)
        assertTrue("OTP SMS must not emit generic app alert", transport.published.isEmpty())

        // 2. Duplicate OTP SMS within 10s dedup window -> STILL suppressed from generic alert.
        service.onNotificationPosted(otpSbn)
        assertTrue("Duplicate OTP SMS must not emit generic app alert", transport.published.isEmpty())

        // 3. Redacted SMS notification arriving right after OTP was handled -> suppressed.
        val redactedNotif = NotificationCompat.Builder(ctx, "sms")
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentText("敏感通知内容已隐藏")
            .build()
        val redactedSbn = makeSbn(
            packageName = "com.google.android.apps.messaging",
            id = 102,
            notification = redactedNotif,
        )
        service.onNotificationPosted(redactedSbn)
        assertTrue("Redacted SMS right after OTP must not duplicate", transport.published.isEmpty())

        // 4. Dismissing OTP notification emits no spurious dismiss.
        service.onNotificationRemoved(otpSbn)
        assertTrue(transport.dismissed.isEmpty())

        // 5. Normal non-OTP SMS -> forwarded as metadata-only alert (no text body!).
        val normalSmsNotif = NotificationCompat.Builder(ctx, "sms")
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle("妈妈")
            .setContentText("今晚七点回家吃饭")
            .setNumber(1)
            .build()
        val normalSmsSbn = makeSbn(
            packageName = "com.google.android.apps.messaging",
            id = 103,
            notification = normalSmsNotif,
        )
        service.onNotificationPosted(normalSmsSbn)
        assertEquals(1, transport.published.size)
        assertEquals("com.google.android.apps.messaging", transport.published[0].appId)
        assertEquals("信息", transport.published[0].appName)
        assertFalse(transport.published[0].toString().contains("今晚七点"))

        // 6. Regular IM app alert + removal -> forwarded & dismissed cleanly.
        val wxNotif = NotificationCompat.Builder(ctx, "im")
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle("老板")
            .setContentText("机密合同细节")
            .setNumber(2)
            .build()
        val wxSbn = makeSbn(
            packageName = "com.tencent.mm",
            id = 201,
            notification = wxNotif,
        )
        service.onNotificationPosted(wxSbn)
        assertEquals(2, transport.published.size)
        assertEquals("com.tencent.mm", transport.published[1].appId)
        assertEquals("微信", transport.published[1].appName)
        assertEquals(2, transport.published[1].unreadCount)
        assertFalse(transport.published[1].toString().contains("机密合同"))

        service.onNotificationRemoved(wxSbn)
        assertEquals(1, transport.dismissed.size)
        assertEquals(transport.published[1].notificationId, transport.dismissed[0].notificationId)
        assertEquals("com.tencent.mm", transport.dismissed[0].appId)
    }

    @Test
    fun queryInstalledUserAppsExcludesSelfDeduplicatesAndPrioritizesRecommended() {
        val ctx = RuntimeEnvironment.getApplication()
        registerLauncherApp(ctx.packageName, "Unbezel", "MainActivity")
        registerLauncherApp("com.example.zeta", "Zeta Notes", "MainActivity")
        registerLauncherApp("com.example.alpha", "Alpha Calc", "MainActivity")
        registerLauncherApp("com.ss.android.lark", "飞书", "MainActivity")
        registerLauncherApp("com.tencent.mm", "微信", "LauncherUI")
        // Second launcher alias for WeChat should be deduplicated.
        registerLauncherApp("com.tencent.mm", "微信", "LauncherAlias")

        val apps = AppNotificationSyncManager.queryInstalledUserApps(ctx)
        val packages = apps.map { it.packageName }

        assertFalse(ctx.packageName in packages)
        assertEquals(
            listOf("com.tencent.mm", "com.ss.android.lark", "com.example.alpha", "com.example.zeta"),
            packages,
        )
        assertTrue(apps[0].isRecommended)
        assertEquals("微信", apps[0].label)
        assertTrue(apps[1].isRecommended)
        assertEquals("飞书", apps[1].label)
        assertFalse(apps[2].isRecommended)
        assertEquals("Alpha Calc", apps[2].label)
        assertFalse(apps[3].isRecommended)
        assertEquals("Zeta Notes", apps[3].label)
        assertNotEquals(apps[0].packageName, apps[1].packageName)
    }

    @Test
    fun nativeTransportGatesOnConnectionAndParsesOkResponses() {
        val connected = AtomicBoolean(false)
        val publishCalls = mutableListOf<AppNotificationMetadata>()
        val dismissCalls = mutableListOf<AppNotificationDismiss>()
        val directExecutor = Executor { it.run() }

        val nativeTransport = NativeNotificationTransport(
            isConnected = { connected.get() },
            publishNative = { meta ->
                publishCalls.add(meta)
                """{"ok":true}"""
            },
            dismissNative = { dis ->
                dismissCalls.add(dis)
                """{"ok":true}"""
            },
            executor = directExecutor,
        )

        val meta = AppNotificationMetadata(
            notificationId = "and-0123456789abcdef0123456789abcdef",
            appId = "com.tencent.mm",
            appName = "微信",
            unreadCount = 2,
            timestampMs = 1_765_000_000_000L,
        )
        val dismiss = AppNotificationDismiss(
            notificationId = meta.notificationId,
            appId = meta.appId,
            timestampMs = 1_765_000_001_000L,
        )

        // Disconnected -> returns false and never invokes native JNI hooks.
        assertFalse(nativeTransport.publishAppNotification(meta))
        assertFalse(nativeTransport.dismissAppNotification(dismiss))
        assertTrue(publishCalls.isEmpty())
        assertTrue(dismissCalls.isEmpty())

        // Connected -> dispatches and returns true on {"ok":true}.
        connected.set(true)
        assertTrue(nativeTransport.publishAppNotification(meta))
        assertTrue(nativeTransport.dismissAppNotification(dismiss))
        assertEquals(listOf(meta), publishCalls)
        assertEquals(listOf(dismiss), dismissCalls)

        // JSON response parser edge cases.
        assertTrue(NativeNotificationTransport.parseOkJson("""{"ok":true}"""))
        assertFalse(NativeNotificationTransport.parseOkJson("""{"ok":false,"error":"offline"}"""))
        assertFalse(NativeNotificationTransport.parseOkJson("not-json"))
        assertFalse(NativeNotificationTransport.parseOkJson(null))
    }

    @Test
    fun nativeTransportDispatchesOffCallerThreadInFifoOrderAndHandlesFailureCleanup() {
        val ctx = RuntimeEnvironment.getApplication()
        AppNotificationSyncManager.setEnabled(ctx, true)
        AppNotificationSyncManager.setPackageAllowed(ctx, "com.tencent.mm", true)

        val workerPool = Executors.newSingleThreadExecutor { r ->
            Thread(r, "test-notify-worker").apply { isDaemon = true }
        }
        try {
            val callerThread = Thread.currentThread().name
            val observedThreads = Collections.synchronizedList(mutableListOf<String>())
            val eventsOrder = Collections.synchronizedList(mutableListOf<String>())
            val bothDone = CountDownLatch(2)

            val asyncTransport = NativeNotificationTransport(
                isConnected = { true },
                publishNative = { meta ->
                    observedThreads.add(Thread.currentThread().name)
                    eventsOrder.add("pub:${meta.notificationId}:${meta.unreadCount}")
                    bothDone.countDown()
                    """{"ok":true}"""
                },
                dismissNative = { dis ->
                    observedThreads.add(Thread.currentThread().name)
                    eventsOrder.add("dis:${dis.notificationId}")
                    bothDone.countDown()
                    """{"ok":true}"""
                },
                executor = workerPool,
            )
            AppNotificationSyncManager.transport = asyncTransport

            val sbn = makeSbn(packageName = "com.tencent.mm", id = 55, number = 3)
            assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, sbn, nowMs = 1_000L))
            assertTrue(AppNotificationSyncManager.onNotificationRemoved(ctx, sbn, wallTimeMs = 2_000L))
            assertTrue("Worker should finish publish and dismiss", bothDone.await(5, TimeUnit.SECONDS))

            assertEquals(2, observedThreads.size)
            assertTrue(observedThreads.all { it == "test-notify-worker" && it != callerThread })
            val expectedId = AppNotificationSyncManager.buildNotificationId(sbn.key)
            assertEquals(
                listOf("pub:$expectedId:3", "dis:$expectedId"),
                eventsOrder,
            )

            // Async native failure cleans up tracked notification via onPublishFailed deterministically.
            val startGate = CountDownLatch(1)
            val failedLatch = CountDownLatch(1)
            val failedIdRef = AtomicReference<String?>(null)
            val failingAsyncTransport = NativeNotificationTransport(
                isConnected = { true },
                publishNative = {
                    startGate.await(5, TimeUnit.SECONDS)
                    """{"ok":false,"error":"engine not initialized"}"""
                },
                dismissNative = { """{"ok":true}""" },
                executor = workerPool,
                onPublishFailed = { nid ->
                    AppNotificationSyncManager.forgetForwardedById(nid)
                    failedIdRef.set(nid)
                    failedLatch.countDown()
                },
            )
            AppNotificationSyncManager.transport = failingAsyncTransport

            val sbn2 = makeSbn(packageName = "com.tencent.mm", id = 56, number = 1)
            assertTrue(AppNotificationSyncManager.onNotificationPosted(ctx, sbn2, nowMs = 10_000L))
            assertEquals(1, AppNotificationSyncManager.trackedCountForTest())
            startGate.countDown()
            assertTrue(failedLatch.await(5, TimeUnit.SECONDS))
            assertEquals(AppNotificationSyncManager.buildNotificationId(sbn2.key), failedIdRef.get())
            assertEquals(0, AppNotificationSyncManager.trackedCountForTest())

            // Synchronous native failure returns false immediately and rolls back tracking.
            val failingSyncTransport = NativeNotificationTransport(
                isConnected = { true },
                publishNative = { """{"ok":false,"error":"validation failed"}""" },
                dismissNative = { """{"ok":true}""" },
                executor = Executor { it.run() },
            )
            AppNotificationSyncManager.transport = failingSyncTransport
            val sbnSyncFail = makeSbn(packageName = "com.tencent.mm", id = 58, number = 1)
            assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, sbnSyncFail, nowMs = 15_000L))
            assertEquals(0, AppNotificationSyncManager.trackedCountForTest())

            // Rejected executor returns false immediately and leaves tracked map empty.
            val rejectingTransport = NativeNotificationTransport(
                isConnected = { true },
                publishNative = { """{"ok":true}""" },
                dismissNative = { """{"ok":true}""" },
                executor = Executor { throw RejectedExecutionException("queue full") },
            )
            AppNotificationSyncManager.transport = rejectingTransport
            val sbn3 = makeSbn(packageName = "com.tencent.mm", id = 57, number = 1)
            assertFalse(AppNotificationSyncManager.onNotificationPosted(ctx, sbn3, nowMs = 20_000L))
            assertEquals(0, AppNotificationSyncManager.trackedCountForTest())
        } finally {
            workerPool.shutdownNow()
        }
    }

    private fun makeSbn(
        packageName: String,
        id: Int,
        tag: String? = null,
        flags: Int = 0,
        number: Int = 0,
        postTime: Long = 1_700_000_000_000L,
        notification: Notification? = null,
    ): StatusBarNotification {
        val built = notification ?: Notification().apply {
            this.flags = flags
            this.number = number
        }
        @Suppress("DEPRECATION")
        return StatusBarNotification(
            packageName,
            packageName,
            id,
            tag,
            10_000,
            1_000,
            0,
            built,
            Process.myUserHandle(),
            postTime,
        )
    }

    private fun installShadowApp(packageName: String, label: String) {
        val ctx = RuntimeEnvironment.getApplication()
        val shadowPm = shadowOf(ctx.packageManager)
        val appInfo = ApplicationInfo().apply {
            this.packageName = packageName
            this.nonLocalizedLabel = label
        }
        val pkgInfo = PackageInfo().apply {
            this.packageName = packageName
            this.applicationInfo = appInfo
        }
        shadowPm.installPackage(pkgInfo)
    }

    private fun registerLauncherApp(packageName: String, label: String, activityShortName: String) {
        val ctx = RuntimeEnvironment.getApplication()
        val shadowPm = shadowOf(ctx.packageManager)
        val component = ComponentName(packageName, "$packageName.$activityShortName")
        val appInfo = ApplicationInfo().apply {
            this.packageName = packageName
            this.nonLocalizedLabel = label
        }
        val activityInfo = ActivityInfo().apply {
            this.packageName = packageName
            this.name = component.className
            this.applicationInfo = appInfo
            this.nonLocalizedLabel = label
        }
        shadowPm.addOrUpdateActivity(activityInfo)
        val filter = IntentFilter(Intent.ACTION_MAIN).apply {
            addCategory(Intent.CATEGORY_LAUNCHER)
        }
        shadowPm.addIntentFilterForActivity(component, filter)
    }
}
