//! hearing-bench: desktop bench for `hearing-core`.
//!
//! The binary (`src/main.rs`) is a thin CLI over these modules so the
//! hardware-free parts (`simulate`, `process`) can be tested directly:
//!
//! * [`simulate`] — software loopback with a known delay; checks the latency
//!   test end to end without audio hardware (runs in CI).
//! * [`pipeline`] + [`process`] — offline WAV processing in fixed-size blocks
//!   through a chain of [`pipeline::Stage`]s (the engine is the first stage;
//!   later milestones slot noise suppression etc. in after it).
//! * [`live`] — cpal input/output streams bridged by a lock-free ring, used by
//!   the `devices`, `passthrough` and `latency` subcommands.
//! * [`perf`] — ns per frame of `Engine::process` (the real-time hot path).

pub mod live;
pub mod perf;
pub mod pipeline;
pub mod process;
pub mod simulate;
pub mod stats;

/// Linear amplitude to dBFS (`-inf` for 0).
pub fn lin_to_db(x: f32) -> f32 {
    20.0 * x.log10()
}

/// Format a linear level as dBFS with one decimal, `-inf` for silence.
pub fn fmt_db(x: f32) -> String {
    if x <= 0.0 {
        "  -inf".to_string()
    } else {
        format!("{:6.1}", lin_to_db(x))
    }
}
