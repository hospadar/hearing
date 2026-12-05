//! hearing-bench CLI. See docs/bench.md.

use clap::{Args, Parser, Subcommand};
use hearing_bench::live::{self, GuardOptions, LatencyOptions, LiveOptions, PassthroughOptions};
use hearing_bench::perf::{self, PerfOptions};
use hearing_bench::process::{self, ProcessOptions};
use hearing_bench::simulate::{self, SimulateOptions};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "hearing-bench",
    version,
    about = "Desktop bench for the hearing-core audio engine"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone)]
struct DeviceArgs {
    /// Input device name (exact or unique substring; default: system default).
    #[arg(long)]
    input: Option<String>,
    /// Output device name (exact or unique substring; default: system default).
    #[arg(long)]
    output: Option<String>,
    /// Sample rate, Hz (both devices).
    #[arg(long, default_value_t = 48_000)]
    rate: u32,
    /// Device buffer size and engine block size, frames.
    #[arg(long, default_value_t = 128)]
    frames: u32,
    /// Use only the first N input channels (default: all, up to 8).
    #[arg(long)]
    in_channels: Option<usize>,
}

impl DeviceArgs {
    fn live(&self) -> LiveOptions {
        LiveOptions {
            input: self.input.clone(),
            output: self.output.clone(),
            rate: self.rate,
            frames: self.frames,
            in_channels: self.in_channels,
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// List input and output devices with their supported configurations.
    Devices,
    /// Live mic -> engine -> output with meters.
    Passthrough {
        #[command(flatten)]
        dev: DeviceArgs,
        /// Master gain, dB (clamped to -60..=+30).
        #[arg(long, default_value_t = -20.0, allow_negative_numbers = true)]
        gain_db: f32,
        /// Stop after this many seconds (default: run until Enter).
        #[arg(long)]
        seconds: Option<f64>,
        /// Allow passthrough to a built-in/loud speaker (acoustic feedback risk).
        #[arg(long)]
        allow_speakers: bool,
        #[command(flatten)]
        guard: GuardArgs,
    },
    /// Acoustic round-trip latency test (speaker->mic or earbud held to the mic).
    Latency {
        #[command(flatten)]
        dev: DeviceArgs,
        /// Input channel to record (0-based).
        #[arg(long, default_value_t = 0)]
        channel: usize,
        /// Longest delay to search for, ms (clamped to 50..=2000).
        #[arg(long, default_value_t = 1000.0)]
        max_delay_ms: f32,
        /// Test chirp peak level, dBFS (clamped to -60..=-6).
        #[arg(long, default_value_t = -12.0, allow_negative_numbers = true)]
        level_db: f32,
        /// Number of measurements.
        #[arg(long, default_value_t = 5)]
        repeat: usize,
    },
    /// Run a WAV file through the engine offline in fixed-size blocks.
    Process {
        /// Input WAV.
        #[arg(long = "in")]
        input: PathBuf,
        /// Output WAV (same format as the input unless --float).
        #[arg(long = "out")]
        output: PathBuf,
        /// Block size, frames.
        #[arg(long, default_value_t = 128)]
        frames: usize,
        /// Master gain, dB.
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
        gain_db: f32,
        /// Write 32-bit float output.
        #[arg(long)]
        float: bool,
        /// Turn the feedback guard off (on by default, as on a device: a file
        /// that holds the limiter above 12 dB for 250 ms is silenced from
        /// there on).
        #[arg(long)]
        no_guard: bool,
    },
    /// No hardware: loop the engine output back to its input through a known
    /// software delay and check the latency test recovers it.
    Simulate {
        /// True loopback delay, ms (rounded to whole frames; must be >= one block).
        #[arg(long)]
        delay_ms: f64,
        /// Block size, frames.
        #[arg(long, default_value_t = 128)]
        frames: usize,
        /// Sample rate, Hz.
        #[arg(long, default_value_t = 48_000.0)]
        rate: f64,
        /// White noise added at the input, dBFS RMS (default: none).
        #[arg(long, allow_negative_numbers = true)]
        noise_db: Option<f32>,
        /// Loopback path gain, dB.
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
        path_gain_db: f32,
        /// Test chirp peak level, dBFS.
        #[arg(long, default_value_t = -12.0, allow_negative_numbers = true)]
        level_db: f32,
    },
    /// Measure the cost of Engine::process (ns per frame) at 1, 2 and 8
    /// input channels and block sizes 64 and 256. Use a release build.
    Perf {
        /// Seconds of audio per repeat.
        #[arg(long, default_value_t = 2.0)]
        seconds: f64,
        /// Repeats per configuration (the best is reported).
        #[arg(long, default_value_t = 5)]
        repeats: usize,
    },
}

#[derive(Args, Clone)]
struct GuardArgs {
    /// Feedback guard threshold: limiter gain reduction in dB (clamped to 3..=40).
    #[arg(long, default_value_t = hearing_core::DEFAULT_GUARD_THRESHOLD_DB)]
    guard_threshold_db: f32,
    /// Feedback guard hold time, ms (clamped to 20..=2000).
    #[arg(long, default_value_t = hearing_core::DEFAULT_GUARD_HOLD_MS)]
    guard_hold_ms: f32,
    /// Turn the feedback guard off.
    #[arg(long)]
    no_guard: bool,
}

impl GuardArgs {
    fn options(&self) -> GuardOptions {
        GuardOptions {
            enabled: !self.no_guard,
            threshold_db: self.guard_threshold_db,
            hold_ms: self.guard_hold_ms,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Devices => live::list_devices(),
        Cmd::Passthrough {
            dev,
            gain_db,
            seconds,
            allow_speakers,
            guard,
        } => live::run_passthrough(&PassthroughOptions {
            live: dev.live(),
            gain_db,
            seconds,
            allow_speakers,
            guard: guard.options(),
        }),
        Cmd::Latency {
            dev,
            channel,
            max_delay_ms,
            level_db,
            repeat,
        } => live::run_latency(&LatencyOptions {
            live: dev.live(),
            channel,
            max_delay_ms,
            level_db,
            repeat: repeat.max(1),
        })
        .map(|_| ()),
        Cmd::Process {
            input,
            output,
            frames,
            gain_db,
            float,
            no_guard,
        } => process::process_file(&ProcessOptions {
            input,
            output: output.clone(),
            frames,
            gain_db,
            float_output: float,
            feedback_guard: !no_guard,
        })
        .map(|r| {
            print!("{r}");
            println!("wrote {}", output.display());
        }),
        Cmd::Simulate {
            delay_ms,
            frames,
            rate,
            noise_db,
            path_gain_db,
            level_db,
        } => run_simulate(delay_ms, frames, rate, noise_db, path_gain_db, level_db),
        Cmd::Perf { seconds, repeats } => {
            let opts = PerfOptions {
                seconds: seconds.max(0.01),
                repeats: repeats.max(1),
                ..PerfOptions::default()
            };
            let results = perf::run(&opts);
            print!("{}", perf::format(&opts, &results));
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_simulate(
    delay_ms: f64,
    frames: usize,
    rate: f64,
    noise_db: Option<f32>,
    path_gain_db: f32,
    level_db: f32,
) -> Result<(), String> {
    if !(delay_ms.is_finite() && delay_ms > 0.0) {
        return Err("--delay-ms must be a positive number".into());
    }
    let opts = SimulateOptions {
        noise_db,
        path_gain_db,
        level_db,
        ..SimulateOptions::with_delay_ms(rate, frames, delay_ms)
    };
    let r = simulate::run(&opts)?;
    println!(
        "simulate: {rate} Hz, block {frames} frames, path gain {path_gain_db} dB, noise {}, \
         chirp {level_db} dBFS",
        noise_db.map_or("none".to_string(), |n| format!("{n} dBFS RMS"))
    );
    println!(
        "true delay     {:9.3} ms ({} frames)",
        r.true_delay_frames as f64 * 1000.0 / rate,
        r.true_delay_frames
    );
    let res = r.result;
    match res.status {
        hearing_core::LatencyStatus::Done => println!(
            "measured delay {:9.3} ms ({:.2} frames), confidence {:.1}, error {:+.2} frames, {} blocks",
            res.delay_ms, res.delay_frames, res.confidence, r.error_frames, r.blocks
        ),
        s => println!(
            "measured: {s:?} (confidence {:.1}, recorded peak {:.4}, reason {:?})",
            res.confidence, res.recorded_peak, res.rejection
        ),
    }
    if r.passed() {
        println!("PASS (within 1 frame)");
        Ok(())
    } else {
        Err("FAIL: measured delay is not within 1 frame of the true delay".into())
    }
}
