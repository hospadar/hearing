//! Exercises every `extern "C"` function through the C ABI, including NULL
//! arguments, invalid values and in-place processing.

use hearing_ffi::*;
use std::ffi::CStr;
use std::ptr::{null, null_mut};

const SR: f64 = 48_000.0;
const FRAMES: u32 = 128;

fn new_engine(inc: u32, outc: u32) -> *mut HcEngine {
    let e = hc_engine_new(SR, inc, outc, FRAMES);
    assert!(!e.is_null());
    e
}

fn poll(e: *mut HcEngine) -> HcLatencyResult {
    let mut r = std::mem::MaybeUninit::<HcLatencyResult>::uninit();
    unsafe {
        hc_latency_poll(e, r.as_mut_ptr());
        r.assume_init()
    }
}

fn meters(e: *mut HcEngine) -> HcMeters {
    let mut m = HcMeters::default();
    unsafe { hc_get_meters(e, &mut m) };
    m
}

#[test]
fn new_rejects_invalid_arguments() {
    for (sr, i, o, f) in [
        (0.0, 1, 1, 64),
        (-48_000.0, 1, 1, 64),
        (f64::NAN, 1, 1, 64),
        (f64::INFINITY, 1, 1, 64),
        (SR, 0, 1, 64),
        (SR, 9, 1, 64),
        (SR, 1, 0, 64),
        (SR, 1, 9, 64),
        (SR, 1, 1, 0),
        (SR, 1, 1, u32::MAX),
    ] {
        assert!(hc_engine_new(sr, i, o, f).is_null(), "{sr} {i} {o} {f}");
    }
    let e = hc_engine_new(44_100.0, 8, 8, 4096);
    assert!(!e.is_null());
    unsafe { hc_engine_free(e) };
}

#[test]
fn null_arguments_are_no_ops() {
    unsafe {
        hc_engine_free(null_mut());
        hc_engine_process(null_mut(), null(), null_mut(), FRAMES);
        hc_set_passthrough_enabled(null_mut(), true);
        hc_set_input_gain_db(null_mut(), 0, 1.0);
        hc_set_input_muted(null_mut(), 0, true);
        hc_set_master_gain_db(null_mut(), 1.0);
        hc_set_limiter_ceiling_db(null_mut(), -3.0);
        hc_set_feedback_guard(null_mut(), false, 12.0, 250.0);
        let mut m = HcMeters::default();
        hc_get_meters(null_mut(), &mut m);
        assert_eq!(m, HcMeters::default());
        assert!(!hc_latency_start(null_mut(), 0, 100.0, -6.0));
        hc_latency_cancel(null_mut());
        let mut r = HcLatencyResult {
            status: HcLatencyStatus::Done,
            delay_frames: 1.0,
            delay_ms: 2.0,
            confidence: 3.0,
            recorded_peak: 4.0,
        };
        let before = r;
        hc_latency_poll(null_mut(), &mut r);
        assert_eq!(r, before);

        // Valid engine, NULL out pointers / buffers.
        let e = new_engine(1, 2);
        hc_get_meters(e, null_mut());
        hc_latency_poll(e, null_mut());
        hc_engine_process(e, null(), null_mut(), FRAMES);
        // NULL input = silence.
        hc_set_passthrough_enabled(e, true);
        let mut out = vec![1.0f32; FRAMES as usize * 2];
        hc_engine_process(e, null(), out.as_mut_ptr(), FRAMES);
        assert!(out.iter().all(|&y| y == 0.0));
        hc_engine_free(e);
    }
}

#[test]
fn version_string() {
    let v = unsafe { CStr::from_ptr(hc_version()) };
    assert_eq!(v.to_str().unwrap(), env!("CARGO_PKG_VERSION"));
    assert_eq!(hc_version(), hc_version()); // static, not reallocated
}

#[test]
fn controls_and_meters() {
    unsafe {
        let e = new_engine(2, 2);
        let n = FRAMES as usize;
        let input: Vec<f32> = (0..n).flat_map(|_| [0.25f32, 0.5]).collect();
        let mut out = vec![0.0f32; n * 2];
        // 120 blocks = 320 ms: longer than the slowest gain rise (200 ms).
        let run = |out: &mut Vec<f32>| {
            for _ in 0..120 {
                hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
            }
        };

        // Initial state: passthrough disabled -> silence.
        run(&mut out);
        assert!(out.iter().all(|&y| y == 0.0));
        let m = meters(e);
        assert_eq!(m.frames_processed, 120 * FRAMES as u64);
        assert_eq!(m.passthrough_enabled, 0);
        assert_eq!(m.feedback_trips, 0);
        assert!((m.input_peak[0] - 0.25).abs() < 1e-6);
        assert!((m.input_rms[1] - 0.5).abs() < 1e-6);
        assert_eq!(m.output_peak, 0.0);

        // Initial master -20 dB: (0.25 + 0.5) * 0.1.
        hc_set_passthrough_enabled(e, true);
        assert_eq!(meters(e).passthrough_enabled, 1);
        run(&mut out);
        assert!((out[0] - 0.075).abs() < 1e-6, "{}", out[0]);
        assert_eq!(out[0], out[1]);

        hc_set_master_gain_db(e, 0.0);
        hc_set_limiter_ceiling_db(e, 0.0);
        hc_set_input_muted(e, 1, true);
        run(&mut out);
        assert!((out[0] - 0.25).abs() < 1e-6, "{}", out[0]);

        hc_set_input_gain_db(e, 0, 6.0206);
        run(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-4, "{}", out[0]);

        // Clamping / ignoring.
        hc_set_input_gain_db(e, 9, 30.0);
        hc_set_input_muted(e, u32::MAX, false);
        hc_set_master_gain_db(e, f32::NAN);
        run(&mut out);
        assert!((out[0] - 0.5).abs() < 1e-4);

        // Limiter: +30 dB input gain into a -20 dBFS ceiling (guard off, as
        // this holds the limiter at 30 dB of reduction on purpose).
        hc_set_feedback_guard(e, false, 12.0, 250.0);
        hc_set_input_gain_db(e, 0, 1000.0);
        hc_set_limiter_ceiling_db(e, -20.0);
        let _ = meters(e);
        run(&mut out);
        assert!(out.iter().all(|y| y.abs() <= 0.1));
        let m = meters(e);
        assert!(m.limiter_reduction_db > 20.0, "{m:?}");
        assert!(m.output_peak <= 0.1);
        assert_eq!(m.feedback_trips, 0);
        // No audio since the last read: zeros (QA L1).
        let m = meters(e);
        assert_eq!((m.output_peak, m.limiter_reduction_db), (0.0, 0.0));
        assert_eq!(m.input_peak, [0.0; HC_MAX_CHANNELS]);

        hc_set_passthrough_enabled(e, false);
        run(&mut out);
        assert!(out.iter().all(|&y| y == 0.0));
        hc_engine_free(e);
    }
}

#[test]
fn oversized_block_is_silence_and_disables_passthrough() {
    unsafe {
        let e = new_engine(1, 2);
        hc_set_passthrough_enabled(e, true);
        let n = FRAMES as usize + 1;
        let input = vec![0.5f32; n];
        let mut out = vec![9.0f32; n * 2];
        hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), n as u32);
        assert!(out.iter().all(|&y| y == 0.0));
        assert_eq!(meters(e).passthrough_enabled, 0);
        hc_engine_free(e);
    }
}

#[test]
fn feedback_guard_through_c_abi() {
    unsafe {
        // Loud input at +30 dB: the limiter reduces by ~25 dB continuously.
        let e = new_engine(1, 1);
        hc_set_master_gain_db(e, 30.0);
        hc_set_passthrough_enabled(e, true);
        let n = FRAMES as usize;
        let input: Vec<f32> = (0..n).map(|i| 0.5 * (i as f32 * 0.1).sin()).collect();
        let mut out = vec![0.0f32; n];
        // Disabled: no trip in 1 s. NaN arguments are ignored (still off).
        hc_set_feedback_guard(e, false, 12.0, 250.0);
        hc_set_feedback_guard(e, true, f32::NAN, 250.0);
        for _ in 0..375 {
            hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
        }
        let m = meters(e);
        assert_eq!((m.feedback_trips, m.passthrough_enabled), (0, 1), "{m:?}");
        // Enabled with a 100 ms hold: trips once, passthrough off, silent.
        hc_set_feedback_guard(e, true, 12.0, 100.0);
        for _ in 0..375 {
            hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
        }
        let m = meters(e);
        assert_eq!((m.feedback_trips, m.passthrough_enabled), (1, 0), "{m:?}");
        assert!(out.iter().all(|&y| y == 0.0));
        // Explicit enable resumes (and the guard trips again).
        hc_set_passthrough_enabled(e, true);
        assert_eq!(meters(e).passthrough_enabled, 1);
        for _ in 0..375 {
            hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
        }
        assert_eq!(meters(e).feedback_trips, 2);
        hc_engine_free(e);
    }
}

#[test]
fn in_place_processing() {
    unsafe {
        // Same channel counts: input and output share one buffer.
        let e = new_engine(2, 2);
        hc_set_passthrough_enabled(e, true);
        hc_set_master_gain_db(e, 0.0);
        hc_set_limiter_ceiling_db(e, 0.0);
        // 120 blocks = 320 ms: longer than the slowest gain rise.
        let n = FRAMES as usize;
        let mut buf = vec![0.0f32; n * 2];
        for _ in 0..120 {
            for f in 0..n {
                buf[2 * f] = 0.25;
                buf[2 * f + 1] = 0.125;
            }
            hc_engine_process(e, buf.as_ptr(), buf.as_mut_ptr(), FRAMES);
        }
        assert!(
            buf.iter().all(|&y| (y - 0.375).abs() < 1e-6),
            "{:?}",
            &buf[..4]
        );
        hc_engine_free(e);

        // Partially overlapping (1 in, 2 out; input is the tail of output).
        let e = new_engine(1, 2);
        hc_set_passthrough_enabled(e, true);
        hc_set_master_gain_db(e, 0.0);
        hc_set_limiter_ceiling_db(e, 0.0);
        let mut buf = vec![0.0f32; n * 2];
        for _ in 0..120 {
            buf[n..].fill(0.3);
            let p = buf.as_mut_ptr();
            hc_engine_process(e, p.add(n), p, FRAMES);
        }
        assert!(buf.iter().all(|&y| (y - 0.3).abs() < 1e-6));
        hc_engine_free(e);
    }
}

#[test]
fn latency_test_through_c_abi() {
    unsafe {
        let e = new_engine(2, 2);
        assert_eq!(poll(e).status, HcLatencyStatus::Idle);
        assert!(!hc_latency_start(e, 2, 100.0, -6.0), "channel out of range");
        assert!(!hc_latency_start(e, 0, f32::NAN, -6.0));
        hc_set_passthrough_enabled(e, true);
        assert!(hc_latency_start(e, 1, 150.0, -12.0));
        assert!(!hc_latency_start(e, 1, 150.0, -12.0), "already running");
        assert_eq!(
            meters(e).passthrough_enabled,
            0,
            "start disables passthrough"
        );
        assert_eq!(poll(e).status, HcLatencyStatus::Running);

        // Next-call digital loopback: output ch0 -> input ch1.
        let n = FRAMES as usize;
        let mut input = vec![0.0f32; n * 2];
        let mut out = vec![0.0f32; n * 2];
        let mut r = poll(e);
        for _ in 0..1000 {
            hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
            for f in 0..n {
                input[2 * f + 1] = out[2 * f];
            }
            r = poll(e);
            if r.status != HcLatencyStatus::Running {
                break;
            }
        }
        assert_eq!(r.status, HcLatencyStatus::Done, "{r:?}");
        assert!((r.delay_frames - FRAMES as f64).abs() < 0.05, "{r:?}");
        assert_eq!(meters(e).passthrough_enabled, 0, "stays disabled");
        assert!((r.delay_ms - FRAMES as f64 / 48.0).abs() < 0.01, "{r:?}");
        assert!(r.confidence >= 8.0);
        assert!(r.recorded_peak > 0.2 && r.recorded_peak <= 0.26, "{r:?}");

        // Silence in the loop -> NO_SIGNAL; cancel -> IDLE.
        input.fill(0.0);
        assert!(hc_latency_start(e, 1, 50.0, -6.0));
        for _ in 0..100 {
            hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
        }
        let r = poll(e);
        assert_eq!(r.status, HcLatencyStatus::NoSignal);
        // NULL input during the capture: NO_SIGNAL.
        input.fill(0.0);
        assert!(hc_latency_start(e, 1, 50.0, -6.0));
        hc_engine_process(e, input.as_ptr(), out.as_mut_ptr(), FRAMES);
        hc_engine_process(e, null(), out.as_mut_ptr(), FRAMES);
        assert_eq!(poll(e).status, HcLatencyStatus::NoSignal);
        assert!(hc_latency_start(e, 0, 50.0, -6.0));
        hc_latency_cancel(e);
        assert_eq!(poll(e).status, HcLatencyStatus::Idle);
        hc_engine_free(e);
    }
}

#[test]
fn audio_and_control_threads() {
    // The engine pointer used from two threads, as the iOS shell will.
    struct Ptr(*mut HcEngine);
    unsafe impl Send for Ptr {}
    let e = new_engine(1, 2);
    let audio_ptr = Ptr(e);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let audio = std::thread::spawn(move || {
        let p = audio_ptr;
        let input = vec![0.1f32; FRAMES as usize];
        let mut out = vec![0.0f32; FRAMES as usize * 2];
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            unsafe { hc_engine_process(p.0, input.as_ptr(), out.as_mut_ptr(), FRAMES) };
        }
    });
    unsafe {
        for i in 0..2000 {
            hc_set_passthrough_enabled(e, i % 2 == 0);
            hc_set_input_gain_db(e, 0, (i % 40) as f32 - 20.0);
            hc_set_feedback_guard(e, i % 3 != 0, 12.0, 250.0);
            let _ = meters(e);
            if i % 200 == 0 {
                hc_latency_start(e, 0, 50.0, -30.0);
            }
            let _ = poll(e);
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    audio.join().unwrap();
    unsafe { hc_engine_free(e) };
}
