// Private to the platform adapters. All records are little endian. Only the
// reader owns the process, parser and page clock. Publication swaps a single
// completed image; the compositor never reads or waits on a pipe.
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <math.h>
#include <stdio.h>
#define WEB_COUNT 32
#define HISTORY (48000 * 12)
#define BEAT_NS INT64_C(10000000000)
enum { WEB_RELOAD=1, WEB_UNLOAD=2, WEB_LOAD=3, WEB_STOP=4, WEB_GAP=5, WEB_MESSAGE=6, WEB_LAG=7 };
typedef struct {
    int64_t next, anchor, arrival, lagging;
    int64_t from, until, best, best_at;
    uint64_t wall, last, best_wall;
    unsigned window, healthy;
    uint32_t rate, phase;
    float prev[2];
    bool primed, timed, clamped, dropping;
} BrowserAudioStamper;

typedef struct { int64_t from, until; } WebGap;
typedef struct { int64_t where; float l,r; } Stereo;
typedef struct {
    WebLock lock;
    WebThread thread;
    uint32_t w,h,fps,options;
    int64_t start_ns, origin, stamp, last_stamp;
    unsigned offset;
    char *line;
    size_t length;
    unsigned char *image;
    Stereo *pcm;
    BrowserAudioStamper clock;
    WebGap gaps[16];
    unsigned head, count, reloads;
    uint8_t message[4096];
    size_t message_len;
    int64_t healthy_since, lag_ema, av_lag, pcm_lag;
    unsigned lag_n;
    bool started, loaded, stopped, failed, has_pcm_lag;
} Web;
static Web pages[WEB_COUNT];
static int64_t web_now(void);
static int64_t web_wall(void);
static bool web_start(Web *p);
static void web_join(Web *p);
static void web_run(Web *p);
static void web_lock(Web *p);
static void web_unlock(Web *p);
static bool web_try(Web *p);
static void web_init(Web *p);
static void web_destroy(Web *p);
static void web_delay(unsigned ms);
static bool web_session(Web *p);
static uint32_t get32(const uint8_t *s) {
    return (uint32_t)s[0] | (uint32_t)s[1]<<8 | (uint32_t)s[2]<<16 | (uint32_t)s[3]<<24;
}
static int64_t frame_pos(int64_t ns) { return ns/1000000*48 + ns%1000000*48/1000000; }
static float sample_at(const uint8_t *d) {
    float x;
    memcpy(&x,d,sizeof x);
    return isfinite(x) ? fminf(64,fmaxf(-64,x)) : 0;
}

// Times below are measured in mixer samples. Pair the monotonic header
// arrival with the page wall clock; a burst of IPC reads is not a burst of
// simultaneous samples. Only continuous loss counts as a dropout.
static int64_t earlier(int64_t a,int64_t b) { return a<b?a:b; }
static int64_t later(int64_t a,int64_t b) { return a>b?a:b; }
static void web_gap(Web *p,int64_t from,int64_t until) {
    if (until<=from) return;
    web_lock(p);
    if (p->count<16) {
        p->gaps[(p->head+p->count)%16]=(WebGap){from,until};
        p->count++;
    }
    web_unlock(p);
}
static void web_finish(Web *p) {
    BrowserAudioStamper *s=&p->clock;
    if (s->dropping) web_gap(p,s->from,earlier(s->until,frame_pos(web_now()-p->start_ns)));
    memset(s,0,sizeof *s);
}
static void web_anchor(BrowserAudioStamper *s,uint64_t end,int64_t at) {
    s->wall=end; s->anchor=at; s->window=0; s->healthy=0;
}
static int64_t web_stamp(Web *p,int64_t now,int64_t count,uint64_t end,
                         bool timed,bool resumed,int64_t wall) {
    BrowserAudioStamper *s=&p->clock;
    const int64_t floor=now-9360, resync=7200;
    int64_t at=now-count;
    if (!timed) {
        s->timed=false;
        if (s->primed && at-s->arrival<resync) {
            if ((s->next<floor && at>=floor) || at-s->next>=resync) {
                if (!s->dropping) web_gap(p,s->next,at);
            } else if (s->next-at<resync) at=s->next;
        }
    } else {
        int64_t skew=end<=INT64_MAX?(int64_t)end-wall:INT64_MAX;
        bool valid=skew>=-2000000 && skew<=250000;
        int64_t ceiling=now+later(0,earlier(245000,skew)+5000)*48/1000;
        int64_t max_at=ceiling-count;
        int64_t anchored=now+(valid?skew*48/1000:0);
        bool reset=!s->timed || end<s->last || end-s->wall>=UINT64_C(86400000000);
        if (!reset && resumed && end-s->last>1000000u+(uint64_t)count*1000/48) reset=true;
        if (reset) {
            web_anchor(s,end,anchored);
            s->clamped=false;
        } else if (!resumed && valid) {
            // The least delayed of 64 observations tracks long-term drift
            // without converting ordinary delivery jitter into silence.
            if (s->clamped) {
                s->healthy=anchored>=floor+count+960?s->healthy+1:0;
                if (s->healthy>=64) { s->clamped=false; s->window=0; }
            }
            if (!s->clamped) {
                if (!s->window || skew>s->best) {
                    s->best=skew; s->best_wall=end; s->best_at=anchored;
                }
                if (++s->window==64) web_anchor(s,s->best_wall,s->best_at);
            }
        }
        s->timed=true;
        s->last=end;
        int64_t target=s->anchor+(int64_t)(end-s->wall)*48/1000;
        if (target>ceiling) { s->anchor-=target-ceiling; target=ceiling; }
        at=target-count;
        if (at<floor) {
            if (resumed) { s->clamped=false; s->healthy=0; }
            if (!s->clamped) {
                if (!s->dropping) {
                    s->dropping=true;
                    s->lagging=now;
                    s->from=resumed || !s->primed?at:s->next;
                    s->until=s->from;
                }
                s->until=later(s->until,at)+count;
                if (now-s->lagging<48000) return INT64_MIN;
            }
            at=earlier(max_at,later(floor,s->primed?s->next:floor));
            if (!s->dropping && s->primed) web_gap(p,s->next,at);
            web_anchor(s,end,at+count);
            s->clamped=true;
        } else if (reset || resumed || s->dropping) {
            if (s->primed) at=earlier(max_at,later(s->next,at));
            if (reset) web_anchor(s,end,at+count);
        } else if (s->primed) {
            if (s->next<floor || at-s->next>=resync) web_gap(p,s->next,at);
            else if (s->next-at<resync) at=earlier(s->next,max_at+384);
        }
    }
    if (s->dropping) { web_gap(p,s->from,at); s->dropping=false; }
    s->arrival=now; s->next=at+count; s->primed=true;
    return at;
}

static void web_audio(Web *p, const uint8_t *d, size_t n, bool timed, int64_t when, int64_t wall) {
    uint32_t hz=get32(d);
    uint64_t end=timed? (uint64_t)get32(d+5) | (uint64_t)get32(d+9)<<32 : 0;
    bool resumed=timed && d[4]==1;
    n=(n-(timed?13:4))/8;
    d+=timed?13:4;
    BrowserAudioStamper *s=&p->clock;
    if (!p->pcm || !n) { web_finish(p); return; }
    if (s->rate!=hz || resumed) {
        s->rate=hz; s->phase=0;
        s->prev[0]=sample_at(d); s->prev[1]=sample_at(d+4);
    }
    int64_t frames=(int64_t)((n*48000+s->phase)/hz);
    int64_t pos=web_stamp(p,frame_pos(when-p->start_ns),frames,end,timed,resumed,wall);
    if (pos==INT64_MIN) return;
    for (size_t i=0; i<n; i++,d+=8) {
        float l=sample_at(d), r=sample_at(d+4);
        if (!(i%512)) web_lock(p);
        s->phase+=48000;
        while (s->phase>=hz) {
            s->phase-=hz;
            float t=1-(float)s->phase/48000;
            if (pos>=0) p->pcm[pos%HISTORY]=(Stereo){pos+1,s->prev[0]+(l-s->prev[0])*t,s->prev[1]+(r-s->prev[1])*t};
            pos++;
        }
        s->prev[0]=l; s->prev[1]=r;
        if ((i%512)==511 || i+1==n) web_unlock(p);
    }
}

typedef struct {
    uint8_t header[8], *body;
    size_t have, need;
    int64_t when, wall, beat;
    bool loaded, reloading;
} WebReader;
static bool tag(const WebReader *r,const char *s) { return !memcmp(r->header,s,4); }
static bool web_header(Web *p, WebReader *r) {
    size_t n=r->need=get32(r->header+4);
    if (tag(r,"REDY")) return !n;
    if (tag(r,"PAGE") || tag(r,"FAIL")) return n<=4096;
    if (tag(r,"FRAM") || tag(r,"FRMT")) return n==4u*p->w*p->h+(tag(r,"FRMT")?12:8);
    if (tag(r,"AUDI") || tag(r,"AUDT")) {
        unsigned base=tag(r,"AUDT")?13:4;
        return n>=base && (n-base)%8==0 && n-base<=2097152;
    }
    return false;
}
static bool web_body(Web *p, WebReader *r) {
    uint8_t *d=r->body;
    r->beat=web_now();
    if (tag(r,"FAIL")) return false;
    if (tag(r,"REDY")) { r->reloading=false; return true; }
    if (r->reloading) return true;
    if (tag(r,"PAGE")) {
        if (r->loaded && (p->options&2) && r->need) {
            web_lock(p);
            memcpy(p->message,d,r->need); p->message_len=r->need;
            web_unlock(p);
        }
        return true;
    }
    if (tag(r,"AUDI") || tag(r,"AUDT")) {
        bool timed=tag(r,"AUDT");
        if (get32(d)<8000 || get32(d)>192000 || (timed && d[4]>1)) return false;
        if (r->loaded) web_audio(p,d,r->need,timed,r->when,r->wall);
        return true;
    }
    if (get32(d)!=p->w || get32(d+4)!=p->h) return false;
    if (!r->loaded) return true;
    if (!p->healthy_since) p->healthy_since=r->beat;
    bool timed=tag(r,"FRMT");
    uint32_t us=timed?get32(d+8):0;
    int64_t stamp=r->when-(us>500000?500000:us)*INT64_C(1000);
    if (stamp<=p->last_stamp) stamp=p->last_stamp+1;
    p->last_stamp=stamp;
    web_lock(p);
    uint8_t *old=p->image;
    p->image=d; r->body=NULL;
    p->stamp=stamp; p->offset=timed?12:8;
    p->failed=false;
    web_unlock(p);
    free(old);
    return true;
}

static bool web_feed(Web *p, WebReader *r, const uint8_t *data, size_t size) {
    while (size) {
        if (r->have<8) {
            size_t n=8-r->have;
            if (n>size) n=size;
            memcpy(r->header+r->have,data,n);
            r->have+=n; data+=n; size-=n;
            if (r->have<8) continue;
            r->when=web_now(); r->wall=web_wall();
            if (!web_header(p,r)) return false;
            if (r->need && !(r->body=malloc(r->need))) return false;
        }
        size_t n=8+r->need-r->have;
        if (n>size) n=size;
        if (n) memcpy(r->body+r->have-8,data,n);
        r->have+=n; data+=n; size-=n;
        if (r->have==8+r->need) {
            if (!web_body(p,r)) return false;
            free(r->body); r->body=NULL; r->have=0;
        }
    }
    return true;
}

static bool web_stopped(Web *p) {
    web_lock(p); bool stop=p->stopped; web_unlock(p);
    return stop;
}
static const char *web_command(Web *p, WebReader *r) {
    const char *cmd=NULL;
    web_lock(p);
    if (r->loaded!=p->loaded) {
        r->loaded=p->loaded;
        cmd=r->loaded?"load\n":"unload\n";
    } else if (r->loaded && p->reloads) { p->reloads--; r->reloading=true; cmd="reload\n"; }
    web_unlock(p);
    if (cmd) { web_finish(p); r->beat=web_now(); }
    return cmd;
}
static void web_run(Web *p) {
    static const unsigned delays[]={1,2,4,8,30};
    unsigned attempt=0;
    while (!web_stopped(p)) {
        p->healthy_since=0;
        bool ran=web_session(p);
        web_finish(p);
        if (ran && p->healthy_since && web_now()-p->healthy_since>INT64_C(60000000000)) attempt=0;
        web_lock(p);
        p->failed=true;
        uint8_t *old=p->image; p->image=NULL;
        web_unlock(p);
        free(old);
        for (unsigned k=0;k<delays[attempt]*20 && !web_stopped(p);k++) web_delay(50);
        if (attempt<4) attempt++;
    }
}

bool iso_browser_open(uint32_t i,uint32_t w,uint32_t h,uint32_t fps,uint32_t flags,
                      const uint8_t *page,size_t size,int64_t origin,int64_t now) {
    if (i>=WEB_COUNT || !w || !h || w>8192 || h>8192 || !fps || fps>60 ||
        size==0 || size>2097152 || ((flags&2) && (flags&12)) || pages[i].started) return false;
    Web *p=&pages[i];
    memset(p,0,sizeof *p);
    p->line=malloc(size);
    if (!p->line) return false;
    memcpy(p->line,page,size);
    p->length=size; p->w=w; p->h=h; p->fps=fps; p->options=flags;
    p->origin=origin; p->start_ns=web_now()-(now-origin)/14112*100000-(now-origin)%14112*100000/14112; // 141.12 MHz
    p->loaded=true;
    if (flags&1) p->pcm=calloc(HISTORY,sizeof(Stereo));
    web_init(p);
    if (((flags&1) && !p->pcm) || !web_start(p)) {
        web_destroy(p); free(p->line); free(p->pcm); return false;
    }
    p->started=true;
    return true;
}

extern int64_t iso_decode_pcm_arrived(uint32_t,uint8_t *,size_t);
int64_t iso_browser_frame(uint32_t i,uint32_t op,uint8_t *pixels,size_t size) {
    if (i>=WEB_COUNT && i<WEB_COUNT+8 && op==WEB_LAG) return iso_decode_pcm_arrived(i-WEB_COUNT,pixels,size);
    if (i>=WEB_COUNT || !pages[i].started) return -1;
    Web *p=&pages[i];
    if (op==WEB_STOP) {
        web_lock(p); p->stopped=true; web_unlock(p);
        web_join(p);
        web_destroy(p);
        free(p->line); free(p->pcm); free(p->image);
        memset(p,0,sizeof *p);
        return 0;
    }
    if (!op && !web_try(p)) return 0;
    if (op) web_lock(p);
    if (op==WEB_GAP) {
        if (!p->count || size!=16) { web_unlock(p); return 0; }
        WebGap g=p->gaps[p->head];
        p->head=(p->head+1)%16; p->count--;
        uint64_t from=p->origin+g.from*2940, until=p->origin+g.until*2940;
        for (unsigned k=0;k<8;k++) {
            pixels[7-k]=(uint8_t)(from>>(k*8)); pixels[15-k]=(uint8_t)(until>>(k*8));
        }
        web_unlock(p);
        return 1;
    }
    if (op==WEB_MESSAGE) {
        size_t n=p->message_len;
        if (n>size) n=0;
        if (n) memcpy(pixels,p->message,n);
        p->message_len=0;
        web_unlock(p);
        return (int64_t)n;
    }
    if (op==WEB_LAG) {
        int64_t lag=p->has_pcm_lag?p->pcm_lag:p->av_lag;
        web_unlock(p);
        return lag;
    }
    if (op==WEB_RELOAD) {
        if (p->reloads<16) p->reloads++;
        free(p->image); p->image=NULL;
        p->lag_n=0; p->lag_ema=0; p->av_lag=0; p->pcm_lag=0; p->has_pcm_lag=false;
        if (p->pcm) memset(p->pcm,0,HISTORY*sizeof(Stereo));
    }
    if (op==WEB_UNLOAD || op==WEB_LOAD) p->loaded=op==WEB_LOAD;
    int64_t at=p->failed || !p->loaded ? -1 : 0;
    if (!op && !at && p->image && size==4u*p->w*p->h) {
        uint8_t *data=p->image;
        p->image=NULL;
        unsigned offset=p->offset;
        int64_t lag=frame_pos(web_now()-p->stamp);
        if (lag<0) lag=0;
        if (lag>12000) lag=12000;
        if (p->lag_n==0) { p->lag_ema=lag; p->av_lag=lag; p->lag_n=1; }
        else if (p->lag_n<16) { p->lag_ema+=(lag-p->lag_ema)/4; p->av_lag=p->lag_ema; p->lag_n++; }
        int64_t delta=p->stamp-p->start_ns;
        at=p->origin+delta/100000*14112+delta%100000*14112/100000;
        web_unlock(p);
        memcpy(pixels,data+offset,size);
        free(data);
        return at;
    }
    web_unlock(p);
    return at;
}

extern void iso_decode_pcm(uint32_t,int64_t,float *,size_t);
void iso_browser_pcm(uint32_t i,int64_t pos,float *dst,size_t n) {
    if (i>=WEB_COUNT && i<WEB_COUNT+8) { iso_decode_pcm(i-WEB_COUNT,pos,dst,n); return; }
    if (i>=WEB_COUNT || !pages[i].started || !pages[i].pcm || n!=256) return;
    Web *p=&pages[i];
    web_lock(p);
    p->pcm_lag=p->av_lag;
    p->has_pcm_lag=true;
    int64_t base=pos-p->av_lag;
    for (int j=0;j<128;j++) {
        int64_t q=base+j;
        if (q>=0) {
            Stereo f=p->pcm[q%HISTORY];
            if (f.where==q+1) { dst[j]=f.l; dst[j+128]=f.r; }
        }
    }
    web_unlock(p);
}
