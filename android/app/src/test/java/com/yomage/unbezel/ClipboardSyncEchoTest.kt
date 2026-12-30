package com.yomage.unbezel

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowSystemClock
import java.time.Duration

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class ClipboardSyncEchoTest {
    @Before
    fun setUp() {
        UnbezelService.resetClipboardGuardForTest()
    }

    @After
    fun tearDown() {
        UnbezelService.resetClipboardGuardForTest()
    }

    private fun setClipWithDistinctTimestamp(cm: ClipboardManager, label: String, text: String) {
        ShadowSystemClock.advanceBy(Duration.ofMillis(100))
        cm.setPrimaryClip(ClipData.newPlainText(label, text))
    }

    @Test
    fun remoteClipboardWriteSuppressesEchoEvenWhenOemStripsExtrasAndDelaysCallbacks() {
        val ctx = RuntimeEnvironment.getApplication()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val guard = UnbezelService.LocalClipboardPublishGuard()

        // Desktop synced "from-desktop" to Android via writeOwnClipboard.
        UnbezelService.writeOwnClipboard(cm, "Unbezel", "from-desktop", sensitive = false, nowMs = 1_000L)
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_000L))

        // Simulate an OEM ROM / IME stripping ClipDescription.extras and re-setting the same text.
        cm.setPrimaryClip(ClipData.newPlainText("system", "from-desktop"))
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_200L))
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 5_000L))
        // Even past the 10s window, duplicate callbacks for that exact untouched OEM clip stay suppressed.
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 15_000L))

        // Past the 10s window, an explicit new user copy of the same text (new clip timestamp) publishes.
        setClipWithDistinctTimestamp(cm, "user", "from-desktop")
        assertEquals(
            "from-desktop",
            guard.resolvePublishable(ctx, cm, connected = true, nowMs = 15_500L)
        )

        // A genuinely different local copy publishes immediately even within the echo window.
        UnbezelService.writeOwnClipboard(cm, "Unbezel", "second-desktop", sensitive = false, nowMs = 20_000L)
        cm.setPrimaryClip(ClipData.newPlainText("user", "copied-on-android"))
        assertEquals(
            "copied-on-android",
            guard.resolvePublishable(ctx, cm, connected = true, nowMs = 20_500L)
        )

        // Duplicate OEM callback for the exact same local clip (same timestamp) is ignored even >800ms later.
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 25_000L))
    }

    @Test
    fun disconnectExternalCopyAndClipboardClearInvalidateOwnWriteSuppression() {
        val ctx = RuntimeEnvironment.getApplication()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val guard = UnbezelService.LocalClipboardPublishGuard()

        // 1. Receive A -> disconnect -> copy B -> reconnect -> explicitly copy A again within 10s.
        UnbezelService.writeOwnClipboard(cm, "Unbezel", "alpha", sensitive = false, nowMs = 1_000L)
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_050L))

        setClipWithDistinctTimestamp(cm, "user", "beta")
        assertNull(guard.resolvePublishable(ctx, cm, connected = false, nowMs = 2_000L))

        setClipWithDistinctTimestamp(cm, "user", "alpha")
        assertEquals(
            "alpha",
            guard.resolvePublishable(ctx, cm, connected = true, nowMs = 3_000L)
        )

        // 2. Receive C -> clear clipboard -> explicitly copy C again within 10s.
        UnbezelService.writeOwnClipboard(cm, "Unbezel", "gamma", sensitive = false, nowMs = 4_000L)
        cm.clearPrimaryClip()
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 4_200L))

        setClipWithDistinctTimestamp(cm, "user", "gamma")
        assertEquals(
            "gamma",
            guard.resolvePublishable(ctx, cm, connected = true, nowMs = 4_500L)
        )

        // 3. Engine lifecycle reset clears static own-write suppression state.
        UnbezelService.writeOwnClipboard(cm, "Unbezel", "delta", sensitive = false, nowMs = 5_000L)
        UnbezelService.clearOwnClipboardState()
        guard.reset()
        setClipWithDistinctTimestamp(cm, "user", "delta")
        assertEquals(
            "delta",
            guard.resolvePublishable(ctx, cm, connected = true, nowMs = 5_200L)
        )
    }

    @Test
    fun enhancedShellConsecutiveUnicodeWritesAndSensitiveOtpNeverEchoWhenExtrasAreAbsent() {
        val ctx = RuntimeEnvironment.getApplication()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val guard = UnbezelService.LocalClipboardPublishGuard()

        // 1. Two consecutive Enhanced Mode Unicode inputs queue A then B before UID 2000 shell writes A then B.
        UnbezelService.recordOwnClipboardWrite("你好", nowMs = 1_000L)
        UnbezelService.recordOwnClipboardWrite("世界", nowMs = 1_020L)

        // Untagged shell callback for A arrives first (even though B was recorded second) -> suppressed.
        cm.setPrimaryClip(ClipData.newPlainText("Unbezel", "你好"))
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_100L))

        // Untagged shell callback for B arrives next -> also suppressed.
        cm.setPrimaryClip(ClipData.newPlainText("Unbezel", "世界"))
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_150L))

        // 2. Sensitive OTP write followed by OEM stripping extras must never leak as plain clipboard sync.
        UnbezelService.writeOwnClipboard(cm, "Unbezel 验证码", "482910", sensitive = true, nowMs = 4_000L)
        cm.setPrimaryClip(ClipData.newPlainText("oem", "482910"))
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 4_200L))
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 8_000L))
    }

    @Test
    fun reentrantListenerCallbackDuringWriteOwnClipboardIsSuppressed() {
        val ctx = RuntimeEnvironment.getApplication()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val guard = UnbezelService.LocalClipboardPublishGuard()
        val published = mutableListOf<String>()

        val listener = ClipboardManager.OnPrimaryClipChangedListener {
            guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_000L)?.let {
                published.add(it)
            }
        }
        cm.addPrimaryClipChangedListener(listener)
        try {
            UnbezelService.writeOwnClipboard(cm, "Unbezel", "desktop-text", sensitive = false, nowMs = 1_000L)
            assertEquals(emptyList<String>(), published)

            cm.setPrimaryClip(ClipData.newPlainText("user", "phone-text"))
            assertEquals(listOf("phone-text"), published)
        } finally {
            cm.removePrimaryClipChangedListener(listener)
        }
    }

    @Test
    fun localCopyAfterInterveningRemoteWriteIsNotSuppressedByStaleLocalDedup() {
        val ctx = RuntimeEnvironment.getApplication()
        val cm = ctx.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        val guard = UnbezelService.LocalClipboardPublishGuard()

        cm.setPrimaryClip(ClipData.newPlainText("user", "alpha"))
        assertEquals("alpha", guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_000L))

        // Desktop overwrites Android clipboard with "beta".
        UnbezelService.writeOwnClipboard(cm, "Unbezel", "beta", sensitive = false, nowMs = 1_100L)
        assertNull(guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_100L))

        // User explicitly re-copies "alpha" on Android within 800ms of the original publish.
        cm.setPrimaryClip(ClipData.newPlainText("user", "alpha"))
        assertEquals("alpha", guard.resolvePublishable(ctx, cm, connected = true, nowMs = 1_300L))
    }
}
