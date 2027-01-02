#include "process_clock.h"
#include <audiopolicy.h>
#include <tlhelp32.h>
#include <float.h>
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

static const GUID pc_enum_clsid = {0xbcde0395,0xe52f,0x467c,{0x8e,0x3d,0xc4,0x57,0x92,0x91,0x69,0x2e}};
static const GUID pc_enum_iid = {0xa95664d2,0x9614,0x4f35,{0xa7,0x46,0xde,0x8d,0xb6,0x36,0x17,0xe6}};
static const GUID pc_client_iid = {0x1cb9ad4c,0xdbfa,0x4c32,{0xb1,0x78,0xc2,0xf5,0x68,0xa7,0x03,0xb2}};
static const GUID pc_capture_iid = {0xc8adbd64,0xe71e,0x48a0,{0xa4,0xde,0x18,0x5c,0x39,0x5c,0xd3,0x17}};
static const GUID pc_smgr2_iid = {0x77aa99a0,0x1bd6,0x484f,{0x8b,0xc7,0x2c,0x65,0x4c,0x9a,0x9b,0x6f}};
static const GUID pc_sctrl2_iid = {0xbfb7ff88,0x7239,0x4fc9,{0x8f,0xa2,0x07,0xc9,0x50,0xbe,0x9c,0x6d}};

static double clamp_d(double x, double lo, double hi) {
    if (!(x == x)) return 0.0;
    return x < lo ? lo : (x > hi ? hi : x);
}

static int64_t sat_add_i64(int64_t a, int64_t b) {
    pc_i128 s = (pc_i128)a + (pc_i128)b;
    if (s > (pc_i128)INT64_MAX) return INT64_MAX;
    if (s < (pc_i128)INT64_MIN) return INT64_MIN;
    return (int64_t)s;
}

static int64_t sat_sub_i64(int64_t a, int64_t b) {
    pc_i128 s = (pc_i128)a - (pc_i128)b;
    if (s > (pc_i128)INT64_MAX) return INT64_MAX;
    if (s < (pc_i128)INT64_MIN) return INT64_MIN;
    return (int64_t)s;
}

static uint64_t abs_diff_i64(int64_t a, int64_t b) {
    pc_i128 d = (pc_i128)a - (pc_i128)b;
    if (d < 0) d = -d;
    return (uint64_t)d;
}

static int64_t clamp_i64(int64_t x, int64_t lo, int64_t hi) {
    return x < lo ? lo : (x > hi ? hi : x);
}

static int64_t clamp_i128_to_i64(pc_i128 x) {
    if (x > (pc_i128)INT64_MAX) return INT64_MAX;
    if (x < (pc_i128)INT64_MIN) return INT64_MIN;
    return (int64_t)x;
}

/* --- EndpointRateEstimator --- */

void pc_est_init(PcRateEstimator *e, uint64_t clock_freq, double initial_delta) {
    memset(e, 0, sizeof *e);
    e->clock_freq = clock_freq;
    e->delta = clamp_d(initial_delta, -PC_MAX_RATE_PPM, PC_MAX_RATE_PPM);
}

uint64_t pc_est_frame_units(const PcRateEstimator *e) {
    double v = (double)PC_NOMINAL_FRAME_UNITS * (1.0 + e->delta);
    return (uint64_t)llround(v);
}

static void pc_est_push(PcRateEstimator *e, PcClockSample s) {
    if (e->len < PC_HISTORY) {
        e->ring[(e->start + e->len) % PC_HISTORY] = s;
        e->len += 1;
    } else {
        e->ring[e->start] = s;
        e->start = (e->start + 1) % PC_HISTORY;
    }
}

double pc_est_observe(PcRateEstimator *e, uint64_t pos, uint64_t qpc_100ns) {
    if (e->clock_freq == 0 || qpc_100ns == 0) return e->delta;
    if (e->len > 0) {
        PcClockSample prev = e->ring[(e->start + e->len - 1) % PC_HISTORY];
        if (qpc_100ns <= prev.qpc_100ns || pos < prev.pos) {
            e->start = 0;
            e->len = 0;
        } else if (pos == prev.pos) {
            if (qpc_100ns - prev.qpc_100ns > 20000u) {
                e->start = 0;
                e->len = 0;
            }
            return e->delta;
        } else {
            double dt_audio = (double)(pos - prev.pos) / (double)e->clock_freq;
            double dt_qpc = (double)(qpc_100ns - prev.qpc_100ns) * 1e-7;
            if (fabs(dt_qpc - dt_audio) > PC_MAX_STEP_ANOMALY_SEC || dt_qpc > 1.0) {
                e->ring[0] = (PcClockSample){ pos, qpc_100ns };
                e->start = 0;
                e->len = 1;
                return e->delta;
            }
        }
    }
    pc_est_push(e, (PcClockSample){ pos, qpc_100ns });
    if (e->len >= 5) {
        PcClockSample base = e->ring[e->start];
        double span_audio = (double)(pos - base.pos) / (double)e->clock_freq;
        if (span_audio >= PC_MIN_SPAN_SEC) {
            double n = (double)e->len;
            double sum_x = 0.0, sum_y = 0.0;
            for (size_t i = 0; i < e->len; ++i) {
                PcClockSample s = e->ring[(e->start + i) % PC_HISTORY];
                double x = (double)(s.pos - base.pos) / (double)e->clock_freq;
                double q = (double)(s.qpc_100ns - base.qpc_100ns) * 1e-7;
                sum_x += x;
                sum_y += q - x;
            }
            double mean_x = sum_x / n;
            double mean_y = sum_y / n;
            double sxx = 0.0, sxy = 0.0;
            for (size_t i = 0; i < e->len; ++i) {
                PcClockSample s = e->ring[(e->start + i) % PC_HISTORY];
                double x = (double)(s.pos - base.pos) / (double)e->clock_freq;
                double y = (double)(s.qpc_100ns - base.qpc_100ns) * 1e-7 - x;
                double dx = x - mean_x;
                sxx += dx * dx;
                sxy += dx * (y - mean_y);
            }
            if (sxx > 1e-12) {
                e->delta = clamp_d(sxy / sxx, -PC_MAX_RATE_PPM, PC_MAX_RATE_PPM);
            }
        }
    }
    return e->delta;
}

/* --- PacketClock (process_timestamp) --- */

/* Unsigned 128-by-64 division without compiler-rt __udivti3/__divti3. */
static pc_u128 udiv128_u64(pc_u128 n, uint64_t d) {
    uint64_t hi = (uint64_t)(n >> 64);
    uint64_t lo = (uint64_t)n;
    if (hi == 0) return (pc_u128)(lo / d);
    uint64_t qhi = hi / d;
    uint64_t rem = hi % d;
    uint64_t qlo = 0;
    for (int i = 63; i >= 0; --i) {
        bool carry = (rem >> 63) != 0;
        rem = (rem << 1) | ((lo >> i) & 1u);
        if (carry || rem >= d) {
            rem -= d;
            qlo |= (UINT64_C(1) << i);
        }
    }
    return ((pc_u128)qhi << 64) | (pc_u128)qlo;
}

static pc_i128 round_scaled_frames(pc_i128 num) {
    const uint64_t den = (uint64_t)PC_HNS_PER_SEC;
    if (num >= 0) return (pc_i128)udiv128_u64((pc_u128)num + den / 2u, den);
    pc_u128 mag = (pc_u128)(-(num + 1)) + 1u;
    return -(pc_i128)udiv128_u64(mag + den / 2u, den);
}

int pc_packet_clock_step(PcPacketClock *c, uint32_t frames, uint64_t qpc_100ns,
                         uint32_t flags, uint64_t *out_qpc_100ns,
                         uint64_t *out_gap, bool *out_reanchored) {
    *out_qpc_100ns = 0;
    *out_gap = 0;
    *out_reanchored = false;
    bool flagged = (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) != 0;
    bool invalid = qpc_100ns == 0 || (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR) != 0;
    bool non_advancing = !invalid && c->has_prev && qpc_100ns <= c->prev_qpc;
    if (invalid || non_advancing) {
        c->bad_ts_frames += frames;
        if (c->bad_ts_frames > PC_MAX_BAD_TS_FRAMES) return -1;
        if (!c->has_prev) return 0;
        uint64_t step_hns = ((uint64_t)c->prev_frames * (uint64_t)PC_HNS_PER_SEC + PC_SAMPLE_RATE / 2) / PC_SAMPLE_RATE;
        if (step_hns == 0) step_hns = 1;
        if (UINT64_MAX - c->prev_qpc < step_hns) return -1;
        uint64_t eff = c->prev_qpc + step_hns;
        if (eff > (uint64_t)(INT64_MAX / 100)) return -1;
        if (flagged) {
            c->reanchors += 1;
            c->residual = 0;
            *out_reanchored = true;
        }
        c->prev_qpc = eff;
        c->prev_frames = frames;
        *out_qpc_100ns = eff;
        return 1;
    }
    c->bad_ts_frames = 0;
    if (qpc_100ns > (uint64_t)(INT64_MAX / 100)) return -1;
    uint64_t gap = 0;
    if (c->has_prev) {
        uint64_t dt = qpc_100ns - c->prev_qpc;
        pc_i128 step = (pc_i128)dt * (pc_i128)PC_SAMPLE_RATE -
                       (pc_i128)c->prev_frames * (pc_i128)PC_HNS_PER_SEC;
        pc_i128 residual = c->residual + step;
        pc_i128 delta = round_scaled_frames(residual);
        pc_i128 limit = (pc_i128)PC_MAX_PHASE_ERROR;
        if (delta < -limit) {
            c->reanchors += 1;
            c->residual = 0;
            *out_reanchored = true;
        } else if (delta > limit || (flagged && delta > 2)) {
            c->residual = residual - delta * (pc_i128)PC_HNS_PER_SEC;
            if (delta > (pc_i128)UINT64_MAX) return -1;
            gap = (uint64_t)delta;
        } else if (flagged && delta >= 0 && delta <= 2) {
            c->reanchors += 1;
            c->residual = 0;
            *out_reanchored = true;
        } else {
            c->residual = residual;
        }
    }
    c->has_prev = true;
    c->prev_qpc = qpc_100ns;
    c->prev_frames = frames;
    *out_qpc_100ns = qpc_100ns;
    *out_gap = gap;
    return 1;
}

/* --- ProcessTimeline --- */

void pc_timeline_init(PcTimeline *tl) {
    memset(tl, 0, sizeof *tl);
    tl->frames_since_attempt = PC_SPLICE_RETRY_COOLDOWN_FRAMES;
}

int64_t pc_timeline_packet_time(PcTimeline *tl, int64_t raw_ticks, uint32_t frames,
                                uint64_t gap, uint64_t frame_units) {
    pc_i128 current;
    if (!tl->has_units) {
        current = (pc_i128)raw_ticks * (pc_i128)PC_UNIT_PER_TICK;
        tl->units = current;
        tl->has_units = true;
    } else {
        /* `gap` is measured in QPC time, so advance it at the nominal rate. */
        current = tl->units +
                  (pc_i128)tl->prev_frames * (pc_i128)frame_units +
                  (pc_i128)gap * (pc_i128)PC_NOMINAL_FRAME_UNITS;
        tl->units = current;
    }
    tl->prev_frames = frames;
    double ratio_minus_one = ((double)frame_units / (double)PC_NOMINAL_FRAME_UNITS) - 1.0;
    /* Omit QPC-measured gaps from drift_frames so idle pauses do not trip wrap limit. */
    tl->drift_frames += (double)frames * ratio_minus_one;
    uint64_t add = (uint64_t)frames;
    add = (UINT64_MAX - add < gap) ? UINT64_MAX : (add + gap);
    tl->frames_since_attempt = (UINT64_MAX - tl->frames_since_attempt < add)
        ? UINT64_MAX : (tl->frames_since_attempt + add);
    return clamp_i128_to_i64(pc_units_to_ticks(current));
}

bool pc_timeline_advance_gap(PcTimeline *tl, uint64_t gap, uint64_t frame_units,
                             int64_t *out_ticks) {
    if (!tl->has_units) return false;
    pc_i128 next = tl->units +
                   (pc_i128)tl->prev_frames * (pc_i128)frame_units +
                   (pc_i128)gap * (pc_i128)PC_NOMINAL_FRAME_UNITS;
    tl->units = next;
    tl->prev_frames = 0;
    if (out_ticks) *out_ticks = clamp_i128_to_i64(pc_units_to_ticks(next));
    return true;
}

bool pc_timeline_should_request_splice(const PcTimeline *tl) {
    return fabs(tl->drift_frames) >= PC_SPLICE_THRESHOLD_FRAMES &&
           tl->frames_since_attempt >= PC_SPLICE_RETRY_COOLDOWN_FRAMES;
}

bool pc_timeline_check_unspliced_limit(PcTimeline *tl) {
    if (!tl->unspliced_warned && fabs(tl->drift_frames) >= PC_UNREPORTED_WRAP_THRESHOLD_FRAMES) {
        tl->unspliced_warned = true;
        return true;
    }
    return false;
}

void pc_timeline_mark_attempt(PcTimeline *tl) {
    tl->frames_since_attempt = 0;
}

void pc_timeline_reset_drift(PcTimeline *tl) {
    tl->drift_frames = 0.0;
    tl->frames_since_attempt = 0;
    tl->unspliced_warned = false;
}

int64_t pc_qpc_tail_diff_frames(bool has_old, uint64_t old_end_100ns,
                                bool has_new, uint64_t new_end_100ns) {
    if (!has_old || !has_new) return 0;
    pc_i128 diff_hns = (pc_i128)new_end_100ns - (pc_i128)old_end_100ns;
    return clamp_i128_to_i64(round_scaled_frames(diff_hns * (pc_i128)PC_SAMPLE_RATE));
}

/* --- Splice alignment & SpliceBuffer --- */

static float max_abs_f32(const float *s, size_t n) {
    float a0 = 0.0f, a1 = 0.0f, a2 = 0.0f, a3 = 0.0f;
    size_t i = 0;
    for (; i + 4 <= n; i += 4) {
        float v0 = fabsf(s[i]), v1 = fabsf(s[i + 1]), v2 = fabsf(s[i + 2]), v3 = fabsf(s[i + 3]);
        if (v0 > a0) a0 = v0;
        if (v1 > a1) a1 = v1;
        if (v2 > a2) a2 = v2;
        if (v3 > a3) a3 = v3;
    }
    float out = a0 > a1 ? a0 : a1;
    if (a2 > out) out = a2;
    if (a3 > out) out = a3;
    for (; i < n; ++i) {
        float v = fabsf(s[i]);
        if (v > out) out = v;
    }
    return out;
}

static bool is_flat_stereo(const float *s, size_t frames, float tol) {
    if (frames == 0) return true;
    float l0 = s[0], r0 = s[1];
    for (size_t i = 1; i < frames; ++i) {
        if (fabsf(s[i * 2] - l0) > tol || fabsf(s[i * 2 + 1] - r0) > tol) return false;
    }
    return true;
}

static float sad_bounded(const float *a, const float *b, size_t n, float limit) {
    float s0 = 0.0f, s1 = 0.0f, s2 = 0.0f, s3 = 0.0f;
    size_t i = 0;
    for (; i + 32 <= n; i += 32) {
        for (size_t j = 0; j < 32; j += 4) {
            s0 += fabsf(a[i + j] - b[i + j]);
            s1 += fabsf(a[i + j + 1] - b[i + j + 1]);
            s2 += fabsf(a[i + j + 2] - b[i + j + 2]);
            s3 += fabsf(a[i + j + 3] - b[i + j + 3]);
        }
        float sum = (s0 + s1) + (s2 + s3);
        if (sum > limit) return sum;
    }
    for (; i + 4 <= n; i += 4) {
        s0 += fabsf(a[i] - b[i]);
        s1 += fabsf(a[i + 1] - b[i + 1]);
        s2 += fabsf(a[i + 2] - b[i + 2]);
        s3 += fabsf(a[i + 3] - b[i + 3]);
    }
    float sum = (s0 + s1) + (s2 + s3);
    for (; i < n; ++i) sum += fabsf(a[i] - b[i]);
    return sum;
}

static float overlap_mean_sad(const float *old_s, size_t m_o,
                              const float *new_s, size_t m_n,
                              ptrdiff_t shift, float max_mean) {
    ptrdiff_t mo = (ptrdiff_t)m_o;
    ptrdiff_t mn = (ptrdiff_t)m_n;
    ptrdiff_t nb = -shift > 0 ? -shift : 0;
    ptrdiff_t ne = (mo - shift) < mn ? (mo - shift) : mn;
    if (ne <= nb) return FLT_MAX;
    size_t count = (size_t)(ne - nb);
    size_t ob = (size_t)(nb + shift);
    float denom = (float)(count * 2u);
    float limit = isfinite(max_mean) ? (max_mean * denom) : INFINITY;
    return sad_bounded(old_s + ob * 2u, new_s + (size_t)nb * 2u, count * 2u, limit) / denom;
}

static PcSpliceDecision splice_need_or_fail(bool at_limit, float sad) {
    PcSpliceDecision d = {0};
    d.kind = at_limit ? PC_SPLICE_FAILED : PC_SPLICE_NEED_MORE;
    d.best_norm_sad = sad;
    return d;
}

PcSpliceDecision pc_align_splice(const float *old_stereo, size_t m_o,
                                 const float *new_stereo, size_t m_n,
                                 int64_t expected_drift_frames,
                                 int64_t qpc_diff_frames,
                                 bool allow_silent, bool at_limit) {
    if (m_n < PC_MIN_OVERLAP_FRAMES || m_o < m_n + PC_TEMPLATE_FRAMES) {
        return splice_need_or_fail(at_limit, 1.0f);
    }
    int64_t k_exp = sat_add_i64(
        sat_sub_i64(sat_sub_i64((int64_t)m_o, (int64_t)m_n), expected_drift_frames),
        qpc_diff_frames);
    float max_new = max_abs_f32(new_stereo, m_n * 2u);
    size_t tail_need = m_n + PC_MAX_LEAD_FRAMES;
    size_t tail_start = m_o > tail_need ? (m_o - tail_need) : 0;
    float max_old_tail = max_abs_f32(old_stereo + tail_start * 2u, (m_o - tail_start) * 2u);

    if (max_new <= PC_SILENCE_PEAK && max_old_tail <= PC_SILENCE_PEAK) {
        if (!allow_silent && !at_limit) return splice_need_or_fail(false, 0.0f);
        size_t k = (size_t)clamp_i64(k_exp, 0, (int64_t)(m_o - 1));
        size_t next_new = m_o - k;
        return (PcSpliceDecision){
            .kind = PC_SPLICE_MATCHED,
            .next_new_frame = next_new,
            .lag_frames = (int64_t)next_new - (int64_t)m_n,
            .silent = true,
            .best_norm_sad = 0.0f,
        };
    }
    float max_old_head = max_abs_f32(old_stereo, tail_start * 2u);
    if ((max_old_tail > max_old_head ? max_old_tail : max_old_head) <= PC_SILENCE_PEAK) {
        return splice_need_or_fail(at_limit, 1.0f);
    }

    size_t usable_new = m_n > PC_MAX_LEAD_FRAMES ? (m_n - PC_MAX_LEAD_FRAMES) : 0;
    if (usable_new < PC_TEMPLATE_FRAMES) return splice_need_or_fail(false, 1.0f);

    size_t best_t_off = 0;
    float best_l1 = 0.0f;
    size_t off = 0;
    while (off + PC_TEMPLATE_FRAMES <= usable_new) {
        float l1 = 0.0f;
        const float *p = new_stereo + off * 2u;
        for (size_t i = 0; i < PC_TEMPLATE_FRAMES * 2u; ++i) l1 += fabsf(p[i]);
        if (l1 > best_l1) { best_l1 = l1; best_t_off = off; }
        if (off + PC_TEMPLATE_FRAMES == usable_new) break;
        size_t next_off = off + 64u;
        off = next_off < (usable_new - PC_TEMPLATE_FRAMES) ? next_off : (usable_new - PC_TEMPLATE_FRAMES);
    }

    float min_template_l1 = (float)(PC_TEMPLATE_FRAMES * 2u) * PC_SILENCE_PEAK;
    if (best_l1 <= min_template_l1) return splice_need_or_fail(at_limit, 1.0f);

    const float *tmpl = new_stereo + best_t_off * 2u;
    size_t coarse_off = 0;
    float best_diff = -1.0f;
    for (size_t c_off = 0; c_off + PC_COARSE_FRAMES <= PC_TEMPLATE_FRAMES; c_off += 32u) {
        const float *sub = tmpl + c_off * 2u;
        float diff = 0.0f;
        for (size_t i = 2; i < PC_COARSE_FRAMES * 2u; ++i) diff += fabsf(sub[i] - sub[i - 2]);
        if (diff > best_diff) { best_diff = diff; coarse_off = c_off; }
    }
    const float *coarse = tmpl + coarse_off * 2u;
    size_t max_k = m_o - PC_TEMPLATE_FRAMES;

    int64_t k_target = sat_add_i64(k_exp, (int64_t)best_t_off);
    float tie_tol = best_l1 * 1e-5f + 1e-7f;
    float match_cap = best_l1 * PC_MAX_NORM_SAD + tie_tol;
    bool flat_template = best_diff <= best_l1 * 1e-6f;
    if (flat_template) {
        float dc_tol = (best_l1 / (float)(PC_TEMPLATE_FRAMES * 2u)) * 1e-5f + 1e-7f;
        if (is_flat_stereo(old_stereo, m_o, dc_tol) && is_flat_stereo(new_stereo, m_n, dc_tol)) {
            size_t k = (size_t)clamp_i64(k_target, 0, (int64_t)max_k);
            float norm_sad = sad_bounded(old_stereo + k * 2u, tmpl, PC_TEMPLATE_FRAMES * 2u, INFINITY) / best_l1;
            if (norm_sad > PC_MAX_NORM_SAD) return splice_need_or_fail(at_limit, norm_sad);
            size_t next_new = m_o + best_t_off - k;
            return (PcSpliceDecision){
                .kind = PC_SPLICE_MATCHED,
                .next_new_frame = next_new,
                .lag_frames = (int64_t)next_new - (int64_t)m_n,
                .silent = false,
                .best_norm_sad = norm_sad,
            };
        }
    }

    float coarse_min = FLT_MAX;
    size_t best_k = 0;
    for (size_t k = 0; k <= max_k; ++k) {
        float limit = at_limit ? coarse_min : (coarse_min < match_cap ? coarse_min : match_cap);
        float sad = sad_bounded(old_stereo + (k + coarse_off) * 2u, coarse, PC_COARSE_FRAMES * 2u, limit);
        if (sad < coarse_min) { coarse_min = sad; best_k = k; }
    }
    if (!at_limit && coarse_min > match_cap) return splice_need_or_fail(false, coarse_min / best_l1);

    float gate_floor = best_l1 * ((float)PC_COARSE_FRAMES / (float)PC_TEMPLATE_FRAMES) * PC_MAX_NORM_SAD;
    float coarse_gate = coarse_min * 4.0f;
    if (gate_floor > coarse_gate) coarse_gate = gate_floor;
    if (!at_limit && match_cap < coarse_gate) coarse_gate = match_cap;

    float full_min = FLT_MAX;
    size_t ties[PC_MAX_TIE_CANDIDATES];
    size_t tie_start = 0, tie_len = 0;
    for (size_t k = 0; k <= max_k; ++k) {
        if (sad_bounded(old_stereo + (k + coarse_off) * 2u, coarse, PC_COARSE_FRAMES * 2u, coarse_gate) > coarse_gate)
            continue;
        float cutoff = full_min + tie_tol;
        if (!at_limit && match_cap < cutoff) cutoff = match_cap;
        float sad = sad_bounded(old_stereo + k * 2u, tmpl, PC_TEMPLATE_FRAMES * 2u, cutoff);
        if (sad > cutoff) continue;
        if (sad + tie_tol < full_min) {
            full_min = sad;
            best_k = k;
            tie_start = 0;
            if (sad <= match_cap) { ties[0] = k; tie_len = 1; } else { tie_len = 0; }
        } else if (fabsf(sad - full_min) <= tie_tol) {
            if (sad < full_min) full_min = sad;
            if (sad <= match_cap) {
                if (flat_template) {
                    if (abs_diff_i64((int64_t)k, k_target) < abs_diff_i64((int64_t)best_k, k_target))
                        best_k = k;
                } else if (tie_len < PC_MAX_TIE_CANDIDATES) {
                    ties[(tie_start + tie_len) % PC_MAX_TIE_CANDIDATES] = k;
                    tie_len += 1;
                } else if (abs_diff_i64((int64_t)k, k_target) <
                           abs_diff_i64((int64_t)ties[tie_start], k_target)) {
                    ties[tie_start] = k;
                    tie_start = (tie_start + 1) % PC_MAX_TIE_CANDIDATES;
                }
            }
        }
    }

    float norm_sad = full_min / best_l1;
    if (norm_sad > PC_MAX_NORM_SAD) return splice_need_or_fail(at_limit, norm_sad);

    if (!flat_template && tie_len > 0) {
        if (tie_len == 1) {
            best_k = ties[tie_start];
        } else {
            const float ov_tol = 1e-6f;
            float best_ov = INFINITY;
            for (size_t i = 0; i < tie_len; ++i) {
                size_t k = ties[(tie_start + i) % PC_MAX_TIE_CANDIDATES];
                float max_mean = isfinite(best_ov) ? (best_ov + ov_tol) : INFINITY;
                float cand_ov = overlap_mean_sad(old_stereo, m_o, new_stereo, m_n,
                                                 (ptrdiff_t)k - (ptrdiff_t)best_t_off, max_mean);
                if (cand_ov + ov_tol < best_ov ||
                    (fabsf(cand_ov - best_ov) <= ov_tol &&
                     abs_diff_i64((int64_t)k, k_target) < abs_diff_i64((int64_t)best_k, k_target))) {
                    best_ov = cand_ov;
                    best_k = k;
                }
            }
        }
    }

    size_t next_new = m_o + best_t_off - best_k;
    return (PcSpliceDecision){
        .kind = PC_SPLICE_MATCHED,
        .next_new_frame = next_new,
        .lag_frames = (int64_t)next_new - (int64_t)m_n,
        .silent = false,
        .best_norm_sad = norm_sad,
    };
}

bool pc_splice_init(PcSpliceBuffer *b) {
    memset(b, 0, sizeof *b);
    b->old_ring = calloc(PC_OLD_HIST_FRAMES * 2u, sizeof(float));
    b->old_flat = calloc(PC_OLD_HIST_FRAMES * 2u, sizeof(float));
    b->new_ring = calloc(PC_NEW_BUF_CAP_FRAMES * 2u, sizeof(float));
    b->new_flat = calloc(PC_NEW_BUF_CAP_FRAMES * 2u, sizeof(float));
    if (!b->old_ring || !b->old_flat || !b->new_ring || !b->new_flat) {
        pc_splice_free(b);
        return false;
    }
    return true;
}

void pc_splice_free(PcSpliceBuffer *b) {
    free(b->old_ring);
    free(b->old_flat);
    free(b->new_ring);
    free(b->new_flat);
    memset(b, 0, sizeof *b);
}

static void pc_splice_push_hist(PcSpliceBuffer *b, const float *stereo, size_t frames) {
    for (size_t i = 0; i < frames; ++i) {
        b->old_ring[b->old_head * 2u] = stereo[i * 2u];
        b->old_ring[b->old_head * 2u + 1u] = stereo[i * 2u + 1u];
        b->old_head = (b->old_head + 1u) % PC_OLD_HIST_FRAMES;
        if (b->old_len < PC_OLD_HIST_FRAMES) b->old_len += 1u;
    }
}

uint64_t pc_splice_absorb_gap(PcSpliceBuffer *b, uint64_t gap) {
    uint64_t absorbed = (uint64_t)b->skip_frames < gap ? (uint64_t)b->skip_frames : gap;
    b->skip_frames -= (size_t)absorbed;
    return gap - absorbed;
}

size_t pc_splice_accept_active(PcSpliceBuffer *b, const float *stereo, size_t frames) {
    size_t drop_n = 0;
    if (b->skip_frames > 0) {
        drop_n = b->skip_frames < frames ? b->skip_frames : frames;
        b->skip_frames -= drop_n;
    }
    if (frames > drop_n) pc_splice_push_hist(b, stereo + drop_n * 2u, frames - drop_n);
    return drop_n;
}

void pc_splice_reset_standby(PcSpliceBuffer *b) {
    b->new_head = 0;
    b->new_len = 0;
    b->standby_total_frames = 0;
}

void pc_splice_clear_standby_ring(PcSpliceBuffer *b) {
    b->new_head = 0;
    b->new_len = 0;
}

void pc_splice_clear_rings_on_gap(PcSpliceBuffer *b) {
    b->old_head = 0;
    b->old_len = 0;
    pc_splice_clear_standby_ring(b);
}

void pc_splice_commit_failed(PcSpliceBuffer *b, size_t skip_frames) {
    b->old_head = 0;
    b->old_len = 0;
    b->skip_frames = skip_frames;
    pc_splice_reset_standby(b);
}

bool pc_splice_push_standby(PcSpliceBuffer *b, const float *stereo, size_t frames) {
    size_t limit = (size_t)PC_MAX_WAIT_FRAMES + (size_t)PC_NEW_BUF_CAP_FRAMES;
    if (frames > limit || b->standby_total_frames > limit - frames) {
        pc_splice_reset_standby(b);
        return false;
    }
    for (size_t i = 0; i < frames; ++i) {
        b->new_ring[b->new_head * 2u] = stereo[i * 2u];
        b->new_ring[b->new_head * 2u + 1u] = stereo[i * 2u + 1u];
        b->new_head = (b->new_head + 1u) % PC_NEW_BUF_CAP_FRAMES;
        if (b->new_len < PC_NEW_BUF_CAP_FRAMES) b->new_len += 1u;
    }
    b->standby_total_frames += frames;
    return true;
}

PcSpliceDecision pc_splice_try_align(PcSpliceBuffer *b, int64_t expected_drift_frames,
                                     int64_t qpc_diff_frames) {
    size_t m_n = b->new_len;
    bool at_limit = b->standby_total_frames >= PC_MAX_WAIT_FRAMES;
    if (m_n < PC_MIN_OVERLAP_FRAMES) return splice_need_or_fail(at_limit, 1.0f);

    size_t m_o = b->old_len;
    size_t o_start = (b->old_head + PC_OLD_HIST_FRAMES - m_o) % PC_OLD_HIST_FRAMES;
    size_t o_first = (PC_OLD_HIST_FRAMES - o_start) < m_o ? (PC_OLD_HIST_FRAMES - o_start) : m_o;
    memcpy(b->old_flat, b->old_ring + o_start * 2u, o_first * 2u * sizeof(float));
    if (o_first < m_o) {
        memcpy(b->old_flat + o_first * 2u, b->old_ring, (m_o - o_first) * 2u * sizeof(float));
    }
    size_t n_start = (b->new_head + PC_NEW_BUF_CAP_FRAMES - m_n) % PC_NEW_BUF_CAP_FRAMES;
    size_t n_first = (PC_NEW_BUF_CAP_FRAMES - n_start) < m_n ? (PC_NEW_BUF_CAP_FRAMES - n_start) : m_n;
    memcpy(b->new_flat, b->new_ring + n_start * 2u, n_first * 2u * sizeof(float));
    if (n_first < m_n) {
        memcpy(b->new_flat + n_first * 2u, b->new_ring, (m_n - n_first) * 2u * sizeof(float));
    }
    return pc_align_splice(b->old_flat, m_o, b->new_flat, m_n,
                           expected_drift_frames, qpc_diff_frames,
                           b->standby_total_frames >= PC_SILENT_FALLBACK_FRAMES,
                           at_limit);
}

size_t pc_splice_commit_matched(PcSpliceBuffer *b, size_t next_new_frame, float *extra_out) {
    size_t m_n = b->new_len;
    size_t extra = 0;
    if (next_new_frame < m_n) {
        extra = m_n - next_new_frame;
        memcpy(extra_out, b->new_flat + next_new_frame * 2u, extra * 2u * sizeof(float));
        pc_splice_push_hist(b, extra_out, extra);
        b->skip_frames = 0;
    } else {
        b->skip_frames = next_new_frame - m_n;
    }
    pc_splice_reset_standby(b);
    return extra;
}

/* --- EndpointTracker --- */

PcEndpointDecision pc_tracker_startup(PcEndpointTracker *t, bool strict_start, PcDesiredKind kind) {
    if (kind == PC_EP_SINGLE) {
        return (PcEndpointDecision){ false, true, false, false };
    }
    if (strict_start) {
        return (PcEndpointDecision){ true, false, false, false };
    }
    t->multiple_streak = PC_MULTIPLE_ENDPOINT_STREAK;
    t->in_dual_output = true;
    return (PcEndpointDecision){ false, true, true, true };
}

PcEndpointDecision pc_tracker_observe(PcEndpointTracker *t, PcDesiredKind kind) {
    if (kind == PC_EP_SINGLE) {
        t->multiple_streak = 0;
        t->in_dual_output = false;
        return (PcEndpointDecision){ false, true, false, false };
    }
    if (t->multiple_streak < UINT32_MAX) t->multiple_streak += 1;
    if (t->multiple_streak < PC_MULTIPLE_ENDPOINT_STREAK) {
        return (PcEndpointDecision){ false, false, false, false };
    }
    bool entered = !t->in_dual_output;
    t->in_dual_output = true;
    return (PcEndpointDecision){ false, true, true, entered };
}

/* --- PassiveEndpointClock + PcMonitor --- */

typedef struct {
    WCHAR *id;
    IAudioClient *client;
    IAudioCaptureClient *capture;
    PcRateEstimator est;
} PassiveClock;

typedef struct {
    WCHAR *id;
    double delta;
} DeltaCacheEntry;

static void passive_close(PassiveClock *p) {
    if (p->client) IAudioClient_Stop(p->client);
    if (p->capture) IAudioCaptureClient_Release(p->capture);
    if (p->client) IAudioClient_Release(p->client);
    free(p->id);
    memset(p, 0, sizeof *p);
}

static WCHAR *wdup(const WCHAR *s) {
    if (!s) return NULL;
    size_t n = wcslen(s);
    WCHAR *out = malloc((n + 1u) * sizeof(WCHAR));
    if (out) memcpy(out, s, (n + 1u) * sizeof(WCHAR));
    return out;
}

static bool passive_open(IMMDeviceEnumerator *en, const WCHAR *id, double initial_delta, PassiveClock *out) {
    memset(out, 0, sizeof *out);
    IMMDevice *dev = NULL;
    IAudioClient *client = NULL;
    IAudioCaptureClient *cap = NULL;
    WAVEFORMATEX *mix = NULL;
    if (FAILED(IMMDeviceEnumerator_GetDevice(en, id, &dev))) goto fail;
    if (FAILED(IMMDevice_Activate(dev, &pc_client_iid, CLSCTX_ALL, NULL, (void **)&client))) goto fail;
    if (FAILED(IAudioClient_GetMixFormat(client, &mix)) || !mix || mix->nSamplesPerSec == 0) goto fail;
    if (FAILED(IAudioClient_Initialize(client, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
                                      PC_PASSIVE_BUFFER_100NS, 0, mix, NULL))) goto fail;
    WCHAR *copy = NULL;
    if (FAILED(IAudioClient_GetService(client, &pc_capture_iid, (void **)&cap))) goto fail;
    copy = wdup(id);
    if (!copy) goto fail;
    if (FAILED(IAudioClient_Start(client))) { free(copy); goto fail; }
    out->id = copy;
    out->client = client;
    out->capture = cap;
    pc_est_init(&out->est, (uint64_t)mix->nSamplesPerSec, initial_delta);
    CoTaskMemFree(mix);
    IMMDevice_Release(dev);
    return true;
fail:
    if (cap) IAudioCaptureClient_Release(cap);
    if (client) IAudioClient_Release(client);
    CoTaskMemFree(mix);
    if (dev) IMMDevice_Release(dev);
    return false;
}

static bool passive_poll(PassiveClock *p, uint64_t *out_units) {
    bool have = false;
    uint64_t last_pos = 0, last_qpc = 0;
    for (int i = 0; i < 64; ++i) {
        UINT32 next = 0;
        if (FAILED(IAudioCaptureClient_GetNextPacketSize(p->capture, &next))) return false;
        if (next == 0) break;
        BYTE *data = NULL;
        UINT32 frames = 0;
        DWORD flags = 0;
        UINT64 pos = 0, qpc = 0;
        HRESULT hr = IAudioCaptureClient_GetBuffer(p->capture, &data, &frames, &flags, &pos, &qpc);
        if (FAILED(hr)) return false;
        if (hr == AUDCLNT_S_BUFFER_EMPTY || frames == 0) break;
        if (FAILED(IAudioCaptureClient_ReleaseBuffer(p->capture, frames))) return false;
        if (!(flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR) && qpc != 0) {
            last_pos = pos;
            last_qpc = qpc;
            have = true;
        }
    }
    if (have) pc_est_observe(&p->est, last_pos, last_qpc);
    *out_units = pc_est_frame_units(&p->est);
    return true;
}

/* Returns true on success (including E_NOTFOUND -> *out_id = NULL) and false
 * on a transient/stale enumerator error so callers can recreate it. */
static bool query_default_render_id(IMMDeviceEnumerator *en, WCHAR **out_id) {
    *out_id = NULL;
    IMMDevice *def = NULL;
    HRESULT hr = IMMDeviceEnumerator_GetDefaultAudioEndpoint(en, eRender, eConsole, &def);
    if (hr == E_NOTFOUND) return true;
    if (FAILED(hr) || !def) return false;
    LPWSTR raw = NULL;
    bool ok = false;
    if (SUCCEEDED(IMMDevice_GetId(def, &raw)) && raw && raw[0]) {
        *out_id = wdup(raw);
        ok = (*out_id != NULL);
    }
    if (raw) CoTaskMemFree(raw);
    IMMDevice_Release(def);
    return ok;
}

static void refresh_enumerator(IMMDeviceEnumerator **en) {
    IMMDeviceEnumerator *fresh = NULL;
    if (SUCCEEDED(CoCreateInstance(&pc_enum_clsid, NULL, CLSCTX_INPROC_SERVER, &pc_enum_iid, (void **)&fresh))) {
        if (*en) IMMDeviceEnumerator_Release(*en);
        *en = fresh;
    }
}

static bool pid_in_list(const DWORD *list, size_t n, DWORD pid) {
    for (size_t i = 0; i < n; ++i) if (list[i] == pid) return true;
    return false;
}

static bool pid_matches_identity(DWORD pid, const WCHAR *identity) {
    if (!identity || !identity[0]) return false;
    WCHAR *actual = wasapi_process_image_alloc(pid);
    if (!actual) return false;
    bool same = CompareStringOrdinal(actual, -1, identity, -1, TRUE) == CSTR_EQUAL;
    free(actual);
    return same;
}

typedef struct { DWORD pid, ppid; } PcProcEdge;

static uint64_t os_creation_time(DWORD pid, void *ctx) {
    (void)ctx;
    return wasapi_query_creation_time(pid);
}

/* Creation-time-checked BFS matching application.rs::descendant_pids_in so
 * recycled parent PIDs cannot pull unrelated process trees into `out`. */
static size_t collect_descendants_in(const PcProcEdge *edges, size_t ne,
                                     DWORD root_pid, uint64_t taken,
                                     uint64_t (*created_fn)(DWORD, void *), void *ctx,
                                     DWORD *out, uint64_t *times, size_t cap) {
    if (!cap) return 0;
    out[0] = root_pid;
    if (root_pid == 0) return 1;
    uint64_t root_time = created_fn(root_pid, ctx);
    if (root_time == 0 || root_time >= taken) return 1;
    times[0] = root_time;
    size_t n = 1;
    for (size_t cursor = 0; cursor < n && n < cap; ++cursor) {
        DWORD parent = out[cursor];
        uint64_t ptime = times[cursor];
        for (size_t i = 0; i < ne && n < cap; ++i) {
            DWORD child = edges[i].pid;
            if (edges[i].ppid != parent || child == 0 || child == parent || child == root_pid)
                continue;
            if (pid_in_list(out, n, child)) continue;
            uint64_t ctime = created_fn(child, ctx);
            if (ctime != 0 && ctime < taken && ptime < ctime) {
                out[n] = child;
                times[n] = ctime;
                ++n;
            }
        }
    }
    return n;
}

static size_t collect_descendants(DWORD root_pid, DWORD *out, size_t cap) {
    if (!cap) return 0;
    out[0] = root_pid;
    if (root_pid == 0) return 1;
    FILETIME ft_now = {0};
    GetSystemTimePreciseAsFileTime(&ft_now);
    uint64_t taken = ((uint64_t)ft_now.dwHighDateTime << 32) | (uint64_t)ft_now.dwLowDateTime;
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snap == INVALID_HANDLE_VALUE) return 1;
    PcProcEdge *edges = calloc(4096, sizeof *edges);
    uint64_t *times = calloc(cap, sizeof *times);
    if (!edges || !times) {
        CloseHandle(snap);
        free(edges);
        free(times);
        return 1;
    }
    size_t ne = 0;
    PROCESSENTRY32W pe = {0};
    pe.dwSize = sizeof pe;
    for (BOOL ok = Process32FirstW(snap, &pe); ok && ne < 4096; ok = Process32NextW(snap, &pe)) {
        edges[ne++] = (PcProcEdge){ pe.th32ProcessID, pe.th32ParentProcessID };
    }
    CloseHandle(snap);
    size_t n = collect_descendants_in(edges, ne, root_pid, taken, os_creation_time, NULL, out, times, cap);
    free(edges);
    free(times);
    return n;
}

static bool query_desired_endpoint(IMMDeviceEnumerator *en, DWORD root_pid,
                                   const WCHAR *identity, bool exclude,
                                   PcDesiredKind *out_kind,
                                   WCHAR **out_single_id, WCHAR **out_default_id) {
    *out_kind = PC_EP_SINGLE;
    *out_single_id = NULL;
    *out_default_id = NULL;
    if (exclude) return query_default_render_id(en, out_single_id);

    IMMDeviceCollection *col = NULL;
    if (FAILED(IMMDeviceEnumerator_EnumAudioEndpoints(en, eRender, DEVICE_STATE_ACTIVE, &col)) || !col) {
        return false;
    }
    UINT count = 0;
    if (FAILED(IMMDeviceCollection_GetCount(col, &count))) {
        IMMDeviceCollection_Release(col);
        return false;
    }
    if (count == 0) {
        IMMDeviceCollection_Release(col);
        return true;
    }
    if (count > 256) count = 256;
    DWORD *tree = calloc(4096, sizeof(DWORD));
    size_t ntree = tree ? collect_descendants(root_pid, tree, 4096) : 0;
    DWORD own = GetCurrentProcessId();
    WCHAR *first_id = NULL;
    unsigned matched_eps = 0;
    size_t budget = 4096;
    for (UINT i = 0; i < count && budget > 0 && matched_eps < 2; ++i) {
        IMMDevice *dev = NULL;
        if (FAILED(IMMDeviceCollection_Item(col, i, &dev))) continue;
        LPWSTR dev_id = NULL;
        if (FAILED(IMMDevice_GetId(dev, &dev_id)) || !dev_id || !dev_id[0]) {
            if (dev_id) CoTaskMemFree(dev_id);
            IMMDevice_Release(dev);
            continue;
        }
        IAudioSessionManager2 *mgr = NULL;
        IAudioSessionEnumerator *sen = NULL;
        bool hit = false;
        if (SUCCEEDED(IMMDevice_Activate(dev, &pc_smgr2_iid, CLSCTX_ALL, NULL, (void **)&mgr)) &&
            SUCCEEDED(IAudioSessionManager2_GetSessionEnumerator(mgr, &sen))) {
            int sc = 0;
            if (SUCCEEDED(IAudioSessionEnumerator_GetCount(sen, &sc)) && sc > 0) {
                for (int j = 0; j < sc && budget > 0 && !hit; ++j) {
                    --budget;
                    IAudioSessionControl *ctrl = NULL;
                    if (FAILED(IAudioSessionEnumerator_GetSession(sen, j, &ctrl))) continue;
                    AudioSessionState st = AudioSessionStateInactive;
                    if (SUCCEEDED(IAudioSessionControl_GetState(ctrl, &st)) && st == AudioSessionStateActive) {
                        IAudioSessionControl2 *ctrl2 = NULL;
                        if (SUCCEEDED(IAudioSessionControl_QueryInterface(ctrl, &pc_sctrl2_iid, (void **)&ctrl2))) {
                            DWORD spid = 0;
                            if (IAudioSessionControl2_IsSystemSoundsSession(ctrl2) != S_OK &&
                                SUCCEEDED(IAudioSessionControl2_GetProcessId(ctrl2, &spid)) &&
                                spid != 0 && spid != own &&
                                (pid_in_list(tree, ntree, spid) || pid_matches_identity(spid, identity))) {
                                hit = true;
                            }
                            IAudioSessionControl2_Release(ctrl2);
                        }
                    }
                    IAudioSessionControl_Release(ctrl);
                }
            }
        }
        if (sen) IAudioSessionEnumerator_Release(sen);
        if (mgr) IAudioSessionManager2_Release(mgr);
        if (hit) {
            if (matched_eps == 0) {
                first_id = wdup(dev_id);
                if (first_id) matched_eps = 1;
            } else if (CompareStringOrdinal(dev_id, -1, first_id, -1, TRUE) != CSTR_EQUAL) {
                matched_eps = 2;
            }
        }
        CoTaskMemFree(dev_id);
        IMMDevice_Release(dev);
    }
    free(tree);
    IMMDeviceCollection_Release(col);
    if (matched_eps == 0) return query_default_render_id(en, out_single_id);
    if (matched_eps == 1) {
        *out_single_id = first_id;
        return true;
    }
    free(first_id);
    (void)query_default_render_id(en, out_default_id);
    *out_kind = PC_EP_MULTIPLE;
    return true;
}

static double cache_get(const DeltaCacheEntry *c, const WCHAR *id) {
    for (size_t i = 0; i < PC_CACHED_DELTAS; ++i) {
        if (c[i].id && wcscmp(c[i].id, id) == 0) return c[i].delta;
    }
    return 0.0;
}

static void cache_put(DeltaCacheEntry *c, size_t *cursor, const WCHAR *id, double delta) {
    if (!id) return;
    for (size_t i = 0; i < PC_CACHED_DELTAS; ++i) {
        if (c[i].id && wcscmp(c[i].id, id) == 0) { c[i].delta = delta; return; }
    }
    size_t idx = *cursor % PC_CACHED_DELTAS;
    *cursor = idx + 1;
    free(c[idx].id);
    c[idx].id = wdup(id);
    c[idx].delta = delta;
}

enum { PC_RETIRE_CAP = 8 };

struct PcMonitor {
    DWORD root_pid;
    WCHAR *identity;
    bool exclude;
    bool can_splice;
    bool strict_start;
    HANDLE stream_stop;
    HANDLE data_wake;
    HANDLE stop_ev;
    HANDLE cmd_wake;
    HANDLE ready_ev;
    HANDLE thread;
    _Atomic int start_rc;
    _Atomic uint64_t frame_units;
    CRITICAL_SECTION lock;
    bool want_standby;
    bool standby_in_flight;
    bool standby_done;
    LbHelper *standby_result;
    LbHelper *retire[PC_RETIRE_CAP];
    size_t retire_len;
};

static void apply_endpoint(PcMonitor *m, IMMDeviceEnumerator **en, PassiveClock *passive,
                           DeltaCacheEntry *cache, size_t *cache_cur, const WCHAR *desired) {
    bool same = (!passive->id && !desired) ||
                (passive->id && desired && wcscmp(passive->id, desired) == 0);
    if (same) return;
    if (passive->id) {
        cache_put(cache, cache_cur, passive->id, passive->est.delta);
        passive_close(passive);
    }
    if (desired && *en) {
        double init_d = cache_get(cache, desired);
        if (passive_open(*en, desired, init_d, passive)) {
            atomic_store_explicit(&m->frame_units, pc_est_frame_units(&passive->est), memory_order_relaxed);
            return;
        }
        IMMDeviceEnumerator *fresh = NULL;
        if (SUCCEEDED(CoCreateInstance(&pc_enum_clsid, NULL, CLSCTX_INPROC_SERVER, &pc_enum_iid, (void **)&fresh))) {
            IMMDeviceEnumerator_Release(*en);
            *en = fresh;
        }
    }
    atomic_store_explicit(&m->frame_units, PC_NOMINAL_FRAME_UNITS, memory_order_relaxed);
}

static DWORD WINAPI pc_monitor_thread(void *arg) {
    PcMonitor *m = (PcMonitor *)arg;
    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(co)) {
        atomic_store(&m->start_rc, m->exclude ? WASAPI_UNSUPPORTED : WASAPI_DEVICE);
        SetEvent(m->ready_ev);
        return 0;
    }
    IMMDeviceEnumerator *en = NULL;
    (void)CoCreateInstance(&pc_enum_clsid, NULL, CLSCTX_INPROC_SERVER, &pc_enum_iid, (void **)&en);
    PassiveClock passive = {0};
    DeltaCacheEntry cache[PC_CACHED_DELTAS] = {0};
    size_t cache_cur = 0;
    PcEndpointTracker tracker = {0};

    if (en) {
        WCHAR *single_id = NULL, *def_id = NULL;
        PcDesiredKind kind = PC_EP_SINGLE;
        if (query_desired_endpoint(en, m->root_pid, m->identity, m->exclude, &kind, &single_id, &def_id)) {
            PcEndpointDecision dec = pc_tracker_startup(&tracker, m->strict_start, kind);
            if (dec.refused) {
                free(single_id);
                free(def_id);
                IMMDeviceEnumerator_Release(en);
                CoUninitialize();
                atomic_store(&m->start_rc, WASAPI_UNSUPPORTED);
                SetEvent(m->ready_ev);
                return 0;
            }
            if (dec.should_switch) {
                apply_endpoint(m, &en, &passive, cache, &cache_cur, dec.use_default ? def_id : single_id);
            }
            free(single_id);
            free(def_id);
        } else {
            refresh_enumerator(&en);
        }
    }
    atomic_store(&m->start_rc, 0);
    SetEvent(m->ready_ev);

    HANDLE waits[3] = { m->stop_ev, m->stream_stop, m->cmd_wake };
    uint32_t tick = 0;
    ULONGLONG last_poll_ms = GetTickCount64();
    for (;;) {
        DWORD w = WaitForMultipleObjects(3, waits, FALSE, PC_POLL_MS);
        if (w == WAIT_OBJECT_0 || w == WAIT_OBJECT_0 + 1 || w == WAIT_FAILED) break;

        /* Drain retire queue and check standby request outside the lock. */
        LbHelper *to_close[PC_RETIRE_CAP];
        size_t n_close = 0;
        bool open_sb = false;
        EnterCriticalSection(&m->lock);
        while (m->retire_len > 0) to_close[n_close++] = m->retire[--m->retire_len];
        if (m->want_standby) { m->want_standby = false; open_sb = true; }
        LeaveCriticalSection(&m->lock);

        for (size_t i = 0; i < n_close; ++i) lb_helper_close(to_close[i], true);

        if (open_sb) {
            LbHelper *opened = NULL;
            if (m->can_splice &&
                WaitForSingleObject(m->stop_ev, 0) == WAIT_TIMEOUT &&
                WaitForSingleObject(m->stream_stop, 0) == WAIT_TIMEOUT) {
                if (lb_helper_spawn(m->root_pid, m->exclude, m->stream_stop, m->stop_ev, &opened) != 0) {
                    opened = NULL;
                }
            }
            EnterCriticalSection(&m->lock);
            m->standby_result = opened;
            m->standby_done = true;
            LeaveCriticalSection(&m->lock);
            SetEvent(m->data_wake);
        }

        ULONGLONG now_ms = GetTickCount64();
        if (w != WAIT_TIMEOUT && (now_ms - last_poll_ms) < (ULONGLONG)PC_POLL_MS) continue;
        last_poll_ms = now_ms;
        ++tick;
        if ((tick % PC_ENDPOINT_SCAN_TICKS) == 0) {
            if (!en) refresh_enumerator(&en);
            if (en) {
                WCHAR *single_id = NULL, *def_id = NULL;
                PcDesiredKind kind = PC_EP_SINGLE;
                if (query_desired_endpoint(en, m->root_pid, m->identity, m->exclude, &kind, &single_id, &def_id)) {
                    PcEndpointDecision dec = pc_tracker_observe(&tracker, kind);
                    if (dec.should_switch) {
                        apply_endpoint(m, &en, &passive, cache, &cache_cur, dec.use_default ? def_id : single_id);
                    }
                    free(single_id);
                    free(def_id);
                } else {
                    /* Keep the existing passive clock on transient query failure. */
                    refresh_enumerator(&en);
                }
            }
        }
        if (passive.capture) {
            uint64_t units = PC_NOMINAL_FRAME_UNITS;
            if (passive_poll(&passive, &units)) {
                atomic_store_explicit(&m->frame_units, units, memory_order_relaxed);
            } else {
                cache_put(cache, &cache_cur, passive.id, passive.est.delta);
                passive_close(&passive);
                atomic_store_explicit(&m->frame_units, PC_NOMINAL_FRAME_UNITS, memory_order_relaxed);
                IMMDeviceEnumerator *fresh = NULL;
                if (SUCCEEDED(CoCreateInstance(&pc_enum_clsid, NULL, CLSCTX_INPROC_SERVER, &pc_enum_iid, (void **)&fresh))) {
                    if (en) IMMDeviceEnumerator_Release(en);
                    en = fresh;
                }
            }
        }
    }

    passive_close(&passive);
    for (size_t i = 0; i < PC_CACHED_DELTAS; ++i) free(cache[i].id);
    if (en) IMMDeviceEnumerator_Release(en);
    CoUninitialize();
    return 0;
}

int pc_monitor_start(DWORD root_pid, const WCHAR *identity, bool exclude,
                     bool can_splice, bool strict_start, HANDLE stream_stop,
                     HANDLE data_wake, PcMonitor **out) {
    *out = NULL;
    PcMonitor *m = calloc(1, sizeof *m);
    if (!m) return WASAPI_CAPACITY;
    m->root_pid = root_pid;
    if (identity && identity[0]) {
        m->identity = wdup(identity);
        if (!m->identity) { free(m); return WASAPI_CAPACITY; }
    }
    m->exclude = exclude;
    m->can_splice = can_splice;
    m->strict_start = strict_start;
    m->stream_stop = stream_stop;
    m->data_wake = data_wake;
    atomic_init(&m->start_rc, 0);
    atomic_init(&m->frame_units, PC_NOMINAL_FRAME_UNITS);
    InitializeCriticalSection(&m->lock);
    m->stop_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    m->cmd_wake = CreateEventW(NULL, FALSE, FALSE, NULL);
    m->ready_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!m->stop_ev || !m->cmd_wake || !m->ready_ev) {
        pc_monitor_stop(m);
        return WASAPI_CAPACITY;
    }
    m->thread = CreateThread(NULL, 0, pc_monitor_thread, m, 0, NULL);
    if (!m->thread) {
        pc_monitor_stop(m);
        return WASAPI_CAPACITY;
    }
    WaitForSingleObject(m->ready_ev, INFINITE);
    int rc = atomic_load(&m->start_rc);
    if (rc != 0) {
        pc_monitor_stop(m);
        return rc;
    }
    *out = m;
    return 0;
}

uint64_t pc_monitor_frame_units(const PcMonitor *m) {
    return m ? atomic_load_explicit(&m->frame_units, memory_order_relaxed) : PC_NOMINAL_FRAME_UNITS;
}

bool pc_monitor_request_standby(PcMonitor *m) {
    if (!m || !m->can_splice) return false;
    bool started = false;
    EnterCriticalSection(&m->lock);
    if (!m->standby_in_flight && !m->standby_done) {
        m->standby_in_flight = true;
        m->want_standby = true;
        started = true;
    }
    LeaveCriticalSection(&m->lock);
    if (started) SetEvent(m->cmd_wake);
    return started;
}

bool pc_monitor_poll_standby(PcMonitor *m, LbHelper **out) {
    *out = NULL;
    if (!m) return false;
    bool done = false;
    EnterCriticalSection(&m->lock);
    if (m->standby_done) {
        *out = m->standby_result;
        m->standby_result = NULL;
        m->standby_done = false;
        m->standby_in_flight = false;
        done = true;
    }
    LeaveCriticalSection(&m->lock);
    return done;
}

void pc_monitor_retire(PcMonitor *m, LbHelper *h) {
    if (!h) return;
    if (!m) { lb_helper_close(h, false); return; }
    bool queued = false;
    EnterCriticalSection(&m->lock);
    if (m->retire_len < PC_RETIRE_CAP) {
        m->retire[m->retire_len++] = h;
        queued = true;
    }
    LeaveCriticalSection(&m->lock);
    if (queued) SetEvent(m->cmd_wake);
    else lb_helper_close(h, false);
}

void pc_monitor_stop(PcMonitor *m) {
    if (!m) return;
    if (m->stop_ev) SetEvent(m->stop_ev);
    if (m->thread) {
        WaitForSingleObject(m->thread, INFINITE);
        CloseHandle(m->thread);
    }
    if (m->standby_result) lb_helper_close(m->standby_result, false);
    for (size_t i = 0; i < m->retire_len; ++i) lb_helper_close(m->retire[i], false);
    if (m->ready_ev) CloseHandle(m->ready_ev);
    if (m->cmd_wake) CloseHandle(m->cmd_wake);
    if (m->stop_ev) CloseHandle(m->stop_ev);
    DeleteCriticalSection(&m->lock);
    free(m->identity);
    free(m);
}

/* --- Deterministic self-test (simulated drift, splice, tracker, ISAP) --- */

typedef struct { DWORD pid; uint64_t t; } PcTestTime;
typedef struct { const PcTestTime *items; size_t n; } PcTestTimes;
static uint64_t pc_lookup_time(DWORD pid, void *ctx) {
    const PcTestTimes *tt = (const PcTestTimes *)ctx;
    for (size_t i = 0; i < tt->n; ++i) if (tt->items[i].pid == pid) return tt->items[i].t;
    return 0;
}

static float test_chirp(size_t frame, int ch) {
    double t = (double)frame / 48000.0;
    double phase = 2.0 * 3.14159265358979323846 * (220.0 * t + 1800.0 * t * t);
    return (float)(0.5 * sin(phase + (ch ? 0.7 : 0.0)));
}

uint32_t blood_wasapi_clock_test(void) {
    /* 1. EndpointRateEstimator: 0 ppm, +/-200 ppm, clamping, resets. */
    PcRateEstimator est;
    pc_est_init(&est, 48000, 0.0);
    if (pc_est_frame_units(&est) != PC_NOMINAL_FRAME_UNITS) return 0;
    for (uint64_t i = 0; i < 40; ++i) {
        uint64_t pos = i * 4800; /* 100 ms */
        uint64_t qpc = UINT64_C(10000000) + (uint64_t)llround((double)i * 1000000.0 * (1.0 + 200e-6));
        pc_est_observe(&est, pos, qpc);
    }
    if (fabs(est.delta - 200e-6) > 1e-6) return 0;
    pc_est_init(&est, 48000, 0.0);
    for (uint64_t i = 0; i < 40; ++i) {
        uint64_t pos = i * 4800;
        uint64_t qpc = UINT64_C(10000000) + (uint64_t)llround((double)i * 1000000.0 * (1.0 - 200e-6));
        pc_est_observe(&est, pos, qpc);
    }
    if (fabs(est.delta + 200e-6) > 1e-6) return 0;
    /* Clamp > 1000 ppm (2000 ppm = 0.2 ms per 100 ms, within 0.5 ms step limit). */
    pc_est_init(&est, 48000, 0.0);
    for (uint64_t i = 0; i < 40; ++i) {
        uint64_t pos = i * 4800;
        uint64_t qpc = UINT64_C(10000000) + (uint64_t)llround((double)i * 1000000.0 * (1.0 + 2000e-6));
        pc_est_observe(&est, pos, qpc);
    }
    if (fabs(est.delta - PC_MAX_RATE_PPM) > 1e-12) return 0;
    /* Step anomaly resets ring to 1 sample; backward QPC resets; stalled pos > 2 ms resets. */
    pc_est_observe(&est, 40 * 4800, UINT64_C(10000000) + 40 * 1000000 + 200000);
    if (est.len != 1) return 0;
    pc_est_observe(&est, 40 * 4800, UINT64_C(10000000) + 40 * 1000000 + 230000);
    if (est.len != 0) return 0;

    /* 2. PacketClock: steady, jitter, gap, reanchor, invalid QPC extrapolation. */
    PcPacketClock pclk = {0};
    uint64_t oq = 0, og = 0;
    bool rea = false;
    if (pc_packet_clock_step(&pclk, 480, 0, 0, &oq, &og, &rea) != 0) return 0;
    if (pc_packet_clock_step(&pclk, 480, 1000000, 0, &oq, &og, &rea) != 1 || og != 0) return 0;
    /* +1 ms (48 frames) is within MAX_PHASE_ERROR; +1.02 ms triggers gap. */
    if (pc_packet_clock_step(&pclk, 480, 1110000, 0, &oq, &og, &rea) != 1 || og != 0) return 0;
    if (pc_packet_clock_step(&pclk, 480, 1210209, 0, &oq, &og, &rea) != 1 || og != 49) return 0;
    /* Flagged +1 ms reports gap immediately; flagged delta in 0..=2 reanchors. */
    if (pc_packet_clock_step(&pclk, 480, 1320209, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, &oq, &og, &rea) != 1 || og != 48) return 0;
    if (pc_packet_clock_step(&pclk, 480, 1420209, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, &oq, &og, &rea) != 1 ||
        og != 0 || !rea || pclk.residual != 0) return 0;
    /* 100 * 480 = 48000 invalid frames allowed; 101st fails. */
    for (int i = 0; i < 100; ++i) {
        if (pc_packet_clock_step(&pclk, 480, 0, 0, &oq, &og, &rea) != 1) return 0;
    }
    if (pc_packet_clock_step(&pclk, 480, 0, 0, &oq, &og, &rea) != -1) return 0;

    /* 3. ProcessTimeline: exact 0 ppm, +200 ppm splice trigger at 720 frames,
     *    gap does not inflate drift, cooldown, unspliced 30 ms limit. */
    PcTimeline tl;
    pc_timeline_init(&tl);
    int64_t t0 = pc_timeline_packet_time(&tl, 1000000, 480, 0, PC_NOMINAL_FRAME_UNITS);
    int64_t t1 = pc_timeline_packet_time(&tl, 0, 480, 0, PC_NOMINAL_FRAME_UNITS);
    if (t0 != 1000000 || t1 != 1000000 + 480 * PC_TICKS_PER_FRAME) return 0;
    pc_timeline_init(&tl);
    uint64_t fu_pos = (uint64_t)llround((double)PC_NOMINAL_FRAME_UNITS * (1.0 + 200e-6));
    /* 7499 packets * 480 * 200e-6 = 719.904 frames; 7500th reaches 720.0. */
    for (int i = 0; i < 7499; ++i) {
        (void)pc_timeline_packet_time(&tl, 0, 480, 0, fu_pos);
    }
    if (pc_timeline_should_request_splice(&tl)) return 0;
    /* Huge QPC gap must not trigger splice drift. */
    (void)pc_timeline_packet_time(&tl, 0, 0, 4800000, fu_pos);
    if (pc_timeline_should_request_splice(&tl)) return 0;
    (void)pc_timeline_packet_time(&tl, 0, 480, 0, fu_pos);
    (void)pc_timeline_packet_time(&tl, 0, 480, 0, fu_pos);
    if (!pc_timeline_should_request_splice(&tl)) return 0;
    pc_timeline_mark_attempt(&tl);
    if (pc_timeline_should_request_splice(&tl)) return 0;
    for (int i = 0; i < 7501; ++i) {
        (void)pc_timeline_packet_time(&tl, 0, 480, 0, fu_pos);
    }
    if (!pc_timeline_check_unspliced_limit(&tl)) return 0;
    if (pc_timeline_check_unspliced_limit(&tl)) return 0; /* fires once */
    pc_timeline_reset_drift(&tl);
    if (tl.drift_frames != 0.0 || pc_timeline_should_request_splice(&tl)) return 0;

    /* 4. SpliceBuffer: exact 0-sample-error splice for lagging (+720) and
     *    leading (-720) standby on a stereo chirp. */
    const size_t total = 24000;
    float *ref = calloc(total * 2u, sizeof(float));
    float *extra = calloc(PC_NEW_BUF_CAP_FRAMES * 2u, sizeof(float));
    float *stitched = calloc(total * 2u, sizeof(float));
    PcSpliceBuffer sb;
    if (!ref || !extra || !stitched || !pc_splice_init(&sb)) {
        free(ref); free(extra); free(stitched);
        return 0;
    }
    for (size_t i = 0; i < total; ++i) {
        ref[i * 2u] = test_chirp(i, 0);
        ref[i * 2u + 1u] = test_chirp(i, 1);
    }
    const int64_t lags[2] = { 720, -720 };
    for (int c = 0; c < 2; ++c) {
        int64_t lag = lags[c]; /* standby ends `lag` frames behind active */
        pc_splice_commit_failed(&sb, 0);
        size_t active_end = 12000;
        size_t out_n = 0;
        (void)pc_splice_accept_active(&sb, ref, active_end);
        memcpy(stitched, ref, active_end * 2u * sizeof(float));
        out_n = active_end;
        size_t sb_end = (size_t)((int64_t)active_end - lag);
        size_t sb_len = PC_MIN_OVERLAP_FRAMES;
        size_t sb_start = sb_end - sb_len;
        if (!pc_splice_push_standby(&sb, ref + sb_start * 2u, sb_len)) goto fail;
        PcSpliceDecision dec = pc_splice_try_align(&sb, lag, 0);
        if (dec.kind != PC_SPLICE_MATCHED || dec.silent || dec.lag_frames != lag) goto fail;
        size_t ex = pc_splice_commit_matched(&sb, dec.next_new_frame, extra);
        if (ex > 0) {
            memcpy(stitched + out_n * 2u, extra, ex * 2u * sizeof(float));
            out_n += ex;
        }
        /* Feed 2000 more frames from the promoted standby and verify exact match. */
        size_t drop_n = pc_splice_accept_active(&sb, ref + sb_end * 2u, 2000);
        size_t keep = 2000 - drop_n;
        memcpy(stitched + out_n * 2u, ref + (sb_end + drop_n) * 2u, keep * 2u * sizeof(float));
        out_n += keep;
        if (out_n != sb_end + 2000) goto fail;
        for (size_t i = 0; i < out_n * 2u; ++i) {
            if (stitched[i] != ref[i]) goto fail;
        }
    }

    /* 5. Periodic sine with onset envelope (tie-breaking) + flat DC + silence + noise. */
    {
        for (size_t i = 0; i < total; ++i) {
            float env = (i >= 9000 && i < 15000) ? 0.5f : 0.0f;
            float v = env * sinf((float)(2.0 * 3.14159265358979323846 * 1000.0 * (double)i / 48000.0));
            ref[i * 2u] = v; ref[i * 2u + 1u] = v;
        }
        PcSpliceDecision pd = pc_align_splice(ref, 12000, ref + (12000 - 480 - 4000) * 2u, 4000, 480, 0, false, false);
        if (pd.kind != PC_SPLICE_MATCHED || pd.lag_frames != 480) goto fail;

        for (size_t i = 0; i < total * 2u; ++i) ref[i] = 0.25f;
        PcSpliceDecision fd = pc_align_splice(ref, 12000, ref, 4000, 300, 0, false, false);
        if (fd.kind != PC_SPLICE_MATCHED || fd.silent || fd.lag_frames != 300) goto fail;

        memset(ref, 0, total * 2u * sizeof(float));
        PcSpliceDecision sd0 = pc_align_splice(ref, 12000, ref, 4000, 200, 50, false, false);
        PcSpliceDecision sd1 = pc_align_splice(ref, 12000, ref, 4000, 200, 50, true, false);
        if (sd0.kind != PC_SPLICE_NEED_MORE || sd1.kind != PC_SPLICE_MATCHED ||
            !sd1.silent || sd1.lag_frames != 150) goto fail;

        /* Uncorrelated deterministic noise fails only at limit. */
        uint32_t r1 = 1u, r2 = 0x12345678u;
        for (size_t i = 0; i < 12000 * 2u; ++i) {
            r1 = r1 * 1664525u + 1013904223u;
            ref[i] = ((float)(r1 >> 8) / 16777216.0f) - 0.5f;
        }
        for (size_t i = 0; i < 4000 * 2u; ++i) {
            r2 = r2 * 1664525u + 1013904223u;
            stitched[i] = ((float)(r2 >> 8) / 16777216.0f) - 0.5f;
        }
        if (pc_align_splice(ref, 12000, stitched, 4000, 0, 0, false, false).kind != PC_SPLICE_NEED_MORE) goto fail;
        if (pc_align_splice(ref, 12000, stitched, 4000, 0, 0, false, true).kind != PC_SPLICE_FAILED) goto fail;

        /* absorb_gap & clear_rings_on_gap preserves standby_total_frames. */
        pc_splice_commit_failed(&sb, 100);
        if (pc_splice_absorb_gap(&sb, 40) != 0 || sb.skip_frames != 60) goto fail;
        if (pc_splice_absorb_gap(&sb, 90) != 30 || sb.skip_frames != 0) goto fail;
        if (!pc_splice_push_standby(&sb, stitched, 480)) goto fail;
        pc_splice_clear_rings_on_gap(&sb);
        if (sb.new_len != 0 || sb.old_len != 0 || sb.standby_total_frames != 480) goto fail;
    }

    /* 6. EndpointTracker: strict_start refusal and 3-scan mid-take hysteresis. */
    {
        PcEndpointTracker tr = {0};
        if (!pc_tracker_startup(&tr, true, PC_EP_MULTIPLE).refused) goto fail;
        PcEndpointDecision d0 = pc_tracker_startup(&tr, false, PC_EP_SINGLE);
        if (d0.refused || !d0.should_switch || d0.use_default) goto fail;
        if (pc_tracker_observe(&tr, PC_EP_MULTIPLE).should_switch) goto fail;
        if (pc_tracker_observe(&tr, PC_EP_MULTIPLE).should_switch) goto fail;
        PcEndpointDecision d3 = pc_tracker_observe(&tr, PC_EP_MULTIPLE);
        if (!d3.should_switch || !d3.use_default || !d3.degraded_entered) goto fail;
        PcEndpointDecision d4 = pc_tracker_observe(&tr, PC_EP_MULTIPLE);
        if (d4.degraded_entered) goto fail;
        PcEndpointDecision d5 = pc_tracker_observe(&tr, PC_EP_SINGLE);
        if (!d5.should_switch || d5.use_default || tr.multiple_streak != 0) goto fail;
    }

    /* 7. Non-strict dual-output startup falls back to default; creation-time BFS
     *    rejects recycled-PID older subtrees, ties, missing, and >= taken. */
    {
        PcEndpointTracker tr2 = {0};
        PcEndpointDecision dm = pc_tracker_startup(&tr2, false, PC_EP_MULTIPLE);
        if (dm.refused || !dm.should_switch || !dm.use_default || !dm.degraded_entered) goto fail;

        const PcProcEdge edges[] = {
            { 20, 10 }, /* valid child (300 > 200) */
            { 21, 20 }, /* valid grandchild (400 > 300) */
            { 30, 10 }, /* older orphan from recycled PID 10 (100 < 200) */
            { 31, 30 }, /* child of orphan (500 > 100) must also stay out */
            { 40, 10 }, /* tie (200 == 200) */
            { 50, 10 }, /* post-snapshot (1000 >= 1000) */
            { 60, 10 }, /* unreadable (0) */
        };
        const PcTestTime ts[] = {
            { 10, 200 }, { 20, 300 }, { 21, 400 }, { 30, 100 }, { 31, 500 }, { 40, 200 }, { 50, 1000 },
        };
        PcTestTimes tt = { ts, sizeof ts / sizeof ts[0] };
        DWORD out_pids[16] = {0};
        uint64_t out_ts[16] = {0};
        size_t nd = collect_descendants_in(edges, sizeof edges / sizeof edges[0], 10, 1000,
                                           pc_lookup_time, &tt, out_pids, out_ts, 16);
        if (nd != 3 || !pid_in_list(out_pids, nd, 10) ||
            !pid_in_list(out_pids, nd, 20) || !pid_in_list(out_pids, nd, 21)) goto fail;
        if (collect_descendants_in(edges, sizeof edges / sizeof edges[0], 10, 200,
                                   pc_lookup_time, &tt, out_pids, out_ts, 16) != 1) goto fail;
    }

    /* 8. ISAP v2 helper queue, wire framing & close-cancellation test. */
    if (lb_helper_protocol_test() != 1) goto fail;

    pc_splice_free(&sb);
    free(ref); free(extra); free(stitched);
    return 1;

fail:
    pc_splice_free(&sb);
    free(ref); free(extra); free(stitched);
    return 0;
}
