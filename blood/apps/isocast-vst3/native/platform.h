#pragma once
// Linux and macOS share POSIX locks. Each platform supplies its transport,
// module loader and main-thread event pump.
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
