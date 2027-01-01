// Generic passwords in the macOS login keychain (no provisioning-profile
// entitlement required, matching Developer ID and ad-hoc CLI/daemon builds).
// Every call disables user interaction under a mutex and sets
// kSecUseAuthenticationUIFail so background processes never pop a prompt.
#define __STDC_WANT_LIB_EXT1__ 1
#include <CoreFoundation/CoreFoundation.h>
#include <Security/Security.h>
#include <pthread.h>
#include <stdint.h>
#include <string.h>
#include <unistd.h>

enum { BAD_KEY = -1, FULL = -2, UNAVAILABLE = -3, KEY_BYTES = 256, MAX_BYTES = 65536 };
typedef struct { uint32_t len; uint8_t bytes[KEY_BYTES]; } Row;

static pthread_mutex_t kc_lock = PTHREAD_MUTEX_INITIALIZER;

static bool enter_quiet(Boolean *prev) {
    pthread_mutex_lock(&kc_lock);
    *prev = true;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    if (SecKeychainGetUserInteractionAllowed(prev) != errSecSuccess) *prev = true;
    OSStatus st = SecKeychainSetUserInteractionAllowed(false);
#pragma clang diagnostic pop
    if (st != errSecSuccess) {
        pthread_mutex_unlock(&kc_lock);
        return false;
    }
    return true;
}

static void leave_quiet(Boolean prev) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    (void)SecKeychainSetUserInteractionAllowed(prev);
#pragma clang diagnostic pop
    pthread_mutex_unlock(&kc_lock);
}

uint32_t blood_kc_pid(void) { return (uint32_t)getpid(); }

void blood_kc_wipe(uint8_t *bytes, size_t len) {
    if (len) (void)memset_s(bytes, len, 0, len);
}

static int32_t result(OSStatus status) {
    switch (status) {
        case errSecSuccess: return 1;
        case errSecItemNotFound: return 0;
        case errSecDataTooLarge: return FULL;
        case errSecInteractionNotAllowed:
        case errSecInvalidOwnerEdit:
        case errSecAuthFailed:
        case errSecUserCanceled:
        case errSecNotAvailable:
        case errSecMissingEntitlement:
        case errSecNoSuchKeychain:
        default: return UNAVAILABLE;
    }
}

static bool field(CFMutableDictionaryRef q, CFStringRef key, const uint8_t *p, size_t n) {
    /* Validated current keys are <= KEY_BYTES; old URL accounts may be longer. */
    if (!p || !n || n > MAX_BYTES || memchr(p, 0, n)) return false;
    CFStringRef text = CFStringCreateWithBytes(NULL, p, (CFIndex)n, kCFStringEncodingUTF8, false);
    if (!text) return false;
    CFDictionarySetValue(q, key, text);
    CFRelease(text);
    return true;
}

static CFMutableDictionaryRef query(const uint8_t *s, size_t n, const uint8_t *a, size_t m) {
    CFMutableDictionaryRef q = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                        &kCFTypeDictionaryValueCallBacks);
    if (!q) return NULL;
    if (!field(q, kSecAttrService, s, n) || ((a || m) && !field(q, kSecAttrAccount, a, m))) {
        CFRelease(q);
        return NULL;
    }
    CFDictionarySetValue(q, kSecClass, kSecClassGenericPassword);
    CFDictionarySetValue(q, kSecUseDataProtectionKeychain, kCFBooleanFalse);
    CFDictionarySetValue(q, kSecAttrSynchronizable, kCFBooleanFalse);
    // C-only API. The recommended replacement requires an Objective-C LAContext.
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    CFDictionarySetValue(q, kSecUseAuthenticationUI, kSecUseAuthenticationUIFail);
#pragma clang diagnostic pop
    return q;
}

// Successful reads return length + 1, so a zero-byte secret is not a miss.
int32_t blood_kc_get(const uint8_t *s, size_t n, const uint8_t *a, size_t m,
                     uint8_t *dst, size_t cap) {
    if (!a || !m) return BAD_KEY;
    CFMutableDictionaryRef q = query(s, n, a, m);
    if (!q) return BAD_KEY;
    CFDictionarySetValue(q, kSecReturnData, kCFBooleanTrue);
    CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitOne);
    Boolean prev = true;
    if (!enter_quiet(&prev)) { CFRelease(q); return UNAVAILABLE; }
    CFTypeRef item = NULL;
    int32_t rc = result(SecItemCopyMatching(q, &item));
    leave_quiet(prev);
    CFRelease(q);
    if (rc == 1) {
        rc = UNAVAILABLE;
        if (item && CFGetTypeID(item) == CFDataGetTypeID()) {
            // Security owns the immutable result. Copy directly into the
            // caller's deferred-wipe span; never cast away const to erase it.
            CFIndex len = CFDataGetLength(item);
            if (len < 0 || len > MAX_BYTES || (size_t)len > cap) rc = FULL;
            else {
                if (len) CFDataGetBytes(item, CFRangeMake(0, len), dst);
                rc = (int32_t)len + 1;
            }
        }
    }
    if (item) CFRelease(item);
    return rc;
}

int32_t blood_kc_set(const uint8_t *s, size_t n, const uint8_t *a, size_t m,
                     const uint8_t *bytes, size_t len) {
    if (!a || !m) return BAD_KEY;
    if (len > MAX_BYTES) return FULL;
    CFMutableDictionaryRef q = query(s, n, a, m);
    if (!q) return BAD_KEY;
    CFMutableDataRef value = CFDataCreateMutable(NULL, (CFIndex)len);
    if (!value) { CFRelease(q); return UNAVAILABLE; }
    CFDataSetLength(value, (CFIndex)len);
    if (len) memcpy(CFDataGetMutableBytePtr(value), bytes, len);
    CFDictionarySetValue(q, kSecValueData, value);
    Boolean prev = true;
    if (!enter_quiet(&prev)) {
        blood_kc_wipe(CFDataGetMutableBytePtr(value), len);
        CFRelease(value);
        CFRelease(q);
        return UNAVAILABLE;
    }
    OSStatus status = SecItemAdd(q, NULL);
    if (status == errSecDuplicateItem) {
        CFDictionaryRemoveValue(q, kSecValueData);
        const void *keys[] = { kSecValueData };
        const void *values[] = { value };
        CFDictionaryRef attrs = CFDictionaryCreate(NULL, keys, values, 1,
            &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        status = attrs ? SecItemUpdate(q, attrs) : errSecAllocate;
        if (attrs) CFRelease(attrs);
        // Another build's code signature may own the existing item; replace it
        // so this build owns the newly stored secret without prompting.
        if (status == errSecInvalidOwnerEdit || status == errSecInteractionNotAllowed ||
            status == errSecAuthFailed) {
            OSStatus del = SecItemDelete(q);
            if (del == errSecSuccess || del == errSecItemNotFound) {
                CFDictionarySetValue(q, kSecValueData, value);
                status = SecItemAdd(q, NULL);
            }
        }
    }
    leave_quiet(prev);
    blood_kc_wipe(CFDataGetMutableBytePtr(value), len);
    CFRelease(value);
    CFRelease(q);
    return status == errSecItemNotFound ? UNAVAILABLE : result(status);
}

int32_t blood_kc_delete(const uint8_t *s, size_t n, const uint8_t *a, size_t m) {
    if (!a || !m) return BAD_KEY;
    CFMutableDictionaryRef q = query(s, n, a, m);
    if (!q) return BAD_KEY;
    Boolean prev = true;
    if (!enter_quiet(&prev)) { CFRelease(q); return UNAVAILABLE; }
    int32_t rc = result(SecItemDelete(q));
    leave_quiet(prev);
    CFRelease(q);
    return rc;
}

int32_t blood_kc_list(const uint8_t *s, size_t n, Row *rows, size_t cap) {
    CFMutableDictionaryRef q = query(s, n, NULL, 0);
    if (!q) return BAD_KEY;
    CFDictionarySetValue(q, kSecReturnAttributes, kCFBooleanTrue);
    CFDictionarySetValue(q, kSecMatchLimit, kSecMatchLimitAll);
    Boolean prev = true;
    if (!enter_quiet(&prev)) { CFRelease(q); return UNAVAILABLE; }
    CFTypeRef items = NULL;
    int32_t rc = result(SecItemCopyMatching(q, &items));
    leave_quiet(prev);
    if (rc == 1) {
        rc = UNAVAILABLE;
        if (items && CFGetTypeID(items) == CFArrayGetTypeID()) {
            CFIndex count = CFArrayGetCount(items);
            rc = count > 65536 ? FULL : 0;
            for (CFIndex i = 0; rc >= 0 && i < count; ++i) {
                CFDictionaryRef row = CFArrayGetValueAtIndex(items, i);
                if (!row || CFGetTypeID(row) != CFDictionaryGetTypeID()) continue;
                CFStringRef service = CFDictionaryGetValue(row, kSecAttrService);
                CFStringRef name = CFDictionaryGetValue(row, kSecAttrAccount);
                if (!service || !CFEqual(service, CFDictionaryGetValue(q, kSecAttrService)) ||
                    !name || CFGetTypeID(name) != CFStringGetTypeID()) continue;
                CFIndex size = CFStringGetLength(name), used = 0;
                if (size <= 0 || size > KEY_BYTES) continue;
                Row tmp;
                if (CFStringGetBytes(name, CFRangeMake(0, size), kCFStringEncodingUTF8, 0,
                    false, tmp.bytes, KEY_BYTES, &used) != size || used <= 0) continue;
                if ((size_t)rc < cap) {
                    rows[rc].len = (uint32_t)used;
                    memcpy(rows[rc].bytes, tmp.bytes, (size_t)used);
                }
                ++rc;
            }
        }
    }
    if (items) CFRelease(items);
    CFRelease(q);
    return rc;
}
