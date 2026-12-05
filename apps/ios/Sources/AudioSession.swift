import AVFAudio
import Combine
import Foundation

/// A data source on a port, e.g. the front, bottom or back built-in microphone.
struct DataSourceInfo: Identifiable, Equatable, Sendable {
    let id: Int
    let name: String
}

/// Value snapshot of an AVAudioSessionPortDescription.
struct PortInfo: Identifiable, Equatable, Sendable {
    let id: String          // uid
    let name: String
    let type: String        // AVAudioSession.Port raw value, e.g. "USBAudio"
    let dataSources: [DataSourceInfo]
    let selectedDataSourceID: Int?

    init(_ port: AVAudioSessionPortDescription) {
        id = port.uid
        name = port.portName
        type = port.portType.rawValue
        dataSources = (port.dataSources ?? []).map {
            DataSourceInfo(id: $0.dataSourceID.intValue, name: $0.dataSourceName)
        }
        selectedDataSourceID = port.selectedDataSource?.dataSourceID.intValue
    }

    var typeLabel: String { Self.label(forType: type) }

    static func label(forType type: String) -> String {
        switch AVAudioSession.Port(rawValue: type) {
        case .builtInMic: return "Built-in mic"
        case .headsetMic: return "Wired headset mic"
        case .usbAudio: return "USB audio"
        case .lineIn: return "Line in"
        case .builtInSpeaker: return "iPhone speaker"
        case .builtInReceiver: return "iPhone earpiece"
        case .headphones: return "Wired headphones"
        case .lineOut: return "Line out"
        case .bluetoothA2DP: return "Bluetooth (A2DP)"
        case .bluetoothHFP: return "Bluetooth (HFP call mode)"
        // MFi hearing aids report this output type (see OutputPolicy).
        case .bluetoothLE: return "Bluetooth LE / hearing aids"
        case .airPlay: return "AirPlay"
        case .HDMI: return "HDMI"
        case .carAudio: return "CarPlay"
        default: return type
        }
    }
}

// MARK: - Output allowlist (QA S2)

/// Decides whether live passthrough may play to the current outputs.
///
/// An allowlist: only devices worn in or on the ears are accepted, everything
/// else is refused. Evaluate it against the LIVE route
/// (`AudioSession.liveOutputs()`) at the moment of enabling, never against
/// cached route info.
///
/// Hearing aids: MFi ("Made for iPhone") hearing aids appear as an output port
/// of type `.bluetoothLE` ("BluetoothLE"); there is no separate hearing-aid port
/// type. `.bluetoothLE` is therefore accepted after the one-time confirmation
/// (an LE speaker would also use it). Unverified on a device (QA S4).
enum OutputPolicy {
    enum Verdict: Equatable {
        case allowed
        /// Bluetooth / USB ports not yet confirmed as worn on the ears.
        case needsConfirmation([PortInfo])
        case refused(String)
    }

    private enum PortClass {
        case worn                 // wired headphones / headset
        case confirmFirst         // could be headphones, hearing aids or a speaker
        case refused(String)
    }

    static let confirmationQuestion =
        "Is this a headphone or hearing device worn in or on your ears? Speakers will cause loud feedback."

    static func evaluate(outputs: [PortInfo], confirmedUIDs: Set<String>) -> Verdict {
        guard !outputs.isEmpty else {
            return .refused("There is no audio output right now. Connect headphones or hearing aids.")
        }
        var unconfirmed: [PortInfo] = []
        for port in outputs {
            switch classify(port.type) {
            case .worn:
                continue
            case .confirmFirst:
                if !confirmedUIDs.contains(port.id) { unconfirmed.append(port) }
            case .refused(let why):
                return .refused("Passthrough can't play to \(port.name): \(why) Connect wired headphones, Bluetooth headphones or hearing aids.")
            }
        }
        return unconfirmed.isEmpty ? .allowed : .needsConfirmation(unconfirmed)
    }

    private static func classify(_ type: String) -> PortClass {
        switch AVAudioSession.Port(rawValue: type) {
        case .headphones:
            // Wired headphones, and the output half of a wired headset (.headsetMic).
            return .worn
        case .bluetoothA2DP, .bluetoothLE, .bluetoothHFP, .usbAudio:
            return .confirmFirst
        case .builtInSpeaker:
            return .refused("it is the iPhone's loudspeaker. The microphone would pick it up and howl.")
        case .builtInReceiver:
            return .refused("it is the iPhone's earpiece, right next to the microphone, so it would howl.")
        case .airPlay:
            return .refused("AirPlay plays on another device, usually a speaker, with a long delay.")
        case .carAudio:
            return .refused("CarPlay plays through the car's speakers.")
        case .HDMI:
            return .refused("HDMI plays through a TV or monitor.")
        case .lineOut:
            return .refused("line out usually feeds an amplifier or speakers.")
        default:
            return .refused("it is not a known headphone or hearing device (port type \(type)).")
        }
    }
}

// MARK: - Route changes (QA S1, S3)

/// The identity of a route: the port UIDs on each side, sorted.
struct RouteIDs: Equatable, Sendable {
    var inputs: [String]
    var outputs: [String]

    init(_ route: AVAudioSessionRouteDescription) {
        inputs = route.inputs.map(\.uid).sorted()
        outputs = route.outputs.map(\.uid).sorted()
    }
}

/// A route-change notification, classified.
struct RouteChange: Sendable {
    let reason: AVAudioSession.RouteChangeReason
    let inputsChanged: Bool
    let outputsChanged: Bool

    init(reason: AVAudioSession.RouteChangeReason, previous: RouteIDs?, current: RouteIDs) {
        self.reason = reason
        // Unknown previous route: assume everything changed (the safe side).
        inputsChanged = previous.map { $0.inputs != current.inputs } ?? true
        outputsChanged = previous.map { $0.outputs != current.outputs } ?? true
    }

    /// A device came or went, the output was overridden, or the ports really
    /// changed. The app's own category / preference changes (reasons
    /// .categoryChange, .routeConfigurationChange, ... with the same ports) are
    /// not relevant, so they never cancel a latency test or switch passthrough off.
    var isRelevant: Bool {
        switch reason {
        case .newDeviceAvailable, .oldDeviceUnavailable, .override:
            return true
        default:
            return inputsChanged || outputsChanged
        }
    }

    static func from(_ note: Notification, current: RouteIDs) -> RouteChange {
        let raw = note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt ?? 0
        let reason = AVAudioSession.RouteChangeReason(rawValue: raw) ?? .unknown
        let previous = (note.userInfo?[AVAudioSessionRouteChangePreviousRouteKey] as? AVAudioSessionRouteDescription)
            .map(RouteIDs.init)
        return RouteChange(reason: reason, previous: previous, current: current)
    }
}

/// QA S1: switches passthrough off the moment a relevant route change is posted,
/// on the posting thread (`queue: nil`), without waiting for the main thread.
/// Otherwise amplified audio plays on whatever iOS falls back to (earpiece or
/// speaker) until the main queue gets round to the notification.
///
/// Runs on an arbitrary AVAudioSession thread, so it reaches the engine only
/// through `EngineHandle.withEngine` (see that type for why this cannot use a
/// freed engine), touches nothing on the main actor, and calls nothing but the
/// wait-free hc_set_passthrough_enabled. The main-thread observer in
/// AudioSession then does the rest (UI, latency test, rebuild, gain reset).
/// Relevance is judged from the notification's own previous route, so the app's
/// own session changes are ignored here too (QA S3).
enum RouteLossGuard {
    static func install(handle: EngineHandle) -> NSObjectProtocol {
        NotificationCenter.default.addObserver(
            forName: AVAudioSession.routeChangeNotification, object: nil, queue: nil
        ) { note in
            let current = RouteIDs(AVAudioSession.sharedInstance().currentRoute)
            guard RouteChange.from(note, current: current).isRelevant else { return }
            let reached = handle.withEngine { engine in
                hc_set_passthrough_enabled(engine, false)
            }
            if reached { handle.noteRouteGuardFired() }
        }
    }
}

// MARK: - Session

/// What the session actually granted, read back after activation.
struct SessionInfo: Equatable, Sendable {
    var isActive = false
    var sampleRate: Double = 0
    var ioBufferDuration: TimeInterval = 0
    var inputLatency: TimeInterval = 0
    var outputLatency: TimeInterval = 0
    var inputChannels = 0
    var outputChannels = 0
    var maxInputChannels = 0
    var inputs: [PortInfo] = []
    var outputs: [PortInfo] = []
    var availableInputs: [PortInfo] = []
    var preferredInputUID: String?

    /// Actual IO buffer in frames, as granted (not as requested).
    var bufferFrames: Int { Int((ioBufferDuration * sampleRate).rounded()) }

    /// True while sound would come out of the phone itself. Display only: the
    /// passthrough decision uses OutputPolicy on the live route.
    var outputIsBuiltInSpeakerOrReceiver: Bool {
        outputs.contains {
            $0.type == AVAudioSession.Port.builtInSpeaker.rawValue
                || $0.type == AVAudioSession.Port.builtInReceiver.rawValue
        }
    }

    var inputSummary: String { Self.summary(inputs, empty: "no input") }
    var outputSummary: String { Self.summary(outputs, empty: "no output") }

    private static func summary(_ ports: [PortInfo], empty: String) -> String {
        ports.isEmpty ? empty : ports.map { "\($0.name) (\($0.typeLabel))" }.joined(separator: " + ")
    }
}

enum SessionEvent {
    case routeChanged(RouteChange)
    case interruptionBegan
    case interruptionEnded(shouldResume: Bool)
    case mediaServicesReset
}

/// Wraps AVAudioSession: low-latency configuration, input selection, read-back of
/// the granted format, and route / interruption / reset notifications.
@MainActor
final class AudioSession: ObservableObject {
    @Published private(set) var info = SessionInfo()

    /// Called on the main actor after `info` has been refreshed for the event.
    var onEvent: (@MainActor (SessionEvent) -> Void)?

    private let session = AVAudioSession.sharedInstance()
    private var active = false
    // Block observers; this object lives as long as the app, so they are never removed.
    private var observers: [NSObjectProtocol] = []
    /// The route as of the last route-change notification (or activation), to
    /// tell real port changes from the app's own configuration changes (QA S3).
    private var lastRoute: RouteIDs?
    /// Buffer request in frames, and the sample rate its duration was computed
    /// for. Re-applied when the actual rate differs (QA S8).
    private var requestedBufferFrames = 128
    private var bufferRequestRate: Double = 0

    static let preferredSampleRate: Double = 48_000

    init() {
        observeNotifications()
    }

    /// Category and preferences. Safe to call again (e.g. after a media-services reset).
    ///
    /// - `.measurement` turns off the system's input processing (AGC, EQ, noise
    ///   reduction) and its added latency.
    /// - `.allowBluetoothA2DP` keeps Bluetooth output in high-quality stereo.
    ///   `.allowBluetooth` (HFP) is deliberately NOT set: it would switch Bluetooth
    ///   headphones to mono call quality and make the headset mic the input.
    /// - `.defaultToSpeaker` is deliberately NOT set: with nothing plugged in,
    ///   output goes to the quiet earpiece, not the loudspeaker.
    func configure(bufferFrames: Int) throws {
        try session.setCategory(.playAndRecord, mode: .measurement, options: [.allowBluetoothA2DP])
        try session.setPreferredSampleRate(Self.preferredSampleRate)
        try setPreferredBuffer(frames: bufferFrames)
    }

    func activate() throws {
        try session.setActive(true)
        active = true
        applyPreferredInputChannels()
        // The duration requested before activation assumed the preferred rate;
        // the route may run at another one (QA S8).
        reapplyBufferIfRateChanged()
        lastRoute = RouteIDs(session.currentRoute)
        refresh()
    }

    func deactivate() {
        try? session.setActive(false, options: .notifyOthersOnDeactivation)
        active = false
        refresh()
    }

    /// Requests an IO buffer of `frames`. The duration is computed from the
    /// session's actual sample rate once active, else from the preferred rate
    /// (before activation `session.sampleRate` may describe a stale route);
    /// `activate()` and route changes recompute it if the rate turns out
    /// different. iOS treats this as a hint; read `info.bufferFrames` for what
    /// was granted.
    func setPreferredBuffer(frames: Int) throws {
        requestedBufferFrames = frames
        let rate = active && session.sampleRate > 0 ? session.sampleRate : Self.preferredSampleRate
        try session.setPreferredIOBufferDuration(Double(frames) / rate)
        bufferRequestRate = rate
        refresh()
    }

    private func reapplyBufferIfRateChanged() {
        let rate = session.sampleRate
        guard active, rate > 0, abs(rate - bufferRequestRate) > 0.5 else { return }
        try? setPreferredBuffer(frames: requestedBufferFrames)
    }

    /// Chooses an input port by uid, or nil for the system default.
    func selectInput(uid: String?) throws {
        let port = uid.flatMap { uid in session.availableInputs?.first { $0.uid == uid } }
        try session.setPreferredInput(port)
        applyPreferredInputChannels()
        refresh()
    }

    /// Chooses a data source (e.g. front / bottom / back mic) on an input port.
    func selectDataSource(portUID: String, dataSourceID: Int) throws {
        guard let port = session.availableInputs?.first(where: { $0.uid == portUID }),
              let source = port.dataSources?.first(where: { $0.dataSourceID.intValue == dataSourceID })
        else { return }
        try port.setPreferredDataSource(source)
        refresh()
    }

    /// Forces the loudspeaker instead of the earpiece. Only used for a phone-only
    /// latency loopback; iOS clears it on the next route change. OutputPolicy
    /// always refuses passthrough to the speaker, override or not.
    func setSpeakerOverride(_ on: Bool) throws {
        try session.overrideOutputAudioPort(on ? .speaker : .none)
        refresh()
    }

    /// The outputs of the route as it is right now (not the cached `info`).
    func liveOutputs() -> [PortInfo] {
        session.currentRoute.outputs.map(PortInfo.init)
    }

    /// Re-reads everything the session reports and publishes it.
    func refresh() {
        let route = session.currentRoute
        var next = SessionInfo()
        next.isActive = active
        next.sampleRate = session.sampleRate
        next.ioBufferDuration = session.ioBufferDuration
        next.inputLatency = session.inputLatency
        next.outputLatency = session.outputLatency
        next.inputChannels = session.isInputAvailable ? session.inputNumberOfChannels : 0
        next.outputChannels = session.outputNumberOfChannels
        next.maxInputChannels = session.isInputAvailable ? session.maximumInputNumberOfChannels : 0
        next.inputs = route.inputs.map(PortInfo.init)
        next.outputs = route.outputs.map(PortInfo.init)
        next.availableInputs = (session.availableInputs ?? []).map(PortInfo.init)
        next.preferredInputUID = session.preferredInput?.uid
        if next != info { info = next }
    }

    /// iOS often gives a multi-channel input (e.g. a two-transmitter USB lav
    /// receiver) only one channel unless asked. Ask for all of them, capped at
    /// what the engine supports. Only called when the value would change, so the
    /// route-configuration notification it may cause cannot loop.
    private func applyPreferredInputChannels() {
        guard session.isInputAvailable else { return }
        let wanted = min(session.maximumInputNumberOfChannels, Int(HC_MAX_CHANNELS))
        guard wanted >= 1, session.inputNumberOfChannels != wanted else { return }
        try? session.setPreferredInputNumberOfChannels(wanted)
    }

    // MARK: - Notifications

    private func observeNotifications() {
        let center = NotificationCenter.default

        // The synchronous safety observer is RouteLossGuard (installed by AppModel);
        // this one does the main-thread follow-up.
        observers.append(center.addObserver(
            forName: AVAudioSession.routeChangeNotification, object: nil, queue: .main
        ) { [weak self] note in
            let raw = note.userInfo?[AVAudioSessionRouteChangeReasonKey] as? UInt ?? 0
            let reason = AVAudioSession.RouteChangeReason(rawValue: raw) ?? .unknown
            MainActor.assumeIsolated {
                guard let self else { return }
                // A new device may offer more input channels; ask for them before
                // the app rebuilds its audio unit with the new format.
                self.applyPreferredInputChannels()
                self.reapplyBufferIfRateChanged()
                self.refresh()
                let current = RouteIDs(self.session.currentRoute)
                let change = RouteChange(reason: reason, previous: self.lastRoute, current: current)
                self.lastRoute = current
                self.onEvent?(.routeChanged(change))
            }
        })

        observers.append(center.addObserver(
            forName: AVAudioSession.interruptionNotification, object: nil, queue: .main
        ) { [weak self] note in
            let typeRaw = note.userInfo?[AVAudioSessionInterruptionTypeKey] as? UInt ?? 0
            let optionsRaw = note.userInfo?[AVAudioSessionInterruptionOptionKey] as? UInt ?? 0
            let type = AVAudioSession.InterruptionType(rawValue: typeRaw)
            let shouldResume = AVAudioSession.InterruptionOptions(rawValue: optionsRaw).contains(.shouldResume)
            MainActor.assumeIsolated {
                guard let self else { return }
                self.refresh()
                switch type {
                case .began: self.onEvent?(.interruptionBegan)
                case .ended: self.onEvent?(.interruptionEnded(shouldResume: shouldResume))
                default: break
                }
            }
        })

        observers.append(center.addObserver(
            forName: AVAudioSession.mediaServicesWereResetNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                // All audio objects are now invalid; the app rebuilds from scratch.
                self.active = false
                self.lastRoute = nil
                self.bufferRequestRate = 0
                self.info = SessionInfo()
                self.onEvent?(.mediaServicesReset)
            }
        })
    }
}
