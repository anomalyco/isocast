#ifndef BLOOD_OH264_ABI_H
#define BLOOD_OH264_ABI_H

/* Minimal OpenH264 encoder ABI declarations adapted from Cisco's
 * codec_api.h, codec_app_def.h and codec_def.h, v2.5 and v2.6 (BSD-2-Clause).
 * No implementation is included. */
/*     Copyright (c)  2013, Cisco Systems
 *     All rights reserved.
 *
 *     Redistribution and use in source and binary forms, with or without
 *     modification, are permitted provided that the following conditions
 *     are met:
 *
 *        * Redistributions of source code must retain the above copyright
 *          notice, this list of conditions and the following disclaimer.
 *
 *        * Redistributions in binary form must reproduce the above copyright
 *          notice, this list of conditions and the following disclaimer in
 *          the documentation and/or other materials provided with the
 *          distribution.
 *
 *     THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
 *     "AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
 *     LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS
 *     FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE
 *     COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT,
 *     INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING,
 *     BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
 *     LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
 *     CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT
 *     LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN
 *     ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
 *     POSSIBILITY OF SUCH DAMAGE.
 *
 */
#include <stdbool.h>
#include <stdint.h>

typedef struct { unsigned major, minor, revision, reserved; } Version;
typedef struct { int layer, bitrate; } Bitrate;
enum { OPT_BITRATE = 5, OPT_MAX_BITRATE = 6, OPT_TRACE = 25, BASE_LAYER = 0, ALL_LAYERS = 4,
       I420 = 23, BASELINE = 66, IDR = 1, RC_OFF = -1, RC_BITRATE = 1 };

typedef struct {
    int usage, width, height, bitrate, rc;
    float fps;
} Base;

typedef struct {
    int mode;
    unsigned count, mbs[35], limit;
} Slice;

typedef struct {
    int width, height;
    float fps;
    int bitrate, peak, profile, level, qp;
    Slice slice;
    bool signal;
    uint8_t video_format;
    bool full, color;
    uint8_t primaries, transfer, matrix;
    bool aspect;
    int sar;
    uint16_t sar_width, sar_height;
} Spatial;

typedef struct {
    Base base;
    int temporal_count, spatial_count;
    Spatial layers[4];
    int complexity;
    unsigned period;
    int references, strategy;
    bool prefix, sei, simulcast;
    int padding, entropy;
    bool skip;
    int peak, max_qp, min_qp;
    unsigned max_nal;
    bool long_term;
    int ltr_count;
    unsigned ltr_period;
    uint16_t threads;
    bool balance;
    int filter, alpha, beta;
    bool denoise, background, adaptive_qp, crop, scene_detect, lossless, overshoot;
    int idr_ratio;
} Ext25;
typedef struct { Ext25 common; bool psnr[3]; } Ext26;

typedef struct {
    int format, stride[4];
    uint8_t *data[4];
    int width, height;
    long long timestamp;
} Picture25;
typedef struct { Picture25 common; bool psnr[3]; } Picture26;

typedef struct {
    uint8_t temporal, spatial, quality;
    int type;
    uint8_t kind;
    int subsequence, count;
    int *lengths;
    uint8_t *data;
} Layer25;
typedef struct { Layer25 common; float psnr[3]; } Layer26;

typedef struct {
    int count;
    Layer25 layers[128];
    int type, size;
    long long timestamp;
} Frame25;
typedef struct {
    int count;
    Layer26 layers[128];
    int type, size;
    long long timestamp;
} Frame26;
typedef union { Frame25 old; Frame26 current; } Bitstream;

/* ISVCEncoderVtbl. The actual C++ virtual ForceIntraFrame takes a layer
 * argument (default -1), omitted by the legacy C declaration. Pass it
 * explicitly. The size of the pointed-to records depends on the minor. */
typedef const struct EncoderMethods *Encoder;
struct EncoderMethods {
    int (*initialize)(Encoder *, const Base *);
    int (*initialize_ext)(Encoder *, const void *);
    int (*defaults)(Encoder *, void *);
    int (*uninitialize)(Encoder *);
    int (*encode)(Encoder *, const void *, void *);
    int (*headers)(Encoder *, void *);
    int (*force)(Encoder *, bool, int);
    int (*set)(Encoder *, int, void *);
    int (*get)(Encoder *, int, void *);
};
#endif
