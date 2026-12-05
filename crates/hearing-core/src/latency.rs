//! Round-trip latency measurement: test signal, recorder hand-off and delay
//! estimator.
//!
//! # Definition of `delay_frames`
//!
//! The engine numbers frames with one counter shared by input and output: in a
//! `process` call, frame `i` of `input` and frame `i` of `output` carry the
//! same index. The test starts at the first frame of the `process` call that
//! accepts it: chirp sample `j` is written to output frame index `S + j`, and
//! input frame index `S + m` is stored in `recording[m]`. If the sound written
//! at index `k` reappears in the input at index `k + D`, the recording holds the
//! chirp shifted by `D` samples and the correlation peak is at lag `D`.
//!
//! So `delay_frames = D` is "frames between a sample being handed to `output`
//! and the same sound appearing in `input`", exactly as in hearing.h. A direct
//! digital loopback that feeds each output block back as the next call's input
//! (constant block size `B`) reports `D = B`; with a FIFO of `L >= max block`
//! samples between output and input it reports `L`, whatever the block sizes.
//!
//! # Thread hand-off of the recording
//!
//! See [`LatencyShared`] for the state machine and its ownership invariant.

use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Test signal
// ---------------------------------------------------------------------------

/// Chirp start frequency, Hz.
pub const CHIRP_F0: f64 = 100.0;
/// Chirp end frequency, Hz (lowered to 0.45 * sample rate at low rates).
pub const CHIRP_F1: f64 = 8000.0;
/// Chirp duration, seconds.
pub const CHIRP_SECONDS: f64 = 0.080;
/// Raised-cosine fade in/out duration, seconds.
pub const CHIRP_FADE_SECONDS: f64 = 0.005;

/// Largest delay a test can search for (hearing.h clamps to [50, 2000] ms).
pub const MAX_DELAY_MS: f32 = 2000.0;
/// Smallest delay search window.
pub const MIN_DELAY_MS: f32 = 50.0;

/// Below this confidence the result is NO_SIGNAL (hearing.h: "below ~8 should
/// be treated as unreliable").
pub const MIN_CONFIDENCE: f32 = 8.0;
/// Recordings whose peak is below this (about -110 dBFS) are treated as silence.
pub const SILENCE_PEAK: f32 = 3e-6;
/// Upper bound reported for confidence (e.g. a noiseless digital loopback).
pub const MAX_CONFIDENCE: f32 = 1e6;

/// Linear swept sine with raised-cosine fades. Pure function of time, so tests
/// can evaluate it at fractional sample positions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChirpParams {
    pub sample_rate: f64,
    pub f0: f64,
    pub f1: f64,
    pub duration: f64,
    pub fade: f64,
}

impl ChirpParams {
    /// The standard test chirp for a sample rate.
    pub fn for_sample_rate(sample_rate: f64) -> Self {
        Self {
            sample_rate,
            f0: CHIRP_F0,
            f1: CHIRP_F1.min(0.45 * sample_rate),
            duration: CHIRP_SECONDS,
            fade: CHIRP_FADE_SECONDS,
        }
    }

    /// Length in samples.
    pub fn len(&self) -> usize {
        (self.duration * self.sample_rate).round() as usize
    }

    /// Always false for a valid chirp (present for API completeness).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Value (peak 1.0) at time `t` seconds after the start; 0 outside the chirp.
    pub fn eval(&self, t: f64) -> f64 {
        if !(0.0..self.duration).contains(&t) {
            return 0.0;
        }
        let k = (self.f1 - self.f0) / self.duration;
        let phase = 2.0 * std::f64::consts::PI * (self.f0 * t + 0.5 * k * t * t);
        let env = if t < self.fade {
            0.5 - 0.5 * (std::f64::consts::PI * t / self.fade).cos()
        } else if t > self.duration - self.fade {
            0.5 - 0.5 * (std::f64::consts::PI * (self.duration - t) / self.fade).cos()
        } else {
            1.0
        };
        env * phase.sin()
    }

    /// Sampled chirp, peak <= 1.0.
    pub fn generate(&self) -> Vec<f32> {
        (0..self.len())
            .map(|n| self.eval(n as f64 / self.sample_rate) as f32)
            .collect()
    }
}

/// Frames for a delay of `ms` at `sample_rate` (rounded up).
pub fn ms_to_frames(ms: f32, sample_rate: f64) -> usize {
    (ms as f64 * sample_rate / 1000.0).ceil() as usize
}

// ---------------------------------------------------------------------------
// Shared state machine + recording buffer
// ---------------------------------------------------------------------------

/// Values of [`LatencyShared::state`].
pub(crate) mod state {
    /// No test in flight. Control thread may start one.
    pub const IDLE: u32 = 0;
    /// Control thread has published parameters; waiting for the audio thread.
    pub const REQUESTED: u32 = 1;
    /// Audio thread is playing/recording and exclusively owns the recording.
    pub const RUNNING: u32 = 2;
    /// Recording complete; the control thread owns it until it stores IDLE.
    pub const CAPTURED: u32 = 3;
    /// As CAPTURED, but the capture was disturbed (a block larger than
    /// max_frames or with mismatched buffers was skipped): report NO_SIGNAL.
    pub const CAPTURED_INVALID: u32 = 4;
}

/// Recording buffer whose ownership alternates between the audio thread and the
/// control thread according to [`LatencyShared::state`].
///
/// Stored as a raw pointer + length (from `Box::into_raw`) rather than
/// `UnsafeCell<Box<[f32]>>`, so that reading the capacity never creates a
/// reference that could overlap the audio thread's `&mut [f32]`.
pub(crate) struct RecordBuffer {
    ptr: *mut f32,
    len: usize,
}

// SAFETY: the buffer is a plain heap allocation owned by this struct. Access to
// the samples is serialised by the ownership protocol documented on
// `LatencyShared`; the unsafe accessors below state each side's obligation.
unsafe impl Send for RecordBuffer {}
unsafe impl Sync for RecordBuffer {}

impl RecordBuffer {
    fn new(len: usize) -> Self {
        let boxed: Box<[f32]> = vec![0.0; len].into_boxed_slice();
        let len = boxed.len();
        let ptr = Box::into_raw(boxed) as *mut f32;
        Self { ptr, len }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.len
    }

    /// # Safety
    /// Caller must be the audio thread inside a `process` call that observed
    /// `RUNNING` (it won the REQUESTED->RUNNING transition for this test), and
    /// must drop the slice before publishing CAPTURED*.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn audio_slice_mut(&self) -> &mut [f32] {
        // SAFETY: ptr/len describe a live allocation; exclusivity is the
        // caller's obligation (see above).
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }

    /// # Safety
    /// Caller must be the control thread holding the control mutex, after
    /// loading CAPTURED* with Acquire, and must drop the slice before storing
    /// IDLE.
    pub(crate) unsafe fn control_slice(&self) -> &[f32] {
        // SAFETY: as above; the audio thread does not write in CAPTURED*.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for RecordBuffer {
    fn drop(&mut self) {
        // SAFETY: ptr/len came from Box::into_raw of a Box<[f32]> of this
        // length, and `&mut self` guarantees no slice is outstanding.
        unsafe {
            drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                self.ptr, self.len,
            )));
        }
    }
}

/// Latency-test state shared between the control and audio threads.
///
/// # State machine and ownership invariant
///
/// ```text
///   control: start()          audio: process()            audio: process()
///   IDLE ----------> REQUESTED ----------------> RUNNING -----------------> CAPTURED[_INVALID]
///    ^   (params stored first,   (CAS; params read   (CAS at end of block,          |
///    |    then CAS, Release)       after the CAS)     after last write, Release)    |
///    +---------------- control: poll() analyses, then stores IDLE (Release) ---------+
///    +---------------- control: cancel() swaps IDLE from any state ------------------+
/// ```
///
/// * Only the audio thread writes the recording, and only during a `process`
///   call that started in RUNNING; RUNNING can only be entered by the audio
///   thread itself (REQUESTED -> RUNNING).
/// * Only the control thread reads the recording, and only after it loaded
///   CAPTURED* with Acquire (so all audio writes happen-before the read). The
///   audio thread never leaves CAPTURED*, so it cannot write again until the
///   control thread has stored IDLE (Release, after finishing the read) and a
///   later start() has been observed.
/// * cancel() may swap in IDLE while a RUNNING block is still being written;
///   that is fine because the control thread never reads without CAPTURED*,
///   and the audio thread's RUNNING -> CAPTURED CAS then fails, so a cancelled
///   capture can never be mistaken for a finished one.
/// * All control-side transitions happen under the control mutex in
///   `engine::Control`, so start/cancel cannot interleave with an analysis.
pub(crate) struct LatencyShared {
    pub(crate) state: AtomicU32,
    /// Requested parameters; written before REQUESTED, read after winning
    /// REQUESTED -> RUNNING.
    pub(crate) req_channel: AtomicU32,
    pub(crate) req_record_len: AtomicU32,
    pub(crate) req_level: AtomicU32, // f32 bits, linear peak
    pub(crate) recording: RecordBuffer,
}

impl LatencyShared {
    pub(crate) fn new(record_capacity: usize) -> Self {
        Self {
            state: AtomicU32::new(state::IDLE),
            req_channel: AtomicU32::new(0),
            req_record_len: AtomicU32::new(0),
            req_level: AtomicU32::new(0),
            recording: RecordBuffer::new(record_capacity),
        }
    }
}

/// Audio-thread side of a running test.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActiveTest {
    /// Frames since the start of the test (index into chirp and recording).
    pub(crate) pos: usize,
    pub(crate) record_len: usize,
    pub(crate) channel: usize,
    pub(crate) level: f32,
    /// Set when a block could not be processed normally.
    pub(crate) invalid: bool,
}

impl ActiveTest {
    /// Called by the audio thread at the start of every `process` call.
    /// Returns the test to run in this block, if any.
    #[inline]
    pub(crate) fn poll_audio(
        shared: &LatencyShared,
        current: Option<ActiveTest>,
        in_channels: usize,
    ) -> Option<ActiveTest> {
        match shared.state.load(Ordering::Acquire) {
            state::REQUESTED => {
                if shared
                    .state
                    .compare_exchange(
                        state::REQUESTED,
                        state::RUNNING,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    // Read parameters only after winning the CAS so they belong
                    // to the most recent start() (the CAS reads from its
                    // Release store).
                    let channel = shared.req_channel.load(Ordering::Relaxed) as usize;
                    let record_len = (shared.req_record_len.load(Ordering::Relaxed) as usize)
                        .min(shared.recording.capacity());
                    let level = f32::from_bits(shared.req_level.load(Ordering::Relaxed));
                    Some(ActiveTest {
                        pos: 0,
                        record_len,
                        channel: channel.min(in_channels.saturating_sub(1)),
                        level: if level.is_finite() { level } else { 0.0 },
                        invalid: false,
                    })
                } else {
                    None // cancelled between the load and the CAS
                }
            }
            state::RUNNING => {
                if current.is_none() {
                    // Defensive: cannot happen (only this thread enters RUNNING
                    // and it always records the test). Close it as invalid so
                    // the control side is not left waiting.
                    let _ = shared.state.compare_exchange(
                        state::RUNNING,
                        state::CAPTURED_INVALID,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    );
                }
                current
            }
            // IDLE (cancelled), or CAPTURED* (finished; we already dropped it).
            _ => None,
        }
    }

    /// Called by the audio thread at the end of a block. Returns the test to
    /// keep running, or None once the capture has been handed over.
    #[inline]
    pub(crate) fn finish_block(self, shared: &LatencyShared) -> Option<ActiveTest> {
        if self.pos < self.record_len && !self.invalid {
            return Some(self);
        }
        let done = if self.invalid {
            state::CAPTURED_INVALID
        } else {
            state::CAPTURED
        };
        // Fails harmlessly if the control thread cancelled meanwhile.
        let _ = shared.state.compare_exchange(
            state::RUNNING,
            done,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        None
    }
}

// ---------------------------------------------------------------------------
// Delay estimator
// ---------------------------------------------------------------------------

/// Result of one analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DelayEstimate {
    /// True when the chirp was found (confidence >= [`MIN_CONFIDENCE`], not silent).
    pub detected: bool,
    /// Lag of the correlation peak with sub-sample refinement, in frames.
    /// Meaningful only when `detected`.
    pub delay_frames: f64,
    /// Correlation peak / RMS of the rest of the correlation.
    pub confidence: f32,
    /// Linear peak of the recording.
    pub recorded_peak: f32,
}

impl DelayEstimate {
    fn not_found(confidence: f32, recorded_peak: f32) -> Self {
        Self {
            detected: false,
            delay_frames: 0.0,
            confidence,
            recorded_peak,
        }
    }
}

/// FFT cross-correlation delay estimator.
///
/// Everything (FFT plans, chirp spectrum, work buffers) is created in
/// [`DelayEstimator::new`]; [`DelayEstimator::estimate`] does not allocate.
/// Runs on the control thread only.
pub struct DelayEstimator {
    fft_len: usize,
    chirp_len: usize,
    max_record_len: usize,
    /// Correlation points within this many lags of the peak are excluded from
    /// the "rest of the correlation" RMS (main lobe and near side lobes).
    exclude_radius: usize,
    fwd: Arc<dyn RealToComplex<f64>>,
    inv: Arc<dyn ComplexToReal<f64>>,
    chirp_spectrum_conj: Vec<Complex<f64>>,
    time: Vec<f64>,
    spectrum: Vec<Complex<f64>>,
    scratch_fwd: Vec<Complex<f64>>,
    scratch_inv: Vec<Complex<f64>>,
}

impl std::fmt::Debug for DelayEstimator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DelayEstimator")
            .field("fft_len", &self.fft_len)
            .field("chirp_len", &self.chirp_len)
            .field("max_record_len", &self.max_record_len)
            .finish_non_exhaustive()
    }
}

impl DelayEstimator {
    /// `chirp`: the reference signal. `max_record_len`: longest recording that
    /// will be analysed (max delay + chirp length).
    pub fn new(params: &ChirpParams, chirp: &[f32], max_record_len: usize) -> Self {
        let chirp_len = chirp.len();
        let max_record_len = max_record_len.max(chirp_len);
        // Circular correlation equals linear correlation for every lag in
        // [-1, max_lag + 1] as long as the transform is longer than the
        // recording (the zero padding supplies the out-of-range neighbours used
        // by the parabolic refinement). A power of two keeps the FFT fast.
        let fft_len = (max_record_len + 2).next_power_of_two();
        let mut planner = RealFftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(fft_len);
        let inv = planner.plan_fft_inverse(fft_len);

        let mut time = fwd.make_input_vec();
        let mut chirp_spectrum = fwd.make_output_vec();
        let mut scratch_fwd = fwd.make_scratch_vec();
        for (t, &c) in time.iter_mut().zip(chirp) {
            *t = c as f64;
        }
        fwd.process_with_scratch(&mut time, &mut chirp_spectrum, &mut scratch_fwd)
            .expect("buffer sizes come from the plan");
        let chirp_spectrum_conj = chirp_spectrum.iter().map(|c| c.conj()).collect();

        let bandwidth = (params.f1 - params.f0).max(1.0);
        let exclude_radius = ((4.0 * params.sample_rate / bandwidth).ceil() as usize).max(16);

        Self {
            fft_len,
            chirp_len,
            max_record_len,
            exclude_radius,
            spectrum: fwd.make_output_vec(),
            scratch_inv: inv.make_scratch_vec(),
            fwd,
            inv,
            chirp_spectrum_conj,
            time,
            scratch_fwd,
        }
    }

    /// FFT length used for the correlation.
    pub fn fft_len(&self) -> usize {
        self.fft_len
    }

    /// Longest recording accepted by [`estimate`](Self::estimate).
    pub fn max_record_len(&self) -> usize {
        self.max_record_len
    }

    /// Find the chirp in `recording`. Lags searched: `0..=recording.len() -
    /// chirp_len` (longer recordings are truncated to `max_record_len`).
    pub fn estimate(&mut self, recording: &[f32]) -> DelayEstimate {
        let rec = &recording[..recording.len().min(self.max_record_len)];
        let recorded_peak = rec
            .iter()
            .map(|x| if x.is_finite() { x.abs() } else { 0.0 })
            .fold(0.0f32, f32::max);
        if rec.len() < self.chirp_len || recorded_peak < SILENCE_PEAK {
            return DelayEstimate::not_found(0.0, recorded_peak);
        }
        let max_lag = rec.len() - self.chirp_len;

        // Correlation via FFT: x[l] = sum_j r[j + l] * c[j].
        self.time.fill(0.0);
        for (t, &x) in self.time.iter_mut().zip(rec) {
            *t = if x.is_finite() { x as f64 } else { 0.0 };
        }
        self.fwd
            .process_with_scratch(&mut self.time, &mut self.spectrum, &mut self.scratch_fwd)
            .expect("buffer sizes come from the plan");
        for (s, c) in self.spectrum.iter_mut().zip(&self.chirp_spectrum_conj) {
            *s *= *c;
        }
        // The DC and Nyquist bins of a real signal's spectrum must be real for
        // the inverse transform; the product already is, but rounding can
        // leave a tiny imaginary part that realfft would reject.
        self.spectrum[0].im = 0.0;
        if let Some(last) = self.spectrum.last_mut() {
            last.im = 0.0;
        }
        self.inv
            .process_with_scratch(&mut self.spectrum, &mut self.time, &mut self.scratch_inv)
            .expect("buffer sizes come from the plan");
        let corr = &self.time; // unnormalised; scale cancels in every ratio

        // Peak of |corr| (polarity may be inverted acoustically).
        let (mut peak_lag, mut peak_abs) = (0usize, 0.0f64);
        for (lag, v) in corr[..=max_lag].iter().enumerate() {
            if v.abs() > peak_abs {
                peak_abs = v.abs();
                peak_lag = lag;
            }
        }
        if peak_abs.is_nan() || peak_abs <= 0.0 {
            return DelayEstimate::not_found(0.0, recorded_peak);
        }

        // Parabolic refinement on the sign-corrected correlation. Neighbours at
        // lag -1 / max_lag + 1 come from the circular buffer (zero padding makes
        // them the true linear-correlation values).
        let sign = corr[peak_lag].signum();
        let n = self.fft_len;
        let ym = sign * corr[(peak_lag + n - 1) % n];
        let y0 = sign * corr[peak_lag];
        let yp = sign * corr[(peak_lag + 1) % n];
        let denom = ym - 2.0 * y0 + yp;
        let frac = if denom < 0.0 {
            (0.5 * (ym - yp) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let delay_frames = (peak_lag as f64 + frac).max(0.0);

        // Confidence: peak / RMS of the correlation outside the main lobe.
        let lo = peak_lag.saturating_sub(self.exclude_radius);
        let hi = (peak_lag + self.exclude_radius).min(max_lag);
        let (mut sumsq, mut count) = (0.0f64, 0usize);
        for (lag, v) in corr[..=max_lag].iter().enumerate() {
            if lag < lo || lag > hi {
                sumsq += v * v;
                count += 1;
            }
        }
        let confidence = if count == 0 || sumsq <= 0.0 {
            MAX_CONFIDENCE
        } else {
            ((peak_abs / (sumsq / count as f64).sqrt()) as f32).min(MAX_CONFIDENCE)
        };

        if confidence >= MIN_CONFIDENCE {
            DelayEstimate {
                detected: true,
                delay_frames,
                confidence,
                recorded_peak,
            }
        } else {
            DelayEstimate::not_found(confidence, recorded_peak)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    /// xorshift64* + Box-Muller: deterministic Gaussian noise without deps.
    struct Rng(u64);
    impl Rng {
        fn uniform(&mut self) -> f64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            let v = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((v >> 11) as f64 + 0.5) / (1u64 << 53) as f64
        }
        fn gauss(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
        }
    }

    struct Fixture {
        params: ChirpParams,
        est: DelayEstimator,
        rec_len: usize,
    }

    fn fixture(max_delay_ms: f32) -> Fixture {
        let params = ChirpParams::for_sample_rate(SR);
        let chirp = params.generate();
        let rec_len = ms_to_frames(max_delay_ms, SR) + chirp.len();
        let cap = ms_to_frames(MAX_DELAY_MS, SR) + chirp.len();
        Fixture {
            est: DelayEstimator::new(&params, &chirp, cap),
            params,
            rec_len,
        }
    }

    /// Recording of the chirp delayed by `delay` (fractional) samples, scaled.
    fn delayed(f: &Fixture, delay: f64, gain: f64) -> Vec<f32> {
        (0..f.rec_len)
            .map(|n| (gain * f.params.eval((n as f64 - delay) / SR)) as f32)
            .collect()
    }

    /// Delays from 0 to ~1900 ms, including fractional-sample ones.
    fn delays() -> Vec<f64> {
        vec![
            0.0, 0.3, 1.0, 64.0, 127.5, 480.25, 1024.0, 3333.7, 12_000.0, 47_999.9, 72_000.4,
            91_200.0,
        ]
    }

    fn check(f: &mut Fixture, rec: &[f32], truth: f64, what: &str) -> DelayEstimate {
        let e = f.est.estimate(rec);
        assert!(e.detected, "{what}: delay {truth} not detected: {e:?}");
        assert!(
            (e.delay_frames - truth).abs() < 1.0,
            "{what}: estimated {} for true delay {truth} ({e:?})",
            e.delay_frames
        );
        e
    }

    #[test]
    fn chirp_shape() {
        let p = ChirpParams::for_sample_rate(SR);
        let c = p.generate();
        assert_eq!(c.len(), 3840);
        assert_eq!(c[0], 0.0);
        assert!(c.iter().all(|x| x.abs() <= 1.0));
        assert!(c.iter().fold(0.0f32, |m, x| m.max(x.abs())) > 0.99);
        // Low sample rates keep the sweep below Nyquist.
        assert!(ChirpParams::for_sample_rate(8000.0).f1 < 4000.0);
    }

    #[test]
    fn clean_delays() {
        let mut f = fixture(MAX_DELAY_MS);
        for d in delays() {
            let rec = delayed(&f, d, 0.5);
            let e = check(&mut f, &rec, d, "clean");
            assert!(
                (e.delay_frames - d).abs() < 0.1,
                "clean precision: {e:?} vs {d}"
            );
            assert!(e.confidence > 100.0, "{e:?}");
        }
    }

    #[test]
    fn noisy_delays_0db_snr() {
        let mut f = fixture(MAX_DELAY_MS);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        // 0 dB SNR: noise power equals the chirp's power over its duration
        // (amplitude 0.5 sine -> power 0.125).
        let sigma = 0.125f64.sqrt();
        for d in delays() {
            let mut rec = delayed(&f, d, 0.5);
            for x in rec.iter_mut() {
                *x += (sigma * rng.gauss()) as f32;
            }
            let e = check(&mut f, &rec, d, "0 dB SNR");
            assert!(e.confidence > MIN_CONFIDENCE, "{e:?}");
        }
    }

    #[test]
    fn gain_changes() {
        let mut f = fixture(MAX_DELAY_MS);
        for d in delays() {
            // Very quiet.
            let rec = delayed(&f, d, 0.05 * 0.5);
            check(&mut f, &rec, d, "x0.05");
            // x4 with hard clipping at full scale.
            let rec: Vec<f32> = delayed(&f, d, 4.0 * 0.5)
                .into_iter()
                .map(|x| x.clamp(-1.0, 1.0))
                .collect();
            check(&mut f, &rec, d, "x4 clipped");
            // Inverted polarity.
            let rec = delayed(&f, d, -0.5);
            check(&mut f, &rec, d, "inverted");
        }
    }

    #[test]
    fn short_search_window() {
        let mut f = fixture(MIN_DELAY_MS);
        for d in [0.0, 10.5, 1000.0, 2399.0] {
            let rec = delayed(&f, d, 0.5);
            check(&mut f, &rec, d, "50 ms window");
        }
    }

    #[test]
    fn pure_noise_is_no_signal() {
        let mut f = fixture(MAX_DELAY_MS);
        for seed in 1..=5u64 {
            let mut rng = Rng(seed.wrapping_mul(0x1234_5678_9abc_def1));
            let rec: Vec<f32> = (0..f.rec_len).map(|_| (0.3 * rng.gauss()) as f32).collect();
            let e = f.est.estimate(&rec);
            assert!(!e.detected, "noise detected as signal: {e:?}");
            assert!(e.confidence < MIN_CONFIDENCE);
            assert!(e.recorded_peak > 0.5);
        }
        // Short window too.
        let mut f = fixture(MIN_DELAY_MS);
        let mut rng = Rng(42);
        let rec: Vec<f32> = (0..f.rec_len).map(|_| (0.3 * rng.gauss()) as f32).collect();
        assert!(!f.est.estimate(&rec).detected);
    }

    /// Run with `cargo test --release -p hearing-core -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing measurement, run explicitly in release"]
    fn estimator_timing_2s_window() {
        let t0 = std::time::Instant::now();
        let mut f = fixture(MAX_DELAY_MS);
        let setup = t0.elapsed();
        let rec = delayed(&f, 40_000.5, 0.5);
        let t1 = std::time::Instant::now();
        let runs = 20;
        for _ in 0..runs {
            assert!(f.est.estimate(&rec).detected);
        }
        let per = t1.elapsed() / runs;
        println!(
            "fft_len {} | setup (planning + chirp spectrum) {setup:?} | estimate {per:?} per 2 s window",
            f.est.fft_len()
        );
    }

    #[test]
    fn silence_is_no_signal() {
        let mut f = fixture(MAX_DELAY_MS);
        let rec = vec![0.0f32; f.rec_len];
        let e = f.est.estimate(&rec);
        assert!(!e.detected);
        assert_eq!(e.recorded_peak, 0.0);
        // Near-silent (-130 dBFS) chirp.
        let rec = delayed(&f, 100.0, 3e-7);
        assert!(!f.est.estimate(&rec).detected);
        // Too short to contain the chirp.
        assert!(!f.est.estimate(&rec[..100]).detected);
        // Non-finite samples are ignored rather than poisoning the result.
        let mut rec = delayed(&f, 500.0, 0.5);
        rec[10] = f32::NAN;
        rec[11] = f32::INFINITY;
        check(&mut f, &rec, 500.0, "with NaN");
    }
}
