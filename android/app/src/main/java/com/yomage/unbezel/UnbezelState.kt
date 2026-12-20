package com.yomage.unbezel

import android.graphics.Bitmap
import android.os.Handler
import android.os.Looper
import android.util.Log
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicLong

data class DiscoveredDesktopPeer(
    val id: String,
    val name: String,
    val platform: String,
    val fingerprint: String,
    val addr: String,
    val supportsTables: Boolean = false
)

data class ParkedShelfItem(
    val payloadId: Long,
    val source: String,
    val summary: String,
    val totalBytes: Long,
    val fileCount: Int = 1,
    val receivedCount: Int = 0,
    val receiving: Boolean = false,
    val expired: Boolean = false,
    val error: String? = null
)

data class PendingInboundRequest(
    val reqId: Long,
    val deviceId: String,
    val platform: String,
    val fingerprint: String,
    val remoteAddr: String
)

data class ReceivedFileItem(
    val name: String,
    val savedPath: String,
    val bytes: Long,
    val blake3: String,
    val timeText: String
)

data class LogEntryItem(
    val timestamp: String,
    val level: String,
    val message: String
)

data class UiNotice(
    val seq: Long,
    val level: String,
    val message: String
)

object UnbezelState {
    @Volatile var computer: SavedComputer? = null
    @Volatile var recovering = false
    private val mainHandler = Handler(Looper.getMainLooper())
    private val listeners = CopyOnWriteArrayList<() -> Unit>()
    private val noticeListeners = CopyOnWriteArrayList<(UiNotice) -> Unit>()
    private val timeFmt = SimpleDateFormat("HH:mm:ss", Locale.US)
    private val noticeSeq = AtomicLong(0)

    @Volatile var mode: String = "idle"
    @Volatile var localDeviceId: String = ""
    @Volatile var localDeviceName: String = ""
    @Volatile var lanIp: String = ""
    @Volatile var displaySummary: String = ""
    @Volatile var fingerprint: String = ""
    @Volatile var listenAddr: String = ""
    @Volatile var peerId: String = ""
    @Volatile var peerName: String = ""
    @Volatile var peerPlatform: String = ""
    @Volatile var peerLabel: String = ""
    @Volatile var connectionHint: String = ""
    @Volatile var rttMs: Double? = null
    @Volatile var accessibilityConnected: Boolean = false
    @Volatile var pendingInbound: PendingInboundRequest? = null

    // Clipboard state (aligned with iOS WorkspaceTabView)
    @Volatile var clipboardStatus: String = "等待连接后同步"
    @Volatile var lastRemoteClipboard: String = ""

    // Remote desktop preview & touch control (aligned with iOS RemotePreviewTabView)
    @Volatile var remoteScreenshot: Bitmap? = null
    @Volatile var remoteLogicalWidth: Float = 0f
    @Volatile var remoteLogicalHeight: Float = 0f
    @Volatile var isLoadingScreenshot: Boolean = false
    @Volatile var remoteError: String? = null

    val discoveredPeers = LinkedHashMap<String, DiscoveredDesktopPeer>()
    val parkedShelf = ArrayList<ParkedShelfItem>()
    val receivedFiles = ArrayList<ReceivedFileItem>()
    val logs = ArrayDeque<LogEntryItem>(150)

    fun addListener(listener: () -> Unit) {
        listeners.add(listener)
    }

    fun removeListener(listener: () -> Unit) {
        listeners.remove(listener)
    }

    fun addNoticeListener(listener: (UiNotice) -> Unit) {
        noticeListeners.add(listener)
    }

    fun removeNoticeListener(listener: (UiNotice) -> Unit) {
        noticeListeners.remove(listener)
    }

    fun emitNotice(level: String, message: String) {
        val notice = UiNotice(noticeSeq.incrementAndGet(), level, message)
        mainHandler.post {
            for (l in noticeListeners) l(notice)
        }
    }

    fun appendLog(level: String, msg: String) {
        val ts = synchronized(timeFmt) { timeFmt.format(Date()) }
        val entry = LogEntryItem(ts, level, msg)
        Log.i("Unbezel", "[$ts] [${level.uppercase(Locale.US)}] $msg")
        synchronized(logs) {
            logs.addFirst(entry)
            while (logs.size > 150) logs.removeLast()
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

    fun addParkedShelf(item: ParkedShelfItem) {
        synchronized(parkedShelf) {
            parkedShelf.removeAll { it.payloadId == item.payloadId }
            parkedShelf.add(0, item)
            if (parkedShelf.size > 10) parkedShelf.removeAt(parkedShelf.lastIndex)
        }
        notifyChanged()
    }

    /** Records one landed file in a parked batch; returns true when the entire offer is complete. */
    fun recordParkedFileLanded(payloadId: Long): Boolean {
        var complete = true
        synchronized(parkedShelf) {
            val idx = parkedShelf.indexOfFirst { it.payloadId == payloadId }
            if (idx >= 0) {
                val cur = parkedShelf[idx]
                val nextCount = cur.receivedCount + 1
                if (nextCount >= cur.fileCount.coerceAtLeast(1)) {
                    parkedShelf.removeAt(idx)
                    complete = true
                } else {
                    parkedShelf[idx] = cur.copy(receivedCount = nextCount, error = null)
                    complete = false
                }
            }
        }
        notifyChanged()
        return complete
    }

    fun expireParkedShelf(reason: String) {
        var changed = false
        synchronized(parkedShelf) {
            for (i in parkedShelf.indices) {
                if (!parkedShelf[i].expired) {
                    parkedShelf[i] = parkedShelf[i].copy(
                        receiving = false,
                        expired = true,
                        error = reason
                    )
                    changed = true
                }
            }
        }
        if (changed) notifyChanged()
    }

    fun removeParkedShelf(payloadId: Long) {
        synchronized(parkedShelf) {
            parkedShelf.removeAll { it.payloadId == payloadId }
        }
        notifyChanged()
    }

    fun markParkedReceiving(payloadId: Long) {
        synchronized(parkedShelf) {
            val idx = parkedShelf.indexOfFirst { it.payloadId == payloadId }
            if (idx >= 0) {
                parkedShelf[idx] = parkedShelf[idx].copy(receiving = true, error = null)
            }
        }
        notifyChanged()
    }

    fun markParkedFailed(payloadId: Long, reason: String) {
        synchronized(parkedShelf) {
            val idx = parkedShelf.indexOfFirst { it.payloadId == payloadId }
            if (idx >= 0 && parkedShelf[idx].receiving) {
                parkedShelf[idx] = parkedShelf[idx].copy(receiving = false, error = reason)
            }
        }
        notifyChanged()
    }

    fun markReceivingFailed(reason: String) {
        var changed = false
        synchronized(parkedShelf) {
            for (i in parkedShelf.indices) {
                if (parkedShelf[i].receiving) {
                    parkedShelf[i] = parkedShelf[i].copy(receiving = false, error = reason)
                    changed = true
                }
            }
        }
        if (changed) notifyChanged()
    }

    fun clearParkedShelf() {
        synchronized(parkedShelf) {
            parkedShelf.clear()
        }
        notifyChanged()
    }

    fun clearRemotePreview() {
        remoteScreenshot = null
        remoteLogicalWidth = 0f
        remoteLogicalHeight = 0f
        isLoadingScreenshot = false
        remoteError = null
    }

    fun addReceivedFile(name: String, savedPath: String, bytes: Long, blake3: String) {
        val ts = synchronized(timeFmt) { timeFmt.format(Date()) }
        synchronized(receivedFiles) {
            receivedFiles.add(0, ReceivedFileItem(name, savedPath, bytes, blake3, ts))
            if (receivedFiles.size > 20) receivedFiles.removeAt(receivedFiles.lastIndex)
        }
        notifyChanged()
    }

    fun snapshotPeers(): List<DiscoveredDesktopPeer> = synchronized(discoveredPeers) {
        discoveredPeers.values.toList()
    }

    fun snapshotParkedShelf(): List<ParkedShelfItem> = synchronized(parkedShelf) {
        parkedShelf.toList()
    }

    fun snapshotReceivedFiles(): List<ReceivedFileItem> = synchronized(receivedFiles) {
        receivedFiles.toList()
    }

    fun snapshotLogEntries(): List<LogEntryItem> = synchronized(logs) {
        logs.toList()
    }

    fun exportLogsText(): String = synchronized(logs) {
        logs.joinToString("\n") { "[${it.timestamp}] [${it.level.uppercase(Locale.US)}] ${it.message}" }
    }

    fun notifyChanged() {
        mainHandler.post {
            for (l in listeners) l()
        }
    }
}
