import AVFoundation
import Foundation
import Network
import QuartzCore
import UIKit

/// Manages iOS `AVAudioSession` (`.playback` + `.mixWithOthers`) and headphone route observation
/// so remote desktop audio stays muted by default and optionally auto-unmutes when wired or
/// Bluetooth headphones connect.
@MainActor
final class RemoteAudioSessionController {
    private var routeObserver: NSObjectProtocol?
    private var active = false
    private var lastHeadphonesConnected = false
    var autoUnmuteOnHeadphones: Bool = false
    var onAutoMutePreferenceTriggered: ((Bool) -> Void)?

    var isHeadphonesConnected: Bool {
        Self.detectHeadphonesConnected()
    }

    func activate(autoUnmuteOnHeadphones: Bool, onAutoMuteChange: @escaping (Bool) -> Void) {
        self.autoUnmuteOnHeadphones = autoUnmuteOnHeadphones
        self.onAutoMutePreferenceTriggered = onAutoMuteChange

        configureAudioSession(active: true)
        let connected = Self.detectHeadphonesConnected()
        lastHeadphonesConnected = connected

        if routeObserver == nil {
            routeObserver = NotificationCenter.default.addObserver(
                forName: AVAudioSession.routeChangeNotification,
                object: nil,
                queue: .main
            ) { [weak self] notification in
                let reasonRaw = (notification.userInfo?[AVAudioSessionRouteChangeReasonKey] as? NSNumber)?.uintValue
                Task { @MainActor [weak self] in
                    self?.handleRouteChange(reasonRaw: reasonRaw)
                }
            }
        }

        active = true
        if autoUnmuteOnHeadphones && connected {
            onAutoMuteChange(false)
        }
    }

    func deactivate() {
        active = false
        onAutoMutePreferenceTriggered = nil
        if let observer = routeObserver {
            NotificationCenter.default.removeObserver(observer)
            routeObserver = nil
        }
        configureAudioSession(active: false)
    }

    func updateAutoUnmutePreference(_ enabled: Bool) {
        autoUnmuteOnHeadphones = enabled
        guard active else { return }
        if enabled && Self.detectHeadphonesConnected() {
            onAutoMutePreferenceTriggered?(false)
        }
    }

    private func handleRouteChange(reasonRaw: UInt?) {
        guard active else { return }
        let nowConnected = Self.detectHeadphonesConnected()
        let reason = reasonRaw.flatMap(AVAudioSession.RouteChangeReason.init(rawValue:))

        if autoUnmuteOnHeadphones {
            if nowConnected && !lastHeadphonesConnected {
                onAutoMutePreferenceTriggered?(false)
            } else if !nowConnected && (lastHeadphonesConnected || reason == .oldDeviceUnavailable) {
                // Re-mute when headphones unplug so desktop audio never plays unexpectedly on speaker.
                onAutoMutePreferenceTriggered?(true)
            }
        }
        lastHeadphonesConnected = nowConnected
    }

    private func configureAudioSession(active: Bool) {
        let session = AVAudioSession.sharedInstance()
        do {
            if active {
                try session.setCategory(.playback, mode: .default, options: [.mixWithOthers])
                try session.setActive(true, options: [])
            } else {
                try session.setActive(false, options: [.notifyOthersOnDeactivation])
            }
        } catch {
            // Audio session configuration can fail gracefully in Simulator or restricted states.
        }
    }

    static func detectHeadphonesConnected() -> Bool {
        let outputs = AVAudioSession.sharedInstance().currentRoute.outputs
        for output in outputs {
            switch output.portType {
            case .headphones, .bluetoothA2DP, .bluetoothHFP, .bluetoothLE, .usbAudio, .headsetMic:
                return true
            default:
                continue
            }
        }
        return false
    }
}

/// Observes system network interface/path transitions via `NWPathMonitor` with 300ms debounce,
/// emitting a monotonic `interfaceEpoch` so Rust `UBRC` / QUIC paths seamlessly migrate.
final class NetworkPathMonitorService {
    private struct PathSignature: Equatable {
        let status: NWPath.Status
        let interfaces: [NWInterface.InterfaceType]
        let isExpensive: Bool
        let isConstrained: Bool
    }

    private let queue = DispatchQueue(label: "com.unbezel.ios.nw-path", qos: .utility)
    private var monitor: NWPathMonitor?
    private var debounceWork: DispatchWorkItem?
    private var baselineEstablished = false
    private var lastSignature: PathSignature?
    private var epoch: UInt64 = 0
    private let onChanged: @Sendable (UInt64) -> Void

    init(onChanged: @escaping @Sendable (UInt64) -> Void) {
        self.onChanged = onChanged
    }

    func start() {
        queue.async { [weak self] in
            guard let self, self.monitor == nil else { return }
            let mon = NWPathMonitor()
            mon.pathUpdateHandler = { [weak self] path in
                self?.handlePathUpdate(path)
            }
            self.monitor = mon
            mon.start(queue: self.queue)
        }
    }

    func stop() {
        queue.async { [weak self] in
            guard let self else { return }
            self.debounceWork?.cancel()
            self.debounceWork = nil
            self.monitor?.cancel()
            self.monitor = nil
        }
    }

    private func handlePathUpdate(_ path: NWPath) {
        let types = path.availableInterfaces.map(\.type)
        let sig = PathSignature(
            status: path.status,
            interfaces: types,
            isExpensive: path.isExpensive,
            isConstrained: path.isConstrained
        )
        if !baselineEstablished {
            baselineEstablished = true
            lastSignature = sig
            return
        }
        guard sig != lastSignature else { return }
        lastSignature = sig

        debounceWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.epoch &+= 1
            let nextEpoch = max(self.epoch, 1)
            let callback = self.onChanged
            DispatchQueue.main.async {
                callback(nextEpoch)
            }
        }
        debounceWork = work
        queue.asyncAfter(deadline: .now() + .milliseconds(300), execute: work)
    }

    deinit {
        debounceWork?.cancel()
        monitor?.cancel()
    }
}

/// Drives ProMotion-capable (up to 120Hz) `CADisplayLink` VBlank reporting into Rust `VsyncPll`
/// via `unbezel_ios_report_vblank(delta_us, period_us)`.
@MainActor
final class ProMotionDisplayLinkDriver: NSObject {
    private var displayLink: CADisplayLink?
    private var onFrameTick: ((CFTimeInterval) -> Void)?

    func start(onTick: ((CFTimeInterval) -> Void)? = nil) {
        self.onFrameTick = onTick
        guard displayLink == nil else { return }
        let link = CADisplayLink(target: self, selector: #selector(handleVBlank(_:)))
        let maxFps = max(Float(UIScreen.main.maximumFramesPerSecond), 60.0)
        let clampedMax = min(max(maxFps, 60.0), 120.0)
        link.preferredFrameRateRange = CAFrameRateRange(
            minimum: 60.0,
            maximum: clampedMax,
            preferred: clampedMax
        )
        link.add(to: .main, forMode: .common)
        displayLink = link
    }

    func stop() {
        displayLink?.invalidate()
        displayLink = nil
        onFrameTick = nil
    }

    @objc private func handleVBlank(_ link: CADisplayLink) {
        let rawPeriod = link.targetTimestamp - link.timestamp
        let fallbackPeriod = 1.0 / Double(max(UIScreen.main.maximumFramesPerSecond, 60))
        let periodSec = (rawPeriod.isFinite && rawPeriod >= 0.004 && rawPeriod <= 0.05)
            ? rawPeriod
            : fallbackPeriod
        let deltaSec = max(link.targetTimestamp - CACurrentMediaTime(), 0.0)
        let deltaUs = UInt64(min(deltaSec, periodSec * 2.0) * 1_000_000.0)
        let periodUs = UInt64(periodSec * 1_000_000.0)
        UnbezelCoreBridge.shared.reportVblank(deltaUs: deltaUs, periodUs: periodUs)
        onFrameTick?(periodSec)
    }

    deinit {
        displayLink?.invalidate()
    }
}
