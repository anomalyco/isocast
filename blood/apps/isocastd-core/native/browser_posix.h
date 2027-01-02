#include <arpa/inet.h>
#include <netdb.h>
#include <unistd.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <poll.h>
#include <spawn.h>
#include <signal.h>
#include <sys/wait.h>
#include <time.h>
#include <limits.h>
#ifdef __linux__
#include <dirent.h>
#include <inttypes.h>
#endif

typedef pthread_mutex_t WebLock;
typedef pthread_t WebThread;
#include "browser_wire.h"
#include "browser_address.h"

static int64_t time_ns(clockid_t id) {
    struct timespec t;
    clock_gettime(id,&t);
    return t.tv_sec*INT64_C(1000000000)+t.tv_nsec;
}
static int64_t web_now(void) { return time_ns(CLOCK_MONOTONIC); }
static int64_t web_wall(void) { return time_ns(CLOCK_REALTIME)/1000; }
static void web_init(Web *p) { pthread_mutex_init(&p->lock,NULL); }
static void web_destroy(Web *p) { pthread_mutex_destroy(&p->lock); }
static void web_lock(Web *p) { pthread_mutex_lock(&p->lock); }
static bool web_try(Web *p) { return pthread_mutex_trylock(&p->lock)==0; }
static void web_unlock(Web *p) { pthread_mutex_unlock(&p->lock); }
static void web_delay(unsigned ms) { poll(NULL,0,(int)ms); }
static void *web_worker(void *arg) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask,SIGPIPE);
    pthread_sigmask(SIG_BLOCK,&mask,NULL);
    web_run(arg);
    return NULL;
}
static bool web_start(Web *p) { return pthread_create(&p->thread,NULL,web_worker,p)==0; }
static void web_join(Web *p) { pthread_join(p->thread,NULL); }

static bool web_helper(char *path) {
    const char *override=getenv("ISOCAST_BROWSER_BIN");
    if (!override || !*override) override=getenv("ISOCAST_BROWSER_HELPER");
    if (override && *override) return *override=='/' && realpath(override,path) && access(path,X_OK)==0;
    char base[PATH_MAX], candidate[PATH_MAX];
    if (!web_self(base,sizeof base)) return false;
    char *end=strrchr(base,'/');
    if (!end) return false;
    *end=0;
    const char *dirs[]={""
#ifdef __APPLE__
        ,"../Helpers/","../../MacOS/","../Helpers/Isocast Browser.app/Contents/MacOS/"
#endif
    };
    for (unsigned i=0;i<sizeof dirs/sizeof dirs[0];i++) {
        int n=snprintf(candidate,sizeof candidate,"%s/%sisocast-browser",base,dirs[i]);
        if (n>0 && n<PATH_MAX && realpath(candidate,path) && access(path,X_OK)==0) return true;
    }
    return false;
}
static bool web_pipe(int fd[2]) {
#if defined(__linux__)
    return pipe2(fd,O_CLOEXEC)==0;
#else
    if (pipe(fd)) return false;
    return !fcntl(fd[0],F_SETFD,FD_CLOEXEC) && !fcntl(fd[1],F_SETFD,FD_CLOEXEC);
#endif
}

#ifdef __linux__
static const int64_t web_second=INT64_C(1000000000);

// _GNU_SOURCE on newer build hosts redirects strto* to glibc 2.38.
// Status fields have whitespace and units; PIDs and overrides must be exact.
static uint64_t web_decimal(const char *s,bool field) {
    if (field) s+=strspn(s," \t");
    uint64_t value=0;
    while (*s>='0' && *s<='9') {
        unsigned digit=(unsigned)(*s++-'0');
        if (value>(UINT64_MAX-digit)/10) return 0;
        value=value*10+digit;
    }
    return field || !*s ? value : 0;
}

static uint64_t web_cap_mb(void) {
    const char *s=getenv("ISOCAST_BROWSER_MEMORY_MB");
    if (s && *s=='+') s++;
    uint64_t mb=s?web_decimal(s,false):0;
    return mb>=128?mb:1536;
}

// Read PPid and VmRSS from the same procfs snapshot. Process groups alone
// miss sandbox descendants; individual RSS limits miss their combined cost.
typedef struct { pid_t pid, parent; uint64_t kb; } WebProcess;
static bool web_tree_mb(pid_t root,uint64_t *mb) {
    DIR *dir=opendir("/proc");
    if (!dir) return false;
    size_t count=1, capacity=128;
    WebProcess *list=calloc(capacity,sizeof *list);
    if (!list) { closedir(dir); return false; }
    struct dirent *entry;
    while ((entry=readdir(dir))) {
        uint64_t id=web_decimal(entry->d_name,false);
        if (!id || id>INT_MAX) continue;
        pid_t pid=(pid_t)id;
        char path[64], line[256];
        snprintf(path,sizeof path,"/proc/%d/status",pid);
        FILE *f=fopen(path,"re");
        if (!f) continue; // The process may already be gone.
        WebProcess row={.pid=pid};
        while (fgets(line,sizeof line,f)) {
            if (!strncmp(line,"PPid:",5)) row.parent=(pid_t)web_decimal(line+5,true);
            if (!strncmp(line,"VmRSS:",6)) { row.kb=web_decimal(line+6,true); break; }
        }
        fclose(f);
        if (pid==root) { list[0]=row; continue; }
        if (count==capacity) {
            capacity*=2;
            WebProcess *more=reallocarray(list,capacity,sizeof *list);
            if (!more) { free(list); closedir(dir); return false; }
            list=more;
        }
        list[count++]=row;
    }
    closedir(dir);
    bool found=list[0].pid==root;
    uint64_t kb=0;
    // Grow the prefix of known descendants, counting each PID once.
    for (size_t i=0, known=1; found && i<known; i++) {
        kb+=list[i].kb;
        for (size_t j=known;j<count;j++) {
            if (list[j].parent!=list[i].pid) continue;
            WebProcess child=list[j];
            list[j]=list[known];
            list[known++]=child;
        }
    }
    free(list);
    *mb=kb/1024;
    return found;
}

// Keep each diagnostic on one daemon log line. Never forward the page
// command, URLs, or credential-bearing native output.
static void web_diagnostic(const char *kind,const uint8_t *bytes,size_t n) {
    if (!n) return;
    char line[4097];
    bool hide=n>=sizeof line;
    if (!hide) {
        for (size_t i=0;i<n;i++) line[i]=bytes[i]<32 || bytes[i]==127 ? ' ' : (char)bytes[i];
        line[n]=0;
        const char *private[]={"://","page url ","page file ","page pfile ","password","token","bearer",
            "secret","key","authorization","cookie"};
        for (size_t i=0;i<sizeof private/sizeof *private;i++)
            if (strcasestr(line,private[i])) hide=true;
    }
    fprintf(stderr,"isocast-browser: %s: %s\n",kind,hide?"[native text withheld]":line);
}

// Drain even after the log budget runs out; a noisy web process must not
// fill its stderr pipe, or starve stdout and the watchdog.
typedef struct { uint8_t line[4097]; size_t len, left, lines; } WebLog;
static ssize_t web_stderr(int fd,WebLog *log) {
    uint8_t data[4096];
    ssize_t n;
    do { n=read(fd,data,sizeof data); } while (n<0 && errno==EINTR);
    for (ssize_t i=0;i<n && log->left && log->lines;i++,log->left--) {
        if (data[i]=='\n') {
            if (log->len) {
                web_diagnostic("stderr",log->line,log->len);
                log->len=0;
                log->lines--;
            }
        } else if (log->len<sizeof log->line) log->line[log->len++]=data[i];
    }
    return n;
}

static void web_kill(pid_t pid) {
    // The child leads a private process group and has not been reaped, so
    // its numeric ID cannot yet be reused.
    if (kill(-pid,SIGKILL)) kill(pid,SIGKILL);
    while (waitpid(pid,NULL,0)<0 && errno==EINTR) {}
}

// WEB_STOP joins the reader and immediately reuses its slot. Only the PID
// crosses this boundary; the one-second cleanup wait never holds the engine.
static void *web_reap(void *arg) {
    pid_t pid=(pid_t)(intptr_t)arg;
    int64_t deadline=web_now()+web_second;
    while (web_now()<deadline) {
        pid_t rc=waitpid(pid,NULL,WNOHANG);
        if (rc==pid || (rc<0 && errno==ECHILD)) return NULL;
        web_delay(10);
    }
    web_kill(pid);
    return NULL;
}

static void web_retire(pid_t pid,bool force) {
    pthread_t reaper;
    if (force || pthread_create(&reaper,NULL,web_reap,(void *)(intptr_t)pid))
        web_kill(pid);
    else pthread_detach(reaper);
}
#endif

static bool web_session(Web *p) {
    char path[PATH_MAX], width[16], height[16], fps[16];
    if (!web_helper(path)) return false;
    snprintf(width,sizeof width,"%u",p->w);
    snprintf(height,sizeof height,"%u",p->h);
    snprintf(fps,sizeof fps,"%u",p->fps);
    if ((p->options&2) && (p->options&12)) return false;
#ifndef __APPLE__
    // Only the macOS browser helper enforces --plugin and --no-network.
    if (p->options&12) return false;
#endif
    char *args[12]={path,"--width",width,"--height",height,"--fps",fps};
    int k=7;
    if (p->options&1) args[k++]="--audio";
    if (p->options&2) args[k++]="--own";
#ifdef __APPLE__
    if (p->options&4) args[k++]="--plugin";
    if (p->options&8) args[k++]="--no-network";
#endif
    // Do not pass daemon credentials through the environment or argv.
    const char *keys[]={"HOME","USER","LOGNAME","PATH","TMPDIR","LANG","LC_ALL","DISPLAY",
        "XDG_RUNTIME_DIR","WAYLAND_DISPLAY","XAUTHORITY","DBUS_SESSION_BUS_ADDRESS","GDK_BACKEND"};
    char *env[sizeof keys/sizeof keys[0]+1]={0};
    k=0;
    for (unsigned i=0;i<sizeof keys/sizeof keys[0];i++) {
        const char *v=getenv(keys[i]);
        if (v && asprintf(&env[k],"%s=%s",keys[i],v)>0) k++;
    }
    int in[2]={-1,-1}, out[2]={-1,-1};
#ifdef __linux__
    int logfd[2]={-1,-1};
    WebLog log={.left=8192,.lines=64};
    bool force=false;
#endif
    pid_t child=-1;
    WebReader reader={.loaded=true,.beat=web_now()};
    posix_spawn_file_actions_t fa;
    posix_spawnattr_t attr;
    if (!web_pipe(in) || !web_pipe(out) ||
#ifdef __linux__
        !web_pipe(logfd) || fcntl(logfd[0],F_SETFL,O_NONBLOCK) ||
#endif
        fcntl(in[1],F_SETFL,O_NONBLOCK) || fcntl(out[0],F_SETFL,O_NONBLOCK) ||
        posix_spawn_file_actions_init(&fa)) goto done;
    if (posix_spawnattr_init(&attr)) { posix_spawn_file_actions_destroy(&fa); goto done; }
    int err=posix_spawn_file_actions_adddup2(&fa,in[0],STDIN_FILENO) ||
        posix_spawn_file_actions_adddup2(&fa,out[1],STDOUT_FILENO) ||
#ifdef __linux__
        posix_spawn_file_actions_adddup2(&fa,logfd[1],STDERR_FILENO) ||
        posix_spawnattr_setpgroup(&attr,0) || posix_spawnattr_setflags(&attr,POSIX_SPAWN_SETPGROUP);
#else
        posix_spawn_file_actions_addopen(&fa,STDERR_FILENO,"/dev/null",O_WRONLY,0);
#endif
#ifdef __APPLE__
    err=err || posix_spawnattr_setflags(&attr,POSIX_SPAWN_CLOEXEC_DEFAULT);
#elif defined(__GLIBC__) && defined(__GLIBC_PREREQ)
#if __GLIBC_PREREQ(2,34)
    err=err || posix_spawn_file_actions_addclosefrom_np(&fa,3);
#endif
#endif
    pid_t pid;
    if (!err && !posix_spawn(&pid,path,&fa,&attr,args,env)) child=pid;
    posix_spawn_file_actions_destroy(&fa);
    posix_spawnattr_destroy(&attr);
    if (child<0) goto done;
    close(in[0]); in[0]=-1;
    close(out[1]); out[1]=-1;
#ifdef __linux__
    close(logfd[1]); logfd[1]=-1;
    const uint64_t cap=web_cap_mb();
    int64_t start=web_now(), check=start+2*web_second;
    int misses=0;
    reader.beat=0; // Only a completed record may end the startup allowance.
#endif
    const char *send=p->line;
    size_t left=p->length;
    while (!web_stopped(p)) {
#ifdef __linux__
        int64_t now=web_now();
        if (now>=check) {
            check=now+2*web_second;
            uint64_t used=0;
            // A brief descriptor shortage must not restart every page.
            if (web_tree_mb(child,&used)) misses=0;
            else if (++misses>=3) {
                fprintf(stderr,"isocast-browser: cannot measure helper tree memory\n");
                force=true; break;
            }
            if (used>cap) {
                fprintf(stderr,"isocast-browser: it used %" PRIu64 " MB, over the %" PRIu64 " MB cap\n",used,cap);
                force=true; break;
            }
        }
        if (!reader.beat ? now-start>20*web_second : reader.loaded && now-reader.beat>BEAT_NS) {
            fprintf(stderr,"isocast-browser: %s\n",reader.beat?"no record for 10 s":"no first record within 20 s");
            force=true; break;
        }
        if (reader.beat && !left && (send=web_command(p,&reader))) left=strlen(send);
        struct pollfd fds[]={{out[0],POLLIN,0},{in[1],left?POLLOUT:0,0},{logfd[0],POLLIN,0}};
#else
        if (reader.loaded && web_now()-reader.beat>BEAT_NS) break;
        if (!left && (send=web_command(p,&reader))) left=strlen(send);
        struct pollfd fds[]={{out[0],POLLIN,0},{in[1],left?POLLOUT:0,0}};
#endif
        if (poll(fds,(nfds_t)(sizeof fds/sizeof *fds),25)<0) { if (errno==EINTR) continue; break; }
#ifdef __linux__
        if (fds[2].revents) {
            ssize_t r=web_stderr(logfd[0],&log);
            if (r==0 || (r<0 && errno!=EAGAIN)) { close(logfd[0]); logfd[0]=-1; }
        }
#endif
        if (fds[0].revents) {
            uint8_t buf[65536];
            ssize_t n=read(out[0],buf,sizeof buf);
            if (n<0 && (errno==EINTR || errno==EAGAIN)) continue;
            if (n<=0 || !web_feed(p,&reader,buf,(size_t)n)) break;
        }
        if (fds[1].revents & (POLLERR|POLLHUP|POLLNVAL)) break;
        if (left && (fds[1].revents&POLLOUT)) {
            ssize_t n=write(in[1],send,left);
            if (n<0 && (errno==EINTR || errno==EAGAIN)) continue;
            if (n<=0) break;
            send+=n; left-=(size_t)n;
        }
    }
done:
#ifdef __linux__
    // web_feed leaves the complete rejected record owned by the reader.
    if (reader.body && reader.have==reader.need+8 && tag(&reader,"FAIL"))
        web_diagnostic("FAIL",reader.body,reader.need);
    if (child>0 && logfd[0]>=0)
        while (log.left && log.lines && web_stderr(logfd[0],&log)>0) {}
    if (log.len && log.lines) web_diagnostic("stderr",log.line,log.len);
    for (int i=0;i<2;i++) if (logfd[i]>=0) close(logfd[i]);
#endif
    free(reader.body);
    for (int i=0;i<2;i++) { if (in[i]>=0) close(in[i]); if (out[i]>=0) close(out[i]); }
    for (int i=0;i<k;i++) free(env[i]);
    if (child>0) {
#ifdef __linux__
        web_retire(child,force);
#else
        pid_t done_pid;
        do { done_pid=waitpid(child,NULL,WNOHANG); } while (done_pid<0 && errno==EINTR);
        if (done_pid==0) {
            kill(child,SIGKILL);
            while (waitpid(child,NULL,0)<0 && errno==EINTR) {}
        }
#endif
    }
    return child>0;
}
