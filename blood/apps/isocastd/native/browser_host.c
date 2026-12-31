#define _DARWIN_C_SOURCE 1
#include <mach-o/dyld.h>
#include <stdbool.h>
#include <stdint.h>
static bool web_self(char *base,uint32_t n) { return _NSGetExecutablePath(base,&n)==0; }
#include "../../isocastd-core/native/browser_posix.h"
