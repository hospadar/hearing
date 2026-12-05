import AudioToolbox
import Darwin
import Foundation

/// The largest frame count one render callback may carry. iOS can ask for up to
/// 4096 frames per slice (for example with the screen locked), so both the engine
/// and the input buffer are sized for that.
let kMaxFramesPerSlice: UInt32 = 4096

/// Plain-old-data state shared with the render callback.
///
/// It lives in manually allocated memory and contains only raw pointers and
/// integers, so the audio thread never touches a Swift object, never retains or
/// releases anything, and never takes a lock. It is written only while the audio
/// unit does not exist (before creation, after disposal), except for the
/// diagnostic counters at the end.
struct RenderContext {
    var unit: AudioUnit?
    var engine: OpaquePointer?
    var inputEnabled: Bool
    var inChannels: UInt32
    var outChannels: UInt32
    /// Interleaved Float32 input buffer of `inputCapacityFrames * inChannels` samples.
    var inputBuffer: UnsafeMutablePointer<Float>
    var inputCapacityFrames: UInt32
    /// One-buffer list handed to AudioUnitRender; its byte size is reset every call.
    var inputList: UnsafeMutablePointer<AudioBufferList>

    // Diagnostics, written by the audio thread and read by the UI. Word-sized
    // plain stores: a torn or stale read only shows a slightly wrong number.
    var lastFrames: UInt32 = 0
    var maxFramesSeen: UInt32 = 0
    var renderErrors: UInt32 = 0
    var oversizeCallbacks: UInt32 = 0
}

/// Output render callback for bus 0. Runs on the real-time audio thread.
///
/// Real-time rules: no allocation, no locks, no Objective-C, no logging, no Swift
/// class references. Integer arithmetic uses wrapping operators so it can never trap.
private func hearingRenderCallback(
    inRefCon: UnsafeMutableRawPointer,
    ioActionFlags: UnsafeMutablePointer<AudioUnitRenderActionFlags>,
    inTimeStamp: UnsafePointer<AudioTimeStamp>,
    inBusNumber: UInt32,
    inNumberFrames: UInt32,
    ioData: UnsafeMutablePointer<AudioBufferList>?
) -> OSStatus {
    let ctx = inRefCon.assumingMemoryBound(to: RenderContext.self)
    guard let ioData, ioData.pointee.mNumberBuffers >= 1 else { return noErr }

    // Interleaved output: a single buffer holding every channel.
    let outBuffer = ioData.pointee.mBuffers
    guard let outData = outBuffer.mData else { return noErr }
    let outBytesNeeded = inNumberFrames &* ctx.pointee.outChannels &* 4

    ctx.pointee.lastFrames = inNumberFrames
    if inNumberFrames > ctx.pointee.maxFramesSeen {
        ctx.pointee.maxFramesSeen = inNumberFrames
    }

    guard let engine = ctx.pointee.engine, outBuffer.mDataByteSize >= outBytesNeeded else {
        memset(outData, 0, Int(outBuffer.mDataByteSize))
        ioActionFlags.pointee.insert(.unitRenderAction_OutputIsSilence)
        return noErr
    }

    // Pull the microphone into our preallocated buffer. Pass NULL to the engine
    // (treated as silence) if there is no input or the pull fails.
    var input: UnsafePointer<Float>? = nil
    if ctx.pointee.inputEnabled, let unit = ctx.pointee.unit {
        if inNumberFrames <= ctx.pointee.inputCapacityFrames {
            let list = ctx.pointee.inputList
            list.pointee.mNumberBuffers = 1
            list.pointee.mBuffers.mNumberChannels = ctx.pointee.inChannels
            // AudioUnitRender overwrites mDataByteSize, so it must be reset each call.
            list.pointee.mBuffers.mDataByteSize = inNumberFrames &* ctx.pointee.inChannels &* 4
            list.pointee.mBuffers.mData = UnsafeMutableRawPointer(ctx.pointee.inputBuffer)
            // A local flags word: the input pull may set OutputIsSilence, which must
            // not leak into the output's flags (it would mute the latency chirp).
            var pullFlags = AudioUnitRenderActionFlags()
            let status = AudioUnitRender(unit, &pullFlags, inTimeStamp, 1, inNumberFrames, list)
            if status == noErr {
                input = UnsafePointer(ctx.pointee.inputBuffer)
            } else {
                ctx.pointee.renderErrors &+= 1
            }
        } else {
            ctx.pointee.oversizeCallbacks &+= 1
        }
    }

    // If inNumberFrames exceeds the engine's max_frames it writes silence itself.
    hc_engine_process(engine, input, outData.assumingMemoryBound(to: Float.self), inNumberFrames)
    return noErr
}

/// The engine pointer as seen from threads other than the main thread and the
/// audio thread: today only the synchronous route-change observer (QA S1).
///
/// Ownership of the HcEngine pointer:
/// - `AudioIO` (main actor) creates and frees the engine and is its owner. Its own
///   control calls (setters, meters, latency) use `AudioIO.engine` directly: only
///   the main actor ever frees the engine, so those calls cannot race with the free.
/// - The render callback uses its own plain copy in `RenderContext`. It never
///   touches this box or its lock. It stops before the engine is freed because
///   `AudioIO.stop()` disposes of the audio unit first.
/// - Any other thread must go through this box. `withEngine` runs its body while
///   holding the lock, and `AudioIO` publishes the pointer here after creating the
///   engine and calls `clear()` before `hc_engine_free`. `clear()` needs the lock,
///   so it waits for any body still running on another thread. After it returns,
///   no other thread can reach the pointer, and the free is safe. A body never
///   sees a freed pointer and never needs the main actor.
/// The lock is held only for a few wait-free setter calls, so the main thread is
/// never blocked for long. hearing.h requires that hc_engine_new/free never race
/// with another call; this box guarantees that for the off-main callers.
final class EngineHandle: @unchecked Sendable {
    // @unchecked Sendable: every access to the mutable state below happens with
    // `lock` held.
    private let lock = NSLock()
    private var engine: OpaquePointer?
    private var routeGuardCount: UInt64 = 0

    /// Main actor only: makes a newly created engine reachable from other threads.
    func publish(_ engine: OpaquePointer) {
        lock.lock()
        defer { lock.unlock() }
        self.engine = engine
    }

    /// Main actor only: call before hc_engine_free. Returns once no other thread
    /// is using the pointer and none can start to.
    func clear() {
        lock.lock()
        defer { lock.unlock() }
        engine = nil
    }

    /// Any thread (never the audio thread). Runs `body` with the engine held
    /// alive, or does nothing if there is no engine. Keep `body` to wait-free
    /// hearing.h setters: it runs with the lock held.
    @discardableResult
    func withEngine(_ body: (OpaquePointer) -> Void) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard let engine else { return false }
        body(engine)
        return true
    }

    /// Called by the synchronous route guard after it switched passthrough off,
    /// so the UI can explain why (the engine itself does not know).
    func noteRouteGuardFired() {
        lock.lock()
        defer { lock.unlock() }
        routeGuardCount &+= 1
    }

    /// How many times the route guard has switched passthrough off since launch.
    var routeGuardFired: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        return routeGuardCount
    }
}

struct AudioIOError: Error, CustomStringConvertible {
    let step: String
    let status: OSStatus
    var description: String {
        status == noErr ? step : "\(step) failed (OSStatus \(status) \(fourCC(status)))"
    }
}

/// Renders an OSStatus as its four-character code when it is one, e.g. 'fmt?'.
private func fourCC(_ status: OSStatus) -> String {
    let n = UInt32(bitPattern: status)
    let bytes = [24, 16, 8, 0].map { UInt8((n >> UInt32($0)) & 0xFF) }
    guard bytes.allSatisfy({ $0 >= 32 && $0 < 127 }) else { return "" }
    return "'" + String(decoding: bytes, as: UTF8.self) + "'"
}

/// Owns the RemoteIO audio unit and the Rust engine.
///
/// Everything here runs on the main actor. The only code on the audio thread is
/// `hearingRenderCallback`, which sees nothing but the `RenderContext` memory.
@MainActor
final class AudioIO {
    struct Format: Equatable {
        var sampleRate: Double
        var inChannels: Int   // 0 when the route has no input
        var outChannels: Int
    }

    struct Diagnostics {
        var lastFrames: Int = 0
        var maxFramesSeen: Int = 0
        var renderErrors: Int = 0
        var oversizeCallbacks: Int = 0
    }

    /// The engine, for main-actor control calls (setters, meters, latency). Nil
    /// when stopped. Other threads must use `engineHandle` instead.
    private(set) var engine: OpaquePointer?
    /// Lock-protected view of `engine` for non-main threads (see EngineHandle).
    nonisolated let engineHandle = EngineHandle()
    /// Format the unit and engine were built with. Nil when stopped.
    private(set) var format: Format?
    /// Increments every time a new engine is created, so a caller holding on to
    /// work for an old engine (e.g. a latency test) can tell it has been replaced.
    private(set) var generation = 0

    private var unit: AudioUnit?
    private var context: UnsafeMutablePointer<RenderContext>?

    var isBuilt: Bool { unit != nil }

    /// Creates the engine and the RemoteIO unit for `format` and starts it.
    /// Stops anything already running first.
    func start(format: Format) throws {
        stop()
        do {
            try build(format: format)
        } catch {
            stop()
            throw error
        }
    }

    /// Restarts an existing unit after an interruption.
    func resume() throws {
        guard let unit else { throw AudioIOError(step: "resume: no audio unit", status: noErr) }
        let status = AudioOutputUnitStart(unit)
        guard status == noErr else { throw AudioIOError(step: "AudioOutputUnitStart", status: status) }
    }

    /// Stops and disposes of the unit, then frees the engine and buffers.
    /// Order matters: the engine is freed only once the render callback can no
    /// longer run and no other thread can reach it through `engineHandle`.
    func stop() {
        // First, so no other thread starts using the engine; waits for one that is.
        engineHandle.clear()
        if let unit {
            AudioOutputUnitStop(unit)
            AudioUnitUninitialize(unit)
            AudioComponentInstanceDispose(unit)
            self.unit = nil
        }
        if let engine {
            hc_engine_free(engine)
            self.engine = nil
        }
        if let context {
            context.pointee.inputBuffer.deallocate()
            context.pointee.inputList.deallocate()
            context.deinitialize(count: 1)
            context.deallocate()
            self.context = nil
        }
        format = nil
    }

    func diagnostics() -> Diagnostics {
        guard let context else { return Diagnostics() }
        let c = context.pointee
        return Diagnostics(
            lastFrames: Int(c.lastFrames),
            maxFramesSeen: Int(c.maxFramesSeen),
            renderErrors: Int(c.renderErrors),
            oversizeCallbacks: Int(c.oversizeCallbacks)
        )
    }

    // MARK: - Construction

    private func build(format: Format) throws {
        let maxChannels = Int(HC_MAX_CHANNELS)
        let inChannels = min(max(format.inChannels, 0), maxChannels)
        let outChannels = min(max(format.outChannels, 1), maxChannels)
        let inputEnabled = inChannels > 0
        // The engine needs at least one input channel; with no input route it is
        // fed NULL (silence).
        let engineInChannels = max(inChannels, 1)

        // 1. Engine: every buffer the audio thread will use is allocated here.
        guard let engine = hc_engine_new(
            format.sampleRate, UInt32(engineInChannels), UInt32(outChannels), kMaxFramesPerSlice
        ) else {
            throw AudioIOError(
                step: "hc_engine_new rejected \(format.sampleRate) Hz, \(engineInChannels) in, \(outChannels) out",
                status: noErr)
        }
        self.engine = engine
        engineHandle.publish(engine)
        generation += 1

        // 2. Render context with a preallocated interleaved input buffer.
        let sampleCount = Int(kMaxFramesPerSlice) * engineInChannels
        let inputBuffer = UnsafeMutablePointer<Float>.allocate(capacity: sampleCount)
        inputBuffer.initialize(repeating: 0, count: sampleCount)
        let inputList = UnsafeMutablePointer<AudioBufferList>.allocate(capacity: 1)
        inputList.initialize(to: AudioBufferList(
            mNumberBuffers: 1,
            mBuffers: AudioBuffer(
                mNumberChannels: UInt32(engineInChannels),
                mDataByteSize: UInt32(sampleCount * MemoryLayout<Float>.size),
                mData: UnsafeMutableRawPointer(inputBuffer))))
        let context = UnsafeMutablePointer<RenderContext>.allocate(capacity: 1)
        context.initialize(to: RenderContext(
            unit: nil,
            engine: engine,
            inputEnabled: inputEnabled,
            inChannels: UInt32(engineInChannels),
            outChannels: UInt32(outChannels),
            inputBuffer: inputBuffer,
            inputCapacityFrames: kMaxFramesPerSlice,
            inputList: inputList))
        self.context = context

        // 3. RemoteIO unit (not VoiceProcessingIO: no echo cancellation or AGC).
        var description = AudioComponentDescription(
            componentType: kAudioUnitType_Output,
            componentSubType: kAudioUnitSubType_RemoteIO,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0)
        guard let component = AudioComponentFindNext(nil, &description) else {
            throw AudioIOError(step: "RemoteIO component not found", status: noErr)
        }
        var newUnit: AudioUnit?
        try check(AudioComponentInstanceNew(component, &newUnit), "AudioComponentInstanceNew")
        guard let unit = newUnit else {
            throw AudioIOError(step: "AudioComponentInstanceNew returned nil", status: noErr)
        }
        self.unit = unit
        context.pointee.unit = unit

        // Bus 1 is the microphone side, bus 0 the speaker side.
        let inputBus: AudioUnitElement = 1
        let outputBus: AudioUnitElement = 0

        // Enable capture: EnableIO on the INPUT scope of bus 1. Output on bus 0 is
        // enabled by default; set it explicitly anyway.
        try setProperty(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, inputBus,
                        UInt32(inputEnabled ? 1 : 0), "EnableIO input (bus 1)")
        try setProperty(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, outputBus,
                        UInt32(1), "EnableIO output (bus 0)")

        // Captured audio as our app sees it: OUTPUT scope of bus 1.
        if inputEnabled {
            try setProperty(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, inputBus,
                            Self.interleavedFloat(sampleRate: format.sampleRate, channels: inChannels),
                            "StreamFormat input (output scope, bus 1)")
            // We hand AudioUnitRender our own buffer, so the unit need not allocate one.
            try setProperty(unit, kAudioUnitProperty_ShouldAllocateBuffer, kAudioUnitScope_Output, inputBus,
                            UInt32(0), "ShouldAllocateBuffer (bus 1)")
        }
        // Audio we hand to the speaker side: INPUT scope of bus 0.
        try setProperty(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, outputBus,
                        Self.interleavedFloat(sampleRate: format.sampleRate, channels: outChannels),
                        "StreamFormat output (input scope, bus 0)")

        // Allow slices up to kMaxFramesPerSlice (the default, 1156, is too small
        // when iOS enlarges buffers, e.g. with the screen locked).
        try setProperty(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0,
                        kMaxFramesPerSlice, "MaximumFramesPerSlice")

        // The render callback drives everything: it pulls bus 1 and fills bus 0.
        let callback = AURenderCallbackStruct(
            inputProc: hearingRenderCallback,
            inputProcRefCon: UnsafeMutableRawPointer(context))
        try setProperty(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, outputBus,
                        callback, "SetRenderCallback (bus 0)")

        try check(AudioUnitInitialize(unit), "AudioUnitInitialize")
        try check(AudioOutputUnitStart(unit), "AudioOutputUnitStart")

        self.format = Format(sampleRate: format.sampleRate, inChannels: inChannels, outChannels: outChannels)
    }

    private static func interleavedFloat(sampleRate: Double, channels: Int) -> AudioStreamBasicDescription {
        let bytesPerFrame = UInt32(channels * MemoryLayout<Float>.size)
        return AudioStreamBasicDescription(
            mSampleRate: sampleRate,
            mFormatID: kAudioFormatLinearPCM,
            // No kAudioFormatFlagIsNonInterleaved: one buffer, channels interleaved.
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            mBytesPerPacket: bytesPerFrame,
            mFramesPerPacket: 1,
            mBytesPerFrame: bytesPerFrame,
            mChannelsPerFrame: UInt32(channels),
            mBitsPerChannel: 32,
            mReserved: 0)
    }

    private func setProperty<T>(
        _ unit: AudioUnit,
        _ property: AudioUnitPropertyID,
        _ scope: AudioUnitScope,
        _ element: AudioUnitElement,
        _ value: T,
        _ step: String
    ) throws {
        var value = value
        let status = AudioUnitSetProperty(unit, property, scope, element, &value, UInt32(MemoryLayout<T>.size))
        try check(status, step)
    }

    private func check(_ status: OSStatus, _ step: String) throws {
        guard status == noErr else { throw AudioIOError(step: step, status: status) }
    }
}
