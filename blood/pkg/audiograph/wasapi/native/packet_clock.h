/* Portable C11 WASAPI packet clock (mirrors Rust PacketClock in
 * crates/isocast-platform-windows/src/audio.rs).
 *
 * Uses device-frame positions on contiguous native-rate microphone packets to
 * reject 1-2 packet QPC phase spikes via a 5-sample rolling median (and
 * buffer-duration outlier guard) without hiding oscillator drift or dropping
 * PCM. Resampled (AUTOCONVERTPCM) streams track initial SRC lookahead
 * separately from per-segment debt. Transient invalid or non-advancing QPC
 * timestamps (<= 1 s) are skipped at startup or extrapolated mid-stream;
 * longer outages return WPC_FALLBACK so the caller can use arrival-time
 * stamping without failing or reopening, and re-anchor if valid QPC returns.
 *
 * All scaling uses checked uint64_t arithmetic (no 128-bit division) so
 * Clang/lld-link on Windows never references __divti3/__udivti3.
 */
#ifndef BLOOD_WASAPI_PACKET_CLOCK_H
#define BLOOD_WASAPI_PACKET_CLOCK_H

#include <stdbool.h>
#include <stdint.h>
#include <string.h>

enum {
    WPC_TICKS = 141120000,
    WPC_HNS = 10000000,
    WPC_PHASE_WIN = 5,
    WPC_MAX_RATE = 768000,
    WPC_TWO_MS_TICKS = 282240, /* 2 ms at 141.12 MHz */
    WPC_FLAG_DISCONT = 0x1,    /* AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY */
    WPC_FLAG_TS_ERROR = 0x4,   /* AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR */
};

typedef enum {
    WPC_OK = 0,
    WPC_SKIP = 1,
    WPC_FALLBACK = 2,
    WPC_ERR = -1,
} WpcStatus;

typedef struct {
    uint64_t position;
    uint64_t qpc;
    int64_t ticks;
    uint32_t frames;
} WpcPacket;

typedef struct {
    uint32_t native_rate;
    uint32_t out_rate;
    uint32_t buffer_frames;
    bool filter_phase;
    bool has_anchor;
    bool has_prev;
    bool has_first_ticks;
    bool has_src_lookahead;
    bool has_expected_debt;
    bool has_qpc_bias;
    uint64_t qpc_bias_raw;
    uint64_t qpc_bias_host;
    uint64_t anchor;
    uint64_t output_frames;
    int64_t src_lookahead;
    int64_t expected_debt;
    int64_t first_ticks;
    WpcPacket prev;
    uint64_t qpc_corrections;
    uint64_t timestamp_errors;
    uint64_t reanchors;
    uint64_t bad_timestamp_frames;
    uint64_t fallback_qpc;
    uint8_t phase_spike_streak;
    uint8_t phase_count;
    uint8_t phase_next;
    int64_t phases[WPC_PHASE_WIN];
} WpcClock;

static inline void wpc_init(WpcClock *c, uint32_t native_rate, uint32_t out_rate,
                            uint32_t buffer_frames, bool filter_phase) {
    memset(c, 0, sizeof(*c));
    c->native_rate = native_rate;
    c->out_rate = out_rate;
    c->buffer_frames = buffer_frames ? buffer_frames : (out_rate ? out_rate / 100u : 480u);
    if (!c->buffer_frames) c->buffer_frames = 1;
    c->filter_phase = filter_phase;
}

/* Exact (val * num [+ den/2]) / den. Requires den > 0 and (den - 1) * num + den/2 <= UINT64_MAX. */
static inline bool wpc_mul_div_u64(uint64_t val, uint64_t num, uint64_t den,
                                   bool round_half, uint64_t *out) {
    if (den == 0) return false;
    if (num == 0 || val == 0) { *out = 0; return true; }
    uint64_t q = val / den;
    uint64_t r = val % den;
    if (q > UINT64_MAX / num) return false;
    uint64_t hi = q * num;
    if (r > UINT64_MAX / num) return false;
    uint64_t rn = r * num;
    uint64_t add = round_half ? (den / 2u) : 0u;
    if (rn > UINT64_MAX - add) return false;
    uint64_t lo = (rn + add) / den;
    if (hi > UINT64_MAX - lo) return false;
    *out = hi + lo;
    return true;
}

static inline uint64_t wpc_sat_add_u64(uint64_t a, uint64_t b) {
    return a > UINT64_MAX - b ? UINT64_MAX : a + b;
}

static inline bool wpc_add_i64(int64_t a, int64_t b, int64_t *out) {
    if (b > 0 && a > INT64_MAX - b) return false;
    if (b < 0 && a < INT64_MIN - b) return false;
    *out = a + b;
    return true;
}

static inline bool wpc_sub_i64(int64_t a, int64_t b, int64_t *out) {
    if (b < 0 && a > INT64_MAX + b) return false;
    if (b > 0 && a < INT64_MIN + b) return false;
    *out = a - b;
    return true;
}

static inline uint64_t wpc_abs_diff_i64(int64_t a, int64_t b) {
    if (a >= b) return (uint64_t)a - (uint64_t)b;
    return (uint64_t)b - (uint64_t)a;
}

static inline uint64_t wpc_frames_to_100ns(uint64_t frames, uint32_t rate) {
    uint64_t v = 0;
    if (!wpc_mul_div_u64(frames, WPC_HNS, rate, true, &v)) return UINT64_MAX;
    return v;
}

static inline bool wpc_frames_to_ticks(uint64_t frames, uint32_t rate, uint64_t *out) {
    return wpc_mul_div_u64(frames, WPC_TICKS, rate, false, out);
}

/* Convert a 100 ns QPC timestamp to 141.12 MHz ticks if nonzero and within
 * int64_t range (~2072 years). Rejects wrapped/biased driver values near 2^64. */
static inline bool wpc_qpc_to_ticks(uint64_t qpc, int64_t *out) {
    if (qpc == 0) return false;
    uint64_t u = 0;
    if (!wpc_mul_div_u64(qpc, WPC_TICKS, WPC_HNS, false, &u) || u > (uint64_t)INT64_MAX) {
        return false;
    }
    if (out) *out = (int64_t)u;
    return true;
}

/* Some virtual drivers / Windows AudioDG setups (e.g. VB-CABLE on Server 2022)
 * return QPC timestamps with a constant wrapped bias near 2^64 whose unsigned
 * deltas still track host QPC accurately. Anchor such a stream once to host
 * QPC (in 100 ns units) without altering normal in-range streams; return 0
 * for single mid-stream glitches or values that diverge >1 s from host QPC. */
static inline uint64_t wpc_rebase_qpc(WpcClock *c, uint64_t qpc, uint32_t flags,
                                      uint64_t approx_host_hns) {
    if (qpc == 0 || (flags & WPC_FLAG_TS_ERROR) != 0 || wpc_qpc_to_ticks(qpc, NULL)) {
        return qpc;
    }
    if (!c->has_qpc_bias) {
        if (c->has_prev || !wpc_qpc_to_ticks(approx_host_hns, NULL)) return 0;
        c->has_qpc_bias = true;
        c->qpc_bias_raw = qpc;
        c->qpc_bias_host = approx_host_hns;
        return approx_host_hns;
    }
    int64_t delta = (int64_t)(qpc - c->qpc_bias_raw);
    int64_t mapped = 0;
    if (!wpc_add_i64((int64_t)c->qpc_bias_host, delta, &mapped) || mapped <= 0) return 0;
    if (wpc_qpc_to_ticks(approx_host_hns, NULL) &&
        wpc_abs_diff_i64(mapped, (int64_t)approx_host_hns) > (uint64_t)WPC_HNS) {
        return 0;
    }
    return (uint64_t)mapped;
}

static inline uint64_t wpc_ticks_gap_frames(int64_t prev_ticks, uint32_t prev_frames,
                                            int64_t cur_ticks, uint32_t rate) {
    uint64_t span = 0;
    if (!wpc_frames_to_ticks(prev_frames, rate, &span) || span > (uint64_t)INT64_MAX) return 0;
    int64_t prev_end = 0;
    if (!wpc_add_i64(prev_ticks, (int64_t)span, &prev_end)) return 0;
    if (cur_ticks <= prev_end) return 0;
    uint64_t diff = (uint64_t)cur_ticks - (uint64_t)prev_end;
    uint64_t frames = 0;
    if (!wpc_mul_div_u64(diff, rate, WPC_TICKS, true, &frames)) return UINT64_MAX;
    return frames;
}

static inline int64_t wpc_median5(const int64_t src[WPC_PHASE_WIN]) {
    int64_t a[WPC_PHASE_WIN];
    for (int i = 0; i < WPC_PHASE_WIN; ++i) a[i] = src[i];
    for (int i = 1; i < WPC_PHASE_WIN; ++i) {
        int64_t v = a[i];
        int j = i;
        while (j > 0 && a[j - 1] > v) { a[j] = a[j - 1]; --j; }
        a[j] = v;
    }
    return a[WPC_PHASE_WIN / 2];
}

static inline bool wpc_note_bad(WpcClock *c, uint32_t frames,
                                bool *counted_bad, bool *counted_err) {
    if (!*counted_err) {
        *counted_err = true;
        c->timestamp_errors = wpc_sat_add_u64(c->timestamp_errors, 1);
    }
    if (!*counted_bad) {
        *counted_bad = true;
        c->bad_timestamp_frames = wpc_sat_add_u64(c->bad_timestamp_frames, frames);
    }
    return c->bad_timestamp_frames <= (uint64_t)c->out_rate;
}

static inline void wpc_clear_phase(WpcClock *c) {
    c->phase_count = 0;
    c->phase_next = 0;
    c->phase_spike_streak = 0;
}

/* Drop segment anchors while keeping bad_timestamp_frames > out_rate so further
 * invalid packets stay in arrival-time fallback (instead of skipping again),
 * and the next valid QPC cleanly re-anchors from scratch. */
static inline WpcStatus wpc_enter_fallback(WpcClock *c) {
    if (c->has_prev) c->fallback_qpc = c->prev.qpc;
    c->has_anchor = false;
    c->has_prev = false;
    c->has_first_ticks = false;
    c->has_src_lookahead = false;
    c->has_expected_debt = false;
    c->output_frames = 0;
    wpc_clear_phase(c);
    return WPC_FALLBACK;
}

static inline WpcStatus wpc_step(WpcClock *c, uint32_t frames, uint64_t position,
                                 uint64_t qpc, uint32_t flags,
                                 uint64_t *out_pts, uint64_t *out_gap, bool *out_reanchored) {
    if (!c->out_rate || c->out_rate > WPC_MAX_RATE ||
        !c->native_rate || c->native_rate > WPC_MAX_RATE) {
        return WPC_ERR;
    }
    bool flagged_disc = (flags & WPC_FLAG_DISCONT) != 0;
    bool invalid_qpc = (flags & WPC_FLAG_TS_ERROR) != 0 || !wpc_qpc_to_ticks(qpc, NULL);
    /* Leave fallback only once timestamps advance again. */
    if (!invalid_qpc && !c->has_prev && c->bad_timestamp_frames > (uint64_t)c->out_rate) {
        if (qpc <= c->fallback_qpc) invalid_qpc = true;
        c->fallback_qpc = qpc;
    }
    bool counted_bad = false;
    bool counted_err = false;
    bool qpc_extrapolated = false;
    uint64_t stored_qpc = qpc;
    bool same_rate = c->native_rate == c->out_rate;

    if (invalid_qpc) {
        if (!wpc_note_bad(c, frames, &counted_bad, &counted_err)) return wpc_enter_fallback(c);
        if (!c->has_prev) return WPC_SKIP;
        uint64_t step_hns = wpc_frames_to_100ns(c->prev.frames, c->out_rate);
        if (!step_hns) step_hns = 1;
        stored_qpc = wpc_sat_add_u64(c->prev.qpc, step_hns);
        qpc_extrapolated = true;
    } else if (c->has_prev && qpc <= c->prev.qpc &&
               (!same_rate || !c->filter_phase || c->phase_count < WPC_PHASE_WIN)) {
        if (!wpc_note_bad(c, frames, &counted_bad, &counted_err)) return wpc_enter_fallback(c);
        uint64_t step_hns = wpc_frames_to_100ns(c->prev.frames, c->out_rate);
        if (!step_hns) step_hns = 1;
        stored_qpc = wpc_sat_add_u64(c->prev.qpc, step_hns);
        qpc_extrapolated = true;
    }

    uint64_t raw_ticks_u = 0;
    if (!wpc_mul_div_u64(stored_qpc, WPC_TICKS, WPC_HNS, false, &raw_ticks_u) ||
        raw_ticks_u > (uint64_t)INT64_MAX) {
        return WPC_ERR;
    }
    int64_t raw_ticks = (int64_t)raw_ticks_u;

    uint64_t anchor = c->has_anchor ? c->anchor : position;
    uint64_t out_before = c->output_frames;
    bool has_lookahead = c->has_src_lookahead;
    int64_t lookahead = c->src_lookahead;
    bool has_exp_debt = c->has_expected_debt;
    int64_t exp_debt = c->expected_debt;
    bool has_first = c->has_first_ticks;
    int64_t first_ticks = c->first_ticks;
    bool reanchored = false;
    int64_t out_ticks = 0;
    uint64_t gap = 0;

    if (same_rate) {
        if (position > UINT64_MAX - (uint64_t)frames) return WPC_ERR;
        if (c->has_prev) {
            if (c->prev.position > UINT64_MAX - (uint64_t)c->prev.frames) return WPC_ERR;
            uint64_t end = c->prev.position + (uint64_t)c->prev.frames;
            if (position >= end) {
                gap = position - end;
            } else {
                reanchored = true;
                if (!counted_err) {
                    counted_err = true;
                    c->timestamp_errors = wpc_sat_add_u64(c->timestamp_errors, 1);
                }
                anchor = position;
                out_before = 0;
                has_first = true;
                first_ticks = raw_ticks;
                wpc_clear_phase(c);
                gap = qpc_extrapolated ? 0 :
                    wpc_ticks_gap_frames(c->prev.ticks, c->prev.frames, raw_ticks, c->out_rate);
            }
        }
        if (qpc_extrapolated) {
            uint64_t advance = wpc_sat_add_u64(c->prev.frames, gap);
            if (gap > 0) {
                uint64_t step_hns = wpc_frames_to_100ns(advance, c->out_rate);
                if (!step_hns) step_hns = 1;
                stored_qpc = wpc_sat_add_u64(c->prev.qpc, step_hns);
            }
            if (gap > 0 || flagged_disc || reanchored) wpc_clear_phase(c);
            uint64_t adv_ticks = 0;
            if (!wpc_frames_to_ticks(advance, c->out_rate, &adv_ticks) ||
                adv_ticks > (uint64_t)INT64_MAX) return WPC_ERR;
            if (!adv_ticks) adv_ticks = 1;
            if (!wpc_add_i64(c->prev.ticks, (int64_t)adv_ticks, &out_ticks)) return WPC_ERR;
            if (reanchored) { has_first = true; first_ticks = out_ticks; }
        } else if (c->filter_phase) {
            int64_t first = has_first ? first_ticks : raw_ticks;
            uint64_t elapsed_u = 0;
            if (!wpc_frames_to_ticks(position - anchor, c->out_rate, &elapsed_u) ||
                elapsed_u > (uint64_t)INT64_MAX) return WPC_ERR;
            int64_t rel = 0, phase = 0;
            if (!wpc_sub_i64(raw_ticks, first, &rel) ||
                !wpc_sub_i64(rel, (int64_t)elapsed_u, &phase)) return WPC_ERR;
            bool spike_rejected = false;
            int64_t override_phase = 0;
            if (!c->has_prev || gap > 0 || flagged_disc || reanchored) {
                wpc_clear_phase(c);
            } else if (c->phase_count == WPC_PHASE_WIN) {
                int64_t prev_phase = wpc_median5(c->phases);
                uint64_t bound = 0;
                if (!wpc_frames_to_ticks(c->buffer_frames, c->out_rate, &bound)) bound = UINT64_MAX;
                if (wpc_abs_diff_i64(phase, prev_phase) > bound) {
                    if (qpc <= c->prev.qpc) {
                        if (!wpc_note_bad(c, frames, &counted_bad, &counted_err)) return wpc_enter_fallback(c);
                        spike_rejected = true;
                        override_phase = prev_phase;
                    } else if (c->phase_spike_streak < 2) {
                        c->phase_spike_streak++;
                        if (!counted_err) {
                            counted_err = true;
                            c->timestamp_errors = wpc_sat_add_u64(c->timestamp_errors, 1);
                        }
                        spike_rejected = true;
                        override_phase = prev_phase;
                    } else {
                        /* Persistent phase step past buffer duration: re-anchor. */
                        wpc_clear_phase(c);
                        if (!counted_err) {
                            counted_err = true;
                            c->timestamp_errors = wpc_sat_add_u64(c->timestamp_errors, 1);
                        }
                        reanchored = true;
                    }
                } else {
                    c->phase_spike_streak = 0;
                }
            }
            int64_t filtered = phase;
            if (spike_rejected) {
                filtered = override_phase;
            } else {
                c->phases[c->phase_next] = phase;
                c->phase_next = (uint8_t)((c->phase_next + 1u) % WPC_PHASE_WIN);
                if (c->phase_count < WPC_PHASE_WIN) c->phase_count++;
                /* Use raw phase until the full 5-sample window exists so an
                 * even-sized partial median never biases startup or post-gap. */
                if (c->phase_count == WPC_PHASE_WIN) filtered = wpc_median5(c->phases);
            }
            int64_t base_plus = 0;
            if (!wpc_add_i64(first, (int64_t)elapsed_u, &base_plus) ||
                !wpc_add_i64(base_plus, filtered, &out_ticks)) return WPC_ERR;
            if (out_ticks < 0) out_ticks = 0;
            if (spike_rejected) {
                uint64_t q = 0;
                if (wpc_mul_div_u64((uint64_t)out_ticks, WPC_HNS, WPC_TICKS, false, &q)) {
                    stored_qpc = q;
                }
            }
        } else {
            /* Loopback may go idle while its render endpoint is silent; keep raw. */
            out_ticks = raw_ticks;
        }
    } else {
        int64_t seg_debt = 0;
        if (c->has_prev) {
            if (flagged_disc || position <= c->prev.position || position < anchor) {
                reanchored = true;
            } else {
                uint64_t elapsed_out = 0;
                if (!wpc_mul_div_u64(position - anchor, c->out_rate, c->native_rate, false, &elapsed_out) ||
                    elapsed_out > (uint64_t)INT64_MAX || out_before > (uint64_t)INT64_MAX) {
                    return WPC_ERR;
                }
                int64_t debt = (int64_t)elapsed_out - (int64_t)out_before;
                if (has_exp_debt) {
                    if (wpc_abs_diff_i64(debt, exp_debt) > 2u) {
                        reanchored = true;
                    } else {
                        seg_debt = debt - exp_debt;
                    }
                } else if (wpc_abs_diff_i64(debt, 0) > (uint64_t)c->buffer_frames) {
                    reanchored = true;
                } else {
                    has_lookahead = true;
                    lookahead = debt;
                    has_exp_debt = true;
                    exp_debt = debt;
                }
            }
        }
        if (reanchored) {
            if (!counted_err) {
                counted_err = true;
                c->timestamp_errors = wpc_sat_add_u64(c->timestamp_errors, 1);
            }
            anchor = position;
            out_before = 0;
            has_exp_debt = has_lookahead;
            exp_debt = 0;
            seg_debt = 0;
        }
        if (qpc_extrapolated) {
            uint64_t adv_ticks = 0;
            if (!wpc_frames_to_ticks(c->prev.frames, c->out_rate, &adv_ticks) ||
                adv_ticks > (uint64_t)INT64_MAX) return WPC_ERR;
            if (!adv_ticks) adv_ticks = 1;
            if (!wpc_add_i64(c->prev.ticks, (int64_t)adv_ticks, &out_ticks)) return WPC_ERR;
        } else {
            int64_t total_off = (has_lookahead ? lookahead : 0) + seg_debt;
            uint64_t abs_off = wpc_abs_diff_i64(total_off, 0);
            uint64_t off_ticks = 0;
            if (!wpc_frames_to_ticks(abs_off, c->out_rate, &off_ticks) ||
                off_ticks > (uint64_t)INT64_MAX) return WPC_ERR;
            int64_t signed_off = total_off < 0 ? -(int64_t)off_ticks : (int64_t)off_ticks;
            int64_t corrected = 0;
            if (!wpc_sub_i64(raw_ticks, signed_off, &corrected)) return WPC_ERR;
            if (corrected < 0) {
                if (!wpc_note_bad(c, frames, &counted_bad, &counted_err)) return wpc_enter_fallback(c);
                if (c->has_prev) {
                    uint64_t adv_ticks = 0;
                    if (!wpc_frames_to_ticks(c->prev.frames, c->out_rate, &adv_ticks) ||
                        adv_ticks > (uint64_t)INT64_MAX) return WPC_ERR;
                    if (!adv_ticks) adv_ticks = 1;
                    if (!wpc_add_i64(c->prev.ticks, (int64_t)adv_ticks, &out_ticks)) return WPC_ERR;
                } else {
                    out_ticks = 0;
                }
            } else {
                out_ticks = corrected;
            }
        }
        if (reanchored && !qpc_extrapolated && c->has_prev) {
            gap = wpc_ticks_gap_frames(c->prev.ticks, c->prev.frames, out_ticks, c->out_rate);
        }
    }

    if (c->has_prev && out_ticks <= c->prev.ticks) {
        if (!wpc_note_bad(c, frames, &counted_bad, &counted_err)) return wpc_enter_fallback(c);
        uint64_t advance = wpc_sat_add_u64(c->prev.frames, gap);
        uint64_t adv_ticks = 0;
        if (!wpc_frames_to_ticks(advance, c->out_rate, &adv_ticks) ||
            adv_ticks > (uint64_t)INT64_MAX) return WPC_ERR;
        if (!adv_ticks) adv_ticks = 1;
        if (!wpc_add_i64(c->prev.ticks, (int64_t)adv_ticks, &out_ticks)) return WPC_ERR;
        uint64_t step_hns = wpc_frames_to_100ns(advance, c->out_rate);
        if (!step_hns) step_hns = 1;
        uint64_t min_qpc = wpc_sat_add_u64(c->prev.qpc, step_hns);
        if (stored_qpc < min_qpc) stored_qpc = min_qpc;
    }

    if (!counted_bad) c->bad_timestamp_frames = 0;
    if (reanchored) c->reanchors = wpc_sat_add_u64(c->reanchors, 1);
    if (out_before > UINT64_MAX - (uint64_t)frames) return WPC_ERR;
    if (same_rate && c->filter_phase) {
        if (!qpc_extrapolated && wpc_abs_diff_i64(out_ticks, raw_ticks) > WPC_TWO_MS_TICKS) {
            c->qpc_corrections = wpc_sat_add_u64(c->qpc_corrections, 1);
        }
        c->has_first_ticks = true;
        c->first_ticks = has_first ? first_ticks : raw_ticks;
    }
    c->has_anchor = true;
    c->anchor = anchor;
    c->output_frames = out_before + (uint64_t)frames;
    c->has_src_lookahead = has_lookahead;
    c->src_lookahead = lookahead;
    c->has_expected_debt = has_exp_debt;
    c->expected_debt = exp_debt;
    c->has_prev = true;
    c->prev = (WpcPacket){ position, stored_qpc, out_ticks, frames };
    *out_pts = (uint64_t)out_ticks;
    if (out_gap) *out_gap = gap;
    if (out_reanchored) *out_reanchored = reanchored;
    return WPC_OK;
}

static inline bool wpc_self_test(void) {
    const uint64_t base = 1000000000ULL; /* 100 s in 100 ns units */
    const uint64_t base_ticks = 100ULL * WPC_TICKS;
    const uint64_t pkt_ticks = 480ULL * 2940ULL; /* 10 ms */
    uint64_t pts = 0, gap = 0;
    bool re = false;

    /* 1. Rejects 1-2 packet +3 ms phase spikes on contiguous native 48 kHz mic. */
    WpcClock c;
    wpc_init(&c, 48000, 48000, 480, true);
    for (uint64_t n = 0; n < 12; ++n) {
        uint64_t spike = (n == 6 || n == 7) ? 30000ULL : 0ULL;
        if (wpc_step(&c, 480, n * 480, base + n * 100000ULL + spike, 0, &pts, &gap, &re) != WPC_OK) return false;
        if (pts != base_ticks + n * pkt_ticks || gap != 0 || re) return false;
    }
    if (c.qpc_corrections != 2 || c.output_frames != 12 * 480) return false;

    /* 2. Raw startup (<5 packets) and real position gap re-anchors phase window. */
    wpc_init(&c, 48000, 48000, 1440, true);
    for (uint64_t n = 0; n < 4; ++n) {
        uint64_t q = base + n * 100000ULL + (n == 1 ? 30000ULL : 0ULL);
        uint64_t want = 0;
        if (!wpc_mul_div_u64(q, WPC_TICKS, WPC_HNS, false, &want)) return false;
        if (wpc_step(&c, 480, n * 480, q, 0, &pts, &gap, &re) != WPC_OK || pts != want) return false;
    }
    if (wpc_step(&c, 480, 5 * 480, base + 500000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (gap != 480 || pts != base_ticks + 5 * pkt_ticks || c.phase_count != 1) return false;

    /* 3. Tracks +/-100 ppm drift instead of free-running. */
    wpc_init(&c, 48000, 48000, 480, true);
    for (uint64_t n = 0; n < 1000; ++n) {
        uint64_t q = base + n * 100000ULL + n * 10ULL;
        uint64_t want = 0;
        if (!wpc_mul_div_u64(q, WPC_TICKS, WPC_HNS, false, &want)) return false;
        if (wpc_step(&c, 480, n * 480, q, 0, &pts, &gap, &re) != WPC_OK || gap != 0) return false;
        /* 2 us lag from 5-sample median at 100 ppm over 10 ms packets (~283 ticks). */
        if (wpc_abs_diff_i64((int64_t)pts, (int64_t)want) > 300u) return false;
    }

    /* 4. Non-advancing QPC, >buffer spike rejection without poisoning prev.qpc,
     *    persistent 3-packet step re-anchor, and backward position re-anchor. */
    wpc_init(&c, 48000, 48000, 480, true);
    for (uint64_t n = 0; n < 5; ++n) {
        if (wpc_step(&c, 480, n * 480, base + n * 100000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    }
    if (wpc_step(&c, 480, 5 * 480, base + 400000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 5 * pkt_ticks || c.timestamp_errors != 0) return false;
    if (wpc_step(&c, 480, 6 * 480, base + 10000000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 6 * pkt_ticks || c.timestamp_errors != 1) return false;
    if (wpc_step(&c, 480, 7 * 480, base + 700000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 7 * pkt_ticks) return false;
    /* Backward position re-anchors. */
    if (wpc_step(&c, 480, 0, base + 800000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 8 * pkt_ticks || !re || c.reanchors != 1) return false;
    /* Persistent >buffer step re-anchors on the 3rd packet. */
    wpc_init(&c, 48000, 48000, 480, true);
    for (uint64_t n = 0; n < 5; ++n) {
        if (wpc_step(&c, 480, n * 480, base + n * 100000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    }
    for (uint64_t n = 5; n < 8; ++n) {
        if (wpc_step(&c, 480, n * 480, base + n * 100000ULL + 500000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
        if (n < 7 && (re || pts != base_ticks + n * pkt_ticks)) return false;
        if (n == 7 && (!re || pts != base_ticks + (n + 5) * pkt_ticks)) return false;
    }

    /* 5. Invalid startup packets skipped; mid-stream errors extrapolate up to 1 s,
     *    then return WPC_FALLBACK continuously and re-anchor when valid QPC returns. */
    wpc_init(&c, 48000, 48000, 480, true);
    if (wpc_step(&c, 480, 0, 0, 0, &pts, &gap, &re) != WPC_SKIP) return false;
    if (wpc_step(&c, 480, 480, base, WPC_FLAG_TS_ERROR, &pts, &gap, &re) != WPC_SKIP) return false;
    if (c.has_prev) return false;
    if (wpc_step(&c, 480, 960, base + 200000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 2 * pkt_ticks) return false;
    for (uint64_t n = 1; n <= 100; ++n) {
        if (wpc_step(&c, 480, 960 + n * 480, 0, WPC_FLAG_TS_ERROR, &pts, &gap, &re) != WPC_OK) return false;
        if (pts != base_ticks + (2 + n) * pkt_ticks || c.prev.qpc == 0) return false;
    }
    if (wpc_step(&c, 480, 960 + 101 * 480, 0, 0, &pts, &gap, &re) != WPC_FALLBACK) return false;
    if (wpc_step(&c, 480, 960 + 102 * 480, 0, WPC_FLAG_TS_ERROR, &pts, &gap, &re) != WPC_FALLBACK) return false;
    if (wpc_step(&c, 480, 960 + 103 * 480, base + 10500000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 105 * pkt_ticks || c.bad_timestamp_frames != 0) return false;
    /* A stuck timestamp stays in fallback until it advances. */
    for (uint64_t n = 104; n < 400; ++n) {
        WpcStatus st = wpc_step(&c, 480, 960 + n * 480, base + 10500000ULL, 0, &pts, &gap, &re);
        if (st != (n < 204 ? WPC_OK : WPC_FALLBACK)) return false;
    }
    if (wpc_step(&c, 480, 960 + 400 * 480, base + 40200000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    wpc_init(&c, 48000, 48000, 480, true);
    if (wpc_step(&c, 480, 960 + 103 * 480, base + 10500000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    /* Wrapped/overflowing QPC near 2^64 is treated as invalid (extrapolated, then fallback). */
    const uint64_t wrapped_qpc = 0xfffe000c2b7a66e0ULL;
    if (wpc_qpc_to_ticks(wrapped_qpc, NULL)) return false;
    if (wpc_step(&c, 480, 960 + 104 * 480, wrapped_qpc, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + 106 * pkt_ticks) return false;
    /* Mid-stream wrapped QPC on a normal stream is not latched as a bias. */
    if (wpc_rebase_qpc(&c, wrapped_qpc, 0, base + 10700000ULL) != 0 || c.has_qpc_bias) return false;
    /* Persistent wrapped-bias QPC from startup rebases via unsigned deltas. */
    WpcClock bc;
    wpc_init(&bc, 48000, 48000, 480, true);
    for (uint64_t n = 0; n < 8; ++n) {
        uint64_t host = base + n * 100000ULL;
        uint64_t rq = wpc_rebase_qpc(&bc, wrapped_qpc + n * 100000ULL, 0, host + (n == 5 ? 90000ULL : 0ULL));
        if (rq != host) return false;
        if (wpc_step(&bc, 480, n * 480, rq, 0, &pts, &gap, &re) != WPC_OK) return false;
        if (pts != base_ticks + n * pkt_ticks) return false;
    }
    /* Stuck UINT64_MAX diverges >1 s from host QPC and returns 0. */
    if (wpc_rebase_qpc(&bc, wrapped_qpc, 0, base + 20000000ULL) != 0) return false;

    /* 6. Resampled (24 kHz -> 48 kHz) preserves initial SRC lookahead across discontinuity. */
    wpc_init(&c, 24000, 48000, 1440, true);
    if (wpc_step(&c, 480, 0, base, 0, &pts, &gap, &re) != WPC_OK || pts != base_ticks) return false;
    /* 271 native frames = 542 out frames -> debt = 542 - 480 = 62 frames. */
    if (wpc_step(&c, 480, 271, base + 100000ULL, 0, &pts, &gap, &re) != WPC_OK) return false;
    if (pts != base_ticks + pkt_ticks - 62ULL * 2940ULL || !c.has_src_lookahead || c.src_lookahead != 62) return false;
    /* Flagged discontinuity re-anchors without losing lookahead. */
    if (wpc_step(&c, 480, 1000, base + 400000ULL, WPC_FLAG_DISCONT, &pts, &gap, &re) != WPC_OK) return false;
    if (!re || pts != base_ticks + 4 * pkt_ticks - 62ULL * 2940ULL) return false;

    /* 7. Loopback (filter_phase=false) keeps raw QPC and extrapolates transient errors. */
    wpc_init(&c, 48000, 48000, 480, false);
    for (uint64_t n = 0; n < 6; ++n) {
        uint64_t q = base + n * 100000ULL + (n == 5 ? 30000ULL : 0ULL);
        uint64_t want = 0;
        if (!wpc_mul_div_u64(q, WPC_TICKS, WPC_HNS, false, &want)) return false;
        if (wpc_step(&c, 480, n * 480, q, 0, &pts, &gap, &re) != WPC_OK || pts != want) return false;
    }
    return true;
}

#endif /* BLOOD_WASAPI_PACKET_CLOCK_H */
