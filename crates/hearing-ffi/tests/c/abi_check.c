/*
 * Compiled and run by tests/c_abi.rs against include/hearing.h and
 * libhearing_ffi.a. Prints the struct layout the C compiler derives from the
 * header (compared against Rust by the test) and calls every function through
 * the real C toolchain. Exit status 0 = all checks passed.
 */
#include "hearing.h"

#include <math.h>
#include <stddef.h>
#include <stdio.h>
#include <string.h>

#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            fprintf(stderr, "CHECK failed: %s (line %d)\n", #cond, __LINE__); \
            return 1;                                                   \
        }                                                               \
    } while (0)

#define FRAMES 256

int main(void) {
    /* Layout, as "name value" lines. */
    printf("HC_MAX_CHANNELS %d\n", HC_MAX_CHANNELS);
    printf("sizeof_HcLatencyStatus %zu\n", sizeof(HcLatencyStatus));
    printf("sizeof_HcMeters %zu\n", sizeof(HcMeters));
    printf("alignof_HcMeters %zu\n", _Alignof(HcMeters));
    printf("HcMeters.input_peak %zu\n", offsetof(HcMeters, input_peak));
    printf("HcMeters.input_rms %zu\n", offsetof(HcMeters, input_rms));
    printf("HcMeters.output_peak %zu\n", offsetof(HcMeters, output_peak));
    printf("HcMeters.limiter_reduction_db %zu\n", offsetof(HcMeters, limiter_reduction_db));
    printf("HcMeters.frames_processed %zu\n", offsetof(HcMeters, frames_processed));
    printf("HcMeters.passthrough_enabled %zu\n", offsetof(HcMeters, passthrough_enabled));
    printf("HcMeters.feedback_trips %zu\n", offsetof(HcMeters, feedback_trips));
    printf("sizeof_HcLatencyResult %zu\n", sizeof(HcLatencyResult));
    printf("alignof_HcLatencyResult %zu\n", _Alignof(HcLatencyResult));
    printf("HcLatencyResult.status %zu\n", offsetof(HcLatencyResult, status));
    printf("HcLatencyResult.delay_frames %zu\n", offsetof(HcLatencyResult, delay_frames));
    printf("HcLatencyResult.delay_ms %zu\n", offsetof(HcLatencyResult, delay_ms));
    printf("HcLatencyResult.confidence %zu\n", offsetof(HcLatencyResult, confidence));
    printf("HcLatencyResult.recorded_peak %zu\n", offsetof(HcLatencyResult, recorded_peak));
    printf("HC_LATENCY_NO_SIGNAL %d\n", (int)HC_LATENCY_NO_SIGNAL);

    /* NULL tolerance. */
    CHECK(hc_engine_new(48000.0, 0, 2, FRAMES) == NULL);
    hc_engine_free(NULL);
    hc_engine_process(NULL, NULL, NULL, FRAMES);
    hc_set_passthrough_enabled(NULL, true);
    hc_set_input_gain_db(NULL, 0, 0.0f);
    hc_set_input_muted(NULL, 0, true);
    hc_set_master_gain_db(NULL, 0.0f);
    hc_set_limiter_ceiling_db(NULL, 0.0f);
    hc_set_feedback_guard(NULL, true, 12.0f, 250.0f);
    hc_get_meters(NULL, NULL);
    CHECK(!hc_latency_start(NULL, 0, 100.0f, -6.0f));
    hc_latency_cancel(NULL);
    hc_latency_poll(NULL, NULL);

    const char *v = hc_version();
    CHECK(v != NULL && strlen(v) > 0);
    printf("version %s\n", v);

    /* Engine: 2 in, 2 out; loop output ch0 back into input ch1 next call. */
    HcEngine *e = hc_engine_new(48000.0, 2, 2, FRAMES);
    CHECK(e != NULL);
    hc_set_passthrough_enabled(e, true);
    hc_set_input_gain_db(e, 0, 0.0f);
    hc_set_input_muted(e, 0, false);
    hc_set_master_gain_db(e, -20.0f);
    hc_set_limiter_ceiling_db(e, -1.0f);
    hc_set_feedback_guard(e, true, 12.0f, 250.0f);

    float in[FRAMES * 2] = {0};
    HcMeters m;
    memset(&m, 0xff, sizeof m);
    hc_get_meters(e, &m);
    CHECK(m.passthrough_enabled == 1);
    CHECK(m.feedback_trips == 0);
    CHECK(m.frames_processed == 0 && m.output_peak == 0.0f);
    float out[FRAMES * 2] = {0};
    HcLatencyResult r;
    memset(&r, 0xff, sizeof r);
    hc_latency_poll(e, &r);
    CHECK(r.status == HC_LATENCY_IDLE);

    CHECK(hc_latency_start(e, 1, 100.0f, -12.0f));
    for (int block = 0; block < 1000; block++) {
        hc_engine_process(e, in, out, FRAMES);
        for (int f = 0; f < FRAMES; f++) {
            in[f * 2 + 0] = 0.0f;
            in[f * 2 + 1] = out[f * 2 + 0];
        }
        hc_latency_poll(e, &r);
        if (r.status != HC_LATENCY_RUNNING) break;
    }
    printf("latency status %d frames %.3f ms %.3f confidence %.1f\n",
           (int)r.status, r.delay_frames, r.delay_ms, (double)r.confidence);
    CHECK(r.status == HC_LATENCY_DONE);
    CHECK(fabs(r.delay_frames - FRAMES) < 0.05);

    memset(&m, 0xff, sizeof m);
    hc_get_meters(e, &m);
    CHECK(m.frames_processed > 0);
    CHECK(m.output_peak > 0.0f && m.output_peak <= 0.8913f);
    /* The test left passthrough disabled. */
    CHECK(m.passthrough_enabled == 0);
    /* Nothing processed since the previous read: zeros. */
    hc_get_meters(e, &m);
    CHECK(m.output_peak == 0.0f && m.limiter_reduction_db == 0.0f);

    /* Feedback guard: +30 dB of gain on a loop with -10 dB path gain howls;
     * the guard (20 ms hold) switches passthrough off and counts a trip. */
    hc_set_feedback_guard(e, true, 12.0f, 20.0f);
    hc_set_master_gain_db(e, 30.0f);
    hc_set_passthrough_enabled(e, true);
    memset(in, 0, sizeof in);
    for (int block = 0; block < 400; block++) {
        hc_engine_process(e, in, out, FRAMES);
        for (int f = 0; f < FRAMES; f++) {
            in[f * 2 + 0] = 0.316f * out[f * 2 + 0] + ((f * 7919 + block) % 13 - 6) * 1e-4f;
            in[f * 2 + 1] = 0.0f;
        }
    }
    hc_get_meters(e, &m);
    printf("guard trips %u passthrough %u\n", m.feedback_trips, m.passthrough_enabled);
    CHECK(m.feedback_trips == 1);
    CHECK(m.passthrough_enabled == 0);
    for (int i = 0; i < FRAMES * 2; i++) CHECK(out[i] == 0.0f);
    hc_set_master_gain_db(e, -20.0f);

    /* In-place processing (input == output) and NULL input. */
    hc_engine_process(e, out, out, FRAMES);
    hc_engine_process(e, NULL, out, FRAMES);
    for (int i = 0; i < FRAMES * 2; i++) CHECK(out[i] == 0.0f);

    hc_latency_start(e, 0, 50.0f, -6.0f);
    hc_latency_cancel(e);
    hc_latency_poll(e, &r);
    CHECK(r.status == HC_LATENCY_IDLE);

    hc_engine_free(e);
    printf("ok\n");
    return 0;
}
