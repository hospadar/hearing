//! Engine behaviour: signal path, controls, meters and robustness.

use hearing_core::{db_to_linear, ConfigError, Control, Engine, EngineConfig};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

const SR: f64 = 48_000.0;
const IN: usize = 2;
const OUT: usize = 3;
const MAX: usize = 512;
/// Longer than the slowest gain rise (200 ms) and fall (5 ms).
const SETTLE: usize = 14_400;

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

/// Run `frames` frames of `signal(frame_index)` on input channel 0 (channel 1
/// silent) through the engine in blocks of `block`; return output channel 0.
fn run_signal(
    engine: &mut Engine,
    start: usize,
    frames: usize,
    block: usize,
    signal: impl Fn(usize) -> f32,
) -> Vec<f32> {
    let mut y = Vec::with_capacity(frames);
    let mut input = vec![0.0f32; block * IN];
    let mut out = vec![0.0f32; block * OUT];
    let mut pos = 0;
    while pos < frames {
        let n = block.min(frames - pos);
        for f in 0..n {
            input[f * IN] = signal(start + pos + f);
            input[f * IN + 1] = 0.0;
        }
        engine.process(Some(&input[..n * IN]), &mut out[..n * OUT], n);
        y.extend(out[..n * OUT].chunks(OUT).map(|fr| fr[0]));
        pos += n;
    }
    y
}

fn sine(amp: f32, hz: f32) -> impl Fn(usize) -> f32 {
    move |n| amp * (2.0 * std::f32::consts::PI * hz * n as f32 / SR as f32).sin()
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() <= 1e-5 * b.abs().max(1e-3)
}

fn ms(frames: usize) -> f64 {
    frames as f64 * 1000.0 / SR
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
    assert!(!c.meters().passthrough_enabled);
    // Disabling again after enabling fades to exact silence.
    unity(&c);
    assert!(run_dc(&mut e, [0.5, -0.3], SETTLE)[0] != 0.0);
    assert!(c.meters().passthrough_enabled);
    c.set_passthrough_enabled(false);
    assert_eq!(run_dc(&mut e, [0.5, -0.3], SETTLE), vec![0.0; OUT]);
    assert!(!c.meters().passthrough_enabled);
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
    c.set_input_gain_db(0, f32::NAN);
    c.set_limiter_ceiling_db(f32::NAN);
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

// ---- Loudness safety: gain ramps (QA H3) -----------------------------------

/// Frames until |y| first reaches `level`, or None.
fn first_reach(y: &[f32], level: f32) -> Option<usize> {
    y.iter().position(|v| v.abs() >= level)
}

/// Set up `master_db`/`input_db` with passthrough off (silence), then enable
/// and return output channel 0 for 1 s of `signal`.
fn turn_on(input_db: f32, master_db: f32, signal: impl Fn(usize) -> f32) -> Vec<f32> {
    let (mut e, c) = engine();
    c.set_feedback_guard(false, 12.0, 250.0);
    c.set_input_gain_db(0, input_db);
    c.set_master_gain_db(master_db);
    run_signal(&mut e, 0, SETTLE, MAX, &signal);
    c.set_passthrough_enabled(true);
    run_signal(&mut e, SETTLE, 48_000, 128, &signal)
}

#[test]
fn turn_on_at_high_gain_is_slow_and_starts_inaudibly() {
    let half_ceiling = 0.5 * db_to_linear(-1.0);
    // Full-scale 1 kHz input: the worst realistic case (it overdrives the
    // limiter by 29 dB at +30 dB and by 59 dB at +60 dB total gain).
    for (input_db, master_db) in [(0.0, 30.0), (30.0, 30.0), (0.0, 0.0)] {
        let y = turn_on(input_db, master_db, sine(1.0, 1000.0));
        let total = input_db + master_db;
        let t = first_reach(&y, half_ceiling).expect("never got loud");
        println!(
            "turn-on at {total:+} dB total gain: half ceiling after {:.1} ms",
            ms(t)
        );
        assert!(
            ms(t) >= 50.0,
            "+{total} dB: half ceiling after {:.1} ms",
            ms(t)
        );
        // No audible step at the start: the first 5 ms stay below -80 dBFS.
        let start_peak = y[..240].iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(start_peak < 1e-4, "+{total} dB: start peak {start_peak}");
        // And it does get there within ~250 ms.
        assert!(ms(t) <= 250.0, "+{total} dB: too slow, {:.1} ms", ms(t));
    }
}

#[test]
fn upward_gain_step_at_high_gain_is_slow() {
    let half_ceiling = 0.5 * db_to_linear(-1.0);
    // (input dB, master before, master after, input amplitude): output starts
    // at -60 / -70 dBFS and ends far above the ceiling.
    for (input_db, m0, m1, amp) in [(0.0, -40.0, 30.0, 0.1), (30.0, -60.0, 30.0, 0.01)] {
        let (mut e, c) = engine();
        c.set_feedback_guard(false, 12.0, 250.0);
        c.set_input_gain_db(0, input_db);
        c.set_master_gain_db(m0);
        c.set_passthrough_enabled(true);
        let sig = sine(amp, 1000.0);
        let before = run_signal(&mut e, 0, SETTLE, MAX, &sig);
        assert!(before.iter().rev().take(480).all(|v| v.abs() < 0.01));
        c.set_master_gain_db(m1);
        let y = run_signal(&mut e, SETTLE, 48_000, 128, &sig);
        let t = first_reach(&y, half_ceiling).expect("never got loud");
        println!(
            "step {:+} -> {:+} dB total gain: half ceiling after {:.1} ms",
            input_db + m0,
            input_db + m1,
            ms(t)
        );
        assert!(ms(t) >= 50.0, "half ceiling after {:.1} ms", ms(t));
    }
    // Unmuting is an increase too.
    let (mut e, c) = engine();
    c.set_feedback_guard(false, 12.0, 250.0);
    c.set_input_gain_db(0, 30.0);
    c.set_master_gain_db(30.0);
    c.set_input_muted(0, true);
    c.set_passthrough_enabled(true);
    let sig = sine(1.0, 1000.0);
    assert!(run_signal(&mut e, 0, SETTLE, MAX, &sig)
        .iter()
        .all(|&v| v == 0.0));
    c.set_input_muted(0, false);
    let y = run_signal(&mut e, SETTLE, 48_000, 128, &sig);
    let t = first_reach(&y, half_ceiling).unwrap();
    println!(
        "unmute at +60 dB total gain: half ceiling after {:.1} ms",
        ms(t)
    );
    assert!(ms(t) >= 50.0, "unmute: {:.1} ms", ms(t));
}

#[test]
fn decreases_are_fast() {
    let sig = sine(1.0, 1000.0);
    // (what, action): each starts from +60 dB total gain, limiter saturated.
    type Action = fn(&Control);
    let actions: [(&str, Action, bool); 4] = [
        ("disable", |c| c.set_passthrough_enabled(false), true),
        ("mute", |c| c.set_input_muted(0, true), true),
        ("master -60 dB", |c| c.set_master_gain_db(-60.0), false),
        ("ceiling -40 dB", |c| c.set_limiter_ceiling_db(-40.0), false),
    ];
    for (what, act, to_silence) in actions {
        let (mut e, c) = engine();
        c.set_feedback_guard(false, 12.0, 250.0);
        c.set_input_gain_db(0, 30.0);
        c.set_master_gain_db(30.0);
        c.set_passthrough_enabled(true);
        run_signal(&mut e, 0, SETTLE, MAX, &sig);
        act(&c);
        let y = run_signal(&mut e, SETTLE, 4800, 128, &sig);
        if to_silence {
            // Exactly silent after at most 10 ms (5 ms fade + one block).
            let last_nonzero = y.iter().rposition(|&v| v != 0.0).map_or(0, |p| p + 1);
            println!("{what}: silent after {:.2} ms", ms(last_nonzero));
            assert!(
                ms(last_nonzero) <= 10.0,
                "{what}: {:.2} ms",
                ms(last_nonzero)
            );
        } else {
            // Below -20 dBFS within 10 ms.
            let quiet_from = y.iter().rposition(|v| v.abs() > 0.1).map_or(0, |p| p + 1);
            println!("{what}: below -20 dBFS after {:.2} ms", ms(quiet_from));
            assert!(ms(quiet_from) <= 10.0, "{what}: {:.2} ms", ms(quiet_from));
        }
    }
}

#[test]
fn ramps_are_click_free() {
    // Unity everything, DC input: the per-sample change during a rise or a
    // fall is a small fraction of the level.
    let (mut e, c) = engine();
    c.set_master_gain_db(0.0);
    c.set_limiter_ceiling_db(0.0);
    c.set_passthrough_enabled(true);
    let y = run_signal(&mut e, 0, 24_000, 64, |_| 0.5);
    let max_step = y
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    // A 150 ms rise in dB ends with steps of ~0.1 dB (1.2% of 0.5).
    assert!(max_step < 0.01, "rise step {max_step}");
    assert!(approx(*y.last().unwrap(), 0.5));
    c.set_passthrough_enabled(false);
    let y = run_signal(&mut e, 0, 480, 64, |_| 0.5);
    let max_step = y
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0, f32::max);
    // 5 ms linear fall: 0.5 / 240 per sample.
    assert!(max_step <= 0.5 / 240.0 * 1.01, "fall step {max_step}");
}

#[test]
fn snap_to_targets_skips_the_ramps() {
    let (mut e, c) = engine();
    unity(&c);
    c.set_input_gain_db(1, -6.0);
    e.snap_to_targets();
    let input: Vec<f32> = (0..MAX).flat_map(|_| [0.25f32, 0.5]).collect();
    let mut out = vec![0.0; MAX * OUT];
    e.process(Some(&input), &mut out, MAX);
    let expect = 0.25 + 0.5 * db_to_linear(-6.0);
    assert!(approx(out[0], expect), "{} vs {expect}", out[0]);
    c.set_passthrough_enabled(false);
    e.snap_to_targets();
    e.process(Some(&input), &mut out, MAX);
    assert!(out.iter().all(|&y| y == 0.0));
}

// ---- Robustness ------------------------------------------------------------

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
    // NULL input does not switch passthrough off.
    assert!(c.meters().passthrough_enabled);
}

#[test]
fn oversized_or_mismatched_blocks_give_silence_and_disable_passthrough() {
    let (mut e, c) = engine();
    unity(&c);
    run_dc(&mut e, [0.5, 0.0], SETTLE);
    let frames = MAX + 1;
    let input = vec![0.5f32; frames * IN];
    let mut out = vec![7.0f32; frames * OUT];
    e.process(Some(&input), &mut out, frames);
    assert!(out.iter().all(|&y| y == 0.0));
    // QA L2: passthrough is now off and stays off (no hard cut back up, and
    // no fade-out tail after the silent block).
    assert!(!c.meters().passthrough_enabled);
    let y = run_signal(&mut e, 0, SETTLE, MAX, |_| 0.5);
    assert!(y.iter().all(|&v| v == 0.0));
    // Only an explicit enable brings it back, slowly.
    c.set_passthrough_enabled(true);
    let y = run_signal(&mut e, 0, SETTLE, 128, |_| 0.5);
    assert!(ms(first_reach(&y, 0.25).unwrap()) >= 50.0);
    assert!(approx(*y.last().unwrap(), 0.5));

    // Output shorter than frames * out_channels: fill what exists, no panic.
    let mut short = vec![7.0f32; 5];
    e.process(Some(&input), &mut short, 100);
    assert!(short.iter().all(|&y| y == 0.0));
    assert!(!c.meters().passthrough_enabled);
    // usize::MAX frames must not overflow or panic.
    let mut out2 = vec![7.0f32; 4];
    e.process(None, &mut out2, usize::MAX);
    assert!(out2.iter().all(|&y| y == 0.0));
    // Zero frames is a no-op.
    e.process(None, &mut [], 0);
    // Frame counting includes every call (the counter wraps; usize::MAX
    // frames is not a realistic call).
    let m = c.meters();
    assert_eq!(
        m.frames_processed,
        ((3 * SETTLE + frames + 100) as u64).wrapping_add(usize::MAX as u64)
    );
}

#[test]
fn limiter_in_path() {
    let (mut e, c) = engine();
    // This test holds the limiter at 30+ dB of reduction for 0.5 s on
    // purpose, which is exactly what the feedback guard is for.
    c.set_feedback_guard(false, 12.0, 250.0);
    c.set_passthrough_enabled(true);
    c.set_master_gain_db(30.0);
    c.set_limiter_ceiling_db(-6.0);
    let ceiling = db_to_linear(-6.0);
    let y = run_signal(&mut e, 0, 48_000, MAX, sine(1.0, 1000.0));
    let peak = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak <= ceiling, "{peak} > {ceiling}");
    assert!(peak > 0.9 * ceiling);
    let m = c.meters();
    assert!(m.limiter_reduction_db > 30.0, "{m:?}");
    assert!(m.output_peak <= ceiling);
    assert_eq!(m.feedback_trips, 0);
}

// ---- Meters (QA L1) --------------------------------------------------------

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
    // Before any audio: all zero.
    let m = c.meters();
    assert_eq!(m.frames_processed, 0);
    assert_eq!(m.input_peak, [0.0; 8]);
    assert!(!m.passthrough_enabled);
    assert_eq!(m.feedback_trips, 0);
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

    // A second read with no audio in between reports zeros, not the old
    // values again; the frame total stays.
    for _ in 0..2 {
        let m = c.meters();
        assert_eq!(m.input_peak, [0.0; 8], "{m:?}");
        assert_eq!(m.input_rms, [0.0; 8], "{m:?}");
        assert_eq!(m.output_peak, 0.0);
        assert_eq!(m.limiter_reduction_db, 0.0);
        assert_eq!(m.frames_processed, 20 * MAX as u64);
    }

    // Read-and-reset: a quieter block afterwards shows only the new level.
    let quiet: Vec<f32> = (0..MAX).flat_map(|_| [0.01f32, 0.0]).collect();
    e.process(Some(&quiet), &mut out, MAX);
    let m = c.meters();
    assert!((m.input_peak[0] - 0.01).abs() < 1e-6, "{m:?}");
    assert_eq!(m.input_peak[1], 0.0);
    assert_eq!(m.frames_processed, 21 * MAX as u64);

    // Output peak and limiter reduction with passthrough on.
    c.set_feedback_guard(false, 12.0, 250.0);
    c.set_passthrough_enabled(true);
    c.set_master_gain_db(30.0);
    run_dc(&mut e, [0.5, 0.0], SETTLE);
    let m = c.meters();
    assert!(m.passthrough_enabled);
    assert!(
        m.output_peak > 0.8 && m.limiter_reduction_db > 20.0,
        "{m:?}"
    );
    let m = c.meters();
    assert_eq!((m.output_peak, m.limiter_reduction_db), (0.0, 0.0));
}

// ---- Feedback guard --------------------------------------------------------

/// Acoustic loop: engine output fed back to input channel 0 through a delay
/// of `delay` frames with gain `path`, plus a small noise floor.
struct FeedbackLoop {
    e: Engine,
    c: Control,
    fifo: std::collections::VecDeque<f32>,
    path: f32,
    rng: u64,
    /// Output channel 0 of every frame so far.
    y: Vec<f32>,
    block: usize,
}

impl FeedbackLoop {
    fn new(delay: usize, path_db: f32, block: usize) -> Self {
        let (e, c) = Engine::new(EngineConfig {
            sample_rate: SR,
            in_channels: 1,
            out_channels: 1,
            max_frames: block,
        })
        .unwrap();
        Self {
            e,
            c,
            fifo: std::iter::repeat(0.0).take(delay).collect(),
            path: db_to_linear(path_db),
            rng: 0x1234_5678,
            y: Vec::new(),
            block,
        }
    }
    fn noise(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        ((self.rng >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }
    /// One block; returns output of the block.
    fn step(&mut self) {
        let n = self.block;
        let mut input = vec![0.0f32; n];
        for x in input.iter_mut() {
            let fb = self.fifo.pop_front().unwrap();
            *x = self.path * fb + 1e-3 * self.noise(); // -60 dBFS room noise
        }
        let mut out = vec![0.0f32; n];
        self.e.process(Some(&input), &mut out, n);
        self.fifo.extend(out.iter().copied());
        self.y.extend_from_slice(&out);
    }
}

#[test]
fn feedback_guard_trips_on_a_howling_loop() {
    // Loop gain +20 dB: +30 dB engine gain, -10 dB acoustic path, 5 ms delay
    // (earbud held near the mic, or a loud wrong route).
    let mut l = FeedbackLoop::new(240, -10.0, 128);
    l.c.set_master_gain_db(30.0);
    l.c.set_passthrough_enabled(true);
    let threshold = 12.0;
    let hold_ms = 250.0;
    let (mut first_over, mut trip) = (None, None);
    for b in 0..(3 * 48_000 / 128) {
        l.step();
        let m = l.c.meters();
        if first_over.is_none() && m.limiter_reduction_db > threshold {
            first_over = Some(b);
        }
        if trip.is_none() && m.feedback_trips > 0 {
            trip = Some(b);
            assert!(!m.passthrough_enabled, "{m:?}");
        }
    }
    let (first_over, trip) = (first_over.unwrap(), trip.expect("guard never tripped"));
    let build_up = ms(first_over * 128);
    let held = ms((trip - first_over) * 128);
    println!("howl: limiter > {threshold} dB after {build_up:.1} ms, trip {held:.1} ms later");
    // Trips after the hold time (block resolution 2.7 ms).
    assert!(
        held >= hold_ms - 3.0 && held <= hold_ms + 10.0,
        "held {held} ms"
    );
    assert!(build_up < 300.0, "build-up {build_up} ms");
    // Silent within 10 ms of the trip and stays silent although the loop and
    // the room noise continue.
    let trip_frame = (trip + 1) * 128;
    let after = &l.y[trip_frame + 480..];
    assert!(
        after.iter().all(|&v| v == 0.0),
        "output not silent after trip"
    );
    let m = l.c.meters();
    assert_eq!(m.feedback_trips, 1);
    assert!(!m.passthrough_enabled);

    // The application may re-enable; the howl builds up again and trips again.
    l.c.set_passthrough_enabled(true);
    assert!(l.c.meters().passthrough_enabled);
    for _ in 0..(2 * 48_000 / 128) {
        l.step();
    }
    let m = l.c.meters();
    assert_eq!(m.feedback_trips, 2, "{m:?}");
    assert!(!m.passthrough_enabled);
}

#[test]
fn feedback_guard_fade_is_fast_mid_block() {
    // Large blocks (4096 frames = 85 ms): the trip happens mid-block and the
    // emergency fade must silence the output within 5 ms of it anyway.
    let mut l = FeedbackLoop::new(4096, -10.0, 4096);
    l.c.set_master_gain_db(30.0);
    l.c.set_feedback_guard(true, 12.0, 100.0);
    l.c.set_passthrough_enabled(true);
    for _ in 0..40 {
        l.step();
        if l.c.meters().feedback_trips > 0 {
            break;
        }
    }
    assert_eq!(l.c.meters().feedback_trips, 1);
    for _ in 0..3 {
        l.step();
    }
    // Find the last loud sample and the first exact-zero run after it.
    let loud_end = l.y.iter().rposition(|v| v.abs() > 0.3).unwrap();
    let silent_from = l.y.iter().rposition(|&v| v != 0.0).unwrap() + 1;
    println!(
        "mid-block trip: from loud to silent in {:.2} ms",
        ms(silent_from - loud_end)
    );
    assert!(ms(silent_from - loud_end) <= 5.5);
}

/// Speech-like bursts: syllables of 80-220 ms at a level that drives the
/// limiter 20-30 dB, separated by 40-150 ms pauses.
fn syllables(seed: u64, seconds: f64) -> Vec<f32> {
    let mut rng = seed;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng >> 11) as f64 / (1u64 << 53) as f64
    };
    let total = (seconds * SR) as usize;
    let mut x = Vec::with_capacity(total);
    while x.len() < total {
        let on = ((0.080 + 0.140 * next()) * SR) as usize;
        let off = ((0.040 + 0.110 * next()) * SR) as usize;
        let f0 = 120.0 + 100.0 * next();
        let amp = 0.3 + 0.5 * next();
        for i in 0..on {
            let t = i as f64 / SR;
            let env = (std::f64::consts::PI * i as f64 / on as f64).sin().sqrt();
            let v: f64 = (1..=6)
                .map(|h| (2.0 * std::f64::consts::PI * f0 * h as f64 * t).sin() / h as f64)
                .sum();
            x.push((amp * env * v * 0.5) as f32);
        }
        x.extend(std::iter::repeat(0.0f32).take(off));
    }
    x.truncate(total);
    x
}

#[test]
fn feedback_guard_ignores_bursty_speech_at_defaults() {
    for seed in [1u64, 2, 3, 4] {
        let x = syllables(seed, 10.0);
        let (mut e, c) = engine();
        c.set_master_gain_db(30.0);
        c.set_passthrough_enabled(true);
        let mut max_red = 0.0f32;
        let mut out = vec![0.0f32; 128 * OUT];
        let mut input = vec![0.0f32; 128 * IN];
        for chunk in x.chunks(128) {
            for (f, &v) in chunk.iter().enumerate() {
                input[f * IN] = v;
            }
            e.process(
                Some(&input[..chunk.len() * IN]),
                &mut out[..chunk.len() * OUT],
                chunk.len(),
            );
            max_red = max_red.max(c.meters().limiter_reduction_db);
        }
        let m = c.meters();
        println!(
            "speech seed {seed}: max limiter reduction {max_red:.1} dB, trips {}",
            m.feedback_trips
        );
        assert!(max_red > 20.0, "test signal must ride the limiter hard");
        assert_eq!(m.feedback_trips, 0, "seed {seed}");
        assert!(m.passthrough_enabled);
    }
    // Positive control: the same level held continuously for 400 ms trips.
    let (mut e, c) = engine();
    c.set_master_gain_db(30.0);
    c.set_passthrough_enabled(true);
    run_signal(&mut e, 0, 9_600, 128, |_| 0.0);
    run_signal(&mut e, 0, 24_000, 128, sine(0.5, 200.0));
    assert_eq!(c.meters().feedback_trips, 1);
}

#[test]
fn feedback_guard_gap_tolerance() {
    // Loud 100 ms segments (limiter ~20 dB) with gaps. The limiter's 50 ms
    // release keeps the reduction above 12 dB for ~9 ms into each gap, so a
    // 12 ms gap dips below the threshold for ~3 ms (tolerated: trips) and a
    // 25 ms gap for ~16 ms (restarts the hold: never trips).
    for (gap_ms, should_trip) in [(12.0, true), (25.0, false)] {
        let (mut e, c) = engine();
        c.set_master_gain_db(30.0);
        c.set_passthrough_enabled(true);
        run_signal(&mut e, 0, SETTLE, 128, |_| 0.0);
        let on = (0.100 * SR) as usize;
        let period = on + (gap_ms * 48.0) as usize;
        let tone = sine(0.3, 300.0);
        run_signal(&mut e, 0, 48_000, 128, |n| {
            if n % period < on {
                tone(n)
            } else {
                0.0
            }
        });
        let trips = c.meters().feedback_trips;
        assert_eq!(trips > 0, should_trip, "gap {gap_ms} ms: trips {trips}");
    }
}

#[test]
fn feedback_guard_settings() {
    // Disabled: never trips.
    let (mut e, c) = engine();
    c.set_master_gain_db(30.0);
    c.set_feedback_guard(false, 3.0, 20.0);
    c.set_passthrough_enabled(true);
    run_signal(&mut e, 0, 96_000, 256, sine(0.5, 300.0));
    assert_eq!(c.meters().feedback_trips, 0);
    // NaN makes the call a no-op (still disabled).
    c.set_feedback_guard(true, f32::NAN, 20.0);
    c.set_feedback_guard(true, 3.0, f32::NAN);
    run_signal(&mut e, 0, 24_000, 256, sine(0.5, 300.0));
    assert_eq!(c.meters().feedback_trips, 0);
    // Clamps: hold 0 -> 20 ms, threshold 100 -> 40 dB. At +60 dB total gain
    // a full-scale tone is limited by ~61 dB, which falls below 40 dB about
    // 5 ms after it stops: a 10 ms burst does not trip, a 25 ms one does.
    c.set_input_gain_db(0, 30.0);
    c.set_feedback_guard(true, 100.0, 0.0);
    let loud = sine(1.0, 300.0);
    for (burst_ms, trips) in [(10.0, 0), (25.0, 1)] {
        c.set_passthrough_enabled(true);
        run_signal(&mut e, 0, 48_000, 64, |_| 0.0);
        let _ = c.meters();
        let n = (burst_ms * 48.0) as usize;
        run_signal(&mut e, 0, n, 64, &loud);
        run_signal(&mut e, 0, 4800, 64, |_| 0.0);
        assert_eq!(c.meters().feedback_trips, trips, "{burst_ms} ms burst");
    }
    // Threshold clamps at 40 dB: ~35 dB of reduction does not trip.
    let (mut e, c) = engine();
    c.set_input_gain_db(0, 30.0);
    c.set_master_gain_db(30.0);
    c.set_feedback_guard(true, 1000.0, 20.0);
    c.set_passthrough_enabled(true);
    run_signal(&mut e, 0, 96_000, 256, sine(0.05, 300.0));
    let m = c.meters();
    assert!(
        m.limiter_reduction_db > 30.0 && m.limiter_reduction_db < 40.0,
        "{m:?}"
    );
    assert_eq!(m.feedback_trips, 0);
    // ... and at 3 dB below: ~5 dB of reduction trips with threshold -5 dB
    // (clamped to 3), not with the default 12 dB.
    for (threshold, trips) in [(12.0, 0), (-5.0, 1)] {
        let (mut e, c) = engine();
        c.set_master_gain_db(30.0);
        c.set_feedback_guard(true, threshold, 20.0);
        c.set_passthrough_enabled(true);
        run_signal(&mut e, 0, 48_000, 256, sine(0.05, 300.0));
        let m = c.meters();
        assert!(m.limiter_reduction_db > 4.0 || trips == 1, "{m:?}");
        assert_eq!(m.feedback_trips, trips, "threshold {threshold}");
    }
}

#[test]
fn feedback_guard_ignores_the_latency_chirp() {
    // The chirp at -6 dBFS into a -40 dBFS ceiling is limited by 34 dB for
    // 80 ms; with a 3 dB / 20 ms guard it would trip if the guard acted on it.
    let (mut e, c) = engine();
    c.set_feedback_guard(true, 3.0, 20.0);
    c.set_limiter_ceiling_db(-40.0);
    assert!(c.latency_start(0, 50.0, -6.0));
    let y = run_signal(&mut e, 0, 9_600, 128, |_| 0.0);
    assert!(y.iter().any(|v| v.abs() > 0.009), "chirp not played");
    let m = c.meters();
    assert!(m.limiter_reduction_db > 30.0, "{m:?}");
    assert_eq!(m.feedback_trips, 0);
}

// ---- Passthrough ownership -------------------------------------------------

#[test]
fn engine_side_disable_is_not_undone_and_explicit_enable_works() {
    // Trip by oversize block, then by the guard; each time nothing but an
    // explicit enable brings passthrough back.
    let (mut e, c) = engine();
    c.set_master_gain_db(30.0);
    c.set_passthrough_enabled(true);
    run_signal(&mut e, 0, SETTLE, 128, |_| 0.01);
    assert!(c.meters().passthrough_enabled);
    let mut big = vec![0.0f32; (MAX + 1) * OUT];
    e.process(None, &mut big, MAX + 1);
    // A redundant disable and lots of audio do not change it.
    c.set_passthrough_enabled(false);
    let y = run_signal(&mut e, 0, SETTLE, 128, |_| 0.01);
    assert!(y.iter().all(|&v| v == 0.0));
    assert!(!c.meters().passthrough_enabled);
    c.set_passthrough_enabled(true);
    let y = run_signal(&mut e, 0, SETTLE, 128, |_| 0.01);
    assert!(y.last().unwrap().abs() > 0.1);
    // Guard trip.
    run_signal(&mut e, 0, 24_000, 128, sine(0.5, 300.0));
    let m = c.meters();
    assert_eq!(m.feedback_trips, 1);
    assert!(!m.passthrough_enabled);
    let y = run_signal(&mut e, 0, SETTLE, 128, |_| 0.01);
    assert!(y.iter().skip(480).all(|&v| v == 0.0));
    c.set_passthrough_enabled(true);
    let y = run_signal(&mut e, 0, SETTLE, 128, |_| 0.01);
    assert!(y.last().unwrap().abs() > 0.1);
    // Enable before the very first block after the trip, while the
    // emergency fade is still in progress: the enable takes effect (the fade
    // is folded into the gains, which then rise again slowly) and the howl
    // trips the guard again later.
    let tone = sine(0.5, 300.0);
    let mut n = 0;
    while c.meters().feedback_trips < 2 {
        run_signal(&mut e, n, 128, 128, &tone);
        n += 128;
        assert!(n < 96_000, "second trip missing");
    }
    c.set_passthrough_enabled(true);
    assert!(c.meters().passthrough_enabled);
    let y = run_signal(&mut e, n, 4_800, 128, &tone);
    assert!(y.iter().skip(2400).any(|&v| v != 0.0));
    run_signal(&mut e, n + 4_800, 24_000, 128, &tone);
    assert_eq!(c.meters().feedback_trips, 3);
}

#[test]
fn passthrough_ownership_threaded() {
    // The audio thread disables passthrough (oversize block) when asked; the
    // control thread checks that the disable is never lost and that an enable
    // issued after it always takes effect. A second control thread adds
    // unrelated setter traffic.
    let (mut e, c) = engine();
    let c = Arc::new(c);
    c.set_master_gain_db(0.0);
    let want = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicU64::new(0));
    let blocks = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(3));
    let audio = {
        let (want, done, blocks, stop, barrier) = (
            want.clone(),
            done.clone(),
            blocks.clone(),
            stop.clone(),
            barrier.clone(),
        );
        std::thread::spawn(move || {
            let input = vec![0.1f32; 64 * IN];
            let mut out = vec![0.0f32; (MAX + 1) * OUT];
            let mut handled = 0;
            barrier.wait();
            while !stop.load(Ordering::Acquire) {
                let w = want.load(Ordering::Acquire);
                if w != handled {
                    e.process(None, &mut out, MAX + 1); // engine-side disable
                    handled = w;
                    done.store(w, Ordering::Release);
                } else {
                    e.process(Some(&input), &mut out[..64 * OUT], 64);
                }
                blocks.fetch_add(1, Ordering::Release);
            }
        })
    };
    let noise = {
        let (c, stop, barrier) = (c.clone(), stop.clone(), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            let mut i = 0u32;
            while !stop.load(Ordering::Acquire) {
                c.set_input_gain_db(0, (i % 20) as f32 - 10.0);
                c.set_input_muted(1, i % 2 == 0);
                c.set_limiter_ceiling_db(-1.0 - (i % 3) as f32);
                i = i.wrapping_add(1);
            }
        })
    };
    barrier.wait();
    let wait_blocks = |n: u64| {
        let b0 = blocks.load(Ordering::Acquire);
        while blocks.load(Ordering::Acquire) < b0 + n {
            std::thread::yield_now();
        }
    };
    for i in 1..=300u64 {
        c.set_passthrough_enabled(true);
        if i % 2 == 0 {
            wait_blocks(1); // sometimes let the enable reach the audio thread
        }
        want.store(i, Ordering::Release);
        while done.load(Ordering::Acquire) != i {
            std::thread::yield_now();
        }
        assert!(!c.meters().passthrough_enabled, "round {i}: disable lost");
        wait_blocks(3);
        assert!(!c.meters().passthrough_enabled, "round {i}: re-enabled");
        // Enable after the disable: takes effect (the gate opens and audio
        // comes out, starting at -100 dB).
        c.set_passthrough_enabled(true);
        assert!(c.meters().passthrough_enabled, "round {i}: enable ignored");
        let _ = c.meters();
        wait_blocks(3);
        assert!(c.meters().output_peak > 0.0, "round {i}: gate did not open");
    }
    stop.store(true, Ordering::Release);
    audio.join().unwrap();
    noise.join().unwrap();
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
    // Audio on one thread, control hammering setters/meters/latency on
    // another. QA M1: the control loop used to finish before the audio thread
    // ran at all. Both sides now start together (barrier) and each runs until
    // the other has done a minimum amount of work.
    const MIN_BLOCKS: u64 = 2000;
    const MIN_ITERS: u64 = 2000;
    let (mut e, c) = engine();
    let c = Arc::new(c);
    let stop = Arc::new(AtomicBool::new(false));
    let blocks = Arc::new(AtomicU64::new(0));
    let barrier = Arc::new(Barrier::new(2));
    let audio = {
        let (stop, blocks, barrier) = (stop.clone(), blocks.clone(), barrier.clone());
        std::thread::spawn(move || {
            let input = vec![0.1f32; MAX * IN];
            let mut out = vec![0.0; MAX * OUT];
            barrier.wait();
            loop {
                e.process(Some(&input), &mut out, MAX);
                let n = blocks.fetch_add(1, Ordering::Relaxed) + 1;
                if n >= MIN_BLOCKS && stop.load(Ordering::Acquire) {
                    break;
                }
            }
        })
    };
    barrier.wait();
    let mut i = 0u64;
    while i < MIN_ITERS || blocks.load(Ordering::Relaxed) < MIN_BLOCKS / 2 {
        c.set_passthrough_enabled(i % 2 == 0);
        c.set_master_gain_db((i % 50) as f32 - 40.0);
        c.set_input_muted((i % IN as u64) as usize, i % 3 == 0);
        c.set_feedback_guard(i % 5 != 0, 12.0, 250.0);
        let _ = c.meters();
        if i % 100 == 0 {
            c.latency_start(0, 50.0, -20.0);
        }
        if i % 150 == 0 {
            c.latency_cancel();
        }
        let _ = c.latency_poll();
        i += 1;
    }
    stop.store(true, Ordering::Release);
    audio.join().unwrap();
    assert!(blocks.load(Ordering::Relaxed) >= MIN_BLOCKS);
    assert!(i >= MIN_ITERS);
    let m = c.meters();
    assert!(m.frames_processed >= MIN_BLOCKS * MAX as u64);
}
