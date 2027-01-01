#pragma once
// Linux and macOS share POSIX locks; Windows uses SRWLOCK via os.c so
// <windows.h> macros never leak into the shared COM host and DSP sources.
#ifdef _WIN32
typedef struct { void *ptr; } Lock;
#define LOCK_INIT { NULL }
void lock(Lock *p);
void unlock(Lock *p);
bool try_lock(Lock *p);
bool main_thread(void);
void wake_main(void);
void win_request_close(void);
#else
#include <pthread.h>
typedef pthread_mutex_t Lock;
#define LOCK_INIT PTHREAD_MUTEX_INITIALIZER
static inline void lock(Lock *p) { pthread_mutex_lock(p); }
static inline void unlock(Lock *p) { pthread_mutex_unlock(p); }
static inline bool try_lock(Lock *p) { return !pthread_mutex_trylock(p); }
bool main_thread(void);
void wake_main(void);
#ifdef __linux__
uint64_t monotonic_ns(void);
bool poll_editor(int control, int wake, uint32_t timeout_ms);
#endif
#endif
