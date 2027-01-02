#include "process_clock.h"
#include <math.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

static const GUID lb_capture_iid = {0xc8adbd64,0xe71e,0x48a0,{0xa4,0xde,0x18,0x5c,0x39,0x5c,0xd3,0x17}};
static const uint8_t LB_MAGIC[4] = { 'I', 'S', 'A', 'P' };
static const uint8_t LB_INIT_MAGIC[4] = { 'I', 'S', 'A', 'I' };
enum { LB_VERSION = 2, LB_MAX_ERR = 4096 };

static void put_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xffu);
    p[1] = (uint8_t)((v >> 8) & 0xffu);
    p[2] = (uint8_t)((v >> 16) & 0xffu);
    p[3] = (uint8_t)((v >> 24) & 0xffu);
}

static void put_u64_le(uint8_t *p, uint64_t v) {
    put_u32_le(p, (uint32_t)(v & 0xffffffffu));
    put_u32_le(p + 4, (uint32_t)(v >> 32));
}

static uint32_t get_u32_le(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) | ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}

static uint64_t get_u64_le(const uint8_t *p) {
    return (uint64_t)get_u32_le(p) | ((uint64_t)get_u32_le(p + 4) << 32);
}

static bool write_all(HANDLE h, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    while (len > 0) {
        DWORD chunk = len > 65536u ? 65536u : (DWORD)len;
        DWORD wrote = 0;
        if (!WriteFile(h, p, chunk, &wrote, NULL) || wrote == 0) return false;
        p += wrote;
        len -= wrote;
    }
    return true;
}

static bool read_exact_cancel(HANDLE h, void *buf, size_t len, const _Atomic bool *closing) {
    uint8_t *p = (uint8_t *)buf;
    while (len > 0) {
        if (closing && atomic_load_explicit(closing, memory_order_acquire)) return false;
        DWORD chunk = len > 65536u ? 65536u : (DWORD)len;
        DWORD got = 0;
        if (!ReadFile(h, p, chunk, &got, NULL) || got == 0) return false;
        p += got;
        len -= got;
    }
    return true;
}

static bool read_exact(HANDLE h, void *buf, size_t len) {
    return read_exact_cancel(h, buf, len, NULL);
}

static bool write_startup_ok(HANDLE out) {
    uint8_t hdr[6] = { 'I', 'S', 'A', 'P', LB_VERSION, 0 };
    return write_all(out, hdr, sizeof hdr);
}

static void write_startup_err(HANDLE out, const char *msg) {
    size_t n = strlen(msg);
    if (n > LB_MAX_ERR) n = LB_MAX_ERR;
    uint8_t hdr[10] = { 'I', 'S', 'A', 'P', LB_VERSION, 1, 0, 0, 0, 0 };
    put_u32_le(hdr + 6, (uint32_t)n);
    if (write_all(out, hdr, sizeof hdr) && n > 0) (void)write_all(out, msg, n);
}

static int read_startup(HANDLE in, bool exclude, const _Atomic bool *closing) {
    uint8_t hdr[6] = {0};
    int def_err = exclude ? WASAPI_UNSUPPORTED : WASAPI_DEVICE;
    if (!read_exact_cancel(in, hdr, sizeof hdr, closing)) return def_err;
    if (memcmp(hdr, LB_MAGIC, 4) != 0 || hdr[4] != LB_VERSION) return def_err;
    if (hdr[5] == 0) return 0;
    if (hdr[5] == 1) {
        uint8_t lbuf[4] = {0};
        if (!read_exact_cancel(in, lbuf, 4, closing)) return def_err;
        uint32_t n = get_u32_le(lbuf);
        if (n > LB_MAX_ERR) n = LB_MAX_ERR;
        char msg[LB_MAX_ERR + 1];
        if (n > 0 && !read_exact_cancel(in, msg, n, closing)) return def_err;
        msg[n] = '\0';
        if (strncmp(msg, "UNSUPPORTED:", 12) == 0) return WASAPI_UNSUPPORTED;
        if (strncmp(msg, "INVALID:", 8) == 0) return WASAPI_INVALID;
        if (strncmp(msg, "CAPACITY:", 9) == 0) return WASAPI_CAPACITY;
        return def_err;
    }
    return def_err;
}

/* --- Bounded 64-slot helper packet queue --- */

typedef struct {
    LbPacket pkt;
    float *samples;
    size_t cap; /* in floats */
} LbSlot;

typedef struct {
    LbSlot slots[LB_RING_SLOTS];
    size_t head;
    size_t len;
    uint64_t dropped;
    bool eof;
    int err_rc;
} LbQueue;

static void lbq_free(LbQueue *q) {
    for (size_t i = 0; i < LB_RING_SLOTS; ++i) free(q->slots[i].samples);
    memset(q, 0, sizeof *q);
}

static bool lbq_push(LbQueue *q, LbPacket pkt, const float *samples) {
    size_t nfloats = (size_t)pkt.frames * 2u;
    bool dropped = false;
    if (q->len == LB_RING_SLOTS) {
        q->head = (q->head + 1u) % LB_RING_SLOTS;
        q->len -= 1u;
        q->slots[q->head].pkt.flags |= AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY;
        q->dropped += 1u;
        dropped = true;
    }
    size_t idx = (q->head + q->len) % LB_RING_SLOTS;
    LbSlot *sl = &q->slots[idx];
    if (samples && nfloats > sl->cap) {
        float *grown = realloc(sl->samples, nfloats * sizeof(float));
        if (!grown) {
            q->err_rc = WASAPI_CAPACITY;
            return dropped;
        }
        sl->samples = grown;
        sl->cap = nfloats;
    }
    sl->pkt = pkt;
    if (samples) {
        memcpy(sl->samples, samples, nfloats * sizeof(float));
    } else if (nfloats > 0) {
        /* Mark silent packet cleanly without allocating. */
        sl->pkt.flags |= AUDCLNT_BUFFERFLAGS_SILENT;
    }
    q->len += 1u;
    return dropped;
}

static int lbq_pop(LbQueue *q, LbPacket *pkt, float *dst, uint64_t *out_dropped, int *out_rc, bool exclude) {
    if (out_dropped) { *out_dropped = q->dropped; q->dropped = 0; }
    if (q->len > 0) {
        LbSlot *sl = &q->slots[q->head];
        *pkt = sl->pkt;
        size_t nfloats = (size_t)pkt->frames * 2u;
        if ((pkt->flags & AUDCLNT_BUFFERFLAGS_SILENT) || !sl->samples) {
            memset(dst, 0, nfloats * sizeof(float));
        } else {
            memcpy(dst, sl->samples, nfloats * sizeof(float));
        }
        q->head = (q->head + 1u) % LB_RING_SLOTS;
        q->len -= 1u;
        return 1;
    }
    if (q->err_rc != 0) {
        if (out_rc) *out_rc = q->err_rc;
        return -1;
    }
    if (q->eof) {
        if (out_rc) *out_rc = exclude ? WASAPI_UNSUPPORTED : WASAPI_DEVICE;
        return -1;
    }
    return 0;
}

/* --- Parent-side LbHelper --- */

struct LbHelper {
    HANDLE job;
    HANDLE proc;
    HANDLE in_wr;
    HANDLE out_rd;
    HANDLE wake_ev;
    HANDLE ready_ev;
    HANDLE reader;
    bool exclude;
    _Atomic bool closing;
    _Atomic int startup_rc;
    CRITICAL_SECTION lock;
    LbQueue q;
};

static void reader_finish(LbHelper *h, int err_rc, bool eof) {
    EnterCriticalSection(&h->lock);
    if (err_rc != 0 && h->q.err_rc == 0) h->q.err_rc = err_rc;
    if (eof) h->q.eof = true;
    LeaveCriticalSection(&h->lock);
    SetEvent(h->wake_ev);
}

static void run_pipe_reader(HANDLE in, LbHelper *h) {
    int def_err = h->exclude ? WASAPI_UNSUPPORTED : WASAPI_DEVICE;
    uint8_t *raw = malloc(960u * sizeof(float));
    float *pcm = malloc(960u * sizeof(float));
    size_t cap_floats = (raw && pcm) ? 960u : 0;
    if (!raw || !pcm) {
        free(raw); free(pcm);
        reader_finish(h, WASAPI_CAPACITY, true);
        return;
    }
    uint64_t pending_nf = 0;
    for (;;) {
        uint8_t tag = 0;
        if (!read_exact_cancel(in, &tag, 1, &h->closing)) {
            reader_finish(h, def_err, true);
            break;
        }
        if (tag == 1) {
            uint8_t hdr[20];
            if (!read_exact_cancel(in, hdr, sizeof hdr, &h->closing)) { reader_finish(h, def_err, true); break; }
            uint32_t frames = get_u32_le(hdr);
            uint32_t flags = get_u32_le(hdr + 4);
            uint64_t qpc = get_u64_le(hdr + 8);
            uint32_t payload = get_u32_le(hdr + 16);
            if (frames == 0 || frames > PC_MAX_FRAMES ||
                (payload != 0 && payload != frames * 8u)) {
                reader_finish(h, def_err, true);
                break;
            }
            uint64_t nf = pending_nf;
            pending_nf = 0;
            const float *src = NULL;
            if (payload > 0) {
                size_t nfloats = (size_t)frames * 2u;
                if (nfloats > cap_floats) {
                    uint8_t *nr = realloc(raw, nfloats * sizeof(float));
                    if (!nr) { reader_finish(h, WASAPI_CAPACITY, true); break; }
                    raw = nr;
                    float *np = realloc(pcm, nfloats * sizeof(float));
                    if (!np) { reader_finish(h, WASAPI_CAPACITY, true); break; }
                    pcm = np;
                    cap_floats = nfloats;
                }
                if (!read_exact_cancel(in, raw, payload, &h->closing)) { reader_finish(h, def_err, true); break; }
                for (size_t i = 0; i < nfloats; ++i) {
                    float v;
                    memcpy(&v, raw + i * 4u, 4u);
                    if (isfinite(v)) {
                        pcm[i] = v;
                    } else {
                        pcm[i] = 0.0f;
                        if (nf < UINT64_MAX) ++nf;
                    }
                }
                src = pcm;
            } else {
                flags |= AUDCLNT_BUFFERFLAGS_SILENT;
            }
            LbPacket pkt = { frames, flags, qpc, nf };
            EnterCriticalSection(&h->lock);
            (void)lbq_push(&h->q, pkt, src);
            int qerr = h->q.err_rc;
            LeaveCriticalSection(&h->lock);
            SetEvent(h->wake_ev);
            if (qerr != 0) break;
        } else if (tag == 2) {
            reader_finish(h, 0, true);
            break;
        } else if (tag == 3) {
            /* Report immediately without blocking on the unused error payload. */
            reader_finish(h, def_err, true);
            break;
        } else if (tag == 4) {
            uint8_t cbuf[4];
            if (!read_exact_cancel(in, cbuf, 4, &h->closing)) { reader_finish(h, def_err, true); break; }
            uint32_t c = get_u32_le(cbuf);
            pending_nf = (UINT64_MAX - pending_nf < c) ? UINT64_MAX : (pending_nf + c);
        } else {
            reader_finish(h, def_err, true);
            break;
        }
    }
    free(raw);
    free(pcm);
}

static DWORD WINAPI lb_reader_thread(void *arg) {
    LbHelper *h = (LbHelper *)arg;
    int rc = read_startup(h->out_rd, h->exclude, &h->closing);
    atomic_store(&h->startup_rc, rc);
    SetEvent(h->ready_ev);
    if (rc == 0 && !atomic_load_explicit(&h->closing, memory_order_acquire)) {
        blood_wasapi_realtime(2666667, 1333333, 2666667);
        run_pipe_reader(h->out_rd, h);
        blood_wasapi_revert();
    }
    return 0;
}

int lb_helper_spawn(DWORD target_pid, bool exclude, HANDLE stop_ev,
                    HANDLE extra_stop_ev, LbHelper **out) {
    *out = NULL;
    int def_err = exclude ? WASAPI_UNSUPPORTED : WASAPI_DEVICE;
    if (target_pid == 0) return WASAPI_INVALID;

    WCHAR *wexe = wasapi_self_exe_alloc();
    if (!wexe || wcschr(wexe, L'"') != NULL) { free(wexe); return def_err; }
    size_t wlen = wcslen(wexe);
    static const WCHAR suffix[] = L"\" --process-loopback";
    size_t cmd_chars = 1u + wlen + (sizeof suffix / sizeof(WCHAR));
    WCHAR *cmdline = malloc(cmd_chars * sizeof(WCHAR));
    if (!cmdline) { free(wexe); return WASAPI_CAPACITY; }
    cmdline[0] = L'"';
    memcpy(cmdline + 1, wexe, wlen * sizeof(WCHAR));
    memcpy(cmdline + 1 + wlen, suffix, sizeof suffix);

    HANDLE job = CreateJobObjectW(NULL, NULL);
    if (!job) { free(wexe); free(cmdline); return def_err; }
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION jli;
    memset(&jli, 0, sizeof jli);
    jli.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!SetHandleInformation(job, HANDLE_FLAG_INHERIT, 0) ||
        !SetInformationJobObject(job, JobObjectExtendedLimitInformation, &jli, sizeof jli)) {
        CloseHandle(job); free(wexe); free(cmdline); return def_err;
    }

    SECURITY_ATTRIBUTES sa = { sizeof sa, NULL, FALSE };
    HANDLE in_rd = NULL, in_wr = NULL, out_rd = NULL, out_wr = NULL;
    if (!CreatePipe(&in_rd, &in_wr, &sa, 4096) ||
        !CreatePipe(&out_rd, &out_wr, &sa, 65536)) {
        if (in_rd) CloseHandle(in_rd);
        if (in_wr) CloseHandle(in_wr);
        if (out_rd) CloseHandle(out_rd);
        if (out_wr) CloseHandle(out_wr);
        CloseHandle(job); free(wexe); free(cmdline);
        return def_err;
    }
    SECURITY_ATTRIBUTES nul_sa = { sizeof nul_sa, NULL, TRUE };
    HANDLE nul_err = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                                 &nul_sa, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (nul_err == INVALID_HANDLE_VALUE ||
        !SetHandleInformation(in_rd, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) ||
        !SetHandleInformation(out_wr, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)) {
        if (nul_err != INVALID_HANDLE_VALUE) CloseHandle(nul_err);
        CloseHandle(in_rd); CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(out_wr);
        CloseHandle(job); free(wexe); free(cmdline);
        return def_err;
    }

    /* Minimal environment: forward only SystemRoot so system DLLs load without leaking secrets. */
    WCHAR min_env[4128];
    WCHAR sysroot[4096];
    DWORD sr_len = GetEnvironmentVariableW(L"SystemRoot", sysroot, 4096);
    if (sr_len > 0 && sr_len < 4096) {
        static const WCHAR sr_key[] = L"SystemRoot=";
        memcpy(min_env, sr_key, 11u * sizeof(WCHAR));
        memcpy(min_env + 11, sysroot, (size_t)sr_len * sizeof(WCHAR));
        min_env[11 + sr_len] = 0;
        min_env[12 + sr_len] = 0;
    } else {
        min_env[0] = 0;
        min_env[1] = 0;
    }

    HANDLE inherit_list[3] = { in_rd, out_wr, nul_err };
    SIZE_T attr_size = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &attr_size);
    LPPROC_THREAD_ATTRIBUTE_LIST attr = attr_size ? malloc(attr_size) : NULL;
    BOOL spawned = FALSE;
    PROCESS_INFORMATION pi;
    memset(&pi, 0, sizeof pi);
    if (attr && InitializeProcThreadAttributeList(attr, 1, 0, &attr_size)) {
        if (UpdateProcThreadAttribute(attr, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                      inherit_list, sizeof inherit_list, NULL, NULL)) {
            STARTUPINFOEXW si;
            memset(&si, 0, sizeof si);
            si.StartupInfo.cb = sizeof si;
            si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            si.StartupInfo.hStdInput = in_rd;
            si.StartupInfo.hStdOutput = out_wr;
            si.StartupInfo.hStdError = nul_err;
            si.lpAttributeList = attr;
            DWORD cflags = CREATE_SUSPENDED | CREATE_NO_WINDOW |
                           CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
            spawned = CreateProcessW(wexe, cmdline, NULL, NULL, TRUE, cflags,
                                     min_env, NULL, &si.StartupInfo, &pi);
        }
        DeleteProcThreadAttributeList(attr);
    }
    free(attr);
    free(wexe);
    free(cmdline);
    /* Close child-side pipe ends in the parent immediately. */
    CloseHandle(in_rd);
    CloseHandle(out_wr);
    CloseHandle(nul_err);

    if (!spawned) {
        CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(job);
        return def_err;
    }
    /* Assign to the kill-on-close job before resuming a single instruction. */
    if (!AssignProcessToJobObject(job, pi.hProcess) || ResumeThread(pi.hThread) == (DWORD)-1) {
        TerminateProcess(pi.hProcess, 1);
        CloseHandle(pi.hThread); CloseHandle(pi.hProcess);
        CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(job);
        return def_err;
    }
    CloseHandle(pi.hThread);

    LbHelper *h = calloc(1, sizeof *h);
    if (!h) {
        TerminateJobObject(job, 1);
        CloseHandle(pi.hProcess); CloseHandle(in_wr); CloseHandle(out_rd); CloseHandle(job);
        return WASAPI_CAPACITY;
    }
    h->job = job;
    h->proc = pi.hProcess;
    h->in_wr = in_wr;
    h->out_rd = out_rd;
    h->exclude = exclude;
    atomic_init(&h->closing, false);
    atomic_init(&h->startup_rc, def_err);
    InitializeCriticalSection(&h->lock);
    h->wake_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    h->ready_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!h->wake_ev || !h->ready_ev) {
        lb_helper_close(h, false);
        return WASAPI_CAPACITY;
    }

    uint8_t init_msg[12];
    memcpy(init_msg, LB_INIT_MAGIC, 4);
    put_u32_le(init_msg + 4, (uint32_t)target_pid);
    put_u32_le(init_msg + 8, exclude ? 1u : 0u);
    if (!write_all(h->in_wr, init_msg, sizeof init_msg)) {
        lb_helper_close(h, false);
        return def_err;
    }

    h->reader = CreateThread(NULL, 0, lb_reader_thread, h, 0, NULL);
    if (!h->reader) {
        lb_helper_close(h, false);
        return WASAPI_CAPACITY;
    }

    HANDLE waits[3];
    DWORD nw = 0;
    waits[nw++] = h->ready_ev;
    if (stop_ev) waits[nw++] = stop_ev;
    if (extra_stop_ev) waits[nw++] = extra_stop_ev;
    DWORD w = WaitForMultipleObjects(nw, waits, FALSE, LB_STARTUP_MS);
    if (w != WAIT_OBJECT_0) {
        lb_helper_close(h, false);
        return def_err;
    }
    int rc = atomic_load(&h->startup_rc);
    if (rc != 0) {
        lb_helper_close(h, false);
        return rc;
    }
    *out = h;
    return 0;
}

HANDLE lb_helper_event(const LbHelper *h) {
    return h ? h->wake_ev : NULL;
}

int lb_helper_pop(LbHelper *h, LbPacket *pkt, float *dst, uint64_t *out_dropped, int *out_rc) {
    EnterCriticalSection(&h->lock);
    int r = lbq_pop(&h->q, pkt, dst, out_dropped, out_rc, h->exclude);
    LeaveCriticalSection(&h->lock);
    return r;
}

void lb_helper_close(LbHelper *h, bool graceful) {
    if (!h) return;
    if (h->in_wr) { CloseHandle(h->in_wr); h->in_wr = NULL; }
    if (h->proc) {
        if (!graceful || WaitForSingleObject(h->proc, LB_EXIT_GRACE_MS) != WAIT_OBJECT_0) {
            if (h->job) (void)TerminateJobObject(h->job, 1);
            (void)TerminateProcess(h->proc, 1);
            (void)WaitForSingleObject(h->proc, 2000);
        }
        CloseHandle(h->proc);
        h->proc = NULL;
    }
    if (h->job) { CloseHandle(h->job); h->job = NULL; }
    if (h->reader) {
        atomic_store_explicit(&h->closing, true, memory_order_release);
        while (WaitForSingleObject(h->reader, 20) == WAIT_TIMEOUT) {
            (void)CancelSynchronousIo(h->reader);
        }
        CloseHandle(h->reader);
        h->reader = NULL;
    }
    if (h->out_rd) { CloseHandle(h->out_rd); h->out_rd = NULL; }
    if (h->ready_ev) { CloseHandle(h->ready_ev); h->ready_ev = NULL; }
    if (h->wake_ev) { CloseHandle(h->wake_ev); h->wake_ev = NULL; }
    lbq_free(&h->q);
    DeleteCriticalSection(&h->lock);
    free(h);
}

/* --- Child-side `--process-loopback` entry point --- */

typedef struct {
    HANDLE in_h;
    HANDLE stop_ev;
} EofWatch;

static DWORD WINAPI stdin_eof_thread(void *arg) {
    EofWatch *ew = (EofWatch *)arg;
    uint8_t b = 0;
    DWORD got = 0;
    (void)ReadFile(ew->in_h, &b, 1, &got, NULL);
    SetEvent(ew->stop_ev);
    return 0;
}

static bool write_helper_packet(HANDLE out, uint32_t frames, uint32_t flags,
                                uint64_t qpc, const uint8_t *payload, uint32_t payload_bytes,
                                uint32_t non_finite) {
    if (non_finite > 0) {
        uint8_t nf[5];
        nf[0] = 4;
        put_u32_le(nf + 1, non_finite);
        if (!write_all(out, nf, sizeof nf)) return false;
    }
    uint8_t hdr[21];
    hdr[0] = 1;
    put_u32_le(hdr + 1, frames);
    put_u32_le(hdr + 5, flags);
    put_u64_le(hdr + 9, qpc);
    put_u32_le(hdr + 17, payload_bytes);
    if (!write_all(out, hdr, sizeof hdr)) return false;
    if (payload_bytes > 0 && !write_all(out, payload, payload_bytes)) return false;
    return true;
}

uint8_t blood_wasapi_run_helper(void) {
    HANDLE in_h = GetStdHandle(STD_INPUT_HANDLE);
    HANDLE out_h = GetStdHandle(STD_OUTPUT_HANDLE);
    if (!in_h || in_h == INVALID_HANDLE_VALUE || !out_h || out_h == INVALID_HANDLE_VALUE) return 1;

    uint8_t init_msg[12] = {0};
    if (!read_exact(in_h, init_msg, sizeof init_msg)) return 0;
    if (memcmp(init_msg, LB_INIT_MAGIC, 4) != 0) {
        write_startup_err(out_h, "INVALID:bad init header");
        return 1;
    }
    DWORD pid = (DWORD)get_u32_le(init_msg + 4);
    uint32_t mode = get_u32_le(init_msg + 8);
    if (pid == 0 || mode > 1u) {
        write_startup_err(out_h, "INVALID:bad pid or mode");
        return 1;
    }
    bool exclude = mode == 1u;

    /* Defense in depth: in exclude mode the target must be a proven ancestor
     * of this helper (normally the parent daemon or its ancestor), so the
     * daemon's own audio and this helper's tree stay excluded. */
    HANDLE target_proc = NULL;
    if (exclude) {
        if (pid == GetCurrentProcessId()) {
            write_startup_err(out_h, "UNSUPPORTED:exclude helper self");
            return 1;
        }
        int vrc = wasapi_verify_exclude_pid(pid, &target_proc);
        if (vrc != 0) {
            write_startup_err(out_h, vrc == WASAPI_CAPACITY ? "CAPACITY:verify" : "UNSUPPORTED:exclude lineage");
            return 1;
        }
    } else {
        target_proc = OpenProcess(SYNCHRONIZE, FALSE, pid);
    }

    HANDLE stop_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE data_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    if (!stop_ev || !data_ev) {
        if (stop_ev) CloseHandle(stop_ev);
        if (data_ev) CloseHandle(data_ev);
        if (target_proc) CloseHandle(target_proc);
        write_startup_err(out_h, "CAPACITY:event");
        return 1;
    }
    static EofWatch ew;
    ew.in_h = in_h;
    ew.stop_ev = stop_ev;
    HANDLE watcher = CreateThread(NULL, 0, stdin_eof_thread, &ew, 0, NULL);
    if (!watcher) {
        CloseHandle(stop_ev); CloseHandle(data_ev);
        if (target_proc) CloseHandle(target_proc);
        write_startup_err(out_h, "CAPACITY:watcher");
        return 1;
    }

    HRESULT co = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    IAudioClient *client = NULL;
    IAudioCaptureClient *capture = NULL;
    uint8_t *scratch = NULL;
    size_t scratch_cap = 0;
    uint8_t exit_code = 1;

    if (FAILED(co)) {
        write_startup_err(out_h, exclude ? "UNSUPPORTED:com" : "DEVICE:com");
        goto done;
    }
    if (target_proc && WaitForSingleObject(target_proc, 0) != WAIT_TIMEOUT) {
        write_startup_err(out_h, exclude ? "UNSUPPORTED:target exited" : "DEVICE:target exited");
        goto done;
    }
    HRESULT hr = wasapi_process_client(pid, exclude, &client);
    if (FAILED(hr)) {
        const char *tag = (wasapi_unavailable(hr) && !exclude) ? "DEVICE:activate" : "UNSUPPORTED:activate";
        write_startup_err(out_h, tag);
        goto done;
    }
    WAVEFORMATEX fmt = { WAVE_FORMAT_IEEE_FLOAT, 2, PC_SAMPLE_RATE, PC_SAMPLE_RATE * 8, 8, 32, 0 };
    DWORD flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_LOOPBACK |
                  AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    if (FAILED(IAudioClient_Initialize(client, AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &fmt, NULL)) ||
        FAILED(IAudioClient_SetEventHandle(client, data_ev)) ||
        FAILED(IAudioClient_GetService(client, &lb_capture_iid, (void **)&capture))) {
        write_startup_err(out_h, "UNSUPPORTED:init");
        goto done;
    }
    blood_wasapi_realtime(2666667, 1333333, 2666667);
    if (FAILED(IAudioClient_Start(client))) {
        write_startup_err(out_h, exclude ? "UNSUPPORTED:start" : "DEVICE:start");
        goto done;
    }
    if (!write_startup_ok(out_h)) {
        exit_code = 0;
        goto stop_client;
    }

    scratch_cap = 480u * 8u;
    scratch = malloc(scratch_cap);
    if (!scratch) goto stop_client;

    /* In exclude mode, check target_proc ahead of data_ev so root exit stops
     * capture immediately without emitting another packet. */
    HANDLE waits[3] = { stop_ev, data_ev, target_proc };
    DWORD nw = target_proc ? 3u : 2u;
    DWORD proc_wait = WAIT_OBJECT_0 + 2u;
    if (exclude && target_proc) {
        waits[1] = target_proc;
        waits[2] = data_ev;
        proc_wait = WAIT_OBJECT_0 + 1u;
    }

    for (;;) {
        DWORD w = WaitForMultipleObjects(nw, waits, FALSE, INFINITE);
        if (w == WAIT_OBJECT_0) {
            uint8_t eof_tag = 2;
            (void)write_all(out_h, &eof_tag, 1);
            exit_code = 0;
            break;
        }
        if (w == WAIT_FAILED) break;
        bool exited = target_proc && w == proc_wait;
        if (exited && exclude) {
            uint8_t eof_tag = 2;
            (void)write_all(out_h, &eof_tag, 1);
            exit_code = 0;
            break;
        }
        bool ok = true;
        for (;;) {
            UINT32 next = 0;
            if (FAILED(IAudioCaptureClient_GetNextPacketSize(capture, &next))) { ok = false; break; }
            if (next == 0) break;
            if (next > PC_MAX_FRAMES) { ok = false; break; }
            BYTE *data = NULL;
            UINT32 frames = 0;
            DWORD pflags = 0;
            UINT64 pos = 0, qpc = 0;
            hr = IAudioCaptureClient_GetBuffer(capture, &data, &frames, &pflags, &pos, &qpc);
            if (FAILED(hr)) { ok = false; break; }
            if (hr == AUDCLNT_S_BUFFER_EMPTY || frames == 0) break;
            if (frames > PC_MAX_FRAMES) {
                (void)IAudioCaptureClient_ReleaseBuffer(capture, frames);
                ok = false;
                break;
            }
            bool silent = (pflags & AUDCLNT_BUFFERFLAGS_SILENT) != 0;
            uint32_t payload_bytes = 0;
            uint32_t non_finite = 0;
            if (!silent) {
                if (!data) {
                    (void)IAudioCaptureClient_ReleaseBuffer(capture, frames);
                    ok = false;
                    break;
                }
                payload_bytes = frames * 8u;
                if (payload_bytes > scratch_cap) {
                    uint8_t *ns = realloc(scratch, payload_bytes);
                    if (!ns) {
                        (void)IAudioCaptureClient_ReleaseBuffer(capture, frames);
                        ok = false;
                        break;
                    }
                    scratch = ns;
                    scratch_cap = payload_bytes;
                }
                size_t nfloats = (size_t)frames * 2u;
                for (size_t i = 0; i < nfloats; ++i) {
                    float v;
                    memcpy(&v, data + i * 4u, 4u);
                    if (!isfinite(v)) { v = 0.0f; ++non_finite; }
                    memcpy(scratch + i * 4u, &v, 4u);
                }
            }
            /* Release the WASAPI lease before writing to the pipe. */
            if (FAILED(IAudioCaptureClient_ReleaseBuffer(capture, frames))) { ok = false; break; }
            if (!write_helper_packet(out_h, frames, pflags, qpc, scratch, payload_bytes, non_finite)) {
                exit_code = 0;
                goto stop_client;
            }
        }
        if (!ok) {
            static const char emsg[] = "capture failed";
            uint8_t eh[5] = { 3, 0, 0, 0, 0 };
            put_u32_le(eh + 1, (uint32_t)(sizeof emsg - 1));
            if (write_all(out_h, eh, sizeof eh)) (void)write_all(out_h, emsg, sizeof emsg - 1);
            exit_code = 1;
            break;
        }
        if (exited) {
            uint8_t eof_tag = 2;
            (void)write_all(out_h, &eof_tag, 1);
            exit_code = 0;
            break;
        }
    }

stop_client:
    IAudioClient_Stop(client);
done:
    blood_wasapi_revert();
    free(scratch);
    if (capture) IAudioCaptureClient_Release(capture);
    if (client) IAudioClient_Release(client);
    if (SUCCEEDED(co)) CoUninitialize();
    if (target_proc) CloseHandle(target_proc);
    /* Cancel the stdin EOF watcher cleanly before closing stop_ev; if it has
     * not exited yet, leave stop_ev for process teardown rather than racing. */
    bool joined = false;
    for (int i = 0; i < 5; ++i) {
        (void)CancelSynchronousIo(watcher);
        if (WaitForSingleObject(watcher, 20) == WAIT_OBJECT_0) { joined = true; break; }
    }
    CloseHandle(watcher);
    CloseHandle(data_ev);
    if (joined) CloseHandle(stop_ev);
    return exit_code;
}

/* --- Protocol & queue self-test (no hardware or child process) --- */

uint32_t lb_helper_protocol_test(void) {
    /* 1. Queue overflow drops oldest and sets DATA_DISCONTINUITY on new head. */
    LbQueue q = {0};
    float one[2] = { 0.5f, -0.5f };
    for (uint32_t i = 0; i < LB_RING_SLOTS + 3u; ++i) {
        LbPacket p = { 1, 0, (uint64_t)(i + 1) * 100u, 0 };
        (void)lbq_push(&q, p, one);
    }
    LbPacket out = {0};
    float dst[8] = {0};
    uint64_t dropped = 0;
    int rc = 0;
    if (lbq_pop(&q, &out, dst, &dropped, &rc, false) != 1) { lbq_free(&q); return 0; }
    if (dropped != 3 || out.qpc_100ns != 400u ||
        !(out.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) ||
        dst[0] != 0.5f || dst[1] != -0.5f) {
        lbq_free(&q); return 0;
    }
    lbq_free(&q);

    /* 2. ISAP v2 pipe round-trip: startup OK, tag-4 + tag-1 with NaN, silent, EOF. */
    HANDLE rd = NULL, wr = NULL;
    if (!CreatePipe(&rd, &wr, NULL, 65536)) return 0;
    if (!write_startup_ok(wr)) { CloseHandle(rd); CloseHandle(wr); return 0; }
    float raw_pcm[4] = { 0.25f, NAN, -0.75f, INFINITY };
    if (!write_helper_packet(wr, 2, 0, 123456u, (const uint8_t *)raw_pcm, 16u, 1u) ||
        !write_helper_packet(wr, 2, AUDCLNT_BUFFERFLAGS_SILENT, 223456u, NULL, 0, 0)) {
        CloseHandle(rd); CloseHandle(wr); return 0;
    }
    uint8_t eof_tag = 2;
    (void)write_all(wr, &eof_tag, 1);
    CloseHandle(wr);

    if (read_startup(rd, false, NULL) != 0) { CloseHandle(rd); return 0; }
    LbHelper h;
    memset(&h, 0, sizeof h);
    InitializeCriticalSection(&h.lock);
    h.wake_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    run_pipe_reader(rd, &h);
    CloseHandle(rd);

    bool ok = true;
    if (lb_helper_pop(&h, &out, dst, &dropped, &rc) != 1 ||
        out.frames != 2 || out.qpc_100ns != 123456u || out.non_finite != 3u ||
        dst[0] != 0.25f || dst[1] != 0.0f || dst[2] != -0.75f || dst[3] != 0.0f) ok = false;
    if (ok && (lb_helper_pop(&h, &out, dst, &dropped, &rc) != 1 ||
               out.frames != 2 || out.qpc_100ns != 223456u ||
               dst[0] != 0.0f || dst[1] != 0.0f)) ok = false;
    if (ok && (lb_helper_pop(&h, &out, dst, &dropped, &rc) != -1 || rc != WASAPI_DEVICE)) ok = false;
    CloseHandle(h.wake_ev);
    lbq_free(&h.q);
    DeleteCriticalSection(&h.lock);
    if (!ok) return 0;

    /* 3. Startup error mapping and oversized packet rejection. */
    if (!CreatePipe(&rd, &wr, NULL, 4096)) return 0;
    write_startup_err(wr, "UNSUPPORTED:test");
    CloseHandle(wr);
    if (read_startup(rd, false, NULL) != WASAPI_UNSUPPORTED) { CloseHandle(rd); return 0; }
    CloseHandle(rd);

    if (!CreatePipe(&rd, &wr, NULL, 4096)) return 0;
    uint8_t bad[21] = {0};
    bad[0] = 1;
    put_u32_le(bad + 1, PC_MAX_FRAMES + 1u);
    (void)write_all(wr, bad, sizeof bad);
    CloseHandle(wr);
    memset(&h, 0, sizeof h);
    InitializeCriticalSection(&h.lock);
    h.wake_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    run_pipe_reader(rd, &h);
    CloseHandle(rd);
    ok = (lb_helper_pop(&h, &out, dst, &dropped, &rc) == -1 && rc == WASAPI_DEVICE);
    CloseHandle(h.wake_ev);
    lbq_free(&h.q);
    DeleteCriticalSection(&h.lock);
    if (!ok) return 0;

    /* 4. lb_helper_close cancels a reader blocked on a still-open write end. */
    if (!CreatePipe(&rd, &wr, NULL, 4096)) return 0;
    LbHelper *hc = calloc(1, sizeof *hc);
    if (!hc) { CloseHandle(rd); CloseHandle(wr); return 0; }
    hc->out_rd = rd;
    atomic_init(&hc->closing, false);
    atomic_init(&hc->startup_rc, WASAPI_DEVICE);
    InitializeCriticalSection(&hc->lock);
    hc->wake_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    hc->ready_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    hc->reader = CreateThread(NULL, 0, lb_reader_thread, hc, 0, NULL);
    if (!hc->wake_ev || !hc->ready_ev || !hc->reader) {
        lb_helper_close(hc, false);
        CloseHandle(wr);
        return 0;
    }
    Sleep(30);
    ULONGLONG t0 = GetTickCount64();
    lb_helper_close(hc, false);
    ULONGLONG dt = GetTickCount64() - t0;
    CloseHandle(wr);
    return dt < 1000u ? 1u : 0u;
}
