//! Delay estimator tests, including every QA milestone-1 case (H1, H2, M3)
//! as a regression test.

use super::*;

const SR: f64 = 48_000.0;

/// xorshift64* + Box-Muller: deterministic Gaussian noise without deps.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).max(1))
    }
    fn uniform(&mut self) -> f64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        let v = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D);
        ((v >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }
    fn gauss(&mut self) -> f64 {
        let (u1, u2) = (self.uniform(), self.uniform());
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

struct Fixture {
    params: ChirpParams,
    est: DelayEstimator,
    /// Requested search window, frames.
    max_lag: usize,
    /// Recording length the engine would capture for this window.
    rec_len: usize,
}

fn fixture(max_delay_ms: f32) -> Fixture {
    let params = ChirpParams::for_sample_rate(SR);
    let chirp = params.generate();
    let margin = search_margin_frames(SR);
    let max_lag = ms_to_frames(max_delay_ms, SR);
    let cap = ms_to_frames(MAX_DELAY_MS, SR) + margin + chirp.len();
    Fixture {
        est: DelayEstimator::new(&params, &chirp, cap),
        params,
        max_lag,
        rec_len: max_lag + margin + chirp.len(),
    }
}

impl Fixture {
    fn estimate(&mut self, rec: &[f32]) -> DelayEstimate {
        self.est.estimate(rec, self.max_lag)
    }
    /// The chirp at (fractional) delay `delay`, scaled, added into `rec`.
    fn add_chirp(&self, rec: &mut [f32], delay: f64, gain: f64) {
        for (n, x) in rec.iter_mut().enumerate() {
            *x += (gain * self.params.eval((n as f64 - delay) / SR)) as f32;
        }
    }
    fn delayed(&self, delay: f64, gain: f64) -> Vec<f32> {
        let mut rec = vec![0.0f32; self.rec_len];
        self.add_chirp(&mut rec, delay, gain);
        rec
    }
}

/// Delays from 0 to ~1900 ms, including fractional-sample ones.
fn delays() -> Vec<f64> {
    vec![
        0.0, 0.3, 1.0, 64.0, 127.5, 480.25, 1024.0, 3333.7, 12_000.0, 47_999.9, 72_000.4, 91_200.0,
    ]
}

fn check(f: &mut Fixture, rec: &[f32], truth: f64, tol: f64, what: &str) -> DelayEstimate {
    let e = f.estimate(rec);
    assert!(e.detected, "{what}: delay {truth} not detected: {e:?}");
    assert!(
        (e.delay_frames - truth).abs() < tol,
        "{what}: estimated {} for true delay {truth} (tolerance {tol}): {e:?}",
        e.delay_frames
    );
    e
}

fn no_signal(f: &mut Fixture, rec: &[f32], what: &str) -> DelayEstimate {
    let e = f.estimate(rec);
    assert!(!e.detected, "{what}: reported a delay: {e:?}");
    assert!(e.rejection.is_some());
    e
}

#[test]
fn chirp_shape() {
    let p = ChirpParams::for_sample_rate(SR);
    let c = p.generate();
    assert_eq!(c.len(), 3840);
    assert_eq!(c[0], 0.0);
    assert!(c.iter().all(|x| x.abs() <= 1.0));
    assert!(c.iter().fold(0.0f32, |m, x| m.max(x.abs())) > 0.99);
    // Low sample rates keep the sweep below Nyquist.
    assert!(ChirpParams::for_sample_rate(8000.0).f1 < 4000.0);
}

#[test]
fn clean_delays() {
    let mut f = fixture(MAX_DELAY_MS);
    for d in delays() {
        let rec = f.delayed(d, 0.5);
        // QA measured 0.010 frames worst case.
        let e = check(&mut f, &rec, d, 0.02, "clean");
        assert!(e.confidence > 100.0, "{e:?}");
    }
}

#[test]
fn noisy_delays_0db_snr() {
    let mut f = fixture(MAX_DELAY_MS);
    let mut rng = Rng::new(1);
    // 0 dB SNR: noise power equals the chirp's power over its duration
    // (amplitude 0.5 sine -> power 0.125).
    let sigma = 0.125f64.sqrt();
    for d in delays() {
        let mut rec = f.delayed(d, 0.5);
        for x in rec.iter_mut() {
            *x += (sigma * rng.gauss()) as f32;
        }
        // QA measured 0.074 frames worst case.
        let e = check(&mut f, &rec, d, 0.2, "0 dB SNR");
        assert!(e.confidence > MIN_CONFIDENCE, "{e:?}");
    }
}

#[test]
fn detection_at_minus_15_db_snr() {
    // Mostly detected at -15 dB SNR (QA's detection limit); every detection
    // is accurate. The chirp sits at varied delays.
    let mut f = fixture(1000.0);
    let sigma = (0.125f64 * 10f64.powf(1.5)).sqrt();
    let mut detected = 0;
    let runs = 20;
    for seed in 0..runs {
        let mut rng = Rng::new(100 + seed);
        let d = 1000.0 + 2011.3 * seed as f64;
        let mut rec = f.delayed(d, 0.5);
        for x in rec.iter_mut() {
            *x += (sigma * rng.gauss()) as f32;
        }
        let e = f.estimate(&rec);
        if e.detected {
            detected += 1;
            assert!((e.delay_frames - d).abs() < 1.0, "{e:?} vs {d}");
        }
    }
    assert!(detected >= runs * 3 / 4, "detected {detected}/{runs}");
}

#[test]
fn gain_changes() {
    let mut f = fixture(MAX_DELAY_MS);
    for d in delays() {
        // Very quiet.
        let rec = f.delayed(d, 0.05 * 0.5);
        check(&mut f, &rec, d, 0.02, "x0.05");
        // x4 with hard clipping at full scale.
        let rec: Vec<f32> = f
            .delayed(d, 4.0 * 0.5)
            .into_iter()
            .map(|x| x.clamp(-1.0, 1.0))
            .collect();
        check(&mut f, &rec, d, 0.1, "x4 clipped");
        // Inverted polarity.
        let rec = f.delayed(d, -0.5);
        check(&mut f, &rec, d, 0.02, "inverted");
    }
}

#[test]
fn dc_offset() {
    let mut f = fixture(500.0);
    for d in [10.0, 5_000.5, 20_000.0] {
        let rec: Vec<f32> = f.delayed(d, 0.3).iter().map(|x| x + 0.4).collect();
        check(&mut f, &rec, d, 0.05, "DC offset 0.4");
    }
}

#[test]
fn clock_drift_1000_ppm() {
    // The recording runs 1000 ppm fast or slow relative to the chirp.
    let mut f = fixture(500.0);
    for ppm in [-1000.0, 1000.0] {
        let k = 1.0 + ppm * 1e-6;
        let d = 9_000.0;
        let rec: Vec<f32> = (0..f.rec_len)
            .map(|n| (0.5 * f.params.eval((n as f64 - d) / (SR * k))) as f32)
            .collect();
        // The chirp is stretched by ~4 frames end to end; its centre of
        // correlation moves by about that much.
        check(&mut f, &rec, d, 4.0, &format!("{ppm} ppm"));
    }
}

/// Linear convolution by FFT (test helper).
fn convolve(x: &[f64], h: &[f64]) -> Vec<f64> {
    let n = (x.len() + h.len()).next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(n);
    let inv = planner.plan_fft_inverse(n);
    let spec = |v: &[f64]| {
        let mut t = fwd.make_input_vec();
        t[..v.len()].copy_from_slice(v);
        let mut s = fwd.make_output_vec();
        fwd.process(&mut t, &mut s).unwrap();
        s
    };
    let (sx, sh) = (spec(x), spec(h));
    let mut prod: Vec<Complex<f64>> = sx.iter().zip(&sh).map(|(a, b)| a * b).collect();
    prod[0].im = 0.0;
    prod.last_mut().unwrap().im = 0.0;
    let mut out = inv.make_output_vec();
    inv.process(&mut prod, &mut out).unwrap();
    out.iter().map(|v| v / n as f64).collect()
}

#[test]
fn reverb_rt60_1s_minus_10_db_drr() {
    // Impulse response: unit direct path + exponentially decaying Gaussian
    // tail (RT60 1 s) starting 2 ms later, scaled so the tail carries 10x the
    // direct energy (direct-to-reverberant ratio -10 dB).
    let mut f = fixture(MAX_DELAY_MS);
    for seed in 1..=3u64 {
        let mut rng = Rng::new(seed);
        let len = SR as usize; // 1 s
        let gap = (0.002 * SR) as usize;
        let decay = (-6.9078 / SR).exp(); // -60 dB per second in amplitude
        let mut h = vec![0.0f64; len];
        h[0] = 1.0;
        let mut a = 1.0;
        for v in h.iter_mut().skip(gap) {
            *v = a * rng.gauss();
            a *= decay;
        }
        let tail: f64 = h[1..].iter().map(|v| v * v).sum();
        let s = (10.0 / tail).sqrt();
        for v in h[1..].iter_mut() {
            *v *= s;
        }
        let d = 20_000.0 + 1234.5 * seed as f64;
        let dry: Vec<f64> = f.delayed(d, 0.05).iter().map(|&x| x as f64).collect();
        let wet = convolve(&dry, &h);
        let rec: Vec<f32> = wet[..f.rec_len].iter().map(|&x| x as f32).collect();
        check(&mut f, &rec, d, 0.25, &format!("reverb seed {seed}"));
    }
}

#[test]
fn short_search_window() {
    let mut f = fixture(MIN_DELAY_MS);
    for d in [0.0, 10.5, 1000.0, 2399.0, 2400.0] {
        let rec = f.delayed(d, 0.5);
        check(&mut f, &rec, d, 0.02, "50 ms window");
    }
}

// ---- QA H2: delays just past the search window -----------------------------

#[test]
fn qa_h2_delay_just_past_window_is_no_signal() {
    // QA (50 ms window, max lag 2400): 2402 -> 2400.5 (conf 129),
    // 2420 -> 2396.7, 2500 -> 2398.1.
    let mut f = fixture(MIN_DELAY_MS);
    assert_eq!(f.max_lag, 2400);
    for d in [
        2400.6, 2402.0, 2410.0, 2420.0, 2500.0, 3000.0, 3500.0, 5000.0, 6000.0,
    ] {
        let rec = f.delayed(d, 0.5);
        let e = no_signal(&mut f, &rec, &format!("true delay {d}"));
        if d <= 2400.0 + search_margin_frames(SR) as f64 {
            assert_eq!(e.rejection, Some(Rejection::BeyondWindow), "{d}: {e:?}");
        }
    }
    // Also with noise, and in the 2 s window.
    let mut rng = Rng::new(7);
    let mut rec = f.delayed(2402.0, 0.5);
    for x in rec.iter_mut() {
        *x += (0.05 * rng.gauss()) as f32;
    }
    no_signal(&mut f, &rec, "2402 noisy");
    let mut f = fixture(MAX_DELAY_MS);
    for d in [96_001.0, 96_050.0, 97_000.0, 99_000.0] {
        let rec = f.delayed(d, 0.5);
        no_signal(&mut f, &rec, &format!("2 s window, true delay {d}"));
    }
}

// ---- QA M3: echoes stronger than the direct path ---------------------------

#[test]
fn qa_m3_earliest_strong_arrival_wins() {
    // QA: direct path at 2000 frames plus an echo 1.2x stronger at
    // +1/+3/+10/+50 ms -> the echo was reported.
    let mut f = fixture(500.0);
    for echo_ms in [1.0, 3.0, 10.0, 50.0] {
        for gain in [1.2, 1.8] {
            let mut rec = f.delayed(2000.0, 0.3);
            f.add_chirp(&mut rec, 2000.0 + echo_ms * 48.0, 0.3 * gain);
            check(
                &mut f,
                &rec,
                2000.0,
                0.05,
                &format!("echo {gain}x at +{echo_ms} ms"),
            );
        }
    }
    // Several echoes, one inverted, plus noise.
    let mut rng = Rng::new(3);
    let mut rec = f.delayed(5000.25, 0.2);
    f.add_chirp(&mut rec, 5000.25 + 96.0, -0.3);
    f.add_chirp(&mut rec, 5000.25 + 700.0, 0.25);
    for x in rec.iter_mut() {
        *x += (0.02 * rng.gauss()) as f32;
    }
    check(&mut f, &rec, 5000.25, 0.1, "multi echo");
    // A weak echo (below half) before... cannot happen physically, but a weak
    // early arrival below 50% must not be picked over the main one.
    let mut rec = f.delayed(3000.0, 0.5);
    f.add_chirp(&mut rec, 2500.0, 0.15);
    check(&mut f, &rec, 3000.0, 0.05, "weak early arrival ignored");
}

#[test]
fn autocorrelation_sidelobes_do_not_fool_earliest_arrival() {
    // A single clean chirp (also clipped) at many delays: the earliest-arrival
    // rule must land exactly on the main peak, never on a sidelobe before it.
    let mut f = fixture(200.0);
    for i in 0..40 {
        let d = 100.0 + 237.37 * i as f64;
        for (gain, clip) in [(0.5, false), (3.0, true)] {
            let rec: Vec<f32> = f
                .delayed(d, gain)
                .into_iter()
                .map(|x| if clip { x.clamp(-1.0, 1.0) } else { x })
                .collect();
            check(
                &mut f,
                &rec,
                d,
                0.1,
                &format!("sidelobes d={d} clip={clip}"),
            );
        }
    }
}

// ---- QA H1: transients without a chirp ------------------------------------

#[test]
fn qa_h1_decaying_tap_is_no_signal() {
    // QA: decaying 2 kHz tap -> confidence 27-38, reported DONE.
    let mut f = fixture(MAX_DELAY_MS);
    for (freq, tau_ms) in [(2000.0, 5.0), (2000.0, 20.0), (1000.0, 10.0), (5000.0, 8.0)] {
        for (p, amp) in [(10_000usize, 0.5), (50_000, 0.9), (90_000, 0.2)] {
            let tau = tau_ms * 1e-3 * SR;
            let mut rng = Rng::new(p as u64);
            let rec: Vec<f32> = (0..f.rec_len)
                .map(|n| {
                    let noise = 1e-4 * rng.gauss();
                    if n < p {
                        return noise as f32;
                    }
                    let t = (n - p) as f64;
                    (noise
                        + amp
                            * (-t / tau).exp()
                            * (2.0 * std::f64::consts::PI * freq * t / SR).sin())
                        as f32
                })
                .collect();
            no_signal(
                &mut f,
                &rec,
                &format!("tap {freq} Hz tau {tau_ms} ms at {p}"),
            );
        }
    }
}

#[test]
fn qa_h1_click_is_no_signal() {
    // QA: single click in a 2000 ms window -> confidence 10.5, reported DONE.
    for window in [MAX_DELAY_MS, 500.0, MIN_DELAY_MS] {
        let mut f = fixture(window);
        for p in [
            0usize,
            1,
            100,
            2400,
            3839,
            3840,
            5000,
            f.rec_len / 2,
            f.rec_len - 1,
        ] {
            if p >= f.rec_len {
                continue;
            }
            for amp in [1.0f32, -0.3] {
                let mut rec = vec![0.0f32; f.rec_len];
                rec[p] = amp;
                no_signal(&mut f, &rec, &format!("click at {p} ({window} ms)"));
                // Doublet / short burst.
                if p + 3 < f.rec_len {
                    rec[p + 1] = -amp;
                    rec[p + 2] = 0.5 * amp;
                    no_signal(&mut f, &rec, &format!("burst at {p} ({window} ms)"));
                }
            }
        }
    }
}

#[test]
fn qa_h1_dc_step_is_no_signal() {
    // QA: DC step 0 -> 0.5 -> confidence 14.3, reported DONE.
    let mut f = fixture(MAX_DELAY_MS);
    for p in [1usize, 3000, 40_000, 99_000] {
        for (lo, hi) in [(0.0f32, 0.5f32), (0.5, 0.0), (-0.2, 0.7)] {
            let rec: Vec<f32> = (0..f.rec_len)
                .map(|n| if n < p { lo } else { hi })
                .collect();
            no_signal(&mut f, &rec, &format!("step {lo}->{hi} at {p}"));
        }
    }
    // A rectangular pulse (step up then down).
    let rec: Vec<f32> = (0..f.rec_len)
        .map(|n| {
            if (20_000..20_500).contains(&n) {
                0.5
            } else {
                0.0
            }
        })
        .collect();
    no_signal(&mut f, &rec, "rect pulse");
}

#[test]
fn qa_gaussian_noise_is_no_signal() {
    // QA: Gaussian noise alone peaks at confidence 5.3 over 200 seeds.
    let mut f = fixture(MAX_DELAY_MS);
    for seed in 1..=40u64 {
        let mut rng = Rng::new(seed);
        let rec: Vec<f32> = (0..f.rec_len).map(|_| (0.3 * rng.gauss()) as f32).collect();
        let e = no_signal(&mut f, &rec, &format!("noise seed {seed}"));
        assert!(e.recorded_peak > 0.5);
    }
    let mut f = fixture(MIN_DELAY_MS);
    let mut rng = Rng::new(42);
    let rec: Vec<f32> = (0..f.rec_len).map(|_| (0.3 * rng.gauss()) as f32).collect();
    no_signal(&mut f, &rec, "noise, short window");
}

#[test]
fn silence_is_no_signal() {
    let mut f = fixture(MAX_DELAY_MS);
    let rec = vec![0.0f32; f.rec_len];
    let e = no_signal(&mut f, &rec, "silence");
    assert_eq!(e.recorded_peak, 0.0);
    assert_eq!(e.rejection, Some(Rejection::Silence));
    // Near-silent (-130 dBFS) chirp.
    let rec = f.delayed(100.0, 3e-7);
    no_signal(&mut f, &rec, "-130 dBFS");
    // Too short to contain the chirp.
    no_signal(&mut f, &rec[..100], "short");
    // Non-finite samples are ignored rather than poisoning the result.
    let mut rec = f.delayed(500.0, 0.5);
    rec[10] = f32::NAN;
    rec[11] = f32::INFINITY;
    check(&mut f, &rec, 500.0, 0.02, "with NaN");
}

/// Prints the numbers quoted in the M1-fix report: QA's cases before/after,
/// accuracy and detection rate. Run with
/// `cargo test --release -p hearing-core -- --ignored --nocapture qa_report`.
#[test]
#[ignore = "report, run explicitly in release"]
fn qa_report() {
    let mut f = fixture(MAX_DELAY_MS);
    let show = |what: &str, e: &DelayEstimate| {
        println!(
            "{what:<44} detected {:5} delay {:10.3} conf {:7.1} rejection {:?}",
            e.detected, e.delay_frames, e.confidence, e.rejection
        )
    };
    // Tap.
    let tau = 0.010 * SR;
    let rec: Vec<f32> = (0..f.rec_len)
        .map(|n| {
            if n < 30_000 {
                0.0
            } else {
                let t = (n - 30_000) as f64;
                (0.5 * (-t / tau).exp() * (2.0 * std::f64::consts::PI * 2000.0 * t / SR).sin())
                    as f32
            }
        })
        .collect();
    show("2 kHz tap (tau 10 ms), 2 s window", &f.estimate(&rec));
    let mut rec = vec![0.0f32; f.rec_len];
    rec[40_000] = 0.8;
    show("click, 2 s window", &f.estimate(&rec));
    let rec: Vec<f32> = (0..f.rec_len)
        .map(|n| if n < 40_000 { 0.0 } else { 0.5 })
        .collect();
    show("DC step 0 -> 0.5", &f.estimate(&rec));
    let mut worst: f32 = 0.0;
    for seed in 1..=200u64 {
        let mut rng = Rng::new(seed);
        let rec: Vec<f32> = (0..f.rec_len).map(|_| (0.3 * rng.gauss()) as f32).collect();
        let e = f.estimate(&rec);
        assert!(!e.detected);
        worst = worst.max(e.confidence);
    }
    println!("Gaussian noise, 200 seeds: max confidence {worst:.1}, none detected");
    let mut s = fixture(MIN_DELAY_MS);
    for d in [2400.0, 2402.0, 2420.0, 2500.0] {
        let rec = s.delayed(d, 0.5);
        show(&format!("50 ms window, true delay {d}"), &s.estimate(&rec));
    }
    let mut g = fixture(500.0);
    for ms in [1.0, 3.0, 10.0, 50.0] {
        let mut rec = g.delayed(2000.0, 0.3);
        g.add_chirp(&mut rec, 2000.0 + ms * 48.0, 0.36);
        show(
            &format!("direct 2000 + echo 1.2x at +{ms} ms"),
            &g.estimate(&rec),
        );
    }
    // Accuracy.
    let mut worst_clean: f64 = 0.0;
    let mut worst_noisy: f64 = 0.0;
    let mut rng = Rng::new(11);
    for i in 0..200 {
        let d = 37.123 + 450.77 * i as f64;
        let rec = f.delayed(d, 0.5);
        worst_clean = worst_clean.max((f.estimate(&rec).delay_frames - d).abs());
        let mut rec = rec;
        for x in rec.iter_mut() {
            *x += (0.125f64.sqrt() * rng.gauss()) as f32;
        }
        let e = f.estimate(&rec);
        assert!(e.detected);
        worst_noisy = worst_noisy.max((e.delay_frames - d).abs());
    }
    println!(
        "worst error over 200 delays: clean {worst_clean:.4} frames, 0 dB SNR {worst_noisy:.4}"
    );
    for snr in [-9.0, -12.0, -15.0, -18.0] {
        let sigma = (0.125f64 * 10f64.powf(-snr / 10.0)).sqrt();
        let mut hits = 0;
        let mut wrong = 0;
        for seed in 0..100u64 {
            let mut rng = Rng::new(1000 + seed);
            let d = 500.0 + 911.1 * seed as f64;
            let mut rec = f.delayed(d, 0.5);
            for x in rec.iter_mut() {
                *x += (sigma * rng.gauss()) as f32;
            }
            let e = f.estimate(&rec);
            if e.detected {
                hits += 1;
                if (e.delay_frames - d).abs() > 1.0 {
                    wrong += 1;
                }
            }
        }
        println!("SNR {snr:5.1} dB: detected {hits}/100, wrong {wrong}");
    }
}

/// Run with `cargo test --release -p hearing-core -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement, run explicitly in release"]
fn estimator_timing_2s_window() {
    let t0 = std::time::Instant::now();
    let mut f = fixture(MAX_DELAY_MS);
    let setup = t0.elapsed();
    let rec = f.delayed(40_000.5, 0.5);
    let t1 = std::time::Instant::now();
    let runs = 20;
    for _ in 0..runs {
        assert!(f.estimate(&rec).detected);
    }
    let per = t1.elapsed() / runs;
    println!(
        "fft_len {} | setup (planning + chirp spectra) {setup:?} | estimate {per:?} per 2 s window",
        f.est.fft_len()
    );
}
