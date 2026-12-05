//! Level meters: per-input-channel peak and RMS, output peak, limiter gain
//! reduction and a running frame count.
//!
//! # Lock-free hand-off
//!
//! The audio thread accumulates into plain local variables ([`MeterAccumulator`])
//! and, at the end of every block, *publishes* the running "since last reset"
//! totals by storing them into atomics ([`MeterShared`]). The control thread
//! reads those atomics and then bumps `reset_epoch`. At the start of the next
//! block the audio thread notices the new epoch and zeroes its local totals.
//!
//! Every publication is tagged with the epoch it was accumulated in
//! (`published_epoch`). The reader only reports the "since previous call"
//! values when that tag equals the current epoch, i.e. when they were
//! accumulated after its previous reset; otherwise (no audio ran since the
//! previous read, or the only audio straddled the reset) it reports zeros. So
//! old values are never reported twice (QA L1).
//!
//! Both sides are wait-free (plain loads/stores). The read is "slightly racy"
//! by design:
//! - a snapshot can mix two consecutive blocks of the same epoch across
//!   fields, and
//! - a block that straddles the reader's reset is not reported (at most one
//!   block of meter data is lost per read).
//!
//! Neither is a soundness issue: every shared value is an atomic, so there is
//! no undefined behaviour, only (harmless) meter imprecision.

use crate::limiter::gain_to_reduction_db;
use crate::MAX_CHANNELS;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[inline]
fn f32_load(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}
#[inline]
fn f32_store(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed)
}

/// Meter snapshot returned to the control thread.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Meters {
    /// Linear peak per input channel since the previous read (pre-gain, pre-mute,
    /// after replacing NaN/inf with 0). Channels beyond the engine's input
    /// count read 0.
    pub input_peak: [f32; MAX_CHANNELS],
    /// Linear RMS per input channel since the previous read.
    pub input_rms: [f32; MAX_CHANNELS],
    /// Linear peak of the mono output after the limiter since the previous read.
    pub output_peak: f32,
    /// Largest limiter gain reduction since the previous read, dB (>= 0).
    pub limiter_reduction_db: f32,
    /// Total frames passed to `process` since the engine was created
    /// (including blocks that were answered with silence).
    pub frames_processed: u64,
    /// Whether passthrough is currently enabled. The engine turns it off by
    /// itself (latency test, feedback guard, oversize block), so a UI must
    /// read this back rather than assume its own last request is in force.
    pub passthrough_enabled: bool,
    /// Feedback-guard trips since the engine was created.
    pub feedback_trips: u32,
}

/// Atomics shared between the audio thread (writer) and control thread (reader).
#[derive(Debug)]
pub struct MeterShared {
    reset_epoch: AtomicU32,
    /// Epoch in which the currently published values were accumulated.
    published_epoch: AtomicU32,
    input_peak: [AtomicU32; MAX_CHANNELS],
    /// f64 bit patterns.
    input_sumsq: [AtomicU64; MAX_CHANNELS],
    /// Frames accumulated into `input_sumsq` since the last reset.
    input_count: AtomicU64,
    output_peak: AtomicU32,
    limiter_min_gain: AtomicU32,
    frames_total: AtomicU64,
}

impl Default for MeterShared {
    fn default() -> Self {
        Self {
            reset_epoch: AtomicU32::new(0),
            // Matches no epoch until the first block is published.
            published_epoch: AtomicU32::new(u32::MAX),
            input_peak: std::array::from_fn(|_| AtomicU32::new(0)),
            input_sumsq: std::array::from_fn(|_| AtomicU64::new(0)),
            input_count: AtomicU64::new(0),
            output_peak: AtomicU32::new(0),
            limiter_min_gain: AtomicU32::new(1.0f32.to_bits()),
            frames_total: AtomicU64::new(0),
        }
    }
}

impl MeterShared {
    /// Read the "since previous call" values and reset them. Control thread
    /// only; intended for a single reader (two readers would each see only part
    /// of the data, but nothing worse).
    pub fn read_and_reset(&self) -> Meters {
        // Only the reader writes `reset_epoch`.
        let epoch = self.reset_epoch.load(Ordering::Relaxed);
        let frames_processed = self.frames_total.load(Ordering::Acquire);
        // Acquire pairs with the Release store of `published_epoch` at the end
        // of each block, so the values loaded below are at least that block's.
        // They cannot be from a later epoch: the audio thread only moves to a
        // new epoch after the store below.
        let fresh = self.published_epoch.load(Ordering::Acquire) == epoch;
        let mut m = Meters {
            frames_processed,
            ..Meters::default()
        };
        if fresh {
            let count = self.input_count.load(Ordering::Relaxed);
            m.output_peak = f32_load(&self.output_peak);
            m.limiter_reduction_db = gain_to_reduction_db(f32_load(&self.limiter_min_gain));
            for c in 0..MAX_CHANNELS {
                m.input_peak[c] = f32_load(&self.input_peak[c]);
                let sumsq = f64::from_bits(self.input_sumsq[c].load(Ordering::Relaxed));
                m.input_rms[c] = if count > 0 {
                    (sumsq / count as f64).sqrt() as f32
                } else {
                    0.0
                };
            }
        }
        self.reset_epoch
            .store(epoch.wrapping_add(1), Ordering::Release);
        m
    }
}

/// Audio-thread-local accumulators.
#[derive(Debug, Clone)]
pub struct MeterAccumulator {
    epoch_seen: u32,
    pub(crate) input_peak: [f32; MAX_CHANNELS],
    pub(crate) input_sumsq: [f64; MAX_CHANNELS],
    pub(crate) input_count: u64,
    pub(crate) output_peak: f32,
    pub(crate) limiter_min_gain: f32,
    frames_total: u64,
}

impl Default for MeterAccumulator {
    fn default() -> Self {
        Self {
            epoch_seen: 0,
            input_peak: [0.0; MAX_CHANNELS],
            input_sumsq: [0.0; MAX_CHANNELS],
            input_count: 0,
            output_peak: 0.0,
            limiter_min_gain: 1.0,
            frames_total: 0,
        }
    }
}

impl MeterAccumulator {
    /// Call at the start of each block: applies a pending reset requested by the
    /// reader.
    #[inline]
    pub fn begin_block(&mut self, shared: &MeterShared) {
        let epoch = shared.reset_epoch.load(Ordering::Acquire);
        if epoch != self.epoch_seen {
            self.epoch_seen = epoch;
            self.input_peak = [0.0; MAX_CHANNELS];
            self.input_sumsq = [0.0; MAX_CHANNELS];
            self.input_count = 0;
            self.output_peak = 0.0;
            self.limiter_min_gain = 1.0;
        }
    }

    /// Call at the end of each block: publishes the running totals.
    #[inline]
    pub fn end_block(&mut self, shared: &MeterShared, frames: u64) {
        self.frames_total = self.frames_total.wrapping_add(frames);
        for c in 0..MAX_CHANNELS {
            f32_store(&shared.input_peak[c], self.input_peak[c]);
            shared.input_sumsq[c].store(self.input_sumsq[c].to_bits(), Ordering::Relaxed);
        }
        shared
            .input_count
            .store(self.input_count, Ordering::Relaxed);
        f32_store(&shared.output_peak, self.output_peak);
        f32_store(&shared.limiter_min_gain, self.limiter_min_gain);
        shared
            .published_epoch
            .store(self.epoch_seen, Ordering::Release);
        shared
            .frames_total
            .store(self.frames_total, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_read_reset() {
        let shared = MeterShared::default();
        let mut acc = MeterAccumulator::default();
        acc.begin_block(&shared);
        acc.input_peak[0] = 0.5;
        acc.input_sumsq[0] = 0.25 * 100.0;
        acc.input_count = 100;
        acc.output_peak = 0.3;
        acc.limiter_min_gain = 0.1;
        acc.end_block(&shared, 100);

        let m = shared.read_and_reset();
        assert_eq!(m.input_peak[0], 0.5);
        assert!((m.input_rms[0] - 0.5).abs() < 1e-6);
        assert_eq!(m.output_peak, 0.3);
        assert!((m.limiter_reduction_db - 20.0).abs() < 1e-3);
        assert_eq!(m.frames_processed, 100);

        // Next block sees the reset.
        acc.begin_block(&shared);
        acc.end_block(&shared, 50);
        let m = shared.read_and_reset();
        assert_eq!(m.input_peak[0], 0.0);
        assert_eq!(m.input_rms[0], 0.0);
        assert_eq!(m.limiter_reduction_db, 0.0);
        assert_eq!(m.frames_processed, 150);
    }

    #[test]
    fn nothing_processed_reads_zero() {
        let shared = MeterShared::default();
        // Before any audio.
        let m = shared.read_and_reset();
        assert_eq!(m, Meters::default());
        let mut acc = MeterAccumulator::default();
        acc.begin_block(&shared);
        acc.input_peak[1] = 0.7;
        acc.output_peak = 0.4;
        acc.limiter_min_gain = 0.5;
        acc.end_block(&shared, 64);
        let m = shared.read_and_reset();
        assert_eq!(m.input_peak[1], 0.7);
        assert_eq!(m.output_peak, 0.4);
        // A second read with no block in between: zeros, not the old values.
        for _ in 0..3 {
            let m = shared.read_and_reset();
            assert_eq!(m.input_peak[1], 0.0);
            assert_eq!(m.output_peak, 0.0);
            assert_eq!(m.limiter_reduction_db, 0.0);
            assert_eq!(m.frames_processed, 64);
        }
        // A block that began before the reset and published after it is not
        // reported (it would repeat data already read).
        acc.begin_block(&shared);
        acc.output_peak = 0.9;
        let _ = shared.read_and_reset(); // reset while the block is "running"
        acc.end_block(&shared, 64);
        assert_eq!(shared.read_and_reset().output_peak, 0.0);
        // The next block is fresh again.
        acc.begin_block(&shared);
        acc.output_peak = 0.2;
        acc.end_block(&shared, 64);
        assert_eq!(shared.read_and_reset().output_peak, 0.2);
    }
}
