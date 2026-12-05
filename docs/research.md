# Research: live assistive listening on a phone

Gathered 2026-12-05. Claims marked **[unverified]** come from a single or secondary source, from
arithmetic on published figures, or from background knowledge, and should be checked before
anything depends on them. The latency prototype (see [plan.md](plan.md)) exists to replace the
estimates here with measurements on real hardware.

## 1. Summary

1. **The output link sets latency, not the DSP.** Classic Bluetooth (A2DP) adds roughly
   120–300 ms. Wired or USB-C listening can reach roughly 6–20 ms mic-to-ear. The choice of noise
   suppressor moves the total by only 2–40 ms.
2. **A Bluetooth headset mic cannot be used to cancel the listener's own voice.** It arrives
   100–250 ms late on a drifting clock, and on classic Bluetooth switching it on drops playback
   to mono call quality.
3. **A second lav transmitter worn by the listener is the workable own-voice reference.** Both
   mics arrive as two synchronised channels of one USB device.
4. **Generic denoisers remove clatter and music but not other voices.** Rejecting babble needs a
   cue: proximity (a lav), direction (beamforming) or an enrolled voice.
5. **Rust is a good fit for the DSP core but not for device I/O on iOS.** Use a Rust core behind
   a C interface with thin native audio I/O per platform.
6. **Nobody ships own-voice removal, and nobody publishes measured latency.** Those are the two
   clearest gaps in existing products.

## 2. How much delay is tolerable

| Situation | Limit | Source |
|---|---|---|
| Open-fit hearing aid (direct and processed sound mix) | ~5–6 ms before comb filtering is noticed | Stone et al. 2008 via [Hearing Review 2010](https://hearingreview.com/2010/01/acceptable-processing-delay-in-digital-hearing-aids/) |
| Own voice, occluded ears | ~14–30 ms; ~20 ms commonly cited | [Goehring 2018](https://eprints.soton.ac.uk/414900/) |
| Other people's voices | ~30 ms | Goehring 2018, as cited by Phonak |
| Lip sync (audio late) | detectable ~125 ms, acceptable to ~185 ms | [ITU-R BT.1359](https://www.itu.int/dms_pubrec/itu-r/rec/bt/R-REC-BT.1359-1-199811-I!!PDF-E.pdf) |
| Speechreading | degraded above ~40 ms | Dillon, cited in Hearing Review |

People with hearing loss tolerate more delay than people with normal hearing (Goehring 2018).
Noise-cancelling headphones that seal the ear avoid comb filtering against the direct sound, so
for the partner's voice the practical limit is lip sync; for the listener's own voice leaking
through the partner's mic it is the ~20 ms own-voice limit, which is why own-voice removal
matters so much over Bluetooth.

## 3. Latency by link

### Output

| Link | Typical added delay | Notes |
|---|---|---|
| Wired / USB-C | ~7 ms reference | [RTINGS](https://www.rtings.com/headphones/learn/sbc-aptx-which-bluetooth-codec-is-the-best) |
| AirPods Pro 2 (AAC) | ~126 ms | [9to5Mac](https://9to5mac.com/2022/11/15/airpods-pro-2-latency-test/) |
| A2DP SBC/AAC/aptX/LDAC, headset alone | ~165–175 ms | RTINGS |
| A2DP on Android phones, whole chain | ~300–325 ms average | [SoundGuys](https://www.soundguys.com/android-bluetooth-latency-22732/) |
| aptX Adaptive | ~80 ms best case (vendor claim) | [Qualcomm](https://www.qualcomm.com/content/dam/qcomm-martech/dm-assets/documents/qul7325_snapdragon_whitepaper_r7.pdf) |
| LE Audio (LC3) | ~30 ms by design; real earbuds ~40–100 ms **[unverified]** | Android 13+; **not on iPhone** |
| ASHA hearing aids (Android) | ~160 ms buffer at 20 ms interval | [AOSP ASHA](https://source.android.com/docs/core/connect/bluetooth/asha) |
| MFi hearing aids (iPhone) | not published | **must be measured** |

iOS `outputLatency` under-reports Bluetooth delay (reported 160 ms vs ~215 ms measured,
[forum thread](https://developer.apple.com/forums/thread/679274)), so an acoustic loopback
measurement is required.

### Input

| Source | Added delay | Notes |
|---|---|---|
| Built-in mic, iOS measurement mode | few ms | Default mode adds ~30 ms round trip ([Superpowered](https://superpowered.com/latency)) |
| Rode Wireless GO II | 3.5–4 ms | spec figure **[unverified]** |
| DJI Mic | ~15 ms lab, ~30 ms in one test | **[unverified]** |
| Bluetooth headset mic (HFP) | 100–250 ms **[unverified]** | also degrades playback to mono 8/16 kHz |

### Reference systems

Phonak's own lab study (competitors unnamed; read with that bias,
[PDF](https://www.phonak.com/content/dam/phonak/en/evidence-library/field-studies/PH_FieldStudyNews_BeyondWirelessProtocolsRogerBenchmark_210x297_EN_028-2814-02.pdf)):
Roger ~20 ms, a single-brand system ~28 ms, Auracast into hearing aids ~45 ms, Auracast into
consumer earbuds ~78 ms.

### Estimated mic-to-ear budgets (before DSP)

| Path | Recent iPhone | Good Android | Weak Android |
|---|---|---|---|
| Wired mic → wired headphones | ~6–12 ms **[estimate]** | ~10–20 ms | 30–60 ms |
| USB lav → Bluetooth headphones | ~130–250 ms | ~90–320 ms | 300–480 ms |
| Built-in mic → Bluetooth headphones | ~130–230 ms | ~100–300 ms | up to ~500 ms |

## 4. Noise suppression (single channel, causal)

Latency below is algorithmic (window + overlap + lookahead); compute time is extra.

| Method | Latency | Rate | Size / cost | Licence | Notes |
|---|---|---|---|---|---|
| WebRTC NS | ~16 ms **[derived]** | 16–48k | negligible | BSD | Classical; good on steady noise, weak on babble. No training needed |
| SpeexDSP | ~1 frame **[unverified]** | any | tiny | BSD-3 | Steady noise only |
| [RNNoise](https://github.com/xiph/rnnoise) | ~20–30 ms **[derived]** | 48k | 85 kB | BSD-3 | Plain C, very cheap |
| [DTLN](https://github.com/breizhn/DTLN) | 32 ms | 16k | <1M params | MIT | |
| [GTCRN](https://github.com/xiaobin-rong/gtcrn) | 0 lookahead; 32/16 ms window/hop as published | 16k | 48k params, 33 MMAC/s | MIT | Far better than RNNoise at ~1/10 the cost of DeepFilterNet |
| UL-UNAS | 32/16 ms, 0 lookahead | 16k | 171k params | **[unverified]** | Best of the ultra-light group |
| [DeepFilterNet3](https://github.com/Rikorose/DeepFilterNet) | 40 ms | 48k | 2.1M params; RTF 0.19 on a laptop core | MIT/Apache | Best open full-band quality; already Rust (tract) |
| FullSubNet, PercepNet, DCCRN | 40–64+ ms | | heavy | | Too slow/late for this app |

**Sub-10 ms work aimed at hearing aids**

- Wu & Braun (Microsoft, ICASSP 2025, [arXiv 2409.10358](https://arxiv.org/html/2409.10358v1)):
  shrinking the hop from 20 ms to 5 ms or 3 ms costs little quality (PESQ 2.22 → 2.21 → 2.18),
  but compute rises in inverse proportion to hop. Asymmetric windows help. This is the key
  evidence that a low-latency mode is feasible.
- Deep FIR ([arXiv 2409.18239](https://arxiv.org/html/2409.18239v2)): 0.3–1.25 ms algorithmic
  latency, weaker suppression (~4 dB).
- Clarity Challenge rule: at most 5 ms of future input.

**Latency/quality knobs** that could sit behind a user setting: hop/window length, lookahead
frames, window shape, model size, suppression floor.

## 5. Own-voice removal

The partner's lav hears the listener at ~1 m and replays them late. Over Bluetooth that is
delayed auditory feedback, the main complaint about HeardThat with a lav.

| Approach | Verdict |
|---|---|
| Lav geometry (partner at ~20 cm vs listener at ~1 m) | Free ~14 dB advantage **[calculated]**, less in reverberant rooms |
| Adaptive cancellation with a **Bluetooth headset mic** reference | Not workable: the reference must arrive no later than the primary; variable delay and clock drift break standard echo cancellers ([US9997151](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/9997151)) |
| Adaptive cancellation / level gating with a **second lav transmitter on the listener** | Feasible: both channels are sample-aligned in one USB device. Planned approach |
| Level-difference own-voice detection + ducking | Standard hearing-aid technique (own voice when the near mic is ≥2.5 dB louder, [US7853031](https://patents.google.com/patent/US7853031)) |
| Enrolled own-voice removal model | "Don't Listen to Me" (Interspeech 2026, [arXiv 2606.23332](https://arxiv.org/html/2606.23332)): 2 s enrolment, 2 ms latency, 2.17M params, RTF 0.82 on a desktop core. No code released; would need training and optimisation |
| Signia Own Voice Processing | Detects the mouth-to-mic acoustic path after ~10 s training; mics are local |

## 6. Multi-mic and directional capture

- Phone mics ~14 cm apart: spatial aliasing above ~1.2 kHz, little directivity below ~1 kHz with
  delay-and-sum **[calculated]**. Neural mask + MVDR on two mics gives a real gain over one mic
  ([arXiv 2401.08864](https://arxiv.org/html/2401.08864v1)).
- **iOS** exposes built-in mics as data sources with polar patterns (omni, cardioid, stereo),
  not raw per-capsule channels ([WWDC20](https://developer.apple.com/wwdc20/10226)).
- **Android** can expose raw channels via channel index masks; support varies by phone.
- **Two input devices at once**: not reliable on iOS (the `multiRoute`/`dualRoute` route is
  experimental; one report had the second input at −40 dB,
  [thread](https://developer.apple.com/forums/thread/842699)). On Android it depends on the
  device.
- A lav on the partner generally beats phone-mic beamforming.

## 7. Rejecting other voices

Needs a target cue. Proximity (the lav) is free. Enrolled target-speaker extraction is feasible
in real time: Look Once to Hear ([arXiv 2405.06289](https://arxiv.org/html/2405.06289v3)) uses
~5 s enrolment and ~18 ms end-to-end on an embedded CPU. Generic denoisers keep anything
speech-like.

## 8. Tooling

**Core language.** Rust for DSP is viable; DeepFilterNet's reference implementation is Rust.
`cpal` on iOS only opens the default device, rejects buffers under 256 frames and does not manage
the audio session ([source](https://docs.rs/crate/cpal/latest/source/src/host/coreaudio/ios/mod.rs)),
so device I/O is written natively.

**iOS I/O.** RemoteIO AudioUnit with `.playAndRecord` + `.measurement` +
`.allowBluetoothA2DP` (no HFP option, so playback stays high quality). Always read back
`ioBufferDuration`: an iOS 18 bug silently enlarges buffers when Sound Recognition is on
([thread](https://developer.apple.com/forums/thread/769245)). USB mic in + A2DP out has mixed
reports and must be tested.

**Android I/O.** Oboe/AAudio, exclusive low-latency streams, `VoicePerformance` or `Unprocessed`
input preset, in `MODE_NORMAL` so A2DP stays as media output.

**Neural inference on the audio thread.** For tiny streaming models: CPU, single-threaded, no
allocation. Options: hand-written (RNNoise style), tract (Rust), Apple BNNSGraph (iOS 18+,
designed for real-time audio). ONNX Runtime / LiteRT only on a worker thread. NNAPI is
deprecated.

**UI.** Small native shells (SwiftUI, Jetpack Compose) over the shared core; the UI is a few
pickers, sliders and meters, and native code gives full control of routing.

**Wireless lav kits.** USB Audio Class devices, typically 2 channels at 48 kHz; many have a mode
with each transmitter on its own channel (DJI Mic 3: up to 4,
[FAQ](https://www.dji.com/mic-3/faq)). iOS multi-channel USB input is **[unverified]**.

## 9. Existing products

| Product | Mic | Output | Delay | Own voice | Price |
|---|---|---|---|---|---|
| Apple Live Listen | iPhone mic | AirPods/Beats/MFi only | ~190–300 ms (2017 test); echo still reported | none | free |
| AirPods Conversation Boost / Hearing Aid | earbud mics | AirPods Pro 2/3 | low (in-ear processing) | n/a | AirPods |
| [HeardThat](https://heardthat.ai/reducing-echo) | phone mics; remote mic kit | any | 70 ms app (maker) + up to 200 ms Bluetooth | workarounds only | $9.99/mo, $99.99/yr |
| Google Sound Amplifier | phone mic | wired / Bluetooth | unpublished | none | free, Android only |
| Petralex, Jacoti, Chatable | phone mic | headphones | laggy / dormant / status unknown | none | varies |
| Phonak Roger | dedicated mic | Roger receivers | ~20 ms | n/a | ~$700–1,350 |
| Oticon ConnectClip, ReSound Multi Mic | dedicated mic | same-brand aids | <30 ms likely | n/a | ~$200–500 |

Notes:
- HeardThat 1.22 claims "reduced delay with Bluetooth earbuds and non-MFi hearing aids (requires
  iOS 26.2+)"; mechanism unknown and worth investigating.
- Roger's adaptive gain (raise mic gain as background noise rises) is credited for much of its
  benefit and costs no latency.
- Open source: openMHA (AGPL-3.0, no mobile build), Tympan (MIT), sherpa-onnx (Apache-2.0).
- User complaints, in order: delay/echo, own voice too loud, subscriptions, limited device
  support.

## 10. Hearing-specific processing

| Feature | Latency cost | Notes |
|---|---|---|
| Per-ear frequency shaping | ~1–5 ms | NAL-NL2/NL3 and DSL v5 are licensed; open options are the half-gain rule and NAL-R |
| Wide dynamic range compression | ~1 ms | |
| Output limiter | 0–5 ms | OTC hearing-aid cap is 111 dB SPL ([21 CFR 800.30](https://www.ecfr.gov/current/title-21/chapter-I/subchapter-H/part-800/subpart-B/section-800.30)); an app cannot know real SPL without calibration, so cap conservatively |
| Feedback suppression | small | |
| Noise-adaptive mic gain | ~0 | Roger-style |

## 11. Bonus features

**Captions.** Run beside the audio path, never in it. iOS: SpeechAnalyzer / SpeechTranscriber
(iOS 26+). Cross-platform: sherpa-onnx streaming models (Apache-2.0), Moonshine v2 (English).
Whisper is not natively streaming.

**Speaker labels.** With one mic channel per talker, label by which channel is active: no voice
fingerprinting, so no biometric-data concern. Model-based diarisation (e.g. NVIDIA streaming
Sortformer, CC-BY-4.0, max 4 speakers) is only needed for several voices on one mic.

**Multiple talkers.** Multi-transmitter lav kit into one USB receiver.

**Multiple listeners.** iOS Share Audio, Samsung Dual Audio and Android LE Audio sharing all send
the *same* stream and expose no app API **[unverified]**. Two classic Bluetooth headset mics at
once is not feasible **[unverified]**. Realistic routes: two phones linked over the local
network, or Auracast (Android 16; not iPhone).

## 12. Platform and policy

- **Background audio.** iOS: `UIBackgroundModes: audio`, session started in the foreground.
  Android: foreground service of type `microphone`, started while the app is visible.
- **Regulatory.** In the US a product intended to compensate for impaired hearing is a hearing
  aid; Apple's feature went through FDA De Novo. EU MDR classifies by intended purpose. Avoid
  "hearing aid", "treats/compensates for hearing loss", "prescription", "hearing test"; safer
  wording is "conversation assistant" and "sound personalisation". Get regulatory advice before
  any public launch that mentions hearing loss.
- **Hosting.** GitHub free tier has hosted macOS runners (needed for iOS builds); GitLab's free
  tier does not **[from memory; confirm on pricing pages]**.

## 13. Open questions for the prototype

1. Real mic-to-ear latency for each input/output pair on Luke's hardware, especially the MFi
   hearing aids.
2. Does iOS keep A2DP output while a USB lav is the input?
3. Does the lav receiver deliver two separate channels on iOS?
4. What buffer size does iOS actually grant on each route?
5. What did HeardThat 1.22 change to cut Bluetooth delay on iOS 26.2?
