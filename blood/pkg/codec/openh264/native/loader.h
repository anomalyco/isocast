/* Linux OpenH264 discovery and SHA-256 verification for Cisco's per-user
 * binary installed by packaging/linux/install.sh, matching
 * crates/isocast-openh264/src/lib.rs. Requires _GNU_SOURCE before system
 * headers. */
#ifndef BLOOD_OPENH264_LOADER_H
#define BLOOD_OPENH264_LOADER_H

#ifdef __linux__

#include <dlfcn.h>
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <link.h>
#include <pthread.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

#define OH264_MAX_LIBRARY_BYTES (16u * 1024u * 1024u)

#if defined(__x86_64__)
#define OH264_HAS_CISCO_BUILD 1
static const char OH264_CISCO_FILE[] = "libopenh264-2.6.0-linux64.8.so";
static const uint8_t OH264_CISCO_SHA256[32] = {
    0x2f, 0x0c, 0xde, 0x7c, 0x6a, 0x6a, 0xbc, 0xf5,
    0xca, 0xe7, 0x69, 0x42, 0x89, 0x4e, 0xa4, 0x28,
    0x97, 0xfa, 0x67, 0x7b, 0xce, 0x4e, 0xd6, 0xc9,
    0x1a, 0x24, 0xdd, 0x1b, 0x04, 0x1d, 0x5f, 0x04,
};
#elif defined(__aarch64__)
#define OH264_HAS_CISCO_BUILD 1
static const char OH264_CISCO_FILE[] = "libopenh264-2.6.0-linux-arm64.8.so";
static const uint8_t OH264_CISCO_SHA256[32] = {
    0x12, 0xe7, 0xb3, 0x36, 0x23, 0x66, 0x7c, 0xda,
    0xb0, 0xe5, 0x75, 0x17, 0x0c, 0x14, 0x7b, 0x1b,
    0x36, 0xea, 0xdb, 0x77, 0xd0, 0xd2, 0xaa, 0x7c,
    0xeb, 0x5a, 0xfd, 0x3e, 0x58, 0x90, 0x21, 0x40,
};
#else
#define OH264_HAS_CISCO_BUILD 0
#endif

#if OH264_HAS_CISCO_BUILD

static uint32_t oh264_rotr32(uint32_t x, unsigned n) {
    return (x >> n) | (x << (32u - n));
}

static void oh264_sha256_block(uint32_t h[8], const uint8_t block[64]) {
    static const uint32_t k[64] = {
        0x428a2f98u, 0x71374491u, 0xb5c0fbcfu, 0xe9b5dba5u,
        0x3956c25bu, 0x59f111f1u, 0x923f82a4u, 0xab1c5ed5u,
        0xd807aa98u, 0x12835b01u, 0x243185beu, 0x550c7dc3u,
        0x72be5d74u, 0x80deb1feu, 0x9bdc06a7u, 0xc19bf174u,
        0xe49b69c1u, 0xefbe4786u, 0x0fc19dc6u, 0x240ca1ccu,
        0x2de92c6fu, 0x4a7484aau, 0x5cb0a9dcu, 0x76f988dau,
        0x983e5152u, 0xa831c66du, 0xb00327c8u, 0xbf597fc7u,
        0xc6e00bf3u, 0xd5a79147u, 0x06ca6351u, 0x14292967u,
        0x27b70a85u, 0x2e1b2138u, 0x4d2c6dfcu, 0x53380d13u,
        0x650a7354u, 0x766a0abbu, 0x81c2c92eu, 0x92722c85u,
        0xa2bfe8a1u, 0xa81a664bu, 0xc24b8b70u, 0xc76c51a3u,
        0xd192e819u, 0xd6990624u, 0xf40e3585u, 0x106aa070u,
        0x19a4c116u, 0x1e376c08u, 0x2748774cu, 0x34b0bcb5u,
        0x391c0cb3u, 0x4ed8aa4au, 0x5b9cca4fu, 0x682e6ff3u,
        0x748f82eeu, 0x78a5636fu, 0x84c87814u, 0x8cc70208u,
        0x90befffau, 0xa4506cebu, 0xbef9a3f7u, 0xc67178f2u,
    };
    uint32_t w[64];
    for (unsigned i = 0; i < 16; ++i) {
        w[i] = ((uint32_t)block[i * 4] << 24) |
               ((uint32_t)block[i * 4 + 1] << 16) |
               ((uint32_t)block[i * 4 + 2] << 8) |
               (uint32_t)block[i * 4 + 3];
    }
    for (unsigned i = 16; i < 64; ++i) {
        uint32_t s0 = oh264_rotr32(w[i - 15], 7) ^ oh264_rotr32(w[i - 15], 18) ^ (w[i - 15] >> 3);
        uint32_t s1 = oh264_rotr32(w[i - 2], 17) ^ oh264_rotr32(w[i - 2], 19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = h[0], b = h[1], c = h[2], d = h[3];
    uint32_t e = h[4], f = h[5], g = h[6], hh = h[7];
    for (unsigned i = 0; i < 64; ++i) {
        uint32_t s1 = oh264_rotr32(e, 6) ^ oh264_rotr32(e, 11) ^ oh264_rotr32(e, 25);
        uint32_t ch = (e & f) ^ ((~e) & g);
        uint32_t t1 = hh + s1 + ch + k[i] + w[i];
        uint32_t s0 = oh264_rotr32(a, 2) ^ oh264_rotr32(a, 13) ^ oh264_rotr32(a, 22);
        uint32_t maj = (a & b) ^ (a & c) ^ (b & c);
        uint32_t t2 = s0 + maj;
        hh = g; g = f; f = e; e = d + t1;
        d = c; c = b; b = a; a = t1 + t2;
    }
    h[0] += a; h[1] += b; h[2] += c; h[3] += d;
    h[4] += e; h[5] += f; h[6] += g; h[7] += hh;
}

static void oh264_sha256(const uint8_t *data, size_t len, uint8_t out[32]) {
    uint32_t h[8] = {
        0x6a09e667u, 0xbb67ae85u, 0x3c6ef372u, 0xa54ff53au,
        0x510e527fu, 0x9b05688cu, 0x1f83d9abu, 0x5be0cd19u,
    };
    size_t off = 0;
    while (len - off >= 64) {
        oh264_sha256_block(h, data + off);
        off += 64;
    }
    uint8_t tail[128];
    memset(tail, 0, sizeof tail);
    size_t rem = len - off;
    if (rem) memcpy(tail, data + off, rem);
    tail[rem] = 0x80u;
    size_t total = (rem < 56) ? 64u : 128u;
    uint64_t bits = (uint64_t)len * 8u;
    for (unsigned i = 0; i < 8; ++i) {
        tail[total - 1u - i] = (uint8_t)(bits >> (i * 8u));
    }
    oh264_sha256_block(h, tail);
    if (total == 128u) oh264_sha256_block(h, tail + 64);
    for (unsigned i = 0; i < 8; ++i) {
        out[i * 4] = (uint8_t)(h[i] >> 24);
        out[i * 4 + 1] = (uint8_t)(h[i] >> 16);
        out[i * 4 + 2] = (uint8_t)(h[i] >> 8);
        out[i * 4 + 3] = (uint8_t)h[i];
    }
}

/* Copy verified bytes into an immutable sealed memfd so an in-place write to
 * the on-disk inode cannot race dlopen. Returns -1 when unsupported. */
static int oh264_seal_verified(const uint8_t *bytes, size_t len) {
    const unsigned mfd_exec = 0x0010u; /* Linux 6.3+ MFD_EXEC */
    const unsigned base = MFD_CLOEXEC | MFD_ALLOW_SEALING;
    int fd = memfd_create("isocast-openh264", base | mfd_exec);
    if (fd < 0) fd = memfd_create("isocast-openh264", base);
    if (fd < 0) return -1;
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, bytes + off, len - off);
        if (n > 0) { off += (size_t)n; continue; }
        if (n < 0 && errno == EINTR) continue;
        close(fd);
        return -1;
    }
    const int seals = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_SEAL;
    if (fcntl(fd, F_ADD_SEALS, seals) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

/* Pin the verified descriptor and one dlopen reference so glibc's retained
 * /proc/self/fd/N l_name cannot alias a later reused fd number. */
static pthread_mutex_t oh264_cisco_lock = PTHREAD_MUTEX_INITIALIZER;
static int oh264_cisco_fd = -1;
static void *oh264_cisco_pin = NULL;

static bool oh264_load_cisco(const char *path, bool (*bind)(void *, void *), void *ctx) {
    int fd = open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) return false;
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode) || st.st_size < 0 ||
        (uint64_t)st.st_size > OH264_MAX_LIBRARY_BYTES) {
        close(fd);
        return false;
    }
    size_t cap = (size_t)st.st_size + 1u;
    if (cap < 4096u) cap = 4096u;
    if (cap > OH264_MAX_LIBRARY_BYTES + 1u) cap = OH264_MAX_LIBRARY_BYTES + 1u;
    uint8_t *buf = malloc(cap);
    if (!buf) {
        close(fd);
        return false;
    }
    size_t len = 0;
    bool read_ok = true;
    while (len <= OH264_MAX_LIBRARY_BYTES) {
        if (len == cap) {
            size_t next = cap * 2u;
            if (next > OH264_MAX_LIBRARY_BYTES + 1u) next = OH264_MAX_LIBRARY_BYTES + 1u;
            uint8_t *grown = realloc(buf, next);
            if (!grown) { read_ok = false; break; }
            buf = grown;
            cap = next;
        }
        ssize_t n = read(fd, buf + len, cap - len);
        if (n > 0) { len += (size_t)n; continue; }
        if (n == 0) break;
        if (errno == EINTR) continue;
        read_ok = false;
        break;
    }
    if (!read_ok || len > OH264_MAX_LIBRARY_BYTES) {
        free(buf);
        close(fd);
        return false;
    }
    uint8_t digest[32];
    oh264_sha256(buf, len, digest);
    uint8_t diff = 0;
    for (unsigned i = 0; i < 32; ++i) diff |= (uint8_t)(digest[i] ^ OH264_CISCO_SHA256[i]);
    if (diff != 0) {
        free(buf);
        close(fd);
        return false;
    }

    pthread_mutex_lock(&oh264_cisco_lock);
    char fd_path[64];
    if (oh264_cisco_fd >= 0 && oh264_cisco_pin != NULL) {
        snprintf(fd_path, sizeof fd_path, "/proc/self/fd/%d", oh264_cisco_fd);
        void *lib = dlopen(fd_path, RTLD_NOW | RTLD_LOCAL);
        pthread_mutex_unlock(&oh264_cisco_lock);
        free(buf);
        close(fd);
        return bind(ctx, lib);
    }

    int mfd = oh264_seal_verified(buf, len);
    free(buf);
    void *lib = NULL;
    int used_fd = -1;
    if (mfd >= 0) {
        snprintf(fd_path, sizeof fd_path, "/proc/self/fd/%d", mfd);
        lib = dlopen(fd_path, RTLD_NOW | RTLD_LOCAL);
        if (lib) {
            used_fd = mfd;
        } else {
            close(mfd);
            mfd = -1;
        }
    }
    if (!lib) {
        snprintf(fd_path, sizeof fd_path, "/proc/self/fd/%d", fd);
        lib = dlopen(fd_path, RTLD_NOW | RTLD_LOCAL);
        if (lib) used_fd = fd;
    }
    if (!lib || !bind(ctx, lib)) {
        pthread_mutex_unlock(&oh264_cisco_lock);
        if (mfd >= 0) close(mfd);
        close(fd);
        return false;
    }
    void *pin = dlopen(fd_path, RTLD_NOW | RTLD_LOCAL);
    if (pin) {
        oh264_cisco_fd = used_fd;
        oh264_cisco_pin = pin;
        if (used_fd != fd) close(fd);
    } else {
        if (mfd >= 0) close(mfd);
        close(fd);
    }
    pthread_mutex_unlock(&oh264_cisco_lock);
    return true;
}

#endif /* OH264_HAS_CISCO_BUILD */

/* Read DT_SONAME from the *mapped* ELF object containing `symbol`, matching
 * crates/isocast-openh264/src/loaded_elf.rs. A symlink's name is not evidence
 * of ABI compatibility, and reopening the path would race package upgrades. */
static const char OH264_SONAME[] = "libopenh264.so.8";

typedef struct {
    uintptr_t symbol;
    bool found;
    bool matched;
} Oh264SonameQuery;

static bool oh264_phdr_mapped(const ElfW(Phdr) *phdrs, size_t phnum, uintptr_t base,
                              uintptr_t addr, size_t size, uint32_t req_flags) {
    for (size_t i = 0; i < phnum; ++i) {
        const ElfW(Phdr) *h = &phdrs[i];
        if (h->p_type != PT_LOAD || (h->p_flags & req_flags) != req_flags) continue;
        uintptr_t start = base + (uintptr_t)h->p_vaddr;
        size_t memsz = (size_t)h->p_memsz;
        if (addr >= start && size <= UINTPTR_MAX - addr &&
            memsz <= UINTPTR_MAX - start && addr + size <= start + memsz) {
            return true;
        }
    }
    return false;
}

static int oh264_soname_visit(struct dl_phdr_info *info, size_t size, void *data) {
    const size_t min_size = offsetof(struct dl_phdr_info, dlpi_phnum) + sizeof(info->dlpi_phnum);
    if (!info || !data || size < min_size || info->dlpi_phnum == 0 || !info->dlpi_phdr) return 0;
    Oh264SonameQuery *q = (Oh264SonameQuery *)data;
    const ElfW(Phdr) *phdrs = info->dlpi_phdr;
    size_t phnum = (size_t)info->dlpi_phnum;
    uintptr_t base = (uintptr_t)info->dlpi_addr;
    /* Only compare the symbol's address: its code segment may be execute-only. */
    if (!oh264_phdr_mapped(phdrs, phnum, base, q->symbol, 1u, 0u) || !info->dlpi_name) return 0;
    q->found = true;

    const ElfW(Phdr) *dyn_phdr = NULL;
    for (size_t i = 0; i < phnum; ++i) {
        if (phdrs[i].p_type == PT_DYNAMIC) { dyn_phdr = &phdrs[i]; break; }
    }
    if (!dyn_phdr) return 1;
    uintptr_t dyn_addr = base + (uintptr_t)dyn_phdr->p_vaddr;
    size_t dyn_size = (size_t)dyn_phdr->p_memsz;
    if (!oh264_phdr_mapped(phdrs, phnum, base, dyn_addr, dyn_size, PF_R) ||
        (dyn_addr % _Alignof(ElfW(Dyn))) != 0) {
        return 1;
    }
    const ElfW(Dyn) *entries = (const ElfW(Dyn) *)dyn_addr;
    size_t count = dyn_size / sizeof(ElfW(Dyn));
    bool has_strtab = false, has_strsz = false, has_soname = false;
    uintptr_t raw_strtab = 0;
    size_t strsz = 0, soname_off = 0;
    for (size_t i = 0; i < count; ++i) {
        if (entries[i].d_tag == DT_NULL) break;
        if (entries[i].d_tag == DT_STRTAB && !has_strtab) {
            raw_strtab = (uintptr_t)entries[i].d_un.d_ptr;
            has_strtab = true;
        } else if (entries[i].d_tag == DT_STRSZ && !has_strsz) {
            strsz = (size_t)entries[i].d_un.d_val;
            has_strsz = true;
        } else if (entries[i].d_tag == DT_SONAME && !has_soname) {
            soname_off = (size_t)entries[i].d_un.d_val;
            has_soname = true;
        }
    }
    if (!has_strtab || !has_strsz || !has_soname) return 1;
    /* glibc can relocate DT_STRTAB in place; musl leaves it base-relative. */
    uintptr_t strtab = oh264_phdr_mapped(phdrs, phnum, base, raw_strtab, strsz, PF_R)
                           ? raw_strtab
                           : (base + raw_strtab);
    if (!oh264_phdr_mapped(phdrs, phnum, base, strtab, strsz, PF_R) || soname_off >= strsz) {
        return 1;
    }
    const char *s = (const char *)(strtab + soname_off);
    const char *nul = memchr(s, '\0', strsz - soname_off);
    const size_t want = sizeof OH264_SONAME - 1u;
    if (nul && (size_t)(nul - s) == want && memcmp(s, OH264_SONAME, want) == 0) {
        q->matched = true;
    }
    return 1;
}

static bool oh264_has_expected_soname(const void *symbol) {
    if (!symbol) return false;
    Oh264SonameQuery q = { .symbol = (uintptr_t)symbol, .found = false, .matched = false };
    dl_iterate_phdr(oh264_soname_visit, &q);
    return q.found && q.matched;
}

/* Check the mapped DT_SONAME of a user- or distro-supplied library before
 * calling any codec function. Takes ownership of `lib` on failure. */
static bool oh264_bind_supplied(bool (*bind)(void *, void *), void *ctx, void *lib) {
    if (!lib) return false;
    void *sym = dlsym(lib, "WelsGetCodecVersionEx");
    if (!oh264_has_expected_soname(sym)) {
        dlclose(lib);
        return false;
    }
    return bind(ctx, lib);
}

/* `bind` takes ownership of `lib` and must dlclose it on failure. */
static bool oh264_load_default_linux(bool (*bind)(void *, void *), void *ctx) {
    const char *override = getenv("BLOOD_OPENH264_PATH");
    if (override && *override) {
        return oh264_bind_supplied(bind, ctx, dlopen(override, RTLD_NOW | RTLD_LOCAL));
    }
    const char *iso = getenv("ISOCAST_OPENH264");
    if (iso && *iso) {
        if (iso[0] != '/') return false;
        return oh264_bind_supplied(bind, ctx, dlopen(iso, RTLD_NOW | RTLD_LOCAL));
    }
#if OH264_HAS_CISCO_BUILD
    const char *home = getenv("HOME");
    if (home && *home) {
        static const char rel[] = "/.local/lib/isocast/";
        size_t hlen = strlen(home);
        size_t total = hlen + (sizeof rel - 1u) + sizeof OH264_CISCO_FILE;
        char *path = malloc(total);
        if (!path) return false;
        memcpy(path, home, hlen);
        memcpy(path + hlen, rel, sizeof rel - 1u);
        memcpy(path + hlen + (sizeof rel - 1u), OH264_CISCO_FILE, sizeof OH264_CISCO_FILE);
        struct stat lst;
        bool absent = (lstat(path, &lst) != 0 && errno == ENOENT);
        if (!absent) {
            /* Missing is a fallback; a present but damaged Cisco copy fails
             * closed and never falls through to the system library. */
            bool ok = oh264_load_cisco(path, bind, ctx);
            free(path);
            return ok;
        }
        free(path);
    }
#endif
    return oh264_bind_supplied(bind, ctx, dlopen(OH264_SONAME, RTLD_NOW | RTLD_LOCAL));
}

#endif /* __linux__ */
#endif /* BLOOD_OPENH264_LOADER_H */
