# Things that need a real phone

Phone testing is deferred (no way to install on a device yet; see "Getting the app onto a phone").
This file collects everything that can only be answered on hardware. **Add to it whenever a
question comes up that the Mac bench cannot settle**, especially "is approach A or B faster on a
phone".

## Open questions to settle on device

| # | Question | Why it matters |
|---|---|---|
| 1 | Real mic-to-ear latency for each input/output pair (table in step 5–10 below) | Everything in `research.md` is an estimate |
| 2 | Latency of MFi hearing aids as an output, and whether they are selectable with the current session setup (QA S4) | Unpublished; decides whether hearing aids are a good target |
| 3 | Does iOS keep Bluetooth A2DP output while a USB lav is the input? | Reports are mixed; the main use case depends on it |
| 4 | Does a two-transmitter lav receiver show up as 2 separate channels on iOS? | The own-voice plan depends on it |
| 5 | What buffer size does iOS grant per route (64/128/256 requested)? In the background? | Sets the latency floor |
| 6 | Where does iOS send audio when headphones are unplugged (earpiece or speaker), and how long before the app reacts? | Safety (QA S1) |
| 7 | Feedback guard thresholds (12 dB over for 250 ms by default): do they trip on real howl without tripping on loud speech? | Safety vs. dropouts in conversation |
| 8 | CPU cost per block of each noise-suppression mode on the phone (A vs B comparisons go here as they arise) | Decides which modes are viable on older phones |
| 9 | Does the render callback stay free of Swift runtime calls (Instruments, System Trace)? | Glitch-free audio |

Added after the QA fixes (safety behaviour that could only be reasoned about, not run):

| # | Question | Why it matters |
|---|---|---|
| 10 | What output port type and UID do MFi hearing aids report? Is it `.bluetoothLE`, and is the UID stable across reconnects? Same for USB DACs | The output allowlist and the remembered "this is an ear device" answer depend on it; a different type would be refused (the refusal message names the type) |
| 11 | Which thread does the immediate (`queue: nil`) route-change observer run on, and by how many ms does it beat the main-thread handler? | It is the first line of defence when headphones disconnect |
| 12 | Do the app's own session changes (category, buffer size, input channel count with a USB lav, buffer re-apply after a Bluetooth rate change) post route changes with unchanged port UIDs? | They must not cancel a running latency test or switch passthrough off |
| 13 | Does the speaker override post an `.override` route change? | Expect passthrough off and a gain-reset note when switching to and from the speaker |
| 14 | Actual sample rate per route after activation, and whether re-applying the buffer duration changes what iOS grants | Latency floor per route |
| 15 | At what level is the test sweep first detected per route (-36 … -12 dBFS), earbud on the mic at about half volume? | Sets the quietest safe default |
| 16 | Does the passthrough switch flicker after a tap (UI follows the engine's state, read every 50 ms), especially right after an interruption ends? | Usability of the main control |
| 17 | Can a tap that lands before the route-change handler enable passthrough at the old gain? | The live-route gain check should refuse it |
| 18 | Does the latency test still detect its sweep on narrowband or heavily processed routes (Bluetooth hands-free at 8 kHz, hearing aids with frequency-dependent delay)? | The test's false-positive check needs sweep energy above about 4 kHz; such routes may report "no signal" |
| 19 | Does a mild howl (loop gain only a few dB above 1) get past the feedback guard? Does continuous loud ambient sound at high gain trip it falsely? | The guard reacts to how hard the limiter is driven (default: 12 dB over for 250 ms), not to loudness itself |

## Getting the app onto a phone

The development Mac cannot run Xcode (no admin rights to accept the license). The app is compiled
in GitHub Actions. Routes to a device:

1. **An admin accepts the Xcode license once** (`sudo xcodebuild -license accept`) and the Mac's
   macOS/Xcode are new enough for the phone's iOS (see `dev-setup.md`). Then free Apple ID signing
   works; apps expire after 7 days.
2. **A second Mac** with admin rights, same procedure.
3. **CI-signed TestFlight build** (paid Apple Developer Program, $99/yr). Doable without a local
   Mac: App Store Connect API key stored as repository secrets, `xcodebuild archive` with
   `-allowProvisioningUpdates` on the runner, upload, install via the TestFlight app. Needs an app
   icon and `ITSAppUsesNonExemptEncryption = NO` first.

There is no legitimate way to use free signing without a working local Xcode.

## First hardware session (in order)

For all steps: limiter at default, master gain -20 dB, phone volume about 30%, earbuds **not in
the ear** unless stated. Export the results CSV at the end and paste it into
`docs/latency-results.md`.

1. **Launch.** Pass: mic prompt appears, passthrough off, no output before the toggle, meters move.
2. **No headphones.** Pass: passthrough is refused. Enable the speaker override, run the latency
   test 5×. Pass: a result each time, spread ≤ 0.5 ms.
3. **Passthrough after a test.** Wired buds, passthrough on, run a test with the bud on the mic.
   Pass: passthrough is off afterwards and there is no howl.
4. **Unplug / disconnect.** Passthrough on, master 0 dB. Unplug wired buds 10×; power off
   Bluetooth headphones 5×. Record any burst with a second phone. Note where iOS routes audio.
   Pass: no audible burst; passthrough off every time.
5. **Built-in mic → wired** at 64, 128, 256 frames. Record granted buffer, callback frames,
   OS-reported latency. Pass: spread ≤ 1 ms; median rises with buffer size.
6. **Transient check.** Bud away from the mic; tap the mic during a test. Pass: "no signal".
7. **USB lav → wired**, 128 frames. Pass: 2 input channels, each transmitter on its own meter.
   Measure each channel. Lav radio delay = this minus step 5.
8. **USB lav → Bluetooth headphones.** Pass: USB input and Bluetooth output together. Two batches
   of 5, five minutes apart; compare measured vs OS-reported.
9. **USB lav → hearing aids.** Record the output port type; confirm input stays on the lav; note
   the hearing-aid program in use.
10. **Built-in mic → Bluetooth headphones, then → hearing aids.** 5× each.
11. **Robustness.** Five minutes locked with passthrough on (render errors 0); phone call and
    Siri interruptions (passthrough off, audio resumes); plug/unplug the lav 5×; Settings >
    Developer > Reset Media Services; change buffer size while running; start a test while audio
    is stopped.
12. **Repeatability.** Same route, three batches. Pass: medians agree within a few ms.

## First-build checks carried over from the iOS engineer

- Three or more input channels may be rejected by the audio unit (no channel map written yet).
- Interruptions: status shows "running" until the interruption ends; test resume when iOS does not
  signal that it should resume.
- A route change only rebuilds the audio unit if sample rate or channel count changed; if audio
  dies after Bluetooth connects with the same format, rebuild unconditionally.
- Latency analysis runs on the main thread (about 1 ms on a Mac); move it if the UI stutters.
- Layout at the largest accessibility text sizes.

## On the Mac (needs a person at the keyboard once)

The bench's live audio needs microphone permission, which only a person can grant in the system
prompt. Then: `cargo run -p hearing-bench --release -- latency --repeat 5 --level-db -24`.
