package com.yomage.unbezel

import android.graphics.Bitmap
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
}
