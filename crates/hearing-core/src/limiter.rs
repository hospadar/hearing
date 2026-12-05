//! Always-on, zero-latency output limiter.
//!
//! There is no lookahead (lookahead would add latency, which is the one thing
//! this app cannot afford). Instead:
//!
//! 1. **Instant attack**: if a sample would exceed the ceiling, the gain drops
//!    immediately to exactly `ceiling / |x|` for that sample.
//! 2. **Smooth release**: once the signal falls back, the gain recovers towards
//!    1.0 with a one-pole curve (time constant [`RELEASE_MS`]), so sustained loud
//!    signals are gain-ridden rather than clipped on every cycle.
//! 3. **Hard clip** to `±ceiling` as the final guarantee (covers float rounding
//!    in `x * ceiling / |x|`).
//!
//! A signal that never exceeds the ceiling is passed through bit-exactly.

/// Release time constant in milliseconds.
pub const RELEASE_MS: f32 = 50.0;

/// When the reduction is this close to its target it snaps to it, so the
/// release curve never decays into denormal territory.
const SNAP: f32 = 1e-7;

/// Limiter state. Owned by the audio thread.
///
/// The state is the gain *reduction* `r = 1 - gain` rather than the gain: near
/// unity an f32 gain cannot represent the small release increments (they round
/// away and the release stalls just below 1.0), whereas `r` decays towards 0
/// with full relative precision.
#[derive(Debug, Clone)]
pub struct Limiter {
    reduction: f32,
    release_coef: f32,
    /// Largest reduction since [`Limiter::take_min_gain`] was last called.
    max_reduction: f32,
}

impl Limiter {
    /// Create a limiter for `sample_rate` Hz.
    pub fn new(sample_rate: f64) -> Self {
        let release_samples = (RELEASE_MS as f64 / 1000.0) * sample_rate;
        let release_coef = (1.0 - (-1.0 / release_samples.max(1.0)).exp()) as f32;
        Self {
            reduction: 0.0,
            release_coef,
            max_reduction: 0.0,
        }
    }

    /// Process one sample against `ceiling` (linear, > 0).
    ///
    /// Postcondition: `|result| <= ceiling` for every input, including NaN and
    /// infinities (non-finite input is treated as silence).
    #[inline]
    pub fn process(&mut self, x: f32, ceiling: f32) -> f32 {
        if !x.is_finite() {
            return 0.0;
        }
        let a = x.abs();
        let target = if a > ceiling { 1.0 - ceiling / a } else { 0.0 };
        if target > self.reduction {
            // Instant attack.
            self.reduction = target;
        } else {
            // Release: one-pole towards the (smaller) target reduction.
            self.reduction += (target - self.reduction) * self.release_coef;
            if self.reduction - target < SNAP {
                self.reduction = target;
            }
        }
        if self.reduction > self.max_reduction {
            self.max_reduction = self.reduction;
        }
        let gain = 1.0 - self.reduction;
        // Final guarantee: `1 - (1 - c/a)` can round slightly above c/a, so
        // hard-clip. `clamp` cannot see NaN here: x is finite, gain in [0, 1].
        (x * gain).clamp(-ceiling, ceiling)
    }

    /// Current gain (1.0 = no reduction).
    pub fn gain(&self) -> f32 {
        1.0 - self.reduction
    }

    /// Current gain reduction as `1 - gain` (0 = none). The feedback guard
    /// compares this against a precomputed threshold, avoiding a log per
    /// sample.
    #[inline]
    pub fn reduction(&self) -> f32 {
        self.reduction
    }

    /// Return the smallest gain applied since the previous call and reset the
    /// tracker to the current gain.
    pub fn take_min_gain(&mut self) -> f32 {
        let m = 1.0 - self.max_reduction;
        self.max_reduction = self.reduction;
        m
    }

    /// Reset to unity gain.
    pub fn reset(&mut self) {
        self.reduction = 0.0;
        self.max_reduction = 0.0;
    }
}

/// Convert a linear gain (<= 1) to gain reduction in dB (>= 0).
pub fn gain_to_reduction_db(gain: f32) -> f32 {
    if gain >= 1.0 {
        0.0
    } else if gain > 0.0 {
        -20.0 * gain.log10()
    } else {
        // Unreachable in practice (the limiter gain is always > 0); report a
        // large finite value rather than inf.
        200.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f64 = 48_000.0;

    /// Small deterministic PRNG so the tests need no dependencies.
    struct Rng(u64);
    impl Rng {
        fn next_f32(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
    }

    fn ceilings() -> [f32; 5] {
        // -40, -20, -6, -1, 0 dBFS
        [0.01, 0.1, 0.501_187, 0.891_250_9, 1.0]
    }

    fn assert_bounded(signal: impl Iterator<Item = f32>, ceiling: f32) {
        let mut lim = Limiter::new(SR);
        for (i, x) in signal.enumerate() {
            let y = lim.process(x, ceiling);
            assert!(
                y.abs() <= ceiling,
                "sample {i}: |{y}| > ceiling {ceiling} (input {x})"
            );
        }
    }

    #[test]
    fn sine_never_exceeds_ceiling() {
        for c in ceilings() {
            for amp in [0.5f32, 1.0, 4.0, 100.0] {
                for freq in [50.0f32, 1000.0, 11_025.0, 23_900.0] {
                    let sig = (0..48_000).map(move |n| {
                        amp * (2.0 * std::f32::consts::PI * freq * n as f32 / SR as f32).sin()
                    });
                    assert_bounded(sig, c);
                }
            }
        }
    }

    #[test]
    fn noise_never_exceeds_ceiling() {
        for c in ceilings() {
            for amp in [0.3f32, 1.0, 10.0, 1e6] {
                let mut rng = Rng(0x1234_5678_9abc_def1);
                let sig = (0..48_000).map(move |_| amp * rng.next_f32());
                assert_bounded(sig, c);
            }
        }
    }

    #[test]
    fn impulses_and_steps_never_exceed_ceiling() {
        for c in ceilings() {
            // Impulse train of alternating sign with quiet gaps.
            let imp = (0..48_000).map(|n| match n % 997 {
                0 => 1.0,
                1 => -1.0,
                500 => 8.0,
                _ => 0.0,
            });
            assert_bounded(imp, c);
            // Full-scale steps: silence -> +1 -> -1 -> silence -> +1 ...
            let steps = (0..48_000).map(|n| match (n / 4800) % 4 {
                0 => 0.0,
                1 => 1.0,
                2 => -1.0,
                _ => 0.0,
            });
            assert_bounded(steps, c);
            // Extreme values, including non-finite ones.
            let extreme = [
                f32::MAX,
                -f32::MAX,
                f32::MIN_POSITIVE,
                f32::INFINITY,
                f32::NEG_INFINITY,
                f32::NAN,
                1.0,
                -1.0,
            ]
            .into_iter()
            .cycle()
            .take(1000);
            assert_bounded(extreme, c);
        }
    }

    #[test]
    fn below_ceiling_passes_unchanged() {
        for c in ceilings() {
            let mut lim = Limiter::new(SR);
            for n in 0..48_000 {
                let x = 0.99 * c * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / 48_000.0).sin();
                let y = lim.process(x, c);
                assert_eq!(y, x, "sample {n} altered below the ceiling");
            }
            assert_eq!(lim.take_min_gain(), 1.0);
        }
    }

    #[test]
    fn release_recovers_to_unity() {
        let mut lim = Limiter::new(SR);
        lim.process(10.0, 1.0);
        assert!((lim.gain() - 0.1).abs() < 1e-6);
        assert!((gain_to_reduction_db(lim.take_min_gain()) - 20.0).abs() < 1e-3);
        // After 1 s of silence (20 time constants) the gain is back at 1.
        for _ in 0..48_000 {
            lim.process(0.0, 1.0);
        }
        assert_eq!(lim.gain(), 1.0);
        assert_eq!(lim.process(0.5, 1.0), 0.5);
    }
}
