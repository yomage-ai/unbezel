package com.yomage.unbezel

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.net.Inet4Address
import java.net.Inet6Address
import java.net.NetworkInterface
import java.util.concurrent.Executors

/**
 * Discovers this device's own Android 11+ Wireless Debugging mDNS ports:
 * - `_adb-tls-pairing._tcp.` (temporary pairing port while pairing dialog is open)
 * - `_adb-tls-connect._tcp.` (connect port while Wireless Debugging is enabled)
 *
 * Filters strictly to local interface / loopback IP addresses (both IPv4 and IPv6) so Unbezel
 * never pairs with another Android device on the same Wi-Fi network.
 */
class LocalAdbDiscovery(
    context: Context,
    private val onPairingPortChanged: (Int?) -> Unit,
    private val onConnectPortChanged: (Int?) -> Unit,
) {
    companion object {
        const val SERVICE_PAIRING = "_adb-tls-pairing._tcp."
        const val SERVICE_CONNECT = "_adb-tls-connect._tcp."

        internal fun normalizeIp(raw: String?): String? {
            val trimmed = raw?.trim().orEmpty()
            if (trimmed.isEmpty()) return null
            // Strip IPv6 zone suffix such as "%wlan0" before comparing addresses.
            return trimmed.substringBefore('%').lowercase()
        }

        internal fun pickLocalHost(candidates: List<String>, localIps: Set<String>): String? {
            val normalized = candidates.mapNotNull { normalizeIp(it) }
            val matched = normalized.filter { it in localIps }
            if (matched.isEmpty()) return null
            // Prefer IPv4 address when both IPv4 and IPv6 are advertised.
            return matched.firstOrNull { !it.contains(':') } ?: matched.first()
        }
    }

    private data class ResolvedEndpoint(val host: String, val port: Int)

    private val appContext = context.applicationContext
    private val nsd = appContext.getSystemService(Context.NSD_SERVICE) as? NsdManager
    private val resolveExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "unbezel-adb-nsd").apply { isDaemon = true }
    }

    private val _pairingPort = MutableStateFlow<Int?>(null)
    val pairingPort: StateFlow<Int?> = _pairingPort.asStateFlow()

    private val _pairingHost = MutableStateFlow<String?>(null)
    val pairingHost: StateFlow<String?> = _pairingHost.asStateFlow()

    private val _connectPort = MutableStateFlow<Int?>(null)
    val connectPort: StateFlow<Int?> = _connectPort.asStateFlow()

    private val _connectHost = MutableStateFlow<String?>(null)
    val connectHost: StateFlow<String?> = _connectHost.asStateFlow()

    private var pairingListener: NsdManager.DiscoveryListener? = null
    private var connectListener: NsdManager.DiscoveryListener? = null
    private val pairingEndpoints = LinkedHashMap<String, ResolvedEndpoint>()
    private val connectEndpoints = LinkedHashMap<String, ResolvedEndpoint>()
    private val activeInfoCallbacks = LinkedHashMap<String, Any>()

    @Synchronized
    fun start() {
        val mgr = nsd ?: return
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return
        if (pairingListener == null) {
            val l = makeDiscoveryListener(SERVICE_PAIRING, isPairing = true)
            pairingListener = l
            runCatching { mgr.discoverServices(SERVICE_PAIRING, NsdManager.PROTOCOL_DNS_SD, l) }
                .onFailure { pairingListener = null }
        }
        if (connectListener == null) {
            val l = makeDiscoveryListener(SERVICE_CONNECT, isPairing = false)
            connectListener = l
            runCatching { mgr.discoverServices(SERVICE_CONNECT, NsdManager.PROTOCOL_DNS_SD, l) }
                .onFailure { connectListener = null }
        }
    }

    @Synchronized
    fun stop() {
        val mgr = nsd
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && mgr != null) {
            for (cb in activeInfoCallbacks.values) {
                (cb as? NsdManager.ServiceInfoCallback)?.let {
                    runCatching { mgr.unregisterServiceInfoCallback(it) }
                }
            }
        }
        activeInfoCallbacks.clear()
        pairingListener?.let { l -> runCatching { mgr?.stopServiceDiscovery(l) } }
        connectListener?.let { l -> runCatching { mgr?.stopServiceDiscovery(l) } }
        pairingListener = null
        connectListener = null
        pairingEndpoints.clear()
        connectEndpoints.clear()
        setPairingEndpoint(null)
        setConnectEndpoint(null)
    }

    private fun makeDiscoveryListener(
        serviceType: String,
        isPairing: Boolean,
    ): NsdManager.DiscoveryListener = object : NsdManager.DiscoveryListener {
        override fun onStartDiscoveryFailed(type: String?, errorCode: Int) {
            synchronized(this@LocalAdbDiscovery) {
                if (isPairing) pairingListener = null else connectListener = null
            }
        }

        override fun onStopDiscoveryFailed(type: String?, errorCode: Int) = Unit
        override fun onDiscoveryStarted(type: String?) = Unit
        override fun onDiscoveryStopped(type: String?) = Unit

        override fun onServiceFound(serviceInfo: NsdServiceInfo?) {
            val info = serviceInfo ?: return
            resolveExecutor.execute {
                resolveService(info, serviceType, isPairing)
            }
        }

        override fun onServiceLost(serviceInfo: NsdServiceInfo?) {
            val name = serviceInfo?.serviceName ?: return
            removeService(serviceType, name, isPairing)
        }
    }

    @Synchronized
    private fun removeService(serviceType: String, serviceName: String, isPairing: Boolean) {
        val key = "$serviceType::$serviceName"
        val prevCb = activeInfoCallbacks.remove(key)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            (prevCb as? NsdManager.ServiceInfoCallback)?.let { cb ->
                runCatching { nsd?.unregisterServiceInfoCallback(cb) }
            }
        }
        if (isPairing) {
            if (pairingEndpoints.remove(serviceName) != null) {
                setPairingEndpoint(pairingEndpoints.values.lastOrNull())
            }
        } else {
            if (connectEndpoints.remove(serviceName) != null) {
                setConnectEndpoint(connectEndpoints.values.lastOrNull())
            }
        }
    }

    private fun resolveService(info: NsdServiceInfo, serviceType: String, isPairing: Boolean) {
        val manager = nsd ?: return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val key = "$serviceType::${info.serviceName}"
            val cb = object : NsdManager.ServiceInfoCallback {
                override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {
                    synchronized(this@LocalAdbDiscovery) {
                        if (activeInfoCallbacks[key] === this) {
                            activeInfoCallbacks.remove(key)
                        }
                    }
                }

                override fun onServiceUpdated(updated: NsdServiceInfo) {
                    val localIps = collectLocalIpAddresses()
                    val hosts = updated.hostAddresses.mapNotNull { it.hostAddress }
                    val matchedHost = pickLocalHost(hosts, localIps)
                    if (matchedHost != null && updated.port in 1..65535) {
                        recordResolvedEndpoint(updated.serviceName, matchedHost, updated.port, isPairing)
                    }
                }

                override fun onServiceLost() {
                    removeService(serviceType, info.serviceName, isPairing)
                }

                override fun onServiceInfoCallbackUnregistered() = Unit
            }
            synchronized(this) {
                (activeInfoCallbacks.put(key, cb) as? NsdManager.ServiceInfoCallback)?.let { old ->
                    runCatching { manager.unregisterServiceInfoCallback(old) }
                }
            }
            runCatching {
                manager.registerServiceInfoCallback(info, resolveExecutor, cb)
            }.onFailure {
                synchronized(this) {
                    if (activeInfoCallbacks[key] === cb) activeInfoCallbacks.remove(key)
                }
            }
            return
        }
        val localIps = collectLocalIpAddresses()
        @Suppress("DEPRECATION")
        runCatching {
            manager.resolveService(
                info,
                object : NsdManager.ResolveListener {
                    override fun onResolveFailed(serviceInfo: NsdServiceInfo?, errorCode: Int) = Unit
                    override fun onServiceResolved(resolved: NsdServiceInfo?) {
                        val r = resolved ?: return
                        val hostAddr = r.host?.hostAddress ?: return
                        val matchedHost = pickLocalHost(listOf(hostAddr), localIps)
                        if (matchedHost != null && r.port in 1..65535) {
                            recordResolvedEndpoint(r.serviceName, matchedHost, r.port, isPairing)
                        }
                    }
                },
            )
        }
    }

    @Synchronized
    private fun recordResolvedEndpoint(serviceName: String, host: String, port: Int, isPairing: Boolean) {
        val ep = ResolvedEndpoint(host, port)
        if (isPairing) {
            val prev = pairingEndpoints.put(serviceName, ep)
            if (prev != ep) {
                UnbezelState.appendLog("info", "mDNS 发现本机无线调试配对服务: $host:$port")
            }
            setPairingEndpoint(ep)
        } else {
            val prev = connectEndpoints.put(serviceName, ep)
            if (prev != ep) {
                UnbezelState.appendLog("info", "mDNS 发现本机无线调试连接端口: $host:$port")
            }
            setConnectEndpoint(ep)
        }
    }

    private fun setPairingEndpoint(ep: ResolvedEndpoint?) {
        _pairingHost.value = ep?.host
        val port = ep?.port
        if (_pairingPort.value != port) {
            _pairingPort.value = port
            onPairingPortChanged(port)
        }
    }

    private fun setConnectEndpoint(ep: ResolvedEndpoint?) {
        _connectHost.value = ep?.host
        val port = ep?.port
        if (_connectPort.value != port) {
            _connectPort.value = port
            onConnectPortChanged(port)
        }
    }

    private fun collectLocalIpAddresses(): Set<String> {
        val ips = hashSetOf("127.0.0.1", "::1")
        runCatching {
            val ifaces = NetworkInterface.getNetworkInterfaces() ?: return@runCatching
            while (ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                if (!iface.isUp) continue
                val addrs = iface.inetAddresses
                while (addrs.hasMoreElements()) {
                    val addr = addrs.nextElement()
                    if (addr is Inet4Address || addr is Inet6Address) {
                        normalizeIp(addr.hostAddress)?.let { ips.add(it) }
                    }
                }
            }
        }
        return ips
    }
}
