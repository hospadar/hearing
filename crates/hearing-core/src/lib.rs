//! hearing-core: the real-time audio core of the live-listen app.
//!
//! Pure Rust, no C dependencies. The C ABI lives in the `hearing-ffi` crate.
//!
//! ```
//! use hearing_core::{Engine, EngineConfig};
//! let (mut engine, control) = Engine::new(EngineConfig {
//!     sample_rate: 48_000.0, in_channels: 2, out_channels: 2, max_frames: 256,
//! }).unwrap();
//! control.set_passthrough_enabled(true);
//! let input = vec![0.0f32; 256 * 2];
//! let mut output = vec![0.0f32; 256 * 2];
//! engine.process(Some(&input), &mut output, 256); // on the audio thread
//! let meters = control.meters();                    // on the control thread
//! assert_eq!(meters.frames_processed, 256);
//! ```

#![deny(unsafe_op_in_unsafe_fn)]

pub mod engine;
pub mod latency;
pub mod limiter;
pub mod meter;

pub use engine::{
    ConfigError, Control, Engine, EngineConfig, LatencyResult, LatencyStatus, CEILING_DB_RANGE,
    DEFAULT_GUARD_HOLD_MS, DEFAULT_GUARD_THRESHOLD_DB, GAIN_DB_RANGE, GAIN_FALL_MS, GAIN_FLOOR_DB,
    GAIN_RISE_MAX_DB_PER_S, GAIN_RISE_MS, GUARD_HOLD_MS_RANGE, GUARD_MAX_GAP_MS,
    GUARD_THRESHOLD_DB_RANGE, INITIAL_CEILING_DB, INITIAL_MASTER_GAIN_DB, MAX_FRAMES_LIMIT,
    SAMPLE_RATE_RANGE, TEST_LEVEL_DB_RANGE,
};
pub use latency::{
    ChirpParams, DelayEstimate, DelayEstimator, Rejection, MAX_DELAY_MS, MIN_CONFIDENCE,
    MIN_DELAY_MS,
};
pub use limiter::Limiter;
pub use meter::Meters;

/// Maximum channels supported on either side (`HC_MAX_CHANNELS`).
pub const MAX_CHANNELS: usize = 8;

/// Crate version, e.g. "0.1.0".
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Decibels to linear amplitude.
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}
