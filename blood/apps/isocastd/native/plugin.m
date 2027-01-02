// The registry and permission checks live in Blood. This file owns copies,
// leased process groups, bounded redacting log pipes and the macOS Seatbelt boundary.
#import <Foundation/Foundation.h>
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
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

// Non-reaping exit status for a child that has already exited (before
// iso_plugin_stop reaps it): 1..256 => exited with (code - 1),
// negative => killed by signal (-code), 0 => still running or unknown.
int32_t iso_plugin_exit(uint32_t child) {
    if (child <= 1) return 0;
    siginfo_t info = {0};
    int rc;
    do rc = waitid(P_PID, child, &info, WEXITED | WNOHANG | WNOWAIT);
    while (rc && errno == EINTR);
    if (rc || !info.si_pid) return 0;
    if (info.si_code == CLD_EXITED) return 1 + (info.si_status & 0xff);
    if (info.si_code == CLD_KILLED || info.si_code == CLD_DUMPED) {
        int sig = info.si_status;
        return -(sig > 0 ? sig : 1);
    }
    return 0;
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
    // For not-yet-created paths, resolve the nearest existing ancestor with
    // realpath so /tmp and /var keep their /private prefix for Seatbelt.
    if (s.isAbsolutePath) {
        NSMutableArray<NSString *> *tail = [NSMutableArray array];
        NSString *cur = s;
        for (int step = 0; step < 128 && cur.length > 0; step++) {
            NSString *leaf = cur.lastPathComponent;
            NSString *parent = cur.stringByDeletingLastPathComponent;
            if ([parent isEqual:cur]) break;
            if (leaf.length && ![leaf isEqual:@"/"]) [tail addObject:leaf];
            cur = parent;
            if (realpath(cur.fileSystemRepresentation, buf)) {
                NSString *out = [NSString stringWithUTF8String:buf];
                for (NSInteger i = (NSInteger)tail.count - 1; i >= 0; i--) {
                    out = [out stringByAppendingPathComponent:tail[(NSUInteger)i]];
                }
                return out;
            }
        }
    }
    return [s stringByResolvingSymlinksInPath];
}

static NSString *quote(NSString *s) {
    if (!s.length || [s rangeOfCharacterFromSet:NSCharacterSet.controlCharacterSet].length)
        return nil;
    s = [s stringByReplacingOccurrencesOfString:@"\\" withString:@"\\\\"];
    return [NSString stringWithFormat:@"\"%@\"", [s stringByReplacingOccurrencesOfString:@"\"" withString:@"\\\""]];
}

static bool path_is_inside(NSString *child, NSString *parent) {
    if ([child isEqual:parent]) return true;
    NSString *prefix = [parent hasSuffix:@"/"] ? parent : [parent stringByAppendingString:@"/"];
    return [child hasPrefix:prefix];
}

static NSString *resolve_python_program(void) {
    NSMutableArray<NSString *> *candidates = [NSMutableArray arrayWithObjects:
        @"/opt/homebrew/bin/python3",
        @"/opt/homebrew/opt/python@3.13/libexec/bin/python3",
        @"/Library/Developer/CommandLineTools/usr/bin/python3",
        nil];
    NSString *dev = canonical(@"/var/db/xcode_select_link");
    if (dev.isAbsolutePath && dev.length > 1) {
        [candidates addObject:[dev stringByAppendingPathComponent:@"usr/bin/python3"]];
    }
    [candidates addObject:@"/usr/bin/python3"];
    for (NSString *cand in candidates) {
        if (!access(cand.fileSystemRepresentation, X_OK)) {
            NSString *resolved = canonical(cand);
            if (resolved.isAbsolutePath && !access(resolved.fileSystemRepresentation, X_OK)) {
                return resolved;
            }
        }
    }
    return nil;
}

#include <pwd.h>

// Mark spawned plugin processes as responsible for themselves so macOS TCC
// privacy checks evaluate the plugin rather than inheriting isocastd's grants.
extern int responsibility_spawnattrs_setdisclaim(posix_spawnattr_t *attrs, int disclaim) __attribute__((weak_import));

// Mach services a plugin may never look up (matching 0.0.19's DENIED_SERVICES
// and DENIED_SERVICE_PREFIXES): TCC, WindowServer, ReplayKit/screen capture,
// Launch Services, Apple Events, pasteboard, keychain, accounts, audio, camera,
// location and contacts.
static const char *const kDeniedServices[] = {
    "com.apple.tccd",
    "com.apple.tccd.system",
    "com.apple.windowserver.active",
    "com.apple.replayd",
    "com.apple.coreservices.launchservicesd",
    "com.apple.lsd.mapdb",
    "com.apple.lsd.modifydb",
    "com.apple.lsd.open",
    "com.apple.lsd.openurl",
    "com.apple.coreservices.appleevents",
    "com.apple.pasteboard.1",
    "com.apple.SecurityServer",
    "com.apple.secd",
    "com.apple.securityd",
    "com.apple.nsurlsessiond",
    "com.apple.accountsd.accountmanager",
    "com.apple.audio.audiohald",
    "com.apple.audio.coreaudiod",
    "com.apple.cmio.registerassistantservice",
    "com.apple.cmio.AppleCameraAssistant",
    "com.apple.cmio.VDCAssistant",
    "com.apple.cmio.IIDCVideoAssistant",
    "com.apple.cmio.AVCAssistant",
    "com.apple.applecamerad",
    "com.apple.locationd.registration",
    "com.apple.contactsd.persistence",
};

static const char *const kDeniedServicePrefixes[] = {
    "com.apple.secd.",
    "com.apple.securityd.",
    "com.apple.nsurlsessiond.",
    "com.apple.cmio.",
    "com.apple.replayd.",
    "com.apple.accountsd.",
    "com.apple.audio.",
    "com.apple.pasteboard.",
};

static NSString *passwd_home(void) {
    uid_t uid = geteuid();
    long hint = sysconf(_SC_GETPW_R_SIZE_MAX);
    size_t cap = (hint > 0 && hint <= 65536) ? (size_t)hint : 4096;
    if (cap < 1024) cap = 1024;
    while (cap <= 65536) {
        char *buf = malloc(cap);
        if (!buf) return @"";
        struct passwd pwd;
        struct passwd *res = NULL;
        int rc = getpwuid_r(uid, &pwd, buf, cap, &res);
        if (rc == ERANGE && cap < 65536) {
            free(buf);
            cap *= 2;
            if (cap > 65536) cap = 65536;
            continue;
        }
        NSString *out = @"";
        if (rc == 0 && res && res->pw_dir && res->pw_dir[0] == '/') {
            NSString *raw = [NSString stringWithUTF8String:res->pw_dir];
            if (raw.isAbsolutePath) out = canonical(raw);
        }
        free(buf);
        return out;
    }
    return @"";
}

uint64_t iso_account_home(uint8_t *out, size_t cap) {
    @autoreleasepool {
        NSString *home = passwd_home();
        NSData *bytes = [home dataUsingEncoding:NSUTF8StringEncoding];
        if (!bytes.length || bytes.length > cap) return 0;
        memcpy(out, bytes.bytes, bytes.length);
        return bytes.length;
    }
}

static bool is_exact_canonical_no_symlink(NSString *raw, bool allow_file) {
    if (!raw.isAbsolutePath || [raw isEqual:@"/"]) return false;
    const char *fs = raw.fileSystemRepresentation;
    if (!fs) return false;
    int flags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW_ANY | O_NONBLOCK | (allow_file ? 0 : O_DIRECTORY);
    int fd = open(fs, flags);
    if (fd < 0) return false;
    struct stat st;
    bool ok = (fstat(fd, &st) == 0) && (allow_file ? (S_ISDIR(st.st_mode) || S_ISREG(st.st_mode)) : S_ISDIR(st.st_mode));
    close(fd);
    if (!ok) return false;
    char buf[PATH_MAX];
    if (!realpath(fs, buf)) return false;
    return strcmp(fs, buf) == 0;
}

static bool path_under_any(NSString *path, NSArray<NSString *> *roots) {
    for (NSString *root in roots) {
        if (root.length && path_is_inside(path, root)) return true;
    }
    return false;
}

static void add_metadata_ancestors(NSMutableArray<NSString *> *out, NSString *path, NSArray<NSString *> *deniedRoots) {
    if (!path.isAbsolutePath) return;
    NSString *cur = path.stringByDeletingLastPathComponent;
    while (cur.length > 1) {
        if (path_under_any(cur, deniedRoots) && ![out containsObject:cur]) {
            [out addObject:cur];
        }
        NSString *parent = cur.stringByDeletingLastPathComponent;
        if ([parent isEqual:cur]) break;
        cur = parent;
    }
}

static void add_home_credentials(NSMutableArray<NSString *> *out, NSString *home) {
    if (!home.isAbsolutePath || [home isEqual:@"/"]) return;
    for (NSString *sub in @[@"Library/Keychains", @".ssh", @".gnupg", @".aws", @".netrc", @".config/gh"]) {
        NSString *c = canonical([home stringByAppendingPathComponent:sub]);
        if (c.isAbsolutePath && ![c isEqual:@"/"] && ![out containsObject:c]) {
            [out addObject:c];
        }
    }
}

static NSString *sandbox(NSString *dir, NSString *code, NSString *program, NSArray<NSString *> *roots,
                         NSString *project, NSString *grant, bool network,
                         NSArray<NSString *> *files, NSArray<NSString *> *protectedIn) {
    NSString *dataPath = [dir stringByAppendingPathComponent:@"data"];
    NSString *socketPath = [dir stringByAppendingPathComponent:@"socket"];
    NSString *defaultCode = [dir stringByAppendingPathComponent:@"code"];
    bool linked_code = code.length > 0 && ![code isEqual:defaultCode] && !path_is_inside(code, dir);
    NSString *data = quote(dataPath);
    NSString *socket = quote(socketPath);
    NSString *qdir = quote(dir);
    NSString *qcode = quote(code.length ? code : defaultCode);
    NSString *qprog = quote(program);
    if (!data || !socket || !qdir || !qcode || !qprog) return nil;

    // Collect denied user/volume roots: both effective HOME and passwd home,
    // plus /Volumes and /Users/Shared, so even file-read-metadata (stat) is
    // denied for unrelated paths there.
    NSMutableArray<NSString *> *deniedRoots = [NSMutableArray arrayWithObjects:@"/Volumes", @"/Users/Shared", nil];
    const char *rawEnvHome = getenv("HOME");
    if (rawEnvHome && rawEnvHome[0] == '/') {
        NSString *envHome = canonical([NSString stringWithUTF8String:rawEnvHome]);
        if (envHome.isAbsolutePath && ![envHome isEqual:@"/"] && ![deniedRoots containsObject:envHome]) {
            [deniedRoots addObject:envHome];
        }
    }
    NSString *pwHome = passwd_home();
    if (pwHome.isAbsolutePath && ![pwHome isEqual:@"/"] && ![deniedRoots containsObject:pwHome]) {
        [deniedRoots addObject:pwHome];
    }

    NSMutableArray<NSString *> *protectedPaths = [NSMutableArray array];
    for (NSString *pr in protectedIn) {
        if (!pr.isAbsolutePath || [pr isEqual:@"/"]) return nil;
        if (![protectedPaths containsObject:pr]) [protectedPaths addObject:pr];
    }
    if (rawEnvHome && rawEnvHome[0] == '/') {
        add_home_credentials(protectedPaths, canonical([NSString stringWithUTF8String:rawEnvHome]));
    }
    add_home_credentials(protectedPaths, pwHome);

    // Strict read allowlist + deny process-fork for single-process plugins.
    // Granted files are read-only and emitted BEFORE protected-path and
    // recording-root denials (SBPL last-matching-rule-wins), which in turn
    // precede the plugin's own dir/code/data/socket allows.
    NSMutableString *p = [NSMutableString stringWithFormat:
        @"(version 1)\n(allow default)\n"
         "(deny process-fork)\n"
         "(deny network*)\n"
         "(allow network-bind network-inbound (local ip \"localhost:*\"))\n"
         "(allow network-outbound (literal %@))\n",
         socket];
    if (network) {
        [p appendString:
            @"(allow network-outbound (remote ip))\n"
             "(allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n"];
    }
    [p appendFormat:
        @"(deny process-exec*)\n(allow process-exec* (literal %@))\n"
         "(deny file-read*)\n"
         "(allow file-read-metadata)\n",
         qprog];

    // Deny all reads (including metadata/stat) under user home, /Volumes and /Users/Shared.
    for (NSString *dr in deniedRoots) {
        NSString *qdr = quote(dr);
        if (!qdr) return nil;
        [p appendFormat:@"(deny file-read* file-read-metadata (subpath %@))\n", qdr];
    }

    [p appendFormat:
        @"(allow file-read* (literal \"/\") (literal %@)"
         " (subpath \"/System\") (subpath \"/usr/lib\") (subpath \"/usr/share\")"
         " (subpath \"/dev\") (subpath \"/Library/Apple\")"
         " (literal \"/private/etc/localtime\") (literal \"/private/etc/hosts\")"
         " (literal \"/private/etc/resolv.conf\") (literal \"/private/var/run/resolv.conf\")"
         " (literal \"/private/etc/services\") (literal \"/private/etc/protocols\")"
         " (subpath \"/private/var/db/timezone\") (subpath \"/private/var/db/dyld\"))\n"
         "(deny file-write* file-link)\n",
         qprog];
    if (network) {
        [p appendString:
            @"(allow file-read* (literal \"/private/etc/ssl/cert.pem\")"
             " (subpath \"/opt/homebrew/etc/ca-certificates\")"
             " (literal \"/opt/homebrew/etc/openssl@3/cert.pem\"))\n"];
    }

    for (NSString *fw in @[@"/Python.framework/", @"/Python3.framework/"]) {
        NSRange r = [program rangeOfString:fw];
        if (r.location != NSNotFound) {
            NSString *bundle = [program substringToIndex:NSMaxRange(r) - 1];
            NSString *qb = quote(bundle);
            if (!qb) return nil;
            [p appendFormat:@"(allow file-read* (subpath %@))\n(allow process-exec* (subpath %@))\n", qb, qb];
        }
    }
    if ([program hasPrefix:@"/opt/homebrew/"]) {
        [p appendString:@"(allow file-read* (subpath \"/opt/homebrew/Cellar\") (subpath \"/opt/homebrew/opt\")"
                         " (subpath \"/opt/homebrew/lib\") (subpath \"/opt/homebrew/Frameworks\")"
                         " (subpath \"/opt/homebrew/bin\"))\n"];
    } else if ([program hasPrefix:@"/Library/Developer/CommandLineTools/"]) {
        [p appendString:@"(allow file-read* (subpath \"/Library/Developer/CommandLineTools/Library/Frameworks\")"
                         " (subpath \"/Library/Developer/CommandLineTools/usr\"))\n"];
    }

    bool granted_recordings = [grant isEqual:@"read"] || [grant isEqual:@"write"];

    // Granted permissions.files are strictly read-only and never bypass
    // protected engine/credential paths or ungranted recording roots below.
    NSMutableArray<NSString *> *allowed_files = [NSMutableArray array];
    for (NSString *f in files) {
        if (!f.isAbsolutePath || [f isEqual:@"/"]) return nil;
        if (path_under_any(f, protectedPaths)) continue;
        if (!granted_recordings && path_under_any(f, roots)) continue;
        NSString *qf = quote(f);
        if (!qf) return nil;
        [p appendFormat:@"(allow file-read* file-read-metadata (subpath %@))\n", qf];
        [allowed_files addObject:f];
    }

    // Engine state, sibling plugins and user credential directories stay
    // unreadable and unwritable even under a broader permissions.files grant.
    NSMutableArray<NSString *> *nested_protected = [NSMutableArray array];
    for (NSString *pr in protectedPaths) {
        NSString *qp = quote(pr);
        if (!qp) return nil;
        bool contains_own = path_is_inside(dir, pr) || (linked_code && path_is_inside(code, pr));
        bool inside_own = !contains_own && (path_is_inside(pr, dir) || (linked_code && path_is_inside(pr, code)));
        if (inside_own) {
            if (![nested_protected containsObject:qp]) [nested_protected addObject:qp];
            continue;
        }
        [p appendFormat:@"(deny file-read* file-read-metadata file-write* file-link (subpath %@))\n", qp];
    }

    NSMutableArray<NSString *> *nested_roots = [NSMutableArray array];
    NSMutableArray<NSString *> *granted_root_paths = [NSMutableArray array];
    for (NSString *root in roots) {
        if (!root.isAbsolutePath || [root isEqual:@"/"]) return nil;
        NSString *qr = quote(root);
        if (!qr) return nil;
        bool contains_plugin = path_is_inside(dir, root) || (linked_code && path_is_inside(code, root));
        bool strictly_inside_plugin = !contains_plugin && (path_is_inside(root, dir) || (linked_code && path_is_inside(root, code)));
        if (strictly_inside_plugin) {
            [nested_roots addObject:qr];
            continue;
        }
        [p appendFormat:@"(deny file-write* file-link (subpath %@))\n", qr];
        // Never emit a read allow for a recording root containing the plugin
        // folder or sitting inside a protected engine/credential path (e.g. <book>/keys).
        bool in_protected = path_under_any(root, protectedPaths);
        bool allow_read = granted_recordings && !contains_plugin && !in_protected;
        [p appendFormat:@"(%@ file-read* file-read-metadata (subpath %@))\n", allow_read ? @"allow" : @"deny", qr];
        if (allow_read) {
            [granted_root_paths addObject:root];
            for (NSString *pr in protectedPaths) {
                bool contains_own = path_is_inside(dir, pr) || (linked_code && path_is_inside(code, pr));
                if (!contains_own && path_is_inside(pr, root)) {
                    NSString *qp = quote(pr);
                    if (!qp) return nil;
                    if (![nested_protected containsObject:qp]) [nested_protected addObject:qp];
                }
            }
        }
    }

    // Allow file-read-metadata only on literal ancestor directories needed to
    // resolve the plugin's own folder, linked code, program, socket, granted
    // files and granted recordings.
    NSMutableArray<NSString *> *metaDenied = [deniedRoots mutableCopy];
    for (NSString *pr in protectedPaths) {
        if (![metaDenied containsObject:pr]) [metaDenied addObject:pr];
    }
    NSMutableArray<NSString *> *ancestors = [NSMutableArray array];
    add_metadata_ancestors(ancestors, dir, metaDenied);
    if (linked_code) add_metadata_ancestors(ancestors, code, metaDenied);
    add_metadata_ancestors(ancestors, program, metaDenied);
    add_metadata_ancestors(ancestors, socketPath, metaDenied);
    for (NSString *af in allowed_files) {
        add_metadata_ancestors(ancestors, af, metaDenied);
    }
    for (NSString *gr in granted_root_paths) {
        add_metadata_ancestors(ancestors, gr, metaDenied);
    }
    if (path_under_any(socketPath, metaDenied) && ![ancestors containsObject:socketPath]) {
        [ancestors addObject:socketPath];
    }
    if (ancestors.count > 0) {
        [p appendString:@"(allow file-read-metadata"];
        for (NSString *anc in ancestors) {
            NSString *qa = quote(anc);
            if (!qa) return nil;
            [p appendFormat:@" (literal %@)", qa];
        }
        [p appendString:@")\n"];
    }

    // Plugin's own code/data/socket rules come AFTER enclosing protected-path
    // and recording-root denies (SBPL last-matching-rule-wins), while
    // protecting data/ itself from unlink/rename.
    [p appendFormat:@"(allow file-read* file-read-metadata (subpath %@) (literal %@))\n", qdir, qprog];
    if (linked_code) {
        [p appendFormat:@"(allow file-read* file-read-metadata (subpath %@))\n", qcode];
    }
    [p appendFormat:@"(allow file-write* (subpath %@) (literal \"/dev/null\") (literal \"/dev/dtracehelper\"))\n", data];
    [p appendFormat:@"(deny file-write-unlink (literal %@))\n", data];

    for (NSString *qr in nested_roots) {
        [p appendFormat:@"(deny file-write* file-link (subpath %@))\n", qr];
        if (!granted_recordings) [p appendFormat:@"(deny file-read* file-read-metadata (subpath %@))\n", qr];
    }
    for (NSString *qp in nested_protected) {
        [p appendFormat:@"(deny file-read* file-read-metadata file-write* file-link (subpath %@))\n", qp];
    }

    // Grant only create on known project directories. Existing files can't
    // be opened for writing, moved, linked, truncated or removed.
    if ([grant isEqual:@"write"] && project.length) {
        NSString *qproj = quote(project);
        NSString *parent = project.stringByDeletingLastPathComponent;
        if (!qproj || ![roots containsObject:parent]) return nil;
        bool overlaps_code = linked_code && (path_is_inside(code, project) || path_is_inside(project, code));
        bool overlaps_protected = path_under_any(project, protectedPaths);
        if (!overlaps_protected) {
            for (NSString *pr in protectedPaths) {
                if (path_is_inside(pr, project)) { overlaps_protected = true; break; }
            }
        }
        if (!path_is_inside(dir, project) && !path_is_inside(project, dir) && !overlaps_code && !overlaps_protected) {
            [p appendFormat:@"(allow file-write-create (require-all (subpath %@) (vnode-type REGULAR-FILE DIRECTORY)))\n", qproj];
            [p appendString:@"(deny file-write-create (regex #\"\\.session\\.json$\")"
                            " (regex #\"\\.partial$\") (regex #\"\\.pointer\\.jsonl$\")"
                            " (regex #\"/\\.isocast[^/]*$\"))\n"];
        }
    }

    [p appendString:
        @"(deny device-camera device-microphone)\n"
         "(deny mach-lookup"];
    for (size_t i = 0; i < sizeof(kDeniedServices) / sizeof(kDeniedServices[0]); i++) {
        [p appendFormat:@" (global-name \"%s\")", kDeniedServices[i]];
    }
    for (size_t i = 0; i < sizeof(kDeniedServicePrefixes) / sizeof(kDeniedServicePrefixes[0]); i++) {
        [p appendFormat:@" (global-name-prefix \"%s\")", kDeniedServicePrefixes[i]];
    }
    [p appendString:
        @")\n"
         "(deny user-preference-write)\n"
         "(deny job-creation lsopen appleevent-send authorization-right-obtain distributed-notification-post)\n"
         "(deny signal (target others))\n"
         "(deny process-info* (target others))\n"];
    return p;
}
// --- Bounded, redacting, rotating plugin stdout/stderr pipe drain (F20) ---

enum {
    PLUGIN_LOG_MAX_BYTES = 1u << 20,      // 1 MiB per file (log + log.previous <= 2 MiB)
    PLUGIN_LINE_CAP = 16384,              // 16 KiB max single line
    PLUGIN_RATE_BURST = 1280u << 10,      // 1.25 MiB burst so rotation & rate-limit both engage
    PLUGIN_RATE_BPS = 256u << 10,         // 256 KiB/s sustained ceiling
    PLUGIN_POST_STOP_CAP = 262144u,       // 256 KiB max drain after stop signal
    PLUGIN_POST_STOP_NS = 100000000u,     // 100 ms max drain deadline after stop signal
    PLUGIN_MAX_SEEDS = 32,
    PLUGIN_DRAIN_SLOTS = 128
};

typedef struct {
    int pipe_rd;
    int dirfd;
    char *seeds[PLUGIN_MAX_SEEDS];
    size_t seed_lens[PLUGIN_MAX_SEEDS];
    size_t seed_count;
    bool in_pem;
    int slot;
    _Atomic bool *stop;
} LogDrainCtx;

typedef struct {
    pid_t pid;
    pthread_t tid;
    bool active;
    bool finished;
    _Atomic bool stop;
} DrainSlot;

static pthread_mutex_t g_drain_mu = PTHREAD_MUTEX_INITIALIZER;
static DrainSlot g_drains[PLUGIN_DRAIN_SLOTS];

static void zeroize_mem(void *p, size_t n) {
    volatile uint8_t *b = (volatile uint8_t *)p;
    while (n--) *b++ = 0;
}

static uint64_t mono_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ull + (uint64_t)ts.tv_nsec;
}

static bool ascii_eq_ci(const char *s, size_t n, const char *lit) {
    size_t m = strlen(lit);
    if (n != m) return false;
    for (size_t i = 0; i < n; ++i) {
        if (tolower((unsigned char)s[i]) != lit[i]) return false;
    }
    return true;
}

static bool is_sensitive_field(const char *key, size_t n) {
    if (!n || n > 128) return false;
    static const char *const exact_keys[] = {
        "apikey", "accesstoken", "refreshtoken", "clientsecret", "streamkey",
        "privatekey", "authtoken", "sessiontoken", "bearertoken", "oauthtoken",
        "crashreporterkey", "ice-pwd", "ice_pwd", "auth", "sig", "signature", "oauth"
    };
    for (size_t i = 0; i < sizeof(exact_keys) / sizeof(exact_keys[0]); ++i) {
        if (ascii_eq_ci(key, n, exact_keys[i])) return true;
    }
    size_t start = 0;
    for (size_t i = 0; i < n; ++i) {
        if (key[i] == '_' || key[i] == '-' || key[i] == '.') start = i + 1;
    }
    const char *tail = key + start;
    size_t tn = n - start;
    static const char *const suffix_keys[] = {
        "key", "sdp", "token", "password", "passwd", "passphrase", "secret",
        "authorization", "cookie", "credential", "streamid"
    };
    for (size_t i = 0; i < sizeof(suffix_keys) / sizeof(suffix_keys[0]); ++i) {
        if (ascii_eq_ci(tail, tn, suffix_keys[i])) return true;
    }
    return false;
}

static bool is_stop(unsigned char b) {
    return b <= 32 || b == '"' || b == '\'' || b == '<' || b == '>' || b == ',' || b == '}';
}

static void mark_span(uint8_t *marks, size_t start, size_t end, uint8_t tag) {
    for (size_t i = start; i < end; ++i) marks[i] = tag;
}

static size_t scan_url_marks(uint8_t *marks, const char *s, size_t len, size_t start, bool stream) {
    size_t i = start, creds = start;
    while (i < len) {
        unsigned char b = (unsigned char)s[i];
        if (is_stop(b) || b == '/' || b == '?' || b == '#') break;
        if (b == '@') creds = i;
        i++;
    }
    mark_span(marks, start, creds, 1);
    if (!stream || i == len || s[i] != '/') return i;
    i++;
    size_t path = i, key = i;
    while (i < len) {
        unsigned char b = (unsigned char)s[i];
        if (is_stop(b) || b == '?' || b == '#') break;
        if (b == '/' && key == path) key = i + 1;
        i++;
    }
    if (key == path && (ascii_eq_ci(s + path, i - path, "live") || ascii_eq_ci(s + path, i - path, "app")))
        return i;
    mark_span(marks, key, i, 1);
    return i;
}

// Search the entire line for PEM boundary armor so prefixed log lines (e.g.
// timestamps containing hyphens) are caught and their full body suppressed.
static bool has_pem_marker(const char *s, size_t len, bool is_end) {
    if (len < 16) return false;
    for (size_t off = 0; off + 16 <= len; ++off) {
        if (s[off] != '-' || memcmp(s + off, "-----", 5) != 0) continue;
        const char *p = s + off + 5;
        size_t rem = len - off - 5;
        if (is_end) {
            if (rem < 12 || memcmp(p, "END ", 4) != 0) continue;
        } else {
            if (rem < 14 || memcmp(p, "BEG", 3) != 0 || memcmp(p + 3, "IN ", 3) != 0) continue;
        }
        for (size_t i = 0; i + 8 <= rem; ++i) {
            if (memcmp(p + i, "KEY-----", 8) == 0) return true;
        }
    }
    return false;
}

static size_t scrub_plugin_line(LogDrainCtx *ctx, const char *in, size_t len, char *out, size_t cap) {
    if (ctx->in_pem) {
        if (has_pem_marker(in, len, true)) ctx->in_pem = false;
        const char *m = "[redacted]";
        size_t ml = strlen(m);
        if (ml > cap) ml = cap;
        memcpy(out, m, ml);
        return ml;
    }
    if (has_pem_marker(in, len, false)) {
        if (!has_pem_marker(in, len, true)) ctx->in_pem = true;
        const char *m = "[redacted]";
        size_t ml = strlen(m);
        if (ml > cap) ml = cap;
        memcpy(out, m, ml);
        return ml;
    }

    uint8_t marks[PLUGIN_LINE_CAP];
    if (len > PLUGIN_LINE_CAP) len = PLUGIN_LINE_CAP;
    memset(marks, 0, len);

    // 1. Exact matches for registered secrets.
    for (size_t k = 0; k < ctx->seed_count; ++k) {
        const char *needle = ctx->seeds[k];
        size_t nl = ctx->seed_lens[k];
        if (nl < 4 || nl > len) continue;
        for (size_t i = 0; i + nl <= len; ++i) {
            if (memcmp(in + i, needle, nl) == 0) {
                mark_span(marks, i, i + nl, 1);
            }
        }
    }

    // 2. Pattern scrubber matching redact/scrub.blood.
    size_t i = 0;
    while (i < len) {
        size_t first = i;
        while (i < len) {
            unsigned char b = (unsigned char)in[i];
            if (!isalnum(b) && b != '_' && b != '-' && b != '.') break;
            i++;
        }
        if (first == i) { i++; continue; }
        size_t tok_len = i - first;
        if (tok_len >= 16 && memcmp(in + first, "live_", 5) == 0) {
            mark_span(marks, first, i, 1);
            continue;
        }
        if (tok_len > 128) continue;
        if (i + 3 <= len && memcmp(in + i, "://", 3) == 0) {
            if (ascii_eq_ci(in + first, tok_len, "rtmp") || ascii_eq_ci(in + first, tok_len, "rtmps")) {
                i = scan_url_marks(marks, in, len, i + 3, true);
                continue;
            }
            if (ascii_eq_ci(in + first, tok_len, "rtsp") || ascii_eq_ci(in + first, tok_len, "rtsps") ||
                ascii_eq_ci(in + first, tok_len, "srt") || ascii_eq_ci(in + first, tok_len, "http") ||
                ascii_eq_ci(in + first, tok_len, "https")) {
                i = scan_url_marks(marks, in, len, i + 3, false);
                continue;
            }
        }
        bool bearer = ascii_eq_ci(in + first, tok_len, "bearer");
        bool image = tok_len > 7 && ascii_eq_ci(in + i - 7, 7, "_base64");
        if (!bearer && !image && !is_sensitive_field(in + first, tok_len)) continue;
        size_t j = i;
        if (bearer) {
            while (j < len && (in[j] == ' ' || in[j] == '\t')) j++;
            if (j == i) continue;
        } else {
            if (j < len && (in[j] == '"' || in[j] == '\'')) j++;
            while (j < len && (in[j] == ' ' || in[j] == '\t')) j++;
            if (j == len || (in[j] != '=' && in[j] != ':')) continue;
            if (ascii_eq_ci(in + first, tok_len, "key") && in[j] == ':') continue;
            j++;
            while (j < len && (in[j] == ' ' || in[j] == '\t')) j++;
        }
        if (j == len) continue;
        bool quoted = (in[j] == '"' || in[j] == '\'');
        char qch = in[j];
        if (quoted) j++;
        size_t val_start = j;
        bool hdr = ascii_eq_ci(in + first, tok_len, "authorization") || ascii_eq_ci(in + first, tok_len, "cookie");
        bool streamid = ascii_eq_ci(in + first, tok_len, "streamid");
        while (j < len) {
            unsigned char b = (unsigned char)in[j];
            if (quoted) {
                if ((char)b == qch) break;
                if (b == '\\' && j + 1 < len) j++;
            } else if (b == '&' || b == '\n' || b == '\r' || b == '"' || b == '\'' ||
                       (!hdr && (is_stop(b) || ((b == ';' || b == '#') && !streamid)))) {
                break;
            }
            j++;
        }
        mark_span(marks, val_start, j, image ? 2 : 1);
        i = j;
    }

    // 3. Materialize scrubbed bytes.
    size_t w = 0;
    size_t k = 0;
    while (k < len && w < cap) {
        if (marks[k] == 0) {
            out[w++] = in[k++];
        } else {
            uint8_t tag = marks[k];
            while (k < len && marks[k] == tag) k++;
            const char *rep = tag == 2 ? "[image omitted]" : "[redacted]";
            size_t rl = strlen(rep);
            if (rl > cap - w) rl = cap - w;
            memcpy(out + w, rep, rl);
            w += rl;
        }
    }
    return w;
}

static int open_log_fd(int dirfd, uint64_t *size_out, bool truncate_new) {
    int flags = O_WRONLY | O_CREAT | (truncate_new ? O_TRUNC : O_APPEND) | O_NOFOLLOW | O_CLOEXEC;
    int fd = openat(dirfd, "log", flags, 0600);
    if (fd < 0) return -1;
    struct stat st;
    if (fstat(fd, &st) != 0 || !S_ISREG(st.st_mode)) {
        close(fd);
        return -1;
    }
    *size_out = (uint64_t)st.st_size;
    return fd;
}

static bool write_all_fd(int fd, const char *buf, size_t n) {
    size_t off = 0;
    while (off < n) {
        ssize_t w = write(fd, buf + off, n - off);
        if (w < 0 && errno == EINTR) continue;
        if (w <= 0) return false;
        off += (size_t)w;
    }
    return true;
}

static void append_rotated(int dirfd, int *log_fd, uint64_t *cur_size, const char *buf, size_t n) {
    if (!n) return;
    if (*log_fd < 0) *log_fd = open_log_fd(dirfd, cur_size, false);
    if (*log_fd < 0) return;
    if (*cur_size > 0 && *cur_size + n > PLUGIN_LOG_MAX_BYTES) {
        close(*log_fd);
        *log_fd = -1;
        (void)unlinkat(dirfd, "log.previous", 0);
        (void)renameat(dirfd, "log", dirfd, "log.previous");
        *log_fd = open_log_fd(dirfd, cur_size, true);
        if (*log_fd < 0) return;
    }
    if (write_all_fd(*log_fd, buf, n)) {
        *cur_size += n;
    } else {
        close(*log_fd);
        *log_fd = -1;
    }
}

typedef struct {
    int log_fd;
    uint64_t cur_size;
    char line[PLUGIN_LINE_CAP];
    size_t line_len;
    bool oversized;
    uint64_t oversized_bytes;
    double tokens;
    uint64_t last_ns;
    uint64_t dropped_lines;
    uint64_t dropped_bytes;
    char scrubbed[PLUGIN_LINE_CAP + 64];
} DrainState;

static void flush_drain_line(LogDrainCtx *ctx, DrainState *st) {
    uint64_t now = mono_ns();
    if (now > st->last_ns) {
        double dt = (double)(now - st->last_ns) / 1e9;
        st->tokens += dt * (double)PLUGIN_RATE_BPS;
        if (st->tokens > (double)PLUGIN_RATE_BURST) st->tokens = (double)PLUGIN_RATE_BURST;
        st->last_ns = now;
    }
    size_t raw_len = st->oversized ? (size_t)st->oversized_bytes : st->line_len;
    size_t out_len = 0;
    if (st->oversized) {
        st->dropped_lines++;
        st->dropped_bytes += st->oversized_bytes;
        const char *msg = "[plugin line omitted: exceeds 16 KiB]\n";
        out_len = strlen(msg);
        memcpy(st->scrubbed, msg, out_len);
    } else {
        if (st->line_len > 0 && st->line[st->line_len - 1] == '\r') st->line_len--;
        out_len = scrub_plugin_line(ctx, st->line, st->line_len, st->scrubbed, PLUGIN_LINE_CAP);
        st->scrubbed[out_len++] = '\n';
    }
    st->line_len = 0;
    st->oversized = false;
    st->oversized_bytes = 0;

    if (st->tokens < (double)out_len) {
        st->dropped_lines++;
        st->dropped_bytes += (uint64_t)raw_len + 1;
        return;
    }
    if (st->dropped_lines > 0) {
        char note[160];
        int nl = snprintf(note, sizeof(note),
            "[plugin log: dropped %llu lines (%llu bytes) due to rate limit]\n",
            (unsigned long long)st->dropped_lines, (unsigned long long)st->dropped_bytes);
        if (nl > 0) append_rotated(ctx->dirfd, &st->log_fd, &st->cur_size, note, (size_t)nl);
        st->dropped_lines = 0;
        st->dropped_bytes = 0;
    }
    st->tokens -= (double)out_len;
    append_rotated(ctx->dirfd, &st->log_fd, &st->cur_size, st->scrubbed, out_len);
}

static void feed_drain_bytes(LogDrainCtx *ctx, DrainState *st, const char *buf, size_t n) {
    for (size_t pos = 0; pos < n; ++pos) {
        char c = buf[pos];
        if (c == '\n') {
            flush_drain_line(ctx, st);
        } else if (st->oversized) {
            st->oversized_bytes++;
        } else if (st->line_len < PLUGIN_LINE_CAP) {
            st->line[st->line_len++] = c;
        } else {
            st->oversized = true;
            st->oversized_bytes = st->line_len + 1;
            st->line_len = 0;
        }
    }
}

static void *plugin_log_drain(void *arg) {
    LogDrainCtx *ctx = (LogDrainCtx *)arg;
    DrainState *st = calloc(1, sizeof(DrainState));
    if (!st) {
        close(ctx->dirfd);
        close(ctx->pipe_rd);
        for (size_t k = 0; k < ctx->seed_count; ++k) {
            if (ctx->seeds[k]) {
                zeroize_mem(ctx->seeds[k], ctx->seed_lens[k]);
                free(ctx->seeds[k]);
            }
        }
        int slot = ctx->slot;
        free(ctx);
        pthread_mutex_lock(&g_drain_mu);
        if (slot >= 0 && slot < PLUGIN_DRAIN_SLOTS) g_drains[slot].finished = true;
        pthread_mutex_unlock(&g_drain_mu);
        return NULL;
    }
    st->log_fd = -1;
    st->tokens = (double)PLUGIN_RATE_BURST;
    st->last_ns = mono_ns();

    char rbuf[4096];
    bool stopping = false;
    uint64_t stop_deadline = 0;
    size_t post_stop_bytes = 0;

    for (;;) {
        if (!stopping && atomic_load_explicit(ctx->stop, memory_order_acquire)) {
            stopping = true;
            stop_deadline = mono_ns() + PLUGIN_POST_STOP_NS;
        }
        if (stopping) {
            // Drain already-buffered bytes up to a fixed cap and deadline so an
            // escaped/passed stdout FD can never hang iso_plugin_stop.
            while (post_stop_bytes < PLUGIN_POST_STOP_CAP && mono_ns() < stop_deadline) {
                size_t want = sizeof(rbuf);
                if (want > PLUGIN_POST_STOP_CAP - post_stop_bytes)
                    want = PLUGIN_POST_STOP_CAP - post_stop_bytes;
                ssize_t n = read(ctx->pipe_rd, rbuf, want);
                if (n < 0 && errno == EINTR) continue;
                if (n <= 0) break;
                post_stop_bytes += (size_t)n;
                feed_drain_bytes(ctx, st, rbuf, (size_t)n);
            }
            break;
        }

        struct pollfd pfd = { .fd = ctx->pipe_rd, .events = POLLIN };
        int prc = poll(&pfd, 1, 50);
        if (prc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (prc == 0) continue;

        bool hit_eof = false;
        for (;;) {
            ssize_t n = read(ctx->pipe_rd, rbuf, sizeof(rbuf));
            if (n < 0 && errno == EINTR) continue;
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) break;
            if (n <= 0) { hit_eof = true; break; }
            feed_drain_bytes(ctx, st, rbuf, (size_t)n);
            if (atomic_load_explicit(ctx->stop, memory_order_acquire)) break;
        }
        if (hit_eof || (pfd.revents & (POLLERR | POLLNVAL))) break;
        if ((pfd.revents & POLLHUP) && !atomic_load_explicit(ctx->stop, memory_order_acquire)) {
            // Re-check once for EOF after draining all buffered bytes.
            ssize_t n = read(ctx->pipe_rd, rbuf, sizeof(rbuf));
            if (n > 0) feed_drain_bytes(ctx, st, rbuf, (size_t)n);
            else if (n == 0) break;
        }
    }

    if (st->oversized || st->line_len > 0) flush_drain_line(ctx, st);
    if (st->dropped_lines > 0) {
        char note[160];
        int nl = snprintf(note, sizeof(note),
            "[plugin log: dropped %llu lines (%llu bytes) due to rate limit]\n",
            (unsigned long long)st->dropped_lines, (unsigned long long)st->dropped_bytes);
        if (nl > 0) append_rotated(ctx->dirfd, &st->log_fd, &st->cur_size, note, (size_t)nl);
    }

    if (st->log_fd >= 0) close(st->log_fd);
    free(st);
    close(ctx->dirfd);
    close(ctx->pipe_rd);
    for (size_t k = 0; k < ctx->seed_count; ++k) {
        if (ctx->seeds[k]) {
            zeroize_mem(ctx->seeds[k], ctx->seed_lens[k]);
            free(ctx->seeds[k]);
        }
    }
    int slot = ctx->slot;
    free(ctx);
    pthread_mutex_lock(&g_drain_mu);
    if (slot >= 0 && slot < PLUGIN_DRAIN_SLOTS) g_drains[slot].finished = true;
    pthread_mutex_unlock(&g_drain_mu);
    return NULL;
}

static void free_drain_ctx(LogDrainCtx *ctx) {
    if (!ctx) return;
    if (ctx->pipe_rd >= 0) close(ctx->pipe_rd);
    if (ctx->dirfd >= 0) close(ctx->dirfd);
    for (size_t k = 0; k < ctx->seed_count; ++k) {
        if (ctx->seeds[k]) {
            zeroize_mem(ctx->seeds[k], ctx->seed_lens[k]);
            free(ctx->seeds[k]);
        }
    }
    free(ctx);
}

static int alloc_drain_slot(void) {
    pthread_mutex_lock(&g_drain_mu);
    for (int i = 0; i < PLUGIN_DRAIN_SLOTS; ++i) {
        if (g_drains[i].active && g_drains[i].finished) {
            pthread_t tid = g_drains[i].tid;
            g_drains[i].active = false;
            g_drains[i].finished = false;
            g_drains[i].pid = 0;
            atomic_store_explicit(&g_drains[i].stop, false, memory_order_release);
            pthread_mutex_unlock(&g_drain_mu);
            pthread_join(tid, NULL);
            pthread_mutex_lock(&g_drain_mu);
        }
    }
    int found = -1;
    for (int i = 0; i < PLUGIN_DRAIN_SLOTS; ++i) {
        if (!g_drains[i].active) {
            g_drains[i].active = true;
            g_drains[i].finished = false;
            g_drains[i].pid = 0;
            atomic_store_explicit(&g_drains[i].stop, false, memory_order_release);
            found = i;
            break;
        }
    }
    pthread_mutex_unlock(&g_drain_mu);
    return found;
}

uint32_t iso_plugin_launch(const char *json, size_t len) {
    @autoreleasepool {
        // Fail closed if Seatbelt sandbox-exec is unavailable.
        if (access("/usr/bin/sandbox-exec", X_OK) != 0) return 0;

        NSDictionary *spec = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:json length:len] options:0 error:nil];
        if (![spec isKindOfClass:NSDictionary.class]) return 0;
        NSString *dir = canonical(spec[@"dir"]);
        NSString *code = [dir stringByAppendingPathComponent:@"code"];
        id raw_code = spec[@"code"];
        if (raw_code && raw_code != [NSNull null]) {
            if (![raw_code isKindOfClass:NSString.class]) return 0;
            NSString *rc = (NSString *)raw_code;
            // Require the exact bound canonical directory with no symlink components.
            if (!is_exact_canonical_no_symlink(rc, false)) return 0;
            code = rc;
        }
        NSString *data = [dir stringByAppendingPathComponent:@"data"];
        NSArray *cmd = spec[@"command"];
        NSString *program = cmd.firstObject;
        if (![cmd isKindOfClass:NSArray.class] || !cmd.count || ![program isKindOfClass:NSString.class] || !dir.isAbsolutePath) return 0;

        if (![program containsString:@"/"]) {
            if ([program isEqual:@"python3"]) {
                program = resolve_python_program();
            } else {
                for (NSString *base in @[@"/opt/homebrew/bin", @"/opt/homebrew/opt/python@3.13/libexec/bin", @"/usr/bin", @"/bin"]) {
                    NSString *candidate = [base stringByAppendingPathComponent:program];
                    if (!access(candidate.fileSystemRepresentation, X_OK)) { program = candidate; break; }
                }
            }
        } else if ([program isEqual:@"/usr/bin/python3"]) {
            NSString *resolved_py = resolve_python_program();
            if (resolved_py.length) program = resolved_py;
        } else if (!program.isAbsolutePath) {
            program = [code stringByAppendingPathComponent:program];
        }
        program = canonical(program);
        if (!program.isAbsolutePath || access(program.fileSystemRepresentation, X_OK)) return 0;

        NSMutableArray<NSString *> *roots = [NSMutableArray array];
        id raw_roots = spec[@"roots"];
        if (raw_roots && raw_roots != [NSNull null]) {
            if (![raw_roots isKindOfClass:NSArray.class]) return 0;
            for (id item in (NSArray *)raw_roots) {
                if (![item isKindOfClass:NSString.class]) return 0;
                NSString *c = canonical((NSString *)item);
                if (c.length && ![roots containsObject:c]) [roots addObject:c];
            }
        }
        NSString *single_root = canonical(spec[@"root"]);
        if (single_root.length && ![roots containsObject:single_root]) [roots addObject:single_root];

        bool network = false;
        id raw_net = spec[@"network"];
        if (raw_net && raw_net != [NSNull null]) {
            if (![raw_net isKindOfClass:NSNumber.class]) return 0;
            network = [(NSNumber *)raw_net boolValue];
        }
        NSMutableArray<NSString *> *files = [NSMutableArray array];
        id raw_files = spec[@"files"];
        if (raw_files && raw_files != [NSNull null]) {
            if (![raw_files isKindOfClass:NSArray.class]) return 0;
            for (id item in (NSArray *)raw_files) {
                if (![item isKindOfClass:NSString.class]) return 0;
                NSString *rf = (NSString *)item;
                // Only grant bound canonical paths that have not gained a symlink or moved.
                if (!is_exact_canonical_no_symlink(rf, true)) continue;
                if (![files containsObject:rf]) [files addObject:rf];
            }
        }
        NSMutableArray<NSString *> *protected_paths = [NSMutableArray array];
        id raw_prot = spec[@"protected"];
        if (raw_prot && raw_prot != [NSNull null]) {
            if (![raw_prot isKindOfClass:NSArray.class]) return 0;
            for (id item in (NSArray *)raw_prot) {
                if (![item isKindOfClass:NSString.class]) return 0;
                NSString *c = canonical((NSString *)item);
                if (c.length && ![protected_paths containsObject:c]) [protected_paths addObject:c];
            }
        }

        NSString *grant = [spec[@"recordings"] isKindOfClass:NSString.class] ? spec[@"recordings"] : @"";
        NSString *policy = sandbox(dir, code, program, roots, canonical(spec[@"project"]), grant,
                                   network, files, protected_paths);
        if (!policy) return 0;

        NSMutableArray *args = [NSMutableArray arrayWithObjects:@"/usr/bin/sandbox-exec", @"-p", policy, @"--", program, nil];
        [args addObjectsFromArray:[cmd subarrayWithRange:NSMakeRange(1, cmd.count - 1)]];
        NSArray *env = @[@"PATH=/opt/homebrew/bin:/usr/bin:/bin", @"LANG=en_US.UTF-8",
            @"PYTHONDONTWRITEBYTECODE=1", @"PYTHONUNBUFFERED=1",
            [@"HOME=" stringByAppendingString:data], [@"TMPDIR=" stringByAppendingString:data],
            [@"ISOCAST_PLUGIN_ID=" stringByAppendingString:dir.lastPathComponent],
            [@"ISOCAST_PLUGIN_DIR=" stringByAppendingString:code],
            [@"ISOCAST_PLUGIN_DATA=" stringByAppendingString:data],
            [NSString stringWithFormat:@"ISOCAST_SOCKET=%@/socket", dir]];
        char *argv[72] = {0}, *envp[16] = {0};
        if (args.count >= 72) return 0;
        for (NSUInteger i = 0; i < args.count; ++i) argv[i] = (char *)[args[i] UTF8String];
        for (NSUInteger i = 0; i < env.count; ++i) envp[i] = (char *)[env[i] UTF8String];

        int dirfd = open(dir.fileSystemRepresentation, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC);
        if (dirfd < 0) return 0;

        int logpipe[2] = {-1, -1};
        if (pipe(logpipe) != 0) { close(dirfd); return 0; }
        (void)fcntl(logpipe[0], F_SETFD, FD_CLOEXEC);
        (void)fcntl(logpipe[1], F_SETFD, FD_CLOEXEC);
        (void)fcntl(logpipe[0], F_SETFL, O_NONBLOCK);

        int slot = alloc_drain_slot();
        if (slot < 0) {
            close(logpipe[0]); close(logpipe[1]); close(dirfd);
            return 0;
        }

        LogDrainCtx *ctx = calloc(1, sizeof(LogDrainCtx));
        if (!ctx) {
            pthread_mutex_lock(&g_drain_mu);
            g_drains[slot].active = false;
            pthread_mutex_unlock(&g_drain_mu);
            close(logpipe[0]); close(logpipe[1]); close(dirfd);
            return 0;
        }
        ctx->pipe_rd = logpipe[0];
        ctx->dirfd = dirfd;
        ctx->slot = slot;
        ctx->stop = &g_drains[slot].stop;
        id raw_secrets = spec[@"secrets"];
        if ([raw_secrets isKindOfClass:NSArray.class]) {
            for (id item in (NSArray *)raw_secrets) {
                if (ctx->seed_count >= PLUGIN_MAX_SEEDS) break;
                if (![item isKindOfClass:NSString.class]) continue;
                const char *utf8 = [(NSString *)item UTF8String];
                if (!utf8) continue;
                size_t sl = strlen(utf8);
                if (sl < 4 || sl > 4096) continue;
                char *copy = malloc(sl + 1);
                if (!copy) continue;
                memcpy(copy, utf8, sl + 1);
                ctx->seeds[ctx->seed_count] = copy;
                ctx->seed_lens[ctx->seed_count] = sl;
                ctx->seed_count++;
            }
        }

        pid_t pid = 0;
        posix_spawnattr_t attr;
        posix_spawn_file_actions_t fa;
        posix_spawnattr_init(&attr);
        posix_spawn_file_actions_init(&fa);
        sigset_t all_sigs, no_sigs;
        sigfillset(&all_sigs);
        sigemptyset(&no_sigs);
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations" // Deployment target predates POSIX addchdir.
        int rc = posix_spawnattr_setflags(&attr,
                POSIX_SPAWN_CLOEXEC_DEFAULT | POSIX_SPAWN_SETPGROUP |
                POSIX_SPAWN_SETSIGDEF | POSIX_SPAWN_SETSIGMASK) ||
            posix_spawnattr_setpgroup(&attr, 0) ||
            posix_spawnattr_setsigdefault(&attr, &all_sigs) ||
            posix_spawnattr_setsigmask(&attr, &no_sigs) ||
            (responsibility_spawnattrs_setdisclaim != NULL &&
                responsibility_spawnattrs_setdisclaim(&attr, 1) != 0) ||
            posix_spawn_file_actions_addchdir_np(&fa, code.fileSystemRepresentation) ||
            posix_spawn_file_actions_addopen(&fa, 0, "/dev/null", O_RDONLY, 0) ||
            posix_spawn_file_actions_adddup2(&fa, logpipe[1], 1) ||
            posix_spawn_file_actions_adddup2(&fa, logpipe[1], 2) ||
            posix_spawn(&pid, argv[0], &fa, &attr, argv, envp);
#pragma clang diagnostic pop
        posix_spawn_file_actions_destroy(&fa);
        posix_spawnattr_destroy(&attr);
        close(logpipe[1]);

        if (rc) {
            pthread_mutex_lock(&g_drain_mu);
            g_drains[slot].active = false;
            pthread_mutex_unlock(&g_drain_mu);
            free_drain_ctx(ctx);
            return 0;
        }

        pthread_t tid;
        if (pthread_create(&tid, NULL, plugin_log_drain, ctx) != 0) {
            kill(-pid, SIGKILL);
            kill(pid, SIGKILL);
            int status;
            while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}
            pthread_mutex_lock(&g_drain_mu);
            g_drains[slot].active = false;
            pthread_mutex_unlock(&g_drain_mu);
            free_drain_ctx(ctx);
            return 0;
        }

        pthread_mutex_lock(&g_drain_mu);
        g_drains[slot].pid = pid;
        g_drains[slot].tid = tid;
        pthread_mutex_unlock(&g_drain_mu);
        return (uint32_t)pid;
    }
}

void iso_plugin_stop(uint32_t child) {
    pid_t pid = (pid_t)child;
    if (pid <= 1) return;
    int status;
    // Always terminate both the process group and leader before reaping,
    // then signal the drain thread to finish a bounded flush and join it.
    kill(-pid, SIGKILL);
    kill(pid, SIGKILL);
    while (waitpid(pid, &status, 0) < 0 && errno == EINTR) {}

    pthread_t tid = 0;
    int slot = -1;
    pthread_mutex_lock(&g_drain_mu);
    for (int i = 0; i < PLUGIN_DRAIN_SLOTS; ++i) {
        if (g_drains[i].active && g_drains[i].pid == pid) {
            tid = g_drains[i].tid;
            slot = i;
            atomic_store_explicit(&g_drains[i].stop, true, memory_order_release);
            break;
        }
    }
    pthread_mutex_unlock(&g_drain_mu);
    if (slot >= 0) {
        pthread_join(tid, NULL);
        pthread_mutex_lock(&g_drain_mu);
        g_drains[slot].active = false;
        g_drains[slot].finished = false;
        g_drains[slot].pid = 0;
        atomic_store_explicit(&g_drains[slot].stop, false, memory_order_release);
        pthread_mutex_unlock(&g_drain_mu);
    }
}