// Bounded compressed input, one serial decoder per publisher. Neither the
// reactor nor the compositor calls a codec or waits for a decode to finish.
#import <Foundation/Foundation.h>
#import <VideoToolbox/VideoToolbox.h>
#import <AudioToolbox/AudioToolbox.h>
#import <os/lock.h>
#include <math.h>
#include <stdatomic.h>

extern int32_t blood_iosurf_bind_external(uint64_t,CVPixelBufferRef);
extern uint64_t blood_ca_now(void);

enum { TICKS=141120000, STREAMS=8, DEPTH=8, SAMPLES=48000*3, MAX_AU=4194304, MAX_OPUS=4096, OPUS_MAX_FRAME=5760, OPUS_NEED_MORE=0x6d6f7265 };
static const unsigned AAC_RATES[13]={96000,88200,64000,48000,44100,32000,24000,22050,16000,12000,11025,8000,7350};
typedef struct { CVPixelBufferRef pixel; int64_t pts; } IngressFrame;
typedef struct { float l,r; int64_t stamp, arrived_lo, arrived_hi; } Pair;
typedef struct { const uint8_t *p; size_t n; UInt32 ch; AudioStreamPacketDescription packet; } Input;

static uint64_t load_u64_be(const uint8_t *p) {
    uint64_t v=0;
    for (unsigned k=0;k<8;k++) v=(v<<8)|(uint64_t)p[k];
    return v;
}

static void merge_rx_span(BOOL has_prev, int64_t p_lo, int64_t p_hi,
                          int64_t rx_lo, int64_t rx_hi, int64_t *out_lo, int64_t *out_hi) {
    if (rx_lo<=0 || rx_hi<rx_lo || (has_prev && (p_lo<=0 || p_hi<p_lo))) {
        *out_lo=-1; *out_hi=-1;
    } else {
        *out_lo=has_prev && p_lo<rx_lo?p_lo:rx_lo;
        *out_hi=has_prev && p_hi>rx_hi?p_hi:rx_hi;
    }
}

static OSStatus supply(AudioConverterRef converter, UInt32 *count, AudioBufferList *data,
                       AudioStreamPacketDescription **packet, void *ctx) {
    (void)converter;
    Input *in=ctx;
    if (!in->n || !*count) { *count=0; return 0; }
    data->mNumberBuffers=1;
    data->mBuffers[0]=(AudioBuffer){in->ch,(UInt32)in->n,(void *)in->p};
    in->packet=(AudioStreamPacketDescription){0,0,(UInt32)in->n};
    if (packet) *packet=&in->packet;
    *count=1; in->n=0;
    return 0;
}

@interface LiveDecoder : NSObject {
@public
    dispatch_queue_t queue;
    os_unfair_lock lock;
    uint64_t generation, received, decoded, decodedAudio;
    int64_t origin, pcm_arrived_lo, pcm_arrived_hi;
    BOOL enabled, pcm_arrived_valid, isSrt;
    IngressFrame frames[DEPTH], shown;
    Pair *sound;
    unsigned cursor;
    _Atomic unsigned pending;
    _Atomic unsigned bytes;
    // The fields below are confined to queue.
    uint64_t active;
    int64_t base, source, abase, prev_aac_lo, prev_aac_hi, prev_opus_lo, prev_opus_hi;
    uint32_t asource;
    BOOL has_prev_aac, has_prev_opus;
    unsigned codec;
    NSData *parameters[3];
    CMVideoFormatDescriptionRef format;
    VTDecompressionSessionRef session;
    AudioConverterRef audio;
    AudioConverterRef opus;
    // Decoder-owned storage for the last Opus packet handed to AudioConverter.
    // Replaced only inside supply_opus (or cleared after AudioConverterDispose)
    // so pointers remain valid across 120 ms (5760-frame) fills that return
    // without invoking the callback a second time.
    uint8_t opusHeld[MAX_OPUS];
    AudioStreamPacketDescription opusHeldDesc;
    const uint8_t *opusNext;
    size_t opusNextLen;
    unsigned audioRate, audioCh;
    int64_t audioNext;
    float lastL, lastR;
    int64_t last_rx_lo, last_rx_hi;
    BOOL hasLast;
}
- (void)reset;
- (void)unit:(NSData *)data kind:(unsigned)kind stamp:(int64_t)pts arrived:(int64_t)now rxLo:(int64_t)rxLo rxHi:(int64_t)rxHi epoch:(uint64_t)epoch;
@end

// Returning noErr with *count==0 latches permanent EOF in AudioConverter.
// Return a non-zero sentinel after supplying the single Opus packet so the
// converter yields its decoded frames and stays open for the next packet.
static OSStatus supply_opus(AudioConverterRef converter, UInt32 *count, AudioBufferList *data,
                            AudioStreamPacketDescription **packet, void *ctx) {
    (void)converter;
    LiveDecoder *d=(__bridge LiveDecoder *)ctx;
    if (!d->opusNext || !d->opusNextLen || !*count) { *count=0; return OPUS_NEED_MORE; }
    size_t n=d->opusNextLen;
    if (n>MAX_OPUS) { d->opusNext=NULL; d->opusNextLen=0; *count=0; return OPUS_NEED_MORE; }
    memcpy(d->opusHeld,d->opusNext,n);
    d->opusNext=NULL;
    d->opusNextLen=0;
    d->opusHeldDesc=(AudioStreamPacketDescription){0,0,(UInt32)n};
    data->mNumberBuffers=1;
    data->mBuffers[0]=(AudioBuffer){2,(UInt32)n,d->opusHeld};
    if (packet) *packet=&d->opusHeldDesc;
    *count=1;
    return 0;
}

static LiveDecoder *channel(unsigned i) {
    static LiveDecoder *slots[STREAMS];
    static dispatch_once_t once;
    dispatch_once(&once,^{
        for (int k=0;k<STREAMS;k++) { slots[k]=[LiveDecoder new]; slots[k]->isSrt=(k==0); }
    });
    return slots[i];
}

static size_t prefix(const uint8_t *p,size_t n,size_t i) {
    for (;i+3<=n;i++) if (!p[i] && !p[i+1] && p[i+2]==1) return i;
    return n;
}

@implementation LiveDecoder
- (instancetype)init {
    if ((self=[super init])) {
        queue=dispatch_queue_create("isocast.ingress",DISPATCH_QUEUE_SERIAL);
        lock=OS_UNFAIR_LOCK_INIT;
        audioNext=-1;
    }
    return self;
}
- (void)closeVideo {
    if (session) { VTDecompressionSessionInvalidate(session); CFRelease(session); session=NULL; }
    if (format) { CFRelease(format); format=NULL; }
}
- (void)reset {
    [self closeVideo];
    if (audio) { AudioConverterDispose(audio); audio=NULL; }
    if (opus) { AudioConverterDispose(opus); opus=NULL; }
    opusNext=NULL; opusNextLen=0;
    memset(opusHeld,0,sizeof opusHeld);
    opusHeldDesc=(AudioStreamPacketDescription){0};
    audioRate=0; audioCh=0; audioNext=-1; lastL=0; lastR=0; last_rx_lo=0; last_rx_hi=0; hasLast=NO;
    for (int i=0;i<3;i++) parameters[i]=nil;
    base=0; abase=0; asource=0; codec=0; prev_aac_lo=0; prev_aac_hi=0; has_prev_aac=NO; prev_opus_lo=0; prev_opus_hi=0; has_prev_opus=NO;
}
- (BOOL)openVideo {
    if (session) return YES;
    const uint8_t *sets[3];
    size_t lens[3];
    unsigned count=codec==2?3:2;
    for (unsigned i=0;i<count;i++) {
        if (!parameters[i]) return NO;
        sets[i]=parameters[i].bytes; lens[i]=parameters[i].length;
    }
    OSStatus status=codec==2?
        CMVideoFormatDescriptionCreateFromHEVCParameterSets(NULL,count,sets,lens,4,NULL,&format):
        CMVideoFormatDescriptionCreateFromH264ParameterSets(NULL,count,sets,lens,4,&format);
    if (status || !format) return NO;
    CMVideoDimensions size=CMVideoFormatDescriptionGetDimensions(format);
    if (size.width<=0 || size.height<=0 || size.width>8192 || size.height>8192 ||
        (int64_t)size.width*size.height>16777216) { [self closeVideo]; return NO; }
    NSDictionary *attributes=@{
        (id)kCVPixelBufferPixelFormatTypeKey:@(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange),
        (id)kCVPixelBufferIOSurfacePropertiesKey:@{}, (id)kCVPixelBufferMetalCompatibilityKey:@YES
    };
    NSDictionary *options=@{(id)kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder:@YES};
    if (VTDecompressionSessionCreate(NULL,format,(__bridge CFDictionaryRef)options,
                                     (__bridge CFDictionaryRef)attributes,NULL,&session)) {
        [self closeVideo]; return NO;
    }
    VTSessionSetProperty(session,kVTDecompressionPropertyKey_RealTime,kCFBooleanTrue);
    return YES;
}
- (void)video:(NSData *)data at:(int64_t)at epoch:(uint64_t)epoch {
    const uint8_t *raw=data.bytes;
    const size_t n=data.length;
    NSMutableData *block=[NSMutableData dataWithCapacity:n];
    bool slice=false, key=false;
    for (size_t start=prefix(raw,n,0);start<n;) {
        size_t i=start+3;
        start=prefix(raw,n,i);
        size_t end=start;
        while (end>i && !raw[end-1]) end--;
        if (end<=i || (codec==2 && end-i<2)) continue;
        unsigned t=codec==2?(raw[i]>>1)&63:raw[i]&31;
        int set=codec==2?(int)t-32:(int)t-7;
        if (set>=0 && set<(codec==2?3:2)) {
            if (end-i>65535) return;
            NSData *unit=[NSData dataWithBytes:raw+i length:end-i];
            if (![unit isEqualToData:parameters[set]]) { [self closeVideo]; parameters[set]=unit; }
            continue;
        }
        if (codec==2 ? t<32 : (t>0 && t<=5)) slice=true;
        if (codec==2 ? (t>=16 && t<=21) : t==5) key=true;
        uint32_t len=CFSwapInt32HostToBig((uint32_t)(end-i));
        [block appendBytes:&len length:4];
        [block appendBytes:raw+i length:end-i];
    }
    if (!slice || (!session && !key) || ![self openVideo]) return;
    CMBlockBufferRef bb=NULL;
    size_t len=block.length;
    if (CMBlockBufferCreateWithMemoryBlock(NULL,NULL,len,kCFAllocatorDefault,NULL,0,len,0,&bb)) return;
    CMSampleTimingInfo timing={kCMTimeInvalid,CMTimeMake(at,TICKS),kCMTimeInvalid};
    CMSampleBufferRef sample=NULL;
    if (!CMBlockBufferReplaceDataBytes(block.bytes,bb,0,len) &&
        !CMSampleBufferCreateReady(NULL,bb,format,1,1,&timing,1,&len,&sample)) {
        // Synchronous on this publisher's private queue only.
        OSStatus rc=VTDecompressionSessionDecodeFrameWithOutputHandler(session,sample,0,NULL,
            ^(OSStatus status,VTDecodeInfoFlags flags,CVImageBufferRef image,CMTime stamp,CMTime duration) {
                (void)flags; (void)duration;
                if (status || !image || !CVPixelBufferGetIOSurface(image) ||
                    CVPixelBufferGetPixelFormatType(image)!=kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange) return;
                CVPixelBufferRef old=NULL;
                os_unfair_lock_lock(&self->lock);
                if (self->generation==epoch && self->enabled) {
                    unsigned j=self->cursor++%DEPTH;
                    old=self->frames[j].pixel;
                    int64_t pts=CMTIME_IS_NUMERIC(stamp)?CMTimeConvertScale(stamp,TICKS,kCMTimeRoundingMethod_Default).value:at;
                    self->frames[j]=(IngressFrame){CVPixelBufferRetain(image),pts};
                    self->decoded++;
                }
                os_unfair_lock_unlock(&self->lock);
                if (old) CVPixelBufferRelease(old);
            });
        if (rc==kVTInvalidSessionErr || rc==kVTVideoDecoderMalfunctionErr) [self closeVideo];
        CFRelease(sample);
    }
    CFRelease(bb);
}
- (void)aac:(NSData *)data at:(int64_t)at rxLo:(int64_t)rxLo rxHi:(int64_t)rxHi epoch:(uint64_t)epoch {
    const uint8_t *p=data.bytes;
    size_t n=data.length;
    while (n>=7) {
        unsigned h=(p[1]&1)?7:9;
        unsigned len=((p[3]&3)<<11)|(p[4]<<3)|(p[5]>>5);
        // ADTS AAC-LC, one raw block per frame, standard rates, mono or stereo.
        unsigned ridx=(p[2]>>2)&15;
        unsigned ch=(p[2]&1)*4+(p[3]>>6);
        if (p[0]!=255 || (p[1]&246)!=240 || p[2]>>6!=1 || ridx>12 ||
            (ch!=1 && ch!=2) || (p[6]&3) || len>n || len<=h) return;
        unsigned rate=AAC_RATES[ridx];
        if (audio && (audioRate!=rate || audioCh!=ch)) {
            AudioConverterDispose(audio); audio=NULL; hasLast=NO; lastL=0; lastR=0; last_rx_lo=0; last_rx_hi=0; audioNext=-1; prev_aac_lo=0; prev_aac_hi=0; has_prev_aac=NO;
        }
        if (!audio) {
            AudioStreamBasicDescription src={(Float64)rate,kAudioFormatMPEG4AAC,kMPEG4Object_AAC_LC,0,1024,0,ch,0,0};
            AudioStreamBasicDescription dst={(Float64)rate,kAudioFormatLinearPCM,kAudioFormatFlagsNativeFloatPacked,4*ch,1,4*ch,ch,32,0};
            if (AudioConverterNew(&src,&dst,&audio)) return;
            const uint8_t asc[2]={(uint8_t)(0x10|(ridx>>1)),(uint8_t)(((ridx&1)<<7)|(ch<<3))};
            AudioConverterSetProperty(audio,kAudioConverterDecompressionMagicCookie,sizeof asc,asc);
            audioRate=rate; audioCh=ch;
        }
        float pcm[2048];
        AudioBufferList out={1,{{ch,(UInt32)(1024*ch*sizeof(float)),pcm}}};
        Input input={.p=p+h,.n=len-h,.ch=ch};
        UInt32 count=1024;
        if (AudioConverterFillComplexBuffer(audio,supply,&input,&count,&out,NULL)) {
            AudioConverterReset(audio); prev_aac_lo=0; prev_aac_hi=0; has_prev_aac=NO; hasLast=NO; lastL=0; lastR=0; last_rx_lo=0; last_rx_hi=0; return;
        }
        // AAC-LC overlap-add mixes the preceding coded frame into this output.
        int64_t a_lo, a_hi;
        merge_rx_span(has_prev_aac, prev_aac_lo, prev_aac_hi, rxLo, rxHi, &a_lo, &a_hi);
        prev_aac_lo=rxLo; prev_aac_hi=rxHi;
        has_prev_aac=YES;
        if (count>1024) count=1024;
        int64_t dur=(int64_t)1024*TICKS/(int64_t)rate;
        if (count>0) {
            os_unfair_lock_lock(&lock);
            if (generation==epoch && enabled) {
                if (!sound) sound=calloc(SAMPLES,sizeof(Pair));
                if (sound) {
                    int64_t target=(at-origin)/2940;
                    // Absorb <= 5 ms timestamp quantization (e.g. RTMP 1 ms FLV ticks).
                    int64_t pos=(audioNext>=0 && llabs(target-audioNext)<=240)?audioNext:target;
                    if (rate==48000) {
                        for (unsigned j=0;j<count;j++,pos++) if (pos>=0) {
                            float l=pcm[ch*j],r=ch==2?pcm[2*j+1]:l;
                            sound[pos%SAMPLES]=(Pair){isfinite(l)?l:0,isfinite(r)?r:0,pos+1,a_lo,a_hi};
                        }
                        hasLast=NO; lastL=0; lastR=0; last_rx_lo=0; last_rx_hi=0;
                    } else {
                        int64_t end_pos=(at+((int64_t)count*TICKS/(int64_t)rate)-origin)/2940;
                        int64_t out_n=end_pos-target;
                        if (out_n<1) out_n=1;
                        if (out_n>8192) out_n=8192;
                        float prevL=hasLast?lastL:pcm[0];
                        float prevR=hasLast?lastR:(ch==2?pcm[1]:pcm[0]);
                        int64_t s_lo, s_hi;
                        merge_rx_span(hasLast, last_rx_lo, last_rx_hi, a_lo, a_hi, &s_lo, &s_hi);
                        for (int64_t j=0;j<out_n;j++,pos++) {
                            double u=((double)(j+1)*(double)count)/(double)out_n;
                            int idx=(int)u;
                            double frac=u-(double)idx;
                            float l0=idx<=0?prevL:pcm[ch*(unsigned)(idx-1)];
                            float r0=idx<=0?prevR:(ch==2?pcm[2*(unsigned)(idx-1)+1]:l0);
                            unsigned i1=(unsigned)idx<count?(unsigned)idx:(count-1);
                            float l1=pcm[ch*i1],r1=ch==2?pcm[2*i1+1]:l1;
                            float l=(float)(l0+(l1-l0)*frac),r=(float)(r0+(r1-r0)*frac);
                            int64_t w_lo=(idx<=0 && hasLast)?s_lo:a_lo;
                            int64_t w_hi=(idx<=0 && hasLast)?s_hi:a_hi;
                            if (pos>=0) sound[pos%SAMPLES]=(Pair){isfinite(l)?l:0,isfinite(r)?r:0,pos+1,w_lo,w_hi};
                        }
                        float endL=pcm[ch*(count-1)];
                        float endR=ch==2?pcm[2*(count-1)+1]:endL;
                        lastL=isfinite(endL)?endL:0;
                        lastR=isfinite(endR)?endR:0;
                        last_rx_lo=a_lo; last_rx_hi=a_hi;
                        hasLast=YES;
                    }
                    audioNext=pos;
                    decodedAudio++;
                }
            }
            os_unfair_lock_unlock(&lock);
        }
        at+=dur;
        p+=len; n-=len;
    }
}
- (void)decodeOpus:(NSData *)data stamp:(int64_t)pts arrived:(int64_t)now rxLo:(int64_t)rxLo rxHi:(int64_t)rxHi epoch:(uint64_t)epoch {
    if (!data.length || data.length>MAX_OPUS) return;
    if (!opus) {
        AudioStreamBasicDescription src={48000,kAudioFormatOpus,0,0,0,0,2,0,0};
        AudioStreamBasicDescription dst={48000,kAudioFormatLinearPCM,kAudioFormatFlagsNativeFloatPacked,8,1,8,2,32,0};
        if (AudioConverterNew(&src,&dst,&opus)) return;
    }
    float pcm[OPUS_MAX_FRAME*2];
    AudioBufferList out={1,{{2,sizeof pcm,pcm}}};
    opusNext=data.bytes;
    opusNextLen=data.length;
    UInt32 count=OPUS_MAX_FRAME;
    OSStatus st=AudioConverterFillComplexBuffer(opus,supply_opus,(__bridge void *)self,&count,&out,NULL);
    opusNext=NULL;
    opusNextLen=0;
    if ((st && st!=OPUS_NEED_MORE) || !count || count>OPUS_MAX_FRAME) {
        if (st && st!=OPUS_NEED_MORE) { AudioConverterReset(opus); prev_opus_lo=0; prev_opus_hi=0; has_prev_opus=NO; }
        return;
    }
    int64_t at=now+TICKS/20;
    if (pts>=0 && pts<=INT64_C(0xffffffff)) {
        uint32_t ts=(uint32_t)pts;
        int32_t delta=(int32_t)(ts-asource);
        int64_t cand=abase+(int64_t)delta*2940;
        if (!abase || cand<now-TICKS/2 || cand>now+TICKS/12) {
            asource=ts;
            abase=cand=now+TICKS/20;
        }
        at=cand;
    }
    int64_t a_lo, a_hi;
    merge_rx_span(has_prev_opus, prev_opus_lo, prev_opus_hi, rxLo, rxHi, &a_lo, &a_hi);
    prev_opus_lo=rxLo; prev_opus_hi=rxHi;
    has_prev_opus=YES;
    os_unfair_lock_lock(&lock);
    if (generation==epoch && enabled) {
        if (!sound) sound=calloc(SAMPLES,sizeof(Pair));
        if (sound) {
            int64_t pos=(at-origin)/2940;
            for (unsigned j=0;j<count;j++,pos++) if (pos>=0) {
                float l=pcm[2*j],r=pcm[2*j+1];
                sound[pos%SAMPLES]=(Pair){isfinite(l)?l:0,isfinite(r)?r:0,pos+1,a_lo,a_hi};
            }
            decodedAudio++;
        }
    }
    os_unfair_lock_unlock(&lock);
}
- (void)unit:(NSData *)data kind:(unsigned)kind stamp:(int64_t)pts arrived:(int64_t)now rxLo:(int64_t)rxLo rxHi:(int64_t)rxHi epoch:(uint64_t)epoch {
    if (active!=epoch) { [self reset]; active=epoch; }
    if (kind==8) { [self decodeOpus:data stamp:pts arrived:now rxLo:rxLo rxHi:rxHi epoch:epoch]; return; }
    // Audio and video share one sender PTS anchor. Bound late pictures and
    // re-anchor on timestamp discontinuity (including wrap) instead of growing
    // a wall-clock backlog. The transport already applies TSBPD.
    int64_t at=now;
    if (pts>=0 && pts<INT64_C(8589934592)) {
        if (isSrt) {
            at=base+(pts-source)*1568;
            if (kind==3) {
                if (!base || at<now || at>now+((int64_t)TICKS*3)/5) {
                    source=pts; base=at=now+((int64_t)TICKS*2)/25;
                }
            } else if (!base || at<now-TICKS/2 || at>now+TICKS/6) {
                source=pts; base=at=now+TICKS/20;
            }
        } else {
            if (!base || llabs(now-(base+(pts-source)*1568))>TICKS/2) { base=now+TICKS/20; source=pts; }
            at=base+(pts-source)*1568;
            // RTP senders can burst after ICE/DTLS setup. Do not let a full
            // queue of future timestamps evict every displayable picture.
            if (at>now+TICKS/12) { base-=at-(now+TICKS/20); at=now+TICKS/20; }
        }
    }
    if (kind==3) { [self aac:data at:at rxLo:rxLo rxHi:rxHi epoch:epoch]; return; }
    if (kind==11) {
        const uint8_t *p=data.bytes; size_t n=data.length;
        if (n<4 || n>65536 || (n&3)) return;
        size_t nframes=n/4;
        int64_t a_lo, a_hi;
        merge_rx_span(has_prev_aac, prev_aac_lo, prev_aac_hi, rxLo, rxHi, &a_lo, &a_hi);
        prev_aac_lo=rxLo; prev_aac_hi=rxHi;
        has_prev_aac=YES;
        os_unfair_lock_lock(&lock);
        if (generation==epoch && enabled) {
            if (!sound) sound=calloc(SAMPLES,sizeof(Pair));
            if (sound) {
                int64_t target=(at-origin)/2940;
                int64_t pos=(audioNext>=0 && llabs(target-audioNext)<=240)?audioNext:target;
                for (size_t j=0;j<nframes;j++,pos++) if (pos>=0) {
                    int16_t sl=(int16_t)((uint16_t)p[4*j]|((uint16_t)p[4*j+1]<<8));
                    int16_t sr=(int16_t)((uint16_t)p[4*j+2]|((uint16_t)p[4*j+3]<<8));
                    sound[pos%SAMPLES]=(Pair){(float)sl/32768.0f,(float)sr/32768.0f,pos+1,a_lo,a_hi};
                }
                audioNext=pos;
                decodedAudio++;
            }
        }
        os_unfair_lock_unlock(&lock);
        return;
    }
    if (codec!=kind) {
        [self closeVideo];
        for (int i=0;i<3;i++) parameters[i]=nil;
        codec=kind;
    }
    [self video:data at:at epoch:epoch];
}
@end

void iso_decode_pcm(uint32_t stream,int64_t pos,float *dst,size_t n) {
    if (stream>=STREAMS || n!=256 || !dst) return;
    LiveDecoder *d=channel(stream);
    os_unfair_lock_lock(&d->lock);
    BOOL valid=NO, missing=NO;
    int64_t lo=INT64_MAX, hi=INT64_MIN;
    if (d->enabled && d->sound) for (int j=0;j<128;j++,pos++) if (pos>=0) {
        Pair f=d->sound[pos%SAMPLES];
        if (f.stamp==pos+1) {
            dst[j]=f.l; dst[j+128]=f.r;
            if (f.arrived_lo<=0 || f.arrived_hi<f.arrived_lo) missing=YES;
            else {
                if (f.arrived_lo<lo) lo=f.arrived_lo;
                if (f.arrived_hi>hi) hi=f.arrived_hi;
            }
            valid=YES;
        }
    }
    BOOL ok=valid && !missing;
    d->pcm_arrived_valid=ok;
    d->pcm_arrived_lo=ok?lo:0;
    d->pcm_arrived_hi=ok?hi:0;
    os_unfair_lock_unlock(&d->lock);
}

int64_t iso_decode_pcm_arrived(uint32_t stream,uint8_t *out,size_t n) {
    if (stream>=STREAMS || !out || n<16) return -1;
    LiveDecoder *d=channel(stream);
    os_unfair_lock_lock(&d->lock);
    BOOL valid=d->enabled && d->pcm_arrived_valid;
    uint64_t lo=(uint64_t)d->pcm_arrived_lo, hi=(uint64_t)d->pcm_arrived_hi;
    os_unfair_lock_unlock(&d->lock);
    if (!valid) return 0;
    for (unsigned k=0;k<8;k++) {
        out[7-k]=(uint8_t)(lo>>(k*8));
        out[15-k]=(uint8_t)(hi>>(k*8));
    }
    return 1;
}

// Commands: reset, AVC, HEVC, AAC, acquire, disarm, count, arm, Opus, audio count, ready.
// An IOSurface lease outlives its queue entry and is unbound after GPU drain.
uint64_t iso_decode(uint32_t op,uint32_t stream,int64_t stamp,const uint8_t *data,size_t n,uint64_t token) {
    bool has_rx=(op&0x100u)!=0u;
    if (has_rx) op&=~0x100u;
    if (stream>=STREAMS || op>11) return 0;
    if (has_rx && op!=3 && op!=8 && op!=11) return 0;
    LiveDecoder *d=channel(stream);
    if (op==0 || op==5 || op==7) {
        IngressFrame retired[DEPTH+1];
        os_unfair_lock_lock(&d->lock);
        // The reactor fences a replaced source or Cover edge immediately.
        // An older media deadline cannot rearm that decoder out of order.
        if (op!=0) {
            if (token<d->received || !token) { os_unfair_lock_unlock(&d->lock); return 0; }
            d->received=token;
        }
        uint64_t epoch=++d->generation;
        if (op==7) { d->origin=stamp; d->enabled=YES; }
        if (op==5) d->enabled=NO;
        if (d->sound) memset(d->sound,0,(size_t)SAMPLES*sizeof(Pair));
        d->pcm_arrived_valid=NO; d->pcm_arrived_lo=0; d->pcm_arrived_hi=0;
        memcpy(retired,d->frames,sizeof d->frames);
        retired[DEPTH]=d->shown; d->shown=(IngressFrame){0};
        memset(d->frames,0,sizeof d->frames);
        d->decoded=0;
        d->decodedAudio=0;
        os_unfair_lock_unlock(&d->lock);
        for (int j=0;j<=DEPTH;j++) if (retired[j].pixel) CVPixelBufferRelease(retired[j].pixel);
        dispatch_async(d->queue,^{ if (d->active<epoch) { [d reset]; d->active=epoch; } });
        return 0;
    }
    if (op==6 || op==9) {
        os_unfair_lock_lock(&d->lock);
        uint64_t count=op==6?d->decoded:d->decodedAudio;
        os_unfair_lock_unlock(&d->lock);
        return count;
    }
    if (op==10) return (1u<<1)|(1u<<2)|(1u<<3)|(1u<<8)|(1u<<11);
    if (op==4) {
        IngressFrame pick={0};
        CVPixelBufferRef old=NULL;
        os_unfair_lock_lock(&d->lock);
        if (d->shown.pixel && stamp>=d->shown.pts && stamp-d->shown.pts<TICKS/2) pick=d->shown;
        for (int j=0;j<DEPTH;j++) {
            IngressFrame f=d->frames[j];
            if (f.pixel && f.pts>pick.pts && f.pts<=stamp && stamp-f.pts<TICKS/2) pick=f;
        }
        if (pick.pixel!=d->shown.pixel) {
            old=d->shown.pixel;
            d->shown=pick;
            if (pick.pixel) CVPixelBufferRetain(pick.pixel);
        }
        if (pick.pixel) CVPixelBufferRetain(pick.pixel);
        os_unfair_lock_unlock(&d->lock);
        if (old) CVPixelBufferRelease(old);
        if (!pick.pixel) return 0;
        uint64_t result=0;
        if (!blood_iosurf_bind_external(token,pick.pixel))
            result=((uint64_t)CVPixelBufferGetWidth(pick.pixel)<<32)|CVPixelBufferGetHeight(pick.pixel);
        CVPixelBufferRelease(pick.pixel);
        return result;
    }
    int64_t rx_lo=0, rx_hi=0;
    if (has_rx) {
        if (!data || n<16u) return 0;
        uint64_t raw_lo=load_u64_be(data), raw_hi=load_u64_be(data+8u);
        data+=16u; n-=16u;
        if (raw_lo>0 && raw_hi>=raw_lo && raw_hi<=(uint64_t)(INT64_MAX/2)) {
            rx_lo=(int64_t)raw_lo; rx_hi=(int64_t)raw_hi;
        } else {
            rx_lo=-1; rx_hi=-1;
        }
    }
    unsigned cap=op==3?128u:(op==8?64u:48u);
    size_t max_n=op==8?(size_t)MAX_OPUS:(size_t)MAX_AU;
    if (!data || !n || n>max_n || (op==3 && stream>0 && stream<4) ||
        (op==11 && (stream<4 || n>65536 || (n&3))) ||
        atomic_load(&d->pending)>=cap || atomic_load(&d->bytes)+n>4*MAX_AU) return 0;
    os_unfair_lock_lock(&d->lock);
    uint64_t epoch=d->enabled && token==d->received?d->generation:0;
    os_unfair_lock_unlock(&d->lock);
    if (!epoch) return 0;
    int64_t now=(int64_t)blood_ca_now();
    if (!has_rx) { rx_lo=now; rx_hi=now; }
    NSData *copy=[[NSData alloc] initWithBytes:data length:n];
    if (!copy) return 0;
    atomic_fetch_add(&d->pending,1);
    atomic_fetch_add(&d->bytes,(unsigned)n);
    dispatch_async(d->queue,^{
        @autoreleasepool {
            os_unfair_lock_lock(&d->lock);
            bool current=d->generation==epoch;
            os_unfair_lock_unlock(&d->lock);
            if (current) [d unit:copy kind:op stamp:stamp arrived:now rxLo:rx_lo rxHi:rx_hi epoch:epoch];
            atomic_fetch_sub(&d->bytes,(unsigned)n);
            atomic_fetch_sub(&d->pending,1);
        }
    });
    return 1;
}
