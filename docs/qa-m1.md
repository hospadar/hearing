# QA review of milestone 1 (2026-12-05)

Independent review of hearing-core, hearing-ffi and the iOS shell. "Verified" means reproduced by
running code; "by reading" means not reproduced. QA's experiments are a scratch crate (not in the
repo). The **Decision** column is the manager's ruling; the contract changes are already in
`crates/hearing-ffi/include/hearing.h`.

## Core (Rust)

| ID | Sev | Finding | Verified | Decision |
|---|---|---|---|---|
| C1 | Critical | Passthrough re-enables itself when a latency test ends or is cancelled, while the earbud is held on the mic: output sat at the limiter ceiling (howl) in simulation. | yes | `latency_start` disables passthrough and it stays off. Nothing but an explicit enable turns it on. |
| H1 | High | Transients with no chirp report DONE with confidence 10–38 (tap, click, DC step). Noise alone peaks at 5.3. | yes | Add consistency check (sub-parts of the chirp must agree on the lag within ~1 frame) plus a normalised-correlation floor. |
| H2 | High | Delay just past the search window reports a confident wrong value at the window edge (true 2402 → 2400.5, conf 129). | yes | Record a margin beyond the window and reject peaks in the margin / at the edge. |
| H3 | High | Gain ramps are linear in amplitude over 5 ms, so at high gain the output reaches the ceiling in <1 ms (e.g. +30 dB: 13 samples). | yes | Ramp in dB. Increases ~100–200 ms, decreases a few ms. |
| M1 | Med | `threaded_smoke` is flaky in release (11/40 fail): control loop ends before the audio thread runs. | yes | Fix the test with a barrier / minimum counts on both sides. |
| M3 | Med | Estimator picks the strongest arrival, not the first (echo 1.2× stronger at +10 ms → reports the echo). | yes | Report the earliest lag whose correlation is ≥ ~50% of the maximum. |
| M4 | Med | Test chirp ignores master gain: -12 dBFS default regardless of user settings. | yes | Keep bypass (documented); callers start at about -36 dBFS and step up on NO_SIGNAL. |
| L1 | Low | Meters re-report old values when no audio ran between reads. | yes | Return 0 when nothing was processed. |
| L2 | Low | Oversize block hard-cuts output to zero and back with no ramp. | yes | Oversize block disables passthrough (fast ramp where possible); returning needs an explicit enable. |
| L3 | Low | Chirp starts while passthrough is still fading out (peak 0.82). | yes | Fade passthrough out fully before the chirp begins; account for it in the delay maths. |
| L4 | Low | Strong tonal interference (10× chirp) → NO_SIGNAL. | yes | Backlog (spectral whitening / GCC-PHAT). Fails safe. |
| S7 | Low | NULL input during a test records zeros instead of failing the test. | reading | NULL input during capture → NO_SIGNAL. |
| S9 | Low | `rust-version = "1.80"` but the FFI relies on 1.81 abort-on-unwind. | reading | Raise to 1.81. |
| —  | —   | No route-independent backstop if output lands on a loud/wrong device. | design | New **feedback guard**: limiter reduction above a threshold for a hold time → passthrough off, latched, trip counter in meters. |
| —  | —   | Bench: every gain change ramps, including the first, so offline files fade in. | bench eng. | Rust-only "snap parameters to target" call for offline use. |

Found sound: struct layouts and enums; initial state and clamps; output never exceeded the ceiling
or went NaN/inf in any experiment; the lock-free hand-off (6.1M blocks, 2.07M starts, 2.46M
cancels, 0 wrong results); zero allocations over 200k mixed calls; estimator accuracy (0.010
frames clean, 0.074 at 0 dB SNR; robust to reverb, DC, clipping and 1000 ppm clock drift);
1.36 ms per analysis. Miri/TSan were not run (no nightly toolchain).

Test gaps to close: echoes, just-past-window delays, transient false positives, ramps at high
gain, double meter reads, cancel/restart/oversize inside the no-alloc test, fractional and noisy
delays in the end-to-end tests, tighter estimator tolerances, C ABI test against the release lib.

## iOS shell (all by reading; the app has compiled in CI but never run)

| ID | Sev | Finding | Decision |
|---|---|---|---|
| C1 | Critical | `runLatencyTest` never turns passthrough off; UI tells the user to hold the earbud on the mic. | UI state follows `HcMeters.passthrough_enabled`; never re-enable automatically. |
| S1 | Critical | When the output device disappears, amplified audio plays on the phone's earpiece/speaker until the main-queue notification is handled. | Second route-change observer with `queue: nil` that immediately disables passthrough (safe against engine teardown); plus the core feedback guard. |
| S2 | High | Passthrough guard is a blocklist using cached route info: CarPlay, AirPlay, HDMI, line-out, USB and Bluetooth *speakers* are allowed. | Allowlist checked against the live route: wired headphones/headset, Bluetooth A2DP/LE/hearing aids, USB audio; ask for confirmation on Bluetooth and USB since they may be speakers. |
| S3 | High | The app's own session changes fire route-change notifications that cancel the latency test and switch passthrough off. | React only to `.newDeviceAvailable`, `.oldDeviceUnavailable`, `.override`, or an actual change of input/output port UIDs. |
| S5 | Med | Gain (up to +60 dB total) carries over when the output device changes. | Reset master gain to the default when the output port changes. |
| S4 | Med | MFi hearing aids may not be selected as output with this session configuration. | Device test (see `device-testing.md`). |
| M4 | Med | Chirp at -12 dBFS by default. | Start at -36 dBFS, step up 6 dB on NO_SIGNAL to at most -12; tell the user to take the device out of the ear. |
| S8 | Low | Preferred buffer duration computed from a possibly stale sample rate before activation. | Set after activation / recompute. |
| S6 | Low | Render counters read without synchronisation. | Backlog; diagnostic only. |
| M2 | Med | `build-ios.sh` fails late when the Xcode license is unaccepted. | Check up front with a trial `xcodebuild` call. |
