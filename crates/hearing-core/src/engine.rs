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
//! output channel. During a latency test the passthrough is faded out and then
//! only the test chirp is played (still through the limiter, which is always
//! on).
//!
//! # Loudness safety: gain smoothing
//!
//! Every input channel has one smoothed gain, `input_gain * master * gate`
//! (0 when muted or when passthrough is off). Increases and decreases are
//! smoothed differently ([`GainRamp`]):
//!
//! * **Up: exponential (linear in dB).** From silence the ramp starts at
//!   [`GAIN_FLOOR_DB`] (-100 dB, inaudible) and rises at a constant dB rate so
//!   that it reaches the target after `max(GAIN_RISE_MS, distance /
//!   GAIN_RISE_MAX_DB_PER_S)`: 150 ms for anything up to a 120 dB rise, 200 ms
//!   for the largest possible (-100 dB to +60 dB). Per sample this is one
//!   multiply by a constant; the `powf` runs only when a target changes.
//! * **Down: linear in amplitude over [`GAIN_FALL_MS`] (5 ms)**, ending
//!   exactly on the target (also exactly 0).
//!
//! # Passthrough ownership
//!
//! Whether passthrough is on lives in one atomic word written by both sides,
//! only ever with read-modify-write bit operations (`fetch_or` / `fetch_and`),
//! never with a plain store. The control thread sets or clears `ENABLED`; the
//! audio thread only clears it (feedback-guard trip, oversize block), and
//! `latency_start` sets `TEST` and clears `ENABLED` in one RMW. All of these
//! are totally ordered in the word's modification order, so an audio-side
//! disable can never be overwritten by a stale value (no one writes stale
//! values: there are no plain stores), and an enable issued after a trip is a
//! later RMW and takes effect at the next block. While `TEST` is set (from
//! `latency_start` until the result is polled or the test cancelled) an enable
//! is undone immediately and the audio thread keeps the gate closed, so a test
//! always leaves passthrough disabled.
//!
//! # Real-time rules for everything reachable from `process`
//!
//! No allocation or deallocation, no locks, no syscalls, no panics: all buffer
//! lengths are validated up front so indexing cannot fail; NaN/inf input is
//! replaced by 0 and finite input is clamped to ±[`INPUT_CLAMP`] so nothing
//! downstream can overflow to inf. Denormals are avoided algorithmically rather
//! than by switching the FPU to flush-to-zero (changing the floating-point
//! environment is undefined behaviour in Rust): tiny input is flushed to 0,
//! gain ramps end exactly on their target and rising ramps start at -100 dB,
//! and the limiter release snaps to its target, so no recursive state ever
//! decays into the denormal range.

use crate::latency::{
    self, state, ActiveTest, ChirpParams, DelayEstimator, LatencyShared, Rejection, MAX_DELAY_MS,
    MIN_DELAY_MS,
};
use crate::limiter::Limiter;
use crate::meter::{MeterAccumulator, MeterShared, Meters};
use crate::{db_to_linear, MAX_CHANNELS};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Gain increases reach their target after at least this long (ms).
pub const GAIN_RISE_MS: f64 = 150.0;
/// Gain increases never exceed this rate (dB per second). Only rises of more
/// than 120 dB (e.g. silence to +30 dB) are limited by it.
pub const GAIN_RISE_MAX_DB_PER_S: f64 = 800.0;
/// Rising ramps from silence start at this gain (dB).
pub const GAIN_FLOOR_DB: f32 = -100.0;
/// Gain decreases (including to silence) take this long (ms).
pub const GAIN_FALL_MS: f64 = 5.0;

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
/// Range of the feedback guard's threshold, dB of limiter gain reduction.
pub const GUARD_THRESHOLD_DB_RANGE: (f32, f32) = (3.0, 40.0);
/// Range of the feedback guard's hold time, ms.
pub const GUARD_HOLD_MS_RANGE: (f32, f32) = (20.0, 2000.0);

/// Initial master gain, dB.
pub const INITIAL_MASTER_GAIN_DB: f32 = -20.0;
/// Initial limiter ceiling, dBFS.
pub const INITIAL_CEILING_DB: f32 = -1.0;
/// Default feedback guard threshold, dB (hearing.h).
pub const DEFAULT_GUARD_THRESHOLD_DB: f32 = 12.0;
/// Default feedback guard hold time, ms (hearing.h).
pub const DEFAULT_GUARD_HOLD_MS: f32 = 250.0;
/// "Without interruption" for the feedback guard: the limiter reduction may
/// dip below the threshold for at most this long (e.g. between the peaks of
/// a low-pitched howl) without restarting the hold time. A longer dip
/// (a pause between syllables) restarts it.
pub const GUARD_MAX_GAP_MS: f64 = 5.0;

/// Accepted sample rates (Hz), inclusive.
pub const SAMPLE_RATE_RANGE: (f64, f64) = (8_000.0, 384_000.0);
/// Largest accepted `max_frames` (defensive bound on allocation).
pub const MAX_FRAMES_LIMIT: usize = 65_536;

/// Bits of `Shared::pass` (see "Passthrough ownership" in the module docs).
mod pass {
    /// Passthrough requested on and not since disabled by the engine.
    pub const ENABLED: u32 = 1;
    /// A latency test is in flight: passthrough stays off, enables are undone.
    pub const TEST: u32 = 2;
}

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

/// Feedback guard settings packed into one word so the audio thread always
/// sees a consistent set: bit 63 enabled, bits 32..63 hold time in frames,
/// bits 0..32 the threshold as limiter reduction `1 - gain` (f32 bits).
#[derive(Debug, Clone, Copy, PartialEq)]
struct GuardConfig {
    enabled: bool,
    /// Trip when `limiter.reduction() > reduction`.
    reduction: f32,
    hold_frames: u32,
}

impl GuardConfig {
    fn new(enabled: bool, threshold_db: f32, hold_ms: f32, sample_rate: f64) -> Self {
        let threshold_db =
            threshold_db.clamp(GUARD_THRESHOLD_DB_RANGE.0, GUARD_THRESHOLD_DB_RANGE.1);
        let hold_ms = hold_ms.clamp(GUARD_HOLD_MS_RANGE.0, GUARD_HOLD_MS_RANGE.1);
        // <= 2 s * 384 kHz = 768000 frames: fits in 31 bits.
        let hold_frames = ((hold_ms as f64 / 1000.0) * sample_rate).round().max(1.0) as u32;
        Self {
            enabled,
            reduction: 1.0 - db_to_linear(-threshold_db),
            hold_frames,
        }
    }
    fn pack(self) -> u64 {
        ((self.enabled as u64) << 63)
            | (((self.hold_frames & 0x7fff_ffff) as u64) << 32)
            | self.reduction.to_bits() as u64
    }
    #[inline]
    fn unpack(v: u64) -> Self {
        Self {
            enabled: v >> 63 != 0,
            hold_frames: ((v >> 32) as u32) & 0x7fff_ffff,
            reduction: f32::from_bits(v as u32),
        }
    }
}

/// Everything both threads touch. Controls are independent values, so Relaxed
/// ordering is sufficient (the audio thread picks each up within one block).
struct Shared {
    /// Passthrough state bits ([`pass`]); RMW operations only.
    pass: AtomicU32,
    /// Linear gains (already converted from dB on the control thread).
    input_gain: [AtomicF32; MAX_CHANNELS],
    input_muted: [AtomicBool; MAX_CHANNELS],
    master_gain: AtomicF32,
    ceiling: AtomicF32,
    /// Packed [`GuardConfig`].
    guard: AtomicU64,
    /// Feedback-guard trips since creation (written by the audio thread).
    feedback_trips: AtomicU32,
    meters: MeterShared,
    latency: LatencyShared,
}

/// Audio-thread disable: clear ENABLED (RMW, never a plain store).
#[inline]
fn disable_passthrough(word: &AtomicU32) {
    if word.load(Ordering::Relaxed) & pass::ENABLED != 0 {
        word.fetch_and(!pass::ENABLED, Ordering::AcqRel);
    }
}

// ---------------------------------------------------------------------------
// Gain smoothing
// ---------------------------------------------------------------------------

/// Ramp lengths in frames for a sample rate.
#[derive(Debug, Clone, Copy)]
struct RampParams {
    /// Linear gain at which a rise from silence starts.
    floor: f32,
    /// Shortest rise, frames.
    up_min_len: u32,
    /// Fastest rise, dB per frame.
    up_db_per_frame: f64,
    /// Length of a fall, frames.
    down_len: u32,
}

impl RampParams {
    fn new(sample_rate: f64) -> Self {
        Self {
            floor: db_to_linear(GAIN_FLOOR_DB),
            up_min_len: ((GAIN_RISE_MS / 1000.0) * sample_rate).round().max(1.0) as u32,
            up_db_per_frame: GAIN_RISE_MAX_DB_PER_S / sample_rate,
            down_len: ((GAIN_FALL_MS / 1000.0) * sample_rate).round().max(1.0) as u32,
        }
    }
}

/// Asymmetric gain smoother (see the module docs). Each step is
/// `current = current * mul + add` (rising: `add = 0`; falling: `mul = 1`),
/// and the last step lands exactly on the target.
#[derive(Debug, Clone, Copy)]
struct GainRamp {
    current: f32,
    target: f32,
    mul: f32,
    add: f32,
    remaining: u32,
    /// `current` was changed outside a ramp; recompute even if the target is
    /// unchanged.
    stale: bool,
}

impl GainRamp {
    fn new(value: f32) -> Self {
        Self {
            current: value,
            target: value,
            mul: 1.0,
            add: 0.0,
            remaining: 0,
            stale: false,
        }
    }

    /// Ramp to `target`; a fall takes `fall_len` frames.
    fn set_target(&mut self, target: f32, p: &RampParams, fall_len: u32) {
        if target == self.target && !self.stale {
            return;
        }
        self.target = target;
        self.stale = false;
        let cur = self.current;
        if target > cur {
            if target <= p.floor {
                // Below -100 dB: inaudible either way.
                self.current = target;
                self.remaining = 0;
                return;
            }
            let start = cur.max(p.floor);
            let ratio = target as f64 / start as f64;
            let db = 20.0 * ratio.log10();
            let n = ((db / p.up_db_per_frame).ceil() as u32).max(p.up_min_len);
            self.current = start;
            self.mul = ratio.powf(1.0 / n as f64) as f32;
            self.add = 0.0;
            self.remaining = n;
        } else if target < cur {
            let n = fall_len.max(1);
            self.mul = 1.0;
            self.add = (target - cur) / n as f32;
            self.remaining = n;
        } else {
            self.remaining = 0;
        }
    }

    #[inline(always)]
    fn next(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.current = if self.remaining == 0 {
                self.target
            } else {
                self.current * self.mul + self.add
            };
        }
        self.current
    }

    /// Skip `frames` steps (blocks without input).
    fn advance(&mut self, frames: usize) {
        if self.remaining == 0 {
            return;
        }
        if frames >= self.remaining as usize {
            self.current = self.target;
            self.remaining = 0;
        } else {
            let k = frames as u32; // < remaining, fits
            self.current = self.current * self.mul.powi(k as i32) + self.add * k as f32;
            self.remaining -= k;
        }
    }

    /// Jump to `value` with no ramp.
    fn snap(&mut self, value: f32) {
        *self = Self::new(value);
    }

    /// Multiply the current value (folding in an emergency fade).
    fn scale(&mut self, k: f32) {
        self.current *= k;
        self.stale = true;
    }
}

/// Emergency linear fade to 0 on the mono signal, used when the feedback guard
/// trips in the middle of a block (the per-channel gains are only retargeted
/// at block boundaries). At the next block start it is folded into the
/// channel gains, which then continue down at the same slope.
#[derive(Debug, Clone, Copy)]
struct Fade {
    engaged: bool,
    value: f32,
    step: f32,
    remaining: u32,
}

impl Fade {
    const IDLE: Fade = Fade {
        engaged: false,
        value: 1.0,
        step: 0.0,
        remaining: 0,
    };

    fn start(&mut self, len: u32) {
        if !self.engaged {
            let len = len.max(1);
            *self = Fade {
                engaged: true,
                value: 1.0,
                step: -1.0 / len as f32,
                remaining: len,
            };
        }
    }

    #[inline(always)]
    fn next(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            self.value = if self.remaining == 0 {
                0.0
            } else {
                self.value + self.step
            };
        }
        self.value
    }

    /// If engaged: (current value, frames left) and reset to idle.
    fn take(&mut self) -> Option<(f32, u32)> {
        if self.engaged {
            let r = (self.value, self.remaining);
            *self = Fade::IDLE;
            Some(r)
        } else {
            None
        }
    }
}

/// Audio-thread state of the feedback guard.
#[derive(Debug, Clone, Copy, Default)]
struct GuardState {
    /// Frames since the current over-threshold episode started (including
    /// tolerated gaps); 0 = no episode.
    run: u32,
    /// Consecutive frames below the threshold within the episode.
    gap: u32,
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
    ramp: RampParams,
    /// Smoothed `input_gain * master * gate` per input channel.
    gains: [GainRamp; MAX_CHANNELS],
    kill: Fade,
    /// Mono mix of one block (max_frames).
    mix: Box<[f32]>,
    limiter: Limiter,
    meter: MeterAccumulator,
    test: Option<ActiveTest>,
    guard: GuardState,
    guard_max_gap: u32,
}

/// Control-thread half of the engine.
pub struct Control {
    shared: Arc<Shared>,
    cfg: EngineConfig,
    chirp_len: usize,
    pre_roll: usize,
    inner: Mutex<ControlInner>,
}

struct ControlInner {
    estimator: DelayEstimator,
    last: LatencyResult,
    record_len: usize,
    /// Requested search window, frames.
    max_lag: usize,
}

impl Engine {
    /// Create an engine. All memory the audio thread will ever use (and the
    /// latency analysis buffers and FFT plans) is allocated here.
    ///
    /// Initial state (hearing.h): passthrough disabled, input gains 0 dB, no
    /// channel muted, master gain -20 dB, limiter ceiling -1 dBFS, feedback
    /// guard enabled with its defaults.
    pub fn new(cfg: EngineConfig) -> Result<(Engine, Control), ConfigError> {
        cfg.validate()?;
        let sr = cfg.sample_rate;
        let chirp_params = ChirpParams::for_sample_rate(sr);
        let chirp = chirp_params.generate();
        let record_capacity = latency::ms_to_frames(MAX_DELAY_MS, sr)
            + latency::search_margin_frames(sr)
            + chirp.len();
        let estimator = DelayEstimator::new(&chirp_params, &chirp, record_capacity);

        let master = db_to_linear(INITIAL_MASTER_GAIN_DB);
        let ceiling = db_to_linear(INITIAL_CEILING_DB);
        let guard = GuardConfig::new(true, DEFAULT_GUARD_THRESHOLD_DB, DEFAULT_GUARD_HOLD_MS, sr);
        let shared = Arc::new(Shared {
            pass: AtomicU32::new(0),
            input_gain: std::array::from_fn(|_| AtomicF32::new(1.0)),
            input_muted: std::array::from_fn(|_| AtomicBool::new(false)),
            master_gain: AtomicF32::new(master),
            ceiling: AtomicF32::new(ceiling),
            guard: AtomicU64::new(guard.pack()),
            feedback_trips: AtomicU32::new(0),
            meters: MeterShared::default(),
            latency: LatencyShared::new(record_capacity),
        });

        let ramp = RampParams::new(sr);
        let engine = Engine {
            shared: Arc::clone(&shared),
            cfg,
            chirp: chirp.into_boxed_slice(),
            ramp,
            gains: [GainRamp::new(0.0); MAX_CHANNELS],
            kill: Fade::IDLE,
            mix: vec![0.0; cfg.max_frames].into_boxed_slice(),
            limiter: Limiter::new(sr),
            meter: MeterAccumulator::default(),
            test: None,
            guard: GuardState::default(),
            guard_max_gap: ((GUARD_MAX_GAP_MS / 1000.0) * sr).round() as u32,
        };
        let control = Control {
            shared,
            cfg,
            chirp_len: engine.chirp.len(),
            pre_roll: ramp.down_len as usize,
            inner: Mutex::new(ControlInner {
                estimator,
                last: LatencyResult::idle(),
                record_len: 0,
                max_lag: 0,
            }),
        };
        Ok((engine, control))
    }

    /// The configuration the engine was created with.
    pub fn config(&self) -> EngineConfig {
        self.cfg
    }

    /// Per-channel gain targets from the shared controls.
    #[inline]
    fn target(shared: &Shared, gate: bool, master: f32, c: usize) -> f32 {
        if gate && !shared.input_muted[c].load(Ordering::Relaxed) {
            shared.input_gain[c].load() * master
        } else {
            0.0
        }
    }

    /// Whether the passthrough gate is open for this block.
    #[inline]
    fn gate(shared: &Shared, test_active: bool) -> bool {
        let word = shared.pass.load(Ordering::Acquire);
        word & pass::ENABLED != 0 && word & pass::TEST == 0 && !test_active
    }

    /// **Offline/bench use only (not in the C API).** Make every smoothed
    /// parameter (gains, mutes, master gain, passthrough on/off) jump to its
    /// current target with no ramp, e.g. after setting up controls and before
    /// processing a file, so the output does not fade in. This bypasses the
    /// loudness-safety ramps: never call it while the output reaches a
    /// listener. Real-time safe.
    pub fn snap_to_targets(&mut self) {
        let shared: &Shared = &self.shared;
        let gate = Self::gate(shared, self.test.is_some());
        let master = shared.master_gain.load();
        for (c, g) in self.gains.iter_mut().enumerate().take(self.cfg.in_channels) {
            g.snap(Self::target(shared, gate, master, c));
        }
        self.kill = Fade::IDLE;
    }

    /// Process one block on the real-time thread.
    ///
    /// * `input`: `frames * in_channels` interleaved samples, or `None` for
    ///   silence. A slice shorter than that is treated as silence. A missing
    ///   input fails a running latency test (NO_SIGNAL).
    /// * `output`: receives `frames * out_channels` interleaved samples.
    ///
    /// If `frames > max_frames` or `output` is too short, the available part
    /// of `output` is filled with silence, passthrough is switched off (it
    /// returns only with an explicit enable) and a running latency test is
    /// reported as NO_SIGNAL.
    ///
    /// Real-time safe: no allocation, locks, syscalls or panics.
    pub fn process(&mut self, input: Option<&[f32]>, output: &mut [f32], frames: usize) {
        let in_ch = self.cfg.in_channels;
        let out_ch = self.cfg.out_channels;
        // Borrow the shared state through a local so the per-field `&mut self.x`
        // borrows below stay disjoint from it.
        let shared: &Shared = &self.shared;

        self.meter.begin_block(&shared.meters);
        self.test = ActiveTest::poll_audio(&shared.latency, self.test, in_ch, self.ramp.down_len);

        let needed_out = frames.checked_mul(out_ch);
        let valid = frames <= self.cfg.max_frames && needed_out.is_some_and(|n| n <= output.len());
        if !valid {
            let n = needed_out.map_or(output.len(), |n| n.min(output.len()));
            output[..n].fill(0.0);
            // hearing.h: this block is silence. Stay silent afterwards rather
            // than fading the old signal back in (QA L2): passthrough off
            // (returns only with an explicit enable) and every gain at 0, so
            // no fade-out tail follows the silent block either.
            disable_passthrough(&shared.pass);
            for g in self.gains.iter_mut() {
                g.snap(0.0);
            }
            self.kill = Fade::IDLE;
            self.guard = GuardState::default();
            if let Some(mut t) = self.test {
                t.invalid = true;
                self.test = t.finish_block(&shared.latency);
            }
            self.meter.end_block(&shared.meters, frames as u64);
            return;
        }
        // frames <= max_frames <= 65536 and in_ch <= 8: no overflow.
        let input = input.filter(|i| i.len() >= frames * in_ch);
        if input.is_none() {
            // hearing.h: a NULL input during a test ends it with NO_SIGNAL.
            if let Some(t) = self.test.as_mut() {
                t.invalid = true;
            }
        }

        // Gain targets, once per block. A guard trip in the previous block
        // left an emergency fade running: fold it into the gains so they
        // continue down from where it got to, at the same slope.
        let gate = Self::gate(shared, self.test.is_some());
        let master = shared.master_gain.load();
        let fold = self.kill.take();
        for (c, g) in self.gains.iter_mut().enumerate().take(in_ch) {
            let mut fall_len = self.ramp.down_len;
            if let Some((k, left)) = fold {
                g.scale(k);
                fall_len = left;
            }
            g.set_target(Self::target(shared, gate, master, c), &self.ramp, fall_len);
        }
        let ceiling = {
            let c = shared.ceiling.load();
            let lo = db_to_linear(CEILING_DB_RANGE.0);
            if c.is_nan() {
                lo
            } else {
                c.clamp(lo, 1.0)
            }
        };
        let guard_cfg = GuardConfig::unpack(shared.guard.load(Ordering::Relaxed));
        // The guard never acts on the latency test signal.
        let mut guard_on = guard_cfg.enabled && self.test.is_none();
        if !guard_on {
            self.guard = GuardState::default();
        }

        // Pass 1, channel by channel: sanitize, meter, gain, sum to mono.
        let mix = &mut self.mix[..frames];
        mix.fill(0.0);
        match input {
            Some(inp) => {
                for c in 0..in_ch {
                    let g = &mut self.gains[c];
                    let mut samples = inp[c..].iter().step_by(in_ch);
                    let n_ramp = (g.remaining as usize).min(frames);
                    let (ramp_part, steady_part) = mix.split_at_mut(n_ramp);
                    let mut peak = self.meter.input_peak[c];
                    let mut sumsq = 0.0f64;
                    for (m, &raw) in ramp_part.iter_mut().zip(&mut samples) {
                        let x = sanitize(raw);
                        peak = peak.max(x.abs());
                        sumsq += (x * x) as f64;
                        *m += x * g.next();
                    }
                    let gv = g.current;
                    if gv == 0.0 {
                        for &raw in samples.take(steady_part.len()) {
                            let x = sanitize(raw);
                            peak = peak.max(x.abs());
                            sumsq += (x * x) as f64;
                        }
                    } else {
                        for (m, &raw) in steady_part.iter_mut().zip(&mut samples) {
                            let x = sanitize(raw);
                            peak = peak.max(x.abs());
                            sumsq += (x * x) as f64;
                            *m += x * gv;
                        }
                    }
                    self.meter.input_peak[c] = peak;
                    self.meter.input_sumsq[c] += sumsq;
                }
            }
            None => {
                // Keep the ramps moving so timing does not depend on input.
                for g in self.gains[..in_ch].iter_mut() {
                    g.advance(frames);
                }
            }
        }

        // Recording slice for this block, if a test is running.
        // SAFETY: `self.test` is Some only if this thread won REQUESTED ->
        // RUNNING for the current test and has not yet published CAPTURED*
        // (see `LatencyShared`), so the audio thread owns the buffer. The slice
        // lives only until the end of this block, before `finish_block`.
        let mut recording: Option<&mut [f32]> = match self.test {
            Some(_) => Some(unsafe { shared.latency.recording.audio_slice_mut() }),
            None => None,
        };

        // Pass 2, frame by frame: test signal, limiter, guard, fan-out.
        let chirp = &self.chirp[..];
        let output = &mut output[..frames * out_ch];
        let mut out_peak = self.meter.output_peak;
        for (f, (out_frame, &mixed)) in output.chunks_exact_mut(out_ch).zip(mix.iter()).enumerate()
        {
            let mut mono = mixed;
            if self.kill.engaged {
                mono *= self.kill.next();
            }

            // Latency test: wait for the passthrough fade-out, then play the
            // chirp and record the chosen input channel from the same frame.
            if let Some(t) = self.test.as_mut() {
                if t.pre_roll > 0 {
                    t.pre_roll -= 1;
                    if t.pre_roll == 0 {
                        // The output is silent here; release any gain
                        // reduction left by the passthrough so the chirp is
                        // not attenuated by the limiter's release tail.
                        self.limiter.reset();
                    }
                } else {
                    if let Some(&c) = chirp.get(t.pos) {
                        mono += c * t.level;
                    }
                    if t.pos < t.record_len {
                        if let (Some(rec), Some(inp)) = (recording.as_deref_mut(), input) {
                            if let (Some(slot), Some(&raw)) =
                                (rec.get_mut(t.pos), inp.get(f * in_ch + t.channel))
                            {
                                *slot = sanitize(raw);
                            }
                        }
                    }
                    t.pos += 1;
                }
            }

            let y = self.limiter.process(mono, ceiling);

            // Feedback guard: limiter reduction above the threshold for the
            // hold time, with dips of at most `guard_max_gap` frames tolerated.
            if guard_on {
                if self.limiter.reduction() > guard_cfg.reduction {
                    self.guard.gap = 0;
                    self.guard.run = self.guard.run.saturating_add(1);
                    if self.guard.run >= guard_cfg.hold_frames {
                        self.kill.start(self.ramp.down_len);
                        disable_passthrough(&shared.pass);
                        shared.feedback_trips.fetch_add(1, Ordering::Relaxed);
                        self.guard = GuardState::default();
                        guard_on = false;
                    }
                } else if self.guard.run > 0 {
                    self.guard.gap += 1;
                    if self.guard.gap > self.guard_max_gap {
                        self.guard = GuardState::default();
                    } else {
                        self.guard.run = self.guard.run.saturating_add(1);
                    }
                }
            }

            out_peak = out_peak.max(y.abs());
            out_frame.fill(y);
        }
        // `recording` is not used past this point, so its borrow of the buffer
        // has ended before `finish_block` publishes CAPTURED below.

        self.meter.output_peak = out_peak;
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
    /// Why the result is NoSignal (Rust-only diagnostic; None otherwise).
    pub rejection: Option<Rejection>,
}

impl LatencyResult {
    fn with_status(status: LatencyStatus) -> Self {
        Self {
            status,
            delay_frames: 0.0,
            delay_ms: 0.0,
            confidence: 0.0,
            recorded_peak: 0.0,
            rejection: None,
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

    /// Enable or disable passthrough. Turning on ramps up slowly (in dB,
    /// 150-200 ms); turning off fades out in 5 ms. The engine may turn it off
    /// by itself (latency test, feedback guard, oversize block): read
    /// [`Meters::passthrough_enabled`]. An enable issued while a latency test
    /// is in flight (started and not yet polled to completion or cancelled) is
    /// ignored. Wait-free.
    pub fn set_passthrough_enabled(&self, enabled: bool) {
        let word = &self.shared.pass;
        if enabled {
            let old = word.fetch_or(pass::ENABLED, Ordering::AcqRel);
            if old & pass::TEST != 0 {
                // The audio thread keeps the gate closed while TEST is set, so
                // the brief ENABLED bit is never heard; undo it so the test
                // still leaves passthrough disabled.
                word.fetch_and(!pass::ENABLED, Ordering::AcqRel);
            }
        } else {
            word.fetch_and(!pass::ENABLED, Ordering::AcqRel);
        }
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

    /// Configure the feedback guard (hearing.h `hc_set_feedback_guard`):
    /// when the limiter's gain reduction stays above `threshold_db` (clamped
    /// to [3, 40]) for `hold_ms` (clamped to [20, 2000]) without interruption
    /// (dips of at most [`GUARD_MAX_GAP_MS`] are tolerated), passthrough is
    /// faded out (5 ms), disabled, and [`Meters::feedback_trips`] incremented.
    /// A NaN threshold or hold makes the whole call a no-op. Wait-free.
    pub fn set_feedback_guard(&self, enabled: bool, threshold_db: f32, hold_ms: f32) {
        if threshold_db.is_nan() || hold_ms.is_nan() {
            return;
        }
        let cfg = GuardConfig::new(enabled, threshold_db, hold_ms, self.cfg.sample_rate);
        self.shared.guard.store(cfg.pack(), Ordering::Relaxed);
    }

    /// Read and reset the "since previous call" meters. Single reader. If no
    /// audio was processed since the previous call, the peak/RMS/reduction
    /// fields are 0.
    pub fn meters(&self) -> Meters {
        let mut m = self.shared.meters.read_and_reset();
        let word = self.shared.pass.load(Ordering::Acquire);
        m.passthrough_enabled = word & pass::ENABLED != 0 && word & pass::TEST == 0;
        m.feedback_trips = self.shared.feedback_trips.load(Ordering::Relaxed);
        m
    }

    /// Clamped search window (ms) for a requested `max_delay_ms`; None if NaN.
    fn clamp_window(max_delay_ms: f32) -> Option<f32> {
        clamp_db(max_delay_ms, (MIN_DELAY_MS, MAX_DELAY_MS))
    }

    /// Frames a latency test with this `max_delay_ms` takes once the audio
    /// thread has accepted it: passthrough fade-out + chirp + search window +
    /// margin. None if `max_delay_ms` is NaN. Add the time until the next
    /// audio block and the polling interval to get a timeout.
    pub fn latency_test_frames(&self, max_delay_ms: f32) -> Option<usize> {
        let ms = Self::clamp_window(max_delay_ms)?;
        let sr = self.cfg.sample_rate;
        Some(
            self.pre_roll
                + latency::ms_to_frames(ms, sr)
                + latency::search_margin_frames(sr)
                + self.chirp_len,
        )
    }

    /// [`latency_test_frames`](Self::latency_test_frames) as a duration.
    pub fn latency_test_duration(&self, max_delay_ms: f32) -> Option<std::time::Duration> {
        self.latency_test_frames(max_delay_ms)
            .map(|f| std::time::Duration::from_secs_f64(f as f64 / self.cfg.sample_rate))
    }

    /// Start a latency test. `max_delay_ms` is clamped to [50, 2000] and
    /// `level_dbfs` to [-60, -6]. Returns false if a test is already in flight
    /// (including a finished capture not yet collected by
    /// [`latency_poll`](Self::latency_poll)), the channel is out of range, or
    /// an argument is NaN.
    ///
    /// Starting a test disables passthrough, and it stays disabled afterwards
    /// (hearing.h). The audio thread fades the passthrough out before the
    /// chirp begins.
    pub fn latency_start(&self, input_channel: usize, max_delay_ms: f32, level_dbfs: f32) -> bool {
        if input_channel >= self.cfg.in_channels {
            return false;
        }
        let (Some(max_ms), Some(level_db)) = (
            Self::clamp_window(max_delay_ms),
            clamp_db(level_dbfs, TEST_LEVEL_DB_RANGE),
        ) else {
            return false;
        };
        let sr = self.cfg.sample_rate;
        let max_lag = latency::ms_to_frames(max_ms, sr);
        let record_len = max_lag + latency::search_margin_frames(sr) + self.chirp_len;

        let mut inner = self.lock();
        let lat = &self.shared.latency;
        if lat.state.load(Ordering::Acquire) != state::IDLE {
            return false;
        }
        // Passthrough off for good, in one RMW, before the test is published.
        let _ = self
            .shared
            .pass
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |w| {
                Some((w | pass::TEST) & !pass::ENABLED)
            });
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
            // Unreachable (all control transitions hold the mutex); keep
            // passthrough off but let enables work again.
            self.shared.pass.fetch_and(!pass::TEST, Ordering::AcqRel);
            return false;
        }
        inner.record_len = record_len;
        inner.max_lag = max_lag;
        true
    }

    /// Abort a running test; status returns to Idle. Passthrough stays
    /// disabled.
    pub fn latency_cancel(&self) {
        let mut inner = self.lock();
        // Swapping IDLE from any state is safe: see the `LatencyShared`
        // invariant (we never read the buffer without CAPTURED*, and the audio
        // thread's RUNNING -> CAPTURED CAS will fail).
        self.shared
            .latency
            .state
            .swap(state::IDLE, Ordering::AcqRel);
        self.shared.pass.fetch_and(!pass::TEST, Ordering::AcqRel);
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
                    let est = inner.estimator.estimate(&rec[..len], inner.max_lag);
                    let sr = self.cfg.sample_rate;
                    if est.detected {
                        LatencyResult {
                            status: LatencyStatus::Done,
                            delay_frames: est.delay_frames,
                            delay_ms: est.delay_frames * 1000.0 / sr,
                            confidence: est.confidence,
                            recorded_peak: est.recorded_peak,
                            rejection: None,
                        }
                    } else {
                        LatencyResult {
                            confidence: est.confidence,
                            recorded_peak: est.recorded_peak,
                            rejection: est.rejection,
                            ..LatencyResult::with_status(LatencyStatus::NoSignal)
                        }
                    }
                } else {
                    LatencyResult {
                        rejection: Some(Rejection::Disturbed),
                        ..LatencyResult::with_status(LatencyStatus::NoSignal)
                    }
                };
                // Hand the buffer back; the next start() may now proceed, and
                // passthrough may be enabled again (explicitly).
                lat.state.store(state::IDLE, Ordering::Release);
                self.shared.pass.fetch_and(!pass::TEST, Ordering::AcqRel);
                inner.last = result;
                result
            }
            _ => inner.last,
        }
    }
}
