package com.yomage.unbezel

import android.graphics.Bitmap
import android.view.KeyEvent
import com.yomage.unbezel.ui.MainTab
import com.yomage.unbezel.ui.MobileGestureAction
import com.yomage.unbezel.ui.MobileGestureController
import com.yomage.unbezel.ui.MobileGestureInterrupt
import com.yomage.unbezel.ui.MobileGestureMode
import com.yomage.unbezel.ui.MobileGestureState
import com.yomage.unbezel.ui.MonitorSwitchDirection
import com.yomage.unbezel.ui.RemoteInputHelpers
import com.yomage.unbezel.ui.ViewportTransformState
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
        assertFalse(snap.awayDesktopNotificationsEnabled)
        assertTrue(snap.personal.joined)
        assertTrue(snap.personal.canShare)
        assertTrue(snap.personal.removeMemberWarning.contains("本地文件"))
        assertTrue(snap.personal.leaveSpaceWarning.contains("本地文件"))
        assertEquals(99L, snap.personal.pending?.token)
        assertEquals("0.2.14", snap.personal.updates?.targets?.first()?.version)
        val member = snap.personal.members.first()
        assertEquals("Mac Studio", member.displayName)
        assertEquals(0L, member.routeToken)
        assertFalse(member.screenLocked)
        assertFalse(member.wolSupported)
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
        assertTrue(snap.remote.displays.isEmpty())
        assertEquals(0L, snap.remote.routeToken)
        assertFalse(snap.remote.screenLocked)
        assertFalse(snap.remote.privacyCurtainActive)
        assertFalse(snap.remote.privacyMaskDisplay)
        assertFalse(snap.remote.privacyLockOnDisconnect)
        assertFalse(snap.remote.privacyCurtainSupported)
        assertFalse(snap.remote.userViewOnly)
        assertNull(snap.remote.controlHolderLabel)
        assertNull(snap.remote.inputFeedback)
        assertEquals("hybrid", snap.remote.stream.mode)
        assertEquals("trackpad", snap.remote.stream.pointerMode)
        assertTrue(snap.remote.stream.audioSupported)
        assertTrue(snap.remote.stream.audioMuted)
        assertFalse(snap.relay.enabled)
        assertEquals("未启用", snap.relay.statusLabel)
        assertTrue(snap.relay.onDemandOnly)
        assertEquals(1, snap.workspaceSwitcher.size)
        assertEquals("Mac Studio", snap.workspaceSwitcher.first().displayName)
        assertTrue(snap.workspaceSwitcher.first().active)
        assertEquals("回到画面", member.viewActionLabel)
        assertTrue(member.reachable)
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
    fun decodesWave2RichRemoteFieldsDisplaysPrivacyWolAndFeedback() {
        val richJson = """
            {
              "engine_id": 12,
              "snapshot_version": 5,
              "fingerprint": "SELF-1234",
              "away_desktop_notifications_enabled": true,
              "personal": {
                "joined": true,
                "members": [{
                  "fingerprint": "FP-WIN",
                  "name": "Unbezel (Work PC)",
                  "display_name": "Work PC",
                  "platform": "windows",
                  "platform_label": "Windows",
                  "platform_kind": "windows",
                  "code": "1111-2222",
                  "picker_label": "Work PC",
                  "status_text": "离线",
                  "online": false,
                  "reachable": false,
                  "route_token": 77,
                  "screen_locked": true,
                  "wol_supported": true
                }]
              },
              "remote": {
                "view_target": "route-win",
                "view_target_label": "Work PC",
                "can_preview": true,
                "view_only": false,
                "interactive": true,
                "has_frame": true,
                "frame_seq": 42,
                "route_token": 77,
                "screen_locked": true,
                "privacy_curtain_active": true,
                "privacy_mask_display": true,
                "privacy_lock_on_disconnect": true,
                "privacy_curtain_supported": true,
                "user_view_only": true,
                "control_holder_label": "MacBook Pro",
                "input_feedback": "管理员窗口需要开启 Windows 提权控制",
                "monitor_count": 2,
                "displays": [
                  { "index": 0, "name": "Studio Display", "width": 2560, "height": 1440, "x": 0, "y": 0, "is_primary": true, "scale_factor": 2.0 },
                  { "index": 1, "name": "Side Monitor", "width": 1920, "height": 1080, "x": 2560, "y": 180, "is_primary": false, "scale_factor": 1.0 }
                ],
                "stream": {
                  "active": true,
                  "mode": "hybrid",
                  "pointer_mode": "trackpad",
                  "audio_supported": true,
                  "audio_muted": false
                }
              }
            }
        """.trimIndent()

        val snap = MobileJson.decodeFromString(MobileUiSnapshot.serializer(), richJson)
        assertTrue(snap.awayDesktopNotificationsEnabled)
        val member = snap.personal.members.single()
        assertEquals(77L, member.routeToken)
        assertTrue(member.screenLocked)
        assertTrue(member.wolSupported)
        assertEquals(77L, snap.remote.routeToken)
        assertTrue(snap.remote.screenLocked)
        assertTrue(snap.remote.privacyCurtainActive)
        assertTrue(snap.remote.privacyMaskDisplay)
        assertTrue(snap.remote.privacyLockOnDisconnect)
        assertTrue(snap.remote.privacyCurtainSupported)
        assertTrue(snap.remote.userViewOnly)
        assertEquals("MacBook Pro", snap.remote.controlHolderLabel)
        assertEquals("管理员窗口需要开启 Windows 提权控制", snap.remote.inputFeedback)
        assertEquals(2, snap.remote.displays.size)
        assertTrue(snap.remote.displays[0].isPrimary)
        assertEquals("Studio Display", snap.remote.displays[0].name)
        assertEquals(2560, snap.remote.displays[1].x)
        assertEquals(180, snap.remote.displays[1].y)
        assertFalse(snap.remote.stream.audioMuted)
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

        // Frame-gated control locks input until a confirmed frame arrives (GPU Surface OR PNG/CPU fallback)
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
                videoSurfaceAttached = false,
                streamActive = true,
                remoteHasFrame = true,
            ),
        )
        // Zero-copy GPU Surface attached + streamActive + remoteHasFrame unlocks control with zero CPU Bitmap!
        assertTrue(
            RemoteInputHelpers.canControlRemote(
                activeRoute = "route-mac",
                viewOnly = false,
                interactive = true,
                streamConnecting = false,
                streamWaking = false,
                streamSessionId = 7L,
                frame = null,
                remoteFrameSeq = 1L,
                videoSurfaceAttached = true,
                streamActive = true,
                remoteHasFrame = true,
            ),
        )
        // Zero-copy GPU Surface still blocks control before first frame arrives (`FirstFrameGate`).
        assertFalse(
            RemoteInputHelpers.canControlRemote(
                activeRoute = "route-mac",
                viewOnly = false,
                interactive = true,
                streamConnecting = false,
                streamWaking = false,
                streamSessionId = 7L,
                frame = null,
                remoteFrameSeq = 0L,
                videoSurfaceAttached = true,
                streamActive = true,
                remoteHasFrame = false,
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

    @Test
    fun uuGestureMachineEnforces80msDisambigDragPairingViewOnlyAndInterruptZeroStuckKeys() {
        val gm = MobileGestureController(MobileGestureMode.Pointer)
        assertEquals(MobileGestureMode.Pointer, gm.mode)
        assertEquals(MobileGestureState.Idle, gm.state)

        // 1. Two-finger 80ms disambiguation: spread dominates -> PinchZoom (clamped 1.0..4.0)
        gm.beginTwoFingerDisambig(100f, 100f, 200f, 100f, nowMs = 1000L)
        assertEquals(MobileGestureState.PendingDisambig, gm.state)
        val pinch = gm.updateTwoFingerDisambig(70f, 100f, 230f, 100f, nowMs = 1030L, 1080f, 2400f)
        assertEquals(MobileGestureState.PinchZoom, gm.state)
        assertTrue(pinch.single() is MobileGestureAction.ViewportZoom)
        val overZoom = gm.updatePinchZoom(9.5f, 0.5f, 0.5f).single() as MobileGestureAction.ViewportZoom
        assertEquals(4.0f, overZoom.zoom, 1e-4f)
        gm.gestureLift()
        assertEquals(MobileGestureState.Idle, gm.state)

        // 2. Two-finger 80ms disambiguation: parallel centroid travel -> TwoFingerScroll (not zoom!)
        gm.beginTwoFingerDisambig(100f, 200f, 200f, 200f, nowMs = 2000L)
        val scroll = gm.updateTwoFingerDisambig(100f, 224f, 200f, 224f, nowMs = 2040L, 1080f, 2400f)
        assertEquals(MobileGestureState.TwoFingerScroll, gm.state)
        assertTrue(scroll.single() is MobileGestureAction.Scroll)
        gm.gestureLift()

        // 3. Paired left drag + sticky modifier -> Interrupt atomically emits paired Up releases
        gm.toggleStickyModifier("ControlLeft")
        val downDrag = gm.startLeftDrag()
        assertEquals(listOf(MobileGestureAction.MouseButton(0, true)), downDrag)
        assertTrue(gm.leftDown && gm.dragOpen)
        gm.lockDrag()
        assertEquals(MobileGestureState.DragLocked, gm.state)
        val cleared = gm.interrupt(MobileGestureInterrupt.SwitchMode)
        assertEquals(MobileGestureMode.DirectTouch, gm.mode)
        assertEquals(MobileGestureState.Idle, gm.state)
        assertFalse(gm.leftDown)
        assertFalse(gm.dragOpen)
        assertFalse(gm.hasStickyModifiers)
        assertTrue(cleared.contains(MobileGestureAction.MouseButton(0, false)))
        assertTrue(cleared.contains(MobileGestureAction.Key("ControlLeft", false)))

        // 4. ViewOnlyBlocksMutation: blocks clicks/drags/scrolls while allowing pinch zoom & monitor switch
        gm.setViewOnly(true)
        assertTrue(gm.tapClick(0).isEmpty())
        assertTrue(gm.startLeftDrag().isEmpty())
        assertTrue(gm.toggleStickyModifier("MetaLeft").isEmpty())
        val mon = gm.threeFingerSwipeMonitor(60f)
        assertEquals(listOf(MobileGestureAction.SwitchMonitor(MonitorSwitchDirection.Next)), mon)
        gm.gestureLift()
    }

    @Test
    fun viewportProjectionAdaptiveDisplayClampingLockKeysAndShortcutsBehaveCorrectly() {
        // 1. Inverse viewport projection round-trips accurately under 2.5x zoom
        val tf = ViewportTransformState(zoom = 2.5f, panX = 0.7f, panY = 0.3f)
        val proj = RemoteInputHelpers.computeViewportProjection(tf, 1920, 1080, 1080, 2400)
        val (sx, sy) = proj.sourceToScreenUv(0.65f, 0.35f)
        val uv = proj.screenToSourceUv(sx, sy)
        assertNotNull(uv)
        assertEquals(0.65f, uv!!.first, 1e-3f)
        assertEquals(0.35f, uv.second, 1e-3f)

        // 1b. Anchored pinch-to-zoom keeps the touched desktop coordinate anchored under fingers
        val beforeAnchor = ViewportTransformState(zoom = 1.5f, panX = 0.5f, panY = 0.5f)
        val anchorBeforeUv = RemoteInputHelpers.computeViewportProjection(beforeAnchor, 1920, 1080, 1920, 1080)
            .screenToSourceUvClamped(0.75f, 0.25f)
        val afterAnchor = RemoteInputHelpers.computeAnchoredZoomTransform(
            current = beforeAnchor,
            nextZoom = 3.0f,
            anchorScreenX = 0.75f,
            anchorScreenY = 0.25f,
            panDeltaScreenX = 0f,
            panDeltaScreenY = 0f,
            srcWidth = 1920,
            srcHeight = 1080,
            dstWidth = 1920,
            dstHeight = 1080,
        )
        val anchorAfterUv = RemoteInputHelpers.computeViewportProjection(afterAnchor, 1920, 1080, 1920, 1080)
            .screenToSourceUvClamped(0.75f, 0.25f)
        assertEquals(anchorBeforeUv.first, anchorAfterUv.first, 1e-2f)
        assertEquals(anchorBeforeUv.second, anchorAfterUv.second, 1e-2f)

        // 2. Cursor edge-follow pans smoothly when cursor moves past right margin while zoomed
        val followed = RemoteInputHelpers.followCursorAtEdge(
            current = ViewportTransformState(zoom = 2.0f, panX = 0.0f, panY = 0.5f),
            cursorNormX = 0.95f,
            cursorNormY = 0.5f,
            srcWidth = 1920,
            srcHeight = 1080,
            dstWidth = 1920,
            dstHeight = 1080,
        )
        assertTrue(followed.panX > 0.5f)

        // 3. Phone adaptive display NEVER sends portrait narrow dimensions (always safe ~16:9 landscape)
        val phonePortrait = RemoteInputHelpers.computeSafeAdaptiveDisplay(
            viewportWidthDp = 393,
            viewportHeightDp = 852,
            density = 3.0f,
            isTablet = false,
        )
        assertTrue(phonePortrait.width >= 1280)
        assertTrue(phonePortrait.width > phonePortrait.height)
        val aspect = phonePortrait.width.toFloat() / phonePortrait.height.toFloat()
        assertTrue(aspect in 1.60f..1.85f)

        // 4. Secure lock-screen key-by-key mapping handles letters, shifted symbols, and digits
        assertEquals("KeyA" to false, RemoteInputHelpers.mapAsciiCharToKeyCode('a'))
        assertEquals("KeyA" to true, RemoteInputHelpers.mapAsciiCharToKeyCode('A'))
        assertEquals("Digit2" to true, RemoteInputHelpers.mapAsciiCharToKeyCode('@'))
        assertEquals("Enter" to false, RemoteInputHelpers.mapAsciiCharToKeyCode('\n'))

        // 5. Dynamic App Shortcuts pick up to 2 recent/reachable personal desktops (skipping mobile/paused)
        val sampleMembers = listOf(
            PersonalMemberUi("FP-PHONE", "Phone", "Phone", "ios", "iOS", "mobile", "1", "1", "在线", online = true, reachable = true),
            PersonalMemberUi("FP-PAUSED", "Old PC", "Old PC", "windows", "Windows", "windows", "2", "2", "已暂停", paused = true, reachable = false),
            PersonalMemberUi("FP-WIN", "Work PC", "Work PC", "windows", "Windows", "windows", "3", "3", "在线", online = true, reachable = true),
            PersonalMemberUi("FP-MAC", "Mac Studio", "Mac Studio", "macos", "macOS", "mac", "4", "4", "跨网待机", online = false, wanReachable = true, reachable = true),
            PersonalMemberUi("FP-LINUX", "Lab", "Lab", "linux", "Linux", "other", "5", "5", "离线", online = false, reachable = false),
        )
        val picked = WorkspaceShortcuts.selectShortcutDesktops(sampleMembers, listOf("FP-MAC"))
        assertEquals(listOf("FP-MAC", "FP-WIN"), picked.map { it.fingerprint })
    }
}
