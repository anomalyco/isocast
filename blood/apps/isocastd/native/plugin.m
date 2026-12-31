// The registry and permission checks live in Blood. This file owns copies,
// leased process groups and the macOS Seatbelt boundary.
#import <Foundation/Foundation.h>
#include <dirent.h>
#include <fcntl.h>
#include <spawn.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <mach-o/dyld.h>

// Select the outer application, since helper bundles can share an id
// across otherwise unrelated builds.
uint64_t iso_bundle_identifier(uint8_t *out, size_t cap) {
    @autoreleasepool {
        char path[PATH_MAX];
        uint32_t n = sizeof(path);
        if (_NSGetExecutablePath(path, &n)) return 0;
        NSString *dir = [[NSString stringWithUTF8String:path] stringByResolvingSymlinksInPath];
        NSString *identifier = nil;
        while (dir.length > 1) {
            dir = dir.stringByDeletingLastPathComponent;
            if (![dir.pathExtension isEqual:@"app"]) continue;
            NSString *candidate = [NSBundle bundleWithPath:dir].bundleIdentifier;
            if (candidate.length) identifier = candidate;
        }
        NSData *bytes = [identifier dataUsingEncoding:NSUTF8StringEncoding];
        if (!bytes.length || bytes.length > cap) return 0;
        memcpy(out, bytes.bytes, bytes.length);
        return bytes.length;
    }
}

bool iso_plugin_alive(uint32_t child) {
    if (child <= 1) return false;
    siginfo_t info = {0};
    int rc;
    do rc = waitid(P_PID, child, &info, WEXITED | WNOHANG | WNOWAIT);
    while (rc && errno == EINTR);
    return !rc && !info.si_pid;
}

static NSString *string(const char *p, size_t n) {
    if (memchr(p, 0, n)) return nil;
    return [[NSString alloc] initWithBytes:p length:n encoding:NSUTF8StringEncoding];
}

static bool copy_tree(int src, int dst, int depth, int *count, size_t *left) {
    if (depth > 32) return false;
    DIR *dir = fdopendir(dup(src));
    if (!dir) return false;
    bool ok = true;
    while (ok) {
        errno = 0;
        struct dirent *entry = readdir(dir);
        if (!entry) { ok = !errno; break; }
        const char *name = entry->d_name;
        if (!strcmp(name, ".") || !strcmp(name, "..")) continue;
        struct stat st;
        if (--*count < 0 || fstatat(src, name, &st, AT_SYMLINK_NOFOLLOW) ||
            !(S_ISREG(st.st_mode) || S_ISDIR(st.st_mode))) { ok = false; break; }
        int from = openat(src, name, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC);
        if (from < 0) { ok = false; break; }
        int to = -1;
        if (fstat(from, &st)) ok = false;
        else if (S_ISDIR(st.st_mode)) {
            ok = !mkdirat(dst, name, 0700) &&
                 (to = openat(dst, name, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)) >= 0 &&
                 copy_tree(from, to, depth+1, count, left);
        } else if (S_ISREG(st.st_mode)) {
            to = openat(dst, name, O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC,
                        st.st_mode & 0111 ? 0700 : 0600);
            char buf[16384];
            ok = to >= 0;
            while (ok) {
                ssize_t n = read(from, buf, sizeof buf);
                if (!n) break;
                ok = n > 0 && (size_t)n <= *left && write(to, buf, n) == n;
                if (ok) *left -= n;
            }
        } else ok = false;
        close(from);
        if (to >= 0 && close(to)) ok = false;
    }
    closedir(dir);
    return ok;
}

bool iso_plugin_copy(const char *src, size_t ns, const char *dest, size_t nd) {
    @autoreleasepool {
        NSString *path = string(dest, nd), *input = string(src, ns);
        if (!path.isAbsolutePath || !input.isAbsolutePath) return false;
        int from = open(input.fileSystemRepresentation, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (from < 0) return false;
        int to = -1, count = 20000;
        size_t left = 1u << 30;
        bool ok = !mkdir(path.fileSystemRepresentation, 0700) &&
            (to = open(path.fileSystemRepresentation, O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)) >= 0 &&
            copy_tree(from, to, 0, &count, &left);
        if (to >= 0) close(to);
        close(from);
        return ok;
    }
}

void iso_plugin_erase(const char *path, size_t len) {
    @autoreleasepool {
        NSString *dir = string(path, len);
        if (dir.isAbsolutePath && dir.pathComponents.count > 2)
            [[NSFileManager defaultManager] removeItemAtPath:dir error:nil];
    }
}

// Never interpolate unquoted path data into a profile.
static NSString *canonical(NSString *s) {
    if (![s isKindOfClass:NSString.class] || !s.length) return @"";
    char buf[PATH_MAX];
    if (realpath(s.fileSystemRepresentation, buf)) return [NSString stringWithUTF8String:buf];
    return [s stringByResolvingSymlinksInPath];
}

static NSString *quote(NSString *s) {
    if (!s.length || [s rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].length)
        return nil;
    s = [s stringByReplacingOccurrencesOfString:@"\\" withString:@"\\\\"];
    return [NSString stringWithFormat:@"\"%@\"", [s stringByReplacingOccurrencesOfString:@"\"" withString:@"\\\""]];
}

static NSString *sandbox(NSString *dir, NSString *program, NSString *root, NSString *project,
                         NSString *grant) {
    NSString *data = quote([dir stringByAppendingPathComponent:@"data"]);
    NSString *socket = quote([dir stringByAppendingPathComponent:@"socket"]);
    if (!data || !socket || !quote(dir) || !quote(program) || (root.length && !quote(root))) return nil;
    NSMutableString *p = [NSMutableString stringWithFormat:
        @"(version 1)\n(allow default)\n(deny network*)\n(allow network-outbound (literal %@))\n"
         "(deny process-exec*)\n(allow process-exec* (literal %@))\n"
         "(deny file-read* (subpath \"/Users\") (subpath \"/Volumes\") (subpath \"/private/tmp\")"
         " (subpath \"/private/var\") (subpath \"/private/etc\"))\n"
         "(allow file-read-metadata)\n"
         "(allow file-read* (subpath %@) (subpath \"/System\") (subpath \"/usr\")"
         " (subpath \"/Library/Developer\") (subpath \"/opt/homebrew\") (subpath \"/dev\")"
         " (literal \"/private/etc/localtime\") (subpath \"/private/var/db/timezone\")"
         " (subpath \"/private/var/db/dyld\"))\n"
         "(deny file-write* file-link)\n(allow file-write* (subpath %@) (literal \"/dev/null\"))\n"
         "(deny device-camera device-microphone user-preference-write job-creation lsopen"
         " appleevent-send authorization-right-obtain distributed-notification-post)\n"
         "(deny signal process-info* (target others))\n"
         "(deny mach-lookup (global-name \"com.apple.SecurityServer\")"
         " (global-name-prefix \"com.apple.secd\") (global-name-prefix \"com.apple.securityd\")"
         " (global-name-prefix \"com.apple.cmio.\") (global-name-prefix \"com.apple.audio.\")"
         " (global-name-prefix \"com.apple.replayd.\") (global-name-prefix \"com.apple.pasteboard.\")"
         " (global-name-prefix \"com.apple.nsurlsessiond\") (global-name-prefix \"com.apple.accountsd\"))\n",
         socket, quote(program), quote(dir), data];
    NSRange framework = [program rangeOfString:@"/Python.framework/"];
    if (framework.location != NSNotFound) {
        NSString *bundle = [program substringToIndex:NSMaxRange(framework)-1];
        [p appendFormat:@"(allow process-exec* (subpath %@))\n", quote(bundle)];
    }
    if (root.length) {
        if (!root.isAbsolutePath || [root isEqual:@"/"] || [dir hasPrefix:[root stringByAppendingString:@"/"]]) return nil;
        [p appendFormat:@"(deny file-write* file-link (subpath %@))\n", quote(root)];
        [p appendFormat:@"(%@ file-read* (subpath %@))\n", grant.length ? @"allow" : @"deny", quote(root)];
    }
    // Grant only create on known project directories. Existing files can't
    // be opened for writing, moved, linked, truncated or removed.
    if ([grant isEqual:@"write"] && project.length) {
        if (!quote(project) || ![project.stringByDeletingLastPathComponent isEqual:root]) return nil;
        [p appendFormat:@"(allow file-write-create (require-all (subpath %@) (vnode-type REGULAR-FILE DIRECTORY)))\n", quote(project)];
        [p appendString:@"(deny file-write-create (regex #\"\\.session\\.json$\")"
                        " (regex #\"\\.partial$\") (regex #\"\\.pointer\\.jsonl$\")"
                        " (regex #\"/\\.isocast[^/]*$\"))\n"];
    }
    return p;
}

uint32_t iso_plugin_launch(const char *json, size_t len) {
    @autoreleasepool {
        NSDictionary *spec = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:json length:len] options:0 error:nil];
        NSString *dir = canonical(spec[@"dir"]);
        NSString *code = [dir stringByAppendingPathComponent:@"code"];
        NSString *data = [dir stringByAppendingPathComponent:@"data"];
        NSArray *cmd = spec[@"command"];
        NSString *program = cmd.firstObject;
        if (!cmd.count || !dir.isAbsolutePath) return 0;
        if (![program containsString:@"/"]) {
            for (NSString *base in @[@"/opt/homebrew/bin", @"/opt/homebrew/opt/python@3.13/libexec/bin", @"/usr/bin", @"/bin"]) {
                NSString *candidate = [base stringByAppendingPathComponent:program];
                if (!access(candidate.fileSystemRepresentation, X_OK)) { program = candidate; break; }
            }
        } else if (!program.isAbsolutePath) program = [code stringByAppendingPathComponent:program];
        program = canonical(program);
        if (!program.isAbsolutePath || access(program.fileSystemRepresentation, X_OK)) return 0;
        NSString *policy = sandbox(dir, program, canonical(spec[@"root"]),
                                   canonical(spec[@"project"]), spec[@"recordings"]);
        if (!policy) return 0;
        NSMutableArray *args = [NSMutableArray arrayWithObjects:@"/usr/bin/sandbox-exec", @"-p", policy, program, nil];
        [args addObjectsFromArray:[cmd subarrayWithRange:NSMakeRange(1, cmd.count-1)]];
        NSArray *env = @[@"PATH=/opt/homebrew/bin:/usr/bin:/bin", @"LANG=en_US.UTF-8",
            @"PYTHONDONTWRITEBYTECODE=1", @"PYTHONUNBUFFERED=1",
            [@"HOME=" stringByAppendingString:data], [@"TMPDIR=" stringByAppendingString:data],
            [@"ISOCAST_PLUGIN_ID=" stringByAppendingString:dir.lastPathComponent],
            [@"ISOCAST_PLUGIN_DIR=" stringByAppendingString:code],
            [@"ISOCAST_PLUGIN_DATA=" stringByAppendingString:data],
            [NSString stringWithFormat:@"ISOCAST_SOCKET=%@/socket", dir]];
        char *argv[70] = {0}, *envp[16] = {0};
        if (args.count >= 70) return 0;
        for (NSUInteger i = 0; i < args.count; ++i) argv[i] = (char *)[args[i] UTF8String];
        for (NSUInteger i = 0; i < env.count; ++i) envp[i] = (char *)[env[i] UTF8String];
        pid_t pid = 0;
        posix_spawnattr_t attr;
        posix_spawn_file_actions_t fa;
        posix_spawnattr_init(&attr);
        posix_spawn_file_actions_init(&fa);
        NSString *log = [dir stringByAppendingPathComponent:@"log"];
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations" // Deployment target predates POSIX addchdir.
        int rc = posix_spawnattr_setflags(&attr, POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETPGROUP) ||
            posix_spawnattr_setpgroup(&attr, 0) ||
            posix_spawn_file_actions_addchdir_np(&fa, code.fileSystemRepresentation) ||
            posix_spawn_file_actions_addopen(&fa, 0, "/dev/null", O_RDONLY, 0) ||
            posix_spawn_file_actions_addopen(&fa, 1, log.fileSystemRepresentation, O_WRONLY | O_CREAT | O_APPEND | O_NOFOLLOW, 0600) ||
            posix_spawn_file_actions_adddup2(&fa, 1, 2) ||
            posix_spawn(&pid, argv[0], &fa, &attr, argv, envp);
#pragma clang diagnostic pop
        posix_spawn_file_actions_destroy(&fa);
        posix_spawnattr_destroy(&attr);
        return rc ? 0 : (uint32_t)pid;
    }
}

void iso_plugin_stop(uint32_t child) {
    pid_t pid = (pid_t)child;
    if (pid <= 1) return;
    int status;
    // Always terminate the whole process group before reaping the leader,
    // even if the leader already exited and left background grandchildren.
    kill(-pid, SIGKILL);
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
}
