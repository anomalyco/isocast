#define _GNU_SOURCE
#include <stdbool.h>
#include <unistd.h>
static bool web_self(char *base,size_t n) {
    ssize_t len=readlink("/proc/self/exe",base,n-1);
    if (len<=0 || (size_t)len>=n-1) return false;
    base[len]=0;
    return true;
}
#include "../../isocastd-core/native/browser_posix.h"
