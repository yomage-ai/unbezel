package com.yomage.unbezel

import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(manifest = Config.NONE, sdk = [34])
class ConnectionResetTest {
    @Test
    fun onlyCompatiblePeersWithPairingCodesAreShown() {
        val peer = DiscoveredDesktopPeer("win", "Win", "Windows", "1234-5678-90AB", "192.168.1.2:54466")
        UnbezelState.upsertPeer(peer)
        assertEquals(emptyList<DiscoveredDesktopPeer>(), UnbezelState.snapshotPeers())
        val current = peer.copy(supportsTables = true)
        UnbezelState.upsertPeer(current)
        assertEquals(listOf(current), UnbezelState.snapshotPeers())
        UnbezelState.upsertPeer(current.copy(fingerprint = "UNKNOWN"))
        assertEquals(emptyList<DiscoveredDesktopPeer>(), UnbezelState.snapshotPeers())
    }

    @Test
    fun discardsOldConnectionRecordsWithoutChangingIdentityOrPreferences() {
        val prefs = RuntimeEnvironment.getApplication().getSharedPreferences("upgrade", 0)
        prefs.edit().putString("saved_computer", "invalid")
            .putString("last_target", "192.168.1.1:1234")
            .putStringSet("trusted_fingerprints", setOf("old-peer"))
            .putString("installation_id", "my-phone")
            .putBoolean("control_role", true)
            .apply()
        repeat(2) { discardLegacyConnections(prefs) }
        assertEquals(mapOf("installation_id" to "my-phone", "control_role" to true), prefs.all)
    }
}
