// Linux boundary of the single-process effect host. No plugin code, including
// ELF constructors, runs until both kernel policies have been installed.
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <linux/audit.h>
#include <linux/filter.h>
#include <linux/landlock.h>
#include <linux/seccomp.h>
#include <signal.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

#if defined(__x86_64__) && defined(__LP64__)
#define EFFECT_ARCH AUDIT_ARCH_X86_64
#elif defined(__aarch64__) && defined(__LP64__) && __BYTE_ORDER__ == __ORDER_LITTLE_ENDIAN__
#define EFFECT_ARCH AUDIT_ARCH_AARCH64
#else
#error "isocast-vst2 requires Linux x86-64 or arm64"
#endif

static bool limit(int resource, rlim_t value) {
    const struct rlimit both = { value, value };
    return setrlimit(resource, &both) == 0;
}

// Blood normally converts native faults to exit codes (e.g. 132 for
// SIGILL). Preserve the actual terminating signal for the daemon.
static bool native_signals(void) {
    const int faults[] = { SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGTRAP, SIGABRT };
    for (size_t i = 0; i < sizeof faults / sizeof faults[0]; ++i) {
        if (signal(faults[i], SIG_DFL) == SIG_ERR) return false;
    }
    return signal(SIGPIPE, SIG_IGN) != SIG_ERR;
}

int32_t isov2_startup(int32_t parent) {
    // Arm the signal first, then close the race with a dying daemon.
    if (prctl(PR_SET_PDEATHSIG, SIGKILL) != 0 || parent <= 0 || getppid() != parent ||
        syscall(SYS_close_range, 3u, UINT_MAX, 0u) != 0 ||
        prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 ||
        !limit(RLIMIT_AS, 256u << 20) || !limit(RLIMIT_NOFILE, 32) || !limit(RLIMIT_CORE, 0) ||
        !native_signals())
        return -1;

    // The daemon supplies a connected datagram socket and two null streams.
    int channel = fcntl(STDIN_FILENO, F_DUPFD_CLOEXEC, 3);
    if (channel < 0) return -1;
    if (dup2(STDERR_FILENO, STDIN_FILENO) != STDIN_FILENO) {
        close(channel);
        return -1;
    }
    return channel;
}

int32_t isov2_source(const uint8_t *path, size_t len, uint64_t *size) {
    char name[PATH_MAX];
    if (!len || len >= sizeof name || memchr(path, 0, len)) return -1;
    memcpy(name, path, len);
    name[len] = 0;
    int fd = open(name, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return -1;
    struct stat meta;
    if (fstat(fd, &meta) || !S_ISREG(meta.st_mode) || meta.st_size < 0) {
        close(fd);
        return -1;
    }
    *size = (uint64_t)meta.st_size;
    return fd;
}

void isov2_close(int32_t fd) {
    close(fd);
}

// Retry interrupted snapshot reads. A failed datagram read ends the session.
int32_t isov2_read(int32_t fd, uint8_t *dst, size_t len, bool retry) {
    ssize_t n;
    do n = read(fd, dst, len); while (retry && n < 0 && errno == EINTR);
    return (int32_t)n;
}

bool isov2_write(int32_t fd, const uint8_t *data, size_t len) {
    while (len) {
        ssize_t n = write(fd, data, len);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return false;
        data += n;
        len -= (size_t)n;
    }
    return true;
}

int32_t isov2_seal(const uint8_t *bytes, size_t len) {
    int fd = memfd_create("isocast-effect", MFD_ALLOW_SEALING | MFD_CLOEXEC);
    if (fd < 0) return -1;
    int seals = F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL;
    if (!isov2_write(fd, bytes, len) || fcntl(fd, F_ADD_SEALS, seals) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool library_rule(int rules, const char *path) {
    struct stat meta;
    if (stat(path, &meta) || !S_ISDIR(meta.st_mode)) return true;
    int dir = open(path, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (dir < 0) return false;
    struct landlock_path_beneath_attr rule = {
        .allowed_access = LANDLOCK_ACCESS_FS_READ_FILE, .parent_fd = dir,
    };
    long result = syscall(SYS_landlock_add_rule, rules, LANDLOCK_RULE_PATH_BENEATH, &rule, 0u);
    close(dir);
    return result == 0;
}

static bool landlock(void) {
    // Require all 15 ABI 3 filesystem rights, including TRUNCATE. Pass only
    // that 8-byte field even when building against newer kernel headers.
    const uint64_t handled = (1u << 15) - 1;
    int rules = (int)syscall(SYS_landlock_create_ruleset, &handled, sizeof handled, 0u);
    if (rules < 0) return false;
    bool ok = library_rule(rules, "/usr/lib") && library_rule(rules, "/lib") &&
              library_rule(rules, "/usr/lib64") && library_rule(rules, "/lib64") &&
              syscall(SYS_landlock_restrict_self, rules, 0u) == 0;
    close(rules);
    return ok;
}

#define LOAD(field) BPF_STMT(BPF_LD | BPF_W | BPF_ABS, offsetof(struct seccomp_data, field))
#define EQ(k, yes, no) BPF_JUMP(BPF_JMP | BPF_JEQ | BPF_K, k, yes, no)
#define RET(k) BPF_STMT(BPF_RET | BPF_K, k)
#define ALLOW(name) EQ(SYS_##name, 0, 1), RET(SECCOMP_RET_ALLOW)

static bool seccomp(void) {
    // The loader needs openat, including for the anonymous image. Restrict
    // its flags independently of Landlock, even for special files. args[2]
    // starts with the low 32 bits on both supported little-endian ABIs.
    struct sock_filter code[] = {
        LOAD(arch), EQ(EFFECT_ARCH, 1, 0), RET(SECCOMP_RET_KILL_PROCESS),
        LOAD(nr), EQ(SYS_openat, 0, 4),
        LOAD(args[2]),
        BPF_JUMP(BPF_JMP | BPF_JSET | BPF_K, O_ACCMODE | O_CREAT | O_TRUNC | O_PATH, 0, 1),
        RET(SECCOMP_RET_ERRNO | EPERM), RET(SECCOMP_RET_ALLOW),
        ALLOW(read), ALLOW(write), ALLOW(close), ALLOW(fstat), ALLOW(newfstatat),
        ALLOW(statx), ALLOW(pread64), ALLOW(lseek), ALLOW(mmap), ALLOW(mprotect),
        ALLOW(munmap), ALLOW(madvise), ALLOW(mremap), ALLOW(brk), ALLOW(futex),
        ALLOW(getpid), ALLOW(gettid), ALLOW(clock_gettime), ALLOW(getrandom),
        ALLOW(rt_sigaction), ALLOW(rt_sigprocmask), ALLOW(rt_sigreturn),
        ALLOW(sigaltstack), ALLOW(exit), ALLOW(exit_group),
        RET(SECCOMP_RET_ERRNO | EPERM),
    };
    struct sock_fprog program = { .len = sizeof code / sizeof code[0], .filter = code };
    return syscall(SYS_seccomp, SECCOMP_SET_MODE_FILTER, 0u, &program) == 0;
}

void *isov2_restricted_entry(int32_t image) {
    // Both policies apply to the calling thread. Fail closed if a future
    // runtime starts workers (procfs counts two links plus one per task).
    struct stat tasks;
    if (stat("/proc/self/task", &tasks) || tasks.st_nlink != 3) return NULL;
    char path[64];
    int n = snprintf(path, sizeof path, "/proc/self/fd/%d", image);
    if (n <= 0 || (size_t)n >= sizeof path || !landlock() || !seccomp()) return NULL;
    void *handle = dlopen(path, RTLD_NOW | RTLD_LOCAL);
    // The library lives until process exit, including across effect resets.
    return handle ? dlsym(handle, "VSTPluginMain") : NULL;
}
