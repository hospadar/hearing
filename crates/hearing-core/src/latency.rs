//! Round-trip latency measurement: test signal, recorder hand-off and delay
//! estimator.
//!
//! # Definition of `delay_frames`
//!
//! The engine numbers frames with one counter shared by input and output: in a
//! `process` call, frame `i` of `input` and frame `i` of `output` carry the
//! same index. When the audio thread accepts a test it first fades the
//! passthrough out ([`ActiveTest::pre_roll`] frames, during which nothing is
//! played or recorded). The chirp then starts at output frame index `S`: chirp
//! sample `j` is written to output frame index `S + j`, and input frame index
//! `S + m` is stored in `recording[m]`. If the sound written at index `k`
//! reappears in the input at index `k + D`, the recording holds the chirp
//! shifted by `D` samples and the correlation peak is at lag `D`. Recording and
//! playback start on the same frame, so the fade-out does not enter the delay.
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
//!
//! # Estimator
//!
//! See [`DelayEstimator`]: FFT cross-correlation with the chirp, the earliest
//! strong arrival, and consistency checks that turn transients and
//! out-of-window delays into NO_SIGNAL.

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

/// Extra recording beyond the requested search window. Arrivals found in this
/// margin are "beyond the window" and reported as NO_SIGNAL instead of being
/// mistaken for a peak at the window edge (QA H2).
pub const SEARCH_MARGIN_SECONDS: f64 = 0.020;

/// Below this confidence the result is NO_SIGNAL. QA measured at most 5.3 for
/// Gaussian noise over 200 seeds.
pub const MIN_CONFIDENCE: f32 = 8.0;
/// Recordings whose peak is below this (about -110 dBFS) are treated as silence.
pub const SILENCE_PEAK: f32 = 3e-6;
/// Upper bound reported for confidence (e.g. a noiseless digital loopback).
pub const MAX_CONFIDENCE: f32 = 1e6;

/// Earliest-arrival rule: the reported delay is the earliest correlation peak
/// whose magnitude is at least this fraction of the largest one (and itself
/// clears [`MIN_CONFIDENCE`]), so a strong echo cannot hide the direct path
/// (QA M3).
pub const EARLY_ARRIVAL_FRACTION: f64 = 0.5;
/// The chirp is split into two halves (low and high band). Each half's
/// correlation must peak within this time of the full-chirp delay. 100 us is
/// 4.8 frames at 48 kHz: tight enough that transients (whose halves peak
/// hundreds of frames apart) fail, loose enough for 1000 ppm clock drift
/// (which separates the halves' peaks by ~3.8 frames through the chirp's
/// range/Doppler coupling) and for mild transducer dispersion.
pub const SUBSEG_AGREE_SECONDS: f64 = 100e-6;
/// Each half's correlation at the delay must be at least this fraction of
/// that half's largest correlation anywhere in the search range.
pub const SUBSEG_MIN_FRACTION: f64 = 0.5;
/// Each half's correlation at the delay must also carry at least this share
/// of the full correlation there, so a half that sees nothing at all (e.g. a
/// click whose response falls entirely outside one half's lag range) cannot
/// pass by default. 0.1 still accepts one band 20 dB weaker than the other.
pub const SUBSEG_MIN_SHARE: f64 = 0.1;
/// Length of the raised-cosine crossover between the two halves.
pub const SUBSEG_CROSSOVER_SECONDS: f64 = 0.004;
/// Normalised cross-correlation floor at the delay: |corr| / (|chirp| *
/// |recording window|). A clean chirp gives ~1, 0 dB SNR ~0.7, -15 dB SNR
/// ~0.17, a click ~0.02.
pub const MIN_NCC: f64 = 0.06;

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

/// Frames recorded beyond the search window (see [`SEARCH_MARGIN_SECONDS`]).
pub fn search_margin_frames(sample_rate: f64) -> usize {
    (SEARCH_MARGIN_SECONDS * sample_rate).ceil() as usize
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
    /// max_frames, mismatched buffers or a NULL input): report NO_SIGNAL.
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
    /// Frames still to wait (passthrough fading out) before the chirp and the
    /// recording start.
    pub(crate) pre_roll: u32,
    /// Frames since the chirp started (index into chirp and recording).
    pub(crate) pos: usize,
    pub(crate) record_len: usize,
    pub(crate) channel: usize,
    pub(crate) level: f32,
    /// Set when a block could not be processed normally.
    pub(crate) invalid: bool,
}

impl ActiveTest {
    /// Called by the audio thread at the start of every `process` call.
    /// Returns the test to run in this block, if any. A newly accepted test
    /// waits `pre_roll` frames before playing.
    #[inline]
    pub(crate) fn poll_audio(
        shared: &LatencyShared,
        current: Option<ActiveTest>,
        in_channels: usize,
        pre_roll: u32,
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
                        pre_roll,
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
        if (self.pre_roll > 0 || self.pos < self.record_len) && !self.invalid {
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

/// Why an analysis did not report a delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejection {
    /// The recording was (near) digital silence or shorter than the chirp.
    Silence,
    /// No correlation peak stood out from the rest ([`MIN_CONFIDENCE`]).
    LowConfidence,
    /// The arrival lies beyond the requested search window.
    BeyondWindow,
    /// The two halves of the chirp disagree on the delay (a transient such as
    /// a tap, click or step rather than the test signal).
    Inconsistent,
    /// The normalised correlation at the delay is below [`MIN_NCC`].
    LowCorrelation,
    /// The capture was disturbed (oversize block, NULL input) or cancelled.
    Disturbed,
}

/// Result of one analysis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DelayEstimate {
    /// True when the chirp was found and passed every check.
    pub detected: bool,
    /// Delay of the earliest strong arrival with sub-sample refinement, in
    /// frames. Meaningful only when `detected`.
    pub delay_frames: f64,
    /// Correlation magnitude at the reported (or rejected) arrival / RMS of
    /// the rest of the correlation.
    pub confidence: f32,
    /// Linear peak of the recording.
    pub recorded_peak: f32,
    /// Why the chirp was not reported (None when `detected`).
    pub rejection: Option<Rejection>,
}

impl DelayEstimate {
    fn rejected(why: Rejection, confidence: f32, recorded_peak: f32) -> Self {
        Self {
            detected: false,
            delay_frames: 0.0,
            confidence,
            recorded_peak,
            rejection: Some(why),
        }
    }
}

/// FFT cross-correlation delay estimator.
///
/// The chirp is split (with a short raised-cosine crossover) into a first and
/// a second half, `A + B = chirp`. One forward FFT of the recording and one
/// inverse FFT per half give both halves' correlations; their sum is the
/// full-chirp correlation. Then:
///
/// 1. The full correlation's largest peak must stand out from the rest
///    ([`MIN_CONFIDENCE`]).
/// 2. The reported arrival is the *earliest* local peak of |corr| that reaches
///    [`EARLY_ARRIVAL_FRACTION`] of the largest and itself clears
///    [`MIN_CONFIDENCE`] (direct path before echoes), at least ~0.5 ms
///    before the largest peak (closer ripples belong to the same arrival).
///    The chirp's own autocorrelation sidelobes are below -13 dB, far under
///    50%.
/// 3. It must lie inside the requested window (the recording extends a
///    margin past it, so a just-too-late arrival is seen and rejected instead
///    of leaking in at the window edge).
/// 4. Each half's correlation must peak near the same lag
///    ([`SUBSEG_AGREE_SECONDS`]) with at least [`SUBSEG_MIN_FRACTION`] of
///    that half's largest value and [`SUBSEG_MIN_SHARE`] of the full
///    correlation there. A real chirp lights up both halves at the
///    same lag; a tap, click or DC step correlates with one region of the
///    chirp (one half, or the halves at lags far apart).
/// 5. The normalised correlation at the arrival must reach [`MIN_NCC`].
///
/// Everything (FFT plans, spectra, work buffers) is created in
/// [`DelayEstimator::new`]; [`DelayEstimator::estimate`] does not allocate.
/// Runs on the control thread only.
pub struct DelayEstimator {
    fft_len: usize,
    chirp_len: usize,
    max_record_len: usize,
    /// Correlation points within this many lags of a peak are excluded from
    /// the "rest of the correlation" RMS (main lobe and near side lobes).
    exclude_radius: usize,
    /// [`SUBSEG_AGREE_SECONDS`] in frames.
    agree_frames: f64,
    /// sqrt of the chirp's energy (for the normalised correlation).
    chirp_norm: f64,
    fwd: Arc<dyn RealToComplex<f64>>,
    inv: Arc<dyn ComplexToReal<f64>>,
    /// Conjugate spectra of the two halves.
    half_spectrum_conj: [Vec<Complex<f64>>; 2],
    /// Input of the forward FFT; afterwards the full correlation.
    time: Vec<f64>,
    spectrum: Vec<Complex<f64>>,
    spectrum_tmp: Vec<Complex<f64>>,
    /// Correlations of the two halves.
    half_corr: [Vec<f64>; 2],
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

/// Parabolic interpolation of the peak at `i` of `y(i-1), y(i), y(i+1)`
/// (already sign-corrected so the peak is a maximum). Offset in [-0.5, 0.5].
fn parabolic(ym: f64, y0: f64, yp: f64) -> f64 {
    let denom = ym - 2.0 * y0 + yp;
    if denom < 0.0 {
        (0.5 * (ym - yp) / denom).clamp(-0.5, 0.5)
    } else {
        0.0
    }
}

impl DelayEstimator {
    /// `chirp`: the reference signal. `max_record_len`: longest recording that
    /// will be analysed (max delay + search margin + chirp length).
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

        // Split weight: 1 in the first half, 0 in the second, raised-cosine
        // crossover around the middle. A = w * chirp, B = (1 - w) * chirp.
        let mid = chirp_len as f64 / 2.0;
        let xover = (SUBSEG_CROSSOVER_SECONDS * params.sample_rate).max(2.0);
        let weight = |j: usize| -> f64 {
            let t = (j as f64 - (mid - xover / 2.0)) / xover;
            if t <= 0.0 {
                1.0
            } else if t >= 1.0 {
                0.0
            } else {
                0.5 + 0.5 * (std::f64::consts::PI * t).cos()
            }
        };

        let mut time = fwd.make_input_vec();
        let mut scratch_fwd = fwd.make_scratch_vec();
        let mut half_spectrum = |first: bool| -> Vec<Complex<f64>> {
            time.fill(0.0);
            for (j, (t, &c)) in time.iter_mut().zip(chirp).enumerate() {
                let w = weight(j);
                *t = c as f64 * if first { w } else { 1.0 - w };
            }
            let mut spec = fwd.make_output_vec();
            fwd.process_with_scratch(&mut time, &mut spec, &mut scratch_fwd)
                .expect("buffer sizes come from the plan");
            spec.iter().map(|c| c.conj()).collect()
        };
        let half_spectrum_conj = [half_spectrum(true), half_spectrum(false)];

        let bandwidth = (params.f1 - params.f0).max(1.0);
        let exclude_radius = ((4.0 * params.sample_rate / bandwidth).ceil() as usize).max(16);
        let chirp_norm = chirp
            .iter()
            .map(|&c| (c as f64) * (c as f64))
            .sum::<f64>()
            .sqrt();

        Self {
            fft_len,
            chirp_len,
            max_record_len,
            exclude_radius,
            agree_frames: SUBSEG_AGREE_SECONDS * params.sample_rate,
            chirp_norm,
            spectrum: fwd.make_output_vec(),
            spectrum_tmp: fwd.make_output_vec(),
            half_corr: [inv.make_output_vec(), inv.make_output_vec()],
            scratch_inv: inv.make_scratch_vec(),
            fwd,
            inv,
            half_spectrum_conj,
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

    /// Find the chirp in `recording`, reporting only delays `<= max_lag`
    /// frames. Lags `0..=recording.len() - chirp_len` are searched (longer
    /// recordings are truncated to `max_record_len`); a recording should
    /// therefore cover `max_lag` plus a margin plus the chirp, so arrivals just
    /// beyond `max_lag` are recognised and rejected.
    pub fn estimate(&mut self, recording: &[f32], max_lag: usize) -> DelayEstimate {
        let rec = &recording[..recording.len().min(self.max_record_len)];
        let recorded_peak = rec
            .iter()
            .map(|x| if x.is_finite() { x.abs() } else { 0.0 })
            .fold(0.0f32, f32::max);
        if rec.len() < self.chirp_len || recorded_peak < SILENCE_PEAK {
            return DelayEstimate::rejected(Rejection::Silence, 0.0, recorded_peak);
        }
        let last_lag = rec.len() - self.chirp_len;
        let n = self.fft_len;

        // Correlations via FFT: x[l] = sum_j r[j + l] * h[j] for each half h.
        self.time.fill(0.0);
        for (t, &x) in self.time.iter_mut().zip(rec) {
            *t = if x.is_finite() { x as f64 } else { 0.0 };
        }
        self.fwd
            .process_with_scratch(&mut self.time, &mut self.spectrum, &mut self.scratch_fwd)
            .expect("buffer sizes come from the plan");
        for (conj, out) in self
            .half_spectrum_conj
            .iter()
            .zip(self.half_corr.iter_mut())
        {
            for ((d, s), c) in self.spectrum_tmp.iter_mut().zip(&self.spectrum).zip(conj) {
                *d = s * c;
            }
            // The DC and Nyquist bins of a real signal's spectrum must be real
            // for the inverse transform; rounding can leave a tiny imaginary
            // part that realfft would reject.
            self.spectrum_tmp[0].im = 0.0;
            if let Some(last) = self.spectrum_tmp.last_mut() {
                last.im = 0.0;
            }
            self.inv
                .process_with_scratch(&mut self.spectrum_tmp, out, &mut self.scratch_inv)
                .expect("buffer sizes come from the plan");
        }
        // Full-chirp correlation (unnormalised; the scale cancels in every
        // ratio below except the NCC, which accounts for it).
        let [ca, cb] = &self.half_corr;
        for ((t, a), b) in self.time.iter_mut().zip(ca).zip(cb) {
            *t = a + b;
        }
        let corr = &self.time;
        let at = |c: &[f64], lag: isize| c[lag.rem_euclid(n as isize) as usize];

        // 1. Largest peak and the RMS of the rest.
        let (mut max_lag_found, mut peak_abs) = (0usize, 0.0f64);
        for (lag, v) in corr[..=last_lag].iter().enumerate() {
            if v.abs() > peak_abs {
                peak_abs = v.abs();
                max_lag_found = lag;
            }
        }
        if peak_abs.is_nan() || peak_abs <= 0.0 {
            return DelayEstimate::rejected(Rejection::Silence, 0.0, recorded_peak);
        }
        let lo = max_lag_found.saturating_sub(self.exclude_radius);
        let hi = (max_lag_found + self.exclude_radius).min(last_lag);
        let (mut sumsq, mut count) = (0.0f64, 0usize);
        for (lag, v) in corr[..=last_lag].iter().enumerate() {
            if lag < lo || lag > hi {
                sumsq += v * v;
                count += 1;
            }
        }
        let rms = if count == 0 {
            0.0
        } else {
            (sumsq / count as f64).sqrt()
        };
        let conf_of = |v: f64| -> f32 {
            if rms <= 0.0 {
                MAX_CONFIDENCE
            } else {
                ((v / rms) as f32).min(MAX_CONFIDENCE)
            }
        };
        if conf_of(peak_abs) < MIN_CONFIDENCE {
            return DelayEstimate::rejected(
                Rejection::LowConfidence,
                conf_of(peak_abs),
                recorded_peak,
            );
        }

        // 2. Earliest strong arrival: first local maximum of |corr| that is
        // both >= half the largest peak and individually significant. Only
        // peaks outside the largest peak's main lobe count as separate
        // arrivals: inside it, ripples of a lobe smeared by clock drift or
        // dispersion would otherwise be mistaken for an earlier arrival.
        let strong = (EARLY_ARRIVAL_FRACTION * peak_abs).max(MIN_CONFIDENCE as f64 * rms);
        let mut lag0 = max_lag_found;
        for lag in 0..max_lag_found.saturating_sub(self.exclude_radius) {
            let v = corr[lag].abs();
            if v >= strong
                && v >= at(corr, lag as isize - 1).abs()
                && v >= at(corr, lag as isize + 1).abs()
            {
                lag0 = lag;
                break;
            }
        }
        let confidence = conf_of(corr[lag0].abs());

        // Sub-sample refinement on the sign-corrected correlation. Neighbours
        // at lag -1 / last_lag + 1 come from the circular buffer (zero padding
        // makes them the true linear-correlation values).
        let refine = |c: &[f64], lag: usize| -> f64 {
            let s = c[lag].signum();
            let l = lag as isize;
            lag as f64 + parabolic(s * at(c, l - 1), s * c[lag], s * at(c, l + 1))
        };
        let delay_frames = refine(corr, lag0).max(0.0);

        // 3. Inside the requested window.
        if lag0 > max_lag || delay_frames > max_lag as f64 {
            return DelayEstimate::rejected(Rejection::BeyondWindow, confidence, recorded_peak);
        }

        // 4. Both halves agree on the delay.
        let radius = self.agree_frames.ceil() as isize + 1;
        for half in &self.half_corr {
            let half_peak = half[..=last_lag].iter().fold(0.0f64, |m, v| m.max(v.abs()));
            let (mut best, mut best_abs) = (lag0 as isize, -1.0f64);
            for l in lag0 as isize - radius..=lag0 as isize + radius {
                let v = at(half, l).abs();
                if v > best_abs {
                    best_abs = v;
                    best = l;
                }
            }
            let sub_delay = if best >= 0 {
                refine(half, best as usize)
            } else {
                best as f64
            };
            if (sub_delay - delay_frames).abs() > self.agree_frames
                || best_abs < SUBSEG_MIN_FRACTION * half_peak
                || best_abs < SUBSEG_MIN_SHARE * corr[lag0].abs()
            {
                return DelayEstimate::rejected(Rejection::Inconsistent, confidence, recorded_peak);
            }
        }

        // 5. Normalised correlation floor.
        let window_energy: f64 = rec[lag0..lag0 + self.chirp_len]
            .iter()
            .map(|&x| {
                let x = if x.is_finite() { x as f64 } else { 0.0 };
                x * x
            })
            .sum();
        // The inverse FFT is unnormalised: correlations are scaled by fft_len.
        let ncc = corr[lag0].abs()
            / (n as f64 * self.chirp_norm * window_energy.sqrt()).max(f64::MIN_POSITIVE);
        if ncc < MIN_NCC {
            return DelayEstimate::rejected(Rejection::LowCorrelation, confidence, recorded_peak);
        }

        DelayEstimate {
            detected: true,
            delay_frames,
            confidence,
            recorded_peak,
            rejection: None,
        }
    }
}

#[cfg(test)]
mod tests;
