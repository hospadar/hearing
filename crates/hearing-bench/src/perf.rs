//! `perf`: cost of `Engine::process`, the real-time hot path.
//!
//! For each input channel count and block size, an engine (2 output channels,
//! passthrough on, limiter riding a little, feedback guard on) processes
//! pre-generated noise for a fixed amount of audio; the best of several
//! repeats is reported as nanoseconds per frame. Two cases:
//!
//! * **steady**: gains at their targets (the normal state).
//! * **ramping**: the master gain changes every block, so every channel's
//!   gain is being re-targeted and ramped all the time (worst case).
//!
//! Only meaningful in a release build (`cargo run --release`).

use hearing_core::{Engine, EngineConfig};
use std::hint::black_box;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct PerfOptions {
    pub sample_rate: f64,
    pub channels: Vec<usize>,
    pub blocks: Vec<usize>,
    /// Seconds of audio processed per repeat.
    pub seconds: f64,
    pub repeats: usize,
}

impl Default for PerfOptions {
    fn default() -> Self {
        Self {
            sample_rate: 48_000.0,
            channels: vec![1, 2, 8],
            blocks: vec![64, 256],
            seconds: 2.0,
            repeats: 5,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PerfResult {
    pub in_channels: usize,
    pub block: usize,
    pub steady_ns_per_frame: f64,
    pub ramping_ns_per_frame: f64,
}

impl PerfResult {
    /// Fraction of real time used at `sample_rate` (steady case).
    pub fn load(&self, sample_rate: f64) -> f64 {
        self.steady_ns_per_frame * sample_rate / 1e9
    }
}

fn measure(opts: &PerfOptions, in_ch: usize, block: usize, ramping: bool) -> f64 {
    let out_ch = 2;
    let (mut engine, control) = Engine::new(EngineConfig {
        sample_rate: opts.sample_rate,
        in_channels: in_ch,
        out_channels: out_ch,
        max_frames: block,
    })
    .expect("valid config");
    control.set_passthrough_enabled(true);
    control.set_master_gain_db(10.0);
    for c in 0..in_ch {
        control.set_input_gain_db(c, -3.0 * c as f32);
    }
    engine.snap_to_targets();

    // One second of noise at about -12 dBFS per channel, cycled.
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let noise_frames = opts.sample_rate as usize;
    let noise: Vec<f32> = (0..noise_frames * in_ch)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            0.25 * (((seed >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0)
        })
        .collect();
    let mut out = vec![0.0f32; block * out_ch];
    let total_blocks = ((opts.seconds * opts.sample_rate) as usize / block).max(1);
    let usable = noise_frames / block * block;

    let mut best = f64::INFINITY;
    for _ in 0..opts.repeats.max(1) {
        let mut pos = 0;
        let t0 = Instant::now();
        for b in 0..total_blocks {
            if ramping {
                control.set_master_gain_db(if b % 2 == 0 { 10.0 } else { 9.0 });
            }
            let inp = &noise[pos * in_ch..(pos + block) * in_ch];
            engine.process(Some(black_box(inp)), &mut out, block);
            black_box(&mut out);
            pos += block;
            if pos >= usable {
                pos = 0;
            }
        }
        let ns = t0.elapsed().as_nanos() as f64 / (total_blocks * block) as f64;
        best = best.min(ns);
    }
    best
}

/// Run every configuration.
pub fn run(opts: &PerfOptions) -> Vec<PerfResult> {
    let mut results = Vec::new();
    for &in_ch in &opts.channels {
        for &block in &opts.blocks {
            results.push(PerfResult {
                in_channels: in_ch,
                block,
                steady_ns_per_frame: measure(opts, in_ch, block, false),
                ramping_ns_per_frame: measure(opts, in_ch, block, true),
            });
        }
    }
    results
}

/// Table for the CLI.
pub fn format(opts: &PerfOptions, results: &[PerfResult]) -> String {
    let mut s = String::new();
    if cfg!(debug_assertions) {
        s.push_str("WARNING: debug build; run with --release for meaningful numbers\n");
    }
    s.push_str(&format!(
        "Engine::process at {} Hz, 2 output channels, best of {} x {:.1} s\n",
        opts.sample_rate, opts.repeats, opts.seconds
    ));
    s.push_str("in ch  block  steady ns/frame  ramping ns/frame  steady CPU load\n");
    for r in results {
        s.push_str(&format!(
            "{:5}  {:5}  {:15.2}  {:16.2}  {:14.3}%\n",
            r.in_channels,
            r.block,
            r.steady_ns_per_frame,
            r.ramping_ns_per_frame,
            100.0 * r.load(opts.sample_rate)
        ));
    }
    s
}
