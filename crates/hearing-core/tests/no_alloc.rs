//! Proves `Engine::process` performs no heap allocation or deallocation in
//! steady state, including across a whole latency test (play, record, hand-off).
//!
//! A counting global allocator counts calls made *on the current thread while
//! tracking is enabled*, so allocations by the test harness on other threads
//! do not interfere.

use hearing_core::{Engine, EngineConfig, LatencyStatus};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    // const-initialised: accessing it never allocates (no lazy init).
    static TRACKING: Cell<bool> = const { Cell::new(false) };
}

fn tracking() -> bool {
    TRACKING.try_with(|t| t.get()).unwrap_or(false)
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if tracking() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if tracking() {
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if tracking() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if tracking() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            FREES.fetch_add(1, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Run `f` with allocation tracking on this thread; return (allocs, frees).
fn count<R>(f: impl FnOnce() -> R) -> (usize, usize, R) {
    let (a0, f0) = (ALLOCS.load(Ordering::SeqCst), FREES.load(Ordering::SeqCst));
    TRACKING.with(|t| t.set(true));
    let r = f();
    TRACKING.with(|t| t.set(false));
    (
        ALLOCS.load(Ordering::SeqCst) - a0,
        FREES.load(Ordering::SeqCst) - f0,
        r,
    )
}

#[test]
fn counting_allocator_works() {
    let (a, f, _) = count(|| drop(vec![1u8; 100]));
    assert_eq!((a, f), (1, 1));
}

#[test]
fn process_never_allocates() {
    const MAX: usize = 512;
    const IN: usize = 2;
    const OUT: usize = 2;
    let (mut engine, control) = Engine::new(EngineConfig {
        sample_rate: 48_000.0,
        in_channels: IN,
        out_channels: OUT,
        max_frames: MAX,
    })
    .unwrap();
    // Everything the test loop needs is allocated up front.
    let mut fifo = vec![0.0f32; MAX]; // next-call loopback of output ch0
    let mut input = vec![0.0f32; MAX * IN];
    let mut output = vec![0.0f32; MAX * OUT];
    let bad_input = vec![f32::NAN; MAX * IN];
    let sizes = [512usize, 1, 64, 300, 128, 7];

    control.set_passthrough_enabled(true);
    assert!(control.latency_start(1, 100.0, -6.0));

    let mut blocks_in_test = 0;
    let mut status = LatencyStatus::Running;
    for round in 0..400 {
        let n = sizes[round % sizes.len()];
        for f in 0..n {
            input[f * IN] = 0.01;
            input[f * IN + 1] = fifo[f];
        }
        let (a, fr, _) = count(|| {
            engine.process(Some(&input[..n * IN]), &mut output[..n * OUT], n);
            // Edge cases on the same path must not allocate either.
            if round % 50 == 0 {
                engine.process(None, &mut output[..n * OUT], n);
                engine.process(Some(&bad_input[..n * IN]), &mut output[..n * OUT], n);
            }
        });
        assert_eq!(
            (a, fr),
            (0, 0),
            "process allocated in round {round} (block {n})"
        );
        for f in 0..n {
            fifo[f] = output[f * OUT];
        }
        // Setters are wait-free atomics; poll may allocate (it is not RT).
        control.set_master_gain_db(-20.0 + (round % 10) as f32);
        if status == LatencyStatus::Running {
            blocks_in_test += 1;
            status = control.latency_poll().status;
        }
    }
    assert!(blocks_in_test > 10, "test should span many blocks");
    // The fifo is not a FIFO of >= max block here, so only check it finished.
    assert_ne!(status, LatencyStatus::Running);

    // Oversized blocks (silence path) too.
    let mut big = vec![0.0f32; (MAX + 1) * OUT];
    let (a, f, _) = count(|| engine.process(None, &mut big, MAX + 1));
    assert_eq!((a, f), (0, 0));
}
