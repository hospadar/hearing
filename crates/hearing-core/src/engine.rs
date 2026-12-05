//! The passthrough engine.
//!
//! [`Engine::new`] returns two halves that share atomics through an `Arc`:
//!
//! * [`Engine`] — owned by the real-time audio thread; [`Engine::process`]
//!   takes `&mut self`, so the type system guarantees a single caller.
//! * [`Control`] — `Send + Sync`, used from UI/control threads: wait-free
//!   setters, meter reads and the latency test (whose analysis runs here,
//!   never on the audio thread).
//!
//! Signal path (hearing.h): per-input-channel gain/mute -> sum of unmuted
//! channels to mono -> master gain -> limiter -> the same mono signal on every
//! output channel. During a latency test the passthrough is faded out and the
//! test chirp is played instead (still through the limiter, which is always on).
//!
//! # Real-time rules for everything reachable from `process`
//!
//! No allocation or deallocation, no locks, no syscalls, no panics: all buffer
//! lengths are validated up front so indexing cannot fail; NaN/inf input is
//! replaced by 0 and finite input is clamped to ±[`INPUT_CLAMP`] so nothing
//! downstream can overflow to inf. Denormals are avoided algorithmically rather
//! than by switching the FPU to flush-to-zero (changing the floating-point
//! environment is undefined behaviour in Rust): tiny input is flushed to 0,
//! gain ramps end exactly on their target, and the limiter release snaps to
//! its target, so no recursive state ever decays into the denormal range.

use crate::latency::{
    self, state, ActiveTest, ChirpParams, DelayEstimator, LatencyShared, MAX_DELAY_MS, MIN_DELAY_MS,
};
use crate::limiter::Limiter;
use crate::meter::{MeterAccumulator, MeterShared, Meters};
use crate::{db_to_linear, MAX_CHANNELS};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Gain changes are ramped linearly over this many milliseconds.
pub const GAIN_RAMP_MS: f64 = 5.0;
/// Finite input samples are clamped to this magnitude (+80 dBFS).
pub const INPUT_CLAMP: f32 = 1e4;
/// Input samples smaller than this (-300 dBFS) are flushed to zero.
const FLUSH_TINY: f32 = 1e-15;

/// Range of input and master gains, dB (hearing.h).
pub const GAIN_DB_RANGE: (f32, f32) = (-60.0, 30.0);
/// Range of the limiter ceiling, dBFS (hearing.h).
pub const CEILING_DB_RANGE: (f32, f32) = (-40.0, 0.0);
/// Range of the latency test level, dBFS (hearing.h).
pub const TEST_LEVEL_DB_RANGE: (f32, f32) = (-60.0, -6.0);

/// Initial master gain, dB.
pub const INITIAL_MASTER_GAIN_DB: f32 = -20.0;
/// Initial limiter ceiling, dBFS.
pub const INITIAL_CEILING_DB: f32 = -1.0;

/// Accepted sample rates (Hz), inclusive.
pub const SAMPLE_RATE_RANGE: (f64, f64) = (8_000.0, 384_000.0);
/// Largest accepted `max_frames` (defensive bound on allocation).
pub const MAX_FRAMES_LIMIT: usize = 65_536;

/// Engine construction parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EngineConfig {
    pub sample_rate: f64,
    pub in_channels: usize,
    pub out_channels: usize,
    /// Largest frame count a single `process` call may pass.
    pub max_frames: usize,
}

/// Why a configuration was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    SampleRate,
    InChannels,
    OutChannels,
    MaxFrames,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::SampleRate => "sample rate must be finite and within 8000..=384000 Hz",
            Self::InChannels => "in_channels must be 1..=8",
            Self::OutChannels => "out_channels must be 1..=8",
            Self::MaxFrames => "max_frames must be 1..=65536",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for ConfigError {}

impl EngineConfig {
    fn validate(&self) -> Result<(), ConfigError> {
        let sr = self.sample_rate;
        if !(sr.is_finite() && sr >= SAMPLE_RATE_RANGE.0 && sr <= SAMPLE_RATE_RANGE.1) {
            return Err(ConfigError::SampleRate);
        }
        if !(1..=MAX_CHANNELS).contains(&self.in_channels) {
            return Err(ConfigError::InChannels);
        }
        if !(1..=MAX_CHANNELS).contains(&self.out_channels) {
            return Err(ConfigError::OutChannels);
        }
        if !(1..=MAX_FRAMES_LIMIT).contains(&self.max_frames) {
            return Err(ConfigError::MaxFrames);
        }
        Ok(())
    }
}

/// Clamp `v` to `range`; NaN yields None (callers treat it as "ignore").
fn clamp_db(v: f32, range: (f32, f32)) -> Option<f32> {
    if v.is_nan() {
        None
    } else {
        Some(v.clamp(range.0, range.1))
    }
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// f32 stored as its bit pattern.
#[derive(Debug)]
struct AtomicF32(AtomicU32);
impl AtomicF32 {
    fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    #[inline]
    fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    #[inline]
    fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed)
    }
}

/// Everything both threads touch. Controls are independent values, so Relaxed
/// ordering is sufficient (the audio thread picks each up within one block).
struct Shared {
    passthrough: AtomicBool,
    /// Linear gains (already converted from dB on the control thread).
    input_gain: [AtomicF32; MAX_CHANNELS],
    input_muted: [AtomicBool; MAX_CHANNELS],
    master_gain: AtomicF32,
    ceiling: AtomicF32,
    meters: MeterShared,
    latency: LatencyShared,
}

// ---------------------------------------------------------------------------
// Gain ramp
// ---------------------------------------------------------------------------

/// Linear ramp to a target over a fixed number of samples. Ends exactly on the
/// target (no asymptotic tail, hence no denormals).
#[derive(Debug, Clone, Copy)]
struct Ramp {
    current: f32,
    target: f32,
    step: f32,
    remaining: u32,
    len: u32,
}

impl Ramp {
    fn new(value: f32, len: u32) -> Self {
        Self {
            current: value,
            target: value,
            step: 0.0,
            remaining: 0,
            len: len.max(1),
        }
    }

    #[inline]
    fn set_target(&mut self, target: f32) {
        if target != self.target {
            self.target = target;
            self.remaining = self.len;
            self.step = (target - self.current) / self.len as f32;
        }
    }

    #[inline]
    fn next(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.current = if self.remaining == 0 {
                self.target
            } else {
                self.current + self.step
            };
        }
        self.current
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

/// Audio-thread half of the engine.
pub struct Engine {
    shared: Arc<Shared>,
    cfg: EngineConfig,
    /// Unit-amplitude test chirp, precomputed.
    chirp: Box<[f32]>,
    input_gain: [Ramp; MAX_CHANNELS],
    master: Ramp,
    passthrough: Ramp,
    limiter: Limiter,
    meter: MeterAccumulator,
    test: Option<ActiveTest>,
}

/// Control-thread half of the engine.
pub struct Control {
    shared: Arc<Shared>,
    cfg: EngineConfig,
    chirp_len: usize,
    inner: Mutex<ControlInner>,
}

struct ControlInner {
    estimator: DelayEstimator,
    last: LatencyResult,
    record_len: usize,
}

impl Engine {
    /// Create an engine. All memory the audio thread will ever use (and the
    /// latency analysis buffers and FFT plans) is allocated here.
    ///
    /// Initial state (hearing.h): passthrough disabled, input gains 0 dB, no
    /// channel muted, master gain -20 dB, limiter ceiling -1 dBFS.
    pub fn new(cfg: EngineConfig) -> Result<(Engine, Control), ConfigError> {
        cfg.validate()?;
        let sr = cfg.sample_rate;
        let chirp_params = ChirpParams::for_sample_rate(sr);
        let chirp = chirp_params.generate();
        let record_capacity = latency::ms_to_frames(MAX_DELAY_MS, sr) + chirp.len();
        let estimator = DelayEstimator::new(&chirp_params, &chirp, record_capacity);

        let master = db_to_linear(INITIAL_MASTER_GAIN_DB);
        let ceiling = db_to_linear(INITIAL_CEILING_DB);
        let shared = Arc::new(Shared {
            passthrough: AtomicBool::new(false),
            input_gain: std::array::from_fn(|_| AtomicF32::new(1.0)),
            input_muted: std::array::from_fn(|_| AtomicBool::new(false)),
            master_gain: AtomicF32::new(master),
            ceiling: AtomicF32::new(ceiling),
            meters: MeterShared::default(),
            latency: LatencyShared::new(record_capacity),
        });

        let ramp_len = ((GAIN_RAMP_MS / 1000.0) * sr).round() as u32;
        let engine = Engine {
            shared: Arc::clone(&shared),
            cfg,
            chirp: chirp.into_boxed_slice(),
            input_gain: [Ramp::new(1.0, ramp_len); MAX_CHANNELS],
            master: Ramp::new(master, ramp_len),
            passthrough: Ramp::new(0.0, ramp_len),
            limiter: Limiter::new(sr),
            meter: MeterAccumulator::default(),
            test: None,
        };
        let control = Control {
            shared,
            cfg,
            chirp_len: engine.chirp.len(),
            inner: Mutex::new(ControlInner {
                estimator,
                last: LatencyResult::idle(),
                record_len: 0,
            }),
        };
        Ok((engine, control))
    }

    /// The configuration the engine was created with.
    pub fn config(&self) -> EngineConfig {
        self.cfg
    }

    /// Process one block on the real-time thread.
    ///
    /// * `input`: `frames * in_channels` interleaved samples, or `None` for
    ///   silence. A slice shorter than that is treated as silence.
    /// * `output`: receives `frames * out_channels` interleaved samples.
    ///
    /// If `frames > max_frames` or `output` is too short, the available part
    /// of `output` is filled with silence (a running latency test is then
    /// reported as NO_SIGNAL, since its timeline was disturbed).
    ///
    /// Real-time safe: no allocation, locks, syscalls or panics.
    pub fn process(&mut self, input: Option<&[f32]>, output: &mut [f32], frames: usize) {
        let in_ch = self.cfg.in_channels;
        let out_ch = self.cfg.out_channels;
        // Borrow the shared state through a local so the per-field `&mut self.x`
        // borrows below stay disjoint from it.
        let shared: &Shared = &self.shared;

        self.meter.begin_block(&shared.meters);
        self.test = ActiveTest::poll_audio(&shared.latency, self.test, in_ch);

        let needed_out = frames.checked_mul(out_ch);
        let valid = frames <= self.cfg.max_frames && needed_out.is_some_and(|n| n <= output.len());
        if !valid {
            let n = needed_out.map_or(output.len(), |n| n.min(output.len()));
            output[..n].fill(0.0);
            if let Some(t) = self.test.as_mut() {
                t.invalid = true;
            }
            if let Some(t) = self.test {
                self.test = t.finish_block(&shared.latency);
            }
            self.meter.end_block(&shared.meters, frames as u64);
            return;
        }
        // frames <= max_frames <= 65536 and in_ch <= 8: no overflow.
        let input = input.filter(|i| i.len() >= frames * in_ch);

        // Pick up control values once per block.
        for (c, ramp) in self.input_gain.iter_mut().enumerate().take(in_ch) {
            let g = if shared.input_muted[c].load(Ordering::Relaxed) {
                0.0
            } else {
                shared.input_gain[c].load()
            };
            ramp.set_target(g);
        }
        self.master.set_target(shared.master_gain.load());
        let pass_on = self.test.is_none() && shared.passthrough.load(Ordering::Relaxed);
        self.passthrough.set_target(if pass_on { 1.0 } else { 0.0 });
        let ceiling = {
            let c = shared.ceiling.load();
            let lo = db_to_linear(CEILING_DB_RANGE.0);
            if c.is_nan() {
                lo
            } else {
                c.clamp(lo, 1.0)
            }
        };

        // Recording slice for this block, if a test is running.
        // SAFETY: `self.test` is Some only if this thread won REQUESTED ->
        // RUNNING for the current test and has not yet published CAPTURED*
        // (see `LatencyShared`), so the audio thread owns the buffer. The slice
        // lives only until the end of this block, before `finish_block`.
        let mut recording: Option<&mut [f32]> = match self.test {
            Some(_) => Some(unsafe { shared.latency.recording.audio_slice_mut() }),
            None => None,
        };

        let chirp = &self.chirp[..];
        let output = &mut output[..frames * out_ch];
        for (f, out_frame) in output.chunks_exact_mut(out_ch).enumerate() {
            // Input stage: sanitize, meter, per-channel gain, sum to mono.
            let mut mono = 0.0f32;
            let mut rec_sample = 0.0f32;
            match input {
                Some(inp) => {
                    let in_frame = &inp[f * in_ch..(f + 1) * in_ch];
                    for (c, &raw) in in_frame.iter().enumerate() {
                        let x = sanitize(raw);
                        let ax = x.abs();
                        if ax > self.meter.input_peak[c] {
                            self.meter.input_peak[c] = ax;
                        }
                        self.meter.input_sumsq[c] += (x * x) as f64;
                        mono += x * self.input_gain[c].next();
                        if let Some(t) = &self.test {
                            if c == t.channel {
                                rec_sample = x;
                            }
                        }
                    }
                }
                None => {
                    // Keep the ramps moving so timing does not depend on input.
                    for g in self.input_gain[..in_ch].iter_mut() {
                        g.next();
                    }
                }
            }
            mono *= self.master.next() * self.passthrough.next();

            // Latency test: add the chirp, record the chosen input channel.
            if let Some(t) = self.test.as_mut() {
                if let Some(&c) = chirp.get(t.pos) {
                    mono += c * t.level;
                }
                if let Some(rec) = recording.as_deref_mut() {
                    if t.pos < t.record_len {
                        if let Some(slot) = rec.get_mut(t.pos) {
                            *slot = rec_sample;
                        }
                    }
                }
                t.pos += 1;
            }

            let y = self.limiter.process(mono, ceiling);
            let ay = y.abs();
            if ay > self.meter.output_peak {
                self.meter.output_peak = ay;
            }
            out_frame.fill(y);
        }
        // `recording` is not used past this point, so its borrow of the buffer
        // has ended before `finish_block` publishes CAPTURED below.

        self.meter.input_count += frames as u64;
        let min_gain = self.limiter.take_min_gain();
        if min_gain < self.meter.limiter_min_gain {
            self.meter.limiter_min_gain = min_gain;
        }
        if let Some(t) = self.test {
            self.test = t.finish_block(&shared.latency);
        }
        self.meter.end_block(&shared.meters, frames as u64);
    }
}

/// Replace NaN/inf with 0, clamp huge values, flush tiny values to 0.
#[inline(always)]
fn sanitize(x: f32) -> f32 {
    if !x.is_finite() || x.abs() < FLUSH_TINY {
        0.0
    } else {
        x.clamp(-INPUT_CLAMP, INPUT_CLAMP)
    }
}

// ---------------------------------------------------------------------------
// Control side
// ---------------------------------------------------------------------------

/// Latency test status (values match `HcLatencyStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum LatencyStatus {
    /// No test has been started (or the last one was cancelled).
    Idle = 0,
    /// Playing / recording, or captured and waiting for `latency_poll`.
    Running = 1,
    /// Result fields are valid.
    Done = 2,
    /// Finished, but the test signal was not found.
    NoSignal = 3,
}

/// Latency test result.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencyResult {
    pub status: LatencyStatus,
    /// Frames between a sample being handed to `output` and the same sound
    /// appearing in `input` (see `latency` module docs). 0 unless Done.
    pub delay_frames: f64,
    /// `delay_frames` in milliseconds. 0 unless Done.
    pub delay_ms: f64,
    /// Correlation peak / RMS of the rest (filled for Done and NoSignal).
    pub confidence: f32,
    /// Linear peak of the recording (filled for Done and NoSignal).
    pub recorded_peak: f32,
}

impl LatencyResult {
    fn with_status(status: LatencyStatus) -> Self {
        Self {
            status,
            delay_frames: 0.0,
            delay_ms: 0.0,
            confidence: 0.0,
            recorded_peak: 0.0,
        }
    }
    fn idle() -> Self {
        Self::with_status(LatencyStatus::Idle)
    }
}

impl Control {
    /// The configuration the engine was created with.
    pub fn config(&self) -> EngineConfig {
        self.cfg
    }

    fn lock(&self) -> MutexGuard<'_, ControlInner> {
        // A panic while holding the lock cannot leave ControlInner in a state
        // that breaks the protocol (the atomic state is the source of truth).
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Enable or disable passthrough (ramped).
    pub fn set_passthrough_enabled(&self, enabled: bool) {
        self.shared.passthrough.store(enabled, Ordering::Relaxed);
    }

    /// Input channel gain in dB, clamped to [-60, +30]. NaN or an out-of-range
    /// channel is ignored.
    pub fn set_input_gain_db(&self, channel: usize, gain_db: f32) {
        if channel >= self.cfg.in_channels {
            return;
        }
        if let Some(db) = clamp_db(gain_db, GAIN_DB_RANGE) {
            self.shared.input_gain[channel].store(db_to_linear(db));
        }
    }

    /// Mute or unmute an input channel (ramped). Out-of-range channel ignored.
    pub fn set_input_muted(&self, channel: usize, muted: bool) {
        if channel < self.cfg.in_channels {
            self.shared.input_muted[channel].store(muted, Ordering::Relaxed);
        }
    }

    /// Master gain in dB, clamped to [-60, +30]. NaN is ignored.
    pub fn set_master_gain_db(&self, gain_db: f32) {
        if let Some(db) = clamp_db(gain_db, GAIN_DB_RANGE) {
            self.shared.master_gain.store(db_to_linear(db));
        }
    }

    /// Limiter ceiling in dBFS, clamped to [-40, 0]. NaN is ignored.
    pub fn set_limiter_ceiling_db(&self, ceiling_dbfs: f32) {
        if let Some(db) = clamp_db(ceiling_dbfs, CEILING_DB_RANGE) {
            self.shared.ceiling.store(db_to_linear(db));
        }
    }

    /// Read and reset the "since previous call" meters. Single reader.
    pub fn meters(&self) -> Meters {
        self.shared.meters.read_and_reset()
    }

    /// Start a latency test. `max_delay_ms` is clamped to [50, 2000] and
    /// `level_dbfs` to [-60, -6]. Returns false if a test is already in flight
    /// (including a finished capture not yet collected by
    /// [`latency_poll`](Self::latency_poll)), the channel is out of range, or
    /// an argument is NaN.
    pub fn latency_start(&self, input_channel: usize, max_delay_ms: f32, level_dbfs: f32) -> bool {
        if input_channel >= self.cfg.in_channels {
            return false;
        }
        let (Some(max_ms), Some(level_db)) = (
            clamp_db(max_delay_ms, (MIN_DELAY_MS, MAX_DELAY_MS)),
            clamp_db(level_dbfs, TEST_LEVEL_DB_RANGE),
        ) else {
            return false;
        };
        let record_len = latency::ms_to_frames(max_ms, self.cfg.sample_rate) + self.chirp_len;

        let mut inner = self.lock();
        let lat = &self.shared.latency;
        if lat.state.load(Ordering::Acquire) != state::IDLE {
            return false;
        }
        // Parameters first, then the Release CAS that publishes them.
        lat.req_channel
            .store(input_channel as u32, Ordering::Relaxed);
        lat.req_record_len
            .store(record_len as u32, Ordering::Relaxed);
        lat.req_level
            .store(db_to_linear(level_db).to_bits(), Ordering::Relaxed);
        if lat
            .state
            .compare_exchange(
                state::IDLE,
                state::REQUESTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        inner.record_len = record_len;
        true
    }

    /// Abort a running test; status returns to Idle.
    pub fn latency_cancel(&self) {
        let mut inner = self.lock();
        // Swapping IDLE from any state is safe: see the `LatencyShared`
        // invariant (we never read the buffer without CAPTURED*, and the audio
        // thread's RUNNING -> CAPTURED CAS will fail).
        self.shared
            .latency
            .state
            .swap(state::IDLE, Ordering::AcqRel);
        inner.last = LatencyResult::idle();
    }

    /// Poll the test. Cheap while running; runs the analysis (FFT
    /// cross-correlation) once when the capture completes. Not real-time safe.
    pub fn latency_poll(&self) -> LatencyResult {
        let mut inner = self.lock();
        let lat = &self.shared.latency;
        match lat.state.load(Ordering::Acquire) {
            state::REQUESTED | state::RUNNING => LatencyResult::with_status(LatencyStatus::Running),
            s @ (state::CAPTURED | state::CAPTURED_INVALID) => {
                let result = if s == state::CAPTURED {
                    let inner = &mut *inner;
                    // SAFETY: we loaded CAPTURED with Acquire while holding the
                    // control mutex; the audio thread does not touch the buffer
                    // until we store IDLE below (after this borrow ends).
                    let rec = unsafe { lat.recording.control_slice() };
                    let len = inner.record_len.min(rec.len());
                    let est = inner.estimator.estimate(&rec[..len]);
                    let sr = self.cfg.sample_rate;
                    if est.detected {
                        LatencyResult {
                            status: LatencyStatus::Done,
                            delay_frames: est.delay_frames,
                            delay_ms: est.delay_frames * 1000.0 / sr,
                            confidence: est.confidence,
                            recorded_peak: est.recorded_peak,
                        }
                    } else {
                        LatencyResult {
                            confidence: est.confidence,
                            recorded_peak: est.recorded_peak,
                            ..LatencyResult::with_status(LatencyStatus::NoSignal)
                        }
                    }
                } else {
                    LatencyResult::with_status(LatencyStatus::NoSignal)
                };
                // Hand the buffer back; the next start() may now proceed.
                lat.state.store(state::IDLE, Ordering::Release);
                inner.last = result;
                result
            }
            _ => inner.last,
        }
    }
}
