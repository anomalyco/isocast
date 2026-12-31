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
static bool web_session(Web *p) {
    char path[PATH_MAX], width[16], height[16], fps[16];
    if (!web_helper(path)) return false;
    snprintf(width,sizeof width,"%u",p->w);
    snprintf(height,sizeof height,"%u",p->h);
    snprintf(fps,sizeof fps,"%u",p->fps);
    char *args[10]={path,"--width",width,"--height",height,"--fps",fps};
    int k=7;
    if (p->options&1) args[k++]="--audio";
    if (p->options&2) args[k++]="--own";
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
    pid_t child=-1;
    WebReader reader={.loaded=true,.beat=web_now()};
    posix_spawn_file_actions_t fa;
    posix_spawnattr_t attr;
    if (!web_pipe(in) || !web_pipe(out) ||
        fcntl(in[1],F_SETFL,O_NONBLOCK) || fcntl(out[0],F_SETFL,O_NONBLOCK) ||
        posix_spawn_file_actions_init(&fa)) goto done;
    if (posix_spawnattr_init(&attr)) { posix_spawn_file_actions_destroy(&fa); goto done; }
    int err=posix_spawn_file_actions_adddup2(&fa,in[0],STDIN_FILENO) ||
        posix_spawn_file_actions_adddup2(&fa,out[1],STDOUT_FILENO) ||
        posix_spawn_file_actions_addopen(&fa,STDERR_FILENO,"/dev/null",O_WRONLY,0);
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
    const char *send=p->line;
    size_t left=p->length;
    while (!web_stopped(p)) {
        if (reader.loaded && web_now()-reader.beat>BEAT_NS) break;
        if (!left && (send=web_command(p,&reader))) left=strlen(send);
        struct pollfd fds[]={{out[0],POLLIN,0},{in[1],left?POLLOUT:0,0}};
        if (poll(fds,2,25)<0) { if (errno==EINTR) continue; break; }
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
    free(reader.body);
    for (int i=0;i<2;i++) { if (in[i]>=0) close(in[i]); if (out[i]>=0) close(out[i]); }
    for (int i=0;i<k;i++) free(env[i]);
    if (child>0) {
        pid_t done_pid;
        do { done_pid=waitpid(child,NULL,WNOHANG); } while (done_pid<0 && errno==EINTR);
        if (done_pid==0) {
            kill(child,SIGKILL);
            while (waitpid(child,NULL,0)<0 && errno==EINTR) {}
        }
    }
    return child>0;
}
