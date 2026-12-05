# Hearing

A live-listening app: speech from a phone's microphones or a wireless lavalier mic, cleaned up and
played into any headphones or streaming hearing device with as little delay as possible. Built for
conversations in loud places.

Status: early prototype. The audio core, a Mac test bench and an iOS shell exist; the app has been
compiled in CI but not yet run on a phone.

## Layout

| Path | What |
|---|---|
| `crates/hearing-core` | Real-time audio engine in Rust (allocation-free audio path) |
| `crates/hearing-ffi` | C interface to the core; `include/hearing.h` is the contract |
| `crates/hearing-bench` | Mac command-line bench: live audio, latency test, offline WAV processing |
| `apps/ios` | SwiftUI app shell with a low-latency audio unit |
| `tools/eval` | Evaluation data generation and scoring |
| `docs/` | [Plan](docs/plan.md), [research](docs/research.md), [setup](docs/dev-setup.md), [bench](docs/bench.md), [QA findings](docs/qa-m1.md), [things to test on a phone](docs/device-testing.md) |

## Build and test

```
cargo test --workspace
cargo run -p hearing-bench -- simulate --delay-ms 137
```

See [docs/dev-setup.md](docs/dev-setup.md) for the iOS build.

## Not a medical device

This software is not a hearing aid and is not intended to diagnose, treat or compensate for
hearing loss. It can produce loud sound; use it at your own risk and keep the volume low when
trying it.

## License

Copyright (C) 2026 Luke Hospadaruk

This program is free software: you can redistribute it and/or modify it under the terms of the
GNU General Public License as published by the Free Software Foundation, either version 3 of the
License, or (at your option) any later version.

This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without
even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
[GNU General Public License](LICENSE) for more details.
