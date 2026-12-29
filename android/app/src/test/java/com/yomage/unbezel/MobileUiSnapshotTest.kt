package com.yomage.unbezel

import android.graphics.Bitmap
import android.view.KeyEvent
import com.yomage.unbezel.ui.MainTab
import com.yomage.unbezel.ui.RemoteInputHelpers
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import java.io.File

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class MobileUiSnapshotTest {

    private fun loadRustContractFixture(): String {
        val candidates = listOf(
            File("../crates/unbezel-mobile/tests/fixtures/mobile_ui_snapshot_contract.json"),
            File("../../crates/unbezel-mobile/tests/fixtures/mobile_ui_snapshot_contract.json"),
            File("crates/unbezel-mobile/tests/fixtures/mobile_ui_snapshot_contract.json"),
        )
        val file = candidates.firstOrNull { it.isFile }
            ?: error("Could not locate Rust contract fixture from cwd=${File(".").absolutePath}")
        return file.readText()
    }

    @Test
    fun decodesRustGeneratedContractFixtureAndEnforcesOrderingAndPruning() {
        UnbezelState.resetRuntimeSnapshot(preserveReceivedFiles = false)
        val raw = loadRustContractFixture()
        val snap = MobileJson.decodeFromString(MobileUiSnapshot.serializer(), raw)

        assertEquals(7L, snap.engineId)
        assertTrue(snap.snapshotVersion >= 2L)
        assertEquals("1111-2222-3333", snap.fingerprint)
        assertTrue(snap.personal.joined)
        assertTrue(snap.personal.canShare)
        assertTrue(snap.personal.removeMemberWarning.contains("本地文件"))
        assertTrue(snap.personal.leaveSpaceWarning.contains("本地文件"))
        assertEquals(99L, snap.personal.pending?.token)
        assertEquals("0.2.14", snap.personal.updates?.targets?.first()?.version)
        assertEquals("Mac Studio", snap.personal.members.first().displayName)
        assertEquals("iPad Pro", snap.nearbyPeers.first().displayName)
        assertEquals("hello world", snap.clipboard.lastRemoteText)
        assertEquals("route-mac", snap.files.fileTarget)
        assertEquals(42L, snap.files.parkedItems.first().payloadId)
        assertEquals("photo.png", snap.files.receivedFiles.first().name)
        assertEquals(1440f, snap.remote.logicalWidth, 1e-4f)
        assertTrue(snap.remote.interactive)
        assertTrue(snap.remote.frameSeq > 0L)
        assertEquals("可控制", snap.remote.controlStatusLabel)
        assertEquals("FP-MAC", snap.remote.viewTargetFingerprint)
        assertEquals("sharp", snap.remote.stream.mode)
        assertEquals("direct", snap.remote.stream.pointerMode)
        assertFalse(snap.remote.stream.audioSupported)
        assertTrue(snap.remote.stream.audioMuted)
        assertFalse(snap.relay.enabled)
        assertEquals("未启用", snap.relay.statusLabel)
        assertTrue(snap.relay.onDemandOnly)
        assertEquals(1, snap.workspaceSwitcher.size)
        assertEquals("Mac Studio", snap.workspaceSwitcher.first().displayName)
        assertTrue(snap.workspaceSwitcher.first().active)
        assertEquals("回到画面", snap.personal.members.first().viewActionLabel)
        assertTrue(snap.personal.members.first().reachable)
        assertEquals("design.png", snap.table.cards.first().name)
        assertTrue(snap.table.loaded)
        assertEquals("image", snap.table.cards.first().kind)
        assertTrue(snap.table.cards.first().autoFetch)
        assertEquals(listOf("card-1"), snap.table.allPreviewKeys)
        assertNotNull(snap.table.invitation)
        assertEquals("Alice", snap.table.invitation?.name)

        // Apply authoritative snapshot
        assertTrue(UnbezelState.updateSnapshot(snap))
        assertTrue(UnbezelState.isConnected)
        assertEquals(snap.snapshotVersion, UnbezelState.snapshot.value.snapshotVersion)

        // Out-of-order older snapshot version for same engine MUST be rejected.
        val staleVersion = snap.copy(
            snapshotVersion = snap.snapshotVersion - 1,
            notificationText = "STALE",
        )
        assertFalse(UnbezelState.updateSnapshot(staleVersion))
        assertEquals(snap.notificationText, UnbezelState.snapshot.value.notificationText)

        // Snapshot from an older engine instance MUST be rejected even with higher version.
        val staleEngine = snap.copy(
            engineId = snap.engineId - 1,
            snapshotVersion = snap.snapshotVersion + 100,
            notificationText = "OLD_ENGINE",
        )
        assertFalse(UnbezelState.updateSnapshot(staleEngine))
        assertEquals(snap.notificationText, UnbezelState.snapshot.value.notificationText)

        // Coffee Table preview caching & pruning on card recall.
        val bmp = Bitmap.createBitmap(4, 4, Bitmap.Config.ARGB_8888)
        UnbezelState.putTablePreview("card-1", bmp)
        UnbezelState.putTablePreview("removed-card", bmp)
        assertTrue(UnbezelState.tablePreviews.value.containsKey("card-1"))
        assertFalse(UnbezelState.tablePreviews.value.containsKey("removed-card"))

        val afterRecall = snap.copy(
            snapshotVersion = snap.snapshotVersion + 1,
            table = snap.table.copy(cards = emptyList(), allPreviewKeys = emptyList()),
        )
        assertTrue(UnbezelState.updateSnapshot(afterRecall))
        assertTrue(UnbezelState.tablePreviews.value.isEmpty())

        // Resetting runtime snapshot preserves received files by default (Android engine restart).
        UnbezelState.resetRuntimeSnapshot(preserveReceivedFiles = true)
        assertFalse(UnbezelState.isConnected)
        assertNull(UnbezelState.snapshot.value.remote.viewTarget)
        assertEquals(1, UnbezelState.snapshot.value.files.receivedFiles.size)
        assertEquals("photo.png", UnbezelState.snapshot.value.files.receivedFiles.first().name)
    }

    @Test
    fun navigationTabsAndRemoteInputHelpersMatchUnifiedWorkspaceSpec() {
        // Standardized tab order & labels verbatim from DESIGN.md
        assertEquals(
            listOf("工作空间", "共享茶几", "传输记录"),
            MainTab.entries.map { it.label },
        )

        // Trackpad relative movement stays clamped inside normalized [0, 1] viewport
        val (nx, ny) = RemoteInputHelpers.applyTrackpadDelta(
            cursorX = 0.5f,
            cursorY = 0.5f,
            dxPx = 100f,
            dyPx = -50f,
            viewportWidthPx = 1000f,
            viewportHeightPx = 500f,
        )
        assertTrue(nx > 0.5f && nx <= 1.0f)
        assertTrue(ny < 0.5f && ny >= 0.0f)
        val (clampedX, clampedY) = RemoteInputHelpers.applyTrackpadDelta(
            cursorX = 0.99f,
            cursorY = 0.01f,
            dxPx = 5000f,
            dyPx = -5000f,
            viewportWidthPx = 100f,
            viewportHeightPx = 100f,
        )
        assertEquals(1.0f, clampedX, 1e-5f)
        assertEquals(0.0f, clampedY, 1e-5f)

        // Esc x 2 detector triggers only within the 400ms window
        val detector = RemoteInputHelpers.DoubleEscapeDetector(windowMs = 400L)
        assertFalse(detector.onEscapePressed(1000L))
        assertFalse(detector.onEscapePressed(1500L))
        assertTrue(detector.onEscapePressed(1750L))
        assertFalse(detector.onEscapePressed(1800L))

        // Hardware key mapping covers modifiers, navigation, punctuation, and function keys
        assertEquals("KeyA", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_A))
        assertEquals("Escape", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_ESCAPE))
        assertEquals("Space", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_SPACE))
        assertEquals("ControlLeft", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_CTRL_LEFT))
        assertEquals("MetaLeft", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_META_LEFT))
        assertEquals("F12", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_F12))
        assertEquals("Minus", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_MINUS))
        assertEquals("Equal", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_EQUALS))
        assertEquals("BracketLeft", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_LEFT_BRACKET))
        assertEquals("BracketRight", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_RIGHT_BRACKET))
        assertEquals("Backslash", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_BACKSLASH))
        assertEquals("Semicolon", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_SEMICOLON))
        assertEquals("Quote", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_APOSTROPHE))
        assertEquals("Grave", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_GRAVE))
        assertEquals("Comma", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_COMMA))
        assertEquals("Period", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_PERIOD))
        assertEquals("Slash", RemoteInputHelpers.mapAndroidKeyCodeToCanonical(KeyEvent.KEYCODE_SLASH))

        // Frame-gated control locks input until a confirmed frame for the current route/session arrives
        val bmp = Bitmap.createBitmap(4, 4, Bitmap.Config.ARGB_8888)
        assertFalse(
            RemoteInputHelpers.canControlRemote(
                activeRoute = "route-mac",
                viewOnly = false,
                interactive = true,
                streamConnecting = false,
                streamWaking = false,
                streamSessionId = 7L,
                frame = null,
                remoteFrameSeq = 1L,
            ),
        )
        val wrongSessionFrame = RemoteScreenshotFrame(
            bitmap = bmp,
            route = "route-mac",
            frameSeq = 1L,
            isUspLive = true,
            sessionId = 6L,
        )
        assertFalse(
            RemoteInputHelpers.canControlRemote(
                activeRoute = "route-mac",
                viewOnly = false,
                interactive = true,
                streamConnecting = false,
                streamWaking = false,
                streamSessionId = 7L,
                frame = wrongSessionFrame,
                remoteFrameSeq = 1L,
            ),
        )
        val validLiveFrame = wrongSessionFrame.copy(sessionId = 7L)
        assertTrue(
            RemoteInputHelpers.canControlRemote(
                activeRoute = "route-mac",
                viewOnly = false,
                interactive = true,
                streamConnecting = false,
                streamWaking = false,
                streamSessionId = 7L,
                frame = validLiveFrame,
                remoteFrameSeq = 1L,
            ),
        )
        assertFalse(
            RemoteInputHelpers.canControlRemote(
                activeRoute = "route-mac",
                viewOnly = true,
                interactive = true,
                streamConnecting = false,
                streamWaking = false,
                streamSessionId = 7L,
                frame = validLiveFrame,
                remoteFrameSeq = 1L,
            ),
        )
    }
}
