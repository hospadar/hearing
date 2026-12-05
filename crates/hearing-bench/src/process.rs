//! `process`: run a WAV file through the pipeline offline.
//!
//! The file is read into memory, converted to interleaved `f32`, processed in
//! blocks of exactly `frames` frames (the last block may be shorter), and
//! written with the same sample rate and sample format as the input (or 32-bit
//! float with `float_output`). The pipeline's algorithmic delay is compensated,
//! so the output has the same length as the input and is sample-aligned.

use crate::pipeline::{EngineStage, Pipeline};
use hearing_core::MAX_CHANNELS;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ProcessOptions {
    pub input: PathBuf,
    pub output: PathBuf,
    /// Block size in frames.
    pub frames: usize,
    /// Engine master gain, dB.
    pub gain_db: f32,
    /// Write 32-bit float regardless of the input format.
    pub float_output: bool,
    /// Keep the engine's feedback guard on (as on a device). With it on, a
    /// file that drives the limiter above 12 dB for 250 ms switches
    /// passthrough off for the rest of the file.
    pub feedback_guard: bool,
}

#[derive(Debug, Clone)]
pub struct ProcessReport {
    pub sample_rate: u32,
    pub channels: usize,
    pub frames: usize,
    pub blocks: usize,
    pub seconds: f64,
    pub elapsed: f64,
    pub stage_summaries: Vec<String>,
}

impl std::fmt::Display for ProcessReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "processed {} frames x {} ch @ {} Hz ({:.2} s) in {} blocks, {:.3} s wall ({:.0}x real time)",
            self.frames,
            self.channels,
            self.sample_rate,
            self.seconds,
            self.blocks,
            self.elapsed,
            if self.elapsed > 0.0 { self.seconds / self.elapsed } else { f64::INFINITY }
        )?;
        for s in &self.stage_summaries {
            writeln!(f, "  {s}")?;
        }
        Ok(())
    }
}

/// Interleaved f32 audio plus the format it came from.
pub struct WavData {
    pub spec: hound::WavSpec,
    pub samples: Vec<f32>,
}

/// Read any PCM/float WAV hound supports into interleaved f32 in [-1, 1).
pub fn read_wav(path: &std::path::Path) -> Result<WavData, String> {
    let mut r =
        hound::WavReader::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let spec = r.spec();
    let samples: Result<Vec<f32>, _> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().collect(),
        hound::SampleFormat::Int => {
            let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
            r.samples::<i32>()
                .map(|s| s.map(|v| v as f32 * scale))
                .collect()
        }
    };
    let samples = samples.map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(WavData { spec, samples })
}

/// Write interleaved f32 as `spec` (integer formats are rounded and clipped).
pub fn write_wav(
    path: &std::path::Path,
    spec: hound::WavSpec,
    samples: &[f32],
) -> Result<(), String> {
    let err = |e: hound::Error| format!("cannot write {}: {e}", path.display());
    let mut w = hound::WavWriter::create(path, spec).map_err(err)?;
    match spec.sample_format {
        hound::SampleFormat::Float => {
            for &s in samples {
                w.write_sample(s).map_err(err)?;
            }
        }
        hound::SampleFormat::Int => {
            let full = (1i64 << (spec.bits_per_sample - 1)) as f32;
            let (lo, hi) = (-full, full - 1.0);
            for &s in samples {
                let v = (s * full).round().clamp(lo, hi) as i32;
                w.write_sample(v).map_err(err)?;
            }
        }
    }
    w.finalize().map_err(err)
}

/// Build the standard offline pipeline. New processing stages go here.
pub fn build_pipeline(
    sample_rate: f64,
    channels: usize,
    frames: usize,
    gain_db: f32,
    feedback_guard: bool,
) -> Result<Pipeline, String> {
    let mut p = Pipeline::new(channels, frames);
    let engine = EngineStage::new(sample_rate, channels, channels, frames, gain_db)?;
    engine.set_feedback_guard(
        feedback_guard,
        hearing_core::DEFAULT_GUARD_THRESHOLD_DB,
        hearing_core::DEFAULT_GUARD_HOLD_MS,
    );
    p.push(Box::new(engine))?;
    // Later milestones: p.push(Box::new(NoiseSuppressor::new(..)))?;
    Ok(p)
}

/// Run `input` (interleaved, `pipeline.in_channels()` channels) through the
/// pipeline in fixed blocks. Returns output of the same length in frames,
/// with the pipeline's algorithmic delay removed.
pub fn run_pipeline(pipeline: &mut Pipeline, input: &[f32]) -> (Vec<f32>, usize) {
    let in_ch = pipeline.in_channels();
    let out_ch = pipeline.out_channels();
    let block = pipeline.block();
    let total = input.len() / in_ch;
    let latency = pipeline.latency_frames();
    let mut out = Vec::with_capacity((total + latency) * out_ch);
    // Feed the input, then `latency` frames of silence to flush the tail.
    let zeros = vec![0.0f32; block * in_ch];
    let mut pos = 0;
    let mut blocks = 0;
    while pos < total + latency {
        let n = block.min(total + latency - pos);
        let chunk: Vec<f32>;
        let src: &[f32] = if pos + n <= total {
            &input[pos * in_ch..(pos + n) * in_ch]
        } else {
            // Mixed or pure tail block.
            let real = total.saturating_sub(pos);
            chunk = input[pos.min(total) * in_ch..(pos + real) * in_ch]
                .iter()
                .copied()
                .chain(zeros[..(n - real) * in_ch].iter().copied())
                .collect();
            &chunk
        };
        out.extend_from_slice(pipeline.process_block(src, n));
        pos += n;
        blocks += 1;
    }
    out.drain(..latency * out_ch);
    out.truncate(total * out_ch);
    (out, blocks)
}

/// The `process` subcommand.
pub fn process_file(opts: &ProcessOptions) -> Result<ProcessReport, String> {
    if opts.frames == 0 {
        return Err("--frames must be at least 1".into());
    }
    let wav = read_wav(&opts.input)?;
    let channels = wav.spec.channels as usize;
    if channels == 0 || channels > MAX_CHANNELS {
        return Err(format!(
            "{} has {channels} channels; the engine supports 1..={MAX_CHANNELS}",
            opts.input.display()
        ));
    }
    let sr = wav.spec.sample_rate as f64;
    let mut pipeline =
        build_pipeline(sr, channels, opts.frames, opts.gain_db, opts.feedback_guard)?;
    let t0 = Instant::now();
    let (out, blocks) = run_pipeline(&mut pipeline, &wav.samples);
    let elapsed = t0.elapsed().as_secs_f64();

    let mut spec = wav.spec;
    spec.channels = pipeline.out_channels() as u16;
    if opts.float_output {
        spec.sample_format = hound::SampleFormat::Float;
        spec.bits_per_sample = 32;
    }
    write_wav(&opts.output, spec, &out)?;
    let frames = wav.samples.len() / channels;
    Ok(ProcessReport {
        sample_rate: wav.spec.sample_rate,
        channels,
        frames,
        blocks,
        seconds: frames as f64 / sr,
        elapsed,
        stage_summaries: pipeline.summaries(),
    })
}
