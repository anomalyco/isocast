#define WIN32_LEAN_AND_MEAN
#ifndef _WIN32_WINNT
#define _WIN32_WINNT 0x0a00
#endif
#include <winsock2.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct { uint8_t family, bits, ip[16]; } Interface;

uint64_t blood_iocp_interfaces(Interface *out, size_t cap) {
    ULONG size = 15000;
    const ULONG flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    for (int i = 0; i < 3 && size && size <= 1024 * 1024; ++i) {
        IP_ADAPTER_ADDRESSES *head = malloc(size);
        if (!head) return 0;
        ULONG rc = GetAdaptersAddresses(AF_UNSPEC, flags, NULL, head, &size);
        if (rc == ERROR_BUFFER_OVERFLOW) { free(head); continue; }
        if (rc != NO_ERROR) { free(head); return 0; }
        size_t count = 0;
        for (const IP_ADAPTER_ADDRESSES *p = head; p && count < cap; p = p->Next) {
            if (p->OperStatus != IfOperStatusUp) continue;
            for (const IP_ADAPTER_UNICAST_ADDRESS *a = p->FirstUnicastAddress; a && count < cap; a = a->Next) {
                const SOCKADDR *addr = a->Address.lpSockaddr;
                int n = a->Address.iSockaddrLength;
                if (!addr || n < (int)sizeof(SOCKADDR) || !a->OnLinkPrefixLength) continue;
                Interface row = {.bits = a->OnLinkPrefixLength};
                if (addr->sa_family == AF_INET && n >= (int)sizeof(SOCKADDR_IN)) {
                    row.family = 4;
                    memcpy(row.ip, &((const SOCKADDR_IN *)addr)->sin_addr, 4);
                } else if (addr->sa_family == AF_INET6 && n >= (int)sizeof(SOCKADDR_IN6)) {
                    row.family = 6;
                    memcpy(row.ip, &((const SOCKADDR_IN6 *)addr)->sin6_addr, 16);
                } else continue;
                out[count++] = row;
            }
        }
        free(head);
        return count;
    }
    return 0;
}
