# Hearing — iOS shell (M1 latency prototype)

A minimal SwiftUI app that passes the selected microphone straight to the current output
through the Rust core (`crates/hearing-ffi`), and measures the real mic-to-ear delay
acoustically. See `docs/plan.md` (M1) for the goals.

```
project.yml                 XcodeGen spec (Hearing.xcodeproj and Info.plist are generated from it)
Sources/AudioSession.swift  AVAudioSession: .playAndRecord + .measurement + A2DP, 48 kHz, buffer size,
                            input / data-source selection, route-change, interruption and reset handling
Sources/AudioIO.swift       RemoteIO AudioUnit + real-time render callback -> hc_engine_process
Sources/AppModel.swift      app state, safety rules, meters, latency tests, results log (CSV)
Sources/ContentView.swift   the single screen; Components.swift holds small reusable views
Sources/Hearing-Bridging-Header.h   exposes crates/hearing-ffi/include/hearing.h to Swift
Frameworks/HearingCore.xcframework  built by scripts/build-ios.sh (git-ignored)
```

## Prerequisites (on the Mac)

- **Xcode** (full Xcode, not only the Command Line Tools), opened once so it installs its
  components, and selected:
  `sudo xcode-select -s /Applications/Xcode.app/Contents/Developer`
- **Rust** via rustup, with the iOS targets:
  `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`
- **XcodeGen**: `brew install xcodegen`
- An Apple ID added in Xcode > Settings > Accounts (a free one is enough to install on your
  own iPhone; free provisioning profiles expire after 7 days).

## Build

From the repo root:

```sh
scripts/build-ios.sh
```

It checks the prerequisites, builds `hearing-ffi` in release mode for the iPhone and the arm64
simulator, packages both into `apps/ios/Frameworks/HearingCore.xcframework`, then runs
`xcodegen` to create `apps/ios/Hearing.xcodeproj`. Re-run it whenever the Rust code or
`project.yml` changes; it is safe to run repeatedly.

## Run on an iPhone

1. Set your team ID: either put it in `project.yml` under `DEVELOPMENT_TEAM` (survives
   regeneration), or choose it in Xcode under Hearing target > Signing & Capabilities
   (lost the next time `xcodegen` runs). If the bundle id `org.hospadaruk.hearing` is taken
   for your team, change `PRODUCT_BUNDLE_IDENTIFIER` too.
2. Open `apps/ios/Hearing.xcodeproj`, connect the iPhone, pick it as the run destination and
   press Run. On the first install, trust the developer profile on the phone under
   Settings > General > VPN & Device Management, and enable Developer Mode if asked.
3. Allow microphone access when prompted.

The simulator builds, but it is useless for latency numbers; always measure on the device.

## Safety behaviour

- **The engine is the single source of truth for passthrough.** The switch shows
  `HcMeters.passthrough_enabled`, read back about 20 times a second, because the engine can turn
  passthrough off by itself. The app never turns passthrough on by itself: only a tap on the switch
  (or "Yes" to the ear-device question that tap raised) does. Whenever it goes off for a reason
  other than the user, a short note under the switch says why: device changed, feedback detected,
  latency test, interruption, audio-system restart, audio glitch (oversized block), format change.
- **Passthrough goes off** at launch, when a device comes or goes or the ports in use change
  (including Bluetooth connecting or dropping), when the output is overridden, during and after a
  latency test (it stays off), when the feedback guard trips, on interruptions and after an
  audio-system reset. The app's own session changes (category, buffer size, channel count) do not
  switch it off and do not cancel a latency test.
- **Output device lost (QA S1).** Besides the normal main-thread handler, a second route-change
  observer runs synchronously on AVAudioSession's own thread and switches passthrough off
  immediately, so amplified sound does not play on the earpiece or speaker while the main thread
  catches up. It reaches the engine through a small lock-protected box (`EngineHandle` in
  `AudioIO.swift`) that the main thread clears before freeing the engine; the render callback
  never uses that lock.
- **Only ear-worn outputs (QA S2).** Checked against the live route each time passthrough is
  switched on (an allowlist):
  - wired headphones / headset: allowed;
  - Bluetooth A2DP, Bluetooth LE (this is how MFi hearing aids appear), Bluetooth HFP, USB audio:
    allowed after a one-time question per device ("Is this a headphone or hearing device worn in
    or on your ears? Speakers will cause loud feedback."), remembered by port UID. Safety >
    "Forget confirmed devices" clears the list;
  - everything else (iPhone speaker or earpiece, AirPlay, CarPlay, HDMI, line out, unknown types)
    is refused with the reason.
- **Gain reset on a new output (QA S5).** When the output port changes (also while audio was
  stopped), master gain goes back to -20 dB and a note says so. Raise it slowly. The engine itself
  ramps every gain increase over ~100-200 ms and every decrease in a few ms.
- **Feedback guard** (Safety section, on by default): if the limiter has to reduce gain by more
  than 12 dB for 250 ms without a break (howl, or sound from the wrong device), the engine turns
  passthrough off and counts a trip. Threshold and hold time are under "Advanced"; turning the guard
  off asks for confirmation. Settings return to the defaults on every launch.
- Master gain starts at the engine default of -20 dB and the limiter (-1 dBFS) is always on. The
  limiter stops digital clipping; it does not make a loud setting safe.
- **Latency test level (QA M4).** The test sweep bypasses master gain. Each batch starts at
  -36 dBFS; on "not detected" it retries 6 dB louder, up to -12 dBFS, showing the level in use. Once
  a level works, the rest of the batch (Run 5×) reuses it. Every result records its level. Before
  anything plays, the app asks you to take the earbud or hearing aid out of your ear and hold it
  against the microphone. The test may play on the speaker (phone-only check); passthrough never
  may.

## What the screen shows

- **Status**: start/stop, current route (input -> output), requested buffer size, the *actual*
  sample rate and buffer (frames and ms) iOS granted, channel counts, OS-reported input and output
  latency, and the frame counts the render callback actually receives (last / max).
- **Input**: microphone picker (and front/bottom/back mic where the port offers data sources),
  one meter, gain slider and mute switch per input channel.
- **Output**: passthrough switch (engine state) with the reason it is off or was refused, master
  gain (with a note when it was reset for a new device), output meter, limiter gain reduction.
- **Safety**: feedback guard switch, how many times it has turned passthrough off since launch,
  "Advanced" threshold / hold time, and "Forget confirmed devices".
- **Latency test**: recording channel, Run once / Run 5× (after the "earbud out of your ear?"
  question), current run and test level while measuring, last result with confidence and level,
  median and spread of the last batch.
- **Results log**: every measurement; **Share as CSV** sends it to Notes, Mail, AirDrop etc., to
  paste into `docs/latency-results.md`.

## Running a latency measurement

The test plays a sweep out of the current output and records one input channel. Whatever path the
sound takes from the output back to the input is what gets measured, so **put the earbud or hearing
aid right against the microphone that is the input**: then the result is the true mic-to-ear delay,
including every radio link (lav kit and Bluetooth). It is a round trip through the phone, so it is
exactly the delay of live passthrough.

General procedure for every row:

1. Connect the input and output, then press **Start audio**. Check the Status section shows the
   intended input -> output route.
2. Pick a buffer size. Note the **Actual buffer** value, because iOS may grant something else.
3. Set output volume to about half. Take the earbud or hearing aid **out of your ear** and seal its
   receiver against the mic (fingers or a bit of Blu-Tack; a quiet room helps). For a lav, hold the
   earbud against the **transmitter's** mic grille, not the receiver.
4. In a two-channel lav setup, pick the channel of the transmitter you are using.
5. Press **Run 5×** and confirm the earbud is out of your ear. The first run starts at -36 dBFS and
   steps up by 6 dB (to at most -12 dBFS) until the sweep is heard; the other runs reuse that
   level. Results with confidence below 8 are flagged unreliable and left out of the median. If you
   still get "Sweep not detected" at -12 dBFS, move the earbud closer or raise the phone volume a
   little. Passthrough is off after the test; turn it on again only once the earbud is back in.
6. Record the median and spread. Repeat for each buffer size where it applies.
7. When done, **Share as CSV** and paste the rows into `docs/latency-results.md`.

What each row of the plan's measurement table needs:

| Input | Output | Setup | Record |
|---|---|---|---|
| Built-in mic | Wired | Wired (USB-C or Lightning adapter) headphones. Use the Input picker's data-source control to pick one built-in mic (e.g. bottom) and hold the earcup/earbud against that mic. | Median at **64, 128 and 256** frames: the floor of the system. Also note the actual buffer granted each time. |
| USB lav | Wired* | Lav receiver plugged in (via a USB-C hub, or the receiver's passthrough port) plus wired headphones. Earbud against transmitter 1's mic. Check the Input section shows 2 channels if the kit is in split mode. | Median at 128 frames. Subtract the built-in-mic/wired figure to get the lav kit's radio delay. Record the channel count iOS gives. |
| USB lav | Bluetooth headphones | Lav receiver in, headphones paired. Check the route shows `Bluetooth (A2DP)` output and the USB input together (one of the open questions). Earbud against the transmitter mic. | Median and spread, plus the OS-reported output latency, which is known to under-report Bluetooth. |
| USB lav | Bluetooth hearing aids | Hearing aids connected as iPhone hearing devices. Hold one aid's sound outlet (receiver / dome) against the transmitter mic. If the aid also amplifies its own microphones while streaming and results jump around, switch it to a streaming-only program if it has one, and note which program was used. | Median and spread; this number is unpublished and is the key unknown. Note the output port type iOS reports. |
| Built-in mic | Bluetooth headphones / hearing aids | No lav. Earbud or aid against the selected built-in mic. | Median and spread for each output device. |

\* needs a USB-C hub or the lav receiver's passthrough port if the phone has one port.

Also record, per the plan: whether iOS keeps A2DP output while the USB lav is the input, whether
the lav receiver shows up as two separate channels, and the buffer size iOS actually grants on
each route.

### Phone-only check

With nothing connected the output is the earpiece. Switch on **Use loudspeaker (phone-only test)**
in the Latency section to measure speaker -> mic. It is a quick self-test that the app works, not
one of the table rows.

## Type-checking without Xcode

The development Mac cannot run Xcode (license not accepted, no admin), so the sources are
type-checked as a Mac Catalyst target with the Command Line Tools compiler (Swift 5.10; CI uses a
newer one). Three things are needed, none of which change the system install:

- the **macOS 14.5 SDK**, which matches Swift 5.10 (the 15.x SDKs' Swift interfaces do not parse
  with 5.10);
- explicit **iOSSupport search paths**, otherwise `import SwiftUI` silently resolves to the macOS
  Objective-C module and every SwiftUI type is "not found";
- a **VFS overlay** that hides the Command Line Tools' duplicate `bridging.modulemap` (it redefines
  module `SwiftBridging`). Put an empty file and this overlay in a scratch directory `$S`:
  `{ "version": 0, "case-sensitive": "false", "roots": [ { "name": "/Library/Developer/CommandLineTools/usr/include/swift", "type": "directory", "contents": [ { "name": "bridging.modulemap", "type": "file", "external-contents": "$S/empty.modulemap" } ] } ] }`

Then, from the repo root:

```sh
SDK=/Library/Developer/CommandLineTools/SDKs/MacOSX14.5.sdk
/Library/Developer/CommandLineTools/usr/bin/swiftc -typecheck \
  -target arm64-apple-ios17.0-macabi -sdk "$SDK" \
  -Fsystem "$SDK/System/iOSSupport/System/Library/Frameworks" \
  -I "$SDK/System/iOSSupport/usr/lib/swift" \
  -swift-version 5 -strict-concurrency=complete \
  -import-objc-header apps/ios/Sources/Hearing-Bridging-Header.h -I crates/hearing-ffi/include \
  -Xcc -ivfsoverlay -Xcc "$S/overlay.yaml" -vfsoverlay "$S/overlay.yaml" \
  -module-name Hearing -parse-as-library apps/ios/Sources/*.swift
```

This checks types and concurrency only; it does not compile for iOS or link the Rust library.

## Not yet done / known limits

- The project compiles and links in CI but has never run on a device.
- `scripts/build-ios.sh` stops before the Rust builds if the Xcode license is not accepted or the
  iOS SDKs are missing.
- If more than two input channels are delivered, check that the RemoteIO unit accepts the
  multi-channel client format (it may need a channel map).
- `Info.plist` is generated into this directory by `xcodegen` from `project.yml`; edit
  `project.yml`, not the plist.
