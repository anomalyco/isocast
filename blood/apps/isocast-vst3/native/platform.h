#pragma once
// The macOS implementation uses POSIX synchronization. A platform port
// supplies these primitives, its own transport, module loader and window.
#include <pthread.h>
typedef pthread_mutex_t Lock;
#define LOCK_INIT PTHREAD_MUTEX_INITIALIZER
static inline void lock(Lock *p) { pthread_mutex_lock(p); }
static inline void unlock(Lock *p) { pthread_mutex_unlock(p); }
static inline bool try_lock(Lock *p) { return !pthread_mutex_trylock(p); }
bool main_thread(void);
void wake_main(void);
