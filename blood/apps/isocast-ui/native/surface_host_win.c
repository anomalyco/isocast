// A second DirectComposition target sits below the shell's topmost target.
// All immediate-context work and pipe I/O run on one presentation thread.
// Only placement and feed intent cross the window thread's lock.
#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#define _CRT_SECURE_NO_WARNINGS
#include <windows.h>
#include <d3d11_1.h>
#include <d3dcompiler.h>
#include <dxgi1_2.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <stdatomic.h>
#include <math.h>
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

#if defined(_MSC_VER) && defined(_M_X64)
// Blood 0.0.28 emits Windows f16 COMDAT helpers without @llvm.compiler.used
// (anomalyco/blood#13751). Under BLOOD_CPU=generic and --lto full, LLVM 19/20
// lld-link drops them before codegen lowers pkg/ui's f16 casts.
#pragma comment(linker, "/include:__truncsfhf2")
#pragma comment(linker, "/include:__extendhfsf2")
#endif

extern HWND blood_win_hwnd_for_host(uint64_t);
extern HANDLE ish_channel(const char *, size_t, DWORD, DWORD *);
extern bool ish_owned_map(HANDLE);
extern void ish_desktop_window(HWND);
extern uint64_t blood_ui_now_ns(void);

enum { ISH_TRACE_CAP = 8192, ISH_TRACE_VIDEO = 1, ISH_TRACE_METER = 2, ISH_TRACE_DROPPED = 3 };
typedef struct { uint64_t tag, t_ns; } IshTraceEv;
static _Atomic uint32_t trace_on = 0;
static SRWLOCK trace_guard = SRWLOCK_INIT;
static IshTraceEv *trace_buf = NULL;
static uint32_t trace_head = 0, trace_len = 0, trace_dropped = 0;

static void ish_trace_push(uint32_t kind, uint32_t slot) {
    if (!atomic_load_explicit(&trace_on, memory_order_relaxed)) return;
    uint64_t t_ns = blood_ui_now_ns();
    AcquireSRWLockExclusive(&trace_guard);
    if (trace_buf) {
        if (trace_len >= ISH_TRACE_CAP) trace_dropped++;
        else {
            uint32_t at = (trace_head + trace_len) % ISH_TRACE_CAP;
            trace_buf[at].tag = (uint64_t)(kind & 0xffu) | ((uint64_t)slot << 8);
            trace_buf[at].t_ns = t_ns;
            trace_len++;
        }
    }
    ReleaseSRWLockExclusive(&trace_guard);
}

// The SDK declares the composition interfaces only in C++. These are the
// leading COM slots through the last method we call on each interface.
typedef struct Device Device;
typedef struct Target Target;
typedef struct Visual Visual;
struct Device { const struct DeviceTable *v; };
struct Target { const struct TargetTable *v; };
struct Visual { const struct VisualTable *v; };
struct DeviceTable {
    IUnknownVtbl base;
    HRESULT (STDMETHODCALLTYPE *Commit)(Device *);
    void *wait, *stats;
    HRESULT (STDMETHODCALLTYPE *CreateTargetForHwnd)(Device *, HWND, BOOL, Target **);
    HRESULT (STDMETHODCALLTYPE *CreateVisual)(Device *, Visual **);
};
struct TargetTable {
    IUnknownVtbl base;
    HRESULT (STDMETHODCALLTYPE *SetRoot)(Target *, Visual *);
};
struct VisualTable {
    IUnknownVtbl base;
    void *properties[12];
    HRESULT (STDMETHODCALLTYPE *SetContent)(Visual *, IUnknown *);
};
_Static_assert(offsetof(struct VisualTable, SetContent) == 15*sizeof(void *), "composition visual ABI");
STDAPI DCompositionCreateDevice(IUnknown *, REFIID, void **);
static const GUID iid_device = {0xc37ea93a,0xe7aa,0x450d,{0xb1,0x6f,0x97,0x46,0xcb,0x04,0x07,0xf3}};
#define DROP(p) do { if (p) { IUnknown_Release((IUnknown *)(p)); (p) = NULL; } } while (0)

enum { ROWS=192, METERS=20, CLOCK_SLOT=10, LIMIT=METERS+ROWS, MAX_SLOTS=8 };
typedef struct {
    float x,y,w,h;
    float cx,cy,cw,ch;
    bool visible, clipped;
    UINT row, look;
} Place;
typedef struct {
    char socket[4096], line[1024];
    uint64_t revision, blackout;
    bool covered;
} Request;
typedef struct {
    Place slots[LIMIT];
    Request request[3];
    uint64_t base, since;
    WCHAR meter[40];
    bool demo;
} Scene;
typedef struct {
    HWND window;
    Device *composition;
    Target *target;
    Visual *visual;
    ID3D11Device *dev;
    ID3D11Device1 *dev1;
    ID3D11DeviceContext *ctx;
    ID3D11DeviceContext1 *ctx1;
    IDXGIFactory2 *factory;
    IDXGISwapChain1 *chain;
    ID3D11RenderTargetView *back;
    ID3D11VertexShader *vs;
    ID3D11PixelShader *ps;
    ID3D11SamplerState *linear;
    ID3D11RasterizerState *scissor;
    UINT width, height;
    uint64_t luid;
} Graphics;
static Graphics g;
static HANDLE thread, stop, changed;
static SRWLOCK guard = SRWLOCK_INIT;
static Scene pending;
static _Atomic uint64_t ticks;

static bool resize(UINT w, UINT h) {
    if (!w || !h || w>16384 || h>16384) return false;
    if (w==g.width && h==g.height && g.back) return true;
    ID3D11DeviceContext_OMSetRenderTargets(g.ctx,0,NULL,NULL);
    DROP(g.back);
    if (g.chain) {
        if (FAILED(IDXGISwapChain1_ResizeBuffers(g.chain,0,w,h,DXGI_FORMAT_UNKNOWN,0))) return false;
    } else {
        DXGI_SWAP_CHAIN_DESC1 desc = {w,h,DXGI_FORMAT_B8G8R8A8_UNORM,FALSE,{1,0},
            DXGI_USAGE_RENDER_TARGET_OUTPUT,2,DXGI_SCALING_STRETCH,DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            DXGI_ALPHA_MODE_PREMULTIPLIED,0};
        if (FAILED(IDXGIFactory2_CreateSwapChainForComposition(g.factory,(IUnknown *)g.dev,&desc,NULL,&g.chain)) ||
            FAILED(g.visual->v->SetContent(g.visual,(IUnknown *)g.chain)) ||
            FAILED(g.target->v->SetRoot(g.target,g.visual)) || FAILED(g.composition->v->Commit(g.composition))) return false;
    }
    ID3D11Texture2D *t = NULL;
    if (FAILED(IDXGISwapChain1_GetBuffer(g.chain,0,&IID_ID3D11Texture2D,(void **)&t))) return false;
    HRESULT hr = ID3D11Device_CreateRenderTargetView(g.dev,(ID3D11Resource *)t,NULL,&g.back);
    DROP(t);
    g.width=w; g.height=h;
    return SUCCEEDED(hr);
}

// Match frame.dxgi's adapter order and feature level. The Basic Display
// Adapter can succeed as HARDWARE yet has a different LUID from WARP.
static void open_device(void) {
    const D3D_FEATURE_LEVEL level=D3D_FEATURE_LEVEL_11_0;
    IDXGIFactory1 *factory=NULL;
    if (SUCCEEDED(CreateDXGIFactory1(&IID_IDXGIFactory1,(void **)&factory))) {
        IDXGIAdapter1 *a;
        for (UINT i=0;!g.dev && SUCCEEDED(IDXGIFactory1_EnumAdapters1(factory,i,&a));i++) {
            DXGI_ADAPTER_DESC1 d;
            if (SUCCEEDED(IDXGIAdapter1_GetDesc1(a,&d)) && !(d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE) &&
                !(d.VendorId==0x1414 && d.DeviceId==0x008c))
                D3D11CreateDevice((IDXGIAdapter *)a,D3D_DRIVER_TYPE_UNKNOWN,NULL,D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                  &level,1,D3D11_SDK_VERSION,&g.dev,NULL,&g.ctx);
            DROP(a);
        }
        DROP(factory);
    }
    if (!g.dev) D3D11CreateDevice(NULL,D3D_DRIVER_TYPE_WARP,NULL,D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                                  &level,1,D3D11_SDK_VERSION,&g.dev,NULL,&g.ctx);
}

static bool graphics(HWND window) {
    g.window = window;
    IDXGIDevice *dx = NULL;
    IDXGIAdapter *adapter = NULL;
    DXGI_ADAPTER_DESC desc;
    ID3DBlob *vs = NULL, *ps = NULL;
    D3D11_SAMPLER_DESC sampler = {0};
    sampler.Filter = D3D11_FILTER_MIN_MAG_MIP_LINEAR;
    sampler.AddressU = sampler.AddressV = sampler.AddressW = D3D11_TEXTURE_ADDRESS_CLAMP;
    sampler.MaxLOD = D3D11_FLOAT32_MAX;
    sampler.ComparisonFunc = D3D11_COMPARISON_NEVER;
    D3D11_RASTERIZER_DESC rast = {0};
    rast.FillMode = D3D11_FILL_SOLID;
    rast.CullMode = D3D11_CULL_NONE;
    rast.DepthClipEnable = TRUE;
    rast.ScissorEnable = TRUE;
    static const char shader[] =
        "struct Out { float4 pos:SV_Position; float2 uv:TEXCOORD; };"
        "Out vertex(uint i:SV_VertexID){Out o; o.uv=float2((i<<1)&2,i&2);"
        "o.pos=float4(o.uv*float2(2,-2)+float2(-1,1),0,1);return o;}"
        "Texture2D image; SamplerState linearSampler;"
        "float4 pixel(Out i):SV_Target{return float4(image.Sample(linearSampler,i.uv).rgb,1);}";
    open_device();
    RECT area;
    bool ok = g.dev && GetClientRect(window,&area) &&
        SUCCEEDED(ID3D11Device_QueryInterface(g.dev,&IID_ID3D11Device1,(void **)&g.dev1)) &&
        SUCCEEDED(ID3D11DeviceContext_QueryInterface(g.ctx,&IID_ID3D11DeviceContext1,(void **)&g.ctx1)) &&
        SUCCEEDED(ID3D11Device_QueryInterface(g.dev,&IID_IDXGIDevice,(void **)&dx)) &&
        SUCCEEDED(IDXGIDevice_GetAdapter(dx,&adapter)) && SUCCEEDED(IDXGIAdapter_GetDesc(adapter,&desc)) &&
        SUCCEEDED(IDXGIAdapter_GetParent(adapter,&IID_IDXGIFactory2,(void **)&g.factory)) &&
        SUCCEEDED(DCompositionCreateDevice((IUnknown *)dx,&iid_device,(void **)&g.composition)) &&
        SUCCEEDED(g.composition->v->CreateTargetForHwnd(g.composition,window,FALSE,&g.target)) &&
        SUCCEEDED(g.composition->v->CreateVisual(g.composition,&g.visual)) &&
        SUCCEEDED(D3DCompile(shader,sizeof shader-1,NULL,NULL,NULL,"vertex","vs_4_0",0,0,&vs,NULL)) &&
        SUCCEEDED(D3DCompile(shader,sizeof shader-1,NULL,NULL,NULL,"pixel","ps_4_0",0,0,&ps,NULL)) &&
        SUCCEEDED(ID3D11Device_CreateVertexShader(g.dev,ID3D10Blob_GetBufferPointer(vs),ID3D10Blob_GetBufferSize(vs),NULL,&g.vs)) &&
        SUCCEEDED(ID3D11Device_CreatePixelShader(g.dev,ID3D10Blob_GetBufferPointer(ps),ID3D10Blob_GetBufferSize(ps),NULL,&g.ps)) &&
        SUCCEEDED(ID3D11Device_CreateSamplerState(g.dev,&sampler,&g.linear)) &&
        SUCCEEDED(ID3D11Device_CreateRasterizerState(g.dev,&rast,&g.scissor)) &&
        resize(max(1,area.right),max(1,area.bottom));
    if (ok) memcpy(&g.luid,&desc.AdapterLuid,8);
    DROP(vs); DROP(ps); DROP(adapter); DROP(dx);
    return ok;
}

static void destroy_graphics(void) {
    if (g.ctx) ID3D11DeviceContext_ClearState(g.ctx);
    if (g.target) g.target->v->SetRoot(g.target,NULL);
    if (g.composition) g.composition->v->Commit(g.composition);
    DROP(g.back); DROP(g.chain); DROP(g.visual); DROP(g.target); DROP(g.composition);
    DROP(g.scissor); DROP(g.linear); DROP(g.ps); DROP(g.vs); DROP(g.factory);
    DROP(g.ctx1); DROP(g.ctx); DROP(g.dev1); DROP(g.dev);
    g=(Graphics){0};
}

typedef struct {
    ID3D11Texture2D *tex;
    ID3D11ShaderResourceView *view;
    UINT w,h;
} Picture;
static void discard(Picture *p) {
    DROP(p->view); DROP(p->tex);
    p->w=p->h=0;
}

static bool image(Picture *p,UINT w,UINT h) {
    if (p->view && p->w==w && p->h==h) return true;
    discard(p);
    D3D11_TEXTURE2D_DESC d={w,h,1,1,DXGI_FORMAT_B8G8R8A8_UNORM,{1,0},D3D11_USAGE_DEFAULT,
        D3D11_BIND_SHADER_RESOURCE,0,0};
    if (FAILED(ID3D11Device_CreateTexture2D(g.dev,&d,NULL,&p->tex)) ||
        FAILED(ID3D11Device_CreateShaderResourceView(g.dev,(ID3D11Resource *)p->tex,NULL,&p->view))) {
        discard(p);
        return false;
    }
    p->w=w; p->h=h;
    return true;
}

static RECT intersect_rect(RECT a,RECT b) {
    RECT o={a.left>b.left?a.left:b.left, a.top>b.top?a.top:b.top,
            a.right<b.right?a.right:b.right, a.bottom<b.bottom?a.bottom:b.bottom};
    return o;
}

static void draw(Picture *p,RECT r,RECT clip) {
    if (!p->view) return;
    RECT bounds={0,0,(LONG)g.width,(LONG)g.height};
    D3D11_RECT sc=intersect_rect(clip,bounds);
    if (sc.left>=sc.right || sc.top>=sc.bottom) return;
    float w=(float)(r.right-r.left),h=(float)(r.bottom-r.top);
    float fit=fminf(w/p->w,h/p->h);
    D3D11_VIEWPORT vp={r.left+(w-fit*p->w)*.5f,r.top+(h-fit*p->h)*.5f,fit*p->w,fit*p->h,0,1};
    ID3D11DeviceContext_RSSetScissorRects(g.ctx,1,&sc);
    ID3D11DeviceContext_RSSetViewports(g.ctx,1,&vp);
    ID3D11DeviceContext_PSSetShaderResources(g.ctx,0,1,&p->view);
    ID3D11DeviceContext_Draw(g.ctx,3,0);
    ID3D11ShaderResourceView *none = NULL;
    ID3D11DeviceContext_PSSetShaderResources(g.ctx,0,1,&none);
}

static void rect(RECT r,UINT rgb) {
    if (r.left>=r.right || r.top>=r.bottom) return;
    float colour[]={((rgb>>16)&255)/255.f,((rgb>>8)&255)/255.f,(rgb&255)/255.f,1};
    ID3D11DeviceContext1_ClearView(g.ctx1,(ID3D11View *)g.back,colour,&r,1);
}

typedef struct {
    IDXGIKeyedMutex *key;
    ID3D11Texture2D *tex;
    BYTE *section;
} Slot;
typedef struct {
    HANDLE pipe, broker;
    DWORD pid;
    uint64_t revision, blackout, generation, deadline, retry;
    unsigned backoff;
    char buf[65536];
    size_t used;
    bool offered, ready, showing, fresh;
    BYTE ticket[24];
    UINT count, w, h;
    Slot slots[MAX_SLOTS];
    Picture front;
} Feed;

static void withdraw(Feed *f) {
    if (f->broker) CloseHandle(f->broker);
    f->broker=NULL;
    for (UINT i=0;i<MAX_SLOTS;i++) {
        Slot *s=&f->slots[i];
        DROP(s->key); DROP(s->tex);
        if (s->section) UnmapViewOfFile(s->section);
        s->section=NULL;
    }
    f->generation=0;
    f->ready=f->showing=false;
    discard(&f->front);
}
static void disconnect(Feed *f) {
    withdraw(f);
    if (f->pipe) CloseHandle(f->pipe);
    f->pipe=NULL;
    f->offered=false;
    f->fresh=false;
    f->used=0;
}

static bool import(Feed *f,HANDLE handle,UINT kind,Slot *s) {
    if (kind==2) {
        s->section=MapViewOfFile(handle,FILE_MAP_READ,0,0,(size_t)f->w*f->h*4);
        return s->section!=NULL;
    }
    if (kind!=1 || FAILED(ID3D11Device1_OpenSharedResource1(g.dev1,handle,&IID_ID3D11Texture2D,(void **)&s->tex)))
        return false;
    D3D11_TEXTURE2D_DESC d;
    ID3D11Texture2D_GetDesc(s->tex,&d);
    return d.Width==f->w && d.Height==f->h && d.Format==DXGI_FORMAT_B8G8R8A8_UNORM &&
        d.ArraySize==1 && d.MipLevels==1 && d.SampleDesc.Count==1 &&
        SUCCEEDED(ID3D11Texture2D_QueryInterface(s->tex,&IID_IDXGIKeyedMutex,(void **)&s->key));
}

// A single-use ticket goes to the server PID that issued the subscription.
// Read the complete broker reply before consuming any queued frame messages.
static bool redeem(Feed *f) {
    if (GetTickCount64()>f->deadline) return false;
    DWORD n=0;
    if (!f->broker) {
        char path[96];
        int len=snprintf(path,sizeof path,"\\\\.\\pipe\\isocast-ring-%lu",f->pid);
        DWORD pid;
        f->broker=ish_channel(path,(size_t)len,f->pid,&pid);
        if (!f->broker) return true;
        if (!WriteFile(f->broker,f->ticket,24,&n,NULL) || n!=24) return false;
    }
    struct { UINT count, kind; uint64_t luid, handles[MAX_SLOTS]; } reply;
    if (!ReadFile(f->broker,&reply,sizeof reply,&n,NULL)) return GetLastError()==ERROR_NO_DATA;
    CloseHandle(f->broker);
    f->broker=NULL;
    if (n!=sizeof reply || reply.count>MAX_SLOTS) return false;
    bool ok=reply.count==f->count && (reply.kind==2 || reply.luid==g.luid);
    for (UINT i=0;i<reply.count;i++) {
        HANDLE h=(HANDLE)(uintptr_t)reply.handles[i];
        if (ok) ok=import(f,h,reply.kind,&f->slots[i]);
        CloseHandle(h);
    }
    f->ready=ok && image(&f->front,f->w,f->h);
    return f->ready;
}

static bool show(Feed *f,UINT i,bool covered) {
    Slot *s=&f->slots[i];
    if (!covered) {
        if (s->section) {
            ID3D11DeviceContext_UpdateSubresource(g.ctx,(ID3D11Resource *)f->front.tex,0,NULL,s->section,4*f->w,0);
        } else {
            HRESULT hr=IDXGIKeyedMutex_AcquireSync(s->key,0,0);
            if (hr==S_OK) {
                ID3D11DeviceContext_CopyResource(g.ctx,(ID3D11Resource *)f->front.tex,(ID3D11Resource *)s->tex);
                if (FAILED(IDXGIKeyedMutex_ReleaseSync(s->key,0))) return false;
            } else if (hr==WAIT_TIMEOUT) goto release;
            else return false;
        }
        f->showing=true;
        f->fresh=true;
    }
release:;
    char line[112];
    int len=snprintf(line,sizeof line,"{\"release\":{\"generation\":%llu,\"slot\":%u}}\n",
                     (unsigned long long)f->generation,i);
    DWORD sent;
    return WriteFile(f->pipe,line,(DWORD)len,&sent,NULL) && sent==(DWORD)len;
}

// Only read the fixed scalar fields of the daemon's compact line protocol.
// zoomed items and release metadata are deliberately opaque to the renderer.
static bool number(const char *line,const char *key,uint64_t *out) {
    const char *p=strstr(line,key);
    if (!p) return false;
    p+=strlen(key);
    if (*p<'0' || *p>'9') return false;
    uint64_t value=0;
    while (*p>='0' && *p<='9') {
        unsigned digit=(unsigned)(*p++-'0');
        if (value>(UINT64_MAX-digit)/10) return false;
        value=value*10+digit;
    }
    *out=value;
    return *p==',' || *p=='}';
}
static int digit(char c) {
    if (c>='0' && c<='9') return c-'0';
    if (c>='a' && c<='f') return c-'a'+10;
    if (c>='A' && c<='F') return c-'A'+10;
    return -1;
}
static bool message(Feed *f,const char *line,bool covered,bool hide_covered) {
    if (!f->offered) {
        char check[80];
        snprintf(check,sizeof check,"\"service\":\"isocast-ring-%lu\"",f->pid);
        f->offered=strstr(line,check) && strstr(line,"\"transport\":\"dxgi-nt\"");
        return f->offered;
    }
    uint64_t gen,i,w,h;
    if (!number(line,"\"generation\":",&gen) || !gen) return false;
    if (!strncmp(line,"{\"frame\":",9)) {
        if (gen!=f->generation || !number(line,"\"slot\":",&i) || i>=f->count || !f->ready) return false;
        bool frame_cov=hide_covered && strstr(line,"\"covered\":true")!=NULL;
        if (frame_cov) { f->showing=false; f->fresh=false; }
        return show(f,(UINT)i,covered || frame_cov);
    }
    if (strncmp(line,"{\"ring\":",8) || !number(line,"\"width\":",&w) || !number(line,"\"height\":",&h) ||
        !number(line,"\"slots\":",&i) || i<2 || i>MAX_SLOTS || !w || !h || w>8192 || h>8192 || w*h*i>67108864)
        return false;
    const char *p=strstr(line,"\"token\":\"");
    if (!p || strlen(p+=9)<33 || p[32]!='"') return false;
    withdraw(f);
    for (unsigned j=0;j<16;j++) {
        int a=digit(p[2*j]),b=digit(p[2*j+1]);
        if (a<0 || b<0) return false;
        f->ticket[j]=(BYTE)(16*a+b);
    }
    memcpy(f->ticket+16,&g.luid,8);
    f->generation=gen; f->count=(UINT)i; f->w=(UINT)w; f->h=(UINT)h;
    f->deadline=GetTickCount64()+1500;
    return true;
}
static bool pump(Feed *f,const Request *r,bool hide_covered) {
    if (!f->pipe) {
        f->pipe=ish_channel(r->socket,strlen(r->socket),0,&f->pid);
        if (!f->pipe) return false;
        DWORD n=(DWORD)strlen(r->line),sent;
        if (!WriteFile(f->pipe,r->line,n,&sent,NULL) || sent!=n) return false;
        f->deadline=GetTickCount64()+4000;
    }
    if (!f->generation && GetTickCount64()>f->deadline) return false;
    for (unsigned budget=0;budget<16;budget++) {
        if (f->generation && !f->ready) {
            if (!redeem(f)) return false;
            if (!f->ready) return true;
            f->backoff=0;
        }
        char *nl=memchr(f->buf,'\n',f->used);
        if (!nl) {
            DWORD got;
            if (f->used==sizeof f->buf) return false;
            if (!ReadFile(f->pipe,f->buf+f->used,(DWORD)(sizeof f->buf-f->used),&got,NULL))
                return GetLastError()==ERROR_NO_DATA;
            if (!got) return false;
            f->used+=got;
            continue;
        }
        *nl=0;
        if (!message(f,f->buf,r->covered,hide_covered)) return false;
        size_t len=(size_t)(nl+1-f->buf);
        f->used-=len;
        memmove(f->buf,nl+1,f->used);
    }
    return true;
}
static void update_feed(Feed *f,const Request *r,bool hide_covered) {
    if (f->revision!=r->revision) {
        disconnect(f);
        f->revision=r->revision;
        f->retry=0; f->backoff=0;
    }
    if (f->blackout!=r->blackout || r->covered) {
        f->showing=false;
        f->fresh=false;
        f->blackout=r->blackout;
    }
    if (!r->socket[0] || GetTickCount64()<f->retry) return;
    if (!pump(f,r,hide_covered)) {
        disconnect(f);
        f->backoff=f->backoff?min(3000,2*f->backoff):100;
        f->retry=GetTickCount64()+f->backoff;
    }
}

typedef struct {
    const BYTE *mem;
    WCHAR name[40];
    uint64_t retry, seq, last, clips[ROWS], until[ROWS];
    float db[ROWS][4];
    UINT count;
} Meters;

static void unmap(Meters *m) {
    if (m->mem) UnmapViewOfFile(m->mem);
    memset(m,0,sizeof *m);
}

static const BYTE *open_meters(const WCHAR *name) {
    HANDLE h=OpenFileMappingW(FILE_MAP_READ|READ_CONTROL,FALSE,name);
    if (!h) return NULL;
    const BYTE *mem=ish_owned_map(h)?MapViewOfFile(h,FILE_MAP_READ,0,0,64+4096):NULL;
    CloseHandle(h);
    return mem;
}
static uint64_t word(const BYTE *p) {
    return atomic_load_explicit((const _Atomic uint64_t *)p,memory_order_acquire);
}
static UINT u32(const BYTE *p) {
    UINT n;
    memcpy(&n,p,4);
    return n;
}
static void sample(Meters *m,const Scene *s,uint64_t now) {
    if (wcscmp(s->meter,m->name)) {
        unmap(m);
        wcscpy(m->name,s->meter);
    }
    if (!*m->name) return;
    if (!m->mem && now>=m->retry) {
        m->mem=open_meters(m->name);
        m->retry=now+500;
    }
    const BYTE *p=m->mem;
    if (!p) return;
    if (word(p+32) || (m->last && now-m->last>1000)) {
        unmap(m);
        return;
    }
    if (atomic_load_explicit((const _Atomic UINT *)p,memory_order_acquire)!=0x314d4853 ||
        p[4]!=1 || u32(p+8)!=4096) return;
    for (int k=0;k<4;k++) {
        uint64_t seq=word(p+16);
        if (seq==m->seq) return;
        if (seq&1) continue;
        UINT n=atomic_load_explicit((const _Atomic UINT *)(p+12),memory_order_relaxed);
        if (n<32 || n>4096) continue;
        BYTE buf[4096];
        for (UINT j=0;j<n;j+=8) {
            uint64_t v=word(p+64+j);
            memcpy(buf+j,&v,8);
        }
        atomic_thread_fence(memory_order_acquire);
        if (seq!=word(p+16)) continue;
        uint64_t rows=(uint64_t)u32(buf+24)+u32(buf+28);
        if (memcmp(buf,"AGM1",4) || rows>ROWS || 32+44*rows>n) return;
        m->count=(UINT)rows;
        for (UINT i=0;i<m->count;i++) {
            const BYTE *row=buf+32+44*i;
            for (UINT j=0;j<4;j++) {
                float v;
                memcpy(&v,row+4*j,4);
                m->db[i][j]=v>1e-6f && isfinite(v)?20*log10f(v):-120;
            }
            uint64_t clips;
            memcpy(&clips,row+36,8);
            if (clips>m->clips[i]) m->until[i]=now+1500;
            m->clips[i]=clips;
        }
        m->seq=seq; m->last=now;
        return;
    }
}
static void meter(const Meters *m,RECT r,RECT clip,Place p,bool demo,uint64_t now) {
    bool day=(p.look&2)!=0, up=r.bottom-r.top>r.right-r.left;
    int length=up?r.bottom-r.top:r.right-r.left, thick=((up?r.right-r.left:r.bottom-r.top)-1)/2;
    bool over=p.row<ROWS && now<m->until[p.row];
    rect(intersect_rect(r,clip),over?0x782f2d:day?0xd9d9da:0x202023);
    if (thick<1) return;
    static const UINT ink[2][3]={{0x64ca86,0xf1bd53,0xf36560},{0x18864b,0xb78014,0xcd3935}};
    for (int c=0;c<2;c++) {
        for (int layer=0;layer<2;layer++) {
            float v=p.row<m->count?m->db[p.row][2*layer+c]:-120;
            if (demo) v=-13-7*layer+6*sinf(now*.0023f+c*.7f+p.row*2);
            int n=(int)roundf(length*fminf(1,fmaxf(0,(v+60)/60)));
            int edges[]={0,length*48/60,length*57/60,length};
            for (int i=0;i<3;i++) {
                int start=edges[i],end=min(n,edges[i+1]),a=c*(thick+1);
                if (end<=start) continue;
                RECT bar=up?(RECT){r.left+a,r.bottom-end,r.left+a+thick,r.bottom-start}:
                            (RECT){r.left+start,r.top+a,r.left+end,r.top+a+thick};
                UINT colour=(p.look&1)?0x85858a:ink[day][i];
                if (!layer) colour=((colour&0xfefefe)>>1)+(day?0x717171:0x111111);
                rect(intersect_rect(bar,clip),colour);
            }
        }
    }
}

typedef struct { Picture face; uint64_t seconds; bool day; } Clock;
static void clock_face(Clock *c,const Scene *s,RECT r,Place p) {
    FILETIME ft;
    GetSystemTimeAsFileTime(&ft);
    uint64_t ms=(((uint64_t)ft.dwHighDateTime<<32)|ft.dwLowDateTime)/10000-11644473600000ULL;
    uint64_t sec=(s->base+((p.look&1) && ms>s->since ? ms-s->since : 0))/1000;
    UINT w=(UINT)(r.right-r.left),h=(UINT)(r.bottom-r.top);
    bool day=(p.look&2)!=0;
    if (!w || !h || w>2048 || h>512) return;
    if (c->face.w!=w || c->face.h!=h || sec!=c->seconds || day!=c->day) {
        BITMAPINFO info={0};
        info.bmiHeader=(BITMAPINFOHEADER){sizeof(BITMAPINFOHEADER),(LONG)w,-(LONG)h,1,32,BI_RGB,0,0,0,0,0};
        void *bits=NULL;
        HDC dc=CreateCompatibleDC(NULL);
        HBITMAP bm=CreateDIBSection(dc,&info,DIB_RGB_COLORS,&bits,NULL,0);
        HFONT font=CreateFontW(-(int)min(h,w/5),0,0,0,FW_NORMAL,FALSE,FALSE,FALSE,DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,CLIP_DEFAULT_PRECIS,ANTIALIASED_QUALITY,FIXED_PITCH,L"Martian Mono");
        if (dc && bm && font && image(&c->face,w,h)) {
            HGDIOBJ old=SelectObject(dc,bm),oldfont=SelectObject(dc,font);
            RECT area={0,0,(LONG)w,(LONG)h};
            WCHAR text[40];
            swprintf(text,ARRAYSIZE(text),L"%02llu:%02llu:%02llu",(unsigned long long)(sec/3600),
                     (unsigned long long)(sec/60%60),(unsigned long long)(sec%60));
            SetBkColor(dc,day?RGB(248,248,248):RGB(25,25,27));
            SetTextColor(dc,day?RGB(26,26,28):RGB(246,246,248));
            ExtTextOutW(dc,0,0,ETO_OPAQUE,&area,NULL,0,NULL);
            DrawTextW(dc,text,-1,&area,DT_CENTER|DT_SINGLELINE|DT_VCENTER);
            GdiFlush();
            ID3D11DeviceContext_UpdateSubresource(g.ctx,(ID3D11Resource *)c->face.tex,0,NULL,bits,w*4,0);
            SelectObject(dc,oldfont); SelectObject(dc,old);
            c->seconds=sec; c->day=day;
        }
        if (font) DeleteObject(font);
        if (bm) DeleteObject(bm);
        if (dc) DeleteDC(dc);
    }
    draw(&c->face,r,r);
}

static void sample_picture(RECT r,RECT clip,UINT picture) {
    static const UINT bars[]={0xbfbfbf,0xbfbf00,0x00bfbf,0x00bf00,0xbf00bf,0xbf0000,0x0000bf};
    if (picture!=1 && picture!=2) return;
    int n=picture==1?7:128;
    for (int j=0;j<n;j++) {
        RECT b=r;
        b.left+=j*(r.right-r.left)/n;
        b.right=r.left+(j+1)*(r.right-r.left)/n;
        rect(intersect_rect(b,clip),picture==1?bars[j]:j*0x020202u);
    }
}
static DWORD WINAPI paint(void *unused) {
    (void)unused;
    Feed feeds[3]={0};
    Meters meters={0};
    Clock clock={0};
    HANDLE events[]={stop,changed};
    ID3D11DeviceContext_IASetPrimitiveTopology(g.ctx,D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ID3D11DeviceContext_VSSetShader(g.ctx,g.vs,NULL,0);
    ID3D11DeviceContext_PSSetShader(g.ctx,g.ps,NULL,0);
    ID3D11DeviceContext_PSSetSamplers(g.ctx,0,1,&g.linear);
    ID3D11DeviceContext_RSSetState(g.ctx,g.scissor);
    do {
        AcquireSRWLockShared(&guard);
        Scene s=pending;
        ReleaseSRWLockShared(&guard);
        for (unsigned i=0;i<3;i++) update_feed(&feeds[i],&s.request[i],i!=1);
        RECT win;
        if (!GetClientRect(g.window,&win)) break;
        if (IsIconic(g.window) || win.right<=0 || win.bottom<=0 || !resize(win.right,win.bottom)) continue;
        float scale=GetDpiForWindow(g.window)/96.f;
        uint64_t now=GetTickCount64();
        uint64_t prev_meter_seq=meters.seq;
        sample(&meters,&s,now);
        bool drew_meter=false, drew_video[3]={false,false,false}, blacked_out=false;
        const float black[]={0,0,0,1};
        ID3D11DeviceContext_OMSetRenderTargets(g.ctx,1,&g.back,NULL);
        ID3D11DeviceContext_ClearRenderTargetView(g.ctx,g.back,black);
        for (unsigned i=1;i<LIMIT;i++) {
            Place p=s.slots[i];
            if (!p.visible) continue;
            RECT r={lroundf(scale*p.x),lroundf(scale*p.y),lroundf(scale*(p.x+p.w)),lroundf(scale*(p.y+p.h))};
            if (r.left>=r.right || r.top>=r.bottom) continue;
            if (i>=METERS) {
                RECT bounds={0,0,(LONG)g.width,(LONG)g.height};
                RECT clip=intersect_rect(r,bounds);
                if (p.clipped) {
                    RECT c={lroundf(scale*p.cx),lroundf(scale*p.cy),lroundf(scale*(p.cx+p.cw)),lroundf(scale*(p.cy+p.ch))};
                    clip=intersect_rect(clip,c);
                }
                if (clip.left>=clip.right || clip.top>=clip.bottom) continue;
                meter(&meters,r,clip,p,s.demo,now);
                drew_meter=true;
            }
            else if (i==CLOCK_SLOT) clock_face(&clock,&s,r,p);
            else if (i<=3) {
                RECT bounds={0,0,(LONG)g.width,(LONG)g.height};
                RECT clip=intersect_rect(r,bounds);
                if (p.clipped) {
                    RECT c={lroundf(scale*p.cx),lroundf(scale*p.cy),lroundf(scale*(p.cx+p.cw)),lroundf(scale*(p.cy+p.ch))};
                    clip=intersect_rect(clip,c);
                }
                if (clip.left>=clip.right || clip.top>=clip.bottom) continue;
                rect(clip,0x000000u);
                if (!s.request[i-1].covered) {
                    if (feeds[i-1].showing) { draw(&feeds[i-1].front,r,clip); drew_video[i-1]=true; }
                    else if (!s.request[i-1].socket[0]) sample_picture(r,clip,p.row);
                }
            }
        }
        // An in-flight render must not restore pixels cleared by a Cover cut.
        AcquireSRWLockShared(&guard);
        for (unsigned i=0;i<3;i++)
            if (pending.request[i].blackout!=s.request[i].blackout || pending.request[i].revision!=s.request[i].revision) {
                ID3D11DeviceContext_ClearRenderTargetView(g.ctx,g.back,black);
                blacked_out=true;
            }
        HRESULT hr=IDXGISwapChain1_Present(g.chain,0,DXGI_PRESENT_DO_NOT_WAIT);
        ReleaseSRWLockShared(&guard);
        if (SUCCEEDED(hr)) {
            atomic_fetch_add(&ticks,1);
            for (unsigned i=0;i<3;i++) {
                if (blacked_out) {
                    feeds[i].fresh=false;
                } else if (feeds[i].fresh && drew_video[i]) {
                    feeds[i].fresh=false;
                    ish_trace_push(ISH_TRACE_VIDEO,i+1u);
                }
            }
            if (!blacked_out && drew_meter && ((meters.seq!=0 && meters.seq!=prev_meter_seq) || s.demo))
                ish_trace_push(ISH_TRACE_METER,0u);
        }
        else if (hr!=DXGI_ERROR_WAS_STILL_DRAWING) break;
    } while (WaitForMultipleObjects(2,events,FALSE,15)!=WAIT_OBJECT_0);
    for (unsigned i=0;i<3;i++) disconnect(&feeds[i]);
    discard(&clock.face); unmap(&meters);
    return 0;
}

static WCHAR font_file[4096];
void ish_detach(void) {
    if (thread) { SetEvent(stop); WaitForSingleObject(thread,INFINITE); CloseHandle(thread); }
    if (stop) CloseHandle(stop);
    if (changed) CloseHandle(changed);
    thread=stop=changed=NULL;
    if (*font_file) RemoveFontResourceExW(font_file,FR_PRIVATE,NULL);
    *font_file=0;
    destroy_graphics();
    memset(&pending,0,sizeof pending);
    atomic_store_explicit(&trace_on,0u,memory_order_release);
    AcquireSRWLockExclusive(&trace_guard);
    free(trace_buf); trace_buf=NULL; trace_head=trace_len=trace_dropped=0;
    ReleaseSRWLockExclusive(&trace_guard);
}

uint32_t ish_attach(uint64_t host,const char *fonts,size_t n) {
    HWND window=blood_win_hwnd_for_host(host);
    if (!window || thread) return 0;
    ish_desktop_window(window);
    // The shell's fallback HWND swap chain is opaque. Keep its stills there.
    if (!(GetWindowLongPtrW(window,GWL_EXSTYLE)&WS_EX_NOREDIRECTIONBITMAP) || !graphics(window)) {
        destroy_graphics();
        return 0;
    }
    int k=n && n<16384?MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,fonts,(int)n,font_file,4050):0;
    if (k) {
        wcscpy(font_file+k,L"\\MartianMono-ExtraLight.ttf");
        if (!AddFontResourceExW(font_file,FR_PRIVATE,NULL)) *font_file=0;
    }
    atomic_store(&ticks,0);
    stop=CreateEventW(NULL,TRUE,FALSE,NULL);
    changed=CreateEventW(NULL,FALSE,FALSE,NULL);
    if (stop && changed) thread=CreateThread(NULL,0,paint,NULL,0,NULL);
    if (!thread) { ish_detach(); return 0; }
    return 1;
}

uint64_t ish_ticks(void) { return atomic_load(&ticks); }
void ish_trace_enable(uint32_t on) {
    AcquireSRWLockExclusive(&trace_guard);
    if (on) {
        if (!trace_buf) trace_buf=calloc(ISH_TRACE_CAP,sizeof(IshTraceEv));
        trace_head=trace_len=trace_dropped=0;
        atomic_store_explicit(&trace_on,trace_buf?1u:0u,memory_order_release);
    } else {
        atomic_store_explicit(&trace_on,0u,memory_order_release);
        free(trace_buf); trace_buf=NULL; trace_head=trace_len=trace_dropped=0;
    }
    ReleaseSRWLockExclusive(&trace_guard);
}
uint32_t ish_trace_drain(uint64_t *out,size_t out_len) {
    if (!out || out_len<2u) return 0u;
    size_t cap=out_len/2u;
    uint32_t n=0u;
    AcquireSRWLockExclusive(&trace_guard);
    if (trace_buf) {
        while (n<cap && trace_len>0u) {
            IshTraceEv ev=trace_buf[trace_head];
            trace_head=(trace_head+1u)%ISH_TRACE_CAP;
            trace_len--;
            out[n*2u]=ev.tag; out[n*2u+1u]=ev.t_ns; n++;
        }
        if (n<cap && trace_dropped>0u) {
            out[n*2u]=(uint64_t)ISH_TRACE_DROPPED|((uint64_t)trace_dropped<<8);
            out[n*2u+1u]=blood_ui_now_ns();
            trace_dropped=0u; n++;
        }
    }
    ReleaseSRWLockExclusive(&trace_guard);
    return n;
}
uint32_t ish_display_hz(void) {
    HMONITOR mon=g.window?MonitorFromWindow(g.window,MONITOR_DEFAULTTOPRIMARY):NULL;
    MONITORINFOEXW mi; memset(&mi,0,sizeof mi); mi.cbSize=sizeof mi;
    DEVMODEW dm; memset(&dm,0,sizeof dm); dm.dmSize=sizeof dm;
    if (mon && GetMonitorInfoW(mon,(MONITORINFO *)&mi) &&
        EnumDisplaySettingsW(mi.szDevice,ENUM_CURRENT_SETTINGS,&dm) && dm.dmDisplayFrequency>1)
        return (uint32_t)dm.dmDisplayFrequency;
    return 60u;
}
uint32_t ish_meter_source(const char *s,size_t n) {
    WCHAR path[40]=L"Local\\";
    if (n && (n<2 || n>31 || s[0]!='/' || memchr(s,0,n) || memchr(s+1,'/',n-1) || memchr(s,'\\',n) ||
        !MultiByteToWideChar(CP_UTF8,MB_ERR_INVALID_CHARS,s+1,(int)n-1,path+6,33))) return 0;
    const BYTE *mem=n?open_meters(path):NULL;
    if (mem) UnmapViewOfFile(mem);
    AcquireSRWLockExclusive(&guard);
    pending.demo=!n;
    wcscpy(pending.meter,n?path:L"");
    ReleaseSRWLockExclusive(&guard);
    return !n || mem!=NULL;
}

void ish_video(UINT i,UINT picture) {
    if (!i || i>3) return;
    AcquireSRWLockExclusive(&guard);
    pending.slots[i].row=picture;
    ReleaseSRWLockExclusive(&guard);
}
void ish_meter(UINT i,UINT row,UINT look) {
    if (i<METERS || i>=LIMIT) return;
    AcquireSRWLockExclusive(&guard);
    pending.slots[i].row=row; pending.slots[i].look=look;
    ReleaseSRWLockExclusive(&guard);
}
void ish_timer(UINT i,UINT look,uint64_t base,uint64_t since) {
    if (i!=CLOCK_SLOT) return;
    AcquireSRWLockExclusive(&guard);
    pending.slots[i].look=look;
    pending.base=base; pending.since=since;
    ReleaseSRWLockExclusive(&guard);
}
void ish_sync_begin(void) {
    AcquireSRWLockExclusive(&guard);
    for (unsigned i=0;i<LIMIT;i++) { pending.slots[i].visible=false; pending.slots[i].clipped=false; }
}
void ish_place(UINT i,float x,float y,float w,float h,float radius,UINT visible) {
    (void)radius; // The topmost shell cuts the rounded hole.
    if (i>=LIMIT || !visible || !(w>0 && w<=16384 && h>0 && h<=16384 && fabsf(x)<32768 && fabsf(y)<32768)) return;
    Place *p=&pending.slots[i];
    p->x=x; p->y=y; p->w=w; p->h=h; p->visible=true; p->clipped=false;
}
void ish_clip(UINT i,float x,float y,float w,float h,UINT on) {
    if (i>=LIMIT) return;
    Place *p=&pending.slots[i];
    if (!on) { p->clipped=false; return; }
    if (!(w>0 && w<=16384 && h>0 && h<=16384 && fabsf(x)<32768 && fabsf(y)<32768)) { p->visible=false; return; }
    p->cx=x; p->cy=y; p->cw=w; p->ch=h; p->clipped=true;
}
void ish_sync_end(void) {
    ReleaseSRWLockExclusive(&guard);
    SetEvent(changed);
}
UINT ish_feed(UINT i,const char *socket,size_t n,const char *line,size_t len) {
    if (!i || i>3 || !n || n>=sizeof pending.request[0].socket || len<2 || len>=sizeof pending.request[0].line ||
        memchr(socket,0,n) || memchr(line,0,len) || line[len-1]!='\n') return 0;
    AcquireSRWLockExclusive(&guard);
    Request *r=&pending.request[i-1];
    if (strlen(r->socket)!=n || memcmp(r->socket,socket,n) || strlen(r->line)!=len || memcmp(r->line,line,len)) {
        memcpy(r->socket,socket,n); r->socket[n]=0;
        memcpy(r->line,line,len); r->line[len]=0;
        r->revision++;
        SetEvent(changed);
    }
    ReleaseSRWLockExclusive(&guard);
    return 1;
}
void ish_feed_close(UINT i) {
    if (!i || i>3) return;
    AcquireSRWLockExclusive(&guard);
    Request *r=&pending.request[i-1];
    if (*r->socket) { *r->socket=0; r->revision++; SetEvent(changed); }
    ReleaseSRWLockExclusive(&guard);
}
void ish_feed_cover(UINT i,UINT on) {
    if (!i || i>3) return;
    AcquireSRWLockExclusive(&guard);
    Request *r=&pending.request[i-1];
    if (r->covered!=!!on) { r->covered=!!on; r->blackout++; SetEvent(changed); }
    ReleaseSRWLockExclusive(&guard);
}
