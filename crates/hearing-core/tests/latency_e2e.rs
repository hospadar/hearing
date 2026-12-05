//! End-to-end latency test: drive the audio loop with a FIFO delay line
//! between output and input and check the reported delay.
//!
//! The FIFO starts with `L` zeros and must hold at least one block
//! (`L >= max block size`). Each `process` call pops its input from the FIFO
//! and pushes its output, so the sample handed to `output` at frame index `k`
//! comes back at input frame index `k + L`: the true delay is exactly `L`
//! frames, whatever the block sizes. `L = B` with a constant block size `B` is
//! the "output fed back as the next call's input" case. An optional
//! windowed-sinc fractional delay in the path adds a known non-integer part.

use hearing_core::{Control, Engine, EngineConfig, LatencyResult, LatencyStatus, Rejection};
use std::collections::VecDeque;

const SR: f64 = 48_000.0;
const IN: usize = 2;
const OUT: usize = 2;
/// The loopback is wired from output channel 0 to this input channel.
const REC_CH: usize = 1;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
}

struct Loop {
    engine: Engine,
    control: Control,
    fifo: VecDeque<f32>,
    rng: Rng,
    /// Gain of the loopback path (models acoustic attenuation).
    path_gain: f32,
    /// Uniform noise amplitude added on the recorded channel.
    noise: f32,
    /// Fractional-delay FIR in the loop path (empty = none) and its history.
    fir: Vec<f32>,
    hist: VecDeque<f32>,
    input: Vec<f32>,
    output: Vec<f32>,
}

impl Loop {
    fn new(max_frames: usize, delay: usize) -> Self {
        let (engine, control) = Engine::new(EngineConfig {
            sample_rate: SR,
            in_channels: IN,
            out_channels: OUT,
            max_frames,
        })
        .unwrap();
        Self {
            engine,
            control,
            fifo: std::iter::repeat(0.0).take(delay).collect(),
            rng: Rng(0xdead_beef_1234_5678),
            path_gain: 1.0,
            noise: 0.0,
            fir: Vec::new(),
            hist: VecDeque::new(),
            input: vec![0.0; max_frames * IN],
            output: vec![0.0; max_frames * OUT],
        }
    }

    fn block(&mut self, n: usize) {
        assert!(self.fifo.len() >= n, "FIFO must hold at least one block");
        for f in 0..n {
            let looped = self.fifo.pop_front().unwrap();
            // Channel 0: unrelated noise. Channel 1: the loopback.
            self.input[f * IN] = 0.05 * self.rng.next();
            self.input[f * IN + REC_CH] = self.path_gain * looped + self.noise * self.rng.next();
        }
        self.engine
            .process(Some(&self.input[..n * IN]), &mut self.output[..n * OUT], n);
        for f in 0..n {
            let y = self.output[f * OUT];
            let y = if self.fir.is_empty() {
                y
            } else {
                self.hist.pop_back();
                self.hist.push_front(y);
                self.fir.iter().zip(&self.hist).map(|(h, x)| h * x).sum()
            };
            self.fifo.push_back(y);
        }
    }

    /// Put a windowed-sinc fractional delay of `centre + frac` frames in the
    /// path (`centre` = 23 for 48 taps).
    fn with_fractional_delay(mut self, frac: f64) -> Self {
        let taps = 48;
        let centre = (taps / 2 - 1) as f64;
        self.fir = (0..taps)
            .map(|k| {
                let x = k as f64 - centre - frac;
                let sinc = if x.abs() < 1e-12 {
                    1.0
                } else {
                    (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
                };
                // Blackman window centred on the fractional position.
                let w = 2.0 * std::f64::consts::PI * (k as f64 - frac + 0.5) / taps as f64;
                let win = 0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos();
                (sinc * win) as f32
            })
            .collect();
        self.hist = std::iter::repeat(0.0).take(taps).collect();
        self
    }

    /// Run blocks (cycling through `sizes`) until the test finishes.
    fn measure(&mut self, sizes: &[usize], max_delay_ms: f32, level_db: f32) -> LatencyResult {
        assert!(self.control.latency_start(REC_CH, max_delay_ms, level_db));
        for &n in sizes.iter().cycle().take(100_000) {
            self.block(n);
            let r = self.control.latency_poll();
            if r.status != LatencyStatus::Running {
                return r;
            }
        }
        panic!("latency test did not finish");
    }
}

fn assert_delay(r: &LatencyResult, truth: usize, what: &str) {
    assert_delay_f(r, truth as f64, 0.05, what)
}

fn assert_delay_f(r: &LatencyResult, truth: f64, tol: f64, what: &str) {
    assert_eq!(r.status, LatencyStatus::Done, "{what}: {r:?}");
    assert!(
        (r.delay_frames - truth).abs() < tol,
        "{what}: reported {} frames, true delay {truth}: {r:?}",
        r.delay_frames
    );
    assert!((r.delay_ms - r.delay_frames * 1000.0 / SR).abs() < 1e-9);
    assert!(r.confidence >= 8.0);
}

#[test]
fn next_call_loopback_reports_one_block() {
    for b in [64usize, 128, 256, 480, 1024] {
        let mut l = Loop::new(b, b);
        l.control.set_passthrough_enabled(true);
        let r = l.measure(&[b], 200.0, -12.0);
        assert_delay(&r, b, &format!("block {b}, next-call loopback"));
    }
}

#[test]
fn longer_delay_lines() {
    for b in [64usize, 128, 256, 480, 1024] {
        let delay = b + 4_801; // ~100 ms extra
        let mut l = Loop::new(b, delay);
        let r = l.measure(&[b], 500.0, -12.0);
        assert_delay(&r, delay, &format!("block {b}, delay {delay}"));
    }
}

#[test]
fn irregular_block_sizes() {
    let sizes = [37usize, 512, 1, 300, 1024, 64, 999, 2, 480];
    for delay in [1024usize, 1500, 48_000, 90_000] {
        let mut l = Loop::new(1024, delay);
        l.control.set_passthrough_enabled(true);
        let r = l.measure(&sizes, 2000.0, -6.0);
        assert_delay(&r, delay, &format!("irregular, delay {delay}"));
    }
}

#[test]
fn attenuated_noisy_path_and_low_ceiling() {
    let mut l = Loop::new(256, 256 + 20_000);
    // A ceiling below the test level: the chirp is limited to 0.0316 at the
    // output, then attenuated x0.2 by the path, then buried in noise
    // (chirp/noise power ratio about -3 dB).
    l.path_gain = 0.2;
    l.noise = 0.01;
    l.control.set_limiter_ceiling_db(-30.0);
    let r = l.measure(&[256], 1000.0, -6.0);
    assert_delay(&r, 256 + 20_000, "attenuated + noisy + limited");
    assert!(r.recorded_peak > 0.0 && r.recorded_peak < 0.03, "{r:?}");
}

#[test]
fn delay_beyond_window_is_no_signal() {
    // 300 ms delay, 50 ms window: the chirp never arrives inside the window.
    let mut l = Loop::new(256, 14_400);
    l.noise = 0.01;
    let r = l.measure(&[256], 50.0, -6.0);
    assert_eq!(r.status, LatencyStatus::NoSignal, "{r:?}");
}

#[test]
fn disconnected_loop_is_no_signal() {
    let mut l = Loop::new(256, 256);
    l.path_gain = 0.0;
    let r = l.measure(&[256], 100.0, -6.0);
    assert_eq!(r.status, LatencyStatus::NoSignal);
    assert_eq!(r.recorded_peak, 0.0);
}

#[test]
fn control_flow() {
    let mut l = Loop::new(256, 256);
    let c = &l.control;
    assert_eq!(c.latency_poll().status, LatencyStatus::Idle);
    // Argument validation.
    assert!(!c.latency_start(IN, 100.0, -6.0));
    assert!(!c.latency_start(0, f32::NAN, -6.0));
    assert!(!c.latency_start(0, 100.0, f32::NAN));
    // Clamped (not rejected) out-of-range values.
    assert!(c.latency_start(REC_CH, 1e9, 0.0));
    assert!(
        !c.latency_start(REC_CH, 100.0, -6.0),
        "second start while running"
    );
    assert_eq!(c.latency_poll().status, LatencyStatus::Running);
    c.latency_cancel();
    assert_eq!(c.latency_poll().status, LatencyStatus::Idle);

    // Cancel mid-recording, then a fresh test still measures correctly.
    assert!(l.control.latency_start(REC_CH, 2000.0, -6.0));
    for _ in 0..20 {
        l.block(256);
    }
    assert_eq!(l.control.latency_poll().status, LatencyStatus::Running);
    l.control.latency_cancel();
    assert_eq!(l.control.latency_poll().status, LatencyStatus::Idle);
    for _ in 0..5 {
        l.block(256);
    }
    let r = l.measure(&[256], 100.0, -6.0);
    assert_delay(&r, 256, "after cancel");
    // The result is sticky until the next start.
    assert_eq!(l.control.latency_poll(), r);
    l.block(256);
    assert_eq!(l.control.latency_poll(), r);
    // And a second test works.
    let r2 = l.measure(&[256], 100.0, -6.0);
    assert_delay(&r2, 256, "second run");
}

#[test]
fn cancel_and_restart_between_blocks() {
    // Cancel + start without any audio in between: the audio thread must pick
    // up the new parameters (window 100 ms) and the old test must not leak.
    let mut l = Loop::new(256, 512);
    assert!(l.control.latency_start(REC_CH, 2000.0, -6.0));
    l.block(256);
    l.control.latency_cancel();
    let r = l.measure(&[256], 100.0, -6.0);
    assert_delay(&r, 512, "restart");
}

#[test]
fn oversized_block_during_test_is_no_signal() {
    let mut l = Loop::new(256, 256);
    assert!(l.control.latency_start(REC_CH, 100.0, -6.0));
    l.block(256);
    // A call with frames > max_frames disturbs the timeline.
    let mut big = vec![0.0f32; 300 * OUT];
    l.engine.process(None, &mut big, 300);
    let r = l.control.latency_poll();
    assert_eq!(r.status, LatencyStatus::NoSignal, "{r:?}");
}

#[test]
fn fractional_and_noisy_delays() {
    for (i, frac) in [0.0, 0.25, 0.5, 0.731].into_iter().enumerate() {
        let fifo = 256 + 1000 * i;
        let truth = fifo as f64 + 23.0 + frac;
        let mut l = Loop::new(256, fifo).with_fractional_delay(frac);
        let r = l.measure(&[256], 200.0, -12.0);
        assert_delay_f(&r, truth, 0.05, &format!("fractional {frac}"));
        // Noisy (-34 dBFS uniform noise vs a -12 dBFS chirp) and attenuated.
        let mut l = Loop::new(256, fifo).with_fractional_delay(frac);
        l.path_gain = 0.3;
        l.noise = 0.02;
        let r = l.measure(&[256, 100, 37], 200.0, -12.0);
        assert_delay_f(&r, truth, 0.15, &format!("fractional {frac}, noisy"));
    }
}

#[test]
fn null_input_during_capture_is_no_signal() {
    // hearing.h (QA S7): a NULL input block during the test ends it with
    // NO_SIGNAL rather than recording zeros.
    for at in [0usize, 3, 15] {
        let mut l = Loop::new(256, 256);
        assert!(l.control.latency_start(REC_CH, 100.0, -6.0));
        for _ in 0..at {
            l.block(256);
        }
        let mut out = vec![0.0f32; 256 * OUT];
        l.engine.process(None, &mut out, 256);
        // Finished at once (NULL block during pre-roll or capture).
        let r = l.control.latency_poll();
        assert_eq!(r.status, LatencyStatus::NoSignal, "at {at}: {r:?}");
        assert_eq!(r.rejection, Some(Rejection::Disturbed));
        // And the next test works.
        let r = l.measure(&[256], 100.0, -6.0);
        assert_delay(&r, 256, "after NULL");
    }
}

#[test]
fn latency_test_duration_is_reported() {
    for (max_ms, block) in [(50.0f32, 64usize), (500.0, 256), (2000.0, 480), (1e9, 128)] {
        let mut l = Loop::new(block, block);
        let frames = l.control.latency_test_frames(max_ms).unwrap();
        let dur = l.control.latency_test_duration(max_ms).unwrap();
        assert!((dur.as_secs_f64() - frames as f64 / SR).abs() < 1e-6);
        assert!(l.control.latency_start(REC_CH, max_ms, -6.0));
        let mut ran = 0;
        while l.control.latency_poll().status == LatencyStatus::Running {
            l.block(block);
            ran += block;
            assert!(
                ran <= frames + block,
                "{max_ms} ms: still running after {ran}"
            );
        }
        assert!(
            ran >= frames,
            "{max_ms} ms: finished after {ran} < {frames}"
        );
    }
    let l = Loop::new(64, 64);
    assert!(l.control.latency_test_frames(f32::NAN).is_none());
}

/// Output frames of the engine (channel 0) while feeding constant `dc` on
/// input channel 0 and silence on the recorded channel.
fn run_open_loop(l: &mut Loop, dc: f32, blocks: usize) -> Vec<f32> {
    let input: Vec<f32> = (0..256).flat_map(|_| [dc, 0.0f32]).collect();
    let mut out = vec![0.0f32; 256 * OUT];
    let mut y = Vec::new();
    for _ in 0..blocks {
        l.engine.process(Some(&input), &mut out, 256);
        y.extend(out.chunks(OUT).map(|f| f[0]));
    }
    y
}

#[test]
fn latency_test_disables_passthrough_for_good() {
    // QA C1: passthrough used to come back on when the test ended (howl with
    // the earbud held on the mic). Now it stays off however the test ends.
    for ending in ["done", "no signal", "cancel", "cancel before audio"] {
        let mut l = Loop::new(256, 256);
        l.control.set_passthrough_enabled(true);
        l.control.set_master_gain_db(0.0);
        l.control.set_limiter_ceiling_db(0.0);
        let y = run_open_loop(&mut l, 0.25, 60);
        assert!((y.last().unwrap() - 0.25).abs() < 1e-6);
        assert!(l.control.meters().passthrough_enabled);

        if ending == "cancel before audio" {
            assert!(l.control.latency_start(REC_CH, 50.0, -6.0));
            assert!(!l.control.meters().passthrough_enabled);
            l.control.latency_cancel();
        } else if ending == "cancel" {
            assert!(l.control.latency_start(REC_CH, 50.0, -6.0));
            run_open_loop(&mut l, 0.25, 5);
            l.control.latency_cancel();
        } else {
            if ending == "no signal" {
                l.path_gain = 0.0;
            }
            let r = l.measure(&[256], 50.0, -6.0);
            let want = if ending == "done" {
                LatencyStatus::Done
            } else {
                LatencyStatus::NoSignal
            };
            assert_eq!(r.status, want, "{ending}: {r:?}");
        }
        assert!(!l.control.meters().passthrough_enabled, "{ending}");
        // (If no audio ran during the test, the 5 ms fade-out happens now.)
        let y = run_open_loop(&mut l, 0.25, 100);
        assert!(y[..240].windows(2).all(|w| w[1] <= w[0]), "{ending}");
        assert!(
            y[240..].iter().all(|&v| v == 0.0),
            "{ending}: passthrough came back"
        );
        assert!(!l.control.meters().passthrough_enabled, "{ending}");
        // An explicit enable brings it back (slowly).
        l.control.set_passthrough_enabled(true);
        assert!(l.control.meters().passthrough_enabled);
        let y = run_open_loop(&mut l, 0.25, 60);
        assert!(
            y[..2400].iter().all(|v| v.abs() < 0.125),
            "{ending}: fast return"
        );
        assert!((y.last().unwrap() - 0.25).abs() < 1e-6, "{ending}");
    }
}

#[test]
fn enable_during_a_test_is_ignored() {
    let mut l = Loop::new(256, 256);
    l.control.set_passthrough_enabled(true);
    assert!(l.control.latency_start(REC_CH, 100.0, -6.0));
    // Before the audio thread has even picked the test up, and during it.
    l.control.set_passthrough_enabled(true);
    assert!(!l.control.meters().passthrough_enabled);
    for _ in 0..5 {
        l.block(256);
        l.control.set_passthrough_enabled(true);
        assert!(!l.control.meters().passthrough_enabled);
    }
    // Captured but not yet polled: still a test in flight.
    let mut r = l.control.latency_poll();
    while r.status == LatencyStatus::Running {
        l.block(256);
        l.control.set_passthrough_enabled(true);
        r = l.control.latency_poll();
    }
    assert_delay(&r, 256, "enable attempts during the test");
    assert!(!l.control.meters().passthrough_enabled);
    // After the result has been collected, an enable works.
    l.control.set_passthrough_enabled(true);
    assert!(l.control.meters().passthrough_enabled);
}

#[test]
fn passthrough_fades_out_before_the_chirp() {
    // QA L3: the chirp started while passthrough was still fading (peak
    // 0.82). Now the chirp starts only once the fade-out (5 ms) is complete,
    // and from then on the output is exactly the chirp.
    let mut l = Loop::new(256, 256);
    l.path_gain = 0.0; // open loop so the output is just what we play
    l.control.set_passthrough_enabled(true);
    l.control.set_master_gain_db(0.0);
    l.control.set_limiter_ceiling_db(0.0);
    let y = run_open_loop(&mut l, 0.4, 60);
    assert!((y.last().unwrap() - 0.4).abs() < 1e-6);
    let level = 10f32.powf(-6.0 / 20.0);
    assert!(l.control.latency_start(REC_CH, 50.0, -6.0));
    let y = run_open_loop(&mut l, 0.4, 30);
    let pre_roll = 240; // 5 ms
    let chirp = hearing_core::ChirpParams::for_sample_rate(SR).generate();
    // Fade: monotonically down from 0.4 to exactly 0 at the end of the
    // pre-roll, no chirp yet.
    assert!(
        y[..pre_roll].windows(2).all(|w| w[1] <= w[0]),
        "fade not monotonic"
    );
    assert!(
        y[0] > 0.39 && y[pre_roll - 1] == 0.0,
        "{} {}",
        y[0],
        y[pre_roll - 1]
    );
    // Chirp alone, sample-exact, then silence.
    for (j, &c) in chirp.iter().enumerate() {
        assert_eq!(y[pre_roll + j], c * level, "chirp sample {j}");
    }
    assert!(y[pre_roll + chirp.len()..].iter().all(|&v| v == 0.0));
    let peak = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    // Never the sum of both (QA saw 0.82).
    assert!(peak <= level.max(0.4) + 1e-6, "peak {peak}");
}
