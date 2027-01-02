#pragma once
#import <Foundation/Foundation.h>
#import <CoreMedia/CoreMedia.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <sys/types.h>

// Custom sample-buffer source plugged into clip.m's IsoTrack lookahead ring.
@protocol IsoSampleSource <NSObject>
- (CMSampleBufferRef)copyNextSampleBuffer;
- (BOOL)failed;
- (void)cancel;
@end

typedef struct {
    bool (*reserve)(size_t bytes);
    void (*release)(size_t bytes);
} IsoVideoBudget;

typedef struct {
    BOOL ok;
    BOOL oom;
    BOOL fileHasAudio;
    int64_t length;       // 48 kHz samples
    int64_t minFrameDur;  // 48 kHz samples (0 if unknown)
    size_t videoBytes;    // 1-frame current-image reservation; caller owns on return
    id<IsoSampleSource> video; // owns its own decoder/alpha/reorder/next/ring reservation
    id<IsoSampleSource> audio;
    CMSampleBufferRef firstVideo;
    CMSampleBufferRef firstAudio;
} IsoWebmOpenResult;

// Open a Matroska/WebM file from an already-verified, pinned fd (does not take
// ownership of fd; each returned source duplicates it). Runs on a background
// worker thread.
IsoWebmOpenResult isoWebmOpen(int fd, off_t size, BOOL wantAudio,
                              volatile int *cancelFlag,
                              IsoVideoBudget budget);

// Open a fresh video or audio source from t=0 for loop wrap or rewind.
// `knownLength` is the clip's 48 kHz sample length (used to trim trailing
// audio encoder padding when the container states a duration).
// `heldImageBytes` is the 1-frame current-image reservation already owned by
// the clip (so restarts do not double-charge it).
// On nil, *oomOut marks video-budget exhaustion and *busyOut marks transient
// Vorbis child-cap contention (both retryable after dropping the old track).
id<IsoSampleSource> isoWebmRestart(int fd, off_t size, BOOL restartAudio,
                                   int64_t knownLength, size_t heldImageBytes,
                                   volatile int *cancelFlag,
                                   IsoVideoBudget budget,
                                   CMSampleBufferRef *firstOut,
                                   int64_t *minFrameDurOut,
                                   BOOL *oomOut,
                                   BOOL *busyOut);

// Reserve up to `wantAhead` lookahead ring slots on a WebM/MKV video source
// (called before priming). Returns the actually reserved aheadCap (>= 1).
unsigned isoWebmConfigureAhead(id<IsoSampleSource> src, unsigned wantAhead);

// Transfer up to `want` pre-reserved extra current-image bytes (from a
// mid-stream resolution increase) out of `src` to the caller.
size_t isoWebmTakeImageBytes(id<IsoSampleSource> src, size_t want);
