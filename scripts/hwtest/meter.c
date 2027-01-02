// A killed process cannot unlink its POSIX audio meter. Windows releases
// the named mapping when the process's last handle closes.
#include <stddef.h>
#ifndef _WIN32
#include <string.h>
#include <sys/mman.h>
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
