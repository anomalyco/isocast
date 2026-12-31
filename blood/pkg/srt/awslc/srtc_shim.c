// draft-sharabayko-srt-01 §§3.2.2, 6. Unaudited framing glue around AWS-LC.
// AES-CTR lacks media authentication. A KM echo proves no peer identity.
#if defined(_WIN32)
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#include <windows.h>
#elif defined(__APPLE__)
#include <os/lock.h>
#else
#include <pthread.h>
#endif
#include <stdbool.h>
#include <stdint.h>
#include <string.h>
#include <openssl/aes.h>
#include <openssl/cipher.h>
#include <openssl/err.h>
#include <openssl/evp.h>
#include <openssl/mem.h>

enum { MAX_KM = 104, MAX_DATA = 1456, CAPACITY = 256 };
typedef struct {
    uint8_t pass[79], kek[32], sek[2][32], km[MAX_KM];
    size_t pass_len, len, km_len;
    uint32_t period, used, next_seq;
    uint8_t active, mask;
    bool sender, requested, connected, pending, ready, started;
} Stream;

// Generation-checked leases. No crypto under the directory lock. A concurrent
// close immediately invalidates the handle; the final borrower wipes the slot.
typedef struct { Stream stream; uint32_t generation; bool live, busy; } Slot;
static Slot directory[CAPACITY];
#if defined(_WIN32)
static SRWLOCK guard = SRWLOCK_INIT;
static void enter_guard(void) { AcquireSRWLockExclusive(&guard); }
static void leave_guard(void) { ReleaseSRWLockExclusive(&guard); }
#elif defined(__APPLE__)
static os_unfair_lock guard = OS_UNFAIR_LOCK_INIT;
static void enter_guard(void) { os_unfair_lock_lock(&guard); }
static void leave_guard(void) { os_unfair_lock_unlock(&guard); }
#else
static pthread_mutex_t guard = PTHREAD_MUTEX_INITIALIZER;
static void enter_guard(void) { pthread_mutex_lock(&guard); }
static void leave_guard(void) { pthread_mutex_unlock(&guard); }
#endif
static Slot *lookup(uint64_t h) {
    uint32_t i = (uint32_t)h;
    if (i >= CAPACITY) return NULL;
    Slot *p = &directory[i];
    return p->live && p->generation == h >> 32 ? p : NULL;
}
static Slot *borrow(uint64_t h) {
    enter_guard();
    Slot *p = lookup(h);
    if (p && !p->busy) p->busy = true;
    else p = NULL;
    leave_guard();
    return p;
}
static void release_slot(Slot *p) {
    enter_guard();
    p->busy = false;
    if (!p->live) OPENSSL_cleanse(&p->stream, sizeof p->stream);
    leave_guard();
}
void blood_srtc_close(uint64_t h) {
    enter_guard();
    Slot *p = lookup(h);
    if (p) {
        p->live = false;
        if (!p->busy) OPENSSL_cleanse(&p->stream, sizeof p->stream);
    }
    leave_guard();
}

static bool valid_len(size_t n) { return n == 16 || n == 24 || n == 32; }
static bool derive(const uint8_t *pass, size_t pn, const uint8_t *salt, size_t sn,
                   uint32_t iterations, uint8_t *out, size_t n) {
    return PKCS5_PBKDF2_HMAC_SHA1((const char *)pass, pn, salt, sn, iterations, n, out) == 1;
}
static bool key_wrap(bool unwrap, const uint8_t *kek, size_t len,
                     const uint8_t *in, size_t n, uint8_t *out) {
    AES_KEY aes;
    unsigned bits = (unsigned)len * 8;
    // Use AWS-LC's RFC 3394 integrity check. Never install partial output.
    bool ok = unwrap
        ? AES_set_decrypt_key(kek, bits, &aes) == 0 &&
          AES_unwrap_key(&aes, NULL, out, in, n) == (int)n - 8
        : AES_set_encrypt_key(kek, bits, &aes) == 0 &&
          AES_wrap_key(&aes, NULL, out, in, n) == (int)n + 8;
    OPENSSL_cleanse(&aes, sizeof aes);
    return ok;
}
static void header(uint8_t *out, uint8_t mask, size_t len) {
    const uint8_t v1[16] = {0x12, 0x20, 0x29, mask, 0, 0, 0, 0,
                            2, 0, 2, 0, 0, 0, 4, (uint8_t)(len / 4)};
    memcpy(out, v1, sizeof v1);
}
static size_t key_bytes(uint8_t mask, size_t len) { return mask == 3 ? 2 * len : len; }
static bool pack(Stream *s, uint8_t mask) {
    uint8_t plain[64];
    size_t n = key_bytes(mask, s->len);
    memcpy(plain, s->sek[mask == 2], s->len);
    if (mask == 3) memcpy(plain + s->len, s->sek[1], s->len);
    uint8_t wrapped[72];
    bool ok = key_wrap(false, s->kek, s->len, plain, n, wrapped);
    if (ok) {
        // Keep the previous announcement intact if AWS-LC rejects a refresh.
        header(s->km, mask, s->len);
        memcpy(s->km + 32, wrapped, n + 8);
        s->km_len = n + 40;
        s->mask = mask;
    }
    OPENSSL_cleanse(plain, sizeof plain);
    OPENSSL_cleanse(wrapped, sizeof wrapped);
    return ok;
}
static bool initial(Stream *s, const uint8_t *pass, size_t pn, const uint8_t *seed,
                    size_t sn, uint8_t mask) {
    if (mask < 1 || mask > 3 || sn != 16 + key_bytes(mask, s->len)) return false;
    if (mask == 3 && CRYPTO_memcmp(seed + 16, seed + 16 + s->len, s->len) == 0) return false;
    s->active = mask == 2 ? 1 : 0;
    memcpy(s->km + 16, seed, 16);
    memcpy(s->sek[s->active], seed + 16, s->len);
    if (mask == 3) memcpy(s->sek[1], seed + 16 + s->len, s->len);
    return derive(pass, pn, seed + 8, 8, 2048, s->kek, s->len) && pack(s, mask);
}
bool blood_srtc_create(bool sender, uint8_t len, uint8_t mask, uint32_t period,
                       uint8_t *pass, size_t pn, uint8_t *seed, size_t sn, uint64_t *h) {
    Stream s = {0};
    if (!h) return false;
    *h = 0;
    if ((pn && !pass) || (sn && !seed) || !valid_len(len) || pn < 10 || pn > sizeof s.pass || period == 0 || period > (1u << 25)) goto done;
    s.sender = sender;
    s.len = len;
    s.period = period;
    if (sender) {
        if (!initial(&s, pass, pn, seed, sn, mask)) goto done;
    } else {
        if (sn || mask) goto done;
        memcpy(s.pass, pass, pn);
        s.pass_len = pn;
    }
    enter_guard();
    for (unsigned i = 0; i < CAPACITY; ++i) {
        Slot *p = &directory[i];
        if (p->live || p->busy || p->generation == UINT32_MAX) continue;
        p->live = true;
        p->stream = s;
        *h = ((uint64_t)++p->generation << 32) | i;
        break;
    }
    leave_guard();
done:
    OPENSSL_cleanse(&s, sizeof s);
    if (pass && pn) OPENSSL_cleanse(pass, pn);
    if (seed && sn) OPENSSL_cleanse(seed, sn);
    if (!*h) ERR_clear_error();
    return *h != 0;
}

static bool same_km(const Stream *s, const uint8_t *km, size_t n) {
    return n == s->km_len && n != 0 && CRYPTO_memcmp(km, s->km, n) == 0;
}
static bool install(Stream *s, const uint8_t *km, size_t n) {
    if (n < 40 || km[3] < 1 || km[3] > 3 || n != 40 + key_bytes(km[3], s->len)) return false;
    uint8_t mask = km[3], prefix[16];
    header(prefix, mask, s->len);
    if (CRYPTO_memcmp(km, prefix, 16) != 0) return false;
    if (s->connected) {
        if (same_km(s, km, n)) return true; // lost refresh response
        if (mask != 3 || CRYPTO_memcmp(km + 16, s->km + 16, 16) != 0) return false;
    }
    uint8_t kek[32], plain[64];
    bool ok = false;
    if (s->connected) memcpy(kek, s->kek, s->len);
    else if (!derive(s->pass, s->pass_len, km + 24, 8, 2048, kek, s->len)) goto done;
    if (!key_wrap(true, kek, s->len, km + 32, n - 32, plain)) goto done;
    if (mask == 3 && CRYPTO_memcmp(plain, plain + s->len, s->len) == 0) goto done;
    // Refresh must retain the last announced key. Only replace the older slot.
    if (s->connected) {
        if (CRYPTO_memcmp(plain + s->active * s->len, s->sek[s->active], s->len) != 0) goto done;
        s->active ^= 1;
    } else {
        s->active = mask == 1 ? 0 : 1;
        OPENSSL_cleanse(s->pass, sizeof s->pass);
        s->pass_len = 0;
        memcpy(s->kek, kek, s->len);
    }
    if (mask & 1) memcpy(s->sek[0], plain, s->len);
    if (mask & 2) memcpy(s->sek[1], plain + (mask == 3 ? s->len : 0), s->len);
    memcpy(s->km, km, n);
    s->km_len = n;
    s->mask = mask;
    s->connected = true;
    ok = true;
done:
    OPENSSL_cleanse(kek, sizeof kek);
    OPENSSL_cleanse(plain, sizeof plain);
    return ok;
}

// Stage 0/1/2 = request/response/confirmation. After HSv5 the standalone
// user-defined control packet has no handshake encryption field (cipher=0).
int32_t blood_srtc_exchange(uint64_t h, uint8_t stage, uint16_t cipher,
                           const uint8_t *peer, size_t n, uint8_t *out, size_t cap) {
    Slot *slot = borrow(h);
    if (!slot) return -1;
    Stream *s = &slot->stream;
    int32_t rc = -1;
    if (!out || (n && !peer) || cap < MAX_KM) goto done;
    if (stage == 0) {
        if (!s->sender || s->connected || n || (cipher && cipher != s->len / 8)) goto done;
        s->requested = true;
    } else {
        // Table 2: zero means no size advertised. The KM header, length,
        // wrap integrity and full echo must still match the configured key.
        if (cipher && (s->connected || cipher != s->len / 8)) goto done;
        if (stage == 1) {
            if (s->sender || !install(s, peer, n)) goto done;
        } else if (stage == 2) {
            if (!s->sender || !s->requested || !same_km(s, peer, n)) goto done;
            if (!s->connected || s->pending) {
                s->connected = true;
                s->pending = false;
                s->ready = s->mask == 3;
            }
            rc = 0;
            goto done;
        } else goto done;
    }
    memcpy(out, s->km, s->km_len);
    rc = (int32_t)s->km_len;
done:
    release_slot(slot);
    if (rc < 0) ERR_clear_error();
    return rc;
}

int32_t blood_srtc_renew(uint64_t h, uint8_t *fresh, size_t n, uint8_t *out, size_t cap) {
    Slot *slot = borrow(h);
    int32_t rc = -1;
    if (slot) {
        Stream *s = &slot->stream;
        if (fresh && out && s->sender && s->connected && !s->pending && !s->ready && n == s->len &&
            cap >= MAX_KM && CRYPTO_memcmp(fresh, s->sek[s->active], n) != 0) {
            memcpy(s->sek[s->active ^ 1], fresh, n);
            if (pack(s, 3)) {
                s->pending = true;
                memcpy(out, s->km, s->km_len);
                rc = (int32_t)s->km_len;
            } else {
                OPENSSL_cleanse(s->sek[s->active ^ 1], n);
            }
        }
        release_slot(slot);
    }
    if (fresh && n) OPENSSL_cleanse(fresh, n);
    if (rc < 0) ERR_clear_error();
    return rc;
}

static bool ctr(const uint8_t *key, size_t len, const uint8_t *iv, uint8_t *data, size_t n) {
    const EVP_CIPHER *cipher = len == 16 ? EVP_aes_128_ctr() :
                               len == 24 ? EVP_aes_192_ctr() : EVP_aes_256_ctr();
    EVP_CIPHER_CTX ctx;
    EVP_CIPHER_CTX_init(&ctx);
    int written = 0, tail = 0;
    uint8_t final[EVP_MAX_BLOCK_LENGTH];
    bool ok = EVP_EncryptInit_ex(&ctx, cipher, NULL, key, iv) &&
              EVP_EncryptUpdate(&ctx, data, &written, data, (int)n) && written == (int)n &&
              EVP_EncryptFinal_ex(&ctx, final, &tail) && tail == 0;
    EVP_CIPHER_CTX_cleanup(&ctx);
    OPENSSL_cleanse(&ctx, sizeof ctx);
    OPENSSL_cleanse(final, sizeof final);
    return ok;
}
static int32_t payload(Stream *s, bool rx, uint32_t seq, uint8_t flag, uint8_t *data, size_t n) {
    if (!s->connected || s->sender == rx || seq > 0x7fffffff || !n || n > MAX_DATA) return -1;
    uint8_t index;
    if (rx) {
        if ((flag != 1 && flag != 2) || !(s->mask & flag)) return -1;
        index = flag - 1;
    } else {
        // The transport retransmits cached ciphertext. Never seal a sequence twice.
        if (s->started && seq != s->next_seq) return -1;
        if (s->used == s->period) {
            if (!s->ready) return -1;
            OPENSSL_cleanse(s->sek[s->active], sizeof s->sek[0]);
            s->active ^= 1;
            s->used = 0;
            s->ready = false;
        }
        index = s->active;
    }
    uint8_t iv[16] = {0};
    memcpy(iv, s->km + 16, 14);
    for (unsigned i = 0; i < 4; ++i) iv[10 + i] ^= (uint8_t)(seq >> (24 - 8 * i));
    bool ok = ctr(s->sek[index], s->len, iv, data, n);
    OPENSSL_cleanse(iv, sizeof iv);
    if (!ok) return -1;
    if (!rx) {
        s->started = true;
        s->next_seq = (seq + 1) & 0x7fffffff;
        ++s->used;
    }
    return 1 << index;
}
int32_t blood_srtc_payload(uint64_t h, bool rx, uint32_t seq, uint8_t flag, uint8_t *data, size_t n) {
    if (n && !data) return -1;
    Slot *slot = borrow(h);
    int32_t rc = -1;
    if (slot) {
        rc = payload(&slot->stream, rx, seq, flag, data, n);
        release_slot(slot);
    }
    if (rc < 0) {
        if (data && n) OPENSSL_cleanse(data, n);
        ERR_clear_error();
    }
    return rc;
}

// Known-answer checks share the production primitives. No raw key output.
bool blood_srtc_vectors(uint8_t kind, const uint8_t *key, size_t k, const uint8_t *src, size_t n,
                        const uint8_t *expected, size_t m) {
    uint8_t out[72], back[64], iv[16];
    bool ok = false;
    if (kind == 0 && k == 8 && n == 4 && m == 20) {
        ok = derive(key, k, src, n, 4096, out, m) && CRYPTO_memcmp(out, expected, m) == 0;
    } else if (kind == 1 && valid_len(k) && valid_len(n) && m == n + 8) {
        ok = key_wrap(false, key, k, src, n, out) && CRYPTO_memcmp(out, expected, m) == 0 &&
             key_wrap(true, key, k, expected, m, back) && CRYPTO_memcmp(back, src, n) == 0;
    } else if (kind == 2 && valid_len(k) && n == m && n == 64) {
        for (unsigned i = 0; i < 16; ++i) iv[i] = (uint8_t)(0xf0 + i);
        memcpy(out, src, n);
        ok = ctr(key, k, iv, out, n) && CRYPTO_memcmp(out, expected, m) == 0;
    }
    OPENSSL_cleanse(out, sizeof out);
    OPENSSL_cleanse(back, sizeof back);
    OPENSSL_cleanse(iv, sizeof iv);
    if (!ok) ERR_clear_error();
    return ok;
}
