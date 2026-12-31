// Unaudited RFC 3711/7714 framing. AWS-LC owns all cryptographic primitives.
// KDR=0, no MKI. No pointers into the caller's memory survive a call.
#ifdef _WIN32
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
#include <stdlib.h>
#include <string.h>
#include <openssl/aead.h>
#include <openssl/cipher.h>
#include <openssl/err.h>
#include <openssl/hmac.h>
#include <openssl/mem.h>
#if !defined(OPENSSL_IS_AWSLC) || defined(OPENSSL_NO_THREADS)
#error "Thread-safe AWS-LC required"
#endif

enum { MALFORMED=-1, LIMIT=-2, REPLAY=-3, EXHAUSTED=-4, DISABLED=-5, AUTH=-6 };
enum { SLOTS=256, STREAMS=16 };
typedef struct {
    uint8_t key[16], salt[14], auth[20];
    EVP_AEAD_CTX aead;
} Keys;
typedef struct { uint64_t top, mask; } Window;
typedef struct { uint32_t ssrc; Window packets[2]; } Stream;
typedef struct {
    Keys keys[2];                    // RTP, RTCP
    uint64_t count[2];
    Stream streams[STREAMS];
    unsigned used;
} Direction;
typedef struct {
    Direction traffic[2];            // outbound, inbound
    bool gcm, busy, retired;
} Session;

static uint32_t read32(const uint8_t *p) {
    return (uint32_t)p[0]<<24 | (uint32_t)p[1]<<16 | (uint32_t)p[2]<<8 | p[3];
}
static void write32(uint8_t *p, uint32_t x) {
    p[0]=(uint8_t)(x>>24); p[1]=(uint8_t)(x>>16); p[2]=(uint8_t)(x>>8); p[3]=(uint8_t)x;
}

static bool ctr(const uint8_t *key, const uint8_t *iv, const uint8_t *src, size_t n, uint8_t *dst) {
    EVP_CIPHER_CTX ctx;
    EVP_CIPHER_CTX_init(&ctx);
    int len=0, tail=0;
    uint8_t final[EVP_MAX_BLOCK_LENGTH];
    bool ok=EVP_EncryptInit_ex(&ctx, EVP_aes_128_ctr(), NULL, key, iv) &&
            EVP_EncryptUpdate(&ctx, dst, &len, src, (int)n) && len==(int)n &&
            EVP_EncryptFinal_ex(&ctx, final, &tail) && tail==0;
    EVP_CIPHER_CTX_cleanup(&ctx);
    OPENSSL_cleanse(&ctx, sizeof ctx);
    OPENSSL_cleanse(final, sizeof final);
    return ok;
}

// RFC 3711 §4.3.1: right-pad the master salt, XOR label at byte 7,
// then generate AES-CM keystream. A 96-bit GCM salt has two extra zeroes.
static bool derive(const uint8_t *key, const uint8_t *salt, size_t sn,
                   uint8_t label, uint8_t *out, size_t n) {
    static const uint8_t zeros[94];
    uint8_t iv[16]={0};
    memcpy(iv, salt, sn);
    iv[7]^=label;
    bool ok=ctr(key, iv, zeros, n, out);
    OPENSSL_cleanse(iv, sizeof iv);
    return ok;
}
static bool setup(Direction *d, const uint8_t *key, const uint8_t *salt, size_t sn) {
    for (unsigned i=0; i<2; i++) {
        Keys *k=&d->keys[i];
        uint8_t base=(uint8_t)(3*i);
        if (!derive(key, salt, sn, base, k->key, 16) ||
            !derive(key, salt, sn, base+2, k->salt, sn)) return false;
        if (sn==14) {
            if (!derive(key, salt, sn, base+1, k->auth, 20)) return false;
        } else if (!EVP_AEAD_CTX_init(&k->aead, EVP_aead_aes_128_gcm(), k->key, 16, 16, NULL)) return false;
    }
    return true;
}
static void destroy(Session *s) {
    for (unsigned i=0; i<2; i++)
        for (unsigned j=0; j<2; j++) EVP_AEAD_CTX_cleanup(&s->traffic[i].keys[j].aead);
    OPENSSL_cleanse(s, sizeof *s);
    free(s);
}

// The directory lock never spans a cipher call. Close unlinks immediately;
// an in-flight operation owns the last reference until it drops its lease.
static struct { Session *ptr; uint32_t gen; } slots[SLOTS];
#if defined(_WIN32)
static SRWLOCK guard = SRWLOCK_INIT;
static void lock(void) { AcquireSRWLockExclusive(&guard); }
static void unlock(void) { ReleaseSRWLockExclusive(&guard); }
#elif defined(__APPLE__)
static os_unfair_lock guard = OS_UNFAIR_LOCK_INIT;
static void lock(void) { os_unfair_lock_lock(&guard); }
static void unlock(void) { os_unfair_lock_unlock(&guard); }
#else
static pthread_mutex_t guard = PTHREAD_MUTEX_INITIALIZER;
static void lock(void) { pthread_mutex_lock(&guard); }
static void unlock(void) { pthread_mutex_unlock(&guard); }
#endif
static Session *lookup(uint64_t h) {
    uint32_t i=(uint32_t)h;
    return i<SLOTS && slots[i].gen==(h>>32) ? slots[i].ptr : NULL;
}
int blood_srtp_open(bool gcm, bool client, const uint8_t *ck, size_t cn, const uint8_t *sk, size_t sn,
                    const uint8_t *cs, size_t cl, const uint8_t *ss, size_t sl, uint64_t *handle) {
    if (!ck || !sk || !cs || !ss || !handle || cn!=16 || sn!=16 || cl!=(gcm?12u:14u) || sl!=cl) return MALFORMED;
    if ((CRYPTO_memcmp(ck, sk, 16) | CRYPTO_memcmp(cs, ss, cl))==0) return MALFORMED;
    Session *s=calloc(1, sizeof *s);
    if (!s) return LIMIT;
    s->gcm=gcm;
    if (!setup(&s->traffic[!client], ck, cs, cl) || !setup(&s->traffic[client], sk, ss, sl)) {
        destroy(s);
        ERR_clear_error();
        return AUTH;
    }
    lock();
    for (unsigned i=0; i<SLOTS; i++) {
        if (slots[i].ptr || slots[i].gen==UINT32_MAX) continue;
        slots[i].ptr=s;
        *handle=((uint64_t)++slots[i].gen<<32)|i;
        unlock();
        return 0;
    }
    unlock();
    destroy(s);
    return LIMIT;
}
void blood_srtp_close(uint64_t h) {
    lock();
    Session *s=lookup(h);
    if (s) {
        slots[(uint32_t)h].ptr=NULL;
        s->retired=true;
        if (s->busy) s=NULL;
    }
    unlock();
    if (s) destroy(s);
}

// Mirror rtp.SeqTracker's nearest-ROC estimate; never wrap the 48-bit index.
static int estimate(Window w, uint16_t seq, uint64_t *index) {
    uint64_t x=(w.top & ~UINT64_C(65535)) | seq;
    if (w.mask && x+32768<w.top) x+=65536;
    else if (w.mask && x>w.top+32768) {
        if (x<65536) return REPLAY;
        x-=65536;
    }
    if (x>>48) return EXHAUSTED;
    *index=x;
    return 0;
}
static bool accept_index(Window *w, uint64_t index) {
    if (index>w->top) {
        uint64_t gap=index-w->top;
        w->mask=gap>=64 ? 0 : w->mask<<gap;
        w->top=index;
    }
    uint64_t age=w->top-index;
    if (age>=64 || (w->mask & (UINT64_C(1)<<age))) return false;
    w->mask|=UINT64_C(1)<<age;
    return true;
}

// CM authenticates header || ciphertext || (ROC or the explicit E|index).
// On receive, the extra four bytes are private scratch until verification.
static bool cm(const Keys *k, const uint8_t *iv, bool rx, bool control, uint64_t index,
               const uint8_t *p, size_t n, size_t hdr, uint8_t *out) {
    if (rx) memcpy(out+hdr, p+hdr, n-hdr);
    else if (!ctr(k->key, iv, p+hdr, n-hdr, out+hdr)) return false;
    write32(out+n, control ? 0x80000000u|(uint32_t)index : (uint32_t)(index>>16));
    size_t off=n+(control?4:0);
    uint8_t tag[20];
    unsigned len=0;
    bool ok=HMAC(EVP_sha1(), k->auth, 20, out, n+4, tag, &len) && len==20;
    if (ok && rx) ok=!CRYPTO_memcmp(tag, p+off, 10) && ctr(k->key, iv, p+hdr, n-hdr, out+hdr);
    else if (ok) memcpy(out+off, tag, 10);
    OPENSSL_cleanse(tag, sizeof tag);
    return ok;
}

// GCM authenticates the full RTP header or the first eight RTCP bytes
// followed by E|index. The SRTCP word goes on the wire *after* the tag.
static bool gcm(const Keys *k, const uint8_t *iv, bool rx, bool control, uint64_t index,
                const uint8_t *p, size_t n, size_t hdr, uint8_t *out) {
    const uint8_t *aad=p;
    size_t alen=hdr, len=0;
    uint8_t tmp[12];
    if (control) {
        memcpy(tmp, p, 8);
        write32(tmp+8, 0x80000000u|(uint32_t)index);
        aad=tmp; alen=12;
        if (!rx) memcpy(out+n+16, tmp+8, 4);
    }
    size_t payload=n-hdr;
    if (rx) return EVP_AEAD_CTX_open(&k->aead, out+hdr, &len, payload+16, iv, 12,
                                     p+hdr, payload+16, aad, alen) && len==payload;
    return EVP_AEAD_CTX_seal(&k->aead, out+hdr, &len, payload+16, iv, 12,
                             p+hdr, payload, aad, alen) && len==payload+16;
}

static int transform(Direction *d, bool aead, bool rx, bool control, const uint8_t *p,
                     size_t len, uint8_t *out) {
    size_t tag=aead?16:10, extra=tag+(control?4:0), hdr=control?8:12;
    if (len<hdr+(rx?extra:0) || p[0]>>6!=2) return MALFORMED;
    size_t n=rx?len-extra:len;
    if (n+extra>65535) return LIMIT;
    if (control) {
        if (n%4 || p[1]<192 || p[1]>223) return MALFORMED;
    } else {
        hdr+=4*(p[0]&15);
        if (p[0]&16) {
            if (hdr+4>n) return MALFORMED;
            hdr+=4+4*(read32(p+hdr)&65535);
        }
        if (hdr>n) return MALFORMED;
    }

    uint32_t ssrc=read32(p+(control?4:8));
    unsigned i=0;
    while (i<d->used && d->streams[i].ssrc!=ssrc) i++;
    if (i==STREAMS) return LIMIT; // Never evict replay state under the same keys.
    Stream *stream=&d->streams[i];
    Window next=stream->packets[control];
    uint64_t index;
    // Per-key packet lifetimes: RFC 5764 §4.1.2 and RFC 7714 §14.2.
    unsigned bits=aead && !control ? 48 : 31;
    if (d->count[control]>=(UINT64_C(1)<<bits)) return EXHAUSTED;
    if (!control) {
        int rc=estimate(next, (uint16_t)read32(p), &index);
        if (rc) return rc;
    } else if (rx) {
        uint32_t word=read32(p+n+(aead?tag:0));
        if (!(word & 0x80000000u)) return MALFORMED;
        index=word & 0x7fffffffu;
    } else {
        index=next.mask ? next.top+1 : 0;
        if (index>>31) return EXHAUSTED;
    }
    if (!accept_index(&next, index)) return REPLAY;

    const Keys *k=&d->keys[control];
    uint8_t iv[16]={0};
    // Both layouts end in SSRC || 48-bit index before CM's two counter bytes.
    unsigned at=aead?2:4;
    write32(iv+at, ssrc);
    write32(iv+at+4, (uint32_t)(index>>16));
    iv[at+8]=(uint8_t)(index>>8); iv[at+9]=(uint8_t)index;
    for (unsigned j=0; j<at+10; j++) iv[j]^=k->salt[j];
    memcpy(out, p, hdr);
    bool ok=(aead?gcm:cm)(k, iv, rx, control, index, p, n, hdr, out);
    OPENSSL_cleanse(iv, sizeof iv);
    if (!ok) return AUTH;

    // Only authenticated packets may allocate a stream or advance any counter.
    if (i==d->used) { stream->ssrc=ssrc; d->used++; }
    stream->packets[control]=next;
    d->count[control]++;
    return (int)(rx?n:n+extra);
}

int blood_srtp_packet(uint64_t h, bool rx, bool control, const uint8_t *p, size_t n,
                      uint8_t *out, size_t cap) {
    if (!out || (!p && n)) return MALFORMED;
    if (n>65535 || cap<n+20) return LIMIT;
    lock();
    Session *s=lookup(h);
    if (!s || s->busy) { unlock(); return DISABLED; }
    s->busy=true;
    unlock();
    int rc=transform(&s->traffic[rx], s->gcm, rx, control, p, n, out);
    if (rc<0) { OPENSSL_cleanse(out, cap); ERR_clear_error(); }
    lock();
    bool drop=s->retired;
    s->busy=false;
    unlock();
    if (drop) destroy(s);
    return rc;
}

// Known-answer checks are isolated from live handles. No key export or
// alternate key-installation path; the GCM examples start with session keys.
bool blood_srtp_check_kdf(const uint8_t *in, size_t n, const uint8_t *want, size_t wn) {
    if (n!=30 || wn!=124) return false;
    Direction d={0};
    uint8_t auth[94];
    bool ok=setup(&d, in, in+16, 14) && derive(in, in+16, 14, 1, auth, sizeof auth) &&
        !CRYPTO_memcmp(d.keys[0].key, want, 16) && !CRYPTO_memcmp(d.keys[0].salt, want+16, 14) &&
        !CRYPTO_memcmp(d.keys[0].auth, want+30, 20) && !CRYPTO_memcmp(auth, want+30, sizeof auth);
    OPENSSL_cleanse(auth, sizeof auth);
    OPENSSL_cleanse(&d, sizeof d);
    return ok;
}
bool blood_srtp_check_gcm(bool control, const uint8_t *plain, size_t n, const uint8_t *wire, size_t wn) {
    if (n!=(control?52u:50u) || wn!=n+(control?20:16)) return false;
    Direction d={0};
    Keys *k=&d.keys[control];
    for (unsigned i=0; i<16; i++) k->key[i]=(uint8_t)i;
    memcpy(k->salt, "Quid pro quo", 12);
    uint8_t buf[96];
    bool ok=EVP_AEAD_CTX_init(&k->aead, EVP_aead_aes_128_gcm(), k->key, 16, 16, NULL) &&
        transform(&d, true, true, control, wire, wn, buf)==(int)n && !CRYPTO_memcmp(buf, plain, n);
    d.streams[0].packets[control]=(Window){control?0x5d3:0, control?1:0};
    ok=ok && transform(&d, true, false, control, plain, n, buf)==(int)wn && !CRYPTO_memcmp(buf, wire, wn);
    EVP_AEAD_CTX_cleanup(&k->aead);
    OPENSSL_cleanse(&d, sizeof d);
    return ok;
}
