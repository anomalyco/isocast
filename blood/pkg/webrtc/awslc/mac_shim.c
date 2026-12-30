#ifdef _WIN32
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#include <winsock2.h>
#endif
#include <stdbool.h>
#include <stdint.h>
#include <openssl/hmac.h>
#include <openssl/mem.h>
#if !defined(OPENSSL_IS_AWSLC) || defined(OPENSSL_NO_THREADS)
#error "Thread-safe AWS-LC required"
#endif

bool blood_stun_hmac_sha1(const uint8_t *key, size_t kn, const uint8_t *data, size_t n,
                          uint8_t *out, size_t cap) {
    unsigned len = 0;
    if (cap != 20) return false;
    if (HMAC(EVP_sha1(), key, kn, data, n, out, &len) && len == 20) return true;
    OPENSSL_cleanse(out, cap);
    return false;
}

bool blood_stun_ct_eq(const uint8_t *a, size_t an, const uint8_t *b, size_t bn) {
    return an == 20 && bn == 20 && CRYPTO_memcmp(a, b, 20) == 0;
}
