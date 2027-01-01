#define _DEFAULT_SOURCE
#define _DARWIN_C_SOURCE
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef struct { uint8_t family, bits, ip[16]; } Interface;

/* Only contiguous masks give a prefix. Never turn a malformed mask into a
 * shorter (and less restrictive) prefix. */
static uint8_t prefix(const uint8_t *mask, size_t n) {
    uint8_t bits = 0;
    for (size_t i = 0; i < n * 8; ++i) {
        if (!(mask[i / 8] & (0x80 >> (i % 8)))) continue;
        if (i != bits) return 0;
        ++bits;
    }
    return bits;
}

uint64_t blood_reactor_interfaces(Interface *out, size_t cap) {
    struct ifaddrs *head = NULL;
    if (getifaddrs(&head)) return 0;
    size_t count = 0;
    for (const struct ifaddrs *p = head; p && count < cap; p = p->ifa_next) {
        const struct sockaddr *a = p->ifa_addr, *m = p->ifa_netmask;
        if (!(p->ifa_flags & IFF_UP) || !a || !m) continue;
#ifdef __APPLE__
        if (a->sa_len < 2 || m->sa_len < 2) continue;
#endif
        if (a->sa_family != AF_INET && a->sa_family != AF_INET6) continue;
        if (m->sa_family && m->sa_family != a->sa_family) continue;
        int v4 = a->sa_family == AF_INET;
        size_t off = v4 ? offsetof(struct sockaddr_in, sin_addr) : offsetof(struct sockaddr_in6, sin6_addr);
        size_t width = v4 ? 4 : 16, mask_len = width;
#ifdef __APPLE__
        /* Darwin can truncate routing masks after the last nonzero byte. */
        if (a->sa_len < off + width || m->sa_len <= off) continue;
        if (m->sa_len < off + width) mask_len = m->sa_len - off;
#endif
        Interface row = {.family = v4 ? 4 : 6, .bits = prefix((const uint8_t *)m + off, mask_len)};
        if (!row.bits) continue;
        memcpy(row.ip, (const uint8_t *)a + off, width);
#ifdef __APPLE__
        if (!v4 && row.ip[0] == 0xfe && (row.ip[1] & 0xc0) == 0x80)
            row.ip[2] = row.ip[3] = 0; /* embedded interface index */
#endif
        out[count++] = row;
    }
    freeifaddrs(head);
    return count;
}
