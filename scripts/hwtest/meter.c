// A killed process cannot unlink its POSIX audio meter. Windows releases
// the named mapping when the process's last handle closes.
#include <stddef.h>
#include <stdint.h>
#ifndef _WIN32
#include <string.h>
#include <sys/mman.h>
#else
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <initguid.h>
#include <windows.h>
#include <dxgi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#endif

void hwprobe_unlink_meter(const char *s, size_t n) {
#ifndef _WIN32
    char name[32];
    if (n >= sizeof name || n < 6 || memcmp(s, "/ihw-", 5)) return;
    memcpy(name, s, n);
    name[n] = 0;
    shm_unlink(name);
#else
    (void)s;
    (void)n;
#endif
}

#ifdef _WIN32
static const char DISPLAY_CLASS[] =
    "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e968-e325-11ce-bfc1-08002be10318}";

static size_t copy_ascii(char *dst, size_t cap, const char *src) {
    size_t j = 0;
    if (!src) { dst[0] = '\0'; return 0; }
    for (size_t i = 0; src[i] && j + 1 < cap; ++i) {
        unsigned char c = (unsigned char)src[i];
        dst[j++] = (c >= 0x20 && c < 0x7f && c != '|') ? (char)c : ' ';
    }
    dst[j] = '\0';
    return j;
}

static void append_line(char *dst, size_t cap, size_t *pos, const char *name, const char *ver) {
    char clean[160], cver[64];
    if (!copy_ascii(clean, sizeof clean, name) || *pos >= cap) return;
    copy_ascii(cver, sizeof cver, ver);
    int wrote = snprintf(dst + *pos, cap - *pos, "%s|%s\n", clean, cver);
    if (wrote > 0 && (size_t)wrote < cap - *pos) *pos += (size_t)wrote;
}

static int reg_driver_version(const char *want, char *out, size_t out_cap) {
    HKEY cls = NULL;
    if (RegOpenKeyExA(HKEY_LOCAL_MACHINE, DISPLAY_CLASS, 0, KEY_READ, &cls) != ERROR_SUCCESS) return 0;
    int found = 0;
    for (unsigned i = 0; i < 64 && !found; ++i) {
        char sub[8], desc[160], ver[64];
        snprintf(sub, sizeof sub, "%04u", i);
        DWORD dlen = sizeof desc, vlen = sizeof ver;
        if (RegGetValueA(cls, sub, "DriverDesc", RRF_RT_REG_SZ, NULL, desc, &dlen) != ERROR_SUCCESS) continue;
        if (_stricmp(desc, want) != 0) continue;
        if (RegGetValueA(cls, sub, "DriverVersion", RRF_RT_REG_SZ, NULL, ver, &vlen) == ERROR_SUCCESS && ver[0]) {
            snprintf(out, out_cap, "%s", ver);
            found = 1;
        }
    }
    RegCloseKey(cls);
    return found;
}

static size_t write_os_version(char *dst, size_t cap) {
    static const char CV[] = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    typedef LONG (WINAPI *RtlGetVersionFn)(OSVERSIONINFOW *);
    DWORD major = 0, minor = 0, build = 0, ubr = 0, sz = sizeof ubr;
    int ok = 0;
    HMODULE ntdll = GetModuleHandleW(L"ntdll.dll");
    if (ntdll) {
        FARPROC proc = GetProcAddress(ntdll, "RtlGetVersion");
        if (proc) {
            RtlGetVersionFn fn;
            memcpy(&fn, &proc, sizeof fn);
            OSVERSIONINFOW vi;
            memset(&vi, 0, sizeof vi);
            vi.dwOSVersionInfoSize = sizeof vi;
            if (fn(&vi) == 0) {
                major = vi.dwMajorVersion;
                minor = vi.dwMinorVersion;
                build = vi.dwBuildNumber;
                ok = 1;
            }
        }
    }
    if (!ok) {
        char bstr[16] = {0};
        DWORD msz = sizeof major, nsz = sizeof minor, bsz = sizeof bstr;
        if (RegGetValueA(HKEY_LOCAL_MACHINE, CV, "CurrentMajorVersionNumber", RRF_RT_REG_DWORD, NULL, &major, &msz) == ERROR_SUCCESS &&
            RegGetValueA(HKEY_LOCAL_MACHINE, CV, "CurrentMinorVersionNumber", RRF_RT_REG_DWORD, NULL, &minor, &nsz) == ERROR_SUCCESS &&
            RegGetValueA(HKEY_LOCAL_MACHINE, CV, "CurrentBuildNumber", RRF_RT_REG_SZ, NULL, bstr, &bsz) == ERROR_SUCCESS) {
            build = (DWORD)strtoul(bstr, NULL, 10);
            ok = build > 0;
        }
    }
    if (!ok) {
        if (cap < 2) return 0;
        dst[0] = '\n';
        dst[1] = '\0';
        return 1;
    }
    int has_ubr = RegGetValueA(HKEY_LOCAL_MACHINE, CV, "UBR", RRF_RT_REG_DWORD, NULL, &ubr, &sz) == ERROR_SUCCESS;
    int wrote = has_ubr
        ? snprintf(dst, cap, "%lu.%lu.%lu.%lu\n", (unsigned long)major, (unsigned long)minor, (unsigned long)build, (unsigned long)ubr)
        : snprintf(dst, cap, "%lu.%lu.%lu\n", (unsigned long)major, (unsigned long)minor, (unsigned long)build);
    return (wrote > 0 && (size_t)wrote < cap) ? (size_t)wrote : 0;
}
#endif

// Writes the Windows version on line 1, then "name|driver" per adapter,
// without launching PowerShell or WMI/CIM. Returns 0 on other platforms.
uint64_t hwprobe_win_info(uint8_t *dst, size_t cap) {
#ifndef _WIN32
    (void)dst;
    (void)cap;
    return 0;
#else
    if (!dst || cap < 2) return 0;
    char *out = (char *)dst;
    size_t pos = write_os_version(out, cap);
    if (!pos) return 0;

    unsigned hw = 0, total = 0;
    char sw_name[160] = {0}, sw_ver[64] = {0};
    IDXGIFactory1 *factory = NULL;
    if (SUCCEEDED(CreateDXGIFactory1(&IID_IDXGIFactory1, (void **)&factory)) && factory) {
        IDXGIAdapter1 *a = NULL;
        for (UINT i = 0; i < 32 && SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory, i, &a)); ++i) {
            DXGI_ADAPTER_DESC1 d;
            if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a, &d))) {
                char name[160] = {0}, ver[64] = {0};
                int n = WideCharToMultiByte(CP_UTF8, 0, d.Description, -1, name, (int)sizeof name, NULL, NULL);
                if (n > 1) {
                    LARGE_INTEGER umd;
                    if (SUCCEEDED(IDXGIAdapter1_CheckInterfaceSupport(a, &IID_IDXGIDevice, &umd))) {
                        uint64_t q = (uint64_t)umd.QuadPart;
                        snprintf(ver, sizeof ver, "%u.%u.%u.%u",
                                 (unsigned)(q >> 48), (unsigned)((q >> 32) & 0xffffu),
                                 (unsigned)((q >> 16) & 0xffffu), (unsigned)(q & 0xffffu));
                    } else {
                        reg_driver_version(name, ver, sizeof ver);
                    }
                    int soft = (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) ||
                               (d.VendorId == 0x1414 && d.DeviceId == 0x008c);
                    if (!soft) {
                        append_line(out, cap, &pos, name, ver);
                        ++hw;
                        ++total;
                    } else if (!sw_name[0]) {
                        snprintf(sw_name, sizeof sw_name, "%s", name);
                        snprintf(sw_ver, sizeof sw_ver, "%s", ver);
                    }
                }
            }
            IDXGIAdapter1_Release(a);
        }
        IDXGIFactory1_Release(factory);
    }
    if (!hw && sw_name[0]) {
        append_line(out, cap, &pos, sw_name, sw_ver);
        ++total;
    }
    if (!total) {
        HKEY cls = NULL;
        if (RegOpenKeyExA(HKEY_LOCAL_MACHINE, DISPLAY_CLASS, 0, KEY_READ, &cls) == ERROR_SUCCESS) {
            for (unsigned i = 0; i < 64; ++i) {
                char sub[8], desc[160], ver[64] = {0};
                snprintf(sub, sizeof sub, "%04u", i);
                DWORD dlen = sizeof desc, vlen = sizeof ver;
                if (RegGetValueA(cls, sub, "DriverDesc", RRF_RT_REG_SZ, NULL, desc, &dlen) != ERROR_SUCCESS || !desc[0]) continue;
                (void)RegGetValueA(cls, sub, "DriverVersion", RRF_RT_REG_SZ, NULL, ver, &vlen);
                append_line(out, cap, &pos, desc, ver);
            }
            RegCloseKey(cls);
        }
    }
    return (uint64_t)pos;
#endif
}
