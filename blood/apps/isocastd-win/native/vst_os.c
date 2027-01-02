// Thin Windows OS runtime for VST3 helper lifecycle, owner-only overlapped
// named pipes, async control reader and non-blocking audio worker streams.
// Blood (vst3.blood) owns control-plane protocol, discovery, caching and policy.
#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#include <windows.h>
#include <bcrypt.h>
#include <limits.h>
#include <math.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#ifndef CREATE_WAITABLE_TIMER_HIGH_RESOLUTION
#define CREATE_WAITABLE_TIMER_HIGH_RESOLUTION 0x00000002
#endif

enum {
    VST3_MAX_FRAME = 4194304,
    VST3_MAX_CHUNK = 1048576,
    VST3_MAX_B64 = 1398104,
    VST3_MAX_HOSTS = 16,
    VST3_MAX_LATENCY = 48000,
    VST3_MAX_ENV = 65536,
    VST3_BUSES = 6,
    VST3_FRAMES = 480,
    VST3_SAMPLES = 960,
    VST3_DELAY = 6,
    VST3_DEPTH = 16,
    VST3_AUDIO_IO_MS = 200,
    VST3_MAX_SLOW = 25,
    VST3_JSON_MAX_DEPTH = 64,
    VST3_PARTIAL_TIMEOUT_MS = 10000,
    VST3_PIPE_BUF = 65536,
    VST3_MAX_PEERS = 32
};

static const uint64_t SLOW_BLOCK_NS = UINT64_C(10000000);
static const uint64_t WAIT_ONE_NS = UINT64_C(2000000);
static const uint64_t WAIT_BURST_NS = UINT64_C(8000000);
static const uint64_t WAIT_MAX_DEBT_NS = UINT64_C(20000000);

// Shared per-media-thread wait budget: refills at 20% of real time up to an
// 8 ms burst across frame boundaries, capped at 2 ms per single wait.
static _Thread_local uint64_t wait_refill_ns;
static _Thread_local uint64_t wait_credit_ns;

static uint64_t media_wait_budget_ns(uint64_t now) {
    if (!wait_refill_ns) {
        wait_credit_ns = WAIT_BURST_NS;
        wait_refill_ns = now;
    } else if (now > wait_refill_ns) {
        uint64_t gained = (now - wait_refill_ns) / 5;
        if (gained > WAIT_BURST_NS - wait_credit_ns) wait_credit_ns = WAIT_BURST_NS;
        else wait_credit_ns += gained;
        wait_refill_ns = now;
    }
    return wait_credit_ns < WAIT_ONE_NS ? wait_credit_ns : WAIT_ONE_NS;
}

static void media_wait_spent(uint64_t end_ns, uint64_t spent_ns) {
    if (spent_ns <= wait_credit_ns) {
        wait_credit_ns -= spent_ns;
        wait_refill_ns = end_ns;
    } else {
        uint64_t over = spent_ns - wait_credit_ns;
        if (over > WAIT_MAX_DEBT_NS) over = WAIT_MAX_DEBT_NS;
        wait_credit_ns = 0;
        wait_refill_ns = end_ns + over * 5;
    }
}
static const uint64_t BUSY_DRAIN_RETRY_NS = UINT64_C(10000000);
static const uint64_t BUSY_CAP_RETRY_NS = UINT64_C(50000000);
static const uint64_t VST_CAP_GRACE_NS = UINT64_C(300000000);
// Backoffs total 4.2 s so a remapped replacement keeps retrying past a
// predecessor's worst-case 2 s launch deadline plus 1.5 s stop/job wait.
static const uint64_t VST_RETRY_WINDOW_NS = UINT64_C(4000000000);
static const DWORD VST_START_BACKOFF_MS[6] = { 50, 150, 400, 800, 1200, 1600 };
static const float MAX_FILTERED_SAMPLE = 63.095734f;

static float safe_pcm(float x) {
    if (!isfinite(x)) return 0.0f;
    if (x > MAX_FILTERED_SAMPLE) return MAX_FILTERED_SAMPLE;
    if (x < -MAX_FILTERED_SAMPLE) return -MAX_FILTERED_SAMPLE;
    return x;
}

static uint64_t mono_ns(void) {
    LARGE_INTEGER now, freq;
    QueryPerformanceCounter(&now);
    QueryPerformanceFrequency(&freq);
    return (uint64_t)(now.QuadPart / freq.QuadPart) * UINT64_C(1000000000) +
           (uint64_t)(now.QuadPart % freq.QuadPart) * UINT64_C(1000000000) / (uint64_t)freq.QuadPart;
}

static DWORD remaining_ms(uint64_t deadline_ns) {
    uint64_t now = mono_ns();
    if (now >= deadline_ns) return 0;
    uint64_t ms = (deadline_ns - now + 999999) / 1000000;
    return ms > (uint64_t)(INFINITE - 1) ? (DWORD)(INFINITE - 1) : (DWORD)ms;
}

static bool ct_eq(const uint8_t *a, const uint8_t *b, size_t n) {
    uint8_t diff = 0;
    for (size_t i = 0; i < n; ++i) diff |= (uint8_t)(a[i] ^ b[i]);
    return diff == 0;
}

static bool utf8_to_wide_buf(const uint8_t *src, size_t len, WCHAR *dst, int cap) {
    if (!len || len > INT_MAX || memchr(src, 0, len)) return false;
    int got = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (const char *)src, (int)len, dst, cap - 1);
    if (got <= 0) return false;
    dst[got] = 0;
    return true;
}

static char *wide_to_utf8_alloc(const WCHAR *src, size_t *out_len) {
    int need = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, src, -1, NULL, 0, NULL, NULL);
    if (need <= 0) return NULL;
    char *buf = malloc((size_t)need);
    if (!buf) return NULL;
    int got = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, src, -1, buf, need, NULL, NULL);
    if (got <= 0) {
        free(buf);
        return NULL;
    }
    if (out_len) *out_len = (size_t)(got - 1);
    return buf;
}

static bool fill_random(uint8_t *buf, size_t n) {
    return BCryptGenRandom(NULL, buf, (ULONG)n, BCRYPT_USE_SYSTEM_PREFERRED_RNG) >= 0;
}

static void close_inv(HANDLE *h) {
    if (*h && *h != INVALID_HANDLE_VALUE) {
        CloseHandle(*h);
        *h = INVALID_HANDLE_VALUE;
    }
}

static void close_null(HANDLE *h) {
    if (*h) {
        CloseHandle(*h);
        *h = NULL;
    }
}

/* =========================================================================
 * Startup environment snapshot & probe cache
 * ========================================================================= */

static SRWLOCK vst_env_mu = SRWLOCK_INIT;
static bool vst_env_ready = false;
static char *vst_env_vals[6];
static size_t vst_env_lens[6];
static bool vst_env_present[6];

static void capture_env_var(unsigned idx, const WCHAR *name) {
    // Clear thread last-error before both calls so an empty-string variable is
    // reliably distinguished from ERROR_ENVVAR_NOT_FOUND.
    SetLastError(0);
    DWORD need = GetEnvironmentVariableW(name, NULL, 0);
    DWORD err = GetLastError();
    if (need == 0) {
        if (err == ERROR_ENVVAR_NOT_FOUND) {
            vst_env_present[idx] = false;
            return;
        }
        vst_env_vals[idx] = calloc(1, 1);
        vst_env_lens[idx] = 0;
        vst_env_present[idx] = vst_env_vals[idx] != NULL;
        return;
    }
    WCHAR *wbuf = malloc((size_t)need * sizeof(WCHAR));
    if (!wbuf) return;
    SetLastError(0);
    DWORD got = GetEnvironmentVariableW(name, wbuf, need);
    err = GetLastError();
    if (got > 0 && got < need) {
        size_t ulen = 0;
        char *utf8 = wide_to_utf8_alloc(wbuf, &ulen);
        if (utf8) {
            vst_env_vals[idx] = utf8;
            vst_env_lens[idx] = ulen;
            vst_env_present[idx] = true;
        }
    } else if (got == 0 && err == 0) {
        vst_env_vals[idx] = calloc(1, 1);
        vst_env_lens[idx] = 0;
        vst_env_present[idx] = vst_env_vals[idx] != NULL;
    }
    free(wbuf);
}

void iso_vst_init(void) {
    AcquireSRWLockExclusive(&vst_env_mu);
    if (!vst_env_ready) {
        WCHAR exe[4096];
        DWORD n = GetModuleFileNameW(NULL, exe, (DWORD)(sizeof exe / sizeof exe[0]));
        if (n > 0 && n < sizeof exe / sizeof exe[0]) {
            size_t ulen = 0;
            char *utf8 = wide_to_utf8_alloc(exe, &ulen);
            if (utf8) {
                vst_env_vals[0] = utf8;
                vst_env_lens[0] = ulen;
                vst_env_present[0] = true;
            }
        }
        capture_env_var(1, L"ISOCAST_VST3_BIN");
        capture_env_var(2, L"ISOCAST_VST3_PATH");
        capture_env_var(3, L"CommonProgramFiles");
        capture_env_var(4, L"ProgramFiles");
        capture_env_var(5, L"LOCALAPPDATA");
        vst_env_ready = true;
    }
    ReleaseSRWLockExclusive(&vst_env_mu);
}

// Returns -1 if unset, exact byte length (copied when <= cap, or required length when > cap).
int64_t iso_vst_env(uint32_t which, uint8_t *out, size_t cap) {
    if (which >= 6) return -1;
    AcquireSRWLockShared(&vst_env_mu);
    if (!vst_env_ready) {
        ReleaseSRWLockShared(&vst_env_mu);
        iso_vst_init();
        AcquireSRWLockShared(&vst_env_mu);
    }
    if (!vst_env_present[which]) {
        ReleaseSRWLockShared(&vst_env_mu);
        return -1;
    }
    size_t len = vst_env_lens[which];
    if (len > 0 && len <= cap && out) memcpy(out, vst_env_vals[which], len);
    ReleaseSRWLockShared(&vst_env_mu);
    return (int64_t)len;
}

static bool vst_env_dup(uint32_t which, char **out_str, size_t *out_len) {
    *out_str = NULL;
    if (out_len) *out_len = 0;
    if (which >= 6) return false;
    AcquireSRWLockShared(&vst_env_mu);
    if (!vst_env_ready) {
        ReleaseSRWLockShared(&vst_env_mu);
        iso_vst_init();
        AcquireSRWLockShared(&vst_env_mu);
    }
    bool present = vst_env_present[which];
    size_t len = vst_env_lens[which];
    char *copy = NULL;
    if (present && len <= VST3_MAX_ENV) {
        copy = malloc(len + 1);
        if (copy) {
            if (len) memcpy(copy, vst_env_vals[which], len);
            copy[len] = 0;
        }
    }
    ReleaseSRWLockShared(&vst_env_mu);
    if (!present) return false;
    *out_str = copy; // NULL if len > VST3_MAX_ENV or OOM (caller fails closed)
    if (out_len) *out_len = len;
    return true;
}

static SRWLOCK vst_cache_mu = SRWLOCK_INIT;
static uint8_t *vst_cache_buf = NULL;
static size_t vst_cache_len = 0;

uint64_t iso_vst_cache_get(uint8_t *out, size_t cap) {
    AcquireSRWLockShared(&vst_cache_mu);
    uint64_t n = 0;
    if (vst_cache_buf && vst_cache_len > 0 && vst_cache_len <= cap) {
        memcpy(out, vst_cache_buf, vst_cache_len);
        n = vst_cache_len;
    }
    ReleaseSRWLockShared(&vst_cache_mu);
    return n;
}

bool iso_vst_cache_set(const uint8_t *data, size_t len) {
    if (len > VST3_MAX_FRAME) return false;
    uint8_t *copy = NULL;
    if (len > 0) {
        copy = malloc(len);
        if (!copy) return false;
        memcpy(copy, data, len);
    }
    AcquireSRWLockExclusive(&vst_cache_mu);
    free(vst_cache_buf);
    vst_cache_buf = copy;
    vst_cache_len = len;
    ReleaseSRWLockExclusive(&vst_cache_mu);
    return true;
}

static _Atomic bool vst_scan_cancel = false;

void iso_vst_scan_cancel(bool cancel) {
    atomic_store_explicit(&vst_scan_cancel, cancel, memory_order_release);
}

bool iso_vst_scan_cancelled(void) {
    return atomic_load_explicit(&vst_scan_cancel, memory_order_acquire);
}

/* =========================================================================
 * Windows path canonicalization & helper trust check
 * ========================================================================= */

static const WCHAR *strip_verbatim_drive(const WCHAR *p) {
    if (wcsncmp(p, L"\\\\?\\", 4) == 0 &&
        ((p[4] >= L'A' && p[4] <= L'Z') || (p[4] >= L'a' && p[4] <= L'z')) &&
        p[5] == L':' && p[6] == L'\\') {
        return p + 4;
    }
    return p;
}

bool iso_vst_exe_trusted(const uint8_t *path, size_t len) {
    WCHAR wpath[4096];
    if (!utf8_to_wide_buf(path, len, wpath, (int)(sizeof wpath / sizeof wpath[0]))) return false;
    HANDLE h = CreateFileW(
        wpath,
        FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        NULL,
        OPEN_EXISTING,
        FILE_FLAG_OPEN_REPARSE_POINT,
        NULL
    );
    if (h == INVALID_HANDLE_VALUE) return false;
    BY_HANDLE_FILE_INFORMATION fi;
    BOOL ok = GetFileType(h) == FILE_TYPE_DISK && GetFileInformationByHandle(h, &fi);
    CloseHandle(h);
    if (!ok) return false;
    if (fi.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) return false;
    return true;
}

uint64_t iso_vst_resolve(const uint8_t *path, size_t len, uint8_t *out, size_t cap) {
    WCHAR wpath[4096], resolved[4096];
    if (!utf8_to_wide_buf(path, len, wpath, (int)(sizeof wpath / sizeof wpath[0]))) return 0;
    HANDLE h = CreateFileW(
        wpath,
        FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        NULL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS,
        NULL
    );
    if (h == INVALID_HANDLE_VALUE) return 0;
    DWORD rlen = GetFinalPathNameByHandleW(h, resolved, (DWORD)(sizeof resolved / sizeof resolved[0]),
                                           FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    CloseHandle(h);
    if (rlen == 0 || rlen >= sizeof resolved / sizeof resolved[0]) return 0;
    const WCHAR *clean = strip_verbatim_drive(resolved);
    size_t clen = wcslen(clean);
    WCHAR trimmed[4096];
    if (clen >= sizeof trimmed / sizeof trimmed[0]) return 0;
    memcpy(trimmed, clean, (clen + 1) * sizeof(WCHAR));
    while (clen > 3 && trimmed[clen - 1] == L'\\' && trimmed[clen - 2] != L':') trimmed[--clen] = 0;
    int got = WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, trimmed, -1, (char *)out, (int)cap, NULL, NULL);
    return got > 1 ? (uint64_t)(got - 1) : 0;
}

/* =========================================================================
 * Owner-only named pipes & overlapped I/O
 * ========================================================================= */

static _Atomic uint64_t pipe_seq = 0;

static bool make_pipe_name(char suffix, char *dst, size_t cap, uint64_t *out_len) {
    uint8_t rnd[6];
    if (!fill_random(rnd, sizeof rnd)) return false;
    static const char hex[] = "0123456789abcdef";
    char tag[13];
    for (int i = 0; i < 6; ++i) {
        tag[i * 2] = hex[(rnd[i] >> 4) & 0xF];
        tag[i * 2 + 1] = hex[rnd[i] & 0xF];
    }
    tag[12] = 0;
    uint64_t seq = atomic_fetch_add_explicit(&pipe_seq, 1, memory_order_relaxed) + 1;
    unsigned long pid = (unsigned long)GetCurrentProcessId();
    int n = snprintf(dst, cap, "\\\\.\\pipe\\isocast-vst3-%lu-%llu-%s-%c",
                     pid, (unsigned long long)seq, tag, suffix);
    if (n <= 0 || (size_t)n >= cap) return false;
    if (out_len) *out_len = (uint64_t)n;
    return true;
}

bool iso_vst3_pipe_endpoints(bool hosting, uint8_t *ctrl, size_t ccap, uint8_t *audio, size_t acap,
                             uint64_t *clen, uint64_t *alen) {
    if (!ctrl || !clen || !alen) return false;
    *clen = 0;
    *alen = 0;
    uint8_t rnd[6];
    if (!fill_random(rnd, sizeof rnd)) return false;
    static const char hex[] = "0123456789abcdef";
    char tag[13];
    for (int i = 0; i < 6; ++i) {
        tag[i * 2] = hex[(rnd[i] >> 4) & 0xF];
        tag[i * 2 + 1] = hex[rnd[i] & 0xF];
    }
    tag[12] = 0;
    uint64_t seq = atomic_fetch_add_explicit(&pipe_seq, 1, memory_order_relaxed) + 1;
    unsigned long pid = (unsigned long)GetCurrentProcessId();
    int cn = snprintf((char *)ctrl, ccap, "\\\\.\\pipe\\isocast-vst3-%lu-%llu-%s-c",
                      pid, (unsigned long long)seq, tag);
    if (cn <= 0 || (size_t)cn >= ccap) return false;
    *clen = (uint64_t)cn;
    if (hosting) {
        if (!audio) return false;
        int an = snprintf((char *)audio, acap, "\\\\.\\pipe\\isocast-vst3-%lu-%llu-%s-a",
                          pid, (unsigned long long)seq, tag);
        if (an <= 0 || (size_t)an >= acap) return false;
        *alen = (uint64_t)an;
    }
    return true;
}

static HANDLE create_owner_only_pipe(const WCHAR *wname) {
    HANDLE token = NULL;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return INVALID_HANDLE_VALUE;
    DWORD needed = 0;
    if (!GetTokenInformation(token, TokenUser, NULL, 0, &needed) && GetLastError() != ERROR_INSUFFICIENT_BUFFER) {
        CloseHandle(token);
        return INVALID_HANDLE_VALUE;
    }
    if (needed < sizeof(TOKEN_USER)) {
        CloseHandle(token);
        return INVALID_HANDLE_VALUE;
    }
    BYTE *user_buf = calloc(1, needed);
    if (!user_buf) {
        CloseHandle(token);
        return INVALID_HANDLE_VALUE;
    }
    BOOL ok = GetTokenInformation(token, TokenUser, user_buf, needed, &needed);
    CloseHandle(token);
    if (!ok) {
        free(user_buf);
        return INVALID_HANDLE_VALUE;
    }
    PSID sid = ((TOKEN_USER *)user_buf)->User.Sid;
    if (!sid || !IsValidSid(sid)) {
        free(user_buf);
        return INVALID_HANDLE_VALUE;
    }
    DWORD sid_len = GetLengthSid(sid);
    DWORD acl_bytes = (DWORD)((sizeof(ACL) + sizeof(ACCESS_ALLOWED_ACE) + sid_len + 3u) & ~3u);
    PACL acl = calloc(1, acl_bytes);
    if (!acl) {
        free(user_buf);
        return INVALID_HANDLE_VALUE;
    }
    SECURITY_DESCRIPTOR sd;
    HANDLE pipe = INVALID_HANDLE_VALUE;
    if (InitializeAcl(acl, acl_bytes, ACL_REVISION) &&
        AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid) &&
        InitializeSecurityDescriptor(&sd, SECURITY_DESCRIPTOR_REVISION) &&
        SetSecurityDescriptorOwner(&sd, sid, FALSE) &&
        SetSecurityDescriptorDacl(&sd, TRUE, acl, FALSE) &&
        SetSecurityDescriptorControl(&sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED)) {
        SECURITY_ATTRIBUTES sa;
        sa.nLength = sizeof sa;
        sa.lpSecurityDescriptor = &sd;
        sa.bInheritHandle = FALSE;
        pipe = CreateNamedPipeW(
            wname,
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            VST3_PIPE_BUF,
            VST3_PIPE_BUF,
            0,
            &sa
        );
    }
    free(acl);
    free(user_buf);
    return pipe;
}

static bool pipe_io_exact(HANDLE pipe, HANDLE ev, HANDLE stop_ev, uint8_t *buf, size_t n,
                          bool writing, uint64_t deadline_ns) {
    while (n > 0) {
        // Always check stop_ev first so a flooded pipe completing synchronously
        // cannot starve shutdown or filter removal.
        if (stop_ev && WaitForSingleObject(stop_ev, 0) == WAIT_OBJECT_0) return false;
        if (deadline_ns && mono_ns() >= deadline_ns) return false;
        DWORD chunk = n > 0x40000000u ? 0x40000000u : (DWORD)n;
        ResetEvent(ev);
        OVERLAPPED ov;
        memset(&ov, 0, sizeof ov);
        ov.hEvent = ev;
        DWORD xfer = 0;
        BOOL ok = writing ? WriteFile(pipe, buf, chunk, &xfer, &ov)
                          : ReadFile(pipe, buf, chunk, &xfer, &ov);
        if (!ok) {
            DWORD err = GetLastError();
            if (err != ERROR_IO_PENDING) return false;
            DWORD ms = deadline_ns ? remaining_ms(deadline_ns) : INFINITE;
            bool io_done = false;
            if (stop_ev) {
                // Put stop_ev at index 0 so stop always wins if both are signaled.
                HANDLE hs[2] = { stop_ev, ev };
                DWORD waited = WaitForMultipleObjects(2, hs, FALSE, ms);
                io_done = (waited == WAIT_OBJECT_0 + 1);
            } else {
                DWORD waited = WaitForSingleObject(ev, ms);
                io_done = (waited == WAIT_OBJECT_0);
            }
            if (!io_done) {
                CancelIoEx(pipe, &ov);
                DWORD dummy = 0;
                GetOverlappedResult(pipe, &ov, &dummy, TRUE);
                return false;
            }
            if (!GetOverlappedResult(pipe, &ov, &xfer, FALSE)) return false;
        }
        if (xfer == 0) return false;
        buf += xfer;
        n -= xfer;
    }
    return true;
}

static bool accept_pipe_with_hello(HANDLE pipe, HANDLE ev, HANDLE stop_ev, HANDLE proc,
                                   DWORD expected_pid, uint8_t role, const uint8_t token[32],
                                   uint64_t deadline_ns) {
    if (stop_ev && WaitForSingleObject(stop_ev, 0) == WAIT_OBJECT_0) return false;
    ResetEvent(ev);
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    ov.hEvent = ev;
    BOOL ok = ConnectNamedPipe(pipe, &ov);
    if (!ok) {
        DWORD err = GetLastError();
        if (err == ERROR_IO_PENDING) {
            for (;;) {
                if (stop_ev && WaitForSingleObject(stop_ev, 0) == WAIT_OBJECT_0) {
                    CancelIoEx(pipe, &ov);
                    DWORD dummy = 0;
                    GetOverlappedResult(pipe, &ov, &dummy, TRUE);
                    return false;
                }
                DWORD rem = remaining_ms(deadline_ns);
                DWORD slice = rem > 50 ? 50 : rem;
                HANDLE hs[3];
                DWORD count = 0;
                DWORD idx_stop = UINT32_MAX, idx_ev = UINT32_MAX;
                if (stop_ev) { idx_stop = count; hs[count++] = stop_ev; }
                idx_ev = count; hs[count++] = ev;
                if (proc) hs[count++] = proc;
                DWORD w = WaitForMultipleObjects(count, hs, FALSE, slice);
                if (w == WAIT_OBJECT_0 + idx_ev) {
                    DWORD dummy = 0;
                    if (!GetOverlappedResult(pipe, &ov, &dummy, FALSE)) return false;
                    break;
                }
                if (w == WAIT_TIMEOUT && mono_ns() < deadline_ns) continue;
                (void)idx_stop;
                CancelIoEx(pipe, &ov);
                DWORD dummy = 0;
                GetOverlappedResult(pipe, &ov, &dummy, TRUE);
                return false;
            }
        } else if (err != ERROR_PIPE_CONNECTED) {
            return false;
        }
    }
    ULONG client_pid = 0;
    if (!GetNamedPipeClientProcessId(pipe, &client_pid) || client_pid != expected_pid) return false;
    uint8_t got[41], want[41];
    if (!pipe_io_exact(pipe, ev, stop_ev, got, sizeof got, false, deadline_ns)) return false;
    memcpy(want, "IV3H", 4);
    uint32_t ver = 1;
    memcpy(want + 4, &ver, 4);
    want[8] = role;
    memcpy(want + 9, token, 32);
    return ct_eq(got, want, sizeof want);
}

/* =========================================================================
 * Bounded JSON inspection, string escape/unescape & strict base64 validation
 * ========================================================================= */

static size_t json_skip_ws(const uint8_t *s, size_t len, size_t p) {
    while (p < len && (s[p] == ' ' || s[p] == '\t' || s[p] == '\r' || s[p] == '\n')) ++p;
    return p;
}

static bool json_skip_string(const uint8_t *s, size_t len, size_t *pos) {
    size_t p = *pos;
    if (p >= len || s[p] != '"') return false;
    ++p;
    while (p < len) {
        uint8_t c = s[p++];
        if (c == '"') { *pos = p; return true; }
        if (c < 0x20) return false;
        if (c == '\\') {
            if (p >= len) return false;
            uint8_t e = s[p++];
            if (e == '"' || e == '\\' || e == '/' || e == 'b' || e == 'f' || e == 'n' || e == 'r' || e == 't') {
                continue;
            }
            if (e == 'u') {
                if (p + 4 > len) return false;
                for (int k = 0; k < 4; ++k) {
                    uint8_t h = s[p++];
                    bool ok = (h >= '0' && h <= '9') || (h >= 'a' && h <= 'f') || (h >= 'A' && h <= 'F');
                    if (!ok) return false;
                }
                continue;
            }
            return false;
        }
    }
    return false;
}

static bool json_skip_value(const uint8_t *s, size_t len, size_t *pos, int depth) {
    if (depth > VST3_JSON_MAX_DEPTH) return false;
    size_t p = json_skip_ws(s, len, *pos);
    if (p >= len) return false;
    uint8_t c = s[p];
    if (c == '"') {
        if (!json_skip_string(s, len, &p)) return false;
        *pos = p;
        return true;
    }
    if (c == '{') {
        ++p;
        p = json_skip_ws(s, len, p);
        if (p < len && s[p] == '}') { *pos = p + 1; return true; }
        for (;;) {
            p = json_skip_ws(s, len, p);
            if (!json_skip_string(s, len, &p)) return false;
            p = json_skip_ws(s, len, p);
            if (p >= len || s[p] != ':') return false;
            ++p;
            if (!json_skip_value(s, len, &p, depth + 1)) return false;
            p = json_skip_ws(s, len, p);
            if (p >= len) return false;
            if (s[p] == '}') { *pos = p + 1; return true; }
            if (s[p] != ',') return false;
            ++p;
        }
    }
    if (c == '[') {
        ++p;
        p = json_skip_ws(s, len, p);
        if (p < len && s[p] == ']') { *pos = p + 1; return true; }
        for (;;) {
            if (!json_skip_value(s, len, &p, depth + 1)) return false;
            p = json_skip_ws(s, len, p);
            if (p >= len) return false;
            if (s[p] == ']') { *pos = p + 1; return true; }
            if (s[p] != ',') return false;
            ++p;
        }
    }
    if (c == 't' && p + 4 <= len && memcmp(s + p, "true", 4) == 0) { *pos = p + 4; return true; }
    if (c == 'f' && p + 5 <= len && memcmp(s + p, "false", 5) == 0) { *pos = p + 5; return true; }
    if (c == 'n' && p + 4 <= len && memcmp(s + p, "null", 4) == 0) { *pos = p + 4; return true; }
    if (c == '-' || (c >= '0' && c <= '9')) {
        if (s[p] == '-') ++p;
        if (p >= len || s[p] < '0' || s[p] > '9') return false;
        if (s[p] == '0') ++p;
        else while (p < len && s[p] >= '0' && s[p] <= '9') ++p;
        if (p < len && s[p] == '.') {
            ++p;
            if (p >= len || s[p] < '0' || s[p] > '9') return false;
            while (p < len && s[p] >= '0' && s[p] <= '9') ++p;
        }
        if (p < len && (s[p] == 'e' || s[p] == 'E')) {
            ++p;
            if (p < len && (s[p] == '+' || s[p] == '-')) ++p;
            if (p >= len || s[p] < '0' || s[p] > '9') return false;
            while (p < len && s[p] >= '0' && s[p] <= '9') ++p;
        }
        *pos = p;
        return true;
    }
    return false;
}

static bool json_obj_find(const uint8_t *s, size_t len, const char *key, size_t *vs, size_t *ve) {
    size_t klen = strlen(key);
    size_t p = json_skip_ws(s, len, 0);
    if (p >= len || s[p] != '{') return false;
    ++p;
    p = json_skip_ws(s, len, p);
    if (p < len && s[p] == '}') return false;
    for (;;) {
        p = json_skip_ws(s, len, p);
        size_t ks = p;
        if (!json_skip_string(s, len, &p)) return false;
        size_t ke = p;
        p = json_skip_ws(s, len, p);
        if (p >= len || s[p] != ':') return false;
        ++p;
        p = json_skip_ws(s, len, p);
        size_t val_start = p;
        if (!json_skip_value(s, len, &p, 1)) return false;
        size_t val_end = p;
        if (ke - ks == klen + 2 && memcmp(s + ks + 1, key, klen) == 0) {
            *vs = val_start;
            *ve = val_end;
            return true;
        }
        p = json_skip_ws(s, len, p);
        if (p >= len || s[p] == '}') return false;
        if (s[p] != ',') return false;
        ++p;
    }
}

static bool json_is_str_lit(const uint8_t *s, size_t vs, size_t ve, const char *lit) {
    size_t n = strlen(lit);
    return ve - vs == n + 2 && s[vs] == '"' && s[ve - 1] == '"' && memcmp(s + vs + 1, lit, n) == 0;
}

static bool json_parse_exact_u64(const uint8_t *s, size_t vs, size_t ve, uint64_t *out) {
    if (vs >= ve) return false;
    if (ve - vs > 1 && s[vs] == '0') return false;
    uint64_t acc = 0;
    for (size_t i = vs; i < ve; ++i) {
        if (s[i] < '0' || s[i] > '9') return false;
        uint64_t d = (uint64_t)(s[i] - '0');
        if (acc > (UINT64_MAX - d) / 10) return false;
        acc = acc * 10 + d;
    }
    *out = acc;
    return true;
}

static int hex_nibble(uint8_t c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static bool parse_hex4(const uint8_t *s, uint32_t *out) {
    uint32_t v = 0;
    for (int i = 0; i < 4; ++i) {
        int h = hex_nibble(s[i]);
        if (h < 0) return false;
        v = (v << 4) | (uint32_t)h;
    }
    *out = v;
    return true;
}

static bool push_utf8_cp(uint32_t cp, char *dst, size_t cap, size_t *pos) {
    if (cp == 0 || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF)) return false;
    size_t p = *pos;
    if (cp < 0x80) {
        if (p + 1 >= cap) return false;
        dst[p++] = (char)cp;
    } else if (cp < 0x800) {
        if (p + 2 >= cap) return false;
        dst[p++] = (char)(0xC0 | (cp >> 6));
        dst[p++] = (char)(0x80 | (cp & 0x3F));
    } else if (cp < 0x10000) {
        if (p + 3 >= cap) return false;
        dst[p++] = (char)(0xE0 | (cp >> 12));
        dst[p++] = (char)(0x80 | ((cp >> 6) & 0x3F));
        dst[p++] = (char)(0x80 | (cp & 0x3F));
    } else {
        if (p + 4 >= cap) return false;
        dst[p++] = (char)(0xF0 | (cp >> 18));
        dst[p++] = (char)(0x80 | ((cp >> 12) & 0x3F));
        dst[p++] = (char)(0x80 | ((cp >> 6) & 0x3F));
        dst[p++] = (char)(0x80 | (cp & 0x3F));
    }
    *pos = p;
    return true;
}

static bool json_unescape_str(const uint8_t *s, size_t vs, size_t ve, char *dst, size_t cap, size_t *out_len) {
    if (ve - vs < 2 || s[vs] != '"' || s[ve - 1] != '"' || cap == 0) return false;
    size_t p = vs + 1, end = ve - 1, out = 0;
    while (p < end) {
        uint8_t c = s[p++];
        if (c == '\\') {
            if (p >= end) return false;
            uint8_t e = s[p++];
            uint8_t ch = 0;
            switch (e) {
                case '"': ch = '"'; break;
                case '\\': ch = '\\'; break;
                case '/': ch = '/'; break;
                case 'b': ch = '\b'; break;
                case 'f': ch = '\f'; break;
                case 'n': ch = '\n'; break;
                case 'r': ch = '\r'; break;
                case 't': ch = '\t'; break;
                case 'u': {
                    if (p + 4 > end) return false;
                    uint32_t u1 = 0;
                    if (!parse_hex4(s + p, &u1)) return false;
                    p += 4;
                    uint32_t cp = u1;
                    if (u1 >= 0xD800 && u1 <= 0xDBFF) {
                        if (p + 6 > end || s[p] != '\\' || s[p + 1] != 'u') return false;
                        uint32_t u2 = 0;
                        if (!parse_hex4(s + p + 2, &u2) || u2 < 0xDC00 || u2 > 0xDFFF) return false;
                        p += 6;
                        cp = 0x10000 + ((u1 - 0xD800) << 10) + (u2 - 0xDC00);
                    }
                    if (!push_utf8_cp(cp, dst, cap, &out)) return false;
                    continue;
                }
                default: return false;
            }
            if (out + 1 >= cap) return false;
            dst[out++] = (char)ch;
        } else {
            if (c < 0x20 || out + 1 >= cap) return false;
            dst[out++] = (char)c;
        }
    }
    dst[out] = 0;
    if (out_len) *out_len = out;
    return true;
}

typedef struct {
    uint8_t *data;
    size_t len;
    size_t cap;
} JsonBuf;

static bool jbuf_reserve(JsonBuf *b, size_t add) {
    if (add > VST3_MAX_FRAME || b->len > VST3_MAX_FRAME - add) return false;
    size_t need = b->len + add;
    if (need <= b->cap) return true;
    size_t next = b->cap ? b->cap * 2 : 512;
    while (next < need) next *= 2;
    if (next > VST3_MAX_FRAME) next = VST3_MAX_FRAME;
    uint8_t *p = realloc(b->data, next);
    if (!p) return false;
    b->data = p;
    b->cap = next;
    return true;
}

static bool jbuf_raw(JsonBuf *b, const char *s, size_t n) {
    if (!jbuf_reserve(b, n)) return false;
    memcpy(b->data + b->len, s, n);
    b->len += n;
    return true;
}

static bool jbuf_lit(JsonBuf *b, const char *lit) {
    return jbuf_raw(b, lit, strlen(lit));
}

static bool jbuf_escaped(JsonBuf *b, const char *s, size_t n) {
    if (!jbuf_raw(b, "\"", 1)) return false;
    for (size_t i = 0; i < n; ++i) {
        uint8_t c = (uint8_t)s[i];
        if (c == '"') { if (!jbuf_raw(b, "\\\"", 2)) return false; }
        else if (c == '\\') { if (!jbuf_raw(b, "\\\\", 2)) return false; }
        else if (c == '\b') { if (!jbuf_raw(b, "\\b", 2)) return false; }
        else if (c == '\f') { if (!jbuf_raw(b, "\\f", 2)) return false; }
        else if (c == '\n') { if (!jbuf_raw(b, "\\n", 2)) return false; }
        else if (c == '\r') { if (!jbuf_raw(b, "\\r", 2)) return false; }
        else if (c == '\t') { if (!jbuf_raw(b, "\\t", 2)) return false; }
        else if (c < 0x20) {
            char esc[7];
            snprintf(esc, sizeof esc, "\\u%04x", c);
            if (!jbuf_raw(b, esc, 6)) return false;
        } else {
            if (!jbuf_raw(b, (const char *)&c, 1)) return false;
        }
    }
    return jbuf_raw(b, "\"", 1);
}

static int b64_val(uint8_t c) {
    if (c >= 'A' && c <= 'Z') return c - 'A';
    if (c >= 'a' && c <= 'z') return c - 'a' + 26;
    if (c >= '0' && c <= '9') return c - '0' + 52;
    if (c == '+') return 62;
    if (c == '/') return 63;
    return -1;
}

static bool valid_b64_chunk(const uint8_t *s, size_t len) {
    if (len == 0) return true;
    if (len > VST3_MAX_B64 || (len & 3) != 0) return false;
    size_t pad = 0;
    if (s[len - 1] == '=') {
        ++pad;
        if (s[len - 2] == '=') ++pad;
    }
    size_t decoded = (len / 4) * 3 - pad;
    if (decoded > VST3_MAX_CHUNK) return false;
    for (size_t i = 0; i < len; i += 4) {
        bool last = (i + 4 == len);
        int a = b64_val(s[i]);
        int b = b64_val(s[i + 1]);
        if (a < 0 || b < 0) return false;
        if (last && pad == 2) {
            if (s[i + 2] != '=' || s[i + 3] != '=') return false;
            if ((b & 0x0F) != 0) return false;
        } else if (last && pad == 1) {
            int c = b64_val(s[i + 2]);
            if (c < 0 || s[i + 3] != '=') return false;
            if ((c & 0x03) != 0) return false;
        } else {
            int c = b64_val(s[i + 2]);
            int d = b64_val(s[i + 3]);
            if (c < 0 || d < 0) return false;
        }
    }
    return true;
}

static bool validate_state_changed(const uint8_t *s, size_t len) {
    const char *keys[2] = { "state", "controller_state" };
    for (int i = 0; i < 2; ++i) {
        size_t vs = 0, ve = 0;
        if (!json_obj_find(s, len, keys[i], &vs, &ve)) continue;
        if (ve - vs == 4 && memcmp(s + vs, "null", 4) == 0) continue;
        if (ve - vs < 2 || s[vs] != '"' || s[ve - 1] != '"') return false;
        if (!valid_b64_chunk(s + vs + 1, (ve - vs) - 2)) return false;
    }
    return true;
}

/* =========================================================================
 * Sorted Unicode safe environment builder & helper process spawning
 * ========================================================================= */

typedef struct {
    const WCHAR *key;
    WCHAR *val;
    DWORD vlen;
} EnvEntry;

static int cmp_env_entry(const void *a, const void *b) {
    const EnvEntry *ea = (const EnvEntry *)a;
    const EnvEntry *eb = (const EnvEntry *)b;
    int r = CompareStringOrdinal(ea->key, -1, eb->key, -1, TRUE);
    return r == CSTR_LESS_THAN ? -1 : (r == CSTR_GREATER_THAN ? 1 : 0);
}

static WCHAR *build_safe_env(void) {
    static const WCHAR *const SAFE_ENV[] = {
        L"APPDATA", L"CommonProgramFiles", L"CommonProgramFiles(x86)", L"CommonProgramW6432",
        L"ComSpec", L"HOMEDRIVE", L"HOMEPATH", L"LANG", L"LOCALAPPDATA",
        L"NUMBER_OF_PROCESSORS", L"PATH", L"PATHEXT", L"PROCESSOR_ARCHITECTURE",
        L"ProgramData", L"ProgramFiles", L"ProgramFiles(x86)", L"ProgramW6432",
        L"PUBLIC", L"SystemDrive", L"SystemRoot", L"TEMP", L"TMP",
        L"USERDOMAIN", L"USERNAME", L"USERPROFILE", L"WINDIR"
    };
    enum { N = (int)(sizeof SAFE_ENV / sizeof SAFE_ENV[0]) };
    EnvEntry entries[N];
    int count = 0;
    size_t total = 2;
    for (int i = 0; i < N; ++i) {
        const WCHAR *k = SAFE_ENV[i];
        SetLastError(0);
        DWORD vneed = GetEnvironmentVariableW(k, NULL, 0);
        if (vneed == 0) continue;
        WCHAR *vbuf = malloc((size_t)vneed * sizeof(WCHAR));
        if (!vbuf) goto oom;
        DWORD got = GetEnvironmentVariableW(k, vbuf, vneed);
        if (got > 0 && got < vneed) {
            entries[count].key = k;
            entries[count].val = vbuf;
            entries[count].vlen = got;
            total += wcslen(k) + 1 + got + 1;
            ++count;
        } else {
            free(vbuf);
        }
    }
    // Windows requires Unicode environment blocks to be sorted case-insensitively by name.
    if (count > 1) qsort(entries, (size_t)count, sizeof entries[0], cmp_env_entry);
    WCHAR *block = malloc(total * sizeof(WCHAR));
    if (!block) goto oom;
    size_t used = 0;
    for (int i = 0; i < count; ++i) {
        size_t klen = wcslen(entries[i].key);
        memcpy(block + used, entries[i].key, klen * sizeof(WCHAR));
        used += klen;
        block[used++] = L'=';
        memcpy(block + used, entries[i].val, entries[i].vlen * sizeof(WCHAR));
        used += entries[i].vlen;
        block[used++] = 0;
        free(entries[i].val);
    }
    block[used++] = 0;
    block[used] = 0;
    return block;
oom:
    for (int i = 0; i < count; ++i) free(entries[i].val);
    return NULL;
}

typedef struct {
    HANDLE ctrl_pipe;
    HANDLE audio_pipe;
    HANDLE stdin_write;
    HANDLE proc;
    HANDLE job;
    HANDLE ctrl_rov_ev;
    HANDLE ctrl_wov_ev;
    HANDLE audio_rov_ev;
    HANDLE audio_wov_ev;
    HANDLE stop_ev;
    HANDLE reader_thread;
    DWORD pid;
    bool allow_cmds;
    bool reader_started;
    uint8_t *ready_json;
    size_t ready_len;

    SRWLOCK mu;
    CONDITION_VARIABLE reply_cv;
    bool reader_dead;
    bool waiting_reply;
    uint64_t expected_tag;
    bool reply_ready;
    uint8_t *reply_buf;
    size_t reply_len;
    uint8_t *latest_edit;
    size_t latest_edit_len;
    uint8_t *reply_edit;
    size_t reply_edit_len;
} Vst3Host;

static void vst3_host_init(Vst3Host *h) {
    memset(h, 0, sizeof *h);
    h->ctrl_pipe = INVALID_HANDLE_VALUE;
    h->audio_pipe = INVALID_HANDLE_VALUE;
    h->stdin_write = INVALID_HANDLE_VALUE;
    InitializeSRWLock(&h->mu);
    InitializeConditionVariable(&h->reply_cv);
}

static bool vst3_read_frame_sync(HANDLE pipe, HANDLE ev, HANDLE stop_ev, uint64_t deadline_ns,
                                 uint8_t **out_buf, size_t *out_len) {
    uint8_t head[4];
    if (!pipe_io_exact(pipe, ev, stop_ev, head, 4, false, deadline_ns)) return false;
    uint32_t flen = 0;
    memcpy(&flen, head, 4);
    if (flen == 0 || flen > VST3_MAX_FRAME) return false;
    uint8_t *body = malloc(flen);
    if (!body) return false;
    if (!pipe_io_exact(pipe, ev, stop_ev, body, flen, false, deadline_ns)) {
        free(body);
        return false;
    }
    *out_buf = body;
    *out_len = flen;
    return true;
}

static bool vst3_host_deliver_frame(Vst3Host *h, uint8_t *body, size_t flen) {
    size_t p = 0;
    if (!json_skip_value(body, flen, &p, 0) || json_skip_ws(body, flen, p) != flen) return false;
    size_t ks = 0, ke = 0;
    if (!json_obj_find(body, flen, "kind", &ks, &ke)) return false;
    if (json_is_str_lit(body, ks, ke, "event")) {
        size_t es = 0, ee = 0;
        if (!json_obj_find(body, flen, "event", &es, &ee)) return false;
        if (json_is_str_lit(body, es, ee, "state_changed")) {
            if (!validate_state_changed(body, flen)) return false;
            if (h->allow_cmds) {
                uint8_t *copy = malloc(flen);
                if (!copy) return false;
                memcpy(copy, body, flen);
                AcquireSRWLockExclusive(&h->mu);
                free(h->latest_edit);
                h->latest_edit = copy;
                h->latest_edit_len = flen;
                ReleaseSRWLockExclusive(&h->mu);
            }
        }
        return true;
    }
    if (json_is_str_lit(body, ks, ke, "reply")) {
        if (!h->allow_cmds) return false;
        size_t ids = 0, ide = 0, rs = 0, re = 0;
        uint64_t got_id = 0;
        if (!json_obj_find(body, flen, "id", &ids, &ide) ||
            !json_parse_exact_u64(body, ids, ide, &got_id) ||
            !json_obj_find(body, flen, "result", &rs, &re) ||
            rs >= re || body[rs] != '{') {
            return false;
        }
        size_t ss = 0, se = 0;
        bool is_err = json_obj_find(body + rs, re - rs, "status", &ss, &se) &&
                      json_is_str_lit(body + rs, ss, se, "err");
        AcquireSRWLockExclusive(&h->mu);
        bool ok = h->waiting_reply && !h->reply_ready && got_id == h->expected_tag;
        if (ok) {
            uint8_t *copy = malloc(flen);
            if (!copy) {
                ok = false;
            } else {
                memcpy(copy, body, flen);
                free(h->reply_buf);
                h->reply_buf = copy;
                h->reply_len = flen;
                free(h->reply_edit);
                h->reply_edit = NULL;
                h->reply_edit_len = 0;
                if (!is_err && h->latest_edit) {
                    h->reply_edit = h->latest_edit;
                    h->reply_edit_len = h->latest_edit_len;
                    h->latest_edit = NULL;
                    h->latest_edit_len = 0;
                }
                h->reply_ready = true;
                WakeAllConditionVariable(&h->reply_cv);
            }
        }
        ReleaseSRWLockExclusive(&h->mu);
        return ok;
    }
    return false;
}

static DWORD WINAPI vst3_ctl_reader_thread(LPVOID arg) {
    Vst3Host *h = (Vst3Host *)arg;
    uint8_t head[4];
    for (;;) {
        if (WaitForSingleObject(h->stop_ev, 0) == WAIT_OBJECT_0) break;
        // Idle wait for the first byte of the next frame (infinite until stop_ev).
        if (!pipe_io_exact(h->ctrl_pipe, h->ctrl_rov_ev, h->stop_ev, head, 1, false, 0)) break;
        // Once a frame starts, enforce a 10 s deadline for the remaining header + body.
        uint64_t deadline = mono_ns() + (uint64_t)VST3_PARTIAL_TIMEOUT_MS * UINT64_C(1000000);
        if (!pipe_io_exact(h->ctrl_pipe, h->ctrl_rov_ev, h->stop_ev, head + 1, 3, false, deadline)) break;
        uint32_t flen = 0;
        memcpy(&flen, head, 4);
        if (flen == 0 || flen > VST3_MAX_FRAME) break;
        uint8_t *body = malloc(flen);
        if (!body) break;
        bool ok = pipe_io_exact(h->ctrl_pipe, h->ctrl_rov_ev, h->stop_ev, body, flen, false, deadline);
        if (ok) ok = vst3_host_deliver_frame(h, body, flen);
        free(body);
        if (!ok) break;
    }
    AcquireSRWLockExclusive(&h->mu);
    h->reader_dead = true;
    WakeAllConditionVariable(&h->reply_cv);
    ReleaseSRWLockExclusive(&h->mu);
    return 0;
}

static bool vst3_host_start_reader(Vst3Host *h, bool allow_cmds) {
    h->allow_cmds = allow_cmds;
    h->stop_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!h->stop_ev) return false;
    h->reader_thread = CreateThread(NULL, 0, vst3_ctl_reader_thread, h, 0, NULL);
    if (!h->reader_thread) return false;
    h->reader_started = true;
    return true;
}

static void vst3_host_begin_stop(Vst3Host *h) {
    if (h->stop_ev) SetEvent(h->stop_ev);
    if (h->ctrl_pipe != INVALID_HANDLE_VALUE) CancelIoEx(h->ctrl_pipe, NULL);
    if (h->audio_pipe != INVALID_HANDLE_VALUE) CancelIoEx(h->audio_pipe, NULL);
    if (h->stdin_write != INVALID_HANDLE_VALUE) CancelIoEx(h->stdin_write, NULL);
    close_inv(&h->stdin_write);
}

static void vst3_host_join_reader_and_pipes(Vst3Host *h) {
    if (h->reader_started && h->reader_thread) {
        WaitForSingleObject(h->reader_thread, INFINITE);
        close_null(&h->reader_thread);
        h->reader_started = false;
    }
    close_inv(&h->audio_pipe);
    close_inv(&h->ctrl_pipe);
    close_inv(&h->stdin_write);
}

static void vst3_host_free_tail(Vst3Host *h) {
    close_null(&h->job);
    close_null(&h->proc);
    close_null(&h->ctrl_rov_ev);
    close_null(&h->ctrl_wov_ev);
    close_null(&h->audio_rov_ev);
    close_null(&h->audio_wov_ev);
    close_null(&h->stop_ev);
    free(h->ready_json); h->ready_json = NULL; h->ready_len = 0;
    free(h->reply_buf); h->reply_buf = NULL; h->reply_len = 0;
    free(h->latest_edit); h->latest_edit = NULL; h->latest_edit_len = 0;
    free(h->reply_edit); h->reply_edit = NULL; h->reply_edit_len = 0;
    h->pid = 0;
}

static void vst3_host_stop(Vst3Host *h, bool fast_kill) {
    vst3_host_begin_stop(h);
    vst3_host_join_reader_and_pipes(h);
    if (h->proc) {
        if (!fast_kill) WaitForSingleObject(h->proc, 500);
        // Closing h->job (KILL_ON_JOB_CLOSE) terminates the helper and any grandchildren.
        close_null(&h->job);
        WaitForSingleObject(h->proc, 1000);
    }
    vst3_host_free_tail(h);
}

static bool vst3_host_launch(Vst3Host *h, const char *exe, const char *ctrl_ep, const char *audio_ep,
                             const uint8_t *init_line, size_t init_len, const uint8_t token[32],
                             bool with_audio, HANDLE launch_stop_ev, uint64_t timeout_ms) {
    vst3_host_init(h);
    WCHAR wexe[4096], wcmd[4200], wctrl[256], waudio[256], wstdin[256], wtmp[4096];
    char stdin_ep[256];
    if (!make_pipe_name('i', stdin_ep, sizeof stdin_ep, NULL) ||
        !utf8_to_wide_buf((const uint8_t *)stdin_ep, strlen(stdin_ep), wstdin, (int)(sizeof wstdin / sizeof wstdin[0])) ||
        !utf8_to_wide_buf((const uint8_t *)exe, strlen(exe), wexe, (int)(sizeof wexe / sizeof wexe[0])) ||
        !utf8_to_wide_buf((const uint8_t *)ctrl_ep, strlen(ctrl_ep), wctrl, (int)(sizeof wctrl / sizeof wctrl[0]))) {
        return false;
    }
    if (with_audio) {
        if (!audio_ep || !audio_ep[0] ||
            !utf8_to_wide_buf((const uint8_t *)audio_ep, strlen(audio_ep), waudio, (int)(sizeof waudio / sizeof waudio[0]))) {
            return false;
        }
    }
    int cn = _snwprintf(wcmd, sizeof wcmd / sizeof wcmd[0], L"\"%ls\"", wexe);
    if (cn <= 0 || (size_t)cn >= sizeof wcmd / sizeof wcmd[0]) return false;

    DWORD tlen = GetTempPathW((DWORD)(sizeof wtmp / sizeof wtmp[0]), wtmp);
    const WCHAR *cwd = (tlen > 0 && tlen < sizeof wtmp / sizeof wtmp[0]) ? wtmp : NULL;

    uint64_t deadline = mono_ns() + timeout_ms * UINT64_C(1000000);
    h->ctrl_pipe = create_owner_only_pipe(wctrl);
    if (h->ctrl_pipe == INVALID_HANDLE_VALUE) goto fail;
    h->ctrl_rov_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    h->ctrl_wov_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!h->ctrl_rov_ev || !h->ctrl_wov_ev) goto fail;
    if (with_audio) {
        h->audio_pipe = create_owner_only_pipe(waudio);
        if (h->audio_pipe == INVALID_HANDLE_VALUE) goto fail;
        h->audio_rov_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
        h->audio_wov_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
        if (!h->audio_rov_ev || !h->audio_wov_ev) goto fail;
    }

    h->job = CreateJobObjectW(NULL, NULL);
    if (!h->job) goto fail;
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION jlim;
    memset(&jlim, 0, sizeof jlim);
    jlim.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    if (!SetInformationJobObject(h->job, JobObjectExtendedLimitInformation, &jlim, sizeof jlim)) goto fail;

    // Overlapped owner-only named pipe for child stdin so init-line writes honor
    // both the launch deadline and cancellation via launch_stop_ev.
    SECURITY_ATTRIBUTES sa = { sizeof sa, NULL, TRUE };
    HANDLE parent_in = create_owner_only_pipe(wstdin);
    HANDLE child_in = INVALID_HANDLE_VALUE;
    if (parent_in != INVALID_HANDLE_VALUE) {
        child_in = CreateFileW(
            wstdin, GENERIC_READ, 0, &sa, OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL
        );
    }
    HANDLE nul_out = CreateFileW(L"NUL", GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, OPEN_EXISTING, 0, NULL);
    WCHAR *env_block = build_safe_env();
    STARTUPINFOEXW si;
    memset(&si, 0, sizeof si);
    si.StartupInfo.cb = sizeof si;
    PROCESS_INFORMATION pi;
    memset(&pi, 0, sizeof pi);
    bool attr_init = false;
    SIZE_T attr_size = 0;

    if (parent_in == INVALID_HANDLE_VALUE || child_in == INVALID_HANDLE_VALUE ||
        nul_out == INVALID_HANDLE_VALUE || !env_block) {
        if (nul_out != INVALID_HANDLE_VALUE) CloseHandle(nul_out);
        if (child_in != INVALID_HANDLE_VALUE) CloseHandle(child_in);
        if (parent_in != INVALID_HANDLE_VALUE) CloseHandle(parent_in);
        free(env_block);
        goto fail;
    }
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = child_in;
    si.StartupInfo.hStdOutput = nul_out;
    si.StartupInfo.hStdError = nul_out;

    HANDLE inherit_list[2] = { child_in, nul_out };
    InitializeProcThreadAttributeList(NULL, 1, 0, &attr_size);
    si.lpAttributeList = malloc(attr_size);
    bool spawned = false;
    if (si.lpAttributeList && InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &attr_size)) {
        attr_init = true;
        if (UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                      inherit_list, sizeof inherit_list, NULL, NULL)) {
            spawned = CreateProcessW(
                wexe, wcmd, NULL, NULL, TRUE,
                CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT |
                CREATE_UNICODE_ENVIRONMENT | NORMAL_PRIORITY_CLASS,
                env_block, cwd, &si.StartupInfo, &pi
            ) != 0;
        }
    }
    if (attr_init) DeleteProcThreadAttributeList(si.lpAttributeList);
    free(si.lpAttributeList);
    free(env_block);
    CloseHandle(child_in);
    CloseHandle(nul_out);
    if (!spawned) {
        CloseHandle(parent_in);
        goto fail;
    }
    h->proc = pi.hProcess;
    h->pid = pi.dwProcessId;
    h->stdin_write = parent_in;

    if (!AssignProcessToJobObject(h->job, h->proc) || ResumeThread(pi.hThread) == (DWORD)-1) {
        TerminateProcess(h->proc, 1);
        CloseHandle(pi.hThread);
        goto fail;
    }
    CloseHandle(pi.hThread);

    // Send the init JSON line with bounded overlapped I/O while keeping stdin_write open.
    if (!pipe_io_exact(h->stdin_write, h->ctrl_wov_ev, launch_stop_ev, (uint8_t *)init_line, init_len, true, deadline)) {
        goto fail;
    }
    if (!accept_pipe_with_hello(h->ctrl_pipe, h->ctrl_rov_ev, launch_stop_ev, h->proc, h->pid, 1, token, deadline)) {
        goto fail;
    }
    if (with_audio &&
        !accept_pipe_with_hello(h->audio_pipe, h->audio_rov_ev, launch_stop_ev, h->proc, h->pid, 2, token, deadline)) {
        goto fail;
    }
    if (!vst3_read_frame_sync(h->ctrl_pipe, h->ctrl_rov_ev, launch_stop_ev, deadline, &h->ready_json, &h->ready_len)) {
        goto fail;
    }
    return true;

fail:
    vst3_host_stop(h, true);
    return false;
}

/* =========================================================================
 * One-shot bundle probe
 * ========================================================================= */

uint64_t iso_vst3_probe(const uint8_t *exe, size_t elen, const uint8_t *ctrl_ep, size_t celen,
                        const uint8_t *init, size_t ilen, const uint8_t *token, size_t tlen,
                        uint64_t timeout_ms, uint8_t *out, size_t ocap) {
    if (!exe || !ctrl_ep || !init || !token || tlen != 32 || !ilen || ilen > VST3_MAX_FRAME) return 0;
    char s_exe[4096], s_ctrl[256];
    if (elen == 0 || elen >= sizeof s_exe || memchr(exe, 0, elen)) return 0;
    if (celen == 0 || celen >= sizeof s_ctrl || memchr(ctrl_ep, 0, celen)) return 0;
    memcpy(s_exe, exe, elen); s_exe[elen] = 0;
    memcpy(s_ctrl, ctrl_ep, celen); s_ctrl[celen] = 0;

    if (iso_vst_scan_cancelled()) return 0;
    Vst3Host h;
    vst3_host_init(&h);
    uint64_t got = 0;
    bool ok = vst3_host_launch(&h, s_exe, s_ctrl, NULL, init, ilen, token, false, NULL, timeout_ms);
    if (ok && h.ready_json && h.ready_len > 0 && h.ready_len <= ocap) {
        memcpy(out, h.ready_json, h.ready_len);
        got = h.ready_len;
    }
    vst3_host_stop(&h, !ok);
    return got;
}

/* =========================================================================
 * Control-plane VST3 host registry (control thread only)
 * ========================================================================= */

typedef struct {
    bool used;
    char source[256];
    char filter[256];
    uint8_t *config;
    size_t config_len;
    uint64_t seq;
    Vst3Host host;
} Vst3CtlSlot;

static Vst3CtlSlot ctl_slots[VST3_MAX_HOSTS];

static bool copy_key_str(char *dst, size_t cap, const uint8_t *src, size_t len) {
    if (len == 0 || len >= cap || memchr(src, 0, len)) return false;
    memcpy(dst, src, len);
    dst[len] = 0;
    return true;
}

int32_t iso_vst3_ctl_find(const uint8_t *src, size_t slen, const uint8_t *flt, size_t flen) {
    char s[256], f[256];
    if (!copy_key_str(s, sizeof s, src, slen) || !copy_key_str(f, sizeof f, flt, flen)) return -1;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (ctl_slots[i].used && strcmp(ctl_slots[i].source, s) == 0 && strcmp(ctl_slots[i].filter, f) == 0) {
            return i;
        }
    }
    return -1;
}

bool iso_vst3_ctl_alive(int32_t slot) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used) return false;
    Vst3Host *h = &ctl_slots[slot].host;
    AcquireSRWLockShared(&h->mu);
    bool dead = h->reader_dead;
    ReleaseSRWLockShared(&h->mu);
    if (dead) return false;
    if (h->proc && WaitForSingleObject(h->proc, 0) != WAIT_TIMEOUT) return false;
    return true;
}

uint32_t iso_vst3_ctl_count(void) {
    uint32_t n = 0;
    for (int i = 0; i < VST3_MAX_HOSTS; ++i) if (ctl_slots[i].used) ++n;
    return n;
}

bool iso_vst3_ctl_slot_key(int32_t slot, uint8_t *sout, size_t scap, uint8_t *fout, size_t fcap,
                           uint64_t *slen, uint64_t *flen) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used) return false;
    size_t sl = strlen(ctl_slots[slot].source);
    size_t fl = strlen(ctl_slots[slot].filter);
    if (sl > scap || fl > fcap) return false;
    memcpy(sout, ctl_slots[slot].source, sl);
    memcpy(fout, ctl_slots[slot].filter, fl);
    *slen = sl;
    *flen = fl;
    return true;
}

uint64_t iso_vst3_ctl_get_ready(int32_t slot, uint8_t *out, size_t cap) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used) return 0;
    Vst3Host *h = &ctl_slots[slot].host;
    if (!h->ready_json || h->ready_len == 0 || h->ready_len > cap) return 0;
    memcpy(out, h->ready_json, h->ready_len);
    return h->ready_len;
}

uint64_t iso_vst3_ctl_get_config(int32_t slot, uint8_t *out, size_t cap) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used) return 0;
    if (!ctl_slots[slot].config || ctl_slots[slot].config_len == 0 || ctl_slots[slot].config_len > cap) return 0;
    memcpy(out, ctl_slots[slot].config, ctl_slots[slot].config_len);
    return ctl_slots[slot].config_len;
}

bool iso_vst3_ctl_set_config(int32_t slot, const uint8_t *cfg, size_t clen) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used || clen > VST3_MAX_FRAME) return false;
    uint8_t *copy = NULL;
    if (clen > 0) {
        copy = malloc(clen);
        if (!copy) return false;
        memcpy(copy, cfg, clen);
    }
    free(ctl_slots[slot].config);
    ctl_slots[slot].config = copy;
    ctl_slots[slot].config_len = clen;
    return true;
}

void iso_vst3_ctl_close(int32_t slot) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used) return;
    vst3_host_stop(&ctl_slots[slot].host, false);
    free(ctl_slots[slot].config);
    ctl_slots[slot].config = NULL;
    ctl_slots[slot].config_len = 0;
    ctl_slots[slot].used = false;
}

// Signal all control helpers in parallel first, then share one grace wait across them.
void iso_vst3_ctl_close_all(void) {
    HANDLE procs[VST3_MAX_HOSTS];
    DWORD nprocs = 0;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_slots[i].used) continue;
        vst3_host_begin_stop(&ctl_slots[i].host);
    }
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_slots[i].used) continue;
        vst3_host_join_reader_and_pipes(&ctl_slots[i].host);
        if (ctl_slots[i].host.proc) procs[nprocs++] = ctl_slots[i].host.proc;
    }
    if (nprocs > 0) WaitForMultipleObjects(nprocs, procs, TRUE, 500);
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_slots[i].used) continue;
        close_null(&ctl_slots[i].host.job);
    }
    if (nprocs > 0) WaitForMultipleObjects(nprocs, procs, TRUE, 1000);
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_slots[i].used) continue;
        vst3_host_free_tail(&ctl_slots[i].host);
        free(ctl_slots[i].config);
        ctl_slots[i].config = NULL;
        ctl_slots[i].config_len = 0;
        ctl_slots[i].used = false;
    }
}

int32_t iso_vst3_ctl_open(const uint8_t *src, size_t slen, const uint8_t *flt, size_t flen,
                          const uint8_t *exe, size_t elen, const uint8_t *ctrl_ep, size_t celen,
                          const uint8_t *audio_ep, size_t aelen, const uint8_t *init, size_t ilen,
                          const uint8_t *token, size_t tlen, uint64_t timeout_ms) {
    if (tlen != 32 || !ilen || ilen > VST3_MAX_FRAME) return -1;
    char s_src[256], s_flt[256], s_exe[4096], s_ctrl[256], s_aud[256];
    if (!copy_key_str(s_src, sizeof s_src, src, slen) ||
        !copy_key_str(s_flt, sizeof s_flt, flt, flen) ||
        !copy_key_str(s_exe, sizeof s_exe, exe, elen) ||
        !copy_key_str(s_ctrl, sizeof s_ctrl, ctrl_ep, celen) ||
        !copy_key_str(s_aud, sizeof s_aud, audio_ep, aelen)) {
        return -1;
    }
    int32_t slot = -1;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_slots[i].used) { slot = i; break; }
    }
    if (slot < 0) return -1;
    Vst3CtlSlot *cs = &ctl_slots[slot];
    memset(cs, 0, sizeof *cs);
    vst3_host_init(&cs->host);
    if (!vst3_host_launch(&cs->host, s_exe, s_ctrl, s_aud, init, ilen, token, true, NULL, timeout_ms) ||
        !vst3_host_start_reader(&cs->host, true)) {
        vst3_host_stop(&cs->host, true);
        return -1;
    }
    strcpy(cs->source, s_src);
    strcpy(cs->filter, s_flt);
    cs->used = true;
    return slot;
}

uint64_t iso_vst3_ctl_next_seq(int32_t slot) {
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used) return 0;
    return ++ctl_slots[slot].seq;
}

// Single end-to-end deadline across write + reply wait.
int64_t iso_vst3_ctl_cmd(int32_t slot, uint64_t tag, const uint8_t *cmd, size_t clen, uint64_t timeout_ms,
                         uint8_t *rep, size_t rcap, uint8_t *ed, size_t ecap, uint64_t *ed_len) {
    if (ed_len) *ed_len = 0;
    if (slot < 0 || slot >= VST3_MAX_HOSTS || !ctl_slots[slot].used || clen == 0 || clen > VST3_MAX_FRAME) {
        return -1;
    }
    Vst3Host *h = &ctl_slots[slot].host;
    uint64_t deadline = mono_ns() + timeout_ms * UINT64_C(1000000);

    AcquireSRWLockExclusive(&h->mu);
    if (h->reader_dead || h->waiting_reply) {
        ReleaseSRWLockExclusive(&h->mu);
        return -1;
    }
    h->waiting_reply = true;
    h->expected_tag = tag;
    h->reply_ready = false;
    ReleaseSRWLockExclusive(&h->mu);

    uint8_t head[4];
    uint32_t len32 = (uint32_t)clen;
    memcpy(head, &len32, 4);
    bool wrote = pipe_io_exact(h->ctrl_pipe, h->ctrl_wov_ev, h->stop_ev, head, 4, true, deadline) &&
                 pipe_io_exact(h->ctrl_pipe, h->ctrl_wov_ev, h->stop_ev, (uint8_t *)cmd, clen, true, deadline);

    int64_t result = -1;
    AcquireSRWLockExclusive(&h->mu);
    if (wrote) {
        while (!h->reply_ready && !h->reader_dead) {
            DWORD rem = remaining_ms(deadline);
            if (rem == 0) break;
            SleepConditionVariableSRW(&h->reply_cv, &h->mu, rem, 0);
        }
        if (h->reply_ready && h->reply_buf && h->reply_len > 0 && h->reply_len <= rcap) {
            memcpy(rep, h->reply_buf, h->reply_len);
            result = (int64_t)h->reply_len;
            if (h->reply_edit && h->reply_edit_len > 0 && h->reply_edit_len <= ecap && ed && ed_len) {
                memcpy(ed, h->reply_edit, h->reply_edit_len);
                *ed_len = h->reply_edit_len;
            }
        }
    }
    h->waiting_reply = false;
    h->reply_ready = false;
    free(h->reply_buf); h->reply_buf = NULL; h->reply_len = 0;
    free(h->reply_edit); h->reply_edit = NULL; h->reply_edit_len = 0;
    ReleaseSRWLockExclusive(&h->mu);
    return result;
}

/* =========================================================================
 * Loopback overlapped named-pipe test harness (for Blood native tests)
 * ========================================================================= */

typedef struct {
    bool used;
    HANDLE pipe;
    HANDLE rov;
    HANDLE wov;
} TestPeer;

static SRWLOCK peer_mu = SRWLOCK_INIT;
static TestPeer test_peers[VST3_MAX_PEERS];
void iso_vst_peer_close(int32_t peer);

int32_t iso_vst3_ctl_test_pair(int32_t *peer_out) {
    if (!peer_out) return -1;
    *peer_out = -1;
    int32_t slot = -1;
    for (int32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if (!ctl_slots[i].used) { slot = i; break; }
    }
    if (slot < 0) return -1;

    uint8_t ep[256];
    uint64_t elen = 0, alen = 0;
    if (!iso_vst3_pipe_endpoints(false, ep, sizeof ep, NULL, 0, &elen, &alen)) return -1;
    WCHAR wep[256];
    if (!utf8_to_wide_buf(ep, (size_t)elen, wep, (int)(sizeof wep / sizeof wep[0]))) return -1;

    HANDLE srv = create_owner_only_pipe(wep);
    if (srv == INVALID_HANDLE_VALUE) return -1;
    HANDLE sev = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE wev = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE cev_r = CreateEventW(NULL, TRUE, FALSE, NULL);
    HANDLE cev_w = CreateEventW(NULL, TRUE, FALSE, NULL);
    if (!sev || !wev || !cev_r || !cev_w) {
        CloseHandle(srv);
        close_null(&sev); close_null(&wev); close_null(&cev_r); close_null(&cev_w);
        return -1;
    }
    OVERLAPPED ov;
    memset(&ov, 0, sizeof ov);
    ov.hEvent = sev;
    BOOL c_ok = ConnectNamedPipe(srv, &ov);
    DWORD c_err = c_ok ? 0 : GetLastError();
    if (!c_ok && c_err != ERROR_IO_PENDING && c_err != ERROR_PIPE_CONNECTED) {
        CloseHandle(srv);
        close_null(&sev); close_null(&wev); close_null(&cev_r); close_null(&cev_w);
        return -1;
    }
    HANDLE cli = CreateFileW(
        wep, GENERIC_READ | GENERIC_WRITE, 0, NULL, OPEN_EXISTING,
        FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL
    );
    if (cli == INVALID_HANDLE_VALUE) {
        CancelIoEx(srv, &ov);
        DWORD dummy = 0;
        if (!c_ok && c_err == ERROR_IO_PENDING) GetOverlappedResult(srv, &ov, &dummy, TRUE);
        CloseHandle(srv);
        close_null(&sev); close_null(&wev); close_null(&cev_r); close_null(&cev_w);
        return -1;
    }
    if (!c_ok && c_err == ERROR_IO_PENDING) {
        DWORD dummy = 0;
        if (!GetOverlappedResult(srv, &ov, &dummy, TRUE)) {
            CloseHandle(cli);
            CloseHandle(srv);
            close_null(&sev); close_null(&wev); close_null(&cev_r); close_null(&cev_w);
            return -1;
        }
    }

    int32_t pidx = -1;
    AcquireSRWLockExclusive(&peer_mu);
    for (int32_t i = 0; i < VST3_MAX_PEERS; ++i) {
        if (!test_peers[i].used) {
            test_peers[i].used = true;
            test_peers[i].pipe = cli;
            test_peers[i].rov = cev_r;
            test_peers[i].wov = cev_w;
            pidx = i;
            break;
        }
    }
    ReleaseSRWLockExclusive(&peer_mu);
    if (pidx < 0) {
        CloseHandle(cli);
        CloseHandle(srv);
        close_null(&sev); close_null(&wev); close_null(&cev_r); close_null(&cev_w);
        return -1;
    }

    Vst3CtlSlot *cs = &ctl_slots[slot];
    memset(cs, 0, sizeof *cs);
    vst3_host_init(&cs->host);
    cs->host.ctrl_pipe = srv;
    cs->host.ctrl_rov_ev = sev;
    cs->host.ctrl_wov_ev = wev;
    if (!vst3_host_start_reader(&cs->host, true)) {
        vst3_host_stop(&cs->host, true);
        iso_vst_peer_close(pidx);
        return -1;
    }
    strcpy(cs->source, "test");
    strcpy(cs->filter, "test");
    cs->used = true;
    *peer_out = pidx;
    return slot;
}

int32_t iso_vst_peer_read(int32_t peer, uint8_t *buf, size_t len, int64_t timeout_ms) {
    if (peer < 0 || peer >= VST3_MAX_PEERS) return -1;
    AcquireSRWLockShared(&peer_mu);
    HANDLE p = test_peers[peer].used ? test_peers[peer].pipe : INVALID_HANDLE_VALUE;
    HANDLE ev = test_peers[peer].used ? test_peers[peer].rov : NULL;
    ReleaseSRWLockShared(&peer_mu);
    if (p == INVALID_HANDLE_VALUE || !ev) return -1;
    uint64_t dl = timeout_ms > 0 ? mono_ns() + (uint64_t)timeout_ms * UINT64_C(1000000) : 0;
    return pipe_io_exact(p, ev, NULL, buf, len, false, dl) ? 1 : -1;
}

int32_t iso_vst_peer_write(int32_t peer, const uint8_t *buf, size_t len, int64_t timeout_ms) {
    if (peer < 0 || peer >= VST3_MAX_PEERS) return -1;
    AcquireSRWLockShared(&peer_mu);
    HANDLE p = test_peers[peer].used ? test_peers[peer].pipe : INVALID_HANDLE_VALUE;
    HANDLE ev = test_peers[peer].used ? test_peers[peer].wov : NULL;
    ReleaseSRWLockShared(&peer_mu);
    if (p == INVALID_HANDLE_VALUE || !ev) return -1;
    uint64_t dl = timeout_ms > 0 ? mono_ns() + (uint64_t)timeout_ms * UINT64_C(1000000) : 0;
    return pipe_io_exact(p, ev, NULL, (uint8_t *)buf, len, true, dl) ? 1 : -1;
}

void iso_vst_peer_close(int32_t peer) {
    if (peer < 0 || peer >= VST3_MAX_PEERS) return;
    HANDLE p = INVALID_HANDLE_VALUE, r = NULL, w = NULL;
    AcquireSRWLockExclusive(&peer_mu);
    if (test_peers[peer].used) {
        p = test_peers[peer].pipe;
        r = test_peers[peer].rov;
        w = test_peers[peer].wov;
        test_peers[peer].used = false;
        test_peers[peer].pipe = INVALID_HANDLE_VALUE;
        test_peers[peer].rov = NULL;
        test_peers[peer].wov = NULL;
    }
    ReleaseSRWLockExclusive(&peer_mu);
    if (p != INVALID_HANDLE_VALUE) {
        CancelIoEx(p, NULL);
        CloseHandle(p);
    }
    close_null(&r);
    close_null(&w);
}

/* =========================================================================
 * Off-media-thread audio helper config parsing & folder/bundle containment
 * ========================================================================= */

static bool is_ascii_drive(char c) {
    return (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z');
}

static bool is_abs_disk_str(const char *s, size_t n) {
    if (n >= 3 && is_ascii_drive(s[0]) && s[1] == ':' && (s[2] == '\\' || s[2] == '/')) return true;
    return n >= 7 && memcmp(s, "\\\\?\\", 4) == 0 && is_ascii_drive(s[4]) && s[5] == ':' && s[6] == '\\';
}

static bool ends_with_vst3_ci(const char *s, size_t n) {
    return n >= 5 && _strnicmp(s + n - 5, ".vst3", 5) == 0;
}

static bool path_inside_ci(const char *child, size_t clen, const char *root, size_t rlen) {
    if (rlen == 0) return false;
    if (root[rlen - 1] == '\\') {
        return clen > rlen && _strnicmp(child, root, rlen) == 0;
    }
    return clen > rlen + 1 && _strnicmp(child, root, rlen) == 0 && child[rlen] == '\\';
}

static bool resolve_helper_exe_worker(char *exe_out, size_t cap) {
    char *ovr = NULL;
    size_t olen = 0;
    if (vst_env_dup(1, &ovr, &olen)) {
        bool ok = ovr != NULL && olen > 0 && olen < cap &&
                  is_abs_disk_str(ovr, olen) && !strchr(ovr, '"') &&
                  iso_vst_exe_trusted((const uint8_t *)ovr, olen);
        if (ok) memcpy(exe_out, ovr, olen + 1);
        free(ovr);
        return ok;
    }
    char *self = NULL;
    size_t slen = 0;
    if (!vst_env_dup(0, &self, &slen) || !self || slen == 0) {
        free(self);
        return false;
    }
    const char *slash1 = strrchr(self, '\\');
    const char *slash2 = strrchr(self, '/');
    const char *slash = (slash1 && slash2) ? (slash1 > slash2 ? slash1 : slash2) : (slash1 ? slash1 : slash2);
    if (!slash) { free(self); return false; }
    size_t plen = (size_t)(slash - self);
    int n = snprintf(exe_out, cap, "%.*s\\isocast-vst3.exe", (int)plen, self);
    free(self);
    if (n <= 0 || (size_t)n >= cap) return false;
    return iso_vst_exe_trusted((const uint8_t *)exe_out, (size_t)n);
}

static bool check_folder_contains(const char *folder, size_t flen, const char *canon_bundle, size_t blen) {
    if (!flen || flen >= 4096) return false;
    uint8_t root_buf[4096];
    uint64_t rlen = iso_vst_resolve((const uint8_t *)folder, flen, root_buf, sizeof root_buf - 1);
    if (rlen == 0 || rlen >= sizeof root_buf) return false;
    root_buf[rlen] = 0;
    WCHAR wroot[4096];
    if (!utf8_to_wide_buf(root_buf, (size_t)rlen, wroot, (int)(sizeof wroot / sizeof wroot[0]))) return false;
    DWORD attrs = GetFileAttributesW(wroot);
    if (attrs == INVALID_FILE_ATTRIBUTES || !(attrs & FILE_ATTRIBUTE_DIRECTORY)) return false;
    return path_inside_ci(canon_bundle, blen, (const char *)root_buf, (size_t)rlen);
}

static bool resolve_allowed_bundle_worker(const char *raw, size_t rlen, char *canon_out, size_t cap, size_t *out_len) {
    if (!rlen || !is_abs_disk_str(raw, rlen) || !ends_with_vst3_ci(raw, rlen)) return false;
    uint64_t blen = iso_vst_resolve((const uint8_t *)raw, rlen, (uint8_t *)canon_out, cap - 1);
    if (blen == 0 || blen >= cap) return false;
    canon_out[blen] = 0;
    if (!ends_with_vst3_ci(canon_out, (size_t)blen)) return false;

    WCHAR wcanon[4096];
    if (!utf8_to_wide_buf((const uint8_t *)canon_out, (size_t)blen, wcanon, (int)(sizeof wcanon / sizeof wcanon[0]))) {
        return false;
    }
    DWORD attrs = GetFileAttributesW(wcanon);
    if (attrs == INVALID_FILE_ATTRIBUTES) return false;

    char *path_env = NULL;
    size_t plen = 0;
    if (vst_env_dup(2, &path_env, &plen)) {
        if (!path_env) return false; // exceeded VST3_MAX_ENV -> fail closed
        bool ok = false;
        char seg[4096];
        size_t slen = 0;
        bool in_quote = false;
        for (size_t i = 0; i <= plen; ++i) {
            char c = (i < plen) ? path_env[i] : ';';
            if (c == '"' && i < plen) {
                in_quote = !in_quote;
            } else if (c == ';' && !in_quote) {
                if (slen > 0 && check_folder_contains(seg, slen, canon_out, (size_t)blen)) {
                    ok = true;
                    break;
                }
                slen = 0;
            } else if (slen + 1 < sizeof seg) {
                seg[slen++] = c;
            } else {
                slen = sizeof seg - 1;
            }
        }
        free(path_env);
        if (ok && out_len) *out_len = (size_t)blen;
        return ok;
    }

    // Default Windows VST3 folders.
    bool allowed = false;
    char *common = NULL, *pf = NULL, *local = NULL;
    size_t clen = 0, pflen = 0, llen = 0;
    char def[4096];
    if (vst_env_dup(3, &common, &clen) && common && clen > 0) {
        int n = snprintf(def, sizeof def, "%s\\VST3", common);
        if (n > 0 && (size_t)n < sizeof def && check_folder_contains(def, (size_t)n, canon_out, (size_t)blen)) {
            allowed = true;
        }
    } else if (vst_env_dup(4, &pf, &pflen) && pf && pflen > 0) {
        int n = snprintf(def, sizeof def, "%s\\Common Files\\VST3", pf);
        if (n > 0 && (size_t)n < sizeof def && check_folder_contains(def, (size_t)n, canon_out, (size_t)blen)) {
            allowed = true;
        }
    }
    if (!allowed && vst_env_dup(5, &local, &llen) && local && llen > 0) {
        int n = snprintf(def, sizeof def, "%s\\Programs\\Common\\VST3", local);
        if (n > 0 && (size_t)n < sizeof def && check_folder_contains(def, (size_t)n, canon_out, (size_t)blen)) {
            allowed = true;
        }
    }
    free(common);
    free(pf);
    free(local);
    if (allowed && out_len) *out_len = (size_t)blen;
    return allowed;
}

/* =========================================================================
 * Audio-plane VST3 worker streams (non-blocking media thread)
 * ========================================================================= */

typedef struct {
    uint8_t magic[4];
    uint32_t number[2];
    uint32_t flags;
    float main[VST3_SAMPLES];
    float side[VST3_SAMPLES];
} Vst3WireReq;

typedef struct {
    uint8_t magic[4];
    uint32_t number[2];
    uint32_t latency;
    uint32_t flags;
    float main[VST3_SAMPLES];
} Vst3WireRep;

_Static_assert(sizeof(Vst3WireReq) == 7696 && sizeof(Vst3WireRep) == 3860, "VST3 wire layout");

typedef struct {
    uint64_t number;
    uint32_t flags;
    float main[VST3_SAMPLES];
    float side[VST3_SAMPLES];
} Vst3InItem;

typedef struct {
    uint64_t number;
    bool bypassed;
    float main[VST3_SAMPLES];
} Vst3OutItem;

typedef struct Vst3AudioStream {
    bool no_worker;
    bool cap_wait;
    uint32_t bus;
    uint32_t id;
    bool retry_start;
    uint8_t *config;
    size_t config_len;

    HANDLE thread;
    HANDLE stop_ev;
    HANDLE work_ev;
    HANDLE out_ev;
    HANDLE wait_timer;
    _Atomic bool ready;
    _Atomic bool failed;
    _Atomic bool bypassed;
    _Atomic bool retired;
    _Atomic bool done;
    _Atomic uint64_t media_serial;

    // Lock-free SPSC queues (media->worker in_q, worker->media out_q): zero shared locks.
    Vst3InItem in_q[VST3_DEPTH];
    _Atomic uint32_t in_head;
    _Atomic uint32_t in_tail;

    Vst3OutItem out_q[VST3_DEPTH];
    _Atomic uint32_t out_head;
    _Atomic uint32_t out_tail;

    // Media-thread-only state (never touched by worker).
    uint64_t epoch;
    uint64_t next;
    uint64_t serial;
    unsigned pos;
    unsigned buffered;
    unsigned missed;
    uint64_t first_miss_ns;
    uint64_t last_used_ns;
    bool started;
    bool reset;
    bool wait_armed;
    uint8_t silent_mode;
    unsigned bypass_run;
    bool ever_wet;
    bool has_early;
    Vst3OutItem early;
    uint64_t queued_num[VST3_DELAY];
    float dry[VST3_DELAY][VST3_SAMPLES];
    float playing[VST3_SAMPLES];
    float staging_main[VST3_SAMPLES];
    float staging_side[VST3_SAMPLES];

    struct Vst3AudioStream *next_retired;
} Vst3AudioStream;

static SRWLOCK vst3_audio_mu = SRWLOCK_INIT;
static Vst3AudioStream *vst3_mixers[VST3_BUSES][VST3_MAX_HOSTS];
enum { VST_SILENT_NONE = 0, VST_SILENT_SOFT = 1, VST_SILENT_HARD = 2, VST_SOFT_MAX_BYPASS = 8 };
static uint8_t vst_max_mode(uint8_t a, uint8_t b) { return a > b ? a : b; }
static uint8_t vst3_pending_silent[VST3_BUSES][VST3_MAX_HOSTS];
static bool vst3_pending_reopen[VST3_BUSES][VST3_MAX_HOSTS];
static bool vst3_reserved[VST3_BUSES][VST3_MAX_HOSTS];
static uint64_t vst3_cap_since[VST3_BUSES][VST3_MAX_HOSTS];
static uint32_t vst3_demand[VST3_BUSES] = { 0xffffu, 0xffffu, 0xffffu, 0xffffu, 0xffffu, 0xffffu };
static uint64_t vst3_busy_until[VST3_BUSES][VST3_MAX_HOSTS];
static Vst3AudioStream *vst3_retired_head = NULL;
static _Atomic unsigned vst3_audio_workers = 0;

static void vst3_audio_free_stream(Vst3AudioStream *s) {
    close_null(&s->thread);
    close_null(&s->stop_ev);
    close_null(&s->work_ev);
    close_null(&s->out_ev);
    close_null(&s->wait_timer);
    free(s->config);
    free(s);
}

// Strictly non-blocking reap: only frees threads whose OS handle is already signaled.
static void vst3_audio_reap_nonblocking_locked(void) {
    Vst3AudioStream **pp = &vst3_retired_head;
    while (*pp) {
        Vst3AudioStream *cur = *pp;
        if (atomic_load_explicit(&cur->done, memory_order_acquire) &&
            (!cur->thread || WaitForSingleObject(cur->thread, 0) == WAIT_OBJECT_0)) {
            *pp = cur->next_retired;
            vst3_audio_free_stream(cur);
        } else {
            pp = &cur->next_retired;
        }
    }
}

static void vst3_copy_delay_state(Vst3AudioStream *dst, const Vst3AudioStream *src) {
    if (!dst || !src) return;
    dst->started = src->started;
    dst->epoch = src->epoch;
    dst->next = src->next;
    dst->serial = src->serial;
    dst->pos = src->pos;
    dst->buffered = src->buffered;
    memcpy(dst->dry, src->dry, sizeof dst->dry);
    memcpy(dst->playing, src->playing, sizeof dst->playing);
    memcpy(dst->staging_main, src->staging_main, sizeof dst->staging_main);
    memcpy(dst->staging_side, src->staging_side, sizeof dst->staging_side);
    atomic_store_explicit(&dst->media_serial, src->serial, memory_order_release);
}

static void vst3_audio_retire_locked(Vst3AudioStream *s) {
    if (!s) return;
    if (s->no_worker) {
        vst3_audio_free_stream(s);
        return;
    }
    atomic_store_explicit(&s->retired, true, memory_order_release);
    if (s->stop_ev) SetEvent(s->stop_ev);
    s->next_retired = vst3_retired_head;
    vst3_retired_head = s;
}

static Vst3AudioStream *vst3_install_stub_locked(uint32_t id, uint32_t bus,
                                                 const uint8_t *cfg, size_t clen, bool cap_wait) {
    Vst3AudioStream *prev = vst3_mixers[bus][id];
    if (prev && prev->no_worker) {
        if (prev->config_len != clen || (clen && memcmp(prev->config, cfg, clen) != 0)) {
            uint8_t *next_cfg = clen ? malloc(clen) : NULL;
            if (!clen || next_cfg) {
                if (clen) memcpy(next_cfg, cfg, clen);
                free(prev->config);
                prev->config = next_cfg;
                prev->config_len = clen;
            }
        }
        prev->cap_wait = cap_wait;
        atomic_store_explicit(&prev->failed, true, memory_order_release);
        return prev;
    }
    Vst3AudioStream *stub = calloc(1, sizeof *stub);
    if (!stub) return NULL;
    stub->no_worker = true;
    stub->cap_wait = cap_wait;
    stub->bus = bus;
    stub->id = id;
    uint8_t pm = vst_max_mode(vst3_pending_silent[bus][id], prev ? prev->silent_mode : VST_SILENT_NONE);
    stub->silent_mode = (bus != 5 && pm == VST_SILENT_HARD) ? VST_SILENT_HARD : VST_SILENT_NONE;
    if (!cap_wait) {
        vst3_pending_silent[bus][id] = VST_SILENT_NONE;
        vst3_pending_reopen[bus][id] = false;
        vst3_reserved[bus][id] = false;
    }
    if (clen) {
        stub->config = malloc(clen);
        if (!stub->config) { free(stub); return NULL; }
        memcpy(stub->config, cfg, clen);
    }
    stub->config_len = clen;
    stub->reset = true;
    atomic_store_explicit(&stub->failed, true, memory_order_release);
    atomic_store_explicit(&stub->done, true, memory_order_release);
    if (prev) {
        if (stub->silent_mode == VST_SILENT_NONE) vst3_copy_delay_state(stub, prev);
        vst3_audio_retire_locked(prev);
    }
    vst3_mixers[bus][id] = stub;
    return stub;
}

static bool vst3_ready_matches(const uint8_t *json, size_t len, const char *want_cid) {
    size_t ks = 0, ke = 0, ls = 0, le = 0, cs = 0, ce = 0;
    uint64_t lat = 0;
    if (!json || !len) return false;
    if (!json_obj_find(json, len, "kind", &ks, &ke) || !json_is_str_lit(json, ks, ke, "ready")) return false;
    if (!json_obj_find(json, len, "latency_samples", &ls, &le) ||
        !json_parse_exact_u64(json, ls, le, &lat) || lat > VST3_MAX_LATENCY) {
        return false;
    }
    if (!json_obj_find(json, len, "class", &cs, &ce) || cs >= ce || json[cs] != '{') return false;
    if (want_cid && want_cid[0]) {
        size_t ids = 0, ide = 0;
        if (!json_obj_find(json + cs, ce - cs, "class_id", &ids, &ide) ||
            !json_is_str_lit(json + cs, ids, ide, want_cid)) {
            return false;
        }
    }
    return true;
}

static bool vst3_audio_prepare_in_worker(const Vst3AudioStream *s, char exe[4096], char ctrl_ep[256],
                                         char audio_ep[256], uint8_t **init_out, size_t *init_len,
                                         uint8_t token[32], char want_cid[33]) {
    *init_out = NULL;
    *init_len = 0;
    want_cid[0] = 0;
    if (!s->config || s->config_len == 0 || s->config_len > VST3_MAX_FRAME) return false;
    size_t pos = 0;
    if (!json_skip_value(s->config, s->config_len, &pos, 0) ||
        json_skip_ws(s->config, s->config_len, pos) != s->config_len) {
        return false;
    }
    size_t ps = 0, pe = 0;
    char raw_plugin[4096], bundle[4096];
    size_t raw_len = 0, bundle_len = 0;
    if (!json_obj_find(s->config, s->config_len, "plugin", &ps, &pe) ||
        !json_unescape_str(s->config, ps, pe, raw_plugin, sizeof raw_plugin, &raw_len) ||
        raw_len == 0) {
        return false;
    }
    if (!resolve_helper_exe_worker(exe, 4096)) return false;
    if (!resolve_allowed_bundle_worker(raw_plugin, raw_len, bundle, sizeof bundle, &bundle_len)) return false;

    bool has_sc = false;
    if (s->bus != 5) {
        size_t scs = 0, sce = 0;
        char sc_buf[256];
        size_t sclen = 0;
        if (json_obj_find(s->config, s->config_len, "sidechain_source", &scs, &sce) &&
            !(sce - scs == 4 && memcmp(s->config + scs, "null", 4) == 0)) {
            if (json_unescape_str(s->config, scs, sce, sc_buf, sizeof sc_buf, &sclen) && sclen > 0) {
                has_sc = true;
            }
        }
    }

    size_t cids = 0, cide = 0;
    if (json_obj_find(s->config, s->config_len, "class_id", &cids, &cide) &&
        !(cide - cids == 4 && memcmp(s->config + cids, "null", 4) == 0)) {
        char raw_cid[64];
        size_t clen = 0;
        if (!json_unescape_str(s->config, cids, cide, raw_cid, sizeof raw_cid, &clen) || clen != 32) {
            return false;
        }
        for (int i = 0; i < 32; ++i) {
            int h = hex_nibble((uint8_t)raw_cid[i]);
            if (h < 0) return false;
            want_cid[i] = (raw_cid[i] >= 'a' && raw_cid[i] <= 'f') ? (char)(raw_cid[i] - 32) : raw_cid[i];
        }
        want_cid[32] = 0;
    }

    const uint8_t *st_ptr[2] = { NULL, NULL };
    size_t st_len[2] = { 0, 0 };
    const char *st_keys[2] = { "state", "controller_state" };
    for (int i = 0; i < 2; ++i) {
        size_t vs = 0, ve = 0;
        if (!json_obj_find(s->config, s->config_len, st_keys[i], &vs, &ve)) continue;
        if (ve - vs == 4 && memcmp(s->config + vs, "null", 4) == 0) continue;
        if (ve - vs < 2 || s->config[vs] != '"' || s->config[ve - 1] != '"') return false;
        if (!valid_b64_chunk(s->config + vs + 1, (ve - vs) - 2)) return false;
        st_ptr[i] = s->config + vs + 1;
        st_len[i] = (ve - vs) - 2;
    }

    uint64_t cl = 0, al = 0;
    if (!iso_vst3_pipe_endpoints(true, (uint8_t *)ctrl_ep, 256, (uint8_t *)audio_ep, 256, &cl, &al)) return false;
    uint8_t rnd[16];
    if (!fill_random(rnd, sizeof rnd)) return false;
    static const char hex[] = "0123456789abcdef";
    for (int i = 0; i < 16; ++i) {
        token[i * 2] = (uint8_t)hex[(rnd[i] >> 4) & 0xF];
        token[i * 2 + 1] = (uint8_t)hex[rnd[i] & 0xF];
    }

    JsonBuf jb = { NULL, 0, 0 };
    bool ok = jbuf_lit(&jb, "{\"version\":1,\"token\":\"") &&
              jbuf_raw(&jb, (const char *)token, 32) &&
              jbuf_lit(&jb, "\",\"ctrl_endpoint\":") &&
              jbuf_escaped(&jb, ctrl_ep, (size_t)cl) &&
              jbuf_lit(&jb, ",\"audio_endpoint\":") &&
              jbuf_escaped(&jb, audio_ep, (size_t)al) &&
              jbuf_lit(&jb, ",\"mode\":{\"kind\":\"host\",\"bundle_path\":") &&
              jbuf_escaped(&jb, bundle, bundle_len) &&
              jbuf_lit(&jb, ",\"sample_rate\":48000,\"max_block_size\":480,\"sidechain_enabled\":") &&
              jbuf_lit(&jb, has_sc ? "true" : "false") &&
              jbuf_lit(&jb, ",\"title\":\"Isocast\"");
    if (ok && want_cid[0]) {
        ok = jbuf_lit(&jb, ",\"class_id\":\"") && jbuf_raw(&jb, want_cid, 32) && jbuf_lit(&jb, "\"");
    }
    for (int i = 0; ok && i < 2; ++i) {
        if (!st_ptr[i]) continue;
        ok = jbuf_lit(&jb, ",\"") && jbuf_lit(&jb, st_keys[i]) && jbuf_lit(&jb, "\":\"") &&
             jbuf_raw(&jb, (const char *)st_ptr[i], st_len[i]) && jbuf_lit(&jb, "\"");
    }
    ok = ok && jbuf_lit(&jb, "}}\n");
    if (!ok) {
        free(jb.data);
        return false;
    }
    *init_out = jb.data;
    *init_len = jb.len;
    return true;
}

static DWORD WINAPI vst3_audio_worker(LPVOID arg) {
    Vst3AudioStream *s = (Vst3AudioStream *)arg;
    // Never inherit real-time media priority into third-party plugin workers.
    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);

    Vst3Host h;
    vst3_host_init(&h);
    char exe[4096], ctrl_ep[256], audio_ep[256], want_cid[33];
    uint8_t *init_line = NULL;
    size_t init_len = 0;
    uint8_t token[32];

    bool open_ok = false;
    unsigned max_attempts = s->retry_start ? 7u : 1u;
    uint64_t retry_until = mono_ns() + VST_RETRY_WINDOW_NS;
    for (unsigned attempt = 0; attempt < max_attempts; ++attempt) {
        if (atomic_load_explicit(&s->retired, memory_order_acquire)) break;
        if (attempt > 0) {
            if (WaitForSingleObject(s->stop_ev, VST_START_BACKOFF_MS[attempt - 1]) == WAIT_OBJECT_0) break;
            if (atomic_load_explicit(&s->retired, memory_order_acquire)) break;
        }
        bool last_try = attempt > 0 && mono_ns() >= retry_until;
        vst3_host_init(&h);
        init_line = NULL;
        init_len = 0;
        open_ok = vst3_audio_prepare_in_worker(s, exe, ctrl_ep, audio_ep, &init_line, &init_len, token, want_cid) &&
                  !atomic_load_explicit(&s->retired, memory_order_acquire) &&
                  vst3_host_launch(&h, exe, ctrl_ep, audio_ep, init_line, init_len, token, true, s->stop_ev, 2000) &&
                  vst3_ready_matches(h.ready_json, h.ready_len, want_cid) &&
                  vst3_host_start_reader(&h, false);
        free(init_line);
        init_line = NULL;
        if (open_ok) break;
        vst3_host_stop(&h, true);
        if (last_try) break;
    }
    if (!open_ok) {
        vst3_host_stop(&h, true);
        if (!atomic_load_explicit(&s->retired, memory_order_acquire)) {
            atomic_store_explicit(&s->failed, true, memory_order_release);
        }
        atomic_fetch_sub_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
        atomic_store_explicit(&s->done, true, memory_order_release);
        return 0;
    }
    atomic_store_explicit(&s->ready, true, memory_order_release);

    Vst3WireReq wreq;
    Vst3WireRep wrep;
    memcpy(wreq.magic, "V3AQ", 4);
    unsigned slow = 0;
    uint64_t last_num = 0;
    bool ok = true;

    while (ok && !atomic_load_explicit(&s->retired, memory_order_acquire) &&
           !atomic_load_explicit(&s->failed, memory_order_acquire)) {
        Vst3InItem item;
        bool have = false;
        for (;;) {
            if (atomic_load_explicit(&s->retired, memory_order_acquire) ||
                atomic_load_explicit(&s->failed, memory_order_acquire)) {
                break;
            }
            uint32_t head = atomic_load_explicit(&s->in_head, memory_order_relaxed);
            uint32_t tail = atomic_load_explicit(&s->in_tail, memory_order_acquire);
            if (head == tail) {
                HANDLE hs[2] = { s->stop_ev, s->work_ev };
                if (WaitForMultipleObjects(2, hs, FALSE, INFINITE) == WAIT_OBJECT_0) break;
                continue;
            }
            item = s->in_q[head & (VST3_DEPTH - 1)];
            atomic_store_explicit(&s->in_head, head + 1, memory_order_release);
            uint64_t cur_serial = atomic_load_explicit(&s->media_serial, memory_order_acquire);
            if (cur_serial >= VST3_DELAY && item.number <= cur_serial - VST3_DELAY) continue;
            have = true;
            break;
        }
        if (!have) break;

        if (last_num != 0 && item.number != last_num + 1) item.flags |= 2u;
        last_num = item.number;
        memcpy(wreq.number, &item.number, 8);
        wreq.flags = item.flags;
        memcpy(wreq.main, item.main, sizeof wreq.main);
        bool has_side = (item.flags & 1u) != 0;
        size_t send_n = offsetof(Vst3WireReq, side);
        if (has_side) {
            memcpy(wreq.side, item.side, sizeof wreq.side);
            send_n = sizeof wreq;
        }

        uint64_t started = mono_ns();
        uint64_t io_deadline = started + (uint64_t)VST3_AUDIO_IO_MS * UINT64_C(1000000);
        bool sent = pipe_io_exact(h.audio_pipe, h.audio_wov_ev, s->stop_ev, (uint8_t *)&wreq, send_n, true, io_deadline);
        bool got = sent && pipe_io_exact(h.audio_pipe, h.audio_rov_ev, s->stop_ev, (uint8_t *)&wrep, sizeof wrep, false, io_deadline);
        uint64_t elapsed = mono_ns() - started;

        uint64_t got_num = 0;
        memcpy(&got_num, wrep.number, 8);
        if (!got || memcmp(wrep.magic, "V3AR", 4) != 0 || got_num != item.number ||
            wrep.latency > VST3_MAX_LATENCY || (wrep.flags & ~1u) != 0) {
            ok = false;
            break;
        }
        bool byp = (wrep.flags & 1u) != 0;
        if (byp) {
            atomic_store_explicit(&s->bypassed, true, memory_order_release);
        } else if (elapsed >= SLOW_BLOCK_NS) {
            if (++slow >= VST3_MAX_SLOW) {
                ok = false;
                break;
            }
        } else {
            slow = 0;
        }

        Vst3OutItem out_item;
        out_item.number = item.number;
        out_item.bypassed = byp;
        if (!byp) {
            for (unsigned i = 0; i < VST3_SAMPLES; ++i) out_item.main[i] = safe_pcm(wrep.main[i]);
        } else {
            memset(out_item.main, 0, sizeof out_item.main);
        }

        uint32_t ohead = atomic_load_explicit(&s->out_head, memory_order_acquire);
        uint32_t otail = atomic_load_explicit(&s->out_tail, memory_order_relaxed);
        if ((uint32_t)(otail - ohead) < VST3_DEPTH) {
            s->out_q[otail & (VST3_DEPTH - 1)] = out_item;
            atomic_store_explicit(&s->out_tail, otail + 1, memory_order_release);
            SetEvent(s->out_ev);
        }
    }

    if (!ok && !atomic_load_explicit(&s->retired, memory_order_acquire)) {
        atomic_store_explicit(&s->failed, true, memory_order_release);
        SetEvent(s->out_ev);
    }
    vst3_host_stop(&h, !ok);
    atomic_fetch_sub_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
    atomic_store_explicit(&s->done, true, memory_order_release);
    return 0;
}

// Spawn an audio worker off the media thread.
// Returns: 1 = spawned, 0 = transiently busy (retry later), -1 = allocation/OS error.
static bool vst3_any_draining_locked(void) {
    for (Vst3AudioStream *cur = vst3_retired_head; cur; cur = cur->next_retired) {
        if (!atomic_load_explicit(&cur->done, memory_order_acquire)) return true;
    }
    return false;
}

static bool vst3_slot_retiring_locked(uint32_t id, uint32_t bus) {
    for (Vst3AudioStream *cur = vst3_retired_head; cur; cur = cur->next_retired) {
        if (cur->bus == bus && cur->id == id &&
            !atomic_load_explicit(&cur->done, memory_order_acquire)) {
            return true;
        }
    }
    return false;
}

static bool vst3_is_admitted(const Vst3AudioStream *s) {
    return s && !s->no_worker &&
           !atomic_load_explicit(&s->done, memory_order_acquire) &&
           !atomic_load_explicit(&s->failed, memory_order_acquire);
}

static unsigned vst3_reserved_count_locked(void) {
    unsigned n = 0;
    for (uint32_t b = 0; b < VST3_BUSES; ++b) {
        if (b == 5) continue;
        for (uint32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
            if (vst3_reserved[b][i]) ++n;
        }
    }
    return n;
}

static bool vst3_at_cap_locked(uint32_t bus, uint32_t id) {
    unsigned w = atomic_load_explicit(&vst3_audio_workers, memory_order_acquire);
    if (w >= VST3_MAX_HOSTS) return true;
    if (bus != 5 && vst3_reserved[bus][id]) return false;
    return w + vst3_reserved_count_locked() >= VST3_MAX_HOSTS;
}

static void vst3_retire_slot_locked(uint32_t id, uint32_t bus, bool hard, bool known_wet) {
    Vst3AudioStream *s = vst3_mixers[bus][id];
    uint8_t cur = vst_max_mode(vst3_pending_silent[bus][id], s ? s->silent_mode : VST_SILENT_NONE);
    uint8_t next = VST_SILENT_NONE;
    if (hard || cur == VST_SILENT_HARD) {
        next = VST_SILENT_HARD;
    } else if (known_wet || cur == VST_SILENT_SOFT || (s && s->ever_wet)) {
        next = VST_SILENT_SOFT;
    }
    bool demanded = (vst3_demand[bus] & (1u << id)) != 0;
    bool keep_res = demanded && (vst3_reserved[bus][id] || vst3_is_admitted(s));
    if (s) {
        vst3_audio_retire_locked(s);
        vst3_mixers[bus][id] = NULL;
    }
    vst3_pending_silent[bus][id] = next;
    vst3_pending_reopen[bus][id] = (next != VST_SILENT_NONE);
    vst3_reserved[bus][id] = keep_res;
    vst3_busy_until[bus][id] = 0;
    vst3_cap_since[bus][id] = 0;
}

static bool vst3_evict_idle_locked(uint32_t skip_bus, uint32_t skip_id) {
    uint32_t best_b = 0, best_i = 0;
    uint64_t best_ns = UINT64_MAX;
    bool found = false;
    for (uint32_t b = 0; b < VST3_BUSES; ++b) {
        if (b == 5) continue;
        for (uint32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
            if (b == skip_bus && i == skip_id) continue;
            if ((vst3_demand[b] & (1u << i)) != 0) continue;
            Vst3AudioStream *cand = vst3_mixers[b][i];
            if (!cand || cand->no_worker || atomic_load_explicit(&cand->done, memory_order_acquire) ||
                atomic_load_explicit(&cand->retired, memory_order_acquire)) continue;
            if (!found || cand->last_used_ns < best_ns) {
                best_ns = cand->last_used_ns;
                best_b = b;
                best_i = i;
                found = true;
            }
        }
    }
    if (!found) return false;
    Vst3AudioStream *victim = vst3_mixers[best_b][best_i];
    uint8_t cur = vst_max_mode(vst3_pending_silent[best_b][best_i], victim->silent_mode);
    if (cur == VST_SILENT_HARD) vst3_pending_silent[best_b][best_i] = VST_SILENT_HARD;
    else if (cur == VST_SILENT_SOFT || victim->ever_wet) vst3_pending_silent[best_b][best_i] = VST_SILENT_SOFT;
    vst3_pending_reopen[best_b][best_i] = true;
    vst3_audio_retire_locked(victim);
    vst3_mixers[best_b][best_i] = NULL;
    return true;
}

static int vst3_audio_spawn_locked(uint32_t id, uint32_t bus, const uint8_t *cfg, size_t clen, uint64_t now) {
    Vst3AudioStream *prev = vst3_mixers[bus][id];
    if (prev) {
        if (bus != 5) vst3_pending_silent[bus][id] = vst_max_mode(vst3_pending_silent[bus][id], prev->silent_mode);
        if (!prev->no_worker) {
            vst3_audio_retire_locked(prev);
            vst3_mixers[bus][id] = NULL;
            prev = NULL;
        }
    }
    if (vst3_at_cap_locked(bus, id)) {
        return 0;
    }
    Vst3AudioStream *s = calloc(1, sizeof *s);
    if (!s) return -1;
    s->bus = bus;
    s->id = id;
    if (clen) {
        s->config = malloc(clen);
        if (!s->config) { free(s); return -1; }
        memcpy(s->config, cfg, clen);
    }
    s->config_len = clen;
    s->silent_mode = (bus != 5) ? vst3_pending_silent[bus][id] : VST_SILENT_NONE;
    if (prev && prev->no_worker && s->silent_mode == VST_SILENT_NONE) vst3_copy_delay_state(s, prev);
    s->reset = true;
    s->wait_armed = true;
    s->last_used_ns = now;
    s->retry_start = (s->silent_mode != VST_SILENT_NONE) || vst3_pending_reopen[bus][id];
    s->stop_ev = CreateEventW(NULL, TRUE, FALSE, NULL);
    s->work_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    s->out_ev = CreateEventW(NULL, FALSE, FALSE, NULL);
    s->wait_timer = CreateWaitableTimerExW(NULL, NULL, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS);
    if (!s->stop_ev || !s->work_ev || !s->out_ev) { vst3_audio_free_stream(s); return -1; }
    atomic_fetch_add_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
    s->thread = CreateThread(NULL, 0, vst3_audio_worker, s, 0, NULL);
    if (!s->thread) {
        atomic_fetch_sub_explicit(&vst3_audio_workers, 1, memory_order_acq_rel);
        vst3_audio_free_stream(s);
        return -1;
    }
    vst3_pending_silent[bus][id] = VST_SILENT_NONE;
    vst3_pending_reopen[bus][id] = false;
    vst3_reserved[bus][id] = false;
    vst3_cap_since[bus][id] = 0;
    vst3_mixers[bus][id] = s;
    if (prev) vst3_audio_retire_locked(prev);
    vst3_busy_until[bus][id] = 0;
    return 1;
}

void iso_vst3_audio_retire(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return;
    AcquireSRWLockExclusive(&vst3_audio_mu);
    vst3_audio_reap_nonblocking_locked();
    vst3_retire_slot_locked(id, bus, true, false);
    ReleaseSRWLockExclusive(&vst3_audio_mu);
}

void iso_vst3_audio_restart(uint32_t id, uint32_t bus, bool known_wet) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return;
    AcquireSRWLockExclusive(&vst3_audio_mu);
    vst3_audio_reap_nonblocking_locked();
    vst3_retire_slot_locked(id, bus, false, known_wet);
    ReleaseSRWLockExclusive(&vst3_audio_mu);
}

bool iso_vst3_audio_latched(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return false;
    AcquireSRWLockExclusive(&vst3_audio_mu);
    bool out = vst3_pending_silent[bus][id] == VST_SILENT_HARD ||
               (vst3_mixers[bus][id] && vst3_mixers[bus][id]->silent_mode == VST_SILENT_HARD);
    ReleaseSRWLockExclusive(&vst3_audio_mu);
    return out;
}

bool iso_vst3_audio_was_wet(uint32_t id, uint32_t bus) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || bus == 5) return false;
    AcquireSRWLockExclusive(&vst3_audio_mu);
    Vst3AudioStream *s = vst3_mixers[bus][id];
    bool out = vst3_pending_silent[bus][id] == VST_SILENT_SOFT ||
               (s && (s->ever_wet || s->silent_mode == VST_SILENT_SOFT));
    ReleaseSRWLockExclusive(&vst3_audio_mu);
    return out;
}

void iso_vst3_audio_demand(uint32_t bus, uint32_t mask) {
    if (bus >= VST3_BUSES || bus == 5) return;
    uint32_t m = mask & 0xffffu;
    AcquireSRWLockExclusive(&vst3_audio_mu);
    vst3_demand[bus] = m;
    for (uint32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
        if ((m & (1u << i)) == 0) vst3_reserved[bus][i] = false;
    }
    ReleaseSRWLockExclusive(&vst3_audio_mu);
}

// Returns false without blocking if no high-resolution timer is available,
// since WaitForSingleObject(..., 1) can oversleep to the ~15.6 ms system tick.
static bool vst3_wait_out(Vst3AudioStream *s, uint64_t avail_ns) {
    if (!s->wait_timer) return false;
    LARGE_INTEGER due;
    int64_t ticks = (int64_t)((avail_ns + 99u) / 100u);
    if (ticks < 1) ticks = 1;
    due.QuadPart = -ticks;
    if (!SetWaitableTimer(s->wait_timer, &due, 0, NULL, NULL, FALSE)) return false;
    HANDLE hs[2] = { s->out_ev, s->wait_timer };
    (void)WaitForMultipleObjects(2, hs, FALSE, 5);
    CancelWaitableTimer(s->wait_timer);
    return true;
}

// Media-thread audio step. Never parses JSON, resolves paths, waits for thread
// exit, or blocks on a lock shared with a normal-priority worker; uses only a
// bounded, budgeted event wait for an in-flight reply.
// Returns: 1 = OK (or transiently draining slots), 0 = failed/bypassed (warn).
int32_t iso_vst3_audio_step(uint32_t id, uint32_t bus, uint64_t epoch, uint64_t at,
                            const uint8_t *cfg, size_t clen, float *block, size_t n,
                            const float *side, size_t count) {
    if (id >= VST3_MAX_HOSTS || bus >= VST3_BUSES || n != 256 || (count && count != 256) || clen > VST3_MAX_FRAME) {
        return 0;
    }
    uint64_t now = mono_ns();
    bool cap_grace = false;
    AcquireSRWLockExclusive(&vst3_audio_mu);
    vst3_audio_reap_nonblocking_locked();
    Vst3AudioStream *s = vst3_mixers[bus][id];
    bool privacy_recreate = (s && s->started && bus != 5 && epoch != s->epoch);
    bool cfg_changed = (s && (s->config_len != clen || (clen && memcmp(s->config, cfg, clen) != 0)));
    if (privacy_recreate || cfg_changed) {
        if (bus != 5) {
            vst3_retire_slot_locked(id, bus, privacy_recreate, false);
        } else {
            vst3_pending_reopen[bus][id] = true;
            vst3_audio_retire_locked(s);
            vst3_mixers[bus][id] = NULL;
            vst3_busy_until[bus][id] = 0;
            vst3_cap_since[bus][id] = 0;
        }
        s = NULL;
        vst3_audio_reap_nonblocking_locked();
    }
    if (!s || s->cap_wait) {
        uint8_t pm = (bus != 5) ? vst_max_mode(vst3_pending_silent[bus][id], s ? s->silent_mode : VST_SILENT_NONE)
                                : VST_SILENT_NONE;
        if (vst3_slot_retiring_locked(id, bus)) {
            ReleaseSRWLockExclusive(&vst3_audio_mu);
            if (pm != VST_SILENT_NONE) memset(block, 0, n * sizeof(float));
            return 1;
        }
        if (now >= vst3_busy_until[bus][id]) {
            int rc = vst3_audio_spawn_locked(id, bus, cfg, clen, now);
            if (rc == 1) {
                s = vst3_mixers[bus][id];
            } else if (rc == 0) {
                bool draining = vst3_any_draining_locked();
                if (!draining && vst3_evict_idle_locked(bus, id)) draining = true;
                if (vst3_cap_since[bus][id] == 0) vst3_cap_since[bus][id] = now;
                cap_grace = draining || (now - vst3_cap_since[bus][id] < VST_CAP_GRACE_NS);
                vst3_busy_until[bus][id] = now + (draining ? BUSY_DRAIN_RETRY_NS : BUSY_CAP_RETRY_NS);
                if (pm == VST_SILENT_HARD || (pm == VST_SILENT_SOFT && cap_grace)) {
                    ReleaseSRWLockExclusive(&vst3_audio_mu);
                    memset(block, 0, n * sizeof(float));
                    return cap_grace ? 1 : 0;
                }
                if (pm == VST_SILENT_SOFT) {
                    vst3_pending_silent[bus][id] = VST_SILENT_NONE;
                    vst3_reserved[bus][id] = false;
                    if (s) s->silent_mode = VST_SILENT_NONE;
                }
                // Keep the 6x480 dry delay ring running while all 16 worker slots are busy
                // so bypassed audio matches the mixer's VST3 latency compensation.
                if (!s) s = vst3_install_stub_locked(id, bus, cfg, clen, true);
            } else {
                vst3_reserved[bus][id] = false;
                if (pm == VST_SILENT_HARD) {
                    ReleaseSRWLockExclusive(&vst3_audio_mu);
                    memset(block, 0, n * sizeof(float));
                    return 0;
                }
                if (pm == VST_SILENT_SOFT) vst3_pending_silent[bus][id] = VST_SILENT_NONE;
                s = vst3_install_stub_locked(id, bus, cfg, clen, false);
            }
        } else {
            bool draining = vst3_any_draining_locked();
            cap_grace = draining || (vst3_cap_since[bus][id] != 0 && now - vst3_cap_since[bus][id] < VST_CAP_GRACE_NS);
            if (pm == VST_SILENT_HARD || (pm == VST_SILENT_SOFT && cap_grace)) {
                ReleaseSRWLockExclusive(&vst3_audio_mu);
                memset(block, 0, n * sizeof(float));
                return cap_grace ? 1 : 0;
            }
            if (pm == VST_SILENT_SOFT) {
                vst3_pending_silent[bus][id] = VST_SILENT_NONE;
                vst3_reserved[bus][id] = false;
                if (s) s->silent_mode = VST_SILENT_NONE;
            }
            if (!s) s = vst3_install_stub_locked(id, bus, cfg, clen, true);
        }
    }
    if (s) s->last_used_ns = now;
    ReleaseSRWLockExclusive(&vst3_audio_mu);
    if (!s) {
        for (unsigned i = 0; i < 256; ++i) block[i] = safe_pcm(block[i]);
        return cap_grace ? 1 : 0;
    }

    if (!s->started) {
        s->started = true;
        s->epoch = epoch;
        s->pos = s->buffered = 0;
        s->missed = 0;
        s->first_miss_ns = 0;
        s->reset = true;
    } else if (at != s->next) {
        s->pos = s->buffered = 0;
        s->missed = 0;
        s->first_miss_ns = 0;
        s->reset = true;
    }
    s->next = at + 128;

    if (s->silent_mode != VST_SILENT_NONE) {
        if (atomic_load_explicit(&s->failed, memory_order_acquire)) {
            if (s->silent_mode == VST_SILENT_HARD) {
                memset(block, 0, n * sizeof(float));
                return 0;
            }
            s->silent_mode = VST_SILENT_NONE;
        } else if (!atomic_load_explicit(&s->ready, memory_order_acquire)) {
            memset(block, 0, n * sizeof(float));
            s->pos = s->buffered = 0;
            s->missed = 0;
            s->first_miss_ns = 0;
            s->reset = true;
            return 1;
        }
    }

    for (unsigned j = 0; j < 128; ++j) {
        unsigned k = (unsigned)(s->serial % VST3_DELAY);
        if (s->pos == 0 && s->buffered == VST3_DELAY) {
            if (s->no_worker) {
                memcpy(s->playing, s->dry[k], sizeof s->playing);
            } else {
                uint64_t wanted = s->serial - VST3_DELAY + 1;
                bool got_wet = false;
                bool got_bypass = false;
                bool did_wait = false;
                for (unsigned tries = 0; tries <= VST3_DEPTH + 2; ++tries) {
                    Vst3OutItem resp;
                    bool have = false;
                    if (s->has_early) {
                        resp = s->early;
                        s->has_early = false;
                        have = true;
                    } else {
                        uint32_t ohead = atomic_load_explicit(&s->out_head, memory_order_relaxed);
                        uint32_t otail = atomic_load_explicit(&s->out_tail, memory_order_acquire);
                        if (ohead == otail && !did_wait && s->wait_armed && s->wait_timer &&
                            s->queued_num[(wanted - 1) % VST3_DELAY] == wanted &&
                            atomic_load_explicit(&s->ready, memory_order_acquire) &&
                            !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                            !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                            uint64_t t0 = mono_ns();
                            uint64_t avail = media_wait_budget_ns(t0);
                            if (avail > 0) {
                                bool waited_any = false;
                                uint64_t deadline = t0 + avail;
                                while (ohead == otail &&
                                       !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                                       !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                                    uint64_t cur = mono_ns();
                                    if (cur >= deadline) break;
                                    if (!vst3_wait_out(s, deadline - cur)) break;
                                    waited_any = true;
                                    otail = atomic_load_explicit(&s->out_tail, memory_order_acquire);
                                }
                                if (waited_any) {
                                    did_wait = true;
                                    uint64_t t1 = mono_ns();
                                    media_wait_spent(t1, t1 > t0 ? t1 - t0 : 0);
                                    if (ohead == otail) s->wait_armed = false;
                                }
                            }
                        }
                        if (ohead != otail) {
                            resp = s->out_q[ohead & (VST3_DEPTH - 1)];
                            atomic_store_explicit(&s->out_head, ohead + 1, memory_order_release);
                            have = true;
                        }
                    }
                    if (!have) break;
                    if (resp.number == wanted) {
                        if (resp.bypassed) {
                            got_bypass = true;
                        } else {
                            memcpy(s->playing, resp.main, sizeof s->playing);
                            got_wet = true;
                        }
                        break;
                    }
                    if (resp.number > wanted) {
                        s->early = resp;
                        s->has_early = true;
                        break;
                    }
                }
                if (got_wet) {
                    s->ever_wet = true;
                    s->silent_mode = VST_SILENT_NONE;
                    s->bypass_run = 0;
                    if (!did_wait) s->wait_armed = true;
                    s->missed = 0;
                    s->first_miss_ns = 0;
                } else {
                    if (got_bypass && s->silent_mode == VST_SILENT_SOFT &&
                        ++s->bypass_run >= VST_SOFT_MAX_BYPASS) {
                        s->silent_mode = VST_SILENT_NONE;
                    }
                    if (s->silent_mode != VST_SILENT_NONE) {
                        memset(s->playing, 0, sizeof s->playing);
                    } else {
                        memcpy(s->playing, s->dry[k], sizeof s->playing);
                    }
                    if (!got_bypass &&
                        atomic_load_explicit(&s->ready, memory_order_acquire) &&
                        !atomic_load_explicit(&s->failed, memory_order_acquire) &&
                        !atomic_load_explicit(&s->retired, memory_order_acquire)) {
                        uint64_t miss_now = mono_ns();
                        if (s->missed == 0) s->first_miss_ns = miss_now;
                        if (++s->missed >= VST3_MAX_SLOW && miss_now - s->first_miss_ns >= UINT64_C(250000000)) {
                            atomic_store_explicit(&s->failed, true, memory_order_release);
                            if (s->stop_ev) SetEvent(s->stop_ev);
                        }
                    }
                }
            }
        }
        for (unsigned ch = 0; ch < 2; ++ch) {
            unsigned i = ch * 128 + j;
            unsigned p = s->pos * 2 + ch;
            float val = safe_pcm(block[i]);
            s->dry[k][p] = s->staging_main[p] = val;
            if (count) s->staging_side[p] = safe_pcm(side[i]);
            block[i] = s->buffered == VST3_DELAY ? safe_pcm(s->playing[p]) : 0.0f;
        }
        if (++s->pos == VST3_FRAMES) {
            uint64_t number = ++s->serial;
            unsigned qslot = (unsigned)((number - 1) % VST3_DELAY);
            s->queued_num[qslot] = 0;
            atomic_store_explicit(&s->media_serial, number, memory_order_release);
            if (s->no_worker || atomic_load_explicit(&s->failed, memory_order_acquire)) {
                s->reset = true;
            } else {
                uint32_t ihead = atomic_load_explicit(&s->in_head, memory_order_acquire);
                uint32_t itail = atomic_load_explicit(&s->in_tail, memory_order_relaxed);
                if ((uint32_t)(itail - ihead) < VST3_DEPTH) {
                    uint32_t flags = (count ? 1u : 0u) | (s->reset ? 2u : 0u);
                    s->reset = false;
                    Vst3InItem *slot = &s->in_q[itail & (VST3_DEPTH - 1)];
                    slot->number = number;
                    slot->flags = flags;
                    memcpy(slot->main, s->staging_main, sizeof s->staging_main);
                    if (count) memcpy(slot->side, s->staging_side, sizeof s->staging_side);
                    atomic_store_explicit(&s->in_tail, itail + 1, memory_order_release);
                    s->queued_num[qslot] = number;
                    SetEvent(s->work_ev);
                } else {
                    s->reset = true;
                }
            }
            s->pos = 0;
            if (s->buffered < VST3_DELAY) ++s->buffered;
        }
    }
    if (s->cap_wait) return cap_grace ? 1 : 0;
    return (!s->no_worker &&
            !atomic_load_explicit(&s->failed, memory_order_acquire) &&
            !atomic_load_explicit(&s->bypassed, memory_order_acquire)) ? 1 : 0;
}

void iso_vst3_audio_close(uint32_t bus) {
    AcquireSRWLockExclusive(&vst3_audio_mu);
    for (uint32_t j = 0; j < VST3_BUSES; ++j) {
        if (bus < VST3_BUSES && bus != j) continue;
        vst3_demand[j] = 0xffffu;
        for (uint32_t i = 0; i < VST3_MAX_HOSTS; ++i) {
            vst3_busy_until[j][i] = 0;
            vst3_cap_since[j][i] = 0;
            vst3_pending_silent[j][i] = VST_SILENT_NONE;
            vst3_pending_reopen[j][i] = false;
            vst3_reserved[j][i] = false;
            if (vst3_mixers[j][i]) {
                vst3_audio_retire_locked(vst3_mixers[j][i]);
                vst3_mixers[j][i] = NULL;
            }
        }
    }
    vst3_audio_reap_nonblocking_locked();
    ReleaseSRWLockExclusive(&vst3_audio_mu);
}

void iso_vst3_audio_wait(void) {
    // Signal every active stream first so all workers cancel and exit in parallel.
    iso_vst3_audio_close(VST3_BUSES);
    for (;;) {
        AcquireSRWLockExclusive(&vst3_audio_mu);
        Vst3AudioStream *cur = vst3_retired_head;
        if (cur) vst3_retired_head = cur->next_retired;
        ReleaseSRWLockExclusive(&vst3_audio_mu);
        if (!cur) break;
        if (cur->thread) WaitForSingleObject(cur->thread, INFINITE);
        vst3_audio_free_stream(cur);
    }
}
