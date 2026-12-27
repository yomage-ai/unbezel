package com.yomage.unbezel

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.net.Inet4Address
import java.net.NetworkInterface
import java.util.concurrent.Executors

/**
 * Discovers this device's own Android 11+ Wireless Debugging mDNS ports:
 * - `_adb-tls-pairing._tcp.` (temporary pairing port while pairing dialog is open)
 * - `_adb-tls-connect._tcp.` (connect port while Wireless Debugging is enabled)
 *
 * Filters strictly to local interface / loopback IP addresses so Unbezel never pairs with
 * another Android device on the same Wi-Fi network.
 */
class LocalAdbDiscovery(
    context: Context,
    private val onPairingPortChanged: (Int?) -> Unit,
    private val onConnectPortChanged: (Int?) -> Unit,
) {
    companion object {
        const val SERVICE_PAIRING = "_adb-tls-pairing._tcp."
        const val SERVICE_CONNECT = "_adb-tls-connect._tcp."
    }

    private val appContext = context.applicationContext
    private val nsd = appContext.getSystemService(Context.NSD_SERVICE) as? NsdManager
    private val resolveExecutor = Executors.newSingleThreadExecutor { r ->
        Thread(r, "unbezel-adb-nsd").apply { isDaemon = true }
    }

    private val _pairingPort = MutableStateFlow<Int?>(null)
    val pairingPort: StateFlow<Int?> = _pairingPort.asStateFlow()

    private val _connectPort = MutableStateFlow<Int?>(null)
    val connectPort: StateFlow<Int?> = _connectPort.asStateFlow()

    private var pairingListener: NsdManager.DiscoveryListener? = null
    private var connectListener: NsdManager.DiscoveryListener? = null
    private val pairingPorts = LinkedHashMap<String, Int>()
    private val connectPorts = LinkedHashMap<String, Int>()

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
        pairingListener?.let { l -> runCatching { nsd?.stopServiceDiscovery(l) } }
        connectListener?.let { l -> runCatching { nsd?.stopServiceDiscovery(l) } }
        pairingListener = null
        connectListener = null
        pairingPorts.clear()
        connectPorts.clear()
        setPairingPort(null)
        setConnectPort(null)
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
                resolveService(info, isPairing)
            }
        }

        override fun onServiceLost(serviceInfo: NsdServiceInfo?) {
            val name = serviceInfo?.serviceName ?: return
            synchronized(this@LocalAdbDiscovery) {
                if (isPairing) {
                    if (pairingPorts.remove(name) != null) {
                        setPairingPort(pairingPorts.values.lastOrNull())
                    }
                } else {
                    if (connectPorts.remove(name) != null) {
                        setConnectPort(connectPorts.values.lastOrNull())
                    }
                }
            }
        }
    }

    private fun resolveService(info: NsdServiceInfo, isPairing: Boolean) {
        val manager = nsd ?: return
        val localIps = collectLocalIpv4Addresses()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            runCatching {
                manager.registerServiceInfoCallback(
                    info,
                    resolveExecutor,
                    object : NsdManager.ServiceInfoCallback {
                        override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) = Unit
                        override fun onServiceUpdated(updated: NsdServiceInfo) {
                            val hosts = updated.hostAddresses.mapNotNull { it.hostAddress }
                            if (hosts.any { it in localIps } && updated.port in 1..65535) {
                                recordResolvedPort(updated.serviceName, updated.port, isPairing)
                            }
                            runCatching { manager.unregisterServiceInfoCallback(this) }
                        }

                        override fun onServiceLost() = Unit
                        override fun onServiceInfoCallbackUnregistered() = Unit
                    },
                )
            }
            return
        }
        @Suppress("DEPRECATION")
        runCatching {
            manager.resolveService(
                info,
                object : NsdManager.ResolveListener {
                    override fun onResolveFailed(serviceInfo: NsdServiceInfo?, errorCode: Int) = Unit
                    override fun onServiceResolved(resolved: NsdServiceInfo?) {
                        val r = resolved ?: return
                        val hostAddr = r.host?.hostAddress.orEmpty()
                        if (hostAddr in localIps && r.port in 1..65535) {
                            recordResolvedPort(r.serviceName, r.port, isPairing)
                        }
                    }
                },
            )
        }
    }

    @Synchronized
    private fun recordResolvedPort(serviceName: String, port: Int, isPairing: Boolean) {
        if (isPairing) {
            pairingPorts[serviceName] = port
            setPairingPort(port)
        } else {
            connectPorts[serviceName] = port
            setConnectPort(port)
        }
    }

    private fun setPairingPort(port: Int?) {
        if (_pairingPort.value != port) {
            _pairingPort.value = port
            onPairingPortChanged(port)
        }
    }

    private fun setConnectPort(port: Int?) {
        if (_connectPort.value != port) {
            _connectPort.value = port
            onConnectPortChanged(port)
        }
    }

    private fun collectLocalIpv4Addresses(): Set<String> {
        val ips = hashSetOf("127.0.0.1")
        runCatching {
            val ifaces = NetworkInterface.getNetworkInterfaces() ?: return@runCatching
            while (ifaces.hasMoreElements()) {
                val iface = ifaces.nextElement()
                if (!iface.isUp) continue
                val addrs = iface.inetAddresses
                while (addrs.hasMoreElements()) {
                    val addr = addrs.nextElement()
                    if (addr is Inet4Address) {
                        addr.hostAddress?.let { ips.add(it) }
                    }
                }
            }
        }
        return ips
    }
}
