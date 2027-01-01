#ifndef ISOM_GLIBCONFIG_FORWARD_H
#define ISOM_GLIBCONFIG_FORWARD_H

// Portable bridge to the host's architecture-specific glibconfig.h so
// package.blood stays free of multiarch triples while still compiling against
// the real GStreamer/GLib headers under both build.sh and direct `blood test`.
#if defined(__has_include)
#  if __has_include("glibconfig_pkg.h")
#    include "glibconfig_pkg.h"
#  elif defined(__has_include_next) && __has_include_next(<glibconfig.h>)
#    include_next <glibconfig.h>
#  elif defined(__x86_64__) && __has_include("/usr/lib/x86_64-linux-gnu/glib-2.0/include/glibconfig.h")
#    include "/usr/lib/x86_64-linux-gnu/glib-2.0/include/glibconfig.h"
#  elif defined(__aarch64__) && __has_include("/usr/lib/aarch64-linux-gnu/glib-2.0/include/glibconfig.h")
#    include "/usr/lib/aarch64-linux-gnu/glib-2.0/include/glibconfig.h"
#  elif __has_include("/usr/lib64/glib-2.0/include/glibconfig.h")
#    include "/usr/lib64/glib-2.0/include/glibconfig.h"
#  elif __has_include("/usr/lib/glib-2.0/include/glibconfig.h")
#    include "/usr/lib/glib-2.0/include/glibconfig.h"
#  else
#    error "glibconfig.h not found; install libglib2.0-dev and run build.sh"
#  endif
#else
#  include_next <glibconfig.h>
#endif

#endif