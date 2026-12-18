package com.yomage.unbezel

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import java.net.Inet4Address

/**
 * Uses Android's native NsdManager (_unbezel._udp.) to interoperate with macOS & Windows mDNS.
 */
class NsdDiscoveryManager(context: Context, private val localDeviceId: String) {
    companion object {
        const val SERVICE_TYPE = "_unbezel._udp."
    }

    private val appCtx = context.applicationContext
    private val nsd = appCtx.getSystemService(Context.NSD_SERVICE) as NsdManager
    private val wifi = appCtx.getSystemService(Context.WIFI_SERVICE) as WifiManager
    private var multicastLock: WifiManager.MulticastLock? = null
    private var discoveryListener: NsdManager.DiscoveryListener? = null
    private var registrationListener: NsdManager.RegistrationListener? = null

    fun startDiscovery() {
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
                UnbezelState.appendLog("info", "mDNS 正在扫描局域网桌面设备...")
            }

            override fun onServiceFound(serviceInfo: NsdServiceInfo) {
                if (!serviceInfo.serviceType.contains("_unbezel")) return
                if (serviceInfo.serviceName == localDeviceId) return
                @Suppress("DEPRECATION")
                nsd.resolveService(serviceInfo, object : NsdManager.ResolveListener {
                    override fun onResolveFailed(info: NsdServiceInfo, errorCode: Int) {}
                    override fun onServiceResolved(info: NsdServiceInfo) {
                        val attrs = info.attributes
                        val id = attrs["id"]?.let { String(it) } ?: info.serviceName
                        if (id == localDeviceId) return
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
                                    addr = "${host.hostAddress}:${info.port}"
                                )
                            )
                        }
                    }
                })
            }

            override fun onServiceLost(serviceInfo: NsdServiceInfo) {
                UnbezelState.removePeer(serviceInfo.serviceName)
            }

            override fun onDiscoveryStopped(serviceType: String) {}
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                UnbezelState.appendLog("warn", "mDNS 扫描启动失败 (code=$errorCode)")
            }

            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {}
        }

        discoveryListener = listener
        try {
            nsd.discoverServices(SERVICE_TYPE, NsdManager.PROTOCOL_DNS_SD, listener)
        } catch (t: Throwable) {
            UnbezelState.appendLog("warn", "NsdManager.discoverServices 异常: ${t.message}")
        }
    }

    fun registerService(deviceId: String, fingerprint: String, port: Int) {
        unregisterService()
        val info = NsdServiceInfo().apply {
            serviceName = deviceId
            serviceType = SERVICE_TYPE
            setPort(port)
            setAttribute("id", deviceId)
            setAttribute("name", "Android ($deviceId)")
            setAttribute("platform", "Android")
            setAttribute("fp", fingerprint)
            setAttribute("proto", "1")
        }
        val listener = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(nsdServiceInfo: NsdServiceInfo) {
                UnbezelState.appendLog("ok", "mDNS 已广播 Android 设备 (${nsdServiceInfo.serviceName}:$port)")
            }

            override fun onRegistrationFailed(serviceInfo: NsdServiceInfo, errorCode: Int) {
                UnbezelState.appendLog("warn", "mDNS 广播注册失败 (code=$errorCode)，仍支持 IP 直连")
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
        registrationListener?.let {
            try {
                nsd.unregisterService(it)
            } catch (_: Throwable) {
            }
        }
        registrationListener = null
    }

    fun stopAll() {
        unregisterService()
        discoveryListener?.let {
            try {
                nsd.stopServiceDiscovery(it)
            } catch (_: Throwable) {
            }
        }
        discoveryListener = null
        try {
            multicastLock?.takeIf { it.isHeld }?.release()
        } catch (_: Throwable) {
        }
        multicastLock = null
    }
}
