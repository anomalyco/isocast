#define WIN32_LEAN_AND_MEAN
#define _CRT_SECURE_NO_WARNINGS
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <wchar.h>

typedef SRWLOCK WebLock;
typedef HANDLE WebThread;
#include "../../isocastd-core/native/browser_wire.h"
#include "../../isocastd-core/native/browser_address.h"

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

static bool web_session(Web *p) {
    wchar_t path[4096],args[4352],environment[32768];
    if (!executable(path) || !web_environment(environment,32768)) return false;
    int n=swprintf(args,4352,L"\"%ls\" --width %u --height %u --fps %u%ls%ls",path,
        p->w,p->h,p->fps,(p->options&1)?L" --audio":L"",(p->options&2)?L" --own":L"");
    if (n<0 || n>=4352) return false;
    WebReader r={.loaded=true,.beat=web_now()};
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
    const char *line=p->line;
    size_t left=p->length;
    while (!web_stopped(p)) {
        if (r.loaded && web_now()-r.beat>BEAT_NS) break;
        if (!left && (line=web_command(p,&r))) left=strlen(line);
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
    drop(job);
    if (pi.hProcess) WaitForSingleObject(pi.hProcess,2000);
    drop(pi.hProcess); drop(pi.hThread);
    free(r.body);
    return pi.hProcess!=NULL;
}
