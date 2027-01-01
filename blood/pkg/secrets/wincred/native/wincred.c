#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <wincred.h>
#include <stdint.h>
#include <string.h>

/* Modern Credential Manager and the 0.0.19 writer allow 5 * 512 bytes.
 * Some MinGW headers still publish the pre-Windows 7 limit of 512. */
enum { INVALID = -1, FULL = -2, UNAVAILABLE = -3, KEY_BYTES = 256, MAX_BLOB = 5 * 512 };
static const WCHAR prefix[] = L"blood.v1.";
static const WCHAR digits[] = L"0123456789ABCDEF";
enum { TARGET = ARRAYSIZE(prefix) + 4 * KEY_BYTES + 1 };

/* Generic targets compare case-insensitively. Encoding every UTF-8 byte
 * preserves case, normalization and punctuation, even in wildcard filters. */
static WCHAR *encode(WCHAR *p, const uint8_t *src, size_t n) {
    for (size_t i = 0; i < n; ++i) {
        *p++ = digits[src[i] >> 4];
        *p++ = digits[src[i] & 15];
    }
    return p;
}

static int target(WCHAR *out, const uint8_t *s, size_t n, const uint8_t *a, size_t m) {
    if (!n || n > KEY_BYTES || !m || m > KEY_BYTES) return 0;
    if (ARRAYSIZE(prefix) + 2 * (n + m) > CRED_MAX_GENERIC_TARGET_NAME_LENGTH) return 0;
    memcpy(out, prefix, sizeof prefix);
    WCHAR *p = encode(out + ARRAYSIZE(prefix) - 1, s, n);
    *p++ = L':';
    *encode(p, a, m) = 0;
    return 1;
}

static int32_t failure(DWORD e) {
    if (e == ERROR_NOT_FOUND) return 0;
    if (e == ERROR_DISK_FULL || e == ERROR_NOT_ENOUGH_MEMORY) return FULL;
    return UNAVAILABLE;
}

static void wipe(PCREDENTIALW c) {
    if (c->CredentialBlob) SecureZeroMemory(c->CredentialBlob, c->CredentialBlobSize);
}

static int32_t read_name(const WCHAR *name, uint8_t *out, size_t cap) {
    PCREDENTIALW c = NULL;
    if (!CredReadW(name, CRED_TYPE_GENERIC, 0, &c)) return failure(GetLastError());
    if (!c) return UNAVAILABLE;
    DWORD size = c->CredentialBlobSize;
    int32_t result = UNAVAILABLE;
    if (c->Type == CRED_TYPE_GENERIC && (!size || c->CredentialBlob)) {
        if (size > MAX_BLOB || size > cap) result = FULL;
        else {
            if (size) memcpy(out, c->CredentialBlob, size);
            result = (int32_t)size + 1;
        }
    }
    if (size <= MAX_BLOB) wipe(c);
    CredFree(c);
    return result;
}

/* Read one generic blob. The old writer did not split large values. */
int32_t blood_wincred_lookup(const uint8_t *target_name, size_t n, uint8_t *out, size_t cap) {
    WCHAR name[CRED_MAX_GENERIC_TARGET_NAME_LENGTH + 1];
    if (!n || n > CRED_MAX_GENERIC_TARGET_NAME_LENGTH || memchr(target_name, 0, n)) return INVALID;
    /* The hex-encoded target is ASCII: one UTF-16 unit per byte. */
    for (size_t i = 0; i < n; ++i) {
        if (target_name[i] > 127) return INVALID;
        name[i] = target_name[i];
    }
    name[n] = 0;
    return read_name(name, out, cap);
}

int32_t blood_wincred_read(const uint8_t *s, size_t n, const uint8_t *a, size_t m,
                           uint8_t *out, size_t cap) {
    WCHAR name[TARGET];
    if (!target(name, s, n, a, m)) return INVALID;
    return read_name(name, out, cap);
}

int32_t blood_wincred_write(const uint8_t *s, size_t n, const uint8_t *a, size_t m,
                            const uint8_t *data, size_t size) {
    WCHAR name[TARGET];
    if (!target(name, s, n, a, m)) return INVALID;
    if (size > MAX_BLOB) return FULL;
    CREDENTIALW c = {0};
    c.Type = CRED_TYPE_GENERIC;
    c.Persist = CRED_PERSIST_LOCAL_MACHINE;
    c.TargetName = name;
    c.UserName = L"";
    c.CredentialBlobSize = (DWORD)size;
    /* CredWriteW only reads this borrowed slice. No extra plaintext copy. */
    c.CredentialBlob = size ? (BYTE *)data : NULL;
    if (CredWriteW(&c, 0)) return 1;
    DWORD e = GetLastError();
    return e == ERROR_NOT_FOUND ? UNAVAILABLE : failure(e);
}

int32_t blood_wincred_delete(const uint8_t *s, size_t n, const uint8_t *a, size_t m) {
    WCHAR name[TARGET];
    if (!target(name, s, n, a, m)) return INVALID;
    return CredDeleteW(name, CRED_TYPE_GENERIC, 0) ? 1 : failure(GetLastError());
}

typedef struct { uint32_t len; uint8_t bytes[KEY_BYTES]; } Row;

static int decode(Row *row, const WCHAR *src) {
    size_t n = wcslen(src);
    if (!n || n % 2 || n > 2 * KEY_BYTES) return 0;
    for (size_t i = 0; i < n; i += 2) {
        const WCHAR *hi = wcschr(digits, src[i]), *lo = wcschr(digits, src[i + 1]);
        if (!hi || !lo) return 0;
        row->bytes[i / 2] = (uint8_t)((hi - digits) * 16 + (lo - digits));
    }
    row->len = (uint32_t)(n / 2);
    return MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, (LPCCH)row->bytes,
                               (int)row->len, NULL, 0) > 0;
}

int32_t blood_wincred_list(const uint8_t *s, size_t n, Row *out, size_t cap) {
    WCHAR filter[TARGET];
    if (!n || n > KEY_BYTES) return INVALID;
    memcpy(filter, prefix, sizeof prefix);
    WCHAR *p = encode(filter + ARRAYSIZE(prefix) - 1, s, n);
    *p++ = L':';
    size_t base = (size_t)(p - filter);
    p[0] = L'*';
    p[1] = 0;
    DWORD count;
    PCREDENTIALW *items;
    if (!CredEnumerateW(filter, 0, &count, &items)) return failure(GetLastError());
    size_t used = 0;
    for (DWORD i = 0; i < count; ++i) {
        PCREDENTIALW c = items[i];
        wipe(c);
        Row row = {0};
        if (c->Type == CRED_TYPE_GENERIC && !wcsncmp(c->TargetName, filter, base) &&
            decode(&row, c->TargetName + base)) {
            if (used < cap) out[used] = row;
            ++used;
        }
    }
    CredFree(items);
    return used > INT32_MAX ? FULL : (int32_t)used;
}

uint32_t blood_wincred_pid(void) { return GetCurrentProcessId(); }
