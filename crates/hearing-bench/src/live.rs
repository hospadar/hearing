//! Live audio through cpal: `devices`, `passthrough` and `latency`.
//!
//! # Stream bridge
//!
//! cpal gives separate input and output streams with separate callbacks,
//! possibly different block sizes and (for different devices) different
//! clocks. The input callback converts its samples to `f32`, keeps the first
//! `in_channels` device channels, and pushes whole frames into a lock-free
//! SPSC ring ([`rtrb`]). The output callback pops input frames from the ring,
//! calls [`Engine::process`] in chunks of at most `--frames` frames, and
//! converts/fans the result out to the device's channels and sample format.
//!
//! Both callbacks are allocation-free, lock-free and never block. Glitches are
//! counted, not hidden:
//! * **underrun** — the output callback found fewer input frames than it
//!   needed; the missing frames are fed to the engine as silence.
//! * **overrun** — the ring was full; the newest input frames are dropped.
//! * **trim** — the ring held far more than needed (input clock faster than
//!   output, or a startup burst); the oldest frames are dropped to bring the
//!   delay back down.
//!
//! # What the ring adds to latency
//!
//! Every frame sits in the ring between the input and output callbacks, so a
//! latency measured through this bench includes the ring's fill level. The
//! output callback records the fill each time it reads; the minimum any
//! two-callback bridge needs is one output chunk, so `mean fill - chunk` is
//! overhead a single duplex callback (iOS RemoteIO) would not have.

use crate::fmt_db;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, Device, FromSample, Host, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedBufferSize,
};
use hearing_core::{Control, Engine, EngineConfig, LatencyStatus, MAX_CHANNELS};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

impl Direction {
    fn word(self) -> &'static str {
        match self {
            Direction::Input => "input",
            Direction::Output => "output",
        }
    }
}

/// Display name of a device.
pub fn device_name(d: &Device) -> String {
    d.description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "<unavailable>".to_string())
}

/// Heuristic: is this output a loudspeaker (acoustic feedback risk)?
///
/// cpal's CoreAudio backend does not report the transport type, so this goes by
/// the reported device type and by name ("MacBook Pro Speakers", "Built-in
/// Output", "Mac mini Speakers", "Studio Display Speakers", ...). It cannot
/// recognise every speaker (e.g. an HDMI TV), so treat a `false` with care.
pub fn looks_like_speaker(d: &Device) -> bool {
    let Ok(desc) = d.description() else {
        return false;
    };
    if desc.device_type() == cpal::DeviceType::Speaker {
        return true;
    }
    let n = desc.name().to_lowercase();
    n.contains("speaker") || n.contains("built-in output") || n.contains("internal speakers")
}

fn devices(host: &Host, dir: Direction) -> Result<Vec<Device>, String> {
    let it = match dir {
        Direction::Input => host.input_devices(),
        Direction::Output => host.output_devices(),
    };
    Ok(it
        .map_err(|e| format!("cannot enumerate {} devices: {e}", dir.word()))?
        .collect())
}

/// Find a device by name: exact (case-insensitive) match first, then a unique
/// substring match. `None` = the system default.
pub fn find_device(host: &Host, dir: Direction, name: Option<&str>) -> Result<Device, String> {
    let Some(name) = name else {
        let d = match dir {
            Direction::Input => host.default_input_device(),
            Direction::Output => host.default_output_device(),
        };
        return d.ok_or_else(|| format!("no default {} device", dir.word()));
    };
    let all = devices(host, dir)?;
    let want = name.to_lowercase();
    let names: Vec<String> = all.iter().map(device_name).collect();
    if let Some(i) = names.iter().position(|n| n.to_lowercase() == want) {
        return Ok(all[i].clone());
    }
    let hits: Vec<usize> = (0..all.len())
        .filter(|&i| names[i].to_lowercase().contains(&want))
        .collect();
    match hits.as_slice() {
        [i] => Ok(all[*i].clone()),
        [] => Err(format!(
            "no {} device matches \"{name}\". Available: {}",
            dir.word(),
            quoted_list(&names)
        )),
        _ => Err(format!(
            "\"{name}\" matches several {} devices: {}. Use a longer name.",
            dir.word(),
            quoted_list(&hits.iter().map(|&i| names[i].clone()).collect::<Vec<_>>())
        )),
    }
}

fn quoted_list(names: &[String]) -> String {
    if names.is_empty() {
        return "(none)".into();
    }
    names
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(", ")
}

fn fmt_buffer(b: &SupportedBufferSize) -> String {
    match b {
        SupportedBufferSize::Range { min, max } => format!("buffer {min}..={max} frames"),
        SupportedBufferSize::Unknown => "buffer range unknown".into(),
    }
}

/// The `devices` subcommand.
pub fn list_devices() -> Result<(), String> {
    let host = cpal::default_host();
    println!("Host: {:?}", host.id());
    for dir in [Direction::Input, Direction::Output] {
        let default_name = match dir {
            Direction::Input => host.default_input_device(),
            Direction::Output => host.default_output_device(),
        }
        .map(|d| device_name(&d));
        println!();
        println!(
            "{} devices:",
            if dir == Direction::Input {
                "Input"
            } else {
                "Output"
            }
        );
        let devs = devices(&host, dir)?;
        if devs.is_empty() {
            println!("  (none)");
        }
        for d in devs {
            let name = device_name(&d);
            let mut tags = Vec::new();
            if default_name.as_deref() == Some(name.as_str()) {
                tags.push("default");
            }
            if dir == Direction::Output && looks_like_speaker(&d) {
                tags.push("SPEAKER: passthrough needs --allow-speakers");
            }
            let tags = if tags.is_empty() {
                String::new()
            } else {
                format!("  [{}]", tags.join("; "))
            };
            println!("  \"{name}\"{tags}");
            let def = match dir {
                Direction::Input => d.default_input_config(),
                Direction::Output => d.default_output_config(),
            };
            match def {
                Ok(c) => println!(
                    "      default:   {} ch, {} Hz, {}, {}",
                    c.channels(),
                    c.sample_rate(),
                    c.sample_format(),
                    fmt_buffer(c.buffer_size())
                ),
                Err(e) => println!("      default:   unavailable ({e})"),
            }
            let ranges = match dir {
                Direction::Input => d.supported_input_configs().map(|i| i.collect::<Vec<_>>()),
                Direction::Output => d.supported_output_configs().map(|i| i.collect::<Vec<_>>()),
            };
            match ranges {
                Ok(rs) => {
                    for r in rs {
                        let rate = if r.min_sample_rate() == r.max_sample_rate() {
                            format!("{} Hz", r.min_sample_rate())
                        } else {
                            format!("{}-{} Hz", r.min_sample_rate(), r.max_sample_rate())
                        };
                        println!(
                            "      supported: {} ch, {rate}, {}, {}",
                            r.channels(),
                            r.sample_format(),
                            fmt_buffer(r.buffer_size())
                        );
                    }
                }
                Err(e) => println!("      supported: unavailable ({e})"),
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// A resolved device + stream configuration.
pub struct Endpoint {
    pub device: Device,
    pub name: String,
    pub config: StreamConfig,
    pub format: SampleFormat,
    pub buffer_range: SupportedBufferSize,
}

fn format_rank(f: SampleFormat) -> u32 {
    match f {
        SampleFormat::F32 => 0,
        SampleFormat::I32 => 1,
        SampleFormat::I24 => 2,
        SampleFormat::I16 => 3,
        _ => 10,
    }
}

fn supported_format(f: SampleFormat) -> bool {
    matches!(
        f,
        SampleFormat::F32
            | SampleFormat::I16
            | SampleFormat::I32
            | SampleFormat::I24
            | SampleFormat::U16
            | SampleFormat::I8
            | SampleFormat::U8
    )
}

/// Pick a config for `device` at `rate` Hz with a fixed buffer of `frames`.
/// Keeps the device's default channel count where possible and prefers f32.
pub fn choose_config(
    device: Device,
    dir: Direction,
    rate: u32,
    frames: u32,
) -> Result<Endpoint, String> {
    let name = device_name(&device);
    let ranges: Vec<_> = match dir {
        Direction::Input => device.supported_input_configs().map(|i| i.collect()),
        Direction::Output => device.supported_output_configs().map(|i| i.collect()),
    }
    .map_err(|e| format!("cannot query {} configs of \"{name}\": {e}", dir.word()))?;
    let default_ch = match dir {
        Direction::Input => device.default_input_config(),
        Direction::Output => device.default_output_config(),
    }
    .map(|c| c.channels())
    .ok();

    let best = ranges
        .iter()
        .filter(|r| r.min_sample_rate() <= rate && rate <= r.max_sample_rate())
        .filter(|r| supported_format(r.sample_format()))
        .min_by_key(|r| {
            (
                u32::from(Some(r.channels()) != default_ch),
                format_rank(r.sample_format()),
            )
        })
        .copied();
    let Some(r) = best else {
        let rates: Vec<String> = ranges
            .iter()
            .map(|r| {
                format!(
                    "{}-{} Hz ({} ch, {})",
                    r.min_sample_rate(),
                    r.max_sample_rate(),
                    r.channels(),
                    r.sample_format()
                )
            })
            .collect();
        return Err(format!(
            "{} device \"{name}\" has no supported configuration at {rate} Hz with a usable \
             sample format. It offers: {}",
            dir.word(),
            if rates.is_empty() {
                "nothing".into()
            } else {
                rates.join(", ")
            }
        ));
    };
    if let SupportedBufferSize::Range { min, max } = *r.buffer_size() {
        if frames < min || frames > max {
            return Err(format!(
                "{} device \"{name}\" does not support a {frames}-frame buffer \
                 (supported: {min}..={max})",
                dir.word()
            ));
        }
    }
    Ok(Endpoint {
        device,
        name,
        config: StreamConfig {
            channels: r.channels(),
            sample_rate: rate,
            buffer_size: BufferSize::Fixed(frames),
        },
        format: r.sample_format(),
        buffer_range: *r.buffer_size(),
    })
}

// ---------------------------------------------------------------------------
// Shared statistics (written by the callbacks with atomics only)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct LiveStats {
    in_callbacks: AtomicU64,
    out_callbacks: AtomicU64,
    underrun_events: AtomicU64,
    underrun_frames: AtomicU64,
    overrun_events: AtomicU64,
    overrun_frames: AtomicU64,
    trim_events: AtomicU64,
    trim_frames: AtomicU64,
    in_block_max: AtomicU32,
    out_block_max: AtomicU32,
    /// Ring fill (frames) seen by the output callback before each read.
    fill_min: AtomicU32,
    fill_max: AtomicU32,
    fill_sum: AtomicU64,
    fill_count: AtomicU64,
    /// OS-reported delays from cpal timestamps, ns (last value).
    in_os_latency_ns: AtomicU64,
    out_os_latency_ns: AtomicU64,
    stream_errors: AtomicU64,
    /// Any non-zero input sample seen since the last reset.
    input_nonzero: AtomicBool,
}

impl Default for LiveStats {
    fn default() -> Self {
        Self {
            in_callbacks: AtomicU64::new(0),
            out_callbacks: AtomicU64::new(0),
            underrun_events: AtomicU64::new(0),
            underrun_frames: AtomicU64::new(0),
            overrun_events: AtomicU64::new(0),
            overrun_frames: AtomicU64::new(0),
            trim_events: AtomicU64::new(0),
            trim_frames: AtomicU64::new(0),
            in_block_max: AtomicU32::new(0),
            out_block_max: AtomicU32::new(0),
            fill_min: AtomicU32::new(u32::MAX),
            fill_max: AtomicU32::new(0),
            fill_sum: AtomicU64::new(0),
            fill_count: AtomicU64::new(0),
            in_os_latency_ns: AtomicU64::new(0),
            out_os_latency_ns: AtomicU64::new(0),
            stream_errors: AtomicU64::new(0),
            input_nonzero: AtomicBool::new(false),
        }
    }
}

/// Glitch counters (cumulative).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    pub underrun_events: u64,
    pub underrun_frames: u64,
    pub overrun_events: u64,
    pub overrun_frames: u64,
    pub trim_events: u64,
    pub trim_frames: u64,
    pub stream_errors: u64,
}

impl Counters {
    pub fn since(&self, earlier: &Counters) -> Counters {
        Counters {
            underrun_events: self.underrun_events - earlier.underrun_events,
            underrun_frames: self.underrun_frames - earlier.underrun_frames,
            overrun_events: self.overrun_events - earlier.overrun_events,
            overrun_frames: self.overrun_frames - earlier.overrun_frames,
            trim_events: self.trim_events - earlier.trim_events,
            trim_frames: self.trim_frames - earlier.trim_frames,
            stream_errors: self.stream_errors - earlier.stream_errors,
        }
    }
    pub fn any(&self) -> bool {
        self.underrun_events + self.overrun_events + self.trim_events + self.stream_errors > 0
    }
}

impl std::fmt::Display for Counters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "underruns {} ({} frames), overruns {} ({} frames), trims {} ({} frames), stream errors {}",
            self.underrun_events,
            self.underrun_frames,
            self.overrun_events,
            self.overrun_frames,
            self.trim_events,
            self.trim_frames,
            self.stream_errors
        )
    }
}

/// Ring fill statistics over a window (frames).
#[derive(Debug, Clone, Copy, Default)]
pub struct Fill {
    pub min: u32,
    pub max: u32,
    pub mean: f64,
    pub samples: u64,
}

impl LiveStats {
    pub fn counters(&self) -> Counters {
        let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Counters {
            underrun_events: l(&self.underrun_events),
            underrun_frames: l(&self.underrun_frames),
            overrun_events: l(&self.overrun_events),
            overrun_frames: l(&self.overrun_frames),
            trim_events: l(&self.trim_events),
            trim_frames: l(&self.trim_frames),
            stream_errors: l(&self.stream_errors),
        }
    }

    /// Read and reset the ring-fill window. (Racy by a callback or two at the
    /// reset; fine for reporting.)
    pub fn take_fill(&self) -> Fill {
        let min = self.fill_min.swap(u32::MAX, Ordering::Relaxed);
        let max = self.fill_max.swap(0, Ordering::Relaxed);
        let sum = self.fill_sum.swap(0, Ordering::Relaxed);
        let n = self.fill_count.swap(0, Ordering::Relaxed);
        if n == 0 {
            return Fill::default();
        }
        Fill {
            min,
            max,
            mean: sum as f64 / n as f64,
            samples: n,
        }
    }

    /// True if any non-zero input sample arrived since the last call; resets.
    pub fn take_input_nonzero(&self) -> bool {
        self.input_nonzero.swap(false, Ordering::Relaxed)
    }

    pub fn block_sizes(&self) -> (u32, u32) {
        (
            self.in_block_max.load(Ordering::Relaxed),
            self.out_block_max.load(Ordering::Relaxed),
        )
    }

    pub fn callbacks(&self) -> (u64, u64) {
        (
            self.in_callbacks.load(Ordering::Relaxed),
            self.out_callbacks.load(Ordering::Relaxed),
        )
    }

    /// OS-reported (input, output) delays from cpal timestamps, ms.
    pub fn os_latency_ms(&self) -> (f64, f64) {
        (
            self.in_os_latency_ns.load(Ordering::Relaxed) as f64 / 1e6,
            self.out_os_latency_ns.load(Ordering::Relaxed) as f64 / 1e6,
        )
    }

    #[inline]
    fn record_fill(&self, frames: usize) {
        let f = frames.min(u32::MAX as usize) as u32;
        self.fill_min.fetch_min(f, Ordering::Relaxed);
        self.fill_max.fetch_max(f, Ordering::Relaxed);
        self.fill_sum.fetch_add(f as u64, Ordering::Relaxed);
        self.fill_count.fetch_add(1, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Callbacks
// ---------------------------------------------------------------------------

/// Owned by the input callback.
struct InputSide {
    producer: rtrb::Producer<f32>,
    dev_ch: usize,
    eng_in: usize,
    stats: Arc<LiveStats>,
}

impl InputSide {
    fn on_data<T>(&mut self, data: &[T], info: &cpal::InputCallbackInfo)
    where
        T: Sample,
        f32: FromSample<T>,
    {
        let st = &*self.stats;
        st.in_callbacks.fetch_add(1, Ordering::Relaxed);
        let ts = info.timestamp();
        if let Some(d) = ts.callback.checked_duration_since(ts.capture) {
            st.in_os_latency_ns
                .store(d.as_nanos() as u64, Ordering::Relaxed);
        }
        let frames = data.len() / self.dev_ch;
        st.in_block_max.fetch_max(frames as u32, Ordering::Relaxed);
        if !st.input_nonzero.load(Ordering::Relaxed) && data.iter().any(|s| *s != T::EQUILIBRIUM) {
            st.input_nonzero.store(true, Ordering::Relaxed);
        }

        let free = self.producer.slots() / self.eng_in;
        let n = frames.min(free);
        if n < frames {
            st.overrun_events.fetch_add(1, Ordering::Relaxed);
            st.overrun_frames
                .fetch_add((frames - n) as u64, Ordering::Relaxed);
        }
        if n == 0 {
            return;
        }
        if let Ok(chunk) = self.producer.write_chunk_uninit(n * self.eng_in) {
            let eng_in = self.eng_in;
            let it = data
                .chunks_exact(self.dev_ch)
                .take(n)
                .flat_map(move |fr| fr[..eng_in].iter().map(|s| s.to_sample::<f32>()));
            chunk.fill_from_iter(it);
        }
    }
}

/// Owned by the output callback: the engine lives here.
struct OutputSide {
    engine: Engine,
    consumer: rtrb::Consumer<f32>,
    in_buf: Box<[f32]>,
    out_buf: Box<[f32]>,
    dev_ch: usize,
    eng_in: usize,
    eng_out: usize,
    chunk: usize,
    stats: Arc<LiveStats>,
}

impl OutputSide {
    fn on_data<T>(&mut self, data: &mut [T], info: &cpal::OutputCallbackInfo)
    where
        T: Sample + FromSample<f32>,
    {
        let st = &*self.stats;
        st.out_callbacks.fetch_add(1, Ordering::Relaxed);
        let ts = info.timestamp();
        if let Some(d) = ts.playback.checked_duration_since(ts.callback) {
            st.out_os_latency_ns
                .store(d.as_nanos() as u64, Ordering::Relaxed);
        }
        let total = data.len() / self.dev_ch;
        st.out_block_max.fetch_max(total as u32, Ordering::Relaxed);

        // Drift / startup-burst guard: if the ring holds far more than one
        // input block plus one output chunk, drop the oldest frames.
        let in_block = st.in_block_max.load(Ordering::Relaxed) as usize;
        if in_block > 0 {
            let fill = self.consumer.slots() / self.eng_in;
            let target = in_block + self.chunk;
            if fill > 2 * target {
                let drop = fill - target;
                if let Ok(c) = self.consumer.read_chunk(drop * self.eng_in) {
                    c.commit_all();
                    st.trim_events.fetch_add(1, Ordering::Relaxed);
                    st.trim_frames.fetch_add(drop as u64, Ordering::Relaxed);
                }
            }
        }

        let mut done = 0;
        while done < total {
            let n = (total - done).min(self.chunk);
            let need = n * self.eng_in;
            let avail = self.consumer.slots();
            st.record_fill(avail / self.eng_in);
            let take = need.min(avail - avail % self.eng_in);
            if take < need {
                st.underrun_events.fetch_add(1, Ordering::Relaxed);
                st.underrun_frames
                    .fetch_add(((need - take) / self.eng_in) as u64, Ordering::Relaxed);
            }
            if take > 0 {
                if let Ok(c) = self.consumer.read_chunk(take) {
                    let (a, b) = c.as_slices();
                    self.in_buf[..a.len()].copy_from_slice(a);
                    self.in_buf[a.len()..a.len() + b.len()].copy_from_slice(b);
                    c.commit_all();
                }
            }
            self.in_buf[take..need].fill(0.0);
            let out = &mut self.out_buf[..n * self.eng_out];
            self.engine.process(Some(&self.in_buf[..need]), out, n);

            let dst = &mut data[done * self.dev_ch..(done + n) * self.dev_ch];
            for (f, frame) in dst.chunks_exact_mut(self.dev_ch).enumerate() {
                let src = &self.out_buf[f * self.eng_out..(f + 1) * self.eng_out];
                for (c, s) in frame.iter_mut().enumerate() {
                    // Device channels beyond the engine's 8 repeat the last
                    // engine channel (the engine output is mono anyway).
                    *s = T::from_sample(src[c.min(self.eng_out - 1)]);
                }
            }
            done += n;
        }
    }
}

macro_rules! dispatch_format {
    ($fmt:expr, $f:ident, $($arg:expr),*) => {
        match $fmt {
            SampleFormat::F32 => $f::<f32>($($arg),*),
            SampleFormat::I16 => $f::<i16>($($arg),*),
            SampleFormat::I32 => $f::<i32>($($arg),*),
            SampleFormat::I24 => $f::<cpal::I24>($($arg),*),
            SampleFormat::U16 => $f::<u16>($($arg),*),
            SampleFormat::I8 => $f::<i8>($($arg),*),
            SampleFormat::U8 => $f::<u8>($($arg),*),
            other => Err(format!("unsupported sample format {other}")),
        }
    };
}

fn error_callback(which: &'static str, stats: Arc<LiveStats>) -> impl FnMut(cpal::Error) + Send {
    move |e| {
        stats.stream_errors.fetch_add(1, Ordering::Relaxed);
        // Error callbacks are not the real-time data callback; printing is OK.
        eprintln!("!! {which} stream error: {e}");
    }
}

fn build_input<T>(ep: &Endpoint, mut side: InputSide) -> Result<Stream, String>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let errs = error_callback("input", Arc::clone(&side.stats));
    ep.device
        .build_input_stream::<T, _, _>(
            ep.config,
            move |data: &[T], info| side.on_data(data, info),
            errs,
            None,
        )
        .map_err(|e| {
            format!(
                "cannot open input stream on \"{}\" ({:?}): {e}",
                ep.name, ep.config
            )
        })
}

fn build_output<T>(ep: &Endpoint, mut side: OutputSide) -> Result<Stream, String>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let errs = error_callback("output", Arc::clone(&side.stats));
    ep.device
        .build_output_stream::<T, _, _>(
            ep.config,
            move |data: &mut [T], info| side.on_data(data, info),
            errs,
            None,
        )
        .map_err(|e| {
            format!(
                "cannot open output stream on \"{}\" ({:?}): {e}",
                ep.name, ep.config
            )
        })
}

// ---------------------------------------------------------------------------
// Session
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LiveOptions {
    pub input: Option<String>,
    pub output: Option<String>,
    pub rate: u32,
    pub frames: u32,
    /// Use only the first N device input channels (default: all, up to 8).
    pub in_channels: Option<usize>,
}

/// Running input + output streams with an engine in the output callback.
pub struct LiveSession {
    pub control: Control,
    pub stats: Arc<LiveStats>,
    pub input: Endpoint,
    pub output: Endpoint,
    pub eng_in: usize,
    pub eng_out: usize,
    pub ring_frames: usize,
    _in_stream: Stream,
    _out_stream: Stream,
}

/// Resolve the output device only (for the speaker check before starting).
pub fn resolve_output(opts: &LiveOptions) -> Result<Device, String> {
    find_device(
        &cpal::default_host(),
        Direction::Output,
        opts.output.as_deref(),
    )
}

impl LiveSession {
    /// Open both devices, create the engine and start streaming. Passthrough
    /// is left disabled (the engine's initial state); the caller enables it.
    pub fn start(opts: &LiveOptions) -> Result<Self, String> {
        if opts.frames == 0 {
            return Err("--frames must be at least 1".into());
        }
        let host = cpal::default_host();
        let in_dev = find_device(&host, Direction::Input, opts.input.as_deref())?;
        let out_dev = find_device(&host, Direction::Output, opts.output.as_deref())?;
        let input = choose_config(in_dev, Direction::Input, opts.rate, opts.frames)?;
        let output = choose_config(out_dev, Direction::Output, opts.rate, opts.frames)?;

        let dev_in = input.config.channels as usize;
        let dev_out = output.config.channels as usize;
        if dev_in == 0 || dev_out == 0 {
            return Err("device reports zero channels".into());
        }
        let mut eng_in = dev_in.min(MAX_CHANNELS);
        if let Some(n) = opts.in_channels {
            if n == 0 || n > eng_in {
                return Err(format!(
                    "--in-channels {n} is out of range: \"{}\" has {dev_in} channels (engine max {MAX_CHANNELS})",
                    input.name
                ));
            }
            eng_in = n;
        }
        let eng_out = dev_out.min(MAX_CHANNELS);
        let chunk = opts.frames as usize;

        let (engine, control) = Engine::new(EngineConfig {
            sample_rate: opts.rate as f64,
            in_channels: eng_in,
            out_channels: eng_out,
            max_frames: chunk,
        })
        .map_err(|e| format!("engine config rejected: {e}"))?;

        // 250 ms of headroom (or 16 blocks): overruns only if output stalls.
        let ring_frames = ((opts.rate as usize) / 4).max(16 * chunk);
        let (producer, consumer) = rtrb::RingBuffer::new(ring_frames * eng_in);
        let stats = Arc::new(LiveStats::default());

        let in_side = InputSide {
            producer,
            dev_ch: dev_in,
            eng_in,
            stats: Arc::clone(&stats),
        };
        let out_side = OutputSide {
            engine,
            consumer,
            in_buf: vec![0.0; chunk * eng_in].into_boxed_slice(),
            out_buf: vec![0.0; chunk * eng_out].into_boxed_slice(),
            dev_ch: dev_out,
            eng_in,
            eng_out,
            chunk,
            stats: Arc::clone(&stats),
        };
        // On macOS, opening an input device blocks inside CoreAudio while the
        // system waits for an answer to the microphone-permission prompt; in a
        // non-interactive session that can be forever. Say so instead of
        // hanging silently.
        let (opened_tx, opened_rx) = std::sync::mpsc::channel::<()>();
        let in_name = input.name.clone();
        std::thread::spawn(move || {
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                opened_rx.recv_timeout(Duration::from_secs(5))
            {
                eprintln!(
                    "!! Opening input \"{in_name}\" has taken more than 5 s. macOS is probably \
                     waiting for the microphone-permission prompt to be answered (it is shown \
                     for the app that launched this command, e.g. your terminal). Answer it, or \
                     enable the app in System Settings > Privacy & Security > Microphone and \
                     re-run. Ctrl-C to abort."
                );
            }
        });
        let in_stream = dispatch_format!(input.format, build_input, &input, in_side);
        let _ = opened_tx.send(());
        let in_stream = in_stream?;
        let out_stream = dispatch_format!(output.format, build_output, &output, out_side)?;
        // Input first, so the output's first read finds data (any startup
        // excess is trimmed by the output callback).
        in_stream
            .play()
            .map_err(|e| format!("cannot start input \"{}\": {e}", input.name))?;
        out_stream
            .play()
            .map_err(|e| format!("cannot start output \"{}\": {e}", output.name))?;
        Ok(Self {
            control,
            stats,
            input,
            output,
            eng_in,
            eng_out,
            ring_frames,
            _in_stream: in_stream,
            _out_stream: out_stream,
        })
    }

    pub fn rate(&self) -> f64 {
        self.output.config.sample_rate as f64
    }

    pub fn chunk(&self) -> usize {
        match self.output.config.buffer_size {
            BufferSize::Fixed(n) => n as usize,
            BufferSize::Default => 0,
        }
    }

    /// Print the opened configuration.
    pub fn describe(&self) {
        let ep = |e: &Endpoint| {
            format!(
                "\"{}\": {} ch {} @ {} Hz, requested buffer {} frames ({})",
                e.name,
                e.config.channels,
                e.format,
                e.config.sample_rate,
                self.chunk(),
                fmt_buffer(&e.buffer_range)
            )
        };
        println!("input : {}", ep(&self.input));
        println!("output: {}", ep(&self.output));
        let dev_in = self.input.config.channels as usize;
        let dev_out = self.output.config.channels as usize;
        let mut notes = Vec::new();
        if self.eng_in < dev_in {
            notes.push(format!(
                "using input channels 0..{} of {dev_in}",
                self.eng_in
            ));
        }
        if dev_out > self.eng_out {
            notes.push(format!(
                "device output channels {}..{dev_out} repeat channel {}",
                self.eng_out,
                self.eng_out - 1
            ));
        }
        println!(
            "engine: {} in -> mono -> {} out, {} frames/chunk; ring capacity {} frames{}",
            self.eng_in,
            self.eng_out,
            self.chunk(),
            self.ring_frames,
            if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join("; "))
            }
        );
    }

    /// Wait for both callbacks to run, then let the ring settle.
    pub fn warm_up(&self, settle: Duration) -> Result<(), String> {
        let t0 = Instant::now();
        loop {
            let (i, o) = self.stats.callbacks();
            if i > 2 && o > 2 {
                break;
            }
            if t0.elapsed() > Duration::from_secs(3) {
                return Err(format!(
                    "audio callbacks are not running after 3 s (input callbacks {i}, output \
                     callbacks {o}). If input is 0, the process may be waiting for microphone \
                     permission (System Settings > Privacy & Security > Microphone)."
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(settle);
        let _ = self.stats.take_fill();
        let _ = self.control.meters();
        Ok(())
    }

    fn ms(&self, frames: f64) -> f64 {
        frames * 1000.0 / self.rate()
    }

    /// Explain the ring's contribution for a fill window.
    pub fn ring_note(&self, fill: &Fill) -> String {
        let chunk = self.chunk() as f64;
        let excess = (fill.mean - chunk).max(0.0);
        format!(
            "bench ring fill when the output read it: min {} / mean {:.0} / max {} frames \
             (mean {:.2} ms). One output chunk ({} frames, {:.2} ms) is the minimum any \
             separate-callback bridge needs; the excess of ~{:.0} frames ({:.2} ms) is bench \
             overhead a single duplex callback (iOS RemoteIO) would not have.",
            fill.min,
            fill.mean,
            fill.max,
            self.ms(fill.mean),
            self.chunk(),
            self.ms(chunk),
            excess,
            self.ms(excess)
        )
    }
}

// ---------------------------------------------------------------------------
// passthrough
// ---------------------------------------------------------------------------

/// Feedback guard settings (see `Control::set_feedback_guard`).
#[derive(Debug, Clone, Copy)]
pub struct GuardOptions {
    pub enabled: bool,
    pub threshold_db: f32,
    pub hold_ms: f32,
}

impl Default for GuardOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: hearing_core::DEFAULT_GUARD_THRESHOLD_DB,
            hold_ms: hearing_core::DEFAULT_GUARD_HOLD_MS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PassthroughOptions {
    pub live: LiveOptions,
    pub gain_db: f32,
    pub seconds: Option<f64>,
    pub allow_speakers: bool,
    pub guard: GuardOptions,
}

const SPEAKER_WARNING: &str = "\
!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!
!!  WARNING: the output device looks like a LOUDSPEAKER.               !!
!!  Mic -> speaker passthrough creates an acoustic feedback loop that  !!
!!  can howl loudly. Use headphones.                                   !!
!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!";

/// The `passthrough` subcommand.
pub fn run_passthrough(opts: &PassthroughOptions) -> Result<(), String> {
    let out_dev = resolve_output(&opts.live)?;
    if looks_like_speaker(&out_dev) {
        eprintln!("{SPEAKER_WARNING}");
        if !opts.allow_speakers {
            return Err(format!(
                "refusing passthrough to \"{}\" (speaker). Choose headphones with --output, \
                 or pass --allow-speakers if you really mean it (keep the gain low).",
                device_name(&out_dev)
            ));
        }
        eprintln!(
            "--allow-speakers given: continuing at {} dB master gain.\n",
            opts.gain_db
        );
    }

    let s = LiveSession::start(&opts.live)?;
    s.describe();
    s.control.set_master_gain_db(opts.gain_db);
    let g = opts.guard;
    s.control
        .set_feedback_guard(g.enabled, g.threshold_db, g.hold_ms);
    s.warm_up(Duration::from_millis(300))?;
    let base = s.stats.counters();
    s.control.set_passthrough_enabled(true);
    println!(
        "passthrough ON (fades in over ~150 ms), master gain {} dB, limiter on, feedback guard {}. {}",
        opts.gain_db,
        if g.enabled {
            format!("on ({} dB for {} ms)", g.threshold_db, g.hold_ms)
        } else {
            "OFF".to_string()
        },
        match opts.seconds {
            Some(t) => format!("Running for {t} s (or press Enter to stop)."),
            None => "Press Enter to stop.".into(),
        }
    );
    let stop = stdin_stop_signal();
    let t0 = Instant::now();
    let mut ever_nonzero = false;
    let mut last_fill = Fill::default();
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let m = s.control.meters();
        let nz = s.stats.take_input_nonzero();
        ever_nonzero |= nz;
        let fill = s.stats.take_fill();
        if fill.samples > 0 {
            last_fill = fill;
        }
        let c = s.stats.counters().since(&base);
        let ins: Vec<String> = (0..s.eng_in)
            .map(|ch| {
                format!(
                    "ch{ch} pk {} rms {}",
                    fmt_db(m.input_peak[ch]),
                    fmt_db(m.input_rms[ch])
                )
            })
            .collect();
        println!(
            "in: {} | out pk {} | lim -{:4.1} dB | pt {} | ring {:>4}..{:<4} | xrun u{} o{} t{}",
            ins.join(" | "),
            fmt_db(m.output_peak),
            m.limiter_reduction_db,
            if m.passthrough_enabled { "on " } else { "OFF" },
            fill.min.min(fill.max),
            fill.max,
            c.underrun_events,
            c.overrun_events,
            c.trim_events
        );
        if !m.passthrough_enabled {
            if m.feedback_trips > 0 {
                println!(
                    "!! FEEDBACK GUARD TRIPPED: the limiter was driven hard for {} ms (howl, or \
                     output on a speaker). Passthrough is off; stopping. Lower --gain-db or move \
                     the earpiece away from the mic.",
                    g.hold_ms
                );
            } else {
                println!("!! passthrough was switched off by the engine; stopping.");
            }
            break;
        }
        let timed_out = opts
            .seconds
            .is_some_and(|t| t0.elapsed().as_secs_f64() >= t);
        if timed_out || stop.load(Ordering::Relaxed) {
            break;
        }
    }
    s.control.set_passthrough_enabled(false);
    std::thread::sleep(Duration::from_millis(30)); // let the fade-out play
    println!();
    println!("since warm-up: {}", s.stats.counters().since(&base));
    let (bi, bo) = s.stats.block_sizes();
    let (li, lo) = s.stats.os_latency_ms();
    println!(
        "device blocks seen: input up to {bi} frames, output up to {bo} frames; \
         OS-reported input {li:.2} ms, output {lo:.2} ms"
    );
    println!("{}", s.ring_note(&last_fill));
    if !ever_nonzero {
        println!("{}", SILENT_INPUT_NOTE);
    }
    Ok(())
}

const SILENT_INPUT_NOTE: &str = "\
NOTE: the input delivered only digital silence (exact zeros). On macOS this usually means \
the microphone permission was denied or never granted to the app running this command \
(System Settings > Privacy & Security > Microphone: enable your terminal app), or the \
input device is muted.";

/// Flag set when a line is read from stdin. EOF (no terminal) is ignored.
fn stdin_stop_signal() -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let f = Arc::clone(&flag);
    std::thread::spawn(move || {
        let mut line = String::new();
        if let Ok(n) = std::io::stdin().read_line(&mut line) {
            if n > 0 {
                f.store(true, Ordering::Relaxed);
            }
        }
    });
    flag
}

// ---------------------------------------------------------------------------
// latency
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LatencyOptions {
    pub live: LiveOptions,
    pub channel: usize,
    pub max_delay_ms: f32,
    pub level_db: f32,
    pub repeat: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct LatencyRun {
    pub result: hearing_core::LatencyResult,
    pub fill: Fill,
    pub glitches: Counters,
}

/// The `latency` subcommand. Returns the individual runs.
pub fn run_latency(opts: &LatencyOptions) -> Result<Vec<LatencyRun>, String> {
    let out_dev = resolve_output(&opts.live)?;
    if looks_like_speaker(&out_dev) {
        println!(
            "Output \"{}\" is a speaker: fine for a speaker-to-mic test (passthrough stays \
             off), but the chirp is audible. Test level {} dBFS.",
            device_name(&out_dev),
            opts.level_db
        );
    }
    let s = LiveSession::start(&opts.live)?;
    s.describe();
    if opts.channel >= s.eng_in {
        return Err(format!(
            "--channel {} is out of range: the engine has {} input channel(s)",
            opts.channel, s.eng_in
        ));
    }
    s.warm_up(Duration::from_millis(500))?;
    let sr = s.rate();
    // The test itself (fade-out + chirp + window + margin), plus slack for the
    // audio thread picking it up and our polling.
    let timeout = s
        .control
        .latency_test_duration(opts.max_delay_ms)
        .unwrap_or(Duration::from_secs(2))
        + Duration::from_secs(2);
    let mut runs = Vec::new();
    let mut any_nonzero = false;
    println!();
    for i in 1..=opts.repeat {
        let before = s.stats.counters();
        let _ = s.stats.take_fill();
        let _ = s.stats.take_input_nonzero();
        if !s
            .control
            .latency_start(opts.channel, opts.max_delay_ms, opts.level_db)
        {
            return Err("engine refused to start the latency test (argument out of range?)".into());
        }
        let t0 = Instant::now();
        let result = loop {
            std::thread::sleep(Duration::from_millis(20));
            let r = s.control.latency_poll();
            if r.status != LatencyStatus::Running {
                break r;
            }
            if t0.elapsed() > timeout {
                s.control.latency_cancel();
                return Err(format!(
                    "latency test #{i} did not finish within {:.1} s: is the output stream running?",
                    timeout.as_secs_f64()
                ));
            }
        };
        let fill = s.stats.take_fill();
        let glitches = s.stats.counters().since(&before);
        any_nonzero |= s.stats.take_input_nonzero();
        let run = LatencyRun {
            result,
            fill,
            glitches,
        };
        print_run(i, &run, sr);
        runs.push(run);
        // Let room echoes die down before the next chirp.
        std::thread::sleep(Duration::from_millis(300));
    }

    let good: Vec<&LatencyRun> = runs
        .iter()
        .filter(|r| r.result.status == LatencyStatus::Done && !r.glitches.any())
        .collect();
    println!();
    let ms: Vec<f64> = good.iter().map(|r| r.result.delay_ms).collect();
    match crate::stats::summarize(&ms) {
        Some(sum) => {
            let fr = |ms: f64| ms * sr / 1000.0;
            println!(
                "median {:.2} ms ({:.0} frames), min {:.2}, max {:.2}, spread {:.2} ms \
                 ({:.0} frames) over {} clean run(s) of {}",
                sum.median,
                fr(sum.median),
                sum.min,
                sum.max,
                sum.spread,
                fr(sum.spread),
                sum.n,
                runs.len()
            );
        }
        None => println!("no clean measurement (see the per-run notes above)"),
    }
    let mean_fill = {
        let v: Vec<f64> = runs
            .iter()
            .filter(|r| r.fill.samples > 0)
            .map(|r| r.fill.mean)
            .collect();
        if v.is_empty() {
            None
        } else {
            Some(v.iter().sum::<f64>() / v.len() as f64)
        }
    };
    let (li, lo) = s.stats.os_latency_ms();
    let (bi, bo) = s.stats.block_sizes();
    println!(
        "The measured delay is everything between the engine writing a sample and reading it \
         back: output buffering + DAC + air path (~2.9 ms per metre) + ADC + input buffering \
         + this bench's ring buffer."
    );
    if let Some(mf) = mean_fill {
        println!(
            "{}",
            s.ring_note(&Fill {
                min: runs.iter().map(|r| r.fill.min).min().unwrap_or(0),
                max: runs.iter().map(|r| r.fill.max).max().unwrap_or(0),
                mean: mf,
                samples: 1,
            })
        );
    }
    println!(
        "Device blocks seen: input up to {bi}, output up to {bo} frames. OS-reported \
         (cpal timestamps): input {li:.2} ms, output {lo:.2} ms."
    );
    if !any_nonzero {
        println!("{SILENT_INPUT_NOTE}");
    }
    Ok(runs)
}

fn print_run(i: usize, r: &LatencyRun, sr: f64) {
    let res = &r.result;
    let peak = fmt_db(res.recorded_peak);
    let glitch = if r.glitches.any() {
        format!("  ** glitch during test, excluded: {} **", r.glitches)
    } else {
        String::new()
    };
    let fill = if r.fill.samples > 0 {
        format!(
            "ring mean {:.0} fr ({:.2} ms)",
            r.fill.mean,
            r.fill.mean * 1000.0 / sr
        )
    } else {
        "ring n/a".into()
    };
    match res.status {
        LatencyStatus::Done => println!(
            "#{i}: {:8.3} ms ({:7.1} frames)  confidence {:7.1}{}  rec peak {peak} dBFS  {fill}{glitch}",
            res.delay_ms,
            res.delay_frames,
            res.confidence,
            if res.confidence < 8.0 { " (LOW)" } else { "" }
        ),
        LatencyStatus::NoSignal => println!(
            "#{i}: NO SIGNAL  confidence {:.1}  rec peak {peak} dBFS{}  {fill}{glitch}",
            res.confidence,
            match res.rejection {
                _ if res.recorded_peak == 0.0 => {
                    "  (input was digital silence: mic permission?)"
                }
                Some(hearing_core::Rejection::BeyondWindow) => {
                    "  (arrival beyond the search window: raise --max-delay-ms)"
                }
                Some(hearing_core::Rejection::Inconsistent) => {
                    "  (a click/tap/noise burst, not the chirp: keep still and quiet, retry)"
                }
                Some(hearing_core::Rejection::Disturbed) => {
                    "  (audio was disturbed during the test: retry)"
                }
                _ => "  (chirp not found: raise --level-db or the speaker volume, or move closer)",
            }
        ),
        other => println!("#{i}: unexpected status {other:?}"),
    }
}
