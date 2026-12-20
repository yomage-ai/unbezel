import Foundation
import Darwin

struct DiscoveredLanPeer: Identifiable, Equatable {
    let id: String
    let name: String
    let platform: String
    let fingerprint: String
    let supportsTables: Bool
    let host: String
    let port: Int

    var addr: String { "\(host):\(port)" }
}

/// Native Apple Bonjour (`_unbezel._udp.`) browser and advertiser using `NetService`.
/// Works cleanly with `NSLocalNetworkUsageDescription` + `NSBonjourServices` without requiring
/// the restricted `com.apple.developer.networking.multicast` entitlement.
final class BonjourDiscovery: NSObject, NetServiceBrowserDelegate, NetServiceDelegate {
    private let serviceType = "_unbezel._udp."
    private let domain = "local."

    private var localDeviceId: String = ""
    private var browser: NetServiceBrowser?
    private var resolvingServices: [NetService] = []
    private var publishedService: NetService?
    private var serviceIDs: [String: String] = [:]
    private var peersByKey: [String: DiscoveredLanPeer] = [:]

    var onPeersChanged: (([DiscoveredLanPeer]) -> Void)?
    var onLog: ((String, String) -> Void)?

    func startBrowsing(localDeviceId: String) {
        self.localDeviceId = localDeviceId
        stopBrowsing()

        let b = NetServiceBrowser()
        b.includesPeerToPeer = true
        b.delegate = self
        self.browser = b
        b.searchForServices(ofType: serviceType, inDomain: domain)
        onLog?("info", "Bonjour 局域网扫描已启动（_unbezel._udp）")
    }

    func stopBrowsing() {
        browser?.delegate = nil
        browser?.stop()
        browser = nil
        for svc in resolvingServices {
            svc.delegate = nil
            svc.stop()
        }
        resolvingServices.removeAll()
    }

    func refresh() {
        serviceIDs.removeAll()
        peersByKey.removeAll()
        onPeersChanged?([])
        startBrowsing(localDeviceId: localDeviceId)
    }

    func startAdvertising(deviceId: String, deviceName: String, fingerprint: String, port: Int, version: Int) {
        stopAdvertising()
        guard port > 0, port <= 65535 else { return }

        let svc = NetService(domain: domain, type: serviceType, name: deviceId, port: Int32(port))
        let txtDict: [String: Data] = [
            "id": Data(deviceId.utf8),
            "name": Data(deviceName.utf8),
            "platform": Data("Ios".utf8),
            "fp": Data(fingerprint.utf8),
            "proto": Data(String(version).utf8),
            "tea": Data("1".utf8),
        ]
        svc.setTXTRecord(NetService.data(fromTXTRecord: txtDict))
        svc.includesPeerToPeer = true
        svc.delegate = self
        self.publishedService = svc
        svc.publish()
    }

    func stopAdvertising() {
        publishedService?.delegate = nil
        publishedService?.stop()
        publishedService = nil
    }

    // MARK: - NetServiceBrowserDelegate

    func netServiceBrowser(_ browser: NetServiceBrowser, didFind service: NetService, moreComing: Bool) {
        guard browser === self.browser else { return }
        service.delegate = self
        resolvingServices.append(service)
        service.resolve(withTimeout: 5.0)
    }

    func netServiceBrowser(_ browser: NetServiceBrowser, didRemove service: NetService, moreComing: Bool) {
        guard browser === self.browser else { return }
        resolvingServices.removeAll { candidate in
            guard candidate.name == service.name else { return false }
            candidate.delegate = nil
            candidate.stop()
            return true
        }
        if let removedID = serviceIDs.removeValue(forKey: service.name),
           !serviceIDs.values.contains(removedID) {
            peersByKey.removeValue(forKey: removedID)
        }
        emitSorted()
    }

    func netServiceBrowser(_ browser: NetServiceBrowser, didNotSearch errorDict: [String: NSNumber]) {
        guard browser === self.browser else { return }
        onLog?("warn", "Bonjour 扫描受限或未就绪（请确认已在系统设置允许「本地网络」权限）")
    }

    // MARK: - NetServiceDelegate

    func netServiceDidResolveAddress(_ sender: NetService) {
        guard resolvingServices.contains(where: { $0 === sender }) else { return }
        guard let ip = extractPreferredIPv4(from: sender.addresses), sender.port > 0 else {
            return
        }
        var txt: [String: String] = [:]
        if let rawTxt = sender.txtRecordData() {
            let dict = NetService.dictionary(fromTXTRecord: rawTxt)
            for (k, v) in dict {
                if let str = String(data: v, encoding: .utf8) {
                    txt[k] = str
                }
            }
        }

        let peerId = txt["id"]?.isEmpty == false ? txt["id"]! : sender.name
        if peerId == localDeviceId {
            return
        }

        let peer = DiscoveredLanPeer(
            id: peerId,
            name: txt["name"]?.isEmpty == false ? txt["name"]! : peerId,
            platform: txt["platform"]?.isEmpty == false ? txt["platform"]! : "Desktop",
            fingerprint: txt["fp"] ?? "",
            supportsTables: txt["tea"] == "1",
            host: ip,
            port: sender.port
        )
        serviceIDs[sender.name] = peerId
        peersByKey[peerId] = peer
        emitSorted()
    }

    func netService(_ sender: NetService, didNotResolve errorDict: [String: NSNumber]) {
        resolvingServices.removeAll { $0 === sender }
    }

    func netServiceDidPublish(_ sender: NetService) {
        guard sender === publishedService else { return }
        onLog?("ok", "Bonjour 广播已上线（\(sender.name) :\(sender.port)）")
    }

    func netService(_ sender: NetService, didNotPublish errorDict: [String: NSNumber]) {
        guard sender === publishedService else { return }
        onLog?("warn", "Bonjour 广播注册失败: \(errorDict)")
    }

    private func emitSorted() {
        let sorted = peersByKey.values.sorted { lhs, rhs in
            lhs.name.localizedCaseInsensitiveCompare(rhs.name) == .orderedAscending
        }
        onPeersChanged?(sorted)
    }

    private func extractPreferredIPv4(from addresses: [Data]?) -> String? {
        guard let addresses else { return nil }
        var fallback: String?
        for data in addresses {
            let ip: String? = data.withUnsafeBytes { ptr in
                guard let base = ptr.baseAddress else { return nil }
                let sa = base.assumingMemoryBound(to: sockaddr.self)
                guard sa.pointee.sa_family == sa_family_t(AF_INET) else { return nil }
                var addrIn = base.assumingMemoryBound(to: sockaddr_in.self).pointee
                var buf = [CChar](repeating: 0, count: Int(INET_ADDRSTRLEN))
                guard inet_ntop(AF_INET, &addrIn.sin_addr, &buf, socklen_t(INET_ADDRSTRLEN)) != nil else {
                    return nil
                }
                return String(cString: buf)
            }
            guard let ip else { continue }
            if ip.hasPrefix("127.") { continue }
            if !ip.hasPrefix("169.254.") {
                return ip
            }
            fallback = ip
        }
        return fallback
    }
}
