//! `simulate` recovers the true software-loopback delay within one frame.

use hearing_bench::simulate::{run, SimulateOptions};
use hearing_core::LatencyStatus;

fn check(opts: SimulateOptions, what: &str) {
    let r = run(&opts).unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(
        r.result.status,
        LatencyStatus::Done,
        "{what}: {:?}",
        r.result
    );
    assert!(
        r.error_frames.abs() <= 1.0,
        "{what}: measured {} frames, true {}",
        r.result.delay_frames,
        r.true_delay_frames
    );
    assert!(r.passed());
}

#[test]
fn clean_delays_and_block_sizes() {
    for frames in [32usize, 64, 128, 256, 480, 1024] {
        for delay_ms in [25.0, 137.0, 480.5] {
            let opts = SimulateOptions::with_delay_ms(48_000.0, frames, delay_ms);
            check(opts, &format!("{frames} frames, {delay_ms} ms"));
        }
    }
}

#[test]
fn minimum_delay_is_one_block() {
    for frames in [64usize, 128, 512] {
        let mut opts = SimulateOptions::with_delay_ms(48_000.0, frames, 0.0);
        opts.delay_frames = frames;
        check(opts, &format!("{frames}-frame loop"));
    }
}

#[test]
fn noisy_attenuated_path() {
    for (frames, delay_ms) in [(128usize, 137.0), (256, 9.0), (480, 800.0)] {
        let mut opts = SimulateOptions::with_delay_ms(48_000.0, frames, delay_ms);
        opts.noise_db = Some(-40.0);
        opts.path_gain_db = -20.0;
        check(opts, &format!("noisy {frames} frames, {delay_ms} ms"));
    }
}

#[test]
fn other_sample_rate() {
    let opts = SimulateOptions::with_delay_ms(44_100.0, 128, 61.3);
    check(opts, "44.1 kHz");
}

#[test]
fn delay_shorter_than_block_is_an_error() {
    let mut opts = SimulateOptions::with_delay_ms(48_000.0, 256, 0.0);
    opts.delay_frames = 255;
    let e = run(&opts).unwrap_err();
    assert!(e.contains("shorter than one block"), "{e}");
}

#[test]
fn pure_noise_reports_no_signal() {
    // Path gain -60 dB under -20 dBFS noise: the chirp is buried.
    let mut opts = SimulateOptions::with_delay_ms(48_000.0, 128, 100.0);
    opts.path_gain_db = -60.0;
    opts.noise_db = Some(-20.0);
    opts.level_db = -40.0;
    let r = run(&opts).unwrap();
    assert_eq!(r.result.status, LatencyStatus::NoSignal, "{:?}", r.result);
    assert!(!r.passed());
}
