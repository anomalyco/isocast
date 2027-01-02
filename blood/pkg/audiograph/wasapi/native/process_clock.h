#ifndef BLOOD_WASAPI_PROCESS_CLOCK_H
#define BLOOD_WASAPI_PROCESS_CLOCK_H

#define WIN32_LEAN_AND_MEAN
#ifndef COBJMACROS
#define COBJMACROS
#endif
#include <windows.h>
#include <audioclient.h>
#include <mmdeviceapi.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

/* Shared status codes matching wasapi.c and audiograph.wasapi.live. */
enum {
    WASAPI_STALE = -1,
    WASAPI_DEVICE = -2,
    WASAPI_UNSUPPORTED = -3,
    WASAPI_INVALID = -4,
    WASAPI_CAPACITY = -5,
};

/* Constants matching crates/isocast-platform-windows/src/audio/process_clock.rs
 * and audio.rs. Timestamps use mediatime ticks (141,120,000 / s = 2,940 / frame
 * at 48 kHz) scaled by 2^30 sub-tick units so 0 ppm has zero truncation bias. */
enum {
    PC_SAMPLE_RATE = 48000,
    PC_TICKS_PER_SEC = 141120000,
    PC_TICKS_PER_FRAME = 2940,
    PC_HNS_PER_SEC = 10000000,
    PC_MAX_FRAMES = 48000,
    PC_MAX_PHASE_ERROR = 48,
    PC_MAX_BAD_TS_FRAMES = 48000,
    PC_OLD_HIST_FRAMES = 12000,
    PC_NEW_BUF_CAP_FRAMES = 7200,
    PC_MIN_OVERLAP_FRAMES = 3840,
    PC_SILENT_FALLBACK_FRAMES = 48000 * 3,
    PC_MAX_WAIT_FRAMES = 48000 * 4,
    PC_MAX_LEAD_FRAMES = 1440,
    PC_TEMPLATE_FRAMES = 960,
    PC_COARSE_FRAMES = 128,
    PC_MAX_TIE_CANDIDATES = 64,
    PC_POLL_MS = 100,
    PC_ENDPOINT_SCAN_TICKS = 5,
    PC_MULTIPLE_ENDPOINT_STREAK = 3,
    PC_HISTORY = 128,
    PC_CACHED_DELTAS = 16,
    LB_RING_SLOTS = 64,
    LB_STARTUP_MS = 5000,
    LB_EXIT_GRACE_MS = 250,
};

#define PC_UNIT_SHIFT 30
#define PC_UNIT_PER_TICK (UINT64_C(1) << PC_UNIT_SHIFT)
#define PC_NOMINAL_FRAME_UNITS (UINT64_C(2940) * PC_UNIT_PER_TICK)
#define PC_SPLICE_THRESHOLD_FRAMES 720.0
#define PC_UNREPORTED_WRAP_THRESHOLD_FRAMES 1440.0
#define PC_SPLICE_RETRY_COOLDOWN_FRAMES (UINT64_C(48000) * UINT64_C(5))
#define PC_SILENCE_PEAK 1e-5f
#define PC_MAX_NORM_SAD 0.02f
#define PC_MAX_RATE_PPM 1000e-6
#define PC_MAX_STEP_ANOMALY_SEC 0.0005
#define PC_MIN_SPAN_SEC 2.0
#define PC_PASSIVE_BUFFER_100NS INT64_C(2000000)

__extension__ typedef __int128 pc_i128;
__extension__ typedef unsigned __int128 pc_u128;

/* Shift-based division by PC_UNIT_PER_TICK (truncating toward zero) so MSVC
 * CRT links cleanly without compiler-rt's __divti3. */
static inline pc_i128 pc_units_to_ticks(pc_i128 u) {
    if (u >= 0) return (pc_i128)((pc_u128)u >> PC_UNIT_SHIFT);
    pc_u128 mag = (pc_u128)(-(u + 1)) + 1u;
    return -(pc_i128)(mag >> PC_UNIT_SHIFT);
}

/* Internal helpers provided by wasapi.c. */
HRESULT wasapi_process_client(DWORD pid, bool exclude, IAudioClient **out);
int wasapi_verify_exclude_pid(DWORD pid, HANDLE *out_proc);
bool wasapi_unavailable(HRESULT hr);
WCHAR *wasapi_self_exe_alloc(void);
WCHAR *wasapi_process_image_alloc(DWORD pid);
uint64_t wasapi_query_creation_time(DWORD pid);
uint64_t wasapi_ticks(uint64_t count, uint64_t hz);
bool blood_wasapi_realtime(uint32_t period, uint32_t computation, uint32_t constraint);
void blood_wasapi_revert(void);
uint64_t blood_wasapi_now(void);

/* --- EndpointRateEstimator --- */
typedef struct {
    uint64_t pos;
    uint64_t qpc_100ns;
} PcClockSample;

typedef struct {
    uint64_t clock_freq;
    PcClockSample ring[PC_HISTORY];
    size_t start;
    size_t len;
    double delta;
} PcRateEstimator;

void pc_est_init(PcRateEstimator *e, uint64_t clock_freq, double initial_delta);
double pc_est_observe(PcRateEstimator *e, uint64_t pos, uint64_t qpc_100ns);
uint64_t pc_est_frame_units(const PcRateEstimator *e);

/* --- PacketClock (process_timestamp) --- */
typedef struct {
    bool has_prev;
    uint64_t prev_qpc;
    uint32_t prev_frames;
    pc_i128 residual;
    uint64_t bad_ts_frames;
    uint64_t reanchors;
} PcPacketClock;

/* Returns: 1 = ok (out_qpc_100ns, out_gap, out_reanchored set),
 *          0 = drop initial invalid-timestamp packet,
 *         -1 = fatal (>1 s consecutive invalid/non-advancing QPC or overflow). */
int pc_packet_clock_step(PcPacketClock *c, uint32_t frames, uint64_t qpc_100ns,
                         uint32_t flags, uint64_t *out_qpc_100ns,
                         uint64_t *out_gap, bool *out_reanchored);

/* --- ProcessTimeline --- */
typedef struct {
    bool has_units;
    pc_i128 units;
    uint32_t prev_frames;
    double drift_frames;
    uint64_t frames_since_attempt;
    bool unspliced_warned;
} PcTimeline;

void pc_timeline_init(PcTimeline *tl);
int64_t pc_timeline_packet_time(PcTimeline *tl, int64_t raw_ticks, uint32_t frames,
                                uint64_t gap, uint64_t frame_units);
bool pc_timeline_advance_gap(PcTimeline *tl, uint64_t gap, uint64_t frame_units,
                             int64_t *out_ticks);
bool pc_timeline_should_request_splice(const PcTimeline *tl);
bool pc_timeline_check_unspliced_limit(PcTimeline *tl);
void pc_timeline_mark_attempt(PcTimeline *tl);
void pc_timeline_reset_drift(PcTimeline *tl);
int64_t pc_qpc_tail_diff_frames(bool has_old, uint64_t old_end_100ns,
                                bool has_new, uint64_t new_end_100ns);

/* --- SpliceBuffer --- */
typedef enum {
    PC_SPLICE_NEED_MORE = 0,
    PC_SPLICE_MATCHED = 1,
    PC_SPLICE_FAILED = 2,
} PcSpliceKind;

typedef struct {
    PcSpliceKind kind;
    size_t next_new_frame;
    int64_t lag_frames;
    bool silent;
    float best_norm_sad;
} PcSpliceDecision;

PcSpliceDecision pc_align_splice(const float *old_stereo, size_t old_frames,
                                 const float *new_stereo, size_t new_frames,
                                 int64_t expected_drift_frames,
                                 int64_t qpc_diff_frames,
                                 bool allow_silent, bool at_limit);

typedef struct {
    float *old_ring;
    size_t old_head;
    size_t old_len;
    float *old_flat;
    float *new_ring;
    size_t new_head;
    size_t new_len;
    float *new_flat;
    size_t standby_total_frames;
    size_t skip_frames;
} PcSpliceBuffer;

bool pc_splice_init(PcSpliceBuffer *b);
void pc_splice_free(PcSpliceBuffer *b);
uint64_t pc_splice_absorb_gap(PcSpliceBuffer *b, uint64_t gap);
/* Returns offset in frames of the surviving slice within `stereo` (length `frames`). */
size_t pc_splice_accept_active(PcSpliceBuffer *b, const float *stereo, size_t frames);
void pc_splice_reset_standby(PcSpliceBuffer *b);
void pc_splice_clear_standby_ring(PcSpliceBuffer *b);
void pc_splice_clear_rings_on_gap(PcSpliceBuffer *b);
void pc_splice_commit_failed(PcSpliceBuffer *b, size_t skip_frames);
bool pc_splice_push_standby(PcSpliceBuffer *b, const float *stereo, size_t frames);
PcSpliceDecision pc_splice_try_align(PcSpliceBuffer *b, int64_t expected_drift_frames,
                                     int64_t qpc_diff_frames);
/* Writes up to PC_NEW_BUF_CAP_FRAMES interleaved stereo frames into `extra_out`
 * and returns the number of emitted frames. */
size_t pc_splice_commit_matched(PcSpliceBuffer *b, size_t next_new_frame, float *extra_out);

/* --- EndpointTracker --- */
typedef enum {
    PC_EP_SINGLE = 0,
    PC_EP_MULTIPLE = 1,
} PcDesiredKind;

typedef struct {
    uint32_t multiple_streak;
    bool in_dual_output;
} PcEndpointTracker;

typedef struct {
    bool refused;
    bool should_switch;
    bool use_default;
    bool degraded_entered;
} PcEndpointDecision;

PcEndpointDecision pc_tracker_startup(PcEndpointTracker *t, bool strict_start, PcDesiredKind kind);
PcEndpointDecision pc_tracker_observe(PcEndpointTracker *t, PcDesiredKind kind);

/* --- Isolated process-loopback helper (ISAP v2) --- */
typedef struct LbHelper LbHelper;

typedef struct {
    uint32_t frames;
    uint32_t flags;
    uint64_t qpc_100ns;
    uint64_t non_finite;
} LbPacket;

/* Spawns this executable with `--process-loopback` inside a kill-on-close Job
 * Object. Returns 0 on success or a WASAPI_* negative error code. */
int lb_helper_spawn(DWORD target_pid, bool exclude, HANDLE stop_ev,
                    HANDLE extra_stop_ev, LbHelper **out);
HANDLE lb_helper_event(const LbHelper *h);
/* Returns: 1 = packet popped (copies interleaved stereo f32 into dst, which
 *          must hold at least PC_MAX_FRAMES * 2 floats), 0 = empty,
 *         -1 = EOF or error (sets *out_rc to WASAPI_DEVICE / WASAPI_UNSUPPORTED). */
int lb_helper_pop(LbHelper *h, LbPacket *pkt, float *dst, uint64_t *out_dropped, int *out_rc);
void lb_helper_close(LbHelper *h, bool graceful);
uint32_t lb_helper_protocol_test(void);

/* --- Background endpoint clock monitor + standby helper opener --- */
typedef struct PcMonitor PcMonitor;

/* Returns 0 on success, or WASAPI_* error (e.g. WASAPI_UNSUPPORTED when
 * strict_start is true and the target app actively renders to 2+ endpoints). */
int pc_monitor_start(DWORD root_pid, const WCHAR *identity, bool exclude,
                     bool can_splice, bool strict_start, HANDLE stream_stop,
                     HANDLE data_wake, PcMonitor **out);
uint64_t pc_monitor_frame_units(const PcMonitor *m);
bool pc_monitor_request_standby(PcMonitor *m);
/* Returns true if a standby attempt finished; *out is non-NULL on success. */
bool pc_monitor_poll_standby(PcMonitor *m, LbHelper **out);
void pc_monitor_retire(PcMonitor *m, LbHelper *h);
void pc_monitor_stop(PcMonitor *m);

/* Exported FFI entry points. */
void blood_wasapi_enable_helper(void);
uint8_t blood_wasapi_run_helper(void);
uint32_t blood_wasapi_clock_test(void);

#endif /* BLOOD_WASAPI_PROCESS_CLOCK_H */
