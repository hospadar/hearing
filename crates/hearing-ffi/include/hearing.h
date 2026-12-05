/*
 * hearing.h — C interface to the Rust audio core (hearing-core).
 *
 * This header is the contract between the Rust core and the platform shells
 * (iOS RemoteIO, later Android Oboe). It is hand-maintained and is the source
 * of truth: the Rust `extern "C"` functions in crates/hearing-ffi must match it.
 *
 * Threading rules
 *   - hc_engine_process() is the ONLY function called on the real-time audio
 *     thread. It never allocates, locks, logs or makes system calls.
 *   - Every other function is called from a non-real-time thread (UI/control).
 *     Setters are wait-free (atomics) and safe to call while audio is running.
 *   - hc_engine_new / hc_engine_free must not race with any other call.
 *
 * Audio format: interleaved 32-bit float, nominal range [-1.0, 1.0].
 */
#ifndef HEARING_H
#define HEARING_H

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Maximum channels supported on either side. */
#define HC_MAX_CHANNELS 8

typedef struct HcEngine HcEngine;

/* ---- lifecycle ---------------------------------------------------------- */

/*
 * Create an engine. All memory the audio thread will ever need is allocated here.
 *   sample_rate   Hz, e.g. 48000
 *   in_channels   1..HC_MAX_CHANNELS  (interleaved input channel count)
 *   out_channels  1..HC_MAX_CHANNELS  (interleaved output channel count)
 *   max_frames    largest frame count a single hc_engine_process call may pass
 * Returns NULL on invalid arguments.
 *
 * Initial state: passthrough DISABLED (output is silence), all input gains 0 dB,
 * no channel muted, master gain -20 dB, limiter ceiling -1 dBFS.
 */
HcEngine *hc_engine_new(double sample_rate,
                        uint32_t in_channels,
                        uint32_t out_channels,
                        uint32_t max_frames);

void hc_engine_free(HcEngine *engine);

/* ---- real-time ---------------------------------------------------------- */

/*
 * Process one block. `input` holds frames * in_channels samples, `output`
 * receives frames * out_channels samples. `input` may be NULL (treated as
 * silence). If frames > max_frames the output is filled with silence.
 *
 * Signal path: per-input-channel gain/mute -> sum of unmuted channels to mono
 * -> master gain -> limiter -> the same mono signal written to every output
 * channel. While a latency test is running the passthrough is replaced by the
 * test signal (see below).
 */
void hc_engine_process(HcEngine *engine,
                       const float *input,
                       float *output,
                       uint32_t frames);

/* ---- controls (wait-free) ----------------------------------------------- */

void hc_set_passthrough_enabled(HcEngine *engine, bool enabled);
void hc_set_input_gain_db(HcEngine *engine, uint32_t channel, float gain_db);   /* clamped to [-60, +30] */
void hc_set_input_muted(HcEngine *engine, uint32_t channel, bool muted);
void hc_set_master_gain_db(HcEngine *engine, float gain_db);                    /* clamped to [-60, +30] */
void hc_set_limiter_ceiling_db(HcEngine *engine, float ceiling_dbfs);           /* clamped to [-40, 0]  */

/* ---- meters ------------------------------------------------------------- */

typedef struct HcMeters {
    /* Linear peak and RMS per input channel since the previous hc_get_meters call. */
    float input_peak[HC_MAX_CHANNELS];
    float input_rms[HC_MAX_CHANNELS];
    /* Linear peak of the (mono) output after the limiter, since the previous call. */
    float output_peak;
    /* Largest limiter gain reduction since the previous call, in dB (>= 0). */
    float limiter_reduction_db;
    /* Total frames processed since the engine was created. */
    uint64_t frames_processed;
} HcMeters;

/* Reads and resets the "since previous call" accumulators. Single reader only. */
void hc_get_meters(HcEngine *engine, HcMeters *out);

/* ---- latency test -------------------------------------------------------
 *
 * Measures round-trip delay from output to input acoustically: the engine
 * plays a short test signal (a swept sine "chirp") on all output channels and
 * records one input channel; the recording is then cross-correlated with the
 * test signal. Holding the earbud against the microphone measures the true
 * mic-to-ear path including every wireless link.
 *
 * Flow: hc_latency_start() -> audio thread plays + records -> control thread
 * calls hc_latency_poll() periodically. The cross-correlation runs inside
 * hc_latency_poll() on the calling (non-real-time) thread, never on the audio
 * thread.
 */

typedef enum HcLatencyStatus {
    HC_LATENCY_IDLE = 0,      /* no test has been started                     */
    HC_LATENCY_RUNNING = 1,   /* playing / recording                          */
    HC_LATENCY_DONE = 2,      /* result fields are valid                      */
    HC_LATENCY_NO_SIGNAL = 3  /* finished, but the test signal was not found  */
} HcLatencyStatus;

typedef struct HcLatencyResult {
    HcLatencyStatus status;
    /* Round-trip delay: frames between a sample being handed to `output` and
     * the same sound appearing in `input`. */
    double delay_frames;
    double delay_ms;
    /* Detection quality: correlation peak divided by the RMS of the rest of
     * the correlation. Values below ~8 should be treated as unreliable. */
    float confidence;
    /* Linear peak level of the recorded input during the test. */
    float recorded_peak;
} HcLatencyResult;

/*
 * Start a test.
 *   input_channel   which input channel to record (0-based)
 *   max_delay_ms    longest delay to search for, clamped to [50, 2000]
 *   level_dbfs      peak level of the test signal, clamped to [-60, -6]
 * Returns false if a test is already running or arguments are invalid.
 * Passthrough is suppressed for the duration of the test and restored after.
 */
bool hc_latency_start(HcEngine *engine,
                      uint32_t input_channel,
                      float max_delay_ms,
                      float level_dbfs);

/* Abort a running test; status returns to HC_LATENCY_IDLE. */
void hc_latency_cancel(HcEngine *engine);

/* Poll for the result. Cheap while RUNNING; performs the analysis once when
 * recording completes. Not real-time safe. */
void hc_latency_poll(HcEngine *engine, HcLatencyResult *out);

/* ---- info --------------------------------------------------------------- */

/* Static, NUL-terminated version string of the core, e.g. "0.1.0". */
const char *hc_version(void);

#ifdef __cplusplus
}
#endif

#endif /* HEARING_H */
