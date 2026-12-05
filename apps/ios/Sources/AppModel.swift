import AVFAudio
import Combine
import Foundation

struct ChannelControl: Identifiable, Equatable {
    let id: Int          // 0-based input channel
    var gainDb: Float = 0
    var muted = false
}

struct ChannelMeter: Equatable {
    var peakDb: Float = AppModel.floorDb
    var rmsDb: Float = AppModel.floorDb
}

/// One latency measurement, with the route and session it was taken on.
struct LatencyRecord: Identifiable, Equatable {
    enum Status: String { case done, noSignal = "no-signal", timeout }

    let id = UUID()
    let timestamp: Date
    let batch: Int
    let run: Int            // 1-based within the batch
    let runsInBatch: Int
    let inputName: String
    let inputType: String
    let outputName: String
    let outputType: String
    let inputChannel: Int   // 0-based
    let sampleRate: Double
    let bufferFrames: Int
    let osInputLatencyMs: Double
    let osOutputLatencyMs: Double
    /// Peak level of the test signal sent to the output (it bypasses master gain).
    let levelDbfs: Float
    let status: Status
    let delayMs: Double?
    let confidence: Float?
    let recordedPeakDb: Float?

    var osTotalMs: Double { osInputLatencyMs + osOutputLatencyMs }
    var bufferMs: Double { sampleRate > 0 ? Double(bufferFrames) / sampleRate * 1000 : 0 }
    /// The header says confidence below ~8 is unreliable.
    var isReliable: Bool { status == .done && (confidence ?? 0) >= AppModel.minConfidence }
}

struct BatchSummary: Equatable {
    let runs: Int
    let reliable: Int
    let medianMs: Double?
    let minMs: Double?
    let maxMs: Double?
    var spreadMs: Double? { minMs.flatMap { lo in maxMs.map { $0 - lo } } }
}

enum LatencyPhase: Equatable {
    case idle
    case running(run: Int, of: Int, levelDbfs: Float)
}

/// Bluetooth / USB outputs waiting for the user to confirm they are worn on the
/// ears (QA S2).
struct EarDeviceConfirmation: Identifiable, Equatable {
    let id = UUID()
    let ports: [PortInfo]
    var names: String { ports.map { "\($0.name) (\($0.typeLabel))" }.joined(separator: ", ") }
}

/// App state and the control side of the audio pipeline. Everything that talks
/// to the Rust engine runs here, on the main actor, except the render callback
/// (AudioIO) and the synchronous route guard (RouteLossGuard, through
/// EngineHandle).
///
/// Passthrough has a single source of truth: the engine. `passthroughOn` mirrors
/// `HcMeters.passthrough_enabled` from the meter poll, because the engine turns
/// passthrough off by itself (latency test, feedback guard, oversize block) and
/// the route guard turns it off from another thread. The app only ever turns it
/// ON in `setPassthrough(true)`, i.e. from a user tap.
@MainActor
final class AppModel: ObservableObject {
    nonisolated static let floorDb: Float = -90
    nonisolated static let minConfidence: Float = 8
    nonisolated static let bufferChoices = [64, 128, 256, 512]
    nonisolated static let engineDefaultMasterGainDb: Float = -20  // hearing.h initial state

    // Latency test level (QA M4): the chirp bypasses master gain, so start quiet.
    nonisolated static let latencyStartLevelDbfs: Float = -36
    nonisolated static let latencyMaxLevelDbfs: Float = -12
    nonisolated static let latencyLevelStepDb: Float = 6

    // Feedback guard defaults and ranges (hearing.h).
    nonisolated static let feedbackDefaultThresholdDb: Float = 12
    nonisolated static let feedbackDefaultHoldMs: Float = 250
    nonisolated static let feedbackThresholdRange: ClosedRange<Float> = 3...40
    nonisolated static let feedbackHoldRange: ClosedRange<Float> = 20...2000

    private static let confirmedDevicesKey = "confirmedEarDeviceUIDs"

    let session = AudioSession()
    private let io = AudioIO()

    // Status
    @Published private(set) var isRunning = false
    @Published private(set) var errorMessage: String?
    @Published private(set) var diagnostics = AudioIO.Diagnostics()
    @Published private(set) var bufferFrames = 128

    // Controls
    /// Mirrors the engine (HcMeters.passthrough_enabled), see the type comment.
    @Published private(set) var passthroughOn = false
    /// Why passthrough is off or was refused, in plain words.
    @Published private(set) var passthroughNotice: String?
    @Published private(set) var pendingConfirmation: EarDeviceConfirmation?
    @Published private(set) var channels: [ChannelControl] = []
    @Published private(set) var masterGainDb = AppModel.engineDefaultMasterGainDb
    /// Shown after master gain was reset because the output device changed (QA S5).
    @Published private(set) var gainNotice: String?

    // Safety
    @Published private(set) var feedbackGuardEnabled = true
    @Published private(set) var feedbackThresholdDb = AppModel.feedbackDefaultThresholdDb
    @Published private(set) var feedbackHoldMs = AppModel.feedbackDefaultHoldMs
    /// Feedback-guard trips since launch, summed over engine rebuilds.
    @Published private(set) var feedbackTrips = 0
    @Published private(set) var confirmedDeviceCount = 0

    // Meters
    @Published private(set) var inputMeters: [ChannelMeter] = []
    @Published private(set) var outputPeakDb = AppModel.floorDb
    @Published private(set) var limiterReductionDb: Float = 0

    // Latency test
    @Published var latencyChannel = 0
    @Published var latencyWindowMs: Float = 1000
    @Published private(set) var latencyPhase = LatencyPhase.idle
    @Published private(set) var latencyNotice: String?
    @Published private(set) var lastResult: LatencyRecord?
    @Published private(set) var lastBatch: BatchSummary?
    @Published private(set) var log: [LatencyRecord] = []

    let coreVersion: String

    private var meterTask: Task<Void, Never>?
    private var latencyTask: Task<Void, Never>?
    private var batchCounter = 0
    private var wasRunningBeforeInterruption = false
    private var sessionChangeForwarder: AnyCancellable?
    private var routeGuardObserver: NSObjectProtocol?

    /// Passthrough state as last read from the engine (not the optimistic value
    /// set by a tap), to detect the engine switching it off.
    private var enginePassthroughSeen = false
    /// HcMeters.feedback_trips last seen for the current engine (reset on rebuild).
    private var engineTripsSeen: UInt32 = 0
    private var routeGuardSeen: UInt64 = 0
    /// Output port UIDs of the last known route, to reset gain when they change.
    private var lastOutputUIDs: [String]?
    private var confirmedUIDs: Set<String>

    private static let feedbackNotice =
        "Turned off: feedback detected. Sound from the earbud or hearing aid was getting back into the microphone. Check the fit or lower the gain before turning it on again."
    private static let routeNotice =
        "Turned off: the audio device changed. Check the volume, then turn it on again."
    private static let engineNotice =
        "Turned off by the audio engine after an audio glitch (an oversized audio block). Turn it on again when ready."

    init() {
        coreVersion = String(cString: hc_version())
        confirmedUIDs = Set(UserDefaults.standard.stringArray(forKey: Self.confirmedDevicesKey) ?? [])
        confirmedDeviceCount = confirmedUIDs.count
        // Re-render views that read session.info when it changes.
        sessionChangeForwarder = session.objectWillChange.sink { [weak self] _ in
            self?.objectWillChange.send()
        }
        session.onEvent = { [weak self] event in self?.handle(event) }
        // QA S1: switch passthrough off synchronously on the notification's own
        // thread when the route changes. Lives as long as the app.
        routeGuardObserver = RouteLossGuard.install(handle: io.engineHandle)
        routeGuardSeen = io.engineHandle.routeGuardFired
    }

    var latencyRunning: Bool { latencyPhase != .idle }

    /// Display only: what OutputPolicy says about the cached route. The decision
    /// itself is taken on the live route in setPassthrough.
    var outputVerdict: OutputPolicy.Verdict {
        OutputPolicy.evaluate(outputs: session.info.outputs, confirmedUIDs: confirmedUIDs)
    }

    // MARK: - Start / stop

    func start() async {
        guard !isRunning else { return }
        errorMessage = nil

        guard await AVAudioApplication.requestRecordPermission() else {
            errorMessage = "Microphone access is off. Turn it on in Settings > Privacy & Security > Microphone."
            return
        }
        do {
            try session.configure(bufferFrames: bufferFrames)
            try session.activate()
            // The output may have changed while audio was stopped (QA S5).
            checkOutputDevice()
            try buildAudio()
            isRunning = true
            startMeterPolling()
        } catch {
            io.stop()
            session.deactivate()
            errorMessage = "Could not start audio: \(error)"
        }
    }

    func stop() {
        cancelLatencyTest()
        switchPassthroughOff(because: nil)
        pendingConfirmation = nil
        stopMeterPolling()
        io.stop()
        session.deactivate()
        isRunning = false
        resetMeters()
    }

    /// (Re)creates the engine and audio unit for the session's actual format,
    /// then re-applies the user's settings. Passthrough is off in a fresh engine.
    private func buildAudio() throws {
        let info = session.info
        passthroughOn = false
        enginePassthroughSeen = false
        engineTripsSeen = 0
        try io.start(format: .init(
            sampleRate: info.sampleRate,
            inChannels: info.inputChannels,
            outChannels: info.outputChannels))
        let inChannels = io.format?.inChannels ?? 0
        resizeChannels(to: inChannels)
        if latencyChannel >= max(inChannels, 1) { latencyChannel = 0 }
        applyAllControls()
    }

    private var desiredFormat: AudioIO.Format {
        let maxChannels = Int(HC_MAX_CHANNELS)
        let info = session.info
        return .init(
            sampleRate: info.sampleRate,
            inChannels: min(max(info.inputChannels, 0), maxChannels),
            outChannels: min(max(info.outputChannels, 1), maxChannels))
    }

    // MARK: - Session events

    private func handle(_ event: SessionEvent) {
        switch event {
        case .routeChanged(let change):
            guard change.isRelevant else {
                // The app's own category / preference change (QA S3): no device
                // came or went, so a running test and passthrough are left alone.
                // Only rebuild if the format really changed under us.
                if isRunning, io.format != nil, io.format != desiredFormat {
                    cancelLatencyTest(notice: "Latency test cancelled: the audio format changed.")
                    switchPassthroughOff(because: "Turned off: the audio format changed. Turn it on again when ready.")
                    rebuildAudio()
                }
                return
            }
            // A device came or went (RouteLossGuard has already switched
            // passthrough off on the notification's thread).
            pendingConfirmation = nil
            cancelLatencyTest(notice: "Latency test cancelled: the audio device changed.")
            switchPassthroughOff(because: Self.routeNotice)
            checkOutputDevice()
            guard isRunning else { return }
            if io.format != desiredFormat { rebuildAudio() }

        case .interruptionBegan:
            // iOS has already stopped our unit.
            wasRunningBeforeInterruption = isRunning
            cancelLatencyTest(notice: "Latency test cancelled: audio was interrupted.")
            switchPassthroughOff(because: "Turned off: audio was interrupted (for example by a call).")

        case .interruptionEnded(let shouldResume):
            guard wasRunningBeforeInterruption else { return }
            wasRunningBeforeInterruption = false
            guard shouldResume else {
                failAudio("Audio was interrupted. Press Start to resume.")
                return
            }
            do {
                try session.activate()
                checkOutputDevice()
                if io.format == desiredFormat {
                    try io.resume()
                } else {
                    try buildAudio()
                }
            } catch {
                failAudio("Could not resume after the interruption: \(error)")
            }

        case .mediaServicesReset:
            // Every audio object is dead. Tear down and rebuild from scratch.
            let wasRunning = isRunning
            cancelLatencyTest()
            switchPassthroughOff(because: wasRunning ? "Turned off: the system audio service restarted." : nil)
            pendingConfirmation = nil
            io.stop()
            isRunning = false
            stopMeterPolling()
            resetMeters()
            if wasRunning {
                Task { await self.start() }
            }
        }
    }

    private func rebuildAudio() {
        do {
            try buildAudio()
        } catch {
            failAudio("Could not rebuild audio for the new route: \(error)")
        }
    }

    private func failAudio(_ message: String) {
        stop()
        errorMessage = message
    }

    /// QA S5: when the output port changes, master gain goes back to the default.
    /// Returns true if it was reset.
    @discardableResult
    private func checkOutputDevice(_ outputs: [PortInfo]? = nil) -> Bool {
        let uids = (outputs ?? session.info.outputs).map(\.id).sorted()
        defer { lastOutputUIDs = uids }
        guard let last = lastOutputUIDs, last != uids,
              masterGainDb != Self.engineDefaultMasterGainDb else { return false }
        setMasterGain(db: Self.engineDefaultMasterGainDb)
        gainNotice = String(format: "The output device changed, so master gain was reset to %.0f dB. Raise it slowly.",
                            Self.engineDefaultMasterGainDb)
        return true
    }

    // MARK: - Passthrough

    /// The only place passthrough is turned on: a user tap (or the user's answer
    /// to the ear-device question). Everything is checked against the live route.
    func setPassthrough(_ on: Bool) {
        guard on else {
            switchPassthroughOff(because: nil)
            passthroughNotice = nil
            return
        }
        guard isRunning, let engine = io.engine else {
            passthroughNotice = "Start audio first."
            return
        }
        guard !latencyRunning else {
            passthroughNotice = "Passthrough stays off during the latency test."
            return
        }
        let outputs = session.liveOutputs()
        // A route change may not have been handled yet (its main-queue
        // notification can be queued behind this tap): never enable at a gain
        // set for another device.
        if checkOutputDevice(outputs) {
            passthroughNotice = "The output device changed and master gain was reset. Check it, then turn passthrough on again."
            return
        }
        switch OutputPolicy.evaluate(outputs: outputs, confirmedUIDs: confirmedUIDs) {
        case .refused(let why):
            passthroughNotice = why
            return
        case .needsConfirmation(let ports):
            pendingConfirmation = EarDeviceConfirmation(ports: ports)
            return
        case .allowed:
            break
        }
        hc_set_passthrough_enabled(engine, true)
        // Optimistic; the next meter poll (<= 50 ms) reads the engine's state.
        passthroughOn = true
        passthroughNotice = nil
        gainNotice = nil
    }

    /// The user answered yes for the ports named in the question: remember them
    /// and try again. setPassthrough re-checks the live route, so a route that
    /// changed while the question was open is judged afresh. (No check against
    /// `pendingConfirmation`: SwiftUI may clear it via the alert's binding
    /// before or after running the button action.)
    func confirmEarDevice(_ confirmation: EarDeviceConfirmation) {
        pendingConfirmation = nil
        confirmedUIDs.formUnion(confirmation.ports.map(\.id))
        saveConfirmedDevices()
        setPassthrough(true)
    }

    func declineEarDevice() {
        pendingConfirmation = nil
        passthroughNotice = "Passthrough stays off. It only plays to headphones or hearing devices worn on your ears."
    }

    /// The question went away without an answer.
    func dismissEarDeviceQuestion() {
        pendingConfirmation = nil
    }

    func forgetConfirmedDevices() {
        confirmedUIDs.removeAll()
        saveConfirmedDevices()
    }

    private func saveConfirmedDevices() {
        UserDefaults.standard.set(confirmedUIDs.sorted(), forKey: Self.confirmedDevicesKey)
        confirmedDeviceCount = confirmedUIDs.count
    }

    /// Turns passthrough off (if there is an engine) and, if it was on, explains why.
    private func switchPassthroughOff(because notice: String?) {
        if let engine = io.engine { hc_set_passthrough_enabled(engine, false) }
        if passthroughOn || enginePassthroughSeen, let notice { passthroughNotice = notice }
        passthroughOn = false
        // Already explained: the meter poll must not explain it again.
        enginePassthroughSeen = false
    }

    // MARK: - Other controls

    func setBufferFrames(_ frames: Int) {
        bufferFrames = frames
        do {
            try session.setPreferredBuffer(frames: frames)
        } catch {
            errorMessage = "Could not request a \(frames)-frame buffer: \(error)"
        }
    }

    func selectInput(uid: String?) {
        do {
            try session.selectInput(uid: uid)
        } catch {
            errorMessage = "Could not select that input: \(error)"
        }
    }

    func selectDataSource(portUID: String, dataSourceID: Int) {
        do {
            try session.selectDataSource(portUID: portUID, dataSourceID: dataSourceID)
        } catch {
            errorMessage = "Could not select that microphone: \(error)"
        }
    }

    /// Phone-only latency test. Never permits passthrough: OutputPolicy refuses
    /// the speaker, and passthrough is switched off before the override.
    func setSpeakerOverride(_ on: Bool) {
        if on { switchPassthroughOff(because: "Turned off: sound is going to the iPhone's loudspeaker.") }
        do {
            try session.setSpeakerOverride(on)
        } catch {
            errorMessage = "Could not switch to the speaker: \(error)"
        }
    }

    var speakerOverrideActive: Bool {
        session.info.outputs.contains { $0.type == AVAudioSession.Port.builtInSpeaker.rawValue }
    }

    func setGain(channel: Int, db: Float) {
        guard channels.indices.contains(channel) else { return }
        channels[channel].gainDb = db
        if let engine = io.engine { hc_set_input_gain_db(engine, UInt32(channel), db) }
    }

    func setMuted(channel: Int, muted: Bool) {
        guard channels.indices.contains(channel) else { return }
        channels[channel].muted = muted
        if let engine = io.engine { hc_set_input_muted(engine, UInt32(channel), muted) }
    }

    func setMasterGain(db: Float) {
        masterGainDb = db
        if let engine = io.engine { hc_set_master_gain_db(engine, db) }
    }

    func setFeedbackGuard(enabled: Bool) {
        feedbackGuardEnabled = enabled
        applyFeedbackGuard()
    }

    func setFeedbackThreshold(db: Float) {
        feedbackThresholdDb = min(max(db, Self.feedbackThresholdRange.lowerBound), Self.feedbackThresholdRange.upperBound)
        applyFeedbackGuard()
    }

    func setFeedbackHold(ms: Float) {
        feedbackHoldMs = min(max(ms, Self.feedbackHoldRange.lowerBound), Self.feedbackHoldRange.upperBound)
        applyFeedbackGuard()
    }

    func resetFeedbackGuardSettings() {
        feedbackThresholdDb = Self.feedbackDefaultThresholdDb
        feedbackHoldMs = Self.feedbackDefaultHoldMs
        applyFeedbackGuard()
    }

    private func applyFeedbackGuard() {
        guard let engine = io.engine else { return }
        hc_set_feedback_guard(engine, feedbackGuardEnabled, feedbackThresholdDb, feedbackHoldMs)
    }

    private func applyAllControls() {
        guard let engine = io.engine else { return }
        hc_set_passthrough_enabled(engine, false)
        for channel in channels {
            hc_set_input_gain_db(engine, UInt32(channel.id), channel.gainDb)
            hc_set_input_muted(engine, UInt32(channel.id), channel.muted)
        }
        hc_set_master_gain_db(engine, masterGainDb)
        applyFeedbackGuard()
    }

    /// Keeps existing per-channel settings when the channel count changes.
    private func resizeChannels(to count: Int) {
        channels = (0..<count).map { index in
            channels.indices.contains(index) ? channels[index] : ChannelControl(id: index)
        }
        inputMeters = Array(repeating: ChannelMeter(), count: count)
    }

    // MARK: - Meters (~20 Hz)

    private func startMeterPolling() {
        stopMeterPolling()
        meterTask = Task { [weak self] in
            while !Task.isCancelled {
                self?.pollMeters()
                try? await Task.sleep(nanoseconds: 50_000_000)
            }
        }
    }

    private func stopMeterPolling() {
        meterTask?.cancel()
        meterTask = nil
    }

    private func pollMeters() {
        guard let engine = io.engine else { return }
        var meters = HcMeters()
        hc_get_meters(engine, &meters)
        let peaks = Self.floats(meters.input_peak)
        let rms = Self.floats(meters.input_rms)
        inputMeters = (0..<channels.count).map {
            ChannelMeter(peakDb: Self.db(peaks[$0]), rmsDb: Self.db(rms[$0]))
        }
        outputPeakDb = Self.db(meters.output_peak)
        limiterReductionDb = meters.limiter_reduction_db
        diagnostics = io.diagnostics()
        updatePassthroughState(engineOn: meters.passthrough_enabled != 0, engineTrips: meters.feedback_trips)
    }

    /// Mirrors the engine's passthrough flag and explains a switch-off the app
    /// did not do itself.
    private func updatePassthroughState(engineOn: Bool, engineTrips: UInt32) {
        let newTrips = engineTrips &- engineTripsSeen
        engineTripsSeen = engineTrips
        let guardCount = io.engineHandle.routeGuardFired
        let routeGuardFired = guardCount != routeGuardSeen
        routeGuardSeen = guardCount

        if newTrips > 0 {
            feedbackTrips += Int(newTrips)
            passthroughNotice = Self.feedbackNotice
        } else if enginePassthroughSeen && !engineOn {
            passthroughNotice = routeGuardFired ? Self.routeNotice : Self.engineNotice
        }
        enginePassthroughSeen = engineOn
        passthroughOn = engineOn
    }

    private func resetMeters() {
        inputMeters = inputMeters.map { _ in ChannelMeter() }
        outputPeakDb = Self.floorDb
        limiterReductionDb = 0
        diagnostics = AudioIO.Diagnostics()
    }

    /// Converts a fixed-size C array (imported as a tuple) to [Float].
    private static func floats<T>(_ tuple: T) -> [Float] {
        withUnsafeBytes(of: tuple) { Array($0.bindMemory(to: Float.self)) }
    }

    nonisolated static func db(_ linear: Float) -> Float {
        linear > 0 ? max(20 * log10(linear), floorDb) : floorDb
    }

    // MARK: - Latency test

    /// Runs the latency test `times` times in a row, starting audio if needed.
    /// The UI must have told the user to take the earbud / hearing aid out of
    /// the ear and hold it against the microphone first.
    func runLatencyTest(times: Int) {
        guard !latencyRunning, times >= 1 else { return }
        latencyNotice = nil
        // Mark as running now, so a second tap during start-up is ignored.
        latencyPhase = .running(run: 1, of: times, levelDbfs: Self.latencyStartLevelDbfs)
        latencyTask = Task { [weak self] in
            await self?.runBatch(times: times)
        }
    }

    func cancelLatencyTest() {
        cancelLatencyTest(notice: nil)
    }

    private func cancelLatencyTest(notice: String?) {
        if latencyRunning, let notice { latencyNotice = notice }
        latencyTask?.cancel()
        latencyTask = nil
        if latencyRunning, let engine = io.engine { hc_latency_cancel(engine) }
        latencyPhase = .idle
    }

    /// QA M4: the first run starts at -36 dBFS and steps up 6 dB on NO_SIGNAL, up
    /// to -12 dBFS. Once a level has produced a result, later runs of the batch
    /// reuse it.
    private func runBatch(times: Int) async {
        if !isRunning { await start() }
        guard isRunning, !Task.isCancelled else {
            if !Task.isCancelled { latencyPhase = .idle; latencyTask = nil }
            return
        }
        batchCounter += 1
        let batch = batchCounter
        var records: [LatencyRecord] = []
        lastBatch = nil
        var level = Self.latencyStartLevelDbfs
        var levelFound = false

        runs: for run in 1...times {
            var attemptRecord: LatencyRecord?
            while true {
                latencyPhase = .running(run: run, of: times, levelDbfs: level)
                guard let record = await runOnce(batch: batch, run: run, of: times, levelDbfs: level) else {
                    break runs
                }
                attemptRecord = record
                if record.status == .done {
                    levelFound = true
                    break
                }
                let next = level + Self.latencyLevelStepDb
                guard record.status == .noSignal, !levelFound, next <= Self.latencyMaxLevelDbfs + 0.01 else {
                    break
                }
                level = next
                // Let the previous sweep's echoes die away.
                try? await Task.sleep(nanoseconds: 400_000_000)
                if Task.isCancelled { break runs }
            }
            guard let record = attemptRecord else { break }
            records.append(record)
            log.append(record)
            lastResult = record
            if run < times {
                try? await Task.sleep(nanoseconds: 400_000_000)
                if Task.isCancelled { break }
            }
        }
        if times > 1, !records.isEmpty { lastBatch = Self.summarize(records) }
        // If cancelled, cancelLatencyTest() already reset the state, and a new
        // batch may own latencyTask by now: leave it alone.
        guard !Task.isCancelled else { return }
        latencyPhase = .idle
        latencyTask = nil
    }

    /// One measurement. Returns nil if it was cancelled or the engine was replaced.
    private func runOnce(batch: Int, run: Int, of runs: Int, levelDbfs: Float) async -> LatencyRecord? {
        guard let engine = io.engine else { return nil }
        let generation = io.generation
        let channel = latencyChannel
        // Snapshot the route the test runs on.
        let info = session.info

        // hc_latency_start disables passthrough itself and it stays off (C1);
        // do it here too so the UI says why.
        switchPassthroughOff(because: "Turned off for the latency test. Put the earbud or hearing aid back in your ear before turning it on again.")
        guard hc_latency_start(engine, UInt32(channel), latencyWindowMs, levelDbfs) else {
            errorMessage = "The engine refused to start a latency test (already running, or invalid channel)."
            return nil
        }

        // Generous: the sweep plus the search window plus slack for Bluetooth.
        let deadline = Date().addingTimeInterval(Double(latencyWindowMs) / 1000 + 5)
        while true {
            try? await Task.sleep(nanoseconds: 100_000_000)   // ~10 Hz
            // cancelLatencyTest() has already cancelled the engine's test; touching
            // the engine here could cancel a newer test.
            if Task.isCancelled { return nil }
            // The engine may have been freed and rebuilt while we slept.
            guard io.generation == generation, let current = io.engine else { return nil }
            var result = HcLatencyResult()
            hc_latency_poll(current, &result)

            let status: LatencyRecord.Status
            switch result.status.rawValue {
            case HC_LATENCY_RUNNING.rawValue:
                guard Date() > deadline else { continue }
                hc_latency_cancel(current)
                status = .timeout
            case HC_LATENCY_DONE.rawValue:
                status = .done
            case HC_LATENCY_NO_SIGNAL.rawValue:
                status = .noSignal
            default:
                return nil   // IDLE: cancelled elsewhere
            }
            return makeRecord(info: info, batch: batch, run: run, of: runs, channel: channel,
                              levelDbfs: levelDbfs, status: status, result: result)
        }
    }

    private func makeRecord(info: SessionInfo, batch: Int, run: Int, of runs: Int, channel: Int,
                            levelDbfs: Float, status: LatencyRecord.Status,
                            result: HcLatencyResult) -> LatencyRecord {
        let done = status == .done
        let finished = status != .timeout
        return LatencyRecord(
            timestamp: Date(),
            batch: batch,
            run: run,
            runsInBatch: runs,
            inputName: info.inputs.map(\.name).joined(separator: " + "),
            inputType: info.inputs.map(\.type).joined(separator: " + "),
            outputName: info.outputs.map(\.name).joined(separator: " + "),
            outputType: info.outputs.map(\.type).joined(separator: " + "),
            inputChannel: channel,
            sampleRate: info.sampleRate,
            bufferFrames: info.bufferFrames,
            osInputLatencyMs: info.inputLatency * 1000,
            osOutputLatencyMs: info.outputLatency * 1000,
            levelDbfs: levelDbfs,
            status: status,
            delayMs: done ? result.delay_ms : nil,
            confidence: done ? result.confidence : nil,
            recordedPeakDb: finished ? Self.db(result.recorded_peak) : nil)
    }

    static func summarize(_ records: [LatencyRecord]) -> BatchSummary {
        let delays = records.filter(\.isReliable).compactMap(\.delayMs).sorted()
        let median: Double?
        if delays.isEmpty {
            median = nil
        } else if delays.count % 2 == 1 {
            median = delays[delays.count / 2]
        } else {
            median = (delays[delays.count / 2 - 1] + delays[delays.count / 2]) / 2
        }
        return BatchSummary(runs: records.count, reliable: delays.count,
                            medianMs: median, minMs: delays.first, maxMs: delays.last)
    }

    // MARK: - Results log

    func clearLog() {
        log.removeAll()
        lastResult = nil
        lastBatch = nil
    }

    var logCSV: String {
        let header = [
            "timestamp", "batch", "run", "runs_in_batch",
            "input_name", "input_type", "output_name", "output_type", "input_channel",
            "sample_rate_hz", "buffer_frames", "buffer_ms",
            "os_input_latency_ms", "os_output_latency_ms", "os_total_ms",
            "test_level_dbfs",
            "status", "measured_delay_ms", "confidence", "reliable", "recorded_peak_dbfs",
        ]
        let iso = ISO8601DateFormatter()
        let rows = log.map { r -> [String] in
            [
                iso.string(from: r.timestamp), String(r.batch), String(r.run), String(r.runsInBatch),
                r.inputName, r.inputType, r.outputName, r.outputType, String(r.inputChannel + 1),
                Self.fmt(r.sampleRate, 0), String(r.bufferFrames), Self.fmt(r.bufferMs, 2),
                Self.fmt(r.osInputLatencyMs, 2), Self.fmt(r.osOutputLatencyMs, 2), Self.fmt(r.osTotalMs, 2),
                Self.fmt(Double(r.levelDbfs), 0),
                r.status.rawValue,
                r.delayMs.map { Self.fmt($0, 2) } ?? "",
                r.confidence.map { Self.fmt(Double($0), 1) } ?? "",
                r.isReliable ? "yes" : "no",
                r.recordedPeakDb.map { Self.fmt(Double($0), 1) } ?? "",
            ]
        }
        return ([header] + rows)
            .map { $0.map(Self.csvField).joined(separator: ",") }
            .joined(separator: "\n") + "\n"
    }

    private static func csvField(_ s: String) -> String {
        guard s.contains(where: { $0 == "," || $0 == "\"" || $0 == "\n" }) else { return s }
        return "\"" + s.replacingOccurrences(of: "\"", with: "\"\"") + "\""
    }

    nonisolated static func fmt(_ value: Double, _ decimals: Int) -> String {
        String(format: "%.\(decimals)f", value)
    }
}
