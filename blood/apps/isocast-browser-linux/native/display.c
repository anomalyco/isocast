// Private Broadway display. All filesystem cleanup is relative to an open
// directory. Never follow a link under a shared temporary folder.
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

static char base[PATH_MAX], folder[PATH_MAX], display_path[PATH_MAX];
static char folder_name[64], display_name[32];
static DIR *entries;
static struct dirent *entry;
static bool runtime, made, listening;
static pid_t child = -1;

static bool owned_directory(int parent, const char *name) {
    struct stat st;
    return !fstatat(parent, name, &st, AT_SYMLINK_NOFOLLOW) &&
           S_ISDIR(st.st_mode) && st.st_uid == getuid();
}

static void remove_tree(int parent, const char *name) {
    int fd = openat(parent, name, O_DIRECTORY | O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (fd < 0) return;
    DIR *d = fdopendir(fd);
    if (!d) { close(fd); return; }
    struct dirent *e;
    while ((e = readdir(d))) {
        if (!strcmp(e->d_name, ".") || !strcmp(e->d_name, "..")) continue;
        if (unlinkat(fd, e->d_name, 0) < 0 && errno == EISDIR)
            remove_tree(fd, e->d_name);
    }
    closedir(d);
    unlinkat(parent, name, AT_REMOVEDIR);
}

static bool stale(const char *path) {
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    struct stat st;
    if (strlen(path) >= sizeof addr.sun_path || lstat(path, &st) ||
        !S_ISSOCK(st.st_mode) || st.st_uid != getuid()) return false;
    strcpy(addr.sun_path, path);
    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0) return false;
    bool refused = connect(fd, (struct sockaddr *)&addr, sizeof addr) && errno == ECONNREFUSED;
    close(fd);
    return refused;
}

int32_t br_base(void) {
    struct stat st;
    const char *given = getenv("XDG_RUNTIME_DIR");
    runtime = given && !stat(given, &st) && S_ISDIR(st.st_mode) &&
              st.st_uid == getuid() && (st.st_mode & 0700) == 0700 && realpath(given, base);
    if (!runtime) {
        const char *temp = getenv("TMPDIR");
        if (!realpath(temp && *temp ? temp : "/tmp", base)) return -1;
    }
    entries = opendir(base);
    if (!entries) return -1;
    return runtime;
}

int32_t br_sweep_next(uint8_t *out, size_t cap) {
    while ((entry = readdir(entries))) {
        size_t n = strlen(entry->d_name);
        if (n <= cap) {
            memcpy(out, entry->d_name, n);
            return (int32_t)n;
        }
    }
    return 0;
}

void br_sweep(bool socket) {
    const char *name = entry->d_name;
    int fd = dirfd(entries);
    if (socket) {
        char path[PATH_MAX];
        if (snprintf(path, sizeof path, "%s/%s", base, name) < (int)sizeof path && stale(path))
            unlinkat(fd, name, 0);
    } else if (owned_directory(fd, name)) {
        remove_tree(fd, name);
    }
}

bool br_folder(void) {
    snprintf(folder_name, sizeof folder_name, "isocast-browser-%d", getpid());
    if (snprintf(folder, sizeof folder, "%s/%s", base, folder_name) >= (int)sizeof folder)
        return false;
    int fd = dirfd(entries);
    if (mkdirat(fd, folder_name, 0700)) {
        if (errno != EEXIST || !owned_directory(fd, folder_name)) return false;
        remove_tree(fd, folder_name);
        if (mkdirat(fd, folder_name, 0700)) return false;
    }
    made = true;
    return !setenv("XDG_RUNTIME_DIR", runtime ? base : folder, 1);
}

// Check the bound socket inode against this child's fds. A helper racing for
// the same display number must never make us connect to or unlink its socket.
static bool holds_socket(const char *inode) {
    char dir[64], target[96];
    snprintf(dir, sizeof dir, "/proc/%d/fd", child);
    if (snprintf(target, sizeof target, "socket:[%s]", inode) >= (int)sizeof target) return false;
    DIR *d = opendir(dir);
    if (!d) return false;
    bool found = false;
    struct dirent *e;
    while ((e = readdir(d))) {
        char value[96];
        ssize_t len = readlinkat(dirfd(d), e->d_name, value, sizeof value);
        if (len == (ssize_t)strlen(target) && !memcmp(value, target, (size_t)len)) {
            found = true;
            break;
        }
    }
    closedir(d);
    return found;
}

static bool owns_display(void) {
    struct stat st;
    if (lstat(display_path, &st) || !S_ISSOCK(st.st_mode) || st.st_uid != getuid()) return false;
    FILE *table = fopen("/proc/net/unix", "re");
    if (!table) return false;
    char line[1024];
    bool ours = false;
    while (fgets(line, sizeof line, table)) {
        // Num RefCount Protocol Flags Type St Inode Path
        char *save, *field = strtok_r(line, " ", &save);
        for (int i = 0; field && i < 6; i++) field = strtok_r(NULL, " ", &save);
        if (!field || !save) continue;
        while (*save == ' ') save++;
        save[strcspn(save, "\n")] = 0;
        if (!strcmp(save, display_path) && holds_socket(field)) { ours = true; break; }
    }
    fclose(table);
    return ours;
}

const char *br_display_socket(void) {
    return listening && owns_display() ? display_path : NULL;
}

int32_t br_spawn(uint32_t number) {
    char http[PATH_MAX];
    snprintf(display_name, sizeof display_name, ":%u", number);
    const char *dir = runtime ? base : folder;
    if (snprintf(http, sizeof http, "%s/http.socket", folder) >= (int)sizeof http ||
        snprintf(display_path, sizeof display_path, "%s/broadway%u.socket", dir, number + 1) >= (int)sizeof display_path ||
        strlen(display_path) >= sizeof(((struct sockaddr_un *)0)->sun_path) ||
        strlen(http) >= sizeof(((struct sockaddr_un *)0)->sun_path)) return -ENAMETOOLONG;
    struct stat st;
    if (!lstat(display_path, &st) && (!stale(display_path) || unlink(display_path))) return 0;
    unlink(http);
    int errors[2];
    if (pipe2(errors, O_CLOEXEC)) return -errno;
    pid_t parent = getpid();
    child = fork();
    if (child == 0) {
        close(errors[0]);
        int fd = open("/dev/null", O_RDONLY);
        if (!prctl(PR_SET_PDEATHSIG, SIGKILL) && getppid() == parent && fd >= 0 &&
            dup2(fd, STDIN_FILENO) >= 0 && dup2(STDOUT_FILENO, STDERR_FILENO) >= 0) {
            close(fd);
            execlp("gtk4-broadwayd", "gtk4-broadwayd", display_name, "--unixsocket", http, (char *)NULL);
        }
        int err = errno ? errno : ECHILD;
        ssize_t ignored = write(errors[1], &err, sizeof err);
        (void)ignored;
        _exit(127);
    }
    int err = child < 0 ? errno : 0;
    close(errors[1]);
    if (child > 0) {
        ssize_t n;
        do { n = read(errors[0], &err, sizeof err); } while (n < 0 && errno == EINTR);
        if (n < 0) err = errno;
    }
    close(errors[0]);
    return err ? -err : 1;
}

int32_t br_ready(void) {
    int status;
    pid_t result = waitpid(child, &status, WNOHANG);
    if (result == child || (result < 0 && errno == ECHILD)) {
        child = -1;
        return -1;
    }
    if (!owns_display()) return 0;
    listening = true;
    return !setenv("BROADWAY_DISPLAY", display_name, 1) ? 1 : -2;
}

void br_stop(void) {
    if (child > 0) {
        if (!listening) listening = owns_display();
        kill(child, SIGKILL);
        while (waitpid(child, NULL, 0) < 0 && errno == EINTR) {}
        child = -1;
    }
    if (listening && stale(display_path)) unlink(display_path);
    listening = false;
}

void br_cleanup(void) {
    br_stop();
    if (entries) {
        int fd = dirfd(entries);
        if (made && owned_directory(fd, folder_name)) remove_tree(fd, folder_name);
        closedir(entries);
    }
    entries = NULL;
    made = false;
}
