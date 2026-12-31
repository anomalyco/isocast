// WinSparkle 0.9.4. Only the patched, app-local verifier is acceptable.
// No settings, environment variables or feed data can replace the trust root.
#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#include "update_win.h"
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>

#if __has_include("update_config_win.h")
#include "update_config_win.h"
#else
// Unstamped development builds have no updater.
#define UPDATE_VERSION ""
#define UPDATE_BUILD ""
#define UPDATE_KEY ""
#define UPDATE_FEED ""
#define UPDATE_TEST 0
#define UPDATE_OVERRIDE 0
#endif

#define WIDE_LITERAL(s) L##s
#define WIDE(s) WIDE_LITERAL(s)
enum { PATH_CAP = 32768 };

static bool version_ok(const char *p) {
    unsigned parts = 0;
    for (;;) {
        if (++parts > 4 || *p < '0' || *p > '9') return false;
        unsigned value = 0;
        do {
            value = value * 10 + (unsigned)(*p++ - '0');
            if (value > 65535) return false;
        } while (*p >= '0' && *p <= '9');
        if (!*p) return parts >= 3;
        if (*p++ != '.') return false;
    }
}

// Accept padded or unpadded base64. The DLL/tool verifies the actual bytes.
static bool base64(const char *s, size_t n, size_t digits) {
    if (n != digits && n != (digits + 3) / 4 * 4) return false;
    for (size_t i = 0; i < n; ++i) {
        char c = s[i];
        if (i >= digits) { if (c != '=') return false; }
        else if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                   (c >= '0' && c <= '9') || c == '+' || c == '/')) return false;
    }
    return true;
}

static bool feed_ok(const char *s, bool test) {
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p)
        if (*p < 33 || *p > 126 || *p == '"' || *p == '\\') return false;
    if (!strncmp(s, "https://", 8)) {
        const char *host = s + 8;
        size_t len = strcspn(host, "/?#");
        return len && !memchr(host, '@', len);
    }
    static const char loopback[] = "http://127.0.0.1:";
    if (!test || strncmp(s, loopback, sizeof loopback - 1)) return false;
    const char *p = s + sizeof loopback - 1;
    unsigned port = 0;
    while (*p >= '0' && *p <= '9') {
        port = port * 10 + (unsigned)(*p++ - '0');
        if (port > 65535) return false;
    }
    return port && (!*p || *p == '/' || *p == '?' || *p == '#');
}

static bool config_ok(const char *version, const char *build, const char *key,
                      const char *feed, int test, int overridden) {
    return (test == 0 || test == 1) && (!overridden || test) &&
           version_ok(version) && version_ok(build) &&
           base64(key, strlen(key), 43) && feed_ok(feed, test != 0);
}

static bool configured(void) {
    return config_ok(UPDATE_VERSION, UPDATE_BUILD, UPDATE_KEY, UPDATE_FEED, UPDATE_TEST, UPDATE_OVERRIDE);
}

static bool sibling(WCHAR path[PATH_CAP], const WCHAR *name) {
    DWORD n = GetModuleFileNameW(NULL, path, PATH_CAP);
    if (!n || n >= PATH_CAP) return false;
    WCHAR *slash = wcsrchr(path, L'\\');
    if (!slash || (size_t)(slash + 1 - path) + wcslen(name) >= PATH_CAP) return false;
    wcscpy(slash + 1, name);
    return true;
}

typedef struct {
    HMODULE module;
    int (*isocast_confined_downloads)(void);
    void (*init)(void);
    void (*cleanup)(void);
    void (*set_appcast_url)(const char *);
    int (*set_eddsa_public_key)(const char *);
    void (*set_app_details)(const WCHAR *, const WCHAR *, const WCHAR *);
    void (*set_app_build_version)(const WCHAR *);
    void (*set_registry_path)(const char *);
    void (*set_automatic_check_for_updates)(int);
    void (*check_update_with_ui)(void);
    void (*set_can_shutdown_callback)(int (*)(void));
    void (*set_shutdown_request_callback)(void (*)(void));
    void (*set_error_callback)(void (*)(void));
    void (*set_user_run_installer_callback)(int (*)(const WCHAR *));
} Sparkle;

static INIT_ONCE once = INIT_ONCE_STATIC_INIT;
static Sparkle api;

static BOOL CALLBACK load_api(PINIT_ONCE init, PVOID arg, PVOID *context) {
    (void)init;
    (void)context;
    const char **error = arg;
    Sparkle dll = {0};
    WCHAR path[PATH_CAP];
    if (!sibling(path, L"WinSparkle.dll")) return FALSE;
    dll.module = LoadLibraryExW(path, NULL, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (!dll.module) return FALSE;
#define RESOLVE(name) do { \
    FARPROC f = GetProcAddress(dll.module, "win_sparkle_" #name); \
    if (!f) { *error = "WinSparkle.dll lacks win_sparkle_" #name; goto fail; } \
    memcpy(&dll.name, &f, sizeof f); \
} while (0)
    RESOLVE(isocast_confined_downloads);
    if (dll.isocast_confined_downloads() != 1) {
        *error = "WinSparkle lacks confined downloads";
        goto fail;
    }
    RESOLVE(init);
    RESOLVE(cleanup);
    RESOLVE(set_appcast_url);
    RESOLVE(set_eddsa_public_key);
    RESOLVE(set_app_details);
    RESOLVE(set_app_build_version);
    RESOLVE(set_registry_path);
    RESOLVE(set_automatic_check_for_updates);
    RESOLVE(check_update_with_ui);
    RESOLVE(set_can_shutdown_callback);
    RESOLVE(set_shutdown_request_callback);
    RESOLVE(set_error_callback);
    RESOLVE(set_user_run_installer_callback);
#undef RESOLVE
    if (dll.set_eddsa_public_key(UPDATE_KEY) != 1) {
        *error = "WinSparkle rejected the embedded Ed25519 public key";
        goto fail;
    }
    // Never unload after publication: even cleanup can race a callback return.
    api = dll;
    return TRUE;
fail:
    FreeLibrary(dll.module);
    return FALSE;
}

static const char *verifier(void) {
    if (!configured()) return "missing or invalid Windows update configuration";
    const char *error = "cannot load the app-local WinSparkle.dll";
    return InitOnceExecuteOnce(&once, load_api, &error, NULL) ? NULL : error;
}

static uint8_t failure(const char *reason) {
    fprintf(stderr, "isocast-ui: %s\n", reason);
    return 1;
}

// Write exactly one LF even with a redirected Windows text-mode stdout.
static uint8_t output(const char *line) {
    DWORD n = (DWORD)strlen(line), wrote;
    if (!WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), line, n, &wrote, NULL) || wrote != n)
        return failure("could not write update metadata");
    return 0;
}

// At most six bytes per input byte plus quotes and a terminator.
static char *quote(char *out, const char *s) {
    char *start = out;
    *out++ = '"';
    for (const unsigned char *p = (const unsigned char *)s; *p; ++p) {
        if (*p < 32) {
            snprintf(out, 7, "\\u%04x", (unsigned)*p);
            out += 6;
        } else {
            if (*p == '"' || *p == '\\') *out++ = '\\';
            *out++ = (char)*p;
        }
    }
    *out++ = '"';
    *out = 0;
    return start;
}

uint8_t ish_update_info(void) {
    const char *error = verifier();
    if (error) return failure(error);
    char version[6 * sizeof UPDATE_VERSION], build[6 * sizeof UPDATE_BUILD];
    char key[6 * sizeof UPDATE_KEY], feed[6 * sizeof UPDATE_FEED];
    char json[128 + sizeof version + sizeof build + sizeof key + sizeof feed];
    snprintf(json, sizeof json, "{\"version\":%s,\"build_version\":%s,\"public_key\":%s,"
             "\"feed_url\":%s,\"test_only\":%s}\n", quote(version, UPDATE_VERSION),
             quote(build, UPDATE_BUILD), quote(key, UPDATE_KEY), quote(feed, UPDATE_FEED),
             UPDATE_TEST ? "true" : "false");
    return output(json);
}

static bool exe_path(const WCHAR *path) {
    if (!path) return false;
    size_t n = 0;
    while (n < PATH_CAP && path[n]) {
        if (path[n] == L'"' || path[n] < 32) return false;
        n++;
    }
    return n > 4 && n < PATH_CAP && !_wcsicmp(path + n - 4, L".exe");
}

// A remote server need not honor the sharing restrictions on our handle.
static bool local_installer(const WCHAR *path) {
    if (wcsncmp(path, L"\\\\?\\", 4) ||
        !((path[4] >= L'A' && path[4] <= L'Z') || (path[4] >= L'a' && path[4] <= L'z')) ||
        path[5] != L':' || path[6] != L'\\' || wcschr(path + 6, L':')) return false;
    WCHAR root[] = {path[4], L':', L'\\', 0};
    UINT type = GetDriveTypeW(root);
    return type != DRIVE_REMOTE && type != DRIVE_NO_ROOT_DIR && type != DRIVE_UNKNOWN;
}

// Canonicalize through the held handle, so verification and process creation
// use the same resolved filename. Do not share write or delete access.
static HANDLE locked_installer(const WCHAR *input, WCHAR path[PATH_CAP]) {
    if (!exe_path(input)) return NULL;
    HANDLE file = CreateFileW(input, GENERIC_READ, FILE_SHARE_READ, NULL, OPEN_EXISTING,
                              SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION, NULL);
    if (file == INVALID_HANDLE_VALUE) return NULL;
    BY_HANDLE_FILE_INFORMATION info;
    DWORD n = GetFinalPathNameByHandleW(file, path, PATH_CAP, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS);
    if (n && n < PATH_CAP && exe_path(path) && local_installer(path) &&
        GetFileType(file) == FILE_TYPE_DISK && GetFileInformationByHandle(file, &info) &&
        !(info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) && !info.nFileSizeHigh &&
        info.nFileSizeLow && info.nFileSizeLow <= (1u << 30)) return file;
    CloseHandle(file);
    return NULL;
}

static DWORD launch(const WCHAR *path, bool rollback) {
    WCHAR args[PATH_CAP];
    int n = swprintf(args, PATH_CAP,
        L"\"%ls\" /SP- /NORESTART /NOCLOSEAPPLICATIONS /NOFORCECLOSEAPPLICATIONS%ls",
        path, rollback ? L" /ALLOWDOWNGRADE=1" : L"");
    STARTUPINFOW si = {0};
    PROCESS_INFORMATION pi = {0};
    si.cb = sizeof si;
    if (n <= 0 || n >= PATH_CAP ||
        !CreateProcessW(path, args, NULL, NULL, FALSE, 0, NULL, NULL, &si, &pi)) return 0;
    CloseHandle(pi.hThread);
    CloseHandle(pi.hProcess);
    return pi.dwProcessId;
}

// Only NUL may be inherited. In particular the tool must never write into
// the CLI's JSON stream or inherit its handle to the installer.
static HANDLE start_verifier(const WCHAR *tool, WCHAR *args) {
    SECURITY_ATTRIBUTES sa = {sizeof sa, NULL, TRUE};
    HANDLE sink = CreateFileW(L"NUL", GENERIC_READ | GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE,
                              &sa, OPEN_EXISTING, 0, NULL);
    if (sink == INVALID_HANDLE_VALUE) return NULL;
    STARTUPINFOEXW si = {0};
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = si.StartupInfo.hStdOutput = si.StartupInfo.hStdError = sink;
    SIZE_T bytes = 0;
    InitializeProcThreadAttributeList(NULL, 1, 0, &bytes);
    si.lpAttributeList = malloc(bytes);
    HANDLE process = NULL;
    if (si.lpAttributeList && InitializeProcThreadAttributeList(si.lpAttributeList, 1, 0, &bytes)) {
        PROCESS_INFORMATION pi = {0};
        if (UpdateProcThreadAttribute(si.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                                      &sink, sizeof sink, NULL, NULL) &&
            CreateProcessW(tool, args, NULL, NULL, TRUE, CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                           NULL, NULL, &si.StartupInfo, &pi)) {
            CloseHandle(pi.hThread);
            process = pi.hProcess;
        }
        DeleteProcThreadAttributeList(si.lpAttributeList);
    }
    free(si.lpAttributeList);
    CloseHandle(sink);
    return process;
}

static const char *verify_rollback(const WCHAR *path, const char *signature, size_t n) {
    WCHAR tool[PATH_CAP], args[PATH_CAP], sig[89];
    if (!base64(signature, n, 86)) return "invalid Ed25519 signature format";
    for (size_t i = 0; i < n; ++i) sig[i] = (WCHAR)signature[i];
    sig[n] = 0;
    if (!sibling(tool, L"winsparkle-tool.exe")) return "cannot locate winsparkle-tool.exe";
    int count = swprintf(args, PATH_CAP, L"\"%ls\" verify --public-key %ls --signature %ls \"%ls\"",
                         tool, WIDE(UPDATE_KEY), sig, path);
    if (count <= 0 || count >= PATH_CAP) return "rollback command is too long";
    HANDLE child = start_verifier(tool, args);
    if (!child) return "cannot start the bundled signature verifier";
    DWORD code;
    const char *error = NULL;
    DWORD wait = WaitForSingleObject(child, 30000);
    if (wait != WAIT_OBJECT_0) {
        TerminateProcess(child, 1);
        WaitForSingleObject(child, INFINITE);
        error = wait == WAIT_TIMEOUT ? "rollback signature verification timed out" : "verifier wait failed";
    } else if (!GetExitCodeProcess(child, &code) || code != 0) {
        error = "rollback installer has no valid signature from this app's update key";
    }
    CloseHandle(child);
    return error;
}

static bool local_engine(void) {
    WCHAR target[16];
    SetLastError(ERROR_SUCCESS);
    DWORD n = GetEnvironmentVariableW(L"ISOCAST_ENGINE", target, 16);
    if (!n) return GetLastError() == ERROR_ENVVAR_NOT_FOUND;
    return n < 16 && !wcscmp(target, L"local");
}

uint8_t ish_rollback_update(const char *input, size_t len, const char *signature, size_t n,
                            const char *socket, size_t bytes) {
    if (!configured()) return failure("missing or invalid Windows update configuration");
    char endpoint[16384];
    if (!local_engine() || !bytes || bytes >= sizeof endpoint || memchr(socket, 0, bytes))
        return failure("rollback requires a local engine endpoint");
    memcpy(endpoint, socket, bytes);
    endpoint[bytes] = 0;
    WCHAR requested[PATH_CAP], path[PATH_CAP];
    int units = !len || len > INT_MAX || memchr(input, 0, len) ? 0 :
        MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, input, (int)len, requested, PATH_CAP - 1);
    if (!units) return failure("invalid installer path");
    requested[units] = 0;
    HANDLE file = locked_installer(requested, path);
    if (!file) return failure("cannot lock a nonempty .exe installer of at most 1 GiB");
    const char *error = verify_rollback(path, signature, n);
    DWORD pid = 0;
    if (!error) {
        HANDLE gate = ish_stop_for_update(endpoint);
        if (!gate) error = "engine busy or idle shutdown could not be confirmed";
        else {
            pid = launch(path, true);
            if (!pid) error = "cannot launch the verified rollback installer";
            CloseHandle(gate);
        }
    }
    CloseHandle(file);
    if (error) return failure(error);
    char line[80];
    snprintf(line, sizeof line, "{\"installer_pid\":%lu,\"rollback\":true}\n", (unsigned long)pid);
    uint8_t status = output(line);
    if (status) fprintf(stderr, "isocast-ui: rollback installer already started (PID %lu)\n", (unsigned long)pid);
    return status;
}

// The UI thread owns SDK startup/cleanup. SDK callbacks may run on other
// threads. Never hold the state lock across SDK calls or engine I/O.
static SRWLOCK state = SRWLOCK_INIT;
static enum { UPDATE_OFF, UPDATE_READY, UPDATE_STOPPING, UPDATE_CANCELLED, UPDATE_STAGED, UPDATE_LAUNCHING, UPDATE_LAUNCHED } phase;
static bool busy = true;
static HANDLE launch_gate;
static char bound_socket[16384];

// The first real UI connection attempt precedes the first availability
// query. Demo and snapshot runs have no endpoint and cannot stop an engine.
void ish_update_bind(const char *socket, size_t len) {
    if (!len || len >= sizeof bound_socket || memchr(socket, 0, len)) return;
    AcquireSRWLockExclusive(&state);
    if (!*bound_socket) memcpy(bound_socket, socket, len);
    ReleaseSRWLockExclusive(&state);
}

// The window's disconnect handler may have tried to relaunch while our
// launch lock was held. Retry only once the interrupted update has let go.
static void resume_engine(void) {
    char socket[sizeof bound_socket];
    AcquireSRWLockExclusive(&state);
    if (phase == UPDATE_READY) memcpy(socket, bound_socket, sizeof socket);
    else socket[0] = 0;
    ReleaseSRWLockExclusive(&state);
    if (*socket) ish_engine_start(socket, strlen(socket));
}

// In-flight shutdown and launch own their handles until their second phase.
// Only a staged update can give up the launch lock and retry immediately.
static bool cancel_locked(void) {
    if (phase == UPDATE_STOPPING || phase == UPDATE_LAUNCHING) phase = UPDATE_CANCELLED;
    if (phase != UPDATE_STAGED) return false;
    CloseHandle(launch_gate);
    launch_gate = NULL;
    phase = UPDATE_READY;
    return true;
}

static void aborted(void) {
    AcquireSRWLockExclusive(&state);
    bool resume = cancel_locked();
    ReleaseSRWLockExclusive(&state);
    if (resume) resume_engine();
}

void ish_update_busy(bool live) {
    AcquireSRWLockExclusive(&state);
    busy = live;
    bool resume = live && cancel_locked();
    ReleaseSRWLockExclusive(&state);
    if (resume) resume_engine();
}

static int can_shutdown(void) {
    AcquireSRWLockExclusive(&state);
    bool allowed = phase == UPDATE_READY && !busy;
    if (allowed) phase = UPDATE_STOPPING;
    ReleaseSRWLockExclusive(&state);
    if (!allowed) return 0;

    HANDLE gate = ish_stop_for_update(bound_socket);
    AcquireSRWLockExclusive(&state);
    allowed = gate && phase == UPDATE_STOPPING && !busy;
    if (allowed) {
        launch_gate = gate;
        phase = UPDATE_STAGED;
    } else {
        if (gate) CloseHandle(gate);
        if (phase != UPDATE_OFF) phase = UPDATE_READY;
    }
    ReleaseSRWLockExclusive(&state);
    if (!allowed) {
        failure("engine busy or idle shutdown could not be confirmed");
        resume_engine();
    }
    return allowed;
}

// WinSparkle passes only the verified path. Returning zero would let its
// default handler pass unsigned appcast arguments to the installer.
static int run_installer(const WCHAR *input) {
    WCHAR path[PATH_CAP];
    AcquireSRWLockExclusive(&state);
    bool allowed = phase == UPDATE_STAGED && !busy;
    if (allowed) phase = UPDATE_LAUNCHING;
    ReleaseSRWLockExclusive(&state);
    if (!allowed) { resume_engine(); return -1; }

    HANDLE file = locked_installer(input, path);
    AcquireSRWLockExclusive(&state);
    // Hold state across CreateProcessW so busy cannot change between the check and launch.
    bool started = file && phase == UPDATE_LAUNCHING && !busy && launch(path, false);
    if (started) phase = UPDATE_LAUNCHED;
    else if (phase != UPDATE_OFF) {
        CloseHandle(launch_gate);
        launch_gate = NULL;
        phase = UPDATE_READY;
    }
    ReleaseSRWLockExclusive(&state);
    if (file) CloseHandle(file);
    if (!started) {
        failure("update installation was refused or could not start");
        resume_engine();
    }
    return started ? 1 : -1;
}

static void shutdown_requested(void) {
    AcquireSRWLockExclusive(&state);
    if (phase == UPDATE_LAUNCHED && !busy) ish_update_quit();
    ReleaseSRWLockExclusive(&state);
}

uint32_t ish_updates(uint32_t ask) {
    // Like the release app, disable the SDK's timer and startup prompts
    // even if an older installation enabled them. Windows is manual only.
    AcquireSRWLockExclusive(&state);
    bool start = phase == UPDATE_OFF;
    bool bound = *bound_socket != 0;
    ReleaseSRWLockExclusive(&state);
    if (start) {
        if (!bound || !local_engine() || verifier()) return 0;
        api.set_app_details(L"Isocast", L"Isocast", WIDE(UPDATE_VERSION));
        api.set_app_build_version(WIDE(UPDATE_BUILD));
        api.set_registry_path("Software\\Isocast\\Updates");
        api.set_appcast_url(UPDATE_FEED);
        api.set_automatic_check_for_updates(0);
        api.set_can_shutdown_callback(can_shutdown);
        api.set_shutdown_request_callback(shutdown_requested);
        api.set_error_callback(aborted);
        api.set_user_run_installer_callback(run_installer);
        AcquireSRWLockExclusive(&state);
        phase = UPDATE_READY;
        ReleaseSRWLockExclusive(&state);
        api.init();
    }
    AcquireSRWLockExclusive(&state);
    bool check = ask == 1 && phase == UPDATE_READY && !busy;
    ReleaseSRWLockExclusive(&state);
    if (check) api.check_update_with_ui();
    if (ask == 2 || ask == 3) api.set_automatic_check_for_updates(0);
    return 1;
}

void ish_update_close(void) {
    AcquireSRWLockExclusive(&state);
    bool initialized = phase != UPDATE_OFF;
    phase = UPDATE_OFF;
    HANDLE gate = launch_gate;
    launch_gate = NULL;
    ReleaseSRWLockExclusive(&state);
    if (initialized) api.cleanup();
    if (gate) CloseHandle(gate);
}
