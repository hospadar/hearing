//! End-to-end latency test: drive the audio loop with a FIFO delay line
//! between output and input and check the reported delay.
//!
//! The FIFO starts with `L` zeros and must hold at least one block
//! (`L >= max block size`). Each `process` call pops its input from the FIFO
//! and pushes its output, so the sample handed to `output` at frame index `k`
//! comes back at input frame index `k + L`: the true delay is exactly `L`
//! frames, whatever the block sizes. `L = B` with a constant block size `B` is
//! the "output fed back as the next call's input" case.

use hearing_core::{Control, Engine, EngineConfig, LatencyResult, LatencyStatus};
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
            self.fifo.push_back(self.output[f * OUT]);
        }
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
    assert_eq!(r.status, LatencyStatus::Done, "{what}: {r:?}");
    assert!(
        (r.delay_frames - truth as f64).abs() < 0.5,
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
fn passthrough_suppressed_during_test_and_restored() {
    let mut l = Loop::new(256, 256);
    l.path_gain = 0.0; // open loop so the output is just what we play
    l.control.set_passthrough_enabled(true);
    l.control.set_master_gain_db(0.0);
    l.control.set_limiter_ceiling_db(0.0);
    // Constant 0.25 on channel 0 via a custom input: use the engine directly.
    let input: Vec<f32> = (0..256).flat_map(|_| [0.25f32, 0.0]).collect();
    let mut out = vec![0.0f32; 256 * OUT];
    for _ in 0..4 {
        l.engine.process(Some(&input), &mut out, 256);
    }
    assert!((out[0] - 0.25).abs() < 1e-6);
    assert!(l.control.latency_start(REC_CH, 50.0, -6.0));
    // Run until the chirp has finished (80 ms) but recording continues.
    for _ in 0..20 {
        l.engine.process(Some(&input), &mut out, 256);
    }
    // 20 blocks = 5120 frames > chirp (3840): output is silent (no passthrough).
    assert!(
        out.iter().all(|&y| y == 0.0),
        "passthrough leaked during test"
    );
    let mut status = LatencyStatus::Running;
    for _ in 0..20 {
        l.engine.process(Some(&input), &mut out, 256);
        status = l.control.latency_poll().status;
    }
    assert_eq!(status, LatencyStatus::NoSignal);
    assert!(
        (out[out.len() - 2] - 0.25).abs() < 1e-6,
        "passthrough not restored"
    );
}
