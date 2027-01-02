#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

/* Public Linux LP64 ABI. Only the two documented value layouts below cross
 * the opaque object boundary. Pango indices count UTF-8 bytes, not glyphs. */
typedef struct _PangoFontMap PangoFontMap;
typedef struct _PangoFcFontMap PangoFcFontMap;
typedef struct _PangoContext PangoContext;
typedef struct _PangoFontFamily PangoFontFamily;
typedef struct _PangoLayout PangoLayout;
typedef struct _PangoLayoutLine PangoLayoutLine;
typedef struct _PangoAttrList PangoAttrList;
typedef struct _PangoAttrClass PangoAttrClass;
typedef struct _PangoAttribute {
    const PangoAttrClass *klass;
    unsigned start_index, end_index;
} PangoAttribute;
typedef struct _PangoRectangle { int x, y, width, height; } PangoRectangle;
typedef struct _cairo cairo_t;
typedef struct _cairo_font_options cairo_font_options_t;
typedef unsigned cairo_antialias_t;
typedef struct _cairo_surface cairo_surface_t;
typedef struct _FcConfig FcConfig;
typedef struct _FcPattern FcPattern;
typedef struct _FcBlanks FcBlanks;
typedef unsigned PangoStyle, PangoWeight, PangoWrapMode, PangoEllipsizeMode;
typedef int cairo_format_t;
typedef unsigned cairo_status_t, FcResult;
enum { SCALE = 1024, ARGB32 = 0, WORD_CHAR = 2, ITALIC = 2, END = 3 };

#define PG_API(F) \
    F(cr, cairo_font_options_t *, cairo_font_options_create, (void)) \
    F(cr, void, cairo_font_options_destroy, (cairo_font_options_t *)) \
    F(cr, void, cairo_font_options_set_antialias, (cairo_font_options_t *, cairo_antialias_t)) \
    F(pc, void, pango_cairo_context_set_font_options, (PangoContext *, const cairo_font_options_t *)) \
    F(pc, PangoFontMap *, pango_cairo_font_map_new, (void)) \
    F(pc, void, pango_cairo_show_layout_line, (cairo_t *, PangoLayoutLine *)) \
    F(pc, void, pango_cairo_layout_line_path, (cairo_t *, PangoLayoutLine *)) \
    F(ft, void, pango_fc_font_map_set_config, (PangoFcFontMap *, FcConfig *)) \
    F(ft, void, pango_fc_font_map_shutdown, (PangoFcFontMap *)) \
    F(pg, PangoContext *, pango_font_map_create_context, (PangoFontMap *)) \
    F(pg, void, pango_font_map_list_families, (PangoFontMap *, PangoFontFamily ***, int *)) \
    F(pg, const char *, pango_font_family_get_name, (PangoFontFamily *)) \
    F(pg, PangoLayout *, pango_layout_new, (PangoContext *)) \
    F(pg, void, pango_layout_set_text, (PangoLayout *, const char *, int)) \
    F(pg, void, pango_layout_set_attributes, (PangoLayout *, PangoAttrList *)) \
    F(pg, void, pango_layout_set_wrap, (PangoLayout *, PangoWrapMode)) \
    F(pg, void, pango_layout_set_width, (PangoLayout *, int)) \
    F(pg, void, pango_layout_set_height, (PangoLayout *, int)) \
    F(pg, void, pango_layout_set_ellipsize, (PangoLayout *, PangoEllipsizeMode)) \
    F(pg, PangoLayoutLine *, pango_layout_get_line_readonly, (PangoLayout *, int)) \
    F(pg, int, pango_layout_line_get_start_index, (PangoLayoutLine *)) \
    F(pg, int, pango_layout_line_get_length, (PangoLayoutLine *)) \
    F(pg, void, pango_layout_line_get_pixel_extents, (PangoLayoutLine *, PangoRectangle *, PangoRectangle *)) \
    F(pg, void, pango_layout_line_index_to_x, (PangoLayoutLine *, int, int, int *)) \
    F(pg, PangoAttrList *, pango_attr_list_new, (void)) \
    F(pg, void, pango_attr_list_insert, (PangoAttrList *, PangoAttribute *)) \
    F(pg, void, pango_attr_list_unref, (PangoAttrList *)) \
    F(pg, PangoAttribute *, pango_attr_family_new, (const char *)) \
    F(pg, PangoAttribute *, pango_attr_size_new_absolute, (int)) \
    F(pg, PangoAttribute *, pango_attr_style_new, (PangoStyle)) \
    F(pg, PangoAttribute *, pango_attr_weight_new, (PangoWeight)) \
    F(pg, PangoAttribute *, pango_attr_foreground_new, (uint16_t, uint16_t, uint16_t)) \
    F(pg, PangoAttribute *, pango_attr_foreground_alpha_new, (uint16_t)) \
    F(pg, PangoAttribute *, pango_attr_letter_spacing_new, (int)) \
    F(pg, PangoAttribute *, pango_attr_shape_new, (const PangoRectangle *, const PangoRectangle *)) \
    F(cr, cairo_surface_t *, cairo_image_surface_create_for_data, (unsigned char *, cairo_format_t, int, int, int)) \
    F(cr, cairo_t *, cairo_create, (cairo_surface_t *)) \
    F(cr, cairo_status_t, cairo_status, (cairo_t *)) \
    F(cr, void, cairo_surface_flush, (cairo_surface_t *)) \
    F(cr, void, cairo_surface_destroy, (cairo_surface_t *)) \
    F(cr, void, cairo_destroy, (cairo_t *)) \
    F(cr, void, cairo_set_source_rgba, (cairo_t *, double, double, double, double)) \
    F(cr, void, cairo_set_line_width, (cairo_t *, double)) \
    F(cr, void, cairo_set_line_join, (cairo_t *, int)) \
    F(cr, void, cairo_set_line_cap, (cairo_t *, int)) \
    F(cr, void, cairo_move_to, (cairo_t *, double, double)) \
    F(cr, void, cairo_arc, (cairo_t *, double, double, double, double, double)) \
    F(cr, void, cairo_rectangle, (cairo_t *, double, double, double, double)) \
    F(cr, void, cairo_clip, (cairo_t *)) \
    F(cr, void, cairo_fill, (cairo_t *)) \
    F(cr, void, cairo_stroke, (cairo_t *)) \
    F(fc, FcConfig *, FcInitLoadConfigAndFonts, (void)) \
    F(fc, FcConfig *, FcConfigCreate, (void)) \
    F(fc, void, FcConfigDestroy, (FcConfig *)) \
    F(fc, int, FcConfigAppFontAddFile, (FcConfig *, const unsigned char *)) \
    F(fc, FcPattern *, FcFreeTypeQuery, (const unsigned char *, unsigned, FcBlanks *, int *)) \
    F(fc, FcResult, FcPatternGetString, (const FcPattern *, const char *, int, unsigned char **)) \
    F(fc, void, FcPatternDestroy, (FcPattern *)) \
    F(go, void, g_object_unref, (void *)) \
    F(gl, void, g_free, (void *))

#define FIELD(lib, ret, name, args) ret (*name) args;
static struct { PG_API(FIELD) } api;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static int ready;

static void load(void) {
    void *pc = dlopen("libpangocairo-1.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    if (!pc) return;
    void *pg = dlopen("libpango-1.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    void *ft = dlopen("libpangoft2-1.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    void *cr = dlopen("libcairo.so.2", RTLD_LAZY | RTLD_LOCAL);
    void *fc = dlopen("libfontconfig.so.1", RTLD_LAZY | RTLD_LOCAL);
    void *go = dlopen("libgobject-2.0.so.0", RTLD_LAZY | RTLD_LOCAL);
    void *gl = dlopen("libglib-2.0.so.0", RTLD_LAZY | RTLD_LOCAL);
#define RESOLVE(lib, ret, name, args) if (!lib || !(api.name = dlsym(lib, #name))) return;
    PG_API(RESOLVE)
    ready = 1;
}

typedef struct Font {
    uint64_t owner, token;
    int fd;
    unsigned char path[32];
    struct Font *next;
} Font;
static Font *fonts;
/* Cache only the current provider. Invalidate before closing a descriptor:
 * fontconfig and FreeType may open its /proc path lazily. */
static PangoFontMap *map;
static uint64_t current;
static void invalidate(void) {
    if (map) {
        /* Drop the map's reference to the private FcConfig before shutdown. */
        api.pango_fc_font_map_set_config((PangoFcFontMap *)map, NULL);
        api.pango_fc_font_map_shutdown((PangoFcFontMap *)map);
        api.g_object_unref(map);
        map = NULL;
    }
}

static int select_fonts(uint64_t owner) {
    if (map && current == owner) return 1;
    invalidate();
    FcConfig *config = api.FcInitLoadConfigAndFonts();
    if (!config) config = api.FcConfigCreate();
    if (!config) return 0;
    for (Font *p = fonts; p; p = p->next) {
        if (p->owner == owner && !api.FcConfigAppFontAddFile(config, p->path)) {
            api.FcConfigDestroy(config);
            return 0;
        }
    }
    map = api.pango_cairo_font_map_new();
    if (map) api.pango_fc_font_map_set_config((PangoFcFontMap *)map, config);
    api.FcConfigDestroy(config);
    current = owner;
    return map != NULL;
}

int32_t blood_pg_register_font(uint64_t owner, uint64_t token, const uint8_t *data,
                               size_t size, uint8_t *out, size_t capacity) {
    pthread_once(&once, load);
    if (!ready) return -2;
    if (!data || !out || size < 12 || size > 67108864) return -1;
    Font *p = calloc(1, sizeof(*p));
    if (!p) return -1;
    p->fd = memfd_create("typeset", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (p->fd < 0 || write(p->fd, data, size) != (ssize_t)size ||
        fcntl(p->fd, F_ADD_SEALS, F_SEAL_WRITE | F_SEAL_GROW | F_SEAL_SHRINK | F_SEAL_SEAL)) goto bad;
    unsigned char *s = p->path + sizeof(p->path) - 1;
    unsigned number = (unsigned)p->fd;
    do { *--s = '0' + number % 10; number /= 10; } while (number);
    memcpy(p->path, "/proc/self/fd/", 14);
    memmove(p->path + 14, s, strlen((char *)s) + 1);
    int count = 0;
    FcPattern *pattern = api.FcFreeTypeQuery(p->path, 0, NULL, &count);
    if (!pattern) goto bad;
    unsigned char *name = NULL;
    size_t n = api.FcPatternGetString(pattern, "family", 0, &name) == 0 && name ? strlen((char *)name) : 0;
    if (n && n <= capacity) memcpy(out, name, n);
    api.FcPatternDestroy(pattern);
    if (!n || n > capacity) goto bad;
    pthread_mutex_lock(&lock);
    p->owner = owner;
    p->token = token;
    p->next = fonts;
    fonts = p;
    invalidate();
    int ok = select_fonts(owner);
    if (!ok) fonts = p->next;
    pthread_mutex_unlock(&lock);
    if (ok) return (int32_t)n;
bad:
    if (p->fd >= 0) close(p->fd);
    free(p);
    return -1;
}

static int remove_fonts(uint64_t owner, uint64_t token, int all) {
    int removed = 0;
    pthread_mutex_lock(&lock);
    if (current == owner) invalidate();
    Font **link = &fonts;
    while (*link) {
        Font *p = *link;
        if (p->owner == owner && (all || p->token == token)) {
            *link = p->next;
            close(p->fd);
            free(p);
            removed = 1;
            if (!all) break;
        } else link = &p->next;
    }
    pthread_mutex_unlock(&lock);
    return removed;
}

int32_t blood_pg_unregister_font(uint64_t owner, uint64_t token) {
    pthread_once(&once, load);
    return ready ? remove_fonts(owner, token, 0) : -2;
}
void blood_pg_clear_fonts(uint64_t owner) { remove_fonts(owner, 0, 1); }

int32_t blood_pg_list_fonts(uint64_t owner, uint8_t *out, size_t capacity) {
    pthread_once(&once, load);
    if (!ready) return -2;
    pthread_mutex_lock(&lock);
    size_t n = 0;
    if (select_fonts(owner)) {
        PangoFontFamily **families = NULL;
        int count = 0;
        api.pango_font_map_list_families(map, &families, &count);
        for (int i = 0; i < count; ++i) {
            const char *name = api.pango_font_family_get_name(families[i]);
            size_t bytes = strlen(name) + 1;
            if (out && n + bytes <= capacity) memcpy(out + n, name, bytes);
            n += bytes;
        }
        api.g_free(families);
    }
    pthread_mutex_unlock(&lock);
    return n && n <= INT_MAX ? (int32_t)n : -1;
}

typedef struct {
    uint32_t canvas_width, canvas_height, x, y, width, height, wrap, limit, ellipsis;
    uint32_t horizontal, vertical, line_height, background, padding, radius, stroke, stroke_color;
    int32_t shadow_x, shadow_y;
    uint32_t shadow_color, flags;
} BoxInfo;
enum { PG_FLAG_NO_WRAP = 1u, PG_FLAG_EXACT_LH = 2u };
typedef struct {
    uint32_t family, text, size, weight, italic, color;
    int32_t tracking;
    uint32_t id, width, height;
} Run;
typedef struct { uint32_t id, x, y, width, height; } Position;
typedef struct { uint32_t width, height, lines, cut, count; } Output;
typedef struct { const Run *run; uint32_t index; } Slot;
typedef struct { PangoLayoutLine *line; PangoRectangle rect; unsigned height; } Row;

static void add(PangoAttrList *attrs, PangoAttribute *a, unsigned start, unsigned end) {
    a->start_index = start;
    a->end_index = end;
    api.pango_attr_list_insert(attrs, a);
}

static void style(PangoAttrList *attrs, const Run *r, const char *family, unsigned a, unsigned z) {
    add(attrs, api.pango_attr_family_new(*family ? family : "Sans"), a, z);
    add(attrs, api.pango_attr_size_new_absolute((int)r->size * SCALE), a, z);
    add(attrs, api.pango_attr_weight_new(r->weight), a, z);
    if (r->italic) add(attrs, api.pango_attr_style_new(ITALIC), a, z);
    if (r->tracking) add(attrs, api.pango_attr_letter_spacing_new(r->tracking * SCALE), a, z);
    unsigned c = r->color;
    add(attrs, api.pango_attr_foreground_new((c >> 24) * 257, (c >> 16 & 255) * 257,
                                            (c >> 8 & 255) * 257), a, z);
    /* Pango treats a zero foreground alpha as unspecified. The smallest
     * explicit 16-bit alpha rounds to transparent on the ARGB32 surface. */
    unsigned alpha = (c & 255) * 257;
    add(attrs, api.pango_attr_foreground_alpha_new(alpha ? alpha : 1), a, z);
}

/* Shape an isolated last line again with an explicit ellipsis. This also
 * handles a hard break, where Pango's per-paragraph limit would do nothing. */
static PangoLayout *layout(PangoContext *ctx, const Run *runs, size_t n, const uint8_t *strings,
                           const char *text, unsigned a, unsigned z, int width, int shorten) {
    PangoLayout *l = api.pango_layout_new(ctx);
    PangoAttrList *attrs = api.pango_attr_list_new();
    unsigned index = 0;
    char family[1025] = {0};
    const Run *last = runs;
    for (size_t i = 0; i < n && index < z; ++i) {
        const Run *r = runs + i;
        unsigned start = index;
        index += r->width ? 3 : r->text;
        if (index > a && index > start) {
            if (r->family) memcpy(family, strings, r->family);
            family[r->family] = 0;
            unsigned from = start > a ? start - a : 0, to = (index < z ? index : z) - a;
            if (r->width) {
                PangoRectangle ink = {0}, rect = {0, -(int)r->height * SCALE,
                                                  (int)r->width * SCALE, (int)r->height * SCALE};
                add(attrs, api.pango_attr_shape_new(&ink, &rect), from, to);
            } else {
                style(attrs, r, family, from, to);
                last = r;
            }
        }
        if (strings) strings += r->family + r->text;
    }
    if (shorten) {
        style(attrs, last, family, z - a, z - a + 3);
        api.pango_layout_set_ellipsize(l, END);
        api.pango_layout_set_height(l, -1);
    }
    api.pango_layout_set_text(l, text + a, (int)(z - a) + (shorten ? 3 : 0));
    api.pango_layout_set_attributes(l, attrs);
    api.pango_attr_list_unref(attrs);
    api.pango_layout_set_width(l, width < 0 ? -1 : width * SCALE);
    api.pango_layout_set_wrap(l, WORD_CHAR);
    return l;
}

static void color(cairo_t *cr, uint32_t c) {
    api.cairo_set_source_rgba(cr, (c >> 24) / 255., (c >> 16 & 255) / 255.,
                              (c >> 8 & 255) / 255., (c & 255) / 255.);
}

static void background(cairo_t *cr, const BoxInfo *b) {
    double x = b->x, y = b->y, w = b->width, h = b->height, r = b->radius;
    if (r > w / 2) r = w / 2;
    if (r > h / 2) r = h / 2;
    if (b->background & 255) {
        color(cr, b->background);
        if (!r) api.cairo_rectangle(cr, x, y, w, h);
        else {
            const double q = 1.5707963267948966;
            api.cairo_arc(cr, x+w-r, y+r, r, -q, 0);
            api.cairo_arc(cr, x+w-r, y+h-r, r, 0, q);
            api.cairo_arc(cr, x+r, y+h-r, r, q, 2*q);
            api.cairo_arc(cr, x+r, y+r, r, 2*q, 3*q);
        }
        api.cairo_fill(cr);
    }
    if (b->flags & PG_FLAG_NO_WRAP) {
        api.cairo_rectangle(cr, x, y, w, h);
    } else {
        unsigned pad = b->padding;
        api.cairo_rectangle(cr, x+pad, y+pad, w-2*pad, h-2*pad);
    }
    api.cairo_clip(cr);
}

static int visual_order(const void *a, const void *b) {
    const Position *left = a, *right = b;
    return (int)left->x - (int)right->x;
}

static Row measure(PangoLayoutLine *line, unsigned min, int exact) {
    Row r = { .line = line };
    api.pango_layout_line_get_pixel_extents(line, NULL, &r.rect);
    if (exact && min > 0) r.height = min;
    else r.height = r.rect.height > (int)min ? (unsigned)r.rect.height : min;
    return r;
}

static unsigned align(unsigned mode, unsigned extra) {
    return mode == 1 ? extra / 2 : mode == 2 ? extra : 0;
}

int32_t blood_pg_layout(uint64_t owner, const BoxInfo *b, const Run *runs, size_t count,
                        const uint8_t *strings, size_t bytes, uint8_t *pixels, size_t length,
                        Position *slots, size_t slot_count, Output *out) {
    pthread_once(&once, load);
    if (!ready) return -2;
    if (!b || !out || (count && !runs) || (bytes && !strings) || (slot_count && !slots) ||
        count > 16384 || slot_count > count || bytes > 1048576 ||
        b->canvas_width > 16384 || b->canvas_height > 16384 ||
        b->x >= b->canvas_width || b->y >= b->canvas_height ||
        b->width > b->canvas_width - b->x || b->height > b->canvas_height - b->y ||
        b->stroke > 256 || b->padding > 16384 || b->line_height > 16384 ||
        b->shadow_x < -1000 || b->shadow_x > 1000 || b->shadow_y < -1000 || b->shadow_y > 1000 ||
        (length && (!pixels || length != (size_t)b->canvas_width * b->canvas_height * 4))) return -1;
    int has_shadow = (b->shadow_color & 255) != 0;
    unsigned sx_neg = has_shadow && b->shadow_x < 0 ? (unsigned)(-b->shadow_x) : 0u;
    unsigned sx_pos = has_shadow && b->shadow_x > 0 ? (unsigned)(b->shadow_x) : 0u;
    unsigned sy_neg = has_shadow && b->shadow_y < 0 ? (unsigned)(-b->shadow_y) : 0u;
    unsigned sy_pos = has_shadow && b->shadow_y > 0 ? (unsigned)(b->shadow_y) : 0u;
    unsigned pad_l = b->padding + b->stroke + sx_neg;
    unsigned pad_r = b->padding + b->stroke + sx_pos;
    unsigned pad_t = b->padding + b->stroke + sy_neg;
    unsigned pad_b = b->padding + b->stroke + sy_pos;
    if (b->width <= pad_l + pad_r || b->height <= pad_t + pad_b) return -1;
    unsigned width = b->width - pad_l - pad_r, height = b->height - pad_t - pad_b;
    unsigned wrap = b->wrap && b->wrap < width ? b->wrap : width;
    int no_wrap = (b->flags & PG_FLAG_NO_WRAP) != 0;
    int exact_lh = (b->flags & PG_FLAG_EXACT_LH) != 0;
    *out = (Output){0};
    char *text = malloc(bytes + slot_count * 3 + 4);
    Slot *gaps = calloc(slot_count + 1, sizeof(*gaps));
    Row *rows = calloc(height + 1, sizeof(*rows));
    int result = -1;
    if (!text || !gaps || !rows) goto done;
    size_t offset = 0, ngaps = 0;
    unsigned n = 0;
    for (size_t i = 0; i < count; ++i) {
        const Run *r = runs + i;
        if ((size_t)r->family + r->text > bytes - offset || !r->size || r->size > 4096 ||
            r->tracking < -4096 || r->tracking > 4096 || r->family > 1024 ||
            r->width > 16384 || r->height > 16384) goto done;
        offset += r->family;
        if (r->width) {
            if (ngaps == slot_count || r->text || !r->height) goto done;
            gaps[ngaps++] = (Slot){r, n};
            memcpy(text+n, "\xef\xbf\xbc", 3);
            n += 3;
        } else if (r->text) {
            memcpy(text+n, strings+offset, r->text);
            n += r->text;
            offset += r->text;
        }
    }
    if (offset != bytes || memchr(text, 0, n)) goto done;
    pthread_mutex_lock(&lock);
    if (!select_fonts(owner)) { pthread_mutex_unlock(&lock); goto done; }
    PangoContext *context = api.pango_font_map_create_context(map);
    /* LCD masks have independent channel coverage and cannot represent
     * a single alpha on a transparent overlay. Use grayscale coverage. */
    cairo_font_options_t *options = api.cairo_font_options_create();
    api.cairo_font_options_set_antialias(options, 2);
    api.pango_cairo_context_set_font_options(context, options);
    api.cairo_font_options_destroy(options);
    PangoLayout *full = layout(context, runs, count, strings, text, 0, n, no_wrap ? -1 : (int)wrap, 0);
    PangoLayout *tail = NULL;
    unsigned base = 0;
    while (n) {
        PangoLayoutLine *line = api.pango_layout_get_line_readonly(full, (int)out->lines);
        if (!line) break;
        Row row = measure(line, b->line_height, exact_lh);
        if (!row.height) row.height = 1;
        if ((b->limit && out->lines >= b->limit) || row.height > height - out->height) {
            out->cut = 1;
            break;
        }
        rows[out->lines++] = row;
        out->height += row.height;
        if (!no_wrap && row.rect.width > (int)wrap) out->cut = 1;
    }
    if (out->cut && out->lines && b->ellipsis) {
        Row *last = rows + out->lines - 1;
        base = api.pango_layout_line_get_start_index(last->line);
        unsigned end = base + api.pango_layout_line_get_length(last->line);
        memcpy(text + end, "\xe2\x80\xa6", 3);
        tail = layout(context, runs, count, strings, text, base, end, (int)wrap, 1);
        Row row = measure(api.pango_layout_get_line_readonly(tail, 0), b->line_height, exact_lh);
        out->height -= last->height;
        if (row.height > height - out->height) --out->lines;
        else { *last = row; out->height += row.height; }
    }
    for (unsigned i = 0; i < out->lines; ++i) {
        int rw = rows[i].rect.width;
        unsigned w = rw <= 0 ? 0u : (!no_wrap && rw > (int)wrap ? wrap : (unsigned)rw);
        if (w > out->width) out->width = w;
    }
    unsigned align_w = width;
    if (no_wrap && out->width > width) {
        align_w = out->width < 8192u ? out->width : 8192u;
    }
    cairo_surface_t *surface = NULL;
    cairo_t *cr = NULL;
    if (length) {
        surface = api.cairo_image_surface_create_for_data(pixels, ARGB32, b->canvas_width,
                                                           b->canvas_height, b->canvas_width * 4);
        cr = api.cairo_create(surface);
        background(cr, b);
    }
    unsigned y = b->y + pad_t + align(b->vertical, height - out->height);
    size_t next = 0;
    for (unsigned i = 0; i < out->lines; ++i) {
        Row r = rows[i];
        unsigned w = r.rect.width <= 0 ? 0u : (!no_wrap && r.rect.width > (int)wrap ? wrap : (unsigned)r.rect.width);
        unsigned extra = align_w > w ? align_w - w : 0u;
        int x = (int)(b->x + pad_l + align(b->horizontal, extra)) - r.rect.x;
        int baseline = (int)y + ((int)r.height - r.rect.height) / 2 - r.rect.y;
        if (cr) {
            if (has_shadow) {
                color(cr, b->shadow_color);
                api.cairo_move_to(cr, x + b->shadow_x, baseline + b->shadow_y);
                api.pango_cairo_layout_line_path(cr, r.line);
                api.cairo_fill(cr);
            }
            if (b->stroke && (b->stroke_color & 255)) {
                color(cr, b->stroke_color);
                api.cairo_set_line_width(cr, b->stroke * 2);
                api.cairo_set_line_join(cr, 1);
                api.cairo_set_line_cap(cr, 1);
                api.cairo_move_to(cr, x, baseline);
                api.pango_cairo_layout_line_path(cr, r.line);
                api.cairo_stroke(cr);
            }
            color(cr, UINT32_MAX);
            api.cairo_move_to(cr, x, baseline);
            api.pango_cairo_show_layout_line(cr, r.line);
        }
        unsigned shift = tail && i + 1 == out->lines && r.line == api.pango_layout_get_line_readonly(tail, 0) ? base : 0;
        unsigned start = shift + api.pango_layout_line_get_start_index(r.line);
        unsigned end = start + api.pango_layout_line_get_length(r.line);
        unsigned first = out->count;
        while (next < ngaps && gaps[next].index < end) {
            Slot gap = gaps[next++];
            const Run *s = gap.run;
            if (gap.index < start) continue;
            int left, right;
            api.pango_layout_line_index_to_x(r.line, gap.index - shift, 0, &left);
            api.pango_layout_line_index_to_x(r.line, gap.index - shift, 1, &right);
            if (abs(right - left) != (int)s->width * SCALE) continue;
            int sx = x + (left < right ? left : right) / SCALE, sy = baseline - (int)s->height;
            if (sx < (int)(b->x + pad_l) || sy < (int)(b->y + pad_t) ||
                sx + s->width > b->x + pad_l + width || sy + s->height > b->y + pad_t + height) continue;
            slots[out->count++] = (Position){s->id, (unsigned)sx, (unsigned)sy, s->width, s->height};
        }
        if (out->count > first + 1) qsort(slots + first, out->count - first, sizeof(Position), visual_order);
        y += r.height;
    }
    result = 0;
    if (cr) {
        api.cairo_surface_flush(surface);
        if (api.cairo_status(cr)) result = -1;
        api.cairo_destroy(cr);
        api.cairo_surface_destroy(surface);
    }
    if (tail) api.g_object_unref(tail);
    api.g_object_unref(full);
    api.g_object_unref(context);
    pthread_mutex_unlock(&lock);
done:
    free(rows);
    free(gaps);
    free(text);
    return result;
}
