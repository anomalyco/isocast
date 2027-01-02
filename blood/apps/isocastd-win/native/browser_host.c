#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <psapi.h>
#include <inttypes.h>
#include <wchar.h>

typedef SRWLOCK WebLock;
typedef HANDLE WebThread;
#include "../../isocastd-core/native/browser_wire.h"
#include "../../isocastd-core/native/browser_address.h"

#define WEB_SECOND_NS INT64_C(1000000000)
#define WEB_START_NS (30 * WEB_SECOND_NS)
#define WEB_MEM_INTERVAL_NS (2 * WEB_SECOND_NS)
#define WEB_DEFAULT_CAP_MB UINT64_C(1536)
#define WEB_MIN_CAP_MB UINT64_C(128)
#define WEB_INITIAL_JOB_PIDS 256u
#define WEB_MAX_JOB_PIDS 4096u
#define WEB_MAX_JOB_TRIES 8u

static int64_t web_now(void) {
    LARGE_INTEGER n,f;
    QueryPerformanceCounter(&n);
    QueryPerformanceFrequency(&f);
    return n.QuadPart/f.QuadPart*1000000000+n.QuadPart%f.QuadPart*1000000000/f.QuadPart;
}
static int64_t web_wall(void) {
    FILETIME t;
    GetSystemTimePreciseAsFileTime(&t);
    return (int64_t)(((uint64_t)t.dwHighDateTime<<32)|t.dwLowDateTime)/10-INT64_C(11644473600000000);
}
static void web_init(Web *p) { InitializeSRWLock(&p->lock); }
static void web_destroy(Web *p) { (void)p; }
static void web_lock(Web *p) { AcquireSRWLockExclusive(&p->lock); }
static bool web_try(Web *p) { return TryAcquireSRWLockExclusive(&p->lock)!=0; }
static void web_unlock(Web *p) { ReleaseSRWLockExclusive(&p->lock); }
static void web_delay(unsigned ms) { Sleep(ms); }
static DWORD WINAPI worker(LPVOID p) { web_run(p); return 0; }
static bool web_start(Web *p) {
    p->thread=CreateThread(NULL,0,worker,p,0,NULL);
    return p->thread!=NULL;
}
static void web_join(Web *p) {
    WaitForSingleObject(p->thread,INFINITE);
    CloseHandle(p->thread);
}

static uint64_t web_cap_mb(void) {
    wchar_t raw[64];
    DWORD n=GetEnvironmentVariableW(L"ISOCAST_BROWSER_MEMORY_MB",raw,64);
    if (!n || n>=64) return WEB_DEFAULT_CAP_MB;
    uint64_t v=0;
    for (DWORD i=0;i<n;i++) {
        if (raw[i]<L'0' || raw[i]>L'9') return WEB_DEFAULT_CAP_MB;
        if (v>(UINT64_MAX-9)/10) return WEB_DEFAULT_CAP_MB;
        v=v*10+(uint64_t)(raw[i]-L'0');
    }
    return v>=WEB_MIN_CAP_MB ? v : WEB_DEFAULT_CAP_MB;
}

// Private working set via PROCESS_MEMORY_COUNTERS_EX2 (avoids double-counting
// shared WebView2 DLLs), falling back to EX::PrivateUsage on older Windows.
static uint64_t web_process_private_bytes(HANDLE process) {
    PROCESS_MEMORY_COUNTERS_EX2 ex2;
    memset(&ex2,0,sizeof ex2);
    ex2.cb=sizeof ex2;
    if (K32GetProcessMemoryInfo(process,(PPROCESS_MEMORY_COUNTERS)&ex2,sizeof ex2)) {
        if (ex2.cb>=sizeof ex2 && (ex2.PrivateWorkingSetSize>0 || ex2.WorkingSetSize==0))
            return (uint64_t)ex2.PrivateWorkingSetSize;
        if (ex2.cb>=sizeof(PROCESS_MEMORY_COUNTERS_EX))
            return (uint64_t)ex2.PrivateUsage;
    }
    PROCESS_MEMORY_COUNTERS_EX ex;
    memset(&ex,0,sizeof ex);
    ex.cb=sizeof ex;
    if (K32GetProcessMemoryInfo(process,(PPROCESS_MEMORY_COUNTERS)&ex,sizeof ex))
        return (uint64_t)ex.PrivateUsage;
    return 0;
}

// Sum private memory of every process in the kill-on-close job (in MiB).
// Returns false on transient query error; sets *used to UINT64_MAX if the job
// exceeds WEB_MAX_JOB_PIDS so runaway process trees cannot bypass the cap.
static bool web_job_mb(HANDLE job, uint64_t *used) {
    *used=0;
    size_t capacity=WEB_INITIAL_JOB_PIDS;
    JOBOBJECT_BASIC_PROCESS_ID_LIST *list=NULL;
    DWORD count=0;
    for (unsigned tries=0;;tries++) {
        size_t bytes=offsetof(JOBOBJECT_BASIC_PROCESS_ID_LIST,ProcessIdList)+capacity*sizeof(ULONG_PTR);
        JOBOBJECT_BASIC_PROCESS_ID_LIST *next=realloc(list,bytes);
        if (!next) { free(list); return false; }
        list=next;
        memset(list,0,bytes);
        if (QueryInformationJobObject(job,JobObjectBasicProcessIdList,list,(DWORD)bytes,NULL)) {
            count=list->NumberOfProcessIdsInList;
            if (count>capacity) count=(DWORD)capacity;
            break;
        }
        if (GetLastError()!=ERROR_MORE_DATA) { free(list); return false; }
        size_t assigned=list->NumberOfAssignedProcesses;
        if (assigned>WEB_MAX_JOB_PIDS || capacity>=WEB_MAX_JOB_PIDS || tries+1>=WEB_MAX_JOB_TRIES) {
            free(list);
            *used=UINT64_MAX;
            return true;
        }
        capacity*=2;
        if (capacity<assigned+16) capacity=assigned+16;
        if (capacity>WEB_MAX_JOB_PIDS) capacity=WEB_MAX_JOB_PIDS;
    }
    uint64_t total=0;
    for (DWORD i=0;i<count;i++) {
        HANDLE proc=OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,FALSE,(DWORD)list->ProcessIdList[i]);
        if (!proc) continue;
        uint64_t bytes=web_process_private_bytes(proc);
        CloseHandle(proc);
        total=(bytes>UINT64_MAX-total) ? UINT64_MAX : total+bytes;
    }
    free(list);
    *used=total/(1024u*1024u);
    return true;
}

static bool executable(wchar_t *path) {
    DWORD n=GetEnvironmentVariableW(L"ISOCAST_BROWSER_BIN",path,4096);
    if (!n) n=GetEnvironmentVariableW(L"ISOCAST_BROWSER_HELPER",path,4096);
    if (!n) {
        n=GetModuleFileNameW(NULL,path,4096);
        if (!n || n>=4096) return false;
        wchar_t *last=wcsrchr(path,L'\\');
        if (!last || last-path>4068) return false;
        wcscpy(last+1,L"isocast-browser.exe");
    }
    return n<4096 && path[0] && path[1]==L':' && path[2]==L'\\' &&
           !wcschr(path,L'"') && GetFileAttributesW(path)!=INVALID_FILE_ATTRIBUTES;
}
// Explicitly opt in to the few paths WebView2 needs. The daemon can
// contain OAuth credentials, stream keys and other private overrides.
static bool web_environment(wchar_t *out,size_t cap) {
    const wchar_t *keys[]={L"APPDATA",L"CommonProgramFiles",L"LOCALAPPDATA",L"PATH",
        L"ProgramData",L"ProgramFiles",L"ProgramFiles(x86)",L"SystemDrive",
        L"SystemRoot",L"TEMP",L"TMP",L"USERPROFILE",L"WINDIR"};
    size_t used=0;
    for (unsigned i=0;i<sizeof keys/sizeof keys[0];i++) {
        size_t n=wcslen(keys[i]);
        if (used+n+3>cap) return false;
        DWORD size=(DWORD)(cap-used-n-2);
        DWORD got=GetEnvironmentVariableW(keys[i],out+used+n+1,size);
        if (!got) continue;
        if (got>=size) return false;
        wmemcpy(out+used,keys[i],n);
        out[used+n]=L'=';
        used+=n+got+2;
    }
    out[used]=0;
    return used>0;
}
static void drop(HANDLE h) { if (h && h!=INVALID_HANDLE_VALUE) CloseHandle(h); }

// WEB_STOP joins the page thread from the media thread, so the clean-exit
// wait must happen elsewhere. Only these two handles cross over.
typedef struct { HANDLE job, process; } WebReap;
static DWORD WINAPI web_reap(LPVOID arg) {
    WebReap *r=arg;
    WaitForSingleObject(r->process,1000);
    CloseHandle(r->job); // Kill-on-close ends whatever is left.
    CloseHandle(r->process);
    free(r);
    return 0;
}
// Takes ownership of both handles.
static void web_retire(HANDLE job,HANDLE process,bool force) {
    WebReap *r=!force && process ? malloc(sizeof *r) : NULL;
    if (r) {
        *r=(WebReap){job,process};
        HANDLE thread=CreateThread(NULL,0,web_reap,r,0,NULL);
        if (thread) { CloseHandle(thread); return; }
        free(r);
    }
    drop(job);
    if (process) WaitForSingleObject(process,2000);
    drop(process);
}

static bool web_session(Web *p) {
    wchar_t path[4096],args[4352],environment[32768];
    if ((p->options&12) || !executable(path) || !web_environment(environment,32768)) return false;
    int n=swprintf(args,4352,L"\"%ls\" --width %u --height %u --fps %u%ls%ls",path,
        p->w,p->h,p->fps,(p->options&1)?L" --audio":L"",(p->options&2)?L" --own":L"");
    if (n<0 || n>=4352) return false;
    WebReader r={.loaded=true,.beat=0};
    SECURITY_ATTRIBUTES sa={sizeof sa,NULL,TRUE};
    HANDLE in=NULL,out=NULL,childIn=NULL,childOut=NULL;
    HANDLE job=CreateJobObjectW(NULL,NULL);
    HANDLE err=CreateFileW(L"NUL",GENERIC_WRITE,FILE_SHARE_WRITE,&sa,OPEN_EXISTING,0,NULL);
    PROCESS_INFORMATION pi={0};
    STARTUPINFOEXW si={0};
    si.StartupInfo.cb=sizeof si;
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION limit={0};
    limit.BasicLimitInformation.LimitFlags=JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    bool initialized=false;
    bool force=false;
    SIZE_T bytes=0;
    DWORD mode=PIPE_NOWAIT;
    if (!job || err==INVALID_HANDLE_VALUE ||
        !SetInformationJobObject(job,JobObjectExtendedLimitInformation,&limit,sizeof limit) ||
        !CreatePipe(&childIn,&in,&sa,65536) || !CreatePipe(&out,&childOut,&sa,1048576) ||
        !SetHandleInformation(in,HANDLE_FLAG_INHERIT,0) || !SetHandleInformation(out,HANDLE_FLAG_INHERIT,0) ||
        !SetNamedPipeHandleState(in,&mode,NULL,NULL)) goto cleanup;
    si.StartupInfo.dwFlags=STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput=childIn; si.StartupInfo.hStdOutput=childOut; si.StartupInfo.hStdError=err;
    HANDLE allowed[]={childIn,childOut,err};
    InitializeProcThreadAttributeList(NULL,1,0,&bytes);
    si.lpAttributeList=malloc(bytes);
    if (!si.lpAttributeList || !InitializeProcThreadAttributeList(si.lpAttributeList,1,0,&bytes)) goto cleanup;
    initialized=true;
    if (!UpdateProcThreadAttribute(si.lpAttributeList,0,PROC_THREAD_ATTRIBUTE_HANDLE_LIST,allowed,sizeof allowed,NULL,NULL) ||
        !CreateProcessW(path,args,NULL,NULL,TRUE,CREATE_NO_WINDOW|CREATE_SUSPENDED|EXTENDED_STARTUPINFO_PRESENT|CREATE_UNICODE_ENVIRONMENT,
                        environment,NULL,&si.StartupInfo,&pi)) goto cleanup;
    if (!AssignProcessToJobObject(job,pi.hProcess) || ResumeThread(pi.hThread)==(DWORD)-1) {
        TerminateProcess(pi.hProcess,1);
        goto cleanup;
    }
    drop(childIn); childIn=NULL; drop(childOut); childOut=NULL;
    const uint64_t cap=web_cap_mb();
    int64_t start=web_now(), check=start+WEB_MEM_INTERVAL_NS;
    int misses=0;
    const char *line=p->line;
    size_t left=p->length;
    while (!web_stopped(p)) {
        int64_t now=web_now();
        if (now>=check) {
            check=now+WEB_MEM_INTERVAL_NS;
            uint64_t used=0;
            if (web_job_mb(job,&used)) misses=0;
            else if (++misses>=3) {
                fprintf(stderr,"isocast-browser: cannot measure helper tree memory\n");
                force=true; break;
            }
            if (used>cap) {
                fprintf(stderr,"isocast-browser: it used %" PRIu64 " MB, over the %" PRIu64 " MB cap\n",used,cap);
                force=true; break;
            }
        }
        if (!r.beat ? now-start>WEB_START_NS : (r.loaded && now-r.beat>BEAT_NS)) {
            fprintf(stderr,"isocast-browser: %s\n",r.beat?"no record for 10 s":"no first record within 30 s");
            force=true; break;
        }
        if (r.beat && !left && (line=web_command(p,&r))) left=strlen(line);
        DWORD ready=0,done=0;
        if (left) {
            if (!WriteFile(in,line,(DWORD)(left>4096?4096:left),&done,NULL) && GetLastError()!=ERROR_NO_DATA) break;
            line+=done; left-=done;
        }
        if (!PeekNamedPipe(out,NULL,0,NULL,&ready,NULL)) break;
        if (!ready) {
            if (WaitForSingleObject(pi.hProcess,left?1:5)!=WAIT_TIMEOUT) break;
            continue;
        }
        uint8_t buf[65536];
        if (!ReadFile(out,buf,ready>sizeof buf?sizeof buf:ready,&done,NULL) || !done || !web_feed(p,&r,buf,done)) break;
    }
cleanup:
    if (initialized) DeleteProcThreadAttributeList(si.lpAttributeList);
    free(si.lpAttributeList);
    drop(childIn); drop(childOut); drop(in); drop(out); drop(err);
    web_retire(job,pi.hProcess,force);
    drop(pi.hThread);
    free(r.body);
    return pi.hProcess!=NULL;
}
