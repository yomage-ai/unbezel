package com.yomage.unbezel

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import org.json.JSONObject
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.Inet4Address
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.NetworkInterface
import java.net.SocketTimeoutException
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Dual-engine LAN discovery combining:
 * 1. Android NsdManager (_unbezel._udp.) with serialized resolve queue (prevents FAILURE_ALREADY_ACTIVE).
 * 2. Lightweight UDP LAN broadcast beacon + active probe on port 45321 (works even when Wi-Fi/enterprise
 *    routers drop mDNS 224.0.0.251 multicast).
 */
class NsdDiscoveryManager(context: Context, private val localDeviceId: String) {
    companion object {
        const val SERVICE_TYPE = "_unbezel._udp."
        const val BEACON_PORT = 45321
    }

    private val appCtx = context.applicationContext
    private val nsd = appCtx.getSystemService(Context.NSD_SERVICE) as NsdManager
    private val wifi = appCtx.getSystemService(Context.WIFI_SERVICE) as WifiManager
    private var multicastLock: WifiManager.MulticastLock? = null
    private var discoveryListener: NsdManager.DiscoveryListener? = null
    private var registrationListener: NsdManager.RegistrationListener? = null

    private val resolveQueue = ConcurrentLinkedQueue<NsdServiceInfo>()
    private val resolveBusy = AtomicBoolean(false)

    private val running = AtomicBoolean(false)
    @Volatile
    private var advertisedPayload: ByteArray? = null
    private var beaconRxThread: Thread? = null
    private var beaconTxThread: Thread? = null

    fun startDiscovery() {
        if (running.compareAndSet(false, true)) {
            startUdpBeaconThreads()
        }
        if (discoveryListener != null) return
        try {
            multicastLock = wifi.createMulticastLock("unbezel-mdns").apply {
                setReferenceCounted(false)
                acquire()
            }
        } catch (_: Throwable) {
        }

        val listener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(regType: String) {
                UnbezelState.appendLog("info", "正在扫描局域网桌面设备（mDNS + UDP 广播）...")
            }

            override fun onServiceFound(serviceInfo: NsdServiceInfo) {
                if (!serviceInfo.serviceType.contains("_unbezel")) return
                if (serviceInfo.serviceName == localDeviceId) return
                resolveQueue.offer(serviceInfo)
                drainResolveQueue()
            }

            override fun onServiceLost(serviceInfo: NsdServiceInfo) {
                UnbezelState.removePeer(serviceInfo.serviceName)
            }

            override fun onDiscoveryStopped(serviceType: String) {}
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                UnbezelState.appendLog("warn", "mDNS 扫描失败 (code=$errorCode)，已启用 UDP 广播发现")
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
        }

        discoveryListener = listener
        try {
            nsd.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, listener)
        } catch (t: Throwable) {
            UnbezelState.appendLog("warn", "NsdManager.discoverServices 异常: ${t.message}，使用 UDP 广播发现")
        }
    }

    private fun drainResolveQueue() {
        if (!resolveBusy.compareAndSet(false, true)) return
        val next = resolveQueue.poll()
        if (next == null) {
            resolveBusy.set(false)
            return
        }
        try {
            @Suppress("DEPRECATION")
            nsd.resolveService(next, object : NsdManager.ResolveListener {
                override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {
                    resolveBusy.set(false)
                    drainResolveQueue()
                }

                override fun onServiceResolved(info: NsdServiceInfo) {
                    try {
                        val attrs = info.attributes
                        val id = attrs["id"]?.let { String(it) } ?: info.serviceName
                        if (id != localDeviceId) {
                            val name = attrs["name"]?.let { String(it) } ?: id
                            val platform = attrs["platform"]?.let { String(it) } ?: "Desktop"
                            val fp = attrs["fp"]?.let { String(it) } ?: "unknown"
                            @Suppress("DEPRECATION")
                            val host = info.host
                            if (host is Inet4Address && info.port > 0) {
                                UnbezelState.upsertPeer(
                                    DiscoveredDesktopPeer(
                                        id = id,
                                        name = name,
                                        platform = platform,
                                        fingerprint = fp,
                                        supportsTables = attrs["tea"]?.decodeToString() == "1",
                                        addr = "${host.hostAddress}:${info.port}"
                                    )
                                )
                            }
                        }
                    } finally {
                        resolveBusy.set(false)
                        drainResolveQueue()
                    }
                }
            })
        } catch (_: Throwable) {
            resolveBusy.set(false)
            drainResolveQueue()
        }
    }

    fun registerService(deviceId: String, fingerprint: String, port: Int, protocol: Int = 2, tables: Boolean = false) {
        unregisterService()
        val ip = detectLocalIpv4() ?: "0.0.0.0"
        val json = JSONObject().apply {
            put("v", 1)
            put("probe", false)
            put("id", deviceId)
            put("name", "Android ($deviceId)")
            put("platform", "Android")
            put("fp", fingerprint)
            put("proto", protocol)
            if (tables) put("tea", 1)
            put("port", port)
            put("ip", ip)
        }
        advertisedPayload = json.toString().toByteArray(Charsets.UTF_8)

        val info = NsdServiceInfo().apply {
            serviceName = deviceId
            serviceType = SERVICE_TYPE
            setPort(port)
            setAttribute("id", deviceId)
            setAttribute("name", "Android ($deviceId)")
            setAttribute("platform", "Android")
            setAttribute("fp", fingerprint)
            setAttribute("proto", protocol.toString())
            if (tables) setAttribute("tea", "1")
        }
        val listener = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(nsdServiceInfo: NsdServiceInfo) {
                UnbezelState.appendLog("ok", "已广播 Android 设备 (${nsdServiceInfo.serviceName}:$port)")
            }

            override fun onRegistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                UnbezelState.appendLog("warn", "mDNS 注册失败 (code=$errorCode)，UDP 广播与 IP 直连仍可用")
            }

            override fun onServiceUnregistered(arg0: NsdServiceInfo) {}
            override fun onUnregistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {}
        }
        registrationListener = listener
        try {
            nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, listener)
        } catch (t: Throwable) {
            UnbezelState.appendLog("warn", "registerService 异常: ${t.message}")
        }
    }

    fun unregisterService() {
        advertisedPayload = null
        registrationListener?.let {
            try {
                nsd.unregisterService(it)
            } catch (_: Throwable) {
            }
        }
        registrationListener = null
    }

    fun stopAll() {
        running.set(false)
        unregisterService()
        discoveryListener?.let {
            try {
                nsd.stopServiceDiscovery(it)
            } catch (_: Throwable) {
            }
        }
        discoveryListener = null
        beaconRxThread?.interrupt()
        beaconTxThread?.interrupt()
        beaconRxThread = null
        beaconTxThread = null
        try {
            multicastLock?.takeIf { it.isHeld }?.release()
        } catch (_: Throwable) {
        }
        multicastLock = null
    }

    private fun startUdpBeaconThreads() {
        val rx = Thread({ runUdpBeaconListener() }, "unbezel-android-beacon-rx").apply {
            isDaemon = true
            start()
        }
        val tx = Thread({ runUdpBeaconBroadcaster() }, "unbezel-android-beacon-tx").apply {
            isDaemon = true
            start()
        }
        beaconRxThread = rx
        beaconTxThread = tx
    }

    private fun runUdpBeaconListener() {
        var sock: DatagramSocket? = null
        try {
            sock = DatagramSocket(null).apply {
                reuseAddress = true
                broadcast = true
                soTimeout = 500
                bind(InetSocketAddress(BEACON_PORT))
            }
            val probeBytes = JSONObject().apply {
                put("v", 1)
                put("probe", true)
                put("id", localDeviceId)
            }.toString().toByteArray(Charsets.UTF_8)

            var ticksSinceProbe = 8
            val buf = ByteArray(2048)
            while (running.get()) {
                if (ticksSinceProbe >= 8) {
                    sendBroadcastPacket(sock, probeBytes)
                    ticksSinceProbe = 0
                }
                val pkt = DatagramPacket(buf, buf.size)
                try {
                    sock.receive(pkt)
                    val raw = String(pkt.data, pkt.offset, pkt.length, Charsets.UTF_8)
                    val obj = JSONObject(raw)
                    if (obj.optInt("v", 0) != 1) continue
                    if (obj.optBoolean("probe", false)) {
                        val ours = advertisedPayload
                        if (ours != null) {
                            try {
                                sock.send(DatagramPacket(ours, ours.size, pkt.address, pkt.port))
                            } catch (_: Throwable) {
                            }
                        }
                        continue
                    }
                    val id = obj.optString("id", "")
                    val port = obj.optInt("port", 0)
                    if (id.isEmpty() || port <= 0 || id == localDeviceId) continue

                    val srcAddr = pkt.address
                    val ipStr = if (srcAddr is Inet4Address && !srcAddr.isLoopbackAddress) {
                        srcAddr.hostAddress ?: obj.optString("ip", "")
                    } else {
                        obj.optString("ip", "")
                    }
                    if (ipStr.isEmpty() || ipStr == "0.0.0.0" || ipStr == "127.0.0.1") continue

                    val name = obj.optString("name", id).ifEmpty { id }
                    val platform = obj.optString("platform", "Desktop").ifEmpty { "Desktop" }
                    val fp = obj.optString("fp", "unknown").ifEmpty { "unknown" }

                    UnbezelState.upsertPeer(
                        DiscoveredDesktopPeer(
                            id = id,
                            name = name,
                            platform = platform,
                            fingerprint = fp,
                            supportsTables = obj.optInt("tea") == 1,
                            addr = "$ipStr:$port"
                        )
                    )
                } catch (_: SocketTimeoutException) {
                    ticksSinceProbe++
                } catch (_: Throwable) {
                }
            }
        } catch (t: Throwable) {
            UnbezelState.appendLog("warn", "UDP 广播监听启动受限: ${t.message}")
        } finally {
            try {
                sock?.close()
            } catch (_: Throwable) {
            }
        }
    }

    private fun runUdpBeaconBroadcaster() {
        var sock: DatagramSocket? = null
        try {
            sock = DatagramSocket().apply { broadcast = true }
            while (running.get()) {
                val payload = advertisedPayload
                if (payload != null) {
                    sendBroadcastPacket(sock, payload)
                }
                Thread.sleep(1500)
            }
        } catch (_: InterruptedException) {
        } catch (_: Throwable) {
        } finally {
            try {
                sock?.close()
            } catch (_: Throwable) {
            }
        }
    }

    private fun sendBroadcastPacket(sock: DatagramSocket, bytes: ByteArray) {
        val targets = LinkedHashSet<InetAddress>()
        try {
            targets.add(InetAddress.getByName("255.255.255.255"))
        } catch (_: Throwable) {
        }
        try {
            val ifaces = NetworkInterface.getNetworkInterfaces()
            while (ifaces != null && ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                if (!iface.isUp || iface.isLoopback) continue
                for (ia in iface.interfaceAddresses) {
                    val bcast = ia.broadcast
                    if (bcast is Inet4Address && !bcast.isLoopbackAddress) {
                        targets.add(bcast)
                    }
                }
            }
        } catch (_: Throwable) {
        }
        for (addr in targets) {
            try {
                sock.send(DatagramPacket(bytes, bytes.size, addr, BEACON_PORT))
            } catch (_: Throwable) {
            }
        }
    }

    private fun detectLocalIpv4(): String? {
        return try {
            val ifaces = NetworkInterface.getNetworkInterfaces()
            while (ifaces != null && ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                if (!iface.isUp || iface.isLoopback) continue
                val addrs = iface.inetAddresses
                while (addrs.hasMoreElements()) {
                    val addr = addrs.nextElement()
                    if (addr is Inet4Address && !addr.isLoopbackAddress && !addr.isLinkLocalAddress) {
                        return addr.hostAddress
                    }
                }
            }
            null
        } catch (_: Throwable) {
            null
        }
    }
}
