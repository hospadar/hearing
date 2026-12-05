//! C ABI over hearing-core. The contract is `include/hearing.h` (hand-written,
//! source of truth); this file implements it exactly.
//!
//! * Every pointer argument is NULL-tolerant: a NULL engine or out pointer
//!   makes the call a no-op (or returns NULL/false).
//! * No unwinding crosses the boundary: the release profile uses
//!   `panic = "abort"`, and since Rust 1.81 a panic escaping an `extern "C"`
//!   function aborts in every profile. The code paths are also written not to
//!   panic.
//! * Threading follows hearing.h: `hc_engine_process` only on the audio thread
//!   (never concurrently with itself), everything else on control threads,
//!   and `hc_engine_new`/`hc_engine_free` not racing with anything.

#![deny(unsafe_op_in_unsafe_fn)]

use hearing_core::{Control, Engine, EngineConfig, LatencyStatus, Meters, MAX_CHANNELS};
use std::cell::UnsafeCell;
use std::ffi::c_char;

/// `HC_MAX_CHANNELS`.
pub const HC_MAX_CHANNELS: usize = 8;
const _: () = assert!(HC_MAX_CHANNELS == MAX_CHANNELS);

/// Opaque engine handle (`HcEngine`).
pub struct HcEngine {
    /// Audio-thread half. Accessed only from `hc_engine_process`, which the
    /// header restricts to the single audio thread, so the `&mut` formed there
    /// is unique.
    engine: UnsafeCell<Engine>,
    /// Control half: `Sync`, shared freely by the control-thread functions.
    control: Control,
    /// Copy of the input used when the caller passes overlapping input and
    /// output buffers (in-place processing). Audio thread only, like `engine`.
    scratch: UnsafeCell<Box<[f32]>>,
    in_channels: usize,
    out_channels: usize,
    max_frames: usize,
}

/// `HcMeters`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HcMeters {
    pub input_peak: [f32; HC_MAX_CHANNELS],
    pub input_rms: [f32; HC_MAX_CHANNELS],
    pub output_peak: f32,
    pub limiter_reduction_db: f32,
    pub frames_processed: u64,
    pub passthrough_enabled: u32,
    pub feedback_trips: u32,
}

/// `HcLatencyStatus`. A C enum is `int`-sized on every target we build for;
/// `repr(C)` gives the same size and alignment.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HcLatencyStatus {
    Idle = 0,
    Running = 1,
    Done = 2,
    NoSignal = 3,
}

/// `HcLatencyResult`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HcLatencyResult {
    pub status: HcLatencyStatus,
    pub delay_frames: f64,
    pub delay_ms: f64,
    pub confidence: f32,
    pub recorded_peak: f32,
}

// Compile-time layout checks against what hearing.h implies (natural C
// alignment: 64-bit integers/doubles 8-aligned, int-sized enum). The test
// `tests/c_abi.rs` additionally compares against the real C compiler.
mod layout {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};
    const _: () = assert!(size_of::<HcLatencyStatus>() == 4);
    const _: () = assert!(offset_of!(HcMeters, input_peak) == 0);
    const _: () = assert!(offset_of!(HcMeters, input_rms) == 32);
    const _: () = assert!(offset_of!(HcMeters, output_peak) == 64);
    const _: () = assert!(offset_of!(HcMeters, limiter_reduction_db) == 68);
    const _: () = assert!(offset_of!(HcMeters, frames_processed) == 72);
    const _: () = assert!(offset_of!(HcMeters, passthrough_enabled) == 80);
    const _: () = assert!(offset_of!(HcMeters, feedback_trips) == 84);
    const _: () = assert!(size_of::<HcMeters>() == 88);
    const _: () = assert!(align_of::<HcMeters>() == align_of::<u64>());
    const _: () = assert!(offset_of!(HcLatencyResult, status) == 0);
    const _: () = assert!(offset_of!(HcLatencyResult, delay_frames) == 8);
    const _: () = assert!(offset_of!(HcLatencyResult, delay_ms) == 16);
    const _: () = assert!(offset_of!(HcLatencyResult, confidence) == 24);
    const _: () = assert!(offset_of!(HcLatencyResult, recorded_peak) == 28);
    const _: () = assert!(size_of::<HcLatencyResult>() == 32);
}

impl From<LatencyStatus> for HcLatencyStatus {
    fn from(s: LatencyStatus) -> Self {
        match s {
            LatencyStatus::Idle => Self::Idle,
            LatencyStatus::Running => Self::Running,
            LatencyStatus::Done => Self::Done,
            LatencyStatus::NoSignal => Self::NoSignal,
        }
    }
}

impl From<Meters> for HcMeters {
    fn from(m: Meters) -> Self {
        Self {
            input_peak: m.input_peak,
            input_rms: m.input_rms,
            output_peak: m.output_peak,
            limiter_reduction_db: m.limiter_reduction_db,
            frames_processed: m.frames_processed,
            passthrough_enabled: m.passthrough_enabled as u32,
            feedback_trips: m.feedback_trips,
        }
    }
}

/// Shared reference to the engine, or None for NULL.
///
/// # Safety
/// `engine` must be NULL or a live pointer from `hc_engine_new`.
unsafe fn engine_ref<'a>(engine: *const HcEngine) -> Option<&'a HcEngine> {
    // SAFETY: caller's obligation.
    unsafe { engine.as_ref() }
}

// ---- lifecycle --------------------------------------------------------------

/// Create an engine; NULL on invalid arguments. See hearing.h.
#[no_mangle]
pub extern "C" fn hc_engine_new(
    sample_rate: f64,
    in_channels: u32,
    out_channels: u32,
    max_frames: u32,
) -> *mut HcEngine {
    let cfg = EngineConfig {
        sample_rate,
        in_channels: in_channels as usize,
        out_channels: out_channels as usize,
        max_frames: max_frames as usize,
    };
    let Ok((engine, control)) = Engine::new(cfg) else {
        return std::ptr::null_mut();
    };
    let scratch = vec![0.0f32; cfg.max_frames * cfg.in_channels].into_boxed_slice();
    Box::into_raw(Box::new(HcEngine {
        engine: UnsafeCell::new(engine),
        control,
        scratch: UnsafeCell::new(scratch),
        in_channels: cfg.in_channels,
        out_channels: cfg.out_channels,
        max_frames: cfg.max_frames,
    }))
}

/// Destroy an engine. NULL is a no-op.
///
/// # Safety
/// `engine` must be NULL or a pointer from `hc_engine_new` not yet freed, and
/// no other call on it may be running or follow.
#[no_mangle]
pub unsafe extern "C" fn hc_engine_free(engine: *mut HcEngine) {
    if !engine.is_null() {
        // SAFETY: caller's obligation; pointer came from Box::into_raw.
        drop(unsafe { Box::from_raw(engine) });
    }
}

// ---- real-time --------------------------------------------------------------

/// Process one block. Real-time safe. See hearing.h.
///
/// `input` and `output` may overlap (in-place processing); the input is then
/// copied to a preallocated scratch buffer first.
///
/// # Safety
/// `engine` NULL or live; `input` NULL or valid for `frames * in_channels`
/// reads; `output` NULL or valid for `frames * out_channels` writes. Must only
/// be called from one thread at a time (the audio thread).
#[no_mangle]
pub unsafe extern "C" fn hc_engine_process(
    engine: *mut HcEngine,
    input: *const f32,
    output: *mut f32,
    frames: u32,
) {
    // SAFETY: caller's obligation.
    let Some(h) = (unsafe { engine_ref(engine) }) else {
        return;
    };
    if output.is_null() {
        return;
    }
    let frames = frames as usize;
    let (Some(out_len), Some(in_len)) = (
        frames.checked_mul(h.out_channels),
        frames.checked_mul(h.in_channels),
    ) else {
        return; // cannot even describe the buffers; nothing safe to write
    };
    // SAFETY: header contract: only the audio thread calls this function, so
    // these are the only live references to `engine` and `scratch`.
    let eng = unsafe { &mut *h.engine.get() };
    let scratch = unsafe { &mut *h.scratch.get() };

    if frames > h.max_frames || input.is_null() {
        // Oversized blocks are answered with silence by the core without
        // reading the input, so do not form an input slice at all. A NULL
        // input is silence (and fails a running latency test).
        // SAFETY: caller guarantees `output` is valid for out_len writes.
        let out = unsafe { std::slice::from_raw_parts_mut(output, out_len) };
        eng.process(None, out, frames);
        return;
    }

    let bytes = std::mem::size_of::<f32>();
    let in_start = input as usize;
    let out_start = output as usize;
    let in_end = in_start.saturating_add(in_len.saturating_mul(bytes));
    let out_end = out_start.saturating_add(out_len.saturating_mul(bytes));
    let overlaps = in_start < out_end && out_start < in_end;

    let inp: &[f32] = if overlaps {
        // In-place call (input and output share memory). Holding `&[f32]` and
        // `&mut [f32]` over the same memory would be UB, so copy the input to
        // the preallocated scratch buffer *before* the output slice exists.
        // in_len <= scratch.len() because frames <= max_frames.
        let dst = &mut scratch[..in_len];
        // SAFETY: `input` is valid for in_len reads; `dst` is a separate
        // allocation; no reference to the output memory exists yet.
        unsafe { std::ptr::copy_nonoverlapping(input, dst.as_mut_ptr(), in_len) };
        dst
    } else {
        // SAFETY: caller guarantees `input` valid for in_len reads, and it
        // does not overlap the output.
        unsafe { std::slice::from_raw_parts(input, in_len) }
    };
    // SAFETY: caller guarantees `output` is valid for out_len writes; no other
    // reference to that memory exists (see the overlap handling above).
    let out = unsafe { std::slice::from_raw_parts_mut(output, out_len) };
    eng.process(Some(inp), out, frames);
}

// ---- controls ---------------------------------------------------------------

/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_set_passthrough_enabled(engine: *mut HcEngine, enabled: bool) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.set_passthrough_enabled(enabled);
    }
}

/// Clamped to [-60, +30] dB. Invalid channel or NaN: no-op.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_set_input_gain_db(engine: *mut HcEngine, channel: u32, gain_db: f32) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.set_input_gain_db(channel as usize, gain_db);
    }
}

/// Invalid channel: no-op.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_set_input_muted(engine: *mut HcEngine, channel: u32, muted: bool) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.set_input_muted(channel as usize, muted);
    }
}

/// Clamped to [-60, +30] dB. NaN: no-op.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_set_master_gain_db(engine: *mut HcEngine, gain_db: f32) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.set_master_gain_db(gain_db);
    }
}

/// Clamped to [-40, 0] dBFS. NaN: no-op.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_set_limiter_ceiling_db(engine: *mut HcEngine, ceiling_dbfs: f32) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.set_limiter_ceiling_db(ceiling_dbfs);
    }
}

/// Feedback guard: threshold clamped to [3, 40] dB, hold to [20, 2000] ms.
/// A NaN threshold or hold makes the call a no-op. See hearing.h.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_set_feedback_guard(
    engine: *mut HcEngine,
    enabled: bool,
    threshold_db: f32,
    hold_ms: f32,
) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.set_feedback_guard(enabled, threshold_db, hold_ms);
    }
}

// ---- meters -----------------------------------------------------------------

/// Read and reset the meters. NULL engine or `out`: no-op (nothing is reset).
///
/// # Safety
/// `engine` NULL or live; `out` NULL or valid for writing one `HcMeters`.
#[no_mangle]
pub unsafe extern "C" fn hc_get_meters(engine: *mut HcEngine, out: *mut HcMeters) {
    let Some(h) = (unsafe { engine_ref(engine) }) else {
        return;
    };
    if out.is_null() {
        return;
    }
    let m = HcMeters::from(h.control.meters());
    // SAFETY: `out` valid for writes; `write` does not read the (possibly
    // uninitialised) old value. write_unaligned tolerates a misaligned
    // pointer from careless callers at no cost on our targets.
    unsafe { out.write_unaligned(m) };
}

// ---- latency test -----------------------------------------------------------

/// Start a latency test. See hearing.h.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_latency_start(
    engine: *mut HcEngine,
    input_channel: u32,
    max_delay_ms: f32,
    level_dbfs: f32,
) -> bool {
    match unsafe { engine_ref(engine) } {
        Some(h) => h
            .control
            .latency_start(input_channel as usize, max_delay_ms, level_dbfs),
        None => false,
    }
}

/// Abort a running test.
///
/// # Safety
/// `engine` must be NULL or live.
#[no_mangle]
pub unsafe extern "C" fn hc_latency_cancel(engine: *mut HcEngine) {
    if let Some(h) = unsafe { engine_ref(engine) } {
        h.control.latency_cancel();
    }
}

/// Poll the latency test. NULL engine or `out`: no-op.
///
/// # Safety
/// `engine` NULL or live; `out` NULL or valid for writing one `HcLatencyResult`.
#[no_mangle]
pub unsafe extern "C" fn hc_latency_poll(engine: *mut HcEngine, out: *mut HcLatencyResult) {
    let Some(h) = (unsafe { engine_ref(engine) }) else {
        return;
    };
    if out.is_null() {
        return;
    }
    let r = h.control.latency_poll();
    let r = HcLatencyResult {
        status: r.status.into(),
        delay_frames: r.delay_frames,
        delay_ms: r.delay_ms,
        confidence: r.confidence,
        recorded_peak: r.recorded_peak,
    };
    // SAFETY: `out` valid for writes (see hc_get_meters).
    unsafe { out.write_unaligned(r) };
}

// ---- info -------------------------------------------------------------------

static VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");
const _: () = assert!(
    // hearing-ffi and hearing-core share the workspace version.
    const_str_eq(env!("CARGO_PKG_VERSION"), hearing_core::VERSION)
);

const fn const_str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Static, NUL-terminated version string of the core, e.g. "0.1.0".
#[no_mangle]
pub extern "C" fn hc_version() -> *const c_char {
    VERSION.as_ptr().cast()
}
