import SwiftUI

struct ContentView: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        NavigationStack {
            Form {
                StatusSection()
                InputSection()
                OutputSection()
                LatencySection()
                ResultsSection()
            }
            .controlSize(.large)
            .navigationTitle("Hearing")
        }
    }
}

// MARK: - Status

private struct StatusSection: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        let info = model.session.info
        Section("Status") {
            Button {
                if model.isRunning {
                    model.stop()
                } else {
                    Task { await model.start() }
                }
            } label: {
                Label(model.isRunning ? "Stop audio" : "Start audio",
                      systemImage: model.isRunning ? "stop.fill" : "play.fill")
                    .frame(maxWidth: .infinity)
            }
            .buttonStyle(.borderedProminent)
            .tint(model.isRunning ? .red : .accentColor)

            if let error = model.errorMessage {
                Callout(text: error, tint: .red)
            }

            ValueRow(title: "Input", value: info.inputSummary)
            ValueRow(title: "Output", value: info.outputSummary)

            Picker("Requested buffer", selection: Binding(
                get: { model.bufferFrames },
                set: { model.setBufferFrames($0) }
            )) {
                ForEach(AppModel.bufferChoices, id: \.self) { Text("\($0)").tag($0) }
            }
            .pickerStyle(.segmented)
            .accessibilityLabel("Requested buffer size in frames")

            if info.sampleRate > 0 {
                ValueRow(title: "Sample rate", value: String(format: "%.0f Hz", info.sampleRate))
                ValueRow(title: "Actual buffer",
                         value: "\(info.bufferFrames) frames (\(formatMs(info.ioBufferDuration * 1000, decimals: 2)))")
                ValueRow(title: "Channels", value: "\(info.inputChannels) in (max \(info.maxInputChannels)), \(info.outputChannels) out")
                ValueRow(title: "OS-reported latency",
                         value: "in \(formatMs(info.inputLatency * 1000)) + out \(formatMs(info.outputLatency * 1000)) = \(formatMs((info.inputLatency + info.outputLatency) * 1000))")
            }
            if model.isRunning {
                let d = model.diagnostics
                ValueRow(title: "Callback frames", value: "last \(d.lastFrames), max \(d.maxFramesSeen)")
                if d.renderErrors > 0 || d.oversizeCallbacks > 0 {
                    ValueRow(title: "Input errors", value: "\(d.renderErrors) failed, \(d.oversizeCallbacks) oversize")
                }
            }
            ValueRow(title: "Core version", value: model.coreVersion)
        }
    }
}

// MARK: - Input

private struct InputSection: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        let info = model.session.info
        Section("Input") {
            Picker("Microphone", selection: Binding(
                get: { info.preferredInputUID ?? "" },
                set: { model.selectInput(uid: $0.isEmpty ? nil : $0) }
            )) {
                Text("Automatic").tag("")
                ForEach(info.availableInputs) { port in
                    Text("\(port.name) (\(port.typeLabel))").tag(port.id)
                }
            }
            .pickerStyle(.navigationLink)

            // Data sources (e.g. front / bottom / back built-in mic) of the active input.
            ForEach(info.inputs.filter { !$0.dataSources.isEmpty }) { port in
                Picker("\(port.name) mic", selection: Binding(
                    get: { port.selectedDataSourceID ?? -1 },
                    set: { model.selectDataSource(portUID: port.id, dataSourceID: $0) }
                )) {
                    ForEach(port.dataSources) { Text($0.name).tag($0.id) }
                }
            }

            if model.channels.isEmpty {
                Text(model.isRunning ? "No input channels." : "Start audio to see input channels.")
                    .foregroundStyle(.secondary)
            }
            ForEach(model.channels) { channel in
                ChannelRow(channel: channel,
                           meter: model.inputMeters.indices.contains(channel.id) ? model.inputMeters[channel.id] : ChannelMeter())
            }
        }
    }
}

private struct ChannelRow: View {
    @EnvironmentObject private var model: AppModel
    var channel: ChannelControl
    var meter: ChannelMeter

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Channel \(channel.id + 1)").font(.headline)
                Spacer()
                Toggle("Mute", isOn: Binding(
                    get: { channel.muted },
                    set: { model.setMuted(channel: channel.id, muted: $0) }
                ))
                .fixedSize()
                .accessibilityLabel("Mute channel \(channel.id + 1)")
            }
            MeterBar(peakDb: meter.peakDb, rmsDb: meter.rmsDb, label: "Channel \(channel.id + 1) level")
            GainSlider(title: "Gain", value: channel.gainDb, range: -30...30) {
                model.setGain(channel: channel.id, db: $0)
            }
        }
        .padding(.vertical, 4)
    }
}

// MARK: - Output

private struct OutputSection: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        let onPhone = model.session.info.outputIsBuiltInSpeakerOrReceiver
        Section("Output") {
            Toggle(isOn: Binding(
                get: { model.passthroughOn },
                set: { model.setPassthrough($0) }
            )) {
                Label("Passthrough", systemImage: "ear")
                    .font(.headline)
            }
            .disabled(!model.isRunning)

            if onPhone && model.isRunning {
                Callout(text: "Connect headphones or hearing aids. Passthrough stays off while sound would play from the iPhone itself, because the mic would pick it up and howl.")
            }
            if let notice = model.passthroughNotice {
                Callout(text: notice, systemImage: "info.circle.fill", tint: .blue)
            }

            GainSlider(title: "Master gain", value: model.masterGainDb, range: -60...30) {
                model.setMasterGain(db: $0)
            }
            VStack(alignment: .leading, spacing: 6) {
                Text("Output level")
                MeterBar(peakDb: model.outputPeakDb, label: "Output level")
            }
            ValueRow(title: "Limiter reduction", value: String(format: "%.1f dB", model.limiterReductionDb))
        }
    }
}

// MARK: - Latency test

private struct LatencySection: View {
    @EnvironmentObject private var model: AppModel

    var body: some View {
        let info = model.session.info
        let channelCount = max(model.channels.count, 1)
        Section {
            Text("Hold the earbud or hearing aid right against the microphone in use (the lav transmitter's mic if you use one), then run the test. It measures the full mic-to-ear delay, including every wireless link.")
                .font(.callout)
            Callout(text: "The test plays a short sweep sound through the current output.",
                    systemImage: "speaker.wave.2.fill", tint: .blue)

            if channelCount > 1 {
                Picker("Record channel", selection: $model.latencyChannel) {
                    ForEach(0..<channelCount, id: \.self) { Text("\($0 + 1)").tag($0) }
                }
                .pickerStyle(.segmented)
            }

            if info.outputIsBuiltInSpeakerOrReceiver || model.speakerOverrideActive {
                Toggle("Use loudspeaker (phone-only test)", isOn: Binding(
                    get: { model.speakerOverrideActive },
                    set: { model.setSpeakerOverride($0) }
                ))
            }

            switch model.latencyPhase {
            case .idle:
                HStack {
                    Button("Run once") { model.runLatencyTest(times: 1) }
                        .buttonStyle(.borderedProminent)
                    Button("Run 5×") { model.runLatencyTest(times: 5) }
                        .buttonStyle(.bordered)
                }
                .frame(maxWidth: .infinity)
            case .running(let run, let of):
                HStack {
                    ProgressView()
                    Text("Measuring \(run) of \(of)…")
                    Spacer()
                    Button("Cancel", role: .cancel) { model.cancelLatencyTest() }
                }
            }

            if let r = model.lastResult {
                LatencyResultView(record: r)
            }
            if let batch = model.lastBatch {
                BatchSummaryView(summary: batch)
            }
        } header: {
            Text("Latency test")
        }
    }
}

private struct LatencyResultView: View {
    var record: LatencyRecord

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            switch record.status {
            case .done:
                Text(formatMs(record.delayMs ?? 0))
                    .font(.largeTitle.bold())
                    .monospacedDigit()
                Text(String(format: "Confidence %.1f", record.confidence ?? 0)
                     + (record.isReliable ? "" : " — unreliable, try again closer or louder"))
                    .foregroundStyle(record.isReliable ? Color.secondary : Color.orange)
            case .noSignal:
                Text("Sweep not detected").font(.title2.bold())
                Text("Hold the earbud closer to the mic, or raise the volume.").foregroundStyle(.secondary)
            case .timeout:
                Text("Timed out").font(.title2.bold())
            }
            Text("OS reports \(formatMs(record.osTotalMs)) (in \(formatMs(record.osInputLatencyMs)) + out \(formatMs(record.osOutputLatencyMs))) · buffer \(record.bufferFrames) frames")
                .font(.footnote)
                .foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
    }
}

private struct BatchSummaryView: View {
    var summary: BatchSummary

    var body: some View {
        if let median = summary.medianMs, let spread = summary.spreadMs {
            ValueRow(title: "Median of \(summary.reliable)/\(summary.runs) reliable",
                     value: "\(formatMs(median)) (spread \(formatMs(spread)))")
        } else {
            ValueRow(title: "Batch of \(summary.runs)", value: "no reliable results")
        }
    }
}

// MARK: - Results log

private struct ResultsSection: View {
    @EnvironmentObject private var model: AppModel
    @State private var confirmClear = false

    var body: some View {
        Section("Results log") {
            if model.log.isEmpty {
                Text("No measurements yet.").foregroundStyle(.secondary)
            } else {
                ShareLink(item: model.logCSV, preview: SharePreview("Latency results (CSV)")) {
                    Label("Share as CSV", systemImage: "square.and.arrow.up")
                }
                ForEach(model.log.reversed()) { r in
                    VStack(alignment: .leading, spacing: 2) {
                        Text(r.delayMs.map { formatMs($0) } ?? r.status.rawValue)
                            .font(.headline)
                            .monospacedDigit()
                        Text("\(r.inputName) → \(r.outputName)")
                        Text("\(Int(r.sampleRate)) Hz · \(r.bufferFrames) frames · OS \(formatMs(r.osTotalMs)) · conf \(r.confidence.map { String(format: "%.1f", $0) } ?? "–")")
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                        Text(r.timestamp.formatted(date: .omitted, time: .standard))
                            .font(.footnote)
                            .foregroundStyle(.secondary)
                    }
                    .accessibilityElement(children: .combine)
                }
                Button("Clear log", role: .destructive) { confirmClear = true }
                    .confirmationDialog("Delete all \(model.log.count) measurements?",
                                        isPresented: $confirmClear, titleVisibility: .visible) {
                        Button("Delete", role: .destructive) { model.clearLog() }
                    }
            }
        }
    }
}
