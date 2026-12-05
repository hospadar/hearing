//! `simulate`: the latency test end to end, without audio hardware.
//!
//! The engine's output (channel 0) is fed back to its input through a
//! software FIFO delay line of exactly `delay_frames` frames, optionally
//! scaled by a path gain and with white noise added. Each `process` call pops
//! its input from the FIFO and pushes its output, so a sample handed to
//! `output` at frame index `k` returns at input index `k + delay_frames`: the
//! true delay is exactly `delay_frames` (see `hearing_core::latency` docs).
//! Causality requires the FIFO to hold at least one block, i.e.
//! `delay_frames >= frames`.

use hearing_core::latency::{MAX_DELAY_MS, MIN_DELAY_MS};
use hearing_core::{Engine, EngineConfig, LatencyResult, LatencyStatus};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy)]
pub struct SimulateOptions {
    pub sample_rate: f64,
    /// Block size passed to every `process` call.
    pub frames: usize,
    /// True loopback delay, frames.
    pub delay_frames: usize,
    /// White-noise RMS added at the input, dBFS (None = no noise).
    pub noise_db: Option<f32>,
    /// Gain of the loopback path, dB (models acoustic attenuation).
    pub path_gain_db: f32,
    /// Test signal peak level, dBFS.
    pub level_db: f32,
    /// Noise generator seed (deterministic).
    pub seed: u64,
}

impl SimulateOptions {
    /// Options for a delay given in milliseconds (rounded to whole frames).
    pub fn with_delay_ms(sample_rate: f64, frames: usize, delay_ms: f64) -> Self {
        Self {
            sample_rate,
            frames,
            delay_frames: (delay_ms * sample_rate / 1000.0).round() as usize,
            noise_db: None,
            path_gain_db: 0.0,
            level_db: -12.0,
            seed: 0x5eed_1234_abcd_0001,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SimulateReport {
    pub true_delay_frames: usize,
    pub result: LatencyResult,
    /// measured - true, frames (NaN unless Done).
    pub error_frames: f64,
    pub blocks: usize,
}

impl SimulateReport {
    /// Done and within one frame of the truth.
    pub fn passed(&self) -> bool {
        self.result.status == LatencyStatus::Done && self.error_frames.abs() <= 1.0
    }
}

/// xorshift64: deterministic, dependency-free noise.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    /// Uniform in [-1, 1).
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
}

/// Run one simulated latency measurement.
pub fn run(opts: &SimulateOptions) -> Result<SimulateReport, String> {
    let sr = opts.sample_rate;
    let b = opts.frames;
    let d = opts.delay_frames;
    if b == 0 {
        return Err("--frames must be at least 1".into());
    }
    if d < b {
        return Err(format!(
            "delay {d} frames is shorter than one block ({b} frames): a software loopback \
             cannot return audio within the same process() call. Use a delay >= {:.3} ms \
             or a smaller --frames.",
            b as f64 * 1000.0 / sr
        ));
    }
    let delay_ms = d as f64 * 1000.0 / sr;
    // Search window: the delay plus margin, within the engine's limits.
    let max_delay_ms = ((delay_ms * 1.25 + 20.0) as f32).max(MIN_DELAY_MS);
    if max_delay_ms > MAX_DELAY_MS {
        return Err(format!(
            "delay {delay_ms:.1} ms is too long: the engine searches at most {MAX_DELAY_MS} ms \
             (keep the delay below ~{:.0} ms)",
            (MAX_DELAY_MS - 20.0) / 1.25
        ));
    }

    let (mut engine, control) = Engine::new(EngineConfig {
        sample_rate: sr,
        in_channels: 1,
        out_channels: 1,
        max_frames: b,
    })
    .map_err(|e| format!("engine config rejected: {e}"))?;

    let path_gain = hearing_core::db_to_linear(opts.path_gain_db);
    // Uniform noise in [-a, a] has RMS a / sqrt(3).
    let noise_amp = opts
        .noise_db
        .map_or(0.0, |db| hearing_core::db_to_linear(db) * 3f32.sqrt());
    let mut rng = Rng::new(opts.seed);
    let mut fifo: VecDeque<f32> = std::iter::repeat_n(0.0, d).collect();
    let mut input = vec![0.0f32; b];
    let mut output = vec![0.0f32; b];

    if !control.latency_start(0, max_delay_ms, opts.level_db) {
        return Err("engine refused to start the latency test".into());
    }
    let max_blocks = (sr * 10.0) as usize / b + 1000;
    for blocks in 1..=max_blocks {
        for x in input.iter_mut() {
            let looped = fifo.pop_front().unwrap_or(0.0);
            let noise = if noise_amp > 0.0 {
                noise_amp * rng.next()
            } else {
                0.0
            };
            *x = path_gain * looped + noise;
        }
        engine.process(Some(&input), &mut output, b);
        fifo.extend(output.iter().copied());

        let r = control.latency_poll();
        if r.status != LatencyStatus::Running {
            let error_frames = if r.status == LatencyStatus::Done {
                r.delay_frames - d as f64
            } else {
                f64::NAN
            };
            return Ok(SimulateReport {
                true_delay_frames: d,
                result: r,
                error_frames,
                blocks,
            });
        }
    }
    Err("latency test did not finish (engine never left RUNNING)".into())
}
