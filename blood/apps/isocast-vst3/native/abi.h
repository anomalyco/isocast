// Interface identifiers, layouts and slot order derived from Micah Johnston's
// vst3 0.3.0 (src/bindings.rs, src/support.rs), MIT; see ../LICENSE-vst3.
// No SDK headers are required. The platform owns loading and native views.
#pragma once

#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>

typedef int32_t Result;
typedef uint8_t UID[16];
typedef uint16_t Text[128];
#ifdef _WIN32
// Windows COM HRESULT values matching vst3 0.3.0 (src/support.rs).
enum {
    OK = 0,
    REFUSED = 1,
    INVALID = (int32_t)0x80070057u,
    UNIMPLEMENTED = (int32_t)0x80004001u,
    NO_MEMORY = (int32_t)0x8007000Eu,
    NO_INTERFACE = (int32_t)0x80004002u
};
// Windows COM GUID order: a is LE u32, b is two LE u16s, c and d are BE u32s.
#define IID(name,a,b,c,d) static const UID name = { \
    (uint8_t)((a) & 255), (uint8_t)(((a) >> 8) & 255), (uint8_t)(((a) >> 16) & 255), (uint8_t)(((a) >> 24) & 255), \
    (uint8_t)(((b) >> 16) & 255), (uint8_t)(((b) >> 24) & 255), (uint8_t)((b) & 255), (uint8_t)(((b) >> 8) & 255), \
    (uint8_t)(((c) >> 24) & 255), (uint8_t)(((c) >> 16) & 255), (uint8_t)(((c) >> 8) & 255), (uint8_t)((c) & 255), \
    (uint8_t)(((d) >> 24) & 255), (uint8_t)(((d) >> 16) & 255), (uint8_t)(((d) >> 8) & 255), (uint8_t)((d) & 255) }
#else
enum { OK = 0, REFUSED = 1, INVALID = 2, UNIMPLEMENTED = 3, NO_MEMORY = 6, NO_INTERFACE = -1 };
// Linux and macOS store all four words most significant byte first.
#define WORD(x) ((x) >> 24), (((x) >> 16) & 255), (((x) >> 8) & 255), ((x) & 255)
#define IID(name,a,b,c,d) static const UID name = { WORD(a), WORD(b), WORD(c), WORD(d) }
#endif
IID(FUnknown, 0x00000000, 0x00000000, 0xC0000000, 0x00000046);
IID(IBStream, 0xC3BF6EA2, 0x30994752, 0x9B6BF990, 0x1EE33E9B);
IID(IPlugFrame, 0x367FAF01, 0xAFA94693, 0x8D4DA2A0, 0xED0882A3);
IID(IPlugView, 0x5BC32507, 0xD06049EA, 0xA6151B52, 0x2B755B29);
IID(IPluginBase, 0x22888DDB, 0x156E45AE, 0x8358B348, 0x08190625);
IID(IPluginFactory2, 0x0007B650, 0xF24B4C0B, 0xA464EDB9, 0xF00B2ABB);
IID(IPluginFactory3, 0x4555A2AB, 0xC1234E57, 0x9B122910, 0x36878931);
IID(IPluginFactory, 0x7A4D811C, 0x52114A1F, 0xAED9D2EE, 0x0B43BF9F);
IID(IAttributeList, 0x1E5F0AEB, 0xCC7F4533, 0xA2544011, 0x38AD5EE4);
IID(IAudioProcessor, 0x42043F99, 0xB7DA453C, 0xA569E79D, 0x9AAEC33D);
IID(IComponentHandler2, 0xF040B4B3, 0xA36045EC, 0xABCDC045, 0xB4D5A2CC);
IID(IComponentHandler, 0x93A0BEA3, 0x0BD045DB, 0x8E890B0C, 0xC1E46AC6);
IID(IComponent, 0xE831FF31, 0xF2D54301, 0x928EBBEE, 0x25697802);
IID(IConnectionPoint, 0x70A4156F, 0x6E6E4026, 0x989148BF, 0xAA60D8D1);
IID(IEditController, 0xDCD7BBE3, 0x7742448D, 0xA874AACC, 0x979C759E);
IID(IEventList, 0x3A2C4214, 0x346349FE, 0xB2C4F397, 0xB9695A44);
IID(IHostApplication, 0x58E595CC, 0xDB2D4969, 0x8B6AAF8C, 0x36A664E5);
IID(IMessage, 0x936F033B, 0xC6C047DB, 0xBB0882F8, 0x13C1E613);
IID(IParamValueQueue, 0x01263A18, 0xED074F6F, 0x98C9D356, 0x4686F9BA);
IID(IParameterChanges, 0xA4779663, 0x0BB64A56, 0xB44384A8, 0x466FEB9D);
IID(IPlugInterfaceSupport, 0x4FB58B9E, 0x9EAA4E0F, 0xAB361C1C, 0xCCB56FEA);
#ifdef __linux__
IID(IEventHandler, 0x561E65C9, 0x13A0496F, 0x813A2C35, 0x654D7983);
IID(IRunLoop, 0x18C35366, 0x97764F1A, 0x9C5B8385, 0x7A871389);
IID(ITimerHandler, 0x10BDD94F, 0x41424774, 0x821FAD8F, 0xECA72CA9);
#endif
#ifdef _WIN32
IID(IPlugViewContentScaleSupport, 0x65ED9690, 0x8AC44525, 0x8AADEF7A, 0x72EA703F);
#endif
#undef IID
#ifdef WORD
#undef WORD
#endif

typedef struct { char vendor[64], url[256], email[128]; int32_t flags; } FactoryInfo;
typedef struct { UID cid; int32_t cardinality; char category[32], name[64]; } ClassInfo;
typedef struct {
    ClassInfo basic;
    uint32_t flags;
    char categories[128], vendor[64], version[64], sdk[64];
} ClassInfo2;
typedef struct {
    UID cid;
    int32_t cardinality;
    char category[32];
    uint16_t name[64];
    uint32_t flags;
    char categories[128];
    uint16_t vendor[64], version[64], sdk[64];
} ClassInfoW;
typedef struct {
    int32_t media, direction, channels;
    Text name;
    int32_t type;
    uint32_t flags;
} BusInfo;
typedef struct {
    uint32_t id;
    Text title, short_title, units;
    int32_t step_count;
    double initial;
    int32_t unit, flags;
} ParameterInfo;
typedef struct { int32_t left, top, right, bottom; } ViewRect;
typedef struct { int32_t mode, format, frames; double rate; } Setup;
typedef struct { int32_t count; uint64_t silence; float **channels; } Bus;
typedef struct {
    uint32_t flags;
    double rate;
    int64_t position, system_time, continuous;
    double project, bar, cycle_start, cycle_end, tempo;
    int32_t numerator, denominator;
    struct { uint8_t note, root; int16_t mask; } chord;
    int32_t offset;
    uint32_t fps, frame_flags;
    int32_t next_clock;
} Context;
typedef struct {
    int32_t mode, format, samples, inputs, outputs;
    Bus *in, *out;
    void *changes_in, *changes_out, *events_in, *events_out;
    Context *context;
} Process;
_Static_assert(sizeof(ClassInfo) == 116 && sizeof(ClassInfo2) == 440 && sizeof(ClassInfoW) == 696, "class ABI");
_Static_assert(sizeof(BusInfo) == 276 && sizeof(ParameterInfo) == 792, "component ABI");
_Static_assert(sizeof(Setup) == 24 && sizeof(Bus) == 24 && sizeof(Context) == 112 && sizeof(Process) == 80, "audio ABI");

typedef struct {
    Result (*query)(void *, const UID, void **);
    uint32_t (*retain)(void *);
    uint32_t (*release)(void *);
} Unknown;
typedef struct {
    Unknown base;
    Result (*info)(void *, FactoryInfo *);
    int32_t (*count)(void *);
    Result (*basic)(void *, int32_t, ClassInfo *);
    Result (*create)(void *, const UID, const UID, void **);
    Result (*extended)(void *, int32_t, ClassInfo2 *);
    Result (*unicode)(void *, int32_t, ClassInfoW *);
    Result (*context)(void *, void *);
} Factory;
typedef struct {
    Unknown base;
    Result (*initialize)(void *, void *);
    Result (*terminate)(void *);
    Result (*controller_id)(void *, UID);
    Result (*io_mode)(void *, int32_t);
    int32_t (*bus_count)(void *, int32_t, int32_t);
    Result (*bus_info)(void *, int32_t, int32_t, int32_t, BusInfo *);
    Result (*routing)(void *, void *, void *);
    Result (*activate)(void *, int32_t, int32_t, int32_t, uint8_t);
    Result (*active)(void *, uint8_t);
    Result (*set_state)(void *, void *);
    Result (*get_state)(void *, void *);
} ComponentVt;
typedef struct {
    Unknown base;
    Result (*arrange)(void *, uint64_t *, int32_t, uint64_t *, int32_t);
    Result (*arrangement)(void *, int32_t, int32_t, uint64_t *);
    Result (*supports)(void *, int32_t);
    uint32_t (*latency)(void *);
    Result (*setup)(void *, Setup *);
    Result (*processing)(void *, uint8_t);
    Result (*process)(void *, Process *);
    uint32_t (*tail)(void *);
} Processor;
typedef struct {
    Unknown base;
    Result (*initialize)(void *, void *);
    Result (*terminate)(void *);
    Result (*component_state)(void *, void *);
    Result (*set_state)(void *, void *);
    Result (*get_state)(void *, void *);
    int32_t (*count)(void *);
    Result (*info)(void *, int32_t, ParameterInfo *);
    Result (*display)(void *, uint32_t, double, Text);
    Result (*parse)(void *, uint32_t, uint16_t *, double *);
    double (*to_plain)(void *, uint32_t, double);
    double (*to_normal)(void *, uint32_t, double);
    double (*get)(void *, uint32_t);
    Result (*set)(void *, uint32_t, double);
    Result (*handler)(void *, void *);
    void *(*view)(void *, const char *);
} Controller;
typedef struct {
    Unknown base;
    Result (*supported)(void *, const char *);
    Result (*attach)(void *, void *, const char *);
    Result (*remove)(void *);
    Result (*wheel)(void *, float);
    Result (*key_down)(void *, uint16_t, int16_t, int16_t);
    Result (*key_up)(void *, uint16_t, int16_t, int16_t);
    Result (*size)(void *, ViewRect *);
    Result (*on_size)(void *, ViewRect *);
    Result (*focus)(void *, uint8_t);
    Result (*frame)(void *, void *);
    Result (*resizable)(void *);
    Result (*constrain)(void *, ViewRect *);
} PlugView;
typedef struct { Unknown base; Result (*resize)(void *, void *, ViewRect *); } PlugFrame;
#ifdef __linux__
typedef struct { Unknown base; void (*on_fd)(void *, int); } EventHandler;
typedef struct { Unknown base; void (*on_timer)(void *); } TimerHandler;
typedef struct {
    Unknown base;
    Result (*register_fd)(void *, void *, int);
    Result (*unregister_fd)(void *, void *);
    Result (*register_timer)(void *, void *, uint64_t);
    Result (*unregister_timer)(void *, void *);
} RunLoop;
#endif
#ifdef _WIN32
typedef struct { Unknown base; Result (*set_scale)(void *, float); } ContentScale;
#endif
typedef struct {
    Unknown base;
    Result (*read)(void *, void *, int32_t, int32_t *);
    Result (*write)(void *, const void *, int32_t, int32_t *);
    Result (*seek)(void *, int64_t, int32_t, int64_t *);
    Result (*tell)(void *, int64_t *);
} Stream;
typedef struct {
    Unknown base;
    int32_t (*count)(void *);
    void *(*at)(void *, int32_t);
    void *(*add)(void *, const uint32_t *, int32_t *);
} Changes;
typedef struct {
    Unknown base;
    uint32_t (*id)(void *);
    int32_t (*count)(void *);
    Result (*get)(void *, int32_t, int32_t *, double *);
    Result (*add)(void *, int32_t, double, int32_t *);
} Queue;
typedef struct {
    Unknown base;
    int32_t (*count)(void *);
    Result (*get)(void *, int32_t, void *);
    Result (*add)(void *, void *);
} Events;
typedef struct {
    Unknown base;
    Result (*begin)(void *, uint32_t);
    Result (*perform)(void *, uint32_t, double);
    Result (*end)(void *, uint32_t);
    Result (*restart)(void *, int32_t);
} Handler;
typedef struct {
    Unknown base;
    Result (*dirty)(void *, uint8_t);
    Result (*open)(void *, const char *);
    Result (*start)(void *);
    Result (*finish)(void *);
} Handler2;
typedef struct {
    Unknown base;
    Result (*connect)(void *, void *);
    Result (*disconnect)(void *, void *);
    Result (*notify)(void *, void *);
} Connection;
typedef struct { Unknown base; Result (*name)(void *, Text); Result (*create)(void *, UID, UID, void **); } Application;
typedef struct { Unknown base; Result (*supports)(void *, const UID); } Support;
typedef struct {
    Unknown base;
    const char *(*get)(void *);
    void (*set)(void *, const char *);
    void *(*attributes)(void *);
} Message;
typedef struct {
    Unknown base;
    Result (*set_int)(void *, const char *, int64_t);
    Result (*get_int)(void *, const char *, int64_t *);
    Result (*set_float)(void *, const char *, double);
    Result (*get_float)(void *, const char *, double *);
    Result (*set_string)(void *, const char *, const uint16_t *);
    Result (*get_string)(void *, const char *, uint16_t *, uint32_t);
    Result (*set_binary)(void *, const char *, const void *, uint32_t);
    Result (*get_binary)(void *, const char *, const void **, uint32_t *);
} Attributes;

static inline const void *vtable(const void *object) {
    const void *v;
    memcpy(&v, object, sizeof v);
    return v;
}
#define VT(type, object) ((const type *)vtable(object))
static inline bool same(const UID a, const UID b) { return a && b && memcmp(a, b, 16) == 0; }
static inline void *query(void *p, const UID id) {
    void *out = NULL;
    return p && VT(Unknown,p)->query(p, id, &out) == OK ? out : NULL;
}
static inline void drop(void *p) { if (p) VT(Unknown,p)->release(p); }
