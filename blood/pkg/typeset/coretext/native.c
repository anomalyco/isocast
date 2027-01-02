#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CoreGraphics.h>
#include <CoreText/CoreText.h>
#include <math.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    uint32_t canvas_width, canvas_height, x, y, width, height;
    uint32_t wrap, limit, ellipsis, horizontal, vertical;
    uint32_t line_height, background, padding, radius, stroke, stroke_color;
    int32_t shadow_x, shadow_y;
    uint32_t shadow_color, flags;
} BoxInfo;

enum { CT_FLAG_NO_WRAP = 1u, CT_FLAG_EXACT_LH = 2u };

typedef struct {
    uint32_t family, text, size, weight, italic, color;
    int32_t tracking;
    uint32_t id, width, height;
} Run;

typedef struct { uint32_t id, x, y, width, height; } Position;
typedef struct { uint32_t width, height, lines, cut, count; } Output;

static void drop(CFTypeRef obj) {
    if (obj) CFRelease(obj);
}

// Keep the retained CGFont in C, never in a caller-supplied address.
// Only registration changes need serialization; shaping is per call.
typedef struct Registration {
    uint64_t owner, token;
    CGFontRef font;
    struct Registration *next;
} Registration;

static Registration *fonts;
static pthread_mutex_t font_lock = PTHREAD_MUTEX_INITIALIZER;

static CFIndex utf8(CFStringRef s, uint8_t *out, size_t capacity) {
    CFIndex n = CFStringGetLength(s), used = 0;
    CFIndex converted = CFStringGetBytes(s, CFRangeMake(0, n), kCFStringEncodingUTF8,
                                         0, false, out, (CFIndex)capacity, &used);
    return converted == n ? used : -1;
}

int32_t blood_ct_register_font(uint64_t owner, uint64_t token, const uint8_t *bytes, size_t n,
                               uint8_t *name, size_t capacity) {
    if (!bytes || n < 12 || n > 67108864 || !name || !capacity) return -1;
    CFDataRef data = CFDataCreate(NULL, bytes, (CFIndex)n);
    CGDataProviderRef provider = data ? CGDataProviderCreateWithCFData(data) : NULL;
    CGFontRef font = provider ? CGFontCreateWithDataProvider(provider) : NULL;
    drop(provider);
    drop(data);
    if (!font) return -1;
    CFStringRef ps = CGFontCopyPostScriptName(font);
    CFIndex length = ps ? utf8(ps, name, capacity) : -1;
    drop(ps);
    Registration *entry = length > 0 ? malloc(sizeof(*entry)) : NULL;
    if (!entry) { drop(font); return -1; }

    pthread_mutex_lock(&font_lock);
    bool ok = CTFontManagerRegisterGraphicsFont(font, NULL);
    if (ok) {
        *entry = (Registration){owner, token, font, fonts};
        fonts = entry;
    }
    pthread_mutex_unlock(&font_lock);
    if (!ok) { free(entry); drop(font); return -1; }
    return (int32_t)length;
}

static int32_t remove_fonts(uint64_t owner, uint64_t token, bool all) {
    int32_t result = 0;
    pthread_mutex_lock(&font_lock);
    Registration **link = &fonts;
    while (*link) {
        Registration *e = *link;
        if (e->owner != owner || (!all && e->token != token)) {
            link = &e->next;
            continue;
        }
        bool ok = CTFontManagerUnregisterGraphicsFont(e->font, NULL);
        result = ok ? 1 : -1;
        if (!ok && !all) break;
        *link = e->next;
        drop(e->font);
        free(e);
        if (!all) break;
    }
    pthread_mutex_unlock(&font_lock);
    return result;
}

int32_t blood_ct_unregister_font(uint64_t owner, uint64_t token) {
    return remove_fonts(owner, token, false);
}

void blood_ct_clear_fonts(uint64_t owner) {
    remove_fonts(owner, 0, true);
}

// CTFontManager's system catalog can omit process-local graphics fonts.
static CFArrayRef font_names(void) {
    pthread_mutex_lock(&font_lock);
    CFArrayRef catalog = CTFontManagerCopyAvailablePostScriptNames();
    CFMutableArrayRef names = catalog ? CFArrayCreateMutableCopy(NULL, 0, catalog) : NULL;
    drop(catalog);
    if (names) {
        for (Registration *e = fonts; e; e = e->next) {
            CFStringRef ps = CGFontCopyPostScriptName(e->font);
            CFRange all = CFRangeMake(0, CFArrayGetCount(names));
            if (ps && !CFArrayContainsValue(names, all, ps)) CFArrayAppendValue(names, ps);
            drop(ps);
        }
    }
    pthread_mutex_unlock(&font_lock);
    return names;
}

// A changing font catalog can outgrow a first pass. Return the full byte count.
int32_t blood_ct_list_fonts(uint8_t *out, size_t capacity) {
    CFArrayRef names = font_names();
    if (!names) return -1;
    size_t total = 0;
    for (CFIndex i = 0; i < CFArrayGetCount(names); ++i) {
        CFStringRef name = CFArrayGetValueAtIndex(names, i);
        uint8_t buf[1024];
        CFIndex len = utf8(name, buf, sizeof(buf));
        if (len <= 0) continue;
        if (total + (size_t)len + 1 > INT32_MAX) { drop(names); return -1; }
        if (out && total + (size_t)len < capacity) {
            memcpy(out + total, buf, (size_t)len);
            out[total + len] = 0;
        }
        total += (size_t)len + 1;
    }
    drop(names);
    return (int32_t)total;
}

static CGColorRef rgba(uint32_t color) {
    return CGColorCreateSRGB((color >> 24) / 255.0, ((color >> 16) & 255) / 255.0,
                             ((color >> 8) & 255) / 255.0, (color & 255) / 255.0);
}

static CFMutableDictionaryRef dictionary(void) {
    return CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                     &kCFTypeDictionaryValueCallBacks);
}

static bool set_number(CFMutableDictionaryRef attrs, CFStringRef key, double value) {
    CFNumberRef number = CFNumberCreate(NULL, kCFNumberDoubleType, &value);
    if (!number) return false;
    CFDictionarySetValue(attrs, key, number);
    drop(number);
    return true;
}

// CoreText's normalized weight axis is non-linear around regular and medium.
static double font_weight(uint32_t weight) {
    static const double values[] = {-1, -.8, -.6, -.4, 0, .23, .3, .4, .56, .62, 1};
    unsigned i = weight / 100;
    if (i >= 10) return 1;
    return values[i] + (values[i + 1] - values[i]) * (weight % 100) / 100.0;
}

static CTFontRef match_named_font(CFStringRef name, CGFloat size) {
    CFMutableDictionaryRef fam_attrs = dictionary();
    CTFontRef font = NULL;
    if (fam_attrs) {
        CFDictionarySetValue(fam_attrs, kCTFontFamilyNameAttribute, name);
        CTFontDescriptorRef desc = CTFontDescriptorCreateWithAttributes(fam_attrs);
        CTFontDescriptorRef matched = desc ? CTFontDescriptorCreateMatchingFontDescriptor(desc, NULL) : NULL;
        if (matched) font = CTFontCreateWithFontDescriptor(matched, size, NULL);
        drop(matched);
        drop(desc);
        drop(fam_attrs);
    }
    if (!font) {
        CTFontDescriptorRef desc = CTFontDescriptorCreateWithNameAndSize(name, size);
        CTFontDescriptorRef matched = desc ? CTFontDescriptorCreateMatchingFontDescriptor(desc, NULL) : NULL;
        if (matched) font = CTFontCreateWithFontDescriptor(matched, size, NULL);
        drop(matched);
        drop(desc);
    }
    if (!font) font = CTFontCreateWithName(CFSTR("Helvetica Neue"), size, NULL);
    return font;
}

static CTFontRef face(const Run *r, const uint8_t *family) {
    CFStringRef name = r->family ? CFStringCreateWithBytes(NULL, family, r->family,
                                                          kCFStringEncodingUTF8, false) : NULL;
    CTFontRef font = name ? match_named_font(name, r->size)
                          : CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, r->size, NULL);
    drop(name);
    if (!font) return NULL;
    if (r->weight != 400) {
        CFStringRef resolved = CTFontCopyFamilyName(font);
        CFMutableDictionaryRef attrs = dictionary(), traits = dictionary();
        if (resolved && attrs && traits && set_number(traits, kCTFontWeightTrait, font_weight(r->weight))) {
            CFDictionarySetValue(attrs, kCTFontFamilyNameAttribute, resolved);
            CFDictionarySetValue(attrs, kCTFontTraitsAttribute, traits);
            CTFontDescriptorRef desc = CTFontDescriptorCreateWithAttributes(attrs);
            CTFontRef weighted = desc ? CTFontCreateWithFontDescriptor(desc, r->size, NULL) : NULL;
            if (weighted) { drop(font); font = weighted; }
            drop(desc);
        }
        drop(traits);
        drop(attrs);
        drop(resolved);
    }
    if (r->italic && !(CTFontGetSymbolicTraits(font) & kCTFontItalicTrait)) {
        CTFontRef italic = CTFontCreateCopyWithSymbolicTraits(font, 0, NULL, kCTFontItalicTrait,
                                                             kCTFontItalicTrait);
        if (!italic) {
            CGAffineTransform shear = CGAffineTransformMake(1, 0, .2, 1, 0, 0);
            italic = CTFontCreateCopyWithAttributes(font, 0, &shear, NULL);
        }
        if (italic) { drop(font); font = italic; }
    }
    return font;
}

// CoreText owns this small copy until the last line, including truncation
// tokens and bidi runs, drops its delegate. No Blood borrow escapes the call.
static CGFloat slot_height(void *ref) { return ((Position *)ref)->height; }
static CGFloat slot_width(void *ref) { return ((Position *)ref)->width; }

static bool add_slot(CFMutableDictionaryRef attrs, const Run *r) {
    const CTRunDelegateCallbacks cb = {
        kCTRunDelegateCurrentVersion, free, slot_height, NULL, slot_width
    };
    Position *position = malloc(sizeof(*position));
    if (!position) return false;
    *position = (Position){r->id, 0, 0, r->width, r->height};
    CTRunDelegateRef delegate = CTRunDelegateCreate(&cb, position);
    if (!delegate) { free(position); return false; }
    CFDictionarySetValue(attrs, kCTRunDelegateAttributeName, delegate);
    drop(delegate);
    return true;
}

// mode: 0 = fill, 1 = shadow fill, 2 = outline stroke only (drawn under fill).
static bool append(CFMutableAttributedStringRef text, const BoxInfo *box, const Run *r,
                   const uint8_t *bytes, int mode) {
    if (!r->width && !r->text) return true;
    CFStringRef value = r->width ? CFRetain(CFSTR("\uFFFC"))
                                 : CFStringCreateWithBytes(NULL, bytes + r->family, r->text,
                                                           kCFStringEncodingUTF8, false);
    CFMutableDictionaryRef attrs = dictionary();
    CTFontRef font = face(r, bytes);
    uint32_t fg = r->width ? 0 : (mode == 1 ? box->shadow_color : (mode == 2 ? 0 : r->color));
    CGColorRef color = rgba(fg);
    bool ok = false;
    CFAttributedStringRef run = NULL;
    if (!value || !attrs || !font || !color) goto done;
    CFDictionarySetValue(attrs, kCTFontAttributeName, font);
    CFDictionarySetValue(attrs, kCTForegroundColorAttributeName, color);
    if (r->width) {
        if (!add_slot(attrs, r)) goto done;
    } else {
        if (r->tracking && !set_number(attrs, kCTTrackingAttributeName, r->tracking)) goto done;
        if (mode == 2 && box->stroke) {
            CGColorRef outline = rgba(box->stroke_color);
            if (!outline) goto done;
            CFDictionarySetValue(attrs, kCTStrokeColorAttributeName, outline);
            drop(outline);
            // Positive percentage strokes only (full 2*stroke width centered on
            // edge so `stroke` pixels extend outside before the fill paints over).
            if (!set_number(attrs, kCTStrokeWidthAttributeName, 200.0 * box->stroke / r->size)) goto done;
        }
    }
    run = CFAttributedStringCreate(NULL, value, attrs);
    if (run) {
        CFRange end = CFRangeMake(CFAttributedStringGetLength(text), 0);
        CFAttributedStringReplaceAttributedString(text, end, run);
        ok = true;
    }
done:
    drop(run);
    drop(color);
    drop(font);
    drop(attrs);
    drop(value);
    return ok;
}

static CFMutableAttributedStringRef build_text(const BoxInfo *b, const Run *runs, size_t count,
                                               const uint8_t *strings, size_t bytes, int mode) {
    CFMutableAttributedStringRef text = CFAttributedStringCreateMutable(NULL, 0);
    if (!text) return NULL;
    size_t offset = 0;
    for (size_t i = 0; i < count; ++i) {
        const Run *r = &runs[i];
        size_t size = (size_t)r->family + r->text;
        if (size > bytes - offset || !r->size ||
            !append(text, b, r, strings ? strings + offset : NULL, mode)) {
            drop(text);
            return NULL;
        }
        offset += size;
    }
    if (offset != bytes) { drop(text); return NULL; }
    return text;
}

typedef struct {
    CTLineRef ref;
    CFRange range;
    uint32_t width, height;
    CGFloat baseline;
    bool ellipsized;
} Line;

static bool line_metrics(Line *line, uint32_t minimum, bool exact) {
    CGFloat a = 0, d = 0, leading = 0;
    double w = CTLineGetTypographicBounds(line->ref, &a, &d, &leading);
    w -= CTLineGetTrailingWhitespaceWidth(line->ref);
    double h = a + d + fmax(0, leading);
    if (!isfinite(w) || !isfinite(h) || w > UINT32_MAX || h > UINT32_MAX) return false;
    line->width = (uint32_t)ceil(fmax(0, w));
    if (exact && minimum > 0) line->height = minimum;
    else line->height = (uint32_t)fmax(minimum, fmax(1, ceil(h)));
    line->baseline = round((line->height + a - d) * .5);
    return true;
}

static bool newline(UniChar ch) {
    return ch == '\r' || ch == '\n' || ch == 0x2028 || ch == 0x2029;
}

// A height/line limit may hide an explicit newline even when the last line
// would fit. Always append a styled token before asking for cluster-safe
// truncation. Never copy a run delegate onto the token.
static CTLineRef shortened(CFAttributedStringRef text, CFRange range, double width) {
    CFStringRef string = CFAttributedStringGetString(text);
    while (range.length) {
        UniChar ch = CFStringGetCharacterAtIndex(string, range.location + range.length - 1);
        if (ch != ' ' && ch != '\t' && !newline(ch)) break;
        --range.length;
    }
    CFIndex style = range.location + (range.length ? range.length - 1 : 0);
    while (style > range.location &&
           CFAttributedStringGetAttribute(text, style, kCTRunDelegateAttributeName, NULL)) --style;
    CFDictionaryRef attrs = CFAttributedStringGetAttributes(text, style, NULL);
    CFMutableDictionaryRef paint = CFDictionaryCreateMutableCopy(NULL, 0, attrs);
    if (!paint) return NULL;
    if (CFDictionaryContainsKey(paint, kCTRunDelegateAttributeName)) {
        CFDictionaryRemoveValue(paint, kCTRunDelegateAttributeName);
        CFDictionarySetValue(paint, kCTForegroundColorAttributeName, CGColorGetConstantColor(kCGColorWhite));
    }
    CFAttributedStringRef marks = CFAttributedStringCreate(NULL, CFSTR("\u2026"), paint);
    drop(paint);
    if (!marks) return NULL;
    CFMutableAttributedStringRef sample = CFAttributedStringCreateMutable(NULL, 0);
    CFAttributedStringRef part = CFAttributedStringCreateWithSubstring(NULL, text, range);
    CTLineRef token = CTLineCreateWithAttributedString(marks);
    CTLineRef result = NULL;
    if (sample && part && token) {
        CFAttributedStringReplaceAttributedString(sample, CFRangeMake(0, 0), part);
        CFAttributedStringReplaceAttributedString(sample, CFRangeMake(range.length, 0), marks);
        CTLineRef full = CTLineCreateWithAttributedString(sample);
        if (full) result = CTLineCreateTruncatedLine(full, width, kCTLineTruncationEnd, token);
        drop(full);
    }
    drop(token);
    drop(part);
    drop(sample);
    drop(marks);
    return result;
}

static bool shape(CFAttributedStringRef text, const BoxInfo *box, uint32_t wrap, uint32_t height,
                  Line *lines, uint32_t capacity, Output *out) {
    CTTypesetterRef engine = CTTypesetterCreateWithAttributedString(text);
    if (!engine) return false;
    bool no_wrap = (box->flags & CT_FLAG_NO_WRAP) != 0;
    bool exact = (box->flags & CT_FLAG_EXACT_LH) != 0;
    CFStringRef string = CFAttributedStringGetString(text);
    CFIndex n = CFStringGetLength(string), start = 0;
    bool trailing = n && newline(CFStringGetCharacterAtIndex(string, n - 1));
    bool ok = true;
    while (start < n || trailing) {
        if (out->lines == capacity) { out->cut = 1; break; }
        CFRange range;
        if (start == n) {
            range = CFRangeMake(n - 1, 1);
            trailing = false;
        } else if (no_wrap) {
            CFIndex end = start;
            while (end < n) {
                UniChar ch = CFStringGetCharacterAtIndex(string, end);
                ++end;
                if (ch == '\r' && end < n && CFStringGetCharacterAtIndex(string, end) == '\n') {
                    ++end;
                    break;
                }
                if (newline(ch)) break;
            }
            range = CFRangeMake(start, end - start);
            start = end;
        } else {
            CFIndex length = CTTypesetterSuggestLineBreak(engine, start, wrap);
            if (length <= 0) {
                CFRange cluster = CFStringGetRangeOfComposedCharactersAtIndex(string, start);
                length = cluster.location + cluster.length - start;
            }
            if (length <= 0 || length > n - start) { ok = false; break; }
            range = CFRangeMake(start, length);
            start += length;
        }
        Line line = {.ref = CTTypesetterCreateLine(engine, range), .range = range, .ellipsized = false};
        if (!line.ref || !line_metrics(&line, box->line_height, exact)) {
            drop(line.ref);
            ok = false;
            break;
        }
        if (!no_wrap && line.width > wrap && range.length > 1) {
            CFIndex clen = CTTypesetterSuggestClusterBreak(engine, range.location, wrap);
            if (clen <= 0) {
                CFRange cluster = CFStringGetRangeOfComposedCharactersAtIndex(string, range.location);
                clen = cluster.location + cluster.length - range.location;
            }
            if (clen > 0 && clen < range.length) {
                drop(line.ref);
                start = range.location + clen;
                range = CFRangeMake(range.location, clen);
                line = (Line){.ref = CTTypesetterCreateLine(engine, range), .range = range, .ellipsized = false};
                if (!line.ref || !line_metrics(&line, box->line_height, exact)) {
                    drop(line.ref);
                    ok = false;
                    break;
                }
            }
        }
        if (line.height > height - out->height) {
            drop(line.ref);
            out->cut = 1;
            break;
        }
        lines[out->lines++] = line;
        out->height += line.height;
        if (!no_wrap && line.width > wrap) { out->cut = 1; break; }
    }
    if (ok && out->cut && box->ellipsis && out->lines) {
        Line *last = &lines[out->lines - 1];
        Line replacement = {.ref = shortened(text, last->range, wrap), .range = last->range, .ellipsized = true};
        if (replacement.ref && line_metrics(&replacement, box->line_height, exact) &&
            replacement.height <= height - (out->height - last->height)) {
            out->height = out->height - last->height + replacement.height;
            drop(last->ref);
            *last = replacement;
        } else {
            drop(replacement.ref);
        }
    }
    for (uint32_t i = 0; i < out->lines; ++i) {
        if (lines[i].width > out->width) out->width = lines[i].width;
    }
    drop(engine);
    return ok;
}

static CGContextRef canvas(const BoxInfo *b, uint8_t *pixels) {
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (!space) return NULL;
    CGContextRef ctx = CGBitmapContextCreate(pixels, b->canvas_width, b->canvas_height, 8,
            (size_t)b->canvas_width * 4, space, kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    drop(space);
    if (!ctx) return NULL;
    CGContextSetShouldSmoothFonts(ctx, false);
    CGContextSetTextMatrix(ctx, CGAffineTransformIdentity);
    CGRect bounds = CGRectMake(b->x, b->canvas_height - b->y - b->height, b->width, b->height);
    CGContextClipToRect(ctx, bounds);
    if (b->background & 255) {
        CGFloat radius = fmin(b->radius, fmin(b->width, b->height) * .5);
        CGPathRef path = CGPathCreateWithRoundedRect(bounds, radius, radius, NULL);
        CGColorRef color = rgba(b->background);
        if (!path || !color) { drop(path); drop(color); drop(ctx); return NULL; }
        CGContextSetFillColorWithColor(ctx, color);
        CGContextAddPath(ctx, path);
        CGContextFillPath(ctx);
        drop(color);
        drop(path);
    }
    if (!(b->flags & CT_FLAG_NO_WRAP)) {
        CGContextClipToRect(ctx, CGRectInset(bounds, b->padding, b->padding));
    }
    return ctx;
}

// Query the actual visual run origin; logical string offsets are ambiguous
// at bidi boundaries and after truncation.
static bool placements(CTLineRef line, CGFloat x, CGFloat baseline, const BoxInfo *box,
                       Position *slots, size_t capacity, Output *out) {
    CFArrayRef runs = CTLineGetGlyphRuns(line);
    for (CFIndex i = 0; i < CFArrayGetCount(runs); ++i) {
        CTRunRef run = CFArrayGetValueAtIndex(runs, i);
        CTRunDelegateRef delegate = CFDictionaryGetValue(CTRunGetAttributes(run), kCTRunDelegateAttributeName);
        if (!delegate || !CTRunGetGlyphCount(run)) continue;
        Position slot = *(Position *)CTRunDelegateGetRefCon(delegate);
        CGPoint p;
        CTRunGetPositions(run, CFRangeMake(0, 1), &p);
        CGFloat left = round(x + p.x), top = round(baseline - p.y - slot.height);
        if (left < box->x || top < box->y || left + slot.width > box->x + box->width ||
            top + slot.height > box->y + box->height) {
            out->cut = 1;
            continue;
        }
        if (out->count >= capacity) return false;
        slot.x = (uint32_t)left;
        slot.y = (uint32_t)top;
        slots[out->count++] = slot;
    }
    return true;
}

static bool draw_pass(CGContextRef ctx, CFMutableAttributedStringRef alt_text,
                      const Line *lines, uint32_t line_count, const BoxInfo *b,
                      uint32_t wrap, uint32_t pad_l, CGFloat y_start, double align_w,
                      CGFloat dx, CGFloat dy, bool round_stroke) {
    CTTypesetterRef engine = CTTypesetterCreateWithAttributedString(alt_text);
    if (!engine) return false;
    if (round_stroke) {
        CGContextSetLineJoin(ctx, kCGLineJoinRound);
        CGContextSetLineCap(ctx, kCGLineCapRound);
    }
    CGFloat y = y_start;
    for (uint32_t i = 0; i < line_count; ++i) {
        const Line *line = &lines[i];
        CTLineRef ref = line->ellipsized ? shortened(alt_text, line->range, wrap)
                                         : CTTypesetterCreateLine(engine, line->range);
        if (!ref) { drop(engine); return false; }
        CGFloat x = b->x + pad_l + round(CTLineGetPenOffsetForFlush(line->ref, b->horizontal * .5, align_w)) + dx;
        CGFloat baseline = y + line->baseline + dy;
        CGContextSetTextPosition(ctx, x, b->canvas_height - baseline);
        CTLineDraw(ref, ctx);
        drop(ref);
        y += line->height;
    }
    drop(engine);
    return true;
}

int32_t blood_ct_layout(const BoxInfo *b, const Run *runs, size_t count,
                        const uint8_t *strings, size_t bytes, uint8_t *pixels, size_t length,
                        Position *slots, size_t slot_count, Output *out) {
    if (!b || !out || (count && !runs) || (bytes && !strings) || (slot_count && !slots) ||
        !b->canvas_width || !b->canvas_height || b->canvas_width > 16384 || b->canvas_height > 16384 ||
        b->x >= b->canvas_width || b->y >= b->canvas_height || b->width > b->canvas_width - b->x ||
        b->height > b->canvas_height - b->y || b->padding > 16384 || b->stroke > 256 ||
        b->shadow_x < -1000 || b->shadow_x > 1000 || b->shadow_y < -1000 || b->shadow_y > 1000 ||
        (length && (!pixels || length != (size_t)b->canvas_width * b->canvas_height * 4))) return -1;
    bool has_shadow = (b->shadow_color & 255) != 0;
    uint32_t sx_neg = has_shadow && b->shadow_x < 0 ? (uint32_t)(-b->shadow_x) : 0u;
    uint32_t sx_pos = has_shadow && b->shadow_x > 0 ? (uint32_t)(b->shadow_x) : 0u;
    uint32_t sy_neg = has_shadow && b->shadow_y < 0 ? (uint32_t)(-b->shadow_y) : 0u;
    uint32_t sy_pos = has_shadow && b->shadow_y > 0 ? (uint32_t)(b->shadow_y) : 0u;
    uint32_t pad_l = b->padding + b->stroke + sx_neg;
    uint32_t pad_r = b->padding + b->stroke + sx_pos;
    uint32_t pad_t = b->padding + b->stroke + sy_neg;
    uint32_t pad_b = b->padding + b->stroke + sy_pos;
    if (pad_l + pad_r >= b->width || pad_t + pad_b >= b->height) return -1;
    uint32_t width = b->width - pad_l - pad_r, height = b->height - pad_t - pad_b;
    uint32_t wrap = b->wrap && b->wrap < width ? b->wrap : width;
    *out = (Output){0};
    CFMutableAttributedStringRef text = build_text(b, runs, count, strings, bytes, 0);
    if (!text) return -1;
    CFMutableAttributedStringRef shadow_text = NULL;
    CFMutableAttributedStringRef stroke_text = NULL;
    Line *lines = NULL;
    CGContextRef ctx = NULL;
    int32_t result = -1;
    CFIndex chars = CFAttributedStringGetLength(text);
    if (chars) {
        uint32_t capacity = b->limit && b->limit < height ? b->limit : height;
        if (chars < capacity) capacity = (uint32_t)chars + 1;
        lines = calloc(capacity, sizeof(*lines));
        if (!lines || !shape(text, b, wrap, height, lines, capacity, out)) goto done;
    }
    if (length) {
        ctx = canvas(b, pixels);
        if (!ctx) goto done;
    }
    bool no_wrap = (b->flags & CT_FLAG_NO_WRAP) != 0;
    double align_w = (double)width;
    if (no_wrap && out->width > width) {
        uint32_t capped = out->width < 8192u ? out->width : 8192u;
        align_w = (double)capped;
    }
    CGFloat y_start = b->y + pad_t + floor((height - out->height) * b->vertical * .5);
    if (ctx && out->lines) {
        if (has_shadow) {
            shadow_text = build_text(b, runs, count, strings, bytes, 1);
            if (!shadow_text || !draw_pass(ctx, shadow_text, lines, out->lines, b, wrap, pad_l, y_start,
                                           align_w, (CGFloat)b->shadow_x, (CGFloat)b->shadow_y, false)) goto done;
        }
        if (b->stroke && (b->stroke_color & 255)) {
            stroke_text = build_text(b, runs, count, strings, bytes, 2);
            if (!stroke_text || !draw_pass(ctx, stroke_text, lines, out->lines, b, wrap, pad_l, y_start,
                                           align_w, 0.0, 0.0, true)) goto done;
        }
    }
    CGFloat y = y_start;
    for (uint32_t i = 0; i < out->lines; ++i) {
        Line *line = &lines[i];
        CGFloat x = b->x + pad_l + round(CTLineGetPenOffsetForFlush(line->ref, b->horizontal * .5, align_w));
        CGFloat baseline = y + line->baseline;
        if (slot_count && !placements(line->ref, x, baseline, b, slots, slot_count, out)) goto done;
        if (ctx) {
            CGContextSetTextPosition(ctx, x, b->canvas_height - baseline);
            CTLineDraw(line->ref, ctx);
        }
        y += line->height;
    }
    result = 0;
done:
    drop(ctx);
    for (uint32_t i = 0; i < out->lines; ++i) drop(lines[i].ref);
    free(lines);
    drop(stroke_text);
    drop(shadow_text);
    drop(text);
    return result;
}
