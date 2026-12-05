# Development setup

Findings from the analyst review on 2026-12-05. Items marked **[unverified]** were not confirmed
from a primary source.

## Getting the app onto an iPhone

The development Mac was on macOS 14.6 with only the Command Line Tools. That is the blocker:

| Xcode | Needs macOS | Can run on a phone with |
|---|---|---|
| 16.2 (newest for macOS 14.6) | 14.5 – 15.x | iOS 17, 18 only |
| 26.x | 15.6+ (later ones 26.2+) | up to iOS 26 |
| 27.x (current) | 26.6+ ; Apple silicon only | iOS 17 – 27 |

Apple does not support running apps from an Xcode older than the phone's major iOS version
([DTS reply](https://developer.apple.com/forums/thread/836048)); copying device-support files no
longer works for iOS 17+. App Store uploads also require Xcode 26+ since April 2026.
Source for versions: <https://developer.apple.com/support/xcode/>.

Steps:

1. Check the iPhone's iOS version (Settings > General > About).
2. Upgrade macOS to the current release (back up first). macOS 27 supports Apple silicon Macs
   generally **[unverified that the list is complete]**.
3. Install the current Xcode, open it once, install the iOS platform, then
   `sudo xcode-select -s /Applications/Xcode.app`.
4. Xcode > Settings > Accounts: add an Apple ID (creates a free "Personal Team").
5. `brew install xcodegen`, then `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`.
6. Run `scripts/build-ios.sh`, open the generated project in `apps/ios`, pick the Personal Team
   under Signing & Capabilities.
7. Plug in the iPhone, tap Trust, enable Settings > Privacy & Security > Developer Mode, run.
   First launch: trust the developer under Settings > General > VPN & Device Management.

If macOS cannot be upgraded, Xcode 16.2 on 14.6 only works with a phone on iOS 18 or earlier.

## Free Apple ID ("Personal Team") limits

- Apps expire after 7 days (rebuild and reinstall weekly); 3 devices; 3 apps per device.
- No TestFlight or App Store.
- Everything this prototype needs works: microphone, background audio mode, and USB/Bluetooth
  audio routes (the last two need no entitlement **[unverified]**).
- The paid Apple Developer Program ($99/yr) is needed for TestFlight, App Store release and
  signed CI builds.
  Source: <https://developer.apple.com/support/compare-memberships/>.

## Hosting and CI (GitHub, free plan)

- Private repos: $12/month of Actions compute, i.e. about 2,000 Linux minutes or about 193 macOS
  minutes ($0.062/min) ([pricing](https://docs.github.com/en/billing/reference/actions-runner-pricing)).
- Public repos: standard hosted runners, including macOS, are free.
- Issues, Projects and Milestones are free for private repos.
- GitLab.com Free: 400 minutes, no hosted macOS runners.

Policy for this repo:

- Linux runners on every push: `cargo fmt --check`, `cargo clippy -D warnings`, `cargo test`.
- macOS runners only for tags or manual runs (xcframework, `xcodebuild`, archive), with caching.
- Signed release builds need the paid program plus a distribution certificate, provisioning
  profile and App Store Connect API key stored as repository secrets.
- If the repo stays private, set a $0 Actions budget so overage cannot be billed.
