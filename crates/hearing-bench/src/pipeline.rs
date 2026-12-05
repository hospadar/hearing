//! Offline block-processing chain.
//!
//! A [`Pipeline`] runs interleaved `f32` audio through a list of [`Stage`]s in
//! fixed-size blocks, exactly as the real-time path would (same block sizes,
//! same `Engine::process` calls). It is the harness later milestones use for
//! noise-suppression experiments: write a type implementing [`Stage`] and
//! [`Pipeline::push`] it after (or before) the [`EngineStage`].
//!
//! Stages may change the channel count and may declare an algorithmic delay
//! ([`Stage::latency_frames`]); [`crate::process`] compensates for the total so
//! the output file stays sample-aligned with the input.

use hearing_core::{Control, Engine, EngineConfig, Meters};

/// One block-processing step.
pub trait Stage {
    /// Short name for reports.
    fn name(&self) -> &str;
    /// Interleaved channels this stage expects.
    fn in_channels(&self) -> usize;
    /// Interleaved channels this stage produces.
    fn out_channels(&self) -> usize;
    /// Algorithmic delay in frames (lookahead, STFT hop, ...). 0 by default.
    fn latency_frames(&self) -> usize {
        0
    }
    /// Process `frames` frames: `input` holds `frames * in_channels()` samples,
    /// `output` receives `frames * out_channels()`. `frames` never exceeds the
    /// pipeline's block size.
    fn process(&mut self, input: &[f32], output: &mut [f32], frames: usize);
    /// Optional one-line summary printed after a run.
    fn summary(&mut self) -> Option<String> {
        None
    }
}

/// A chain of stages with preallocated intermediate buffers.
pub struct Pipeline {
    in_channels: usize,
    block: usize,
    stages: Vec<Box<dyn Stage>>,
    /// Output buffer of each stage.
    bufs: Vec<Vec<f32>>,
}

impl Pipeline {
    /// Empty pipeline (acts as identity) for `in_channels` input channels and
    /// blocks of at most `block` frames.
    pub fn new(in_channels: usize, block: usize) -> Self {
        Self {
            in_channels,
            block,
            stages: Vec::new(),
            bufs: Vec::new(),
        }
    }

    /// Append a stage. Its input channel count must match the current output.
    pub fn push(&mut self, stage: Box<dyn Stage>) -> Result<(), String> {
        if stage.in_channels() != self.out_channels() {
            return Err(format!(
                "stage '{}' expects {} input channels but the pipeline produces {}",
                stage.name(),
                stage.in_channels(),
                self.out_channels()
            ));
        }
        self.bufs.push(vec![0.0; self.block * stage.out_channels()]);
        self.stages.push(stage);
        Ok(())
    }

    pub fn in_channels(&self) -> usize {
        self.in_channels
    }

    /// Channels produced by the last stage (input channels if empty).
    pub fn out_channels(&self) -> usize {
        self.stages
            .last()
            .map_or(self.in_channels, |s| s.out_channels())
    }

    pub fn block(&self) -> usize {
        self.block
    }

    /// Sum of the stages' algorithmic delays.
    pub fn latency_frames(&self) -> usize {
        self.stages.iter().map(|s| s.latency_frames()).sum()
    }

    /// Run one block of `frames <= block()` frames and return the output
    /// (`frames * out_channels()` samples).
    pub fn process_block<'a>(&'a mut self, input: &'a [f32], frames: usize) -> &'a [f32] {
        assert!(frames <= self.block, "block larger than the pipeline block");
        assert!(input.len() >= frames * self.in_channels);
        let mut cur_ch = self.in_channels;
        for i in 0..self.stages.len() {
            let (done, rest) = self.bufs.split_at_mut(i);
            let src: &[f32] = if i == 0 {
                &input[..frames * cur_ch]
            } else {
                &done[i - 1][..frames * cur_ch]
            };
            let stage = &mut self.stages[i];
            let out_ch = stage.out_channels();
            stage.process(src, &mut rest[0][..frames * out_ch], frames);
            cur_ch = out_ch;
        }
        match self.bufs.last() {
            Some(b) => &b[..frames * cur_ch],
            None => &input[..frames * cur_ch],
        }
    }

    /// Summaries of all stages that have one.
    pub fn summaries(&mut self) -> Vec<String> {
        self.stages
            .iter_mut()
            .filter_map(|s| s.summary().map(|m| format!("{}: {m}", s.name())))
            .collect()
    }
}

/// The hearing-core engine as a pipeline stage (passthrough enabled).
pub struct EngineStage {
    engine: Engine,
    control: Control,
    in_channels: usize,
    out_channels: usize,
    /// Accumulated meters over the whole run.
    input_peak: [f32; hearing_core::MAX_CHANNELS],
    output_peak: f32,
    max_reduction_db: f32,
    /// Frames processed so far, and where the feedback guard first tripped.
    frames: u64,
    feedback_trips: u32,
    first_trip_frame: Option<u64>,
    sample_rate: f64,
}

impl EngineStage {
    /// Engine with passthrough on, master gain `gain_db`, the default limiter
    /// ceiling and the feedback guard at its defaults. `out_channels` copies
    /// of the mono engine output.
    ///
    /// The engine ramps every gain change (a turn-on rises over 150-200 ms).
    /// So that offline output is not faded in at the start of the file, the
    /// smoothed parameters are snapped to their targets here
    /// ([`Engine::snap_to_targets`], a Rust-only offline call).
    pub fn new(
        sample_rate: f64,
        in_channels: usize,
        out_channels: usize,
        max_frames: usize,
        gain_db: f32,
    ) -> Result<Self, String> {
        let (mut engine, control) = Engine::new(EngineConfig {
            sample_rate,
            in_channels,
            out_channels,
            max_frames,
        })
        .map_err(|e| format!("engine config rejected: {e}"))?;
        control.set_passthrough_enabled(true);
        control.set_master_gain_db(gain_db);
        engine.snap_to_targets();
        Ok(Self {
            engine,
            control,
            in_channels,
            out_channels,
            input_peak: [0.0; hearing_core::MAX_CHANNELS],
            output_peak: 0.0,
            max_reduction_db: 0.0,
            frames: 0,
            feedback_trips: 0,
            first_trip_frame: None,
            sample_rate,
        })
    }

    /// Configure the engine's feedback guard (see
    /// [`Control::set_feedback_guard`]). When it trips, passthrough goes off
    /// and the rest of the file is silent, exactly as on a device.
    pub fn set_feedback_guard(&self, enabled: bool, threshold_db: f32, hold_ms: f32) {
        self.control
            .set_feedback_guard(enabled, threshold_db, hold_ms);
    }

    /// Control half, e.g. to change gains between blocks.
    pub fn control(&self) -> &Control {
        &self.control
    }

    fn accumulate(&mut self, m: Meters) {
        for (acc, p) in self.input_peak.iter_mut().zip(m.input_peak) {
            *acc = acc.max(p);
        }
        self.output_peak = self.output_peak.max(m.output_peak);
        self.max_reduction_db = self.max_reduction_db.max(m.limiter_reduction_db);
        if m.feedback_trips > self.feedback_trips && self.first_trip_frame.is_none() {
            self.first_trip_frame = Some(self.frames);
        }
        self.feedback_trips = m.feedback_trips;
    }

    /// Feedback-guard trips so far.
    pub fn feedback_trips(&mut self) -> u32 {
        let m = self.control.meters();
        self.accumulate(m);
        self.feedback_trips
    }

    /// Largest limiter gain reduction seen so far, dB.
    pub fn max_reduction_db(&mut self) -> f32 {
        let m = self.control.meters();
        self.accumulate(m);
        self.max_reduction_db
    }
}

impl Stage for EngineStage {
    fn name(&self) -> &str {
        "engine"
    }
    fn in_channels(&self) -> usize {
        self.in_channels
    }
    fn out_channels(&self) -> usize {
        self.out_channels
    }
    fn process(&mut self, input: &[f32], output: &mut [f32], frames: usize) {
        self.engine.process(Some(input), output, frames);
        self.frames += frames as u64;
        // Fold meters in periodically so nothing is lost (reads are cheap).
        let m = self.control.meters();
        self.accumulate(m);
    }
    fn summary(&mut self) -> Option<String> {
        let m = self.control.meters();
        self.accumulate(m);
        let ins: Vec<String> = self.input_peak[..self.in_channels]
            .iter()
            .map(|&p| crate::fmt_db(p).trim().to_string())
            .collect();
        let guard = match self.first_trip_frame {
            None => "feedback guard: no trip".to_string(),
            Some(f) => format!(
                "FEEDBACK GUARD TRIPPED at {:.3} s ({} trip(s)): passthrough switched off, \
                 the rest of the output is silent",
                f as f64 / self.sample_rate,
                self.feedback_trips
            ),
        };
        Some(format!(
            "input peak [{}] dBFS, output peak {} dBFS, max limiter reduction {:.2} dB; {guard}",
            ins.join(", "),
            crate::fmt_db(self.output_peak).trim(),
            self.max_reduction_db
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test stage: delays by `d` frames (mono).
    struct Delay {
        line: std::collections::VecDeque<f32>,
        d: usize,
    }
    impl Stage for Delay {
        fn name(&self) -> &str {
            "delay"
        }
        fn in_channels(&self) -> usize {
            1
        }
        fn out_channels(&self) -> usize {
            1
        }
        fn latency_frames(&self) -> usize {
            self.d
        }
        fn process(&mut self, input: &[f32], output: &mut [f32], frames: usize) {
            for f in 0..frames {
                self.line.push_back(input[f]);
                output[f] = self.line.pop_front().unwrap();
            }
        }
    }

    #[test]
    fn channel_mismatch_rejected_and_latency_summed() {
        let mut p = Pipeline::new(1, 64);
        let d = |d| {
            Box::new(Delay {
                line: std::iter::repeat_n(0.0, d).collect(),
                d,
            })
        };
        p.push(d(3)).unwrap();
        p.push(d(4)).unwrap();
        assert_eq!(p.latency_frames(), 7);
        let e = EngineStage::new(48_000.0, 2, 2, 64, 0.0).unwrap();
        assert!(p.push(Box::new(e)).is_err());
        let x: Vec<f32> = (0..64).map(|i| (i + 1) as f32).collect();
        let y = p.process_block(&x, 64);
        assert_eq!(y[6], 0.0);
        assert_eq!(y[7], 1.0);
    }
}
