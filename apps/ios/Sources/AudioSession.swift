import AVFAudio
import Combine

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
        case .bluetoothLE: return "Bluetooth LE"
        case .airPlay: return "AirPlay"
        case .HDMI: return "HDMI"
        case .carAudio: return "CarPlay"
        default: return type
        }
    }
}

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

    /// True while sound would come out of the phone itself, where the microphone
    /// would pick it up again (acoustic feedback).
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
    case routeChanged(AVAudioSession.RouteChangeReason)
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
        refresh()
    }

    func deactivate() {
        try? session.setActive(false, options: .notifyOthersOnDeactivation)
        active = false
        refresh()
    }

    /// Requests an IO buffer of `frames` at the current (or preferred) sample rate.
    /// iOS treats this as a hint; read `info.bufferFrames` for what was granted.
    func setPreferredBuffer(frames: Int) throws {
        let rate = session.sampleRate > 0 ? session.sampleRate : Self.preferredSampleRate
        try session.setPreferredIOBufferDuration(Double(frames) / rate)
        refresh()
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
    /// latency loopback; iOS clears it on the next route change.
    func setSpeakerOverride(_ on: Bool) throws {
        try session.overrideOutputAudioPort(on ? .speaker : .none)
        refresh()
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
                self.refresh()
                self.onEvent?(.routeChanged(reason))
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
                self.info = SessionInfo()
                self.onEvent?(.mediaServicesReset)
            }
        })
    }
}
