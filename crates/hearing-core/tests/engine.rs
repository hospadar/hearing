//! Engine behaviour: signal path, controls, meters and robustness.

use hearing_core::{db_to_linear, ConfigError, Control, Engine, EngineConfig};

const SR: f64 = 48_000.0;
const IN: usize = 2;
const OUT: usize = 3;
const MAX: usize = 512;
/// Longer than the 5 ms gain ramp (240 frames at 48 kHz).
const SETTLE: usize = 1024;

fn engine() -> (Engine, Control) {
    Engine::new(EngineConfig {
        sample_rate: SR,
        in_channels: IN,
        out_channels: OUT,
        max_frames: MAX,
    })
    .unwrap()
}

/// Feed constant per-channel values for `frames` frames (in blocks of MAX)
/// and return the last output frame.
fn run_dc(engine: &mut Engine, values: [f32; IN], frames: usize) -> Vec<f32> {
    let mut out = vec![0.0; MAX * OUT];
    let input: Vec<f32> = (0..MAX).flat_map(|_| values).collect();
    let mut left = frames;
    let mut n = 0;
    while left > 0 {
        n = left.min(MAX);
        engine.process(Some(&input[..n * IN]), &mut out[..n * OUT], n);
        left -= n;
    }
    out[(n - 1) * OUT..n * OUT].to_vec()
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-5 * b.abs().max(1e-3)
}

/// Unity master gain and a 0 dBFS ceiling make the arithmetic easy to check.
fn unity(control: &Control) {
    control.set_passthrough_enabled(true);
    control.set_master_gain_db(0.0);
    control.set_limiter_ceiling_db(0.0);
}

#[test]
fn config_validation() {
    let ok = EngineConfig {
        sample_rate: SR,
        in_channels: 1,
        out_channels: 1,
        max_frames: 64,
    };
    assert!(Engine::new(ok).is_ok());
    let bad = |f: fn(&mut EngineConfig)| {
        let mut c = ok;
        f(&mut c);
        Engine::new(c).err()
    };
    assert_eq!(
        bad(|c| c.sample_rate = f64::NAN),
        Some(ConfigError::SampleRate)
    );
    assert_eq!(bad(|c| c.sample_rate = 0.0), Some(ConfigError::SampleRate));
    assert_eq!(bad(|c| c.in_channels = 0), Some(ConfigError::InChannels));
    assert_eq!(bad(|c| c.in_channels = 9), Some(ConfigError::InChannels));
    assert_eq!(bad(|c| c.out_channels = 0), Some(ConfigError::OutChannels));
    assert_eq!(bad(|c| c.out_channels = 9), Some(ConfigError::OutChannels));
    assert_eq!(bad(|c| c.max_frames = 0), Some(ConfigError::MaxFrames));
    assert!(bad(|c| {
        c.in_channels = 8;
        c.out_channels = 8;
    })
    .is_none());
}

#[test]
fn passthrough_off_is_silence() {
    let (mut e, c) = engine();
    // Initial state: passthrough disabled.
    let last = run_dc(&mut e, [0.5, -0.3], SETTLE);
    assert_eq!(last, vec![0.0; OUT]);
    // Disabling again after enabling fades to exact silence.
    unity(&c);
    assert!(run_dc(&mut e, [0.5, -0.3], SETTLE)[0] != 0.0);
    c.set_passthrough_enabled(false);
    assert_eq!(run_dc(&mut e, [0.5, -0.3], SETTLE), vec![0.0; OUT]);
}

#[test]
fn initial_master_gain_is_minus_20_db() {
    let (mut e, c) = engine();
    c.set_passthrough_enabled(true);
    let last = run_dc(&mut e, [0.5, 0.0], SETTLE);
    assert!(approx(last[0], 0.05), "{last:?}");
}

#[test]
fn sum_gain_mute_and_fan_out() {
    let (mut e, c) = engine();
    unity(&c);
    let last = run_dc(&mut e, [0.25, 0.125], SETTLE);
    assert!(last.iter().all(|&y| approx(y, 0.375)), "sum: {last:?}");

    c.set_input_muted(1, true);
    let last = run_dc(&mut e, [0.25, 0.125], SETTLE);
    assert!(last.iter().all(|&y| approx(y, 0.25)), "mute: {last:?}");

    c.set_input_muted(1, false);
    c.set_input_gain_db(0, -6.0);
    c.set_input_gain_db(1, 6.0);
    let expect = 0.25 * db_to_linear(-6.0) + 0.125 * db_to_linear(6.0);
    let last = run_dc(&mut e, [0.25, 0.125], SETTLE);
    assert!(last.iter().all(|&y| approx(y, expect)), "gains: {last:?}");

    c.set_master_gain_db(-12.0);
    let last = run_dc(&mut e, [0.25, 0.125], SETTLE);
    assert!(
        last.iter()
            .all(|&y| approx(y, expect * db_to_linear(-12.0))),
        "master: {last:?}"
    );

    // Out-of-range channel and NaN are ignored.
    c.set_input_gain_db(7, 30.0);
    c.set_input_muted(5, true);
    c.set_master_gain_db(f32::NAN);
    let last2 = run_dc(&mut e, [0.25, 0.125], SETTLE);
    assert_eq!(last, last2);

    // Every output channel of every frame carries the same mono sample.
    let input: Vec<f32> = (0..MAX * IN)
        .map(|i| ((i * 7919) % 1000) as f32 / 4000.0)
        .collect();
    let mut out = vec![0.0; MAX * OUT];
    e.process(Some(&input), &mut out, MAX);
    for frame in out.chunks_exact(OUT) {
        assert!(frame.iter().all(|&y| y == frame[0]));
    }
}

#[test]
fn gain_clamping() {
    let (mut e, c) = engine();
    unity(&c);
    c.set_master_gain_db(100.0); // clamped to +30 dB
    let last = run_dc(&mut e, [0.001, 0.0], SETTLE);
    assert!(approx(last[0], 0.001 * db_to_linear(30.0)), "{last:?}");
    c.set_master_gain_db(f32::NEG_INFINITY); // clamped to -60 dB
                                             // The jump to 0.5 input hits the limiter while the +30 dB gain ramps
                                             // down; allow 1 s for its 50 ms release to recover fully.
    let last = run_dc(&mut e, [0.5, 0.0], 48_000);
    assert!(approx(last[0], 0.5 * db_to_linear(-60.0)), "{last:?}");
    c.set_limiter_ceiling_db(-100.0); // clamped to -40 dBFS
    c.set_master_gain_db(0.0);
    let last = run_dc(&mut e, [0.5, 0.0], SETTLE);
    assert!(
        last[0] <= db_to_linear(-40.0) && last[0] > 0.0099,
        "{last:?}"
    );
}

#[test]
fn gain_changes_are_ramped() {
    let (mut e, c) = engine();
    unity(&c);
    c.set_master_gain_db(-60.0);
    run_dc(&mut e, [0.5, 0.0], SETTLE);
    c.set_master_gain_db(0.0);
    let input: Vec<f32> = (0..MAX).flat_map(|_| [0.5f32, 0.0]).collect();
    let mut out = vec![0.0; MAX * OUT];
    e.process(Some(&input), &mut out, MAX);
    let mono: Vec<f32> = out.chunks(OUT).map(|f| f[0]).collect();
    let ramp_len = (0.005 * SR) as usize; // 240
                                          // No click: the largest per-sample step is the linear ramp increment.
    let max_step = mono
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    assert!(max_step <= 0.5 / ramp_len as f32 * 1.01, "step {max_step}");
    // And it gets there within the ramp.
    assert!(approx(mono[ramp_len], 0.5), "{}", mono[ramp_len]);
    assert!(mono[ramp_len / 2] < 0.3);
}

#[test]
fn non_finite_and_huge_input() {
    let (mut e, c) = engine();
    unity(&c);
    c.set_limiter_ceiling_db(-1.0);
    let ceiling = db_to_linear(-1.0);
    // Channel 0 non-finite, channel 1 a small valid signal.
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let last = run_dc(&mut e, [bad, 0.1], SETTLE);
        assert!(last.iter().all(|y| approx(*y, 0.1)), "{bad}: {last:?}");
    }
    // Huge finite values never produce non-finite or over-ceiling output.
    let input: Vec<f32> = [f32::MAX, -f32::MAX, f32::NAN, 1e30, f32::MIN_POSITIVE / 2.0]
        .into_iter()
        .cycle()
        .take(MAX * IN)
        .collect();
    let mut out = vec![0.0; MAX * OUT];
    c.set_master_gain_db(30.0);
    c.set_input_gain_db(0, 30.0);
    c.set_input_gain_db(1, 30.0);
    for _ in 0..10 {
        e.process(Some(&input), &mut out, MAX);
        assert!(out.iter().all(|y| y.is_finite() && y.abs() <= ceiling));
    }
    let m = c.meters();
    assert!(m.input_peak.iter().all(|p| p.is_finite()));
    assert!(m.input_rms.iter().all(|p| p.is_finite()));
    assert!(m.limiter_reduction_db > 0.0 && m.limiter_reduction_db.is_finite());
}

#[test]
fn null_input_is_silence() {
    let (mut e, c) = engine();
    unity(&c);
    run_dc(&mut e, [0.5, 0.5], SETTLE);
    let mut out = vec![1.0; MAX * OUT];
    for _ in 0..4 {
        e.process(None, &mut out, MAX);
    }
    assert!(out.iter().all(|&y| y == 0.0));
    // An input slice shorter than frames * in_channels is also silence.
    let short = vec![0.5f32; 10];
    e.process(Some(&short), &mut out, MAX);
    assert!(out.iter().all(|&y| y == 0.0));
}

#[test]
fn oversized_or_mismatched_blocks_give_silence() {
    let (mut e, c) = engine();
    unity(&c);
    let frames = MAX + 1;
    let input = vec![0.5f32; frames * IN];
    let mut out = vec![7.0f32; frames * OUT];
    e.process(Some(&input), &mut out, frames);
    assert!(out.iter().all(|&y| y == 0.0));
    // Output shorter than frames * out_channels: fill what exists, no panic.
    let mut short = vec![7.0f32; 5];
    e.process(Some(&input), &mut short, 100);
    assert!(short.iter().all(|&y| y == 0.0));
    // usize::MAX frames must not overflow or panic.
    let mut out2 = vec![7.0f32; 4];
    e.process(None, &mut out2, usize::MAX);
    assert!(out2.iter().all(|&y| y == 0.0));
    // Zero frames is a no-op.
    e.process(None, &mut [], 0);
    // Frame counting includes every call.
    let m = c.meters();
    // (The counter wraps; usize::MAX frames is not a realistic call.)
    assert_eq!(
        m.frames_processed,
        ((frames + 100) as u64).wrapping_add(usize::MAX as u64)
    );
}

#[test]
fn limiter_in_path() {
    let (mut e, c) = engine();
    c.set_passthrough_enabled(true);
    c.set_master_gain_db(30.0);
    c.set_limiter_ceiling_db(-6.0);
    let ceiling = db_to_linear(-6.0);
    let input: Vec<f32> = (0..MAX)
        .flat_map(|n| {
            let s = (2.0 * std::f32::consts::PI * 1000.0 * n as f32 / SR as f32).sin();
            [s, s]
        })
        .collect();
    let mut out = vec![0.0; MAX * OUT];
    let mut peak = 0.0f32;
    for _ in 0..50 {
        e.process(Some(&input), &mut out, MAX);
        peak = out.iter().fold(peak, |m, y| m.max(y.abs()));
    }
    assert!(peak <= ceiling, "{peak} > {ceiling}");
    assert!(peak > 0.9 * ceiling);
    let m = c.meters();
    assert!(m.limiter_reduction_db > 30.0, "{m:?}");
    assert!(m.output_peak <= ceiling);
}

#[test]
fn meters_peak_rms_and_reset() {
    let (mut e, c) = engine();
    let input: Vec<f32> = (0..MAX)
        .flat_map(|n| {
            let s = 0.5 * (2.0 * std::f32::consts::PI * 750.0 * n as f32 / SR as f32).sin();
            [s, 0.25]
        })
        .collect();
    let mut out = vec![0.0; MAX * OUT];
    for _ in 0..20 {
        e.process(Some(&input), &mut out, MAX);
    }
    let m = c.meters();
    assert!((m.input_peak[0] - 0.5).abs() < 1e-3, "{m:?}");
    assert!((m.input_rms[0] - 0.5 / 2f32.sqrt()).abs() < 1e-3, "{m:?}");
    assert!((m.input_peak[1] - 0.25).abs() < 1e-6);
    assert!((m.input_rms[1] - 0.25).abs() < 1e-6);
    assert!(m.input_peak[2..].iter().all(|&p| p == 0.0));
    assert_eq!(m.output_peak, 0.0); // passthrough is off initially
    assert_eq!(m.limiter_reduction_db, 0.0);
    assert_eq!(m.frames_processed, 20 * MAX as u64);

    // Read-and-reset: a quieter block afterwards shows only the new level.
    let quiet: Vec<f32> = (0..MAX).flat_map(|_| [0.01f32, 0.0]).collect();
    e.process(Some(&quiet), &mut out, MAX);
    let m = c.meters();
    assert!((m.input_peak[0] - 0.01).abs() < 1e-6, "{m:?}");
    assert_eq!(m.input_peak[1], 0.0);
    assert_eq!(m.frames_processed, 21 * MAX as u64);
}

#[test]
fn halves_are_send_and_sync() {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    assert_send::<Engine>();
    assert_send::<Control>();
    assert_sync::<Control>();
}

#[test]
fn threaded_smoke() {
    // Audio on one thread, control hammering setters/meters/latency on another.
    let (mut e, c) = engine();
    let c = std::sync::Arc::new(c);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let audio = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let input = vec![0.1f32; MAX * IN];
            let mut out = vec![0.0; MAX * OUT];
            let mut blocks = 0u64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                e.process(Some(&input), &mut out, MAX);
                blocks += 1;
            }
            blocks
        })
    };
    for i in 0..2000 {
        c.set_passthrough_enabled(i % 2 == 0);
        c.set_master_gain_db((i % 50) as f32 - 40.0);
        c.set_input_muted(i % IN, i % 3 == 0);
        let _ = c.meters();
        if i % 100 == 0 {
            c.latency_start(0, 50.0, -20.0);
        }
        if i % 150 == 0 {
            c.latency_cancel();
        }
        let _ = c.latency_poll();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(audio.join().unwrap() > 0);
}
