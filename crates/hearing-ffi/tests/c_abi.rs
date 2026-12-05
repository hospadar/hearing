//! Checks the real header with the real C compiler: compiles
//! `tests/c/abi_check.c` against `include/hearing.h`, links it with
//! `libhearing_ffi.a`, runs it, and compares the struct layout it prints with
//! Rust's `#[repr(C)]` layout. This is done twice: against the debug library
//! and against the release library (LTO, `panic = "abort"`), which is what
//! the iOS app links.
//!
//! `cargo test` does not emit the staticlib, so this test builds it with a
//! nested `cargo build -p hearing-ffi [--release]` into a private target
//! directory (a separate directory avoids contending for the outer build's
//! lock).
//!
//! Requires a C compiler (`$CC` or `cc`). If none is found the test fails
//! rather than silently passing, unless HEARING_SKIP_C_TESTS=1 is set.

use hearing_ffi::{HcLatencyResult, HcLatencyStatus, HcMeters, HC_MAX_CHANNELS};
use std::collections::HashMap;
use std::mem::{align_of, offset_of, size_of};
use std::path::PathBuf;
use std::process::Command;

fn build_staticlib(release: bool) -> PathBuf {
    let target_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("c_abi_target");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.args(["build", "--quiet", "-p", "hearing-ffi", "--target-dir"])
        .arg(&target_dir)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    if release {
        cmd.arg("--release");
    }
    let status = cmd.status().expect("could not run cargo");
    assert!(status.success(), "nested cargo build of hearing-ffi failed");
    let profile = if release { "release" } else { "debug" };
    let lib = target_dir.join(profile).join("libhearing_ffi.a");
    assert!(lib.exists(), "{} not found", lib.display());
    lib
}

#[test]
fn header_matches_rust_and_links_debug() {
    check_against(false);
}

#[test]
fn header_matches_rust_and_links_release() {
    check_against(true);
}

fn check_against(release: bool) {
    if std::env::var("HEARING_SKIP_C_TESTS").as_deref() == Ok("1") {
        eprintln!("skipped: HEARING_SKIP_C_TESTS=1");
        return;
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let lib = build_staticlib(release);
    let out_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let exe = out_dir.join(if release {
        "abi_check_release"
    } else {
        "abi_check_debug"
    });
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".into());

    let status = Command::new(&cc)
        .args(["-std=c11", "-Wall", "-Wextra", "-Werror", "-I"])
        .arg(manifest.join("include"))
        .arg(manifest.join("tests/c/abi_check.c"))
        .arg(&lib)
        .arg("-lm")
        .arg("-o")
        .arg(&exe)
        .status()
        .unwrap_or_else(|e| panic!("could not run C compiler `{cc}`: {e}"));
    assert!(status.success(), "C compile/link failed");

    let output = Command::new(&exe).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "C program failed:\n{stdout}\n{stderr}"
    );

    let c: HashMap<&str, &str> = stdout.lines().filter_map(|l| l.split_once(' ')).collect();
    let num = |k: &str| -> usize {
        c.get(k)
            .unwrap_or_else(|| panic!("missing {k} in C output"))
            .parse()
            .unwrap()
    };
    let expect = [
        ("HC_MAX_CHANNELS", HC_MAX_CHANNELS),
        ("sizeof_HcLatencyStatus", size_of::<HcLatencyStatus>()),
        ("sizeof_HcMeters", size_of::<HcMeters>()),
        ("alignof_HcMeters", align_of::<HcMeters>()),
        ("HcMeters.input_peak", offset_of!(HcMeters, input_peak)),
        ("HcMeters.input_rms", offset_of!(HcMeters, input_rms)),
        ("HcMeters.output_peak", offset_of!(HcMeters, output_peak)),
        (
            "HcMeters.limiter_reduction_db",
            offset_of!(HcMeters, limiter_reduction_db),
        ),
        (
            "HcMeters.frames_processed",
            offset_of!(HcMeters, frames_processed),
        ),
        (
            "HcMeters.passthrough_enabled",
            offset_of!(HcMeters, passthrough_enabled),
        ),
        (
            "HcMeters.feedback_trips",
            offset_of!(HcMeters, feedback_trips),
        ),
        ("sizeof_HcLatencyResult", size_of::<HcLatencyResult>()),
        ("alignof_HcLatencyResult", align_of::<HcLatencyResult>()),
        (
            "HcLatencyResult.status",
            offset_of!(HcLatencyResult, status),
        ),
        (
            "HcLatencyResult.delay_frames",
            offset_of!(HcLatencyResult, delay_frames),
        ),
        (
            "HcLatencyResult.delay_ms",
            offset_of!(HcLatencyResult, delay_ms),
        ),
        (
            "HcLatencyResult.confidence",
            offset_of!(HcLatencyResult, confidence),
        ),
        (
            "HcLatencyResult.recorded_peak",
            offset_of!(HcLatencyResult, recorded_peak),
        ),
        ("HC_LATENCY_NO_SIGNAL", HcLatencyStatus::NoSignal as usize),
    ];
    for (k, rust) in expect {
        assert_eq!(num(k), rust, "layout mismatch for {k}");
    }
    assert_eq!(c.get("version").copied(), Some(env!("CARGO_PKG_VERSION")));
    assert!(stdout.contains("\nok"), "{stdout}");
}
