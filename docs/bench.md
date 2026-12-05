# hearing-bench: desktop bench for the audio core

`crates/hearing-bench` runs `hearing-core` on the Mac: live through cpal (CoreAudio),
offline over WAV files, and as a hardware-free loopback simulation. It uses the Rust
API directly (not the C ABI).

Build and run with `cargo run -p hearing-bench --release -- <subcommand> ...` (or
`target/release/hearing-bench`). On this Mac, while the Xcode licence is not accepted,
prefix cargo with `DEVELOPER_DIR=/Library/Developer/CommandLineTools`.

Device names are matched case-insensitively, exactly or by a unique substring
(`--output "headphones"`). Without `--input`/`--output` the system defaults are used.

## Subcommands

### `devices`

```sh
hearing-bench devices
```

Lists input and output devices with channel counts, sample rates, sample formats and
supported buffer-size ranges. Outputs that look like loudspeakers are tagged `SPEAKER`.

### `passthrough`: live mic to output with meters

```sh
hearing-bench passthrough --output "External Headphones" --frames 128 --gain-db -20
hearing-bench passthrough --input "USB" --in-channels 2 --seconds 30
```

Prints four lines a second: per-channel input peak and RMS (dBFS), output peak, limiter
gain reduction, whether passthrough is on (`pt`), ring fill range and glitch counts
(`u` underruns, `o` overruns, `t` trims). Stop with Enter or `--seconds N`. Master gain
starts at `--gain-db` (default -20 dB); the limiter is always on (-1 dBFS ceiling).
Passthrough fades in over about 150 ms (200 ms at the highest gains) and out in 5 ms.

**Feedback guard.** The engine's feedback guard is on, as on the phone: if the limiter
reduces the gain by more than `--guard-threshold-db` (default 12) for
`--guard-hold-ms` (default 250) without a pause, the engine switches passthrough off
and the bench stops with a `FEEDBACK GUARD TRIPPED` message. `--no-guard` turns it off.
The guard sees the *excess* loop gain: a howl that is only a few dB above unity loop
gain limits by only those few dB and does not trip it at the default threshold.

**Speakers are refused.** Mic-to-speaker passthrough is an acoustic feedback loop. If
the output looks like a speaker (for example "MacBook Pro Speakers") the bench prints a
warning and exits unless `--allow-speakers` is given. The check goes by device name,
because cpal does not report the transport type on macOS, so it cannot catch every
speaker (an HDMI TV, for example).

### `latency`: acoustic round-trip test

```sh
hearing-bench latency --repeat 5 --level-db -24
hearing-bench latency --output "External Headphones" --frames 64 --repeat 10
```

Plays the engine's 80 ms chirp, records `--channel` (default 0), cross-correlates and
prints every run's delay (ms and frames), confidence and recorded peak, then the
median, min, max and spread over the clean runs. Runs with an underrun, overrun, trim
or stream error during the test are marked and left out of the summary. Passthrough
stays off (a latency test always leaves it off), so this is safe on speakers. Options:
`--max-delay-ms` (search window, 50–2000, default 1000), `--level-db` (chirp peak, -60
to -6 dBFS, default -12), `--rate`, `--frames`.

`NO SIGNAL` comes with a reason: the chirp was not found, the arrival was beyond the
search window (raise `--max-delay-ms`), the recording held a click or tap rather than
the chirp (the two halves of the chirp disagreed on the delay), or the audio was
disturbed. With echoes the earliest strong arrival (at least half the strongest) is
reported, not the loudest.

### `process`: offline WAV processing

```sh
hearing-bench process --in clip.wav --out clip_out.wav --frames 128 --gain-db 0
```

Runs the file through the engine in blocks of exactly `--frames` (the last one may be
shorter) and writes the same sample rate and format (`--float` writes 32-bit float).
At 0 dB with the signal under the limiter ceiling, the output equals the input: the
engine's gain smoothing is snapped to its targets before the first block
(`Engine::snap_to_targets`, a Rust-only offline call), so the file is not faded in.
The engine sums all input channels to mono and writes that mono signal to every output
channel, so a stereo file comes back as identical channels.

The feedback guard stays on, as on a device: a file that holds the limiter above
12 dB for 250 ms is silent from that point, and the summary says `FEEDBACK GUARD
TRIPPED at <time>`. `--no-guard` turns it off for loud test material.

This is the harness for later DSP work: processing stages implement
`hearing_bench::pipeline::Stage` and are added in `process::build_pipeline`. A stage
can change the channel count and declare a lookahead (`latency_frames`), which the
harness removes so the output stays sample-aligned with the input.

### `simulate`: loopback without hardware

```sh
hearing-bench simulate --delay-ms 137
hearing-bench simulate --delay-ms 20 --frames 480 --noise-db -40 --path-gain-db -20
```

Feeds the engine's output back to its input through a software delay line of exactly
`--delay-ms` (rounded to whole frames), optionally attenuated and with white noise
added. It reports measured against true delay and exits non-zero if they differ by
more than one frame. The delay must be at least one block (`--frames`), because a
software loopback cannot return audio within the same `process` call. CI runs this as
a smoke test.

### `perf`: cost of the real-time path

```sh
cargo run --release -p hearing-bench -- perf
```

Times `Engine::process` (2 output channels, passthrough on, guard on) at 1, 2 and 8
input channels and block sizes 64 and 256, and prints nanoseconds per frame and the
share of one core used at 48 kHz. "steady" is the normal case; "ramping" changes the
master gain every block so every gain is always being smoothed. Only release-build
numbers mean anything. `--seconds` and `--repeats` set the work per configuration.

## Speaker-to-mic latency on a Mac

1. Grant microphone access to the app you run the command from (Terminal, iTerm,
   etc.) in System Settings > Privacy & Security > Microphone. The first run triggers
   the prompt. Until it is answered, opening the mic blocks inside CoreAudio, and after
   5 s the bench prints a note saying so. If access is denied, macOS delivers silence:
   the bench then reports `NO SIGNAL ... input was digital silence`.
2. Set the output volume to about half, in a quiet room, and use the built-in speakers
   and mic:
   `hearing-bench latency --repeat 5 --level-db -24`
3. If runs report `NO SIGNAL` or confidence below about 8, raise `--level-db` (up to -6)
   or the volume. If the recorded peak is near 0 dBFS, lower them.
4. Repeat at `--frames 64`, `128` and `256` to see how the buffer size affects latency.

To measure headphones or earbuds, hold the earpiece against the mic and pick the output
with `--output`.

## Interpreting the result

The figure is everything between the engine handing a sample to the output and the
same sound arriving back at the engine's input:

```
output buffer + DAC + device output latency + air path (about 2.9 ms per metre)
+ device input latency + ADC + input buffer + this bench's ring buffer
```

- **The ring buffer.** cpal runs input and output as separate callbacks, so the bench
  passes input to the output callback through a lock-free ring. The bench prints the
  ring's fill level each time the output callback reads it (min, mean, max). One output
  chunk (`--frames`) is the minimum any two-callback bridge needs. The excess
  (`mean fill - frames`) is bench overhead that a single duplex callback, like the
  iOS RemoteIO app, does not have. Subtract it to estimate what the same hardware would
  give in a duplex app.
- **OS-reported latency.** The figures from cpal timestamps are also printed for
  comparison. The acoustic measurement is the ground truth.
- **Stability.** Repeated runs on one route should agree within a frame or two (spread
  well under 1 ms). A larger spread points to glitches or room echoes being picked up
  instead of the direct sound. Check the confidence values and whether any glitch was
  counted.
- **Glitches.** Underruns insert silence, and trims and overruns drop audio. Each one
  shifts the timeline, so the bench leaves those runs out of the summary. Steady
  underruns at a small `--frames` mean the machine cannot keep up at that buffer size.
