package com.yomage.unbezel

import android.os.Handler
import android.os.Looper
import android.util.Log
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.CopyOnWriteArrayList

data class DiscoveredDesktopPeer(
    val id: String,
    val name: String,
    val platform: String,
    val fingerprint: String,
    val addr: String
)

object UnbezelState {
    private val mainHandler = Handler(Looper.getMainLooper())
    private val listeners = CopyOnWriteArrayList<() -> Unit>()
    private val timeFmt = SimpleDateFormat("HH:mm:ss", Locale.US)

    @Volatile var mode: String = "idle"
    @Volatile var fingerprint: String = ""
    @Volatile var listenAddr: String = ""
    @Volatile var peerLabel: String = ""
    @Volatile var rttMs: Double? = null
    @Volatile var accessibilityConnected: Boolean = false

    val discoveredPeers = LinkedHashMap<String, DiscoveredDesktopPeer>()
    val logs = ArrayDeque<String>(60)

    fun addListener(listener: () -> Unit) {
        listeners.add(listener)
    }

    fun removeListener(listener: () -> Unit) {
        listeners.remove(listener)
    }

    fun appendLog(level: String, msg: String) {
        val ts = synchronized(timeFmt) { timeFmt.format(Date()) }
        val line = "[$ts] [${level.uppercase(Locale.US)}] $msg"
        Log.i("Unbezel", line)
        synchronized(logs) {
            logs.addLast(line)
            while (logs.size > 50) logs.removeFirst()
        }
        notifyChanged()
    }

    fun upsertPeer(peer: DiscoveredDesktopPeer) {
        synchronized(discoveredPeers) {
            discoveredPeers[peer.id] = peer
        }
        notifyChanged()
    }

    fun removePeer(id: String) {
        synchronized(discoveredPeers) {
            discoveredPeers.remove(id)
        }
        notifyChanged()
    }

    fun snapshotPeers(): List<DiscoveredDesktopPeer> = synchronized(discoveredPeers) {
        discoveredPeers.values.toList()
    }

    fun snapshotLogs(): String = synchronized(logs) {
        logs.joinToString("\n")
    }

    fun notifyChanged() {
        mainHandler.post {
            for (l in listeners) l()
        }
    }
}
