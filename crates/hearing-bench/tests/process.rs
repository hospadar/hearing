//! `process`: WAV round trip through the engine.

use hearing_bench::process::{process_file, read_wav, write_wav, ProcessOptions};
use std::path::PathBuf;

fn tmp(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("process_tests");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// A few seconds' worth of tones + noise peaking at about -6 dBFS (under the
/// -1 dBFS limiter ceiling), with a length that is not a multiple of any block.
fn test_signal(sr: f64, frames: usize) -> Vec<f32> {
    let mut seed = 0x1234_5678_9abc_def1u64;
    (0..frames)
        .map(|n| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let noise = ((seed >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0;
            let t = n as f64 / sr;
            let tone = 0.3 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()
                + 0.15 * (2.0 * std::f64::consts::PI * 3150.0 * t).sin();
            tone as f32 + 0.05 * noise
        })
        .collect()
}

fn spec(sr: u32, channels: u16, float: bool) -> hound::WavSpec {
    hound::WavSpec {
        channels,
        sample_rate: sr,
        bits_per_sample: if float { 32 } else { 16 },
        sample_format: if float {
            hound::SampleFormat::Float
        } else {
            hound::SampleFormat::Int
        },
    }
}

fn round_trip(float: bool, frames_per_block: usize, len: usize) {
    let sr = 48_000u32;
    let x = test_signal(sr as f64, len);
    let tag = format!(
        "{}_{frames_per_block}_{len}",
        if float { "f32" } else { "i16" }
    );
    let inp = tmp(&format!("in_{tag}.wav"));
    let out = tmp(&format!("out_{tag}.wav"));
    write_wav(&inp, spec(sr, 1, float), &x).unwrap();
    let report = process_file(&ProcessOptions {
        input: inp.clone(),
        output: out.clone(),
        frames: frames_per_block,
        gain_db: 0.0,
        float_output: false,
        feedback_guard: true,
    })
    .unwrap();
    assert_eq!(report.frames, len);
    assert_eq!(report.blocks, len.div_ceil(frames_per_block));

    let a = read_wav(&inp).unwrap();
    let b = read_wav(&out).unwrap();
    assert_eq!(b.spec, a.spec, "output format must match input");
    assert_eq!(b.samples.len(), a.samples.len(), "length must be preserved");
    // 0 dB, under the ceiling: the limiter is bit-transparent and the engine
    // has no algorithmic delay, so the samples match to within one LSB of the
    // file format (and in practice exactly).
    let tol = if float { 1e-6 } else { 1.0 / 32768.0 };
    let worst = a
        .samples
        .iter()
        .zip(&b.samples)
        .map(|(p, q)| (p - q).abs())
        .fold(0.0f32, f32::max);
    assert!(worst <= tol, "{tag}: max abs difference {worst}");
    // And the start of the file is not faded in.
    assert!((a.samples[1] - b.samples[1]).abs() <= tol);
}

#[test]
fn float_round_trip_is_transparent() {
    round_trip(true, 128, 48_000 + 77);
}

#[test]
fn int16_round_trip_is_transparent() {
    round_trip(false, 128, 48_000 + 77);
}

#[test]
fn other_block_sizes() {
    for b in [1usize, 64, 480, 4096] {
        round_trip(true, b, 10_007);
    }
}

#[test]
fn gain_is_applied() {
    let sr = 48_000u32;
    let x = test_signal(sr as f64, 9_600);
    let inp = tmp("gain_in.wav");
    let out = tmp("gain_out.wav");
    write_wav(&inp, spec(sr, 1, true), &x).unwrap();
    process_file(&ProcessOptions {
        input: inp,
        output: out.clone(),
        frames: 128,
        gain_db: -6.0,
        float_output: false,
        feedback_guard: true,
    })
    .unwrap();
    let y = read_wav(&out).unwrap().samples;
    let g = hearing_core::db_to_linear(-6.0);
    for (p, q) in x.iter().zip(&y) {
        assert!((p * g - q).abs() < 1e-5);
    }
}

#[test]
fn stereo_keeps_shape_and_loud_input_is_limited() {
    // Two channels at 0.8 each sum to 1.6 in the engine's mono path, well
    // over the -1 dBFS ceiling: the output must stay at or under it.
    let sr = 48_000u32;
    let mono = test_signal(sr as f64, 4_801);
    let stereo: Vec<f32> = mono.iter().flat_map(|&s| [s * 1.6, s * 1.6]).collect();
    let inp = tmp("stereo_in.wav");
    let out = tmp("stereo_out.wav");
    write_wav(&inp, spec(sr, 2, true), &stereo).unwrap();
    process_file(&ProcessOptions {
        input: inp,
        output: out.clone(),
        frames: 256,
        gain_db: 0.0,
        float_output: false,
        feedback_guard: true,
    })
    .unwrap();
    let y = read_wav(&out).unwrap();
    assert_eq!(y.spec.channels, 2);
    assert_eq!(y.samples.len(), stereo.len());
    let ceiling = hearing_core::db_to_linear(-1.0);
    assert!(y.samples.iter().all(|s| s.abs() <= ceiling + 1e-6));
}

#[test]
fn feedback_guard_trips_offline_unless_disabled() {
    // A 1 s full-scale tone at +20 dB drives the limiter ~20 dB: with the
    // guard on (default, as on a device) the output goes silent after the
    // hold time; with it off the whole file is limited but present.
    let sr = 48_000u32;
    let x: Vec<f32> = (0..48_000)
        .map(|n| 0.9 * (2.0 * std::f32::consts::PI * 300.0 * n as f32 / sr as f32).sin())
        .collect();
    let inp = tmp("guard_in.wav");
    write_wav(&inp, spec(sr, 1, true), &x).unwrap();
    for guard in [true, false] {
        let out = tmp(&format!("guard_out_{guard}.wav"));
        let report = process_file(&ProcessOptions {
            input: inp.clone(),
            output: out.clone(),
            frames: 128,
            gain_db: 20.0,
            float_output: false,
            feedback_guard: guard,
        })
        .unwrap();
        let y = read_wav(&out).unwrap().samples;
        let tail_peak = y[40_000..].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        let summary = report.stage_summaries.join(" ");
        if guard {
            assert!(summary.contains("FEEDBACK GUARD TRIPPED"), "{summary}");
            assert_eq!(tail_peak, 0.0);
        } else {
            assert!(summary.contains("no trip"), "{summary}");
            assert!(tail_peak > 0.8);
        }
    }
}

#[test]
fn missing_file_is_a_clear_error() {
    let e = process_file(&ProcessOptions {
        input: tmp("does_not_exist.wav"),
        output: tmp("never.wav"),
        frames: 128,
        gain_db: 0.0,
        float_output: false,
        feedback_guard: true,
    })
    .unwrap_err();
    assert!(e.contains("cannot open"), "{e}");
}
