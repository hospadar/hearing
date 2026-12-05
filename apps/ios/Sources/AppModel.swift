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
    case running(run: Int, of: Int)
}

/// App state and the control side of the audio pipeline. Everything that talks
/// to the Rust engine (other than the render callback) runs here, on the main
/// actor, which serialises those calls as hearing.h requires.
@MainActor
final class AppModel: ObservableObject {
    nonisolated static let floorDb: Float = -90
    nonisolated static let minConfidence: Float = 8
    nonisolated static let bufferChoices = [64, 128, 256, 512]
    nonisolated static let engineDefaultMasterGainDb: Float = -20  // hearing.h initial state

    let session = AudioSession()
    private let io = AudioIO()

    // Status
    @Published private(set) var isRunning = false
    @Published private(set) var errorMessage: String?
    @Published private(set) var diagnostics = AudioIO.Diagnostics()
    @Published private(set) var bufferFrames = 128

    // Controls
    @Published private(set) var passthroughOn = false
    @Published private(set) var passthroughNotice: String?
    @Published private(set) var channels: [ChannelControl] = []
    @Published private(set) var masterGainDb = AppModel.engineDefaultMasterGainDb

    // Meters
    @Published private(set) var inputMeters: [ChannelMeter] = []
    @Published private(set) var outputPeakDb = AppModel.floorDb
    @Published private(set) var limiterReductionDb: Float = 0

    // Latency test
    @Published var latencyChannel = 0
    @Published var latencyWindowMs: Float = 1000
    @Published var latencyLevelDbfs: Float = -12
    @Published private(set) var latencyPhase = LatencyPhase.idle
    @Published private(set) var lastResult: LatencyRecord?
    @Published private(set) var lastBatch: BatchSummary?
    @Published private(set) var log: [LatencyRecord] = []

    let coreVersion: String

    private var meterTask: Task<Void, Never>?
    private var latencyTask: Task<Void, Never>?
    private var batchCounter = 0
    private var wasRunningBeforeInterruption = false
    private var sessionChangeForwarder: AnyCancellable?

    init() {
        coreVersion = String(cString: hc_version())
        // Re-render views that read session.info when it changes.
        sessionChangeForwarder = session.objectWillChange.sink { [weak self] _ in
            self?.objectWillChange.send()
        }
        session.onEvent = { [weak self] event in self?.handle(event) }
    }

    var latencyRunning: Bool { latencyPhase != .idle }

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
        setPassthroughOff(notice: nil)
        stopMeterPolling()
        io.stop()
        session.deactivate()
        isRunning = false
        resetMeters()
    }

    /// (Re)creates the engine and audio unit for the session's actual format,
    /// then re-applies the user's gain and mute settings. Passthrough is off in a
    /// fresh engine.
    private func buildAudio() throws {
        let info = session.info
        passthroughOn = false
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
        case .routeChanged:
            // Safety: any route change turns passthrough off until the user turns
            // it back on (a new output may be far louder, or be the speaker).
            cancelLatencyTest()
            setPassthroughOff(notice: "The audio route changed, so passthrough was turned off. Check the volume, then turn it on again.")
            guard isRunning else { return }
            if io.format != desiredFormat {
                do {
                    try buildAudio()
                } catch {
                    failAudio("Could not rebuild audio for the new route: \(error)")
                }
            }

        case .interruptionBegan:
            // iOS has already stopped our unit.
            wasRunningBeforeInterruption = isRunning
            cancelLatencyTest()
            setPassthroughOff(notice: "Audio was interrupted (e.g. a call), so passthrough was turned off.")

        case .interruptionEnded(let shouldResume):
            guard wasRunningBeforeInterruption else { return }
            wasRunningBeforeInterruption = false
            guard shouldResume else {
                failAudio("Audio was interrupted. Press Start to resume.")
                return
            }
            do {
                try session.activate()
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
            setPassthroughOff(notice: wasRunning ? "The system audio service restarted, so passthrough was turned off." : nil)
            io.stop()
            isRunning = false
            stopMeterPolling()
            resetMeters()
            if wasRunning {
                Task { await self.start() }
            }
        }
    }

    private func failAudio(_ message: String) {
        stop()
        errorMessage = message
    }

    // MARK: - Controls

    /// Passthrough is refused while the output is the phone's own speaker or
    /// earpiece: the mic would pick it up and howl.
    func setPassthrough(_ on: Bool) {
        guard on else {
            setPassthroughOff(notice: nil)
            return
        }
        guard isRunning, let engine = io.engine else {
            passthroughNotice = "Start audio first."
            return
        }
        guard !session.info.outputIsBuiltInSpeakerOrReceiver else {
            passthroughOn = false
            passthroughNotice = "Passthrough is blocked while sound would play from the iPhone's own speaker or earpiece: the microphone would pick it up and howl. Connect headphones or hearing aids first."
            return
        }
        hc_set_passthrough_enabled(engine, true)
        passthroughOn = true
        passthroughNotice = nil
    }

    private func setPassthroughOff(notice: String?) {
        if let engine = io.engine { hc_set_passthrough_enabled(engine, false) }
        // Only explain a forced switch-off if passthrough was actually on.
        if passthroughOn, let notice { passthroughNotice = notice }
        passthroughOn = false
    }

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

    func setSpeakerOverride(_ on: Bool) {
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

    private func applyAllControls() {
        guard let engine = io.engine else { return }
        hc_set_passthrough_enabled(engine, false)
        for channel in channels {
            hc_set_input_gain_db(engine, UInt32(channel.id), channel.gainDb)
            hc_set_input_muted(engine, UInt32(channel.id), channel.muted)
        }
        hc_set_master_gain_db(engine, masterGainDb)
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
    func runLatencyTest(times: Int) {
        guard !latencyRunning, times >= 1 else { return }
        // Mark as running now, so a second tap during start-up is ignored.
        latencyPhase = .running(run: 1, of: times)
        latencyTask = Task { [weak self] in
            await self?.runBatch(times: times)
        }
    }

    func cancelLatencyTest() {
        latencyTask?.cancel()
        latencyTask = nil
        if latencyRunning, let engine = io.engine { hc_latency_cancel(engine) }
        latencyPhase = .idle
    }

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

        for run in 1...times {
            latencyPhase = .running(run: run, of: times)
            guard let record = await runOnce(batch: batch, run: run, of: times) else { break }
            records.append(record)
            log.append(record)
            lastResult = record
            if run < times {
                // Let the previous sweep's echoes die away.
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
    private func runOnce(batch: Int, run: Int, of runs: Int) async -> LatencyRecord? {
        guard let engine = io.engine else { return nil }
        let generation = io.generation
        let channel = latencyChannel
        // Snapshot the route the test runs on.
        let info = session.info

        guard hc_latency_start(engine, UInt32(channel), latencyWindowMs, latencyLevelDbfs) else {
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
                              status: status, result: result)
        }
    }

    private func makeRecord(info: SessionInfo, batch: Int, run: Int, of runs: Int, channel: Int,
                            status: LatencyRecord.Status, result: HcLatencyResult) -> LatencyRecord {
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
            "status", "measured_delay_ms", "confidence", "reliable", "recorded_peak_dbfs",
        ]
        let iso = ISO8601DateFormatter()
        let rows = log.map { r -> [String] in
            [
                iso.string(from: r.timestamp), String(r.batch), String(r.run), String(r.runsInBatch),
                r.inputName, r.inputType, r.outputName, r.outputType, String(r.inputChannel + 1),
                Self.fmt(r.sampleRate, 0), String(r.bufferFrames), Self.fmt(r.bufferMs, 2),
                Self.fmt(r.osInputLatencyMs, 2), Self.fmt(r.osOutputLatencyMs, 2), Self.fmt(r.osTotalMs, 2),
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
