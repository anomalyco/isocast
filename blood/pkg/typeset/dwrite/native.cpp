#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#ifndef _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#define _ALLOW_COMPILER_AND_STL_VERSION_MISMATCH
#endif
#include <windows.h>
#include <d2d1_3.h>
#include <dwrite_3.h>
#include <wincodec.h>
#include <wrl/client.h>
#include <math.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <wchar.h>

// Tagged placement new avoids pulling MSVC's <new> (STL1000 under Clang 20 + MSVC 14.52).
struct BloodDwPlace {};
inline void *operator new(size_t, BloodDwPlace, void *p) noexcept { return p; }
inline void operator delete(void *, BloodDwPlace, void *) noexcept {}

using Microsoft::WRL::ComPtr;
using U = uint32_t;

namespace {
struct BoxInfo {
    U canvas_width, canvas_height, x, y, width, height;
    U wrap, limit, ellipsis, horizontal, vertical;
    U line_height, background, padding, radius, stroke, stroke_color;
    int32_t shadow_x, shadow_y;
    U shadow_color, flags;
};
enum { DW_FLAG_NO_WRAP = 1u, DW_FLAG_EXACT_LH = 2u };
struct Run {
    U family, text, size, weight, italic, color;
    int32_t tracking;
    U id, width, height;
};
struct Position { U id, x, y, width, height; };
struct Output { U width, height, lines, cut, count; };

struct Apartment {
    HRESULT status = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    ~Apartment() { if (SUCCEEDED(status)) CoUninitialize(); }
    bool ready() const { return SUCCEEDED(status) || status == RPC_E_CHANGED_MODE; }
};

HRESULT factory(IDWriteFactory **out) {
    return DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED, __uuidof(IDWriteFactory),
                               reinterpret_cast<IUnknown **>(out));
}

// Every registration owns its loader. Retire the collection before detaching
// the loader. Shared readers hold the lock until all layouts have gone away.
struct Font {
    uint64_t owner, token;
    Font *next;
    ComPtr<IDWriteFactory5> factory;
    ComPtr<IDWriteInMemoryFontFileLoader> loader;
    ComPtr<IDWriteFontCollection1> collection;
    bool registered = false;
    ~Font() {
        collection.Reset();
        if (registered) factory->UnregisterFontFileLoader(loader.Get());
    }
    bool load(const void *bytes, U n) {
        ComPtr<IDWriteFactory> base;
        ComPtr<IDWriteFontFile> file;
        ComPtr<IDWriteFontSetBuilder1> builder;
        ComPtr<IDWriteFontSet> set;
        if (FAILED(::factory(&base)) || FAILED(base.As(&factory)) ||
            FAILED(factory->CreateInMemoryFontFileLoader(&loader)) ||
            FAILED(factory->RegisterFontFileLoader(loader.Get()))) return false;
        registered = true;
        // A null owner asks the loader to copy the borrowed buffer.
        return SUCCEEDED(loader->CreateInMemoryFontFileReference(factory.Get(), bytes, n, nullptr, &file)) &&
               SUCCEEDED(factory->CreateFontSetBuilder(&builder)) &&
               SUCCEEDED(builder->AddFontFile(file.Get())) &&
               SUCCEEDED(builder->CreateFontSet(&set)) &&
               SUCCEEDED(factory->CreateFontCollectionFromFontSet(set.Get(), &collection)) &&
               collection->GetFontFamilyCount() != 0;
    }
};

SRWLOCK guard = SRWLOCK_INIT;
Font *fonts;
struct Read {
    Read() { AcquireSRWLockShared(&guard); }
    ~Read() { ReleaseSRWLockShared(&guard); }
};

void dispose(Font *font) {
    font->~Font();
    free(font);
}

int remove_fonts(uint64_t owner, uint64_t token, bool all) {
    int removed = 0;
    AcquireSRWLockExclusive(&guard);
    for (Font **p = &fonts; *p;) {
        Font *f = *p;
        if (f->owner == owner && (all || f->token == token)) {
            *p = f->next;
            dispose(f);
            removed = 1;
            if (!all) break;
        } else p = &f->next;
    }
    ReleaseSRWLockExclusive(&guard);
    return removed;
}

int family_name(IDWriteFontCollection *collection, U index, char *dst, int cap) {
    ComPtr<IDWriteFontFamily> family;
    ComPtr<IDWriteLocalizedStrings> names;
    wchar_t text[1025];
    U lang = 0;
    BOOL found = FALSE;
    if (FAILED(collection->GetFontFamily(index, &family)) || FAILED(family->GetFamilyNames(&names)) ||
        FAILED(names->FindLocaleName(L"en-us", &lang, &found)) ||
        FAILED(names->GetString(found ? lang : 0, text, ARRAYSIZE(text)))) return 0;
    return WideCharToMultiByte(CP_UTF8, WC_ERR_INVALID_CHARS, text, -1, dst, cap, nullptr, nullptr);
}
} // namespace

extern "C" int32_t blood_dw_register_font(uint64_t owner, uint64_t token, const uint8_t *bytes,
                                           size_t n, uint8_t *name, size_t cap) {
    if (!bytes || !name || n < 12 || n > 67108864 || cap > INT_MAX || !cap) return -1;
    void *mem = malloc(sizeof(Font));
    if (!mem) return -1;
    Font *f = new (BloodDwPlace{}, mem) Font{};
    char text[1025];
    int len = f->load(bytes, static_cast<U>(n)) ?
        family_name(f->collection.Get(), 0, text, sizeof(text)) : 0;
    if (len <= 1 || static_cast<size_t>(len - 1) > cap) {
        dispose(f);
        return -1;
    }
    memcpy(name, text, len - 1);
    f->owner = owner;
    f->token = token;
    AcquireSRWLockExclusive(&guard);
    f->next = fonts;
    fonts = f;
    ReleaseSRWLockExclusive(&guard);
    return len - 1;
}

extern "C" int32_t blood_dw_unregister_font(uint64_t owner, uint64_t token) {
    return remove_fonts(owner, token, false);
}

extern "C" void blood_dw_clear_fonts(uint64_t owner) {
    remove_fonts(owner, 0, true);
}

extern "C" int32_t blood_dw_list_fonts(uint64_t owner, uint8_t *dst, size_t cap) {
    Read lock;
    ComPtr<IDWriteFactory> dw;
    ComPtr<IDWriteFontCollection> system;
    if ((cap && !dst) || FAILED(factory(&dw)) || FAILED(dw->GetSystemFontCollection(&system))) return -1;
    size_t total = 0;
    auto append = [&](IDWriteFontCollection *c) {
        for (U i = 0; i < c->GetFontFamilyCount(); ++i) {
            char name[1025];
            int n = family_name(c, i, name, sizeof(name));
            if (n <= 1) continue;
            if (total + n > INT_MAX) return false;
            if (total + n <= cap) memcpy(dst + total, name, n);
            total += n;
        }
        return true;
    };
    if (!append(system.Get())) return -1;
    for (Font *f = fonts; f; f = f->next)
        if (f->owner == owner && !append(f->collection.Get())) return -1;
    return static_cast<int32_t>(total);
}

namespace {
// The inline object contributes real advance, bidi boundaries and a baseline.
// Painting is deferred to the caller, which owns the texture.
class Emote final : public IDWriteInlineObject {
    LONG refs = 1;
    DWRITE_INLINE_OBJECT_METRICS metrics;
public:
    explicit Emote(const Run &r) : metrics{float(r.width), float(r.height), float(r.height), FALSE} {}
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void **out) override {
        *out = nullptr;
        if (id != __uuidof(IUnknown) && id != __uuidof(IDWriteInlineObject)) return E_NOINTERFACE;
        *out = this;
        AddRef();
        return S_OK;
    }
    ULONG STDMETHODCALLTYPE AddRef() override { return InterlockedIncrement(&refs); }
    ULONG STDMETHODCALLTYPE Release() override {
        LONG n = InterlockedDecrement(&refs);
        if (!n) { this->~Emote(); free(this); }
        return n;
    }
    HRESULT STDMETHODCALLTYPE Draw(void *, IDWriteTextRenderer *, float, float, BOOL, BOOL, IUnknown *) override {
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetMetrics(DWRITE_INLINE_OBJECT_METRICS *out) override {
        *out = metrics;
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetOverhangMetrics(DWRITE_OVERHANG_METRICS *out) override {
        *out = {};
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetBreakConditions(DWRITE_BREAK_CONDITION *before,
                                                  DWRITE_BREAK_CONDITION *after) override {
        *before = *after = DWRITE_BREAK_CONDITION_CAN_BREAK;
        return S_OK;
    }
};

// GetGlyphRunOutline keeps the stroke on the same shaped and positioned
// glyphs as the fill. Direct2D draws the fill (including color font layers).
class Outline final : public IDWriteTextRenderer {
public:
    ID2D1Factory *factory;
    ID2D1RenderTarget *target;
    ID2D1Brush *brush;
    ID2D1StrokeStyle *stroke_style = nullptr;
    float width;
    bool fill_only = false;
    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID id, void **out) override {
        *out = nullptr;
        if (id != __uuidof(IUnknown) && id != __uuidof(IDWritePixelSnapping) &&
            id != __uuidof(IDWriteTextRenderer)) return E_NOINTERFACE;
        *out = this;
        AddRef();
        return S_OK;
    }
    // Stack owned for the duration of the synchronous Draw call.
    ULONG STDMETHODCALLTYPE AddRef() override { return 2; }
    ULONG STDMETHODCALLTYPE Release() override { return 1; }
    HRESULT STDMETHODCALLTYPE IsPixelSnappingDisabled(void *, BOOL *v) override { *v = FALSE; return S_OK; }
    HRESULT STDMETHODCALLTYPE GetCurrentTransform(void *, DWRITE_MATRIX *m) override {
        *m = {1, 0, 0, 1, 0, 0};
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE GetPixelsPerDip(void *, float *p) override { *p = 1; return S_OK; }
    HRESULT STDMETHODCALLTYPE DrawGlyphRun(void *, float x, float y, DWRITE_MEASURING_MODE,
        const DWRITE_GLYPH_RUN *run, const DWRITE_GLYPH_RUN_DESCRIPTION *, IUnknown *) override {
        ComPtr<ID2D1PathGeometry> path;
        ComPtr<ID2D1GeometrySink> sink;
        if (FAILED(factory->CreatePathGeometry(&path)) || FAILED(path->Open(&sink))) return E_FAIL;
        HRESULT hr = run->fontFace->GetGlyphRunOutline(run->fontEmSize, run->glyphIndices,
            run->glyphAdvances, run->glyphOffsets, run->glyphCount, run->isSideways,
            run->bidiLevel & 1, sink.Get());
        if (FAILED(hr) || FAILED(sink->Close())) return E_FAIL;
        target->SetTransform(D2D1::Matrix3x2F::Translation(x, y));
        if (fill_only) target->FillGeometry(path.Get(), brush);
        else target->DrawGeometry(path.Get(), brush, width, stroke_style);
        target->SetTransform(D2D1::Matrix3x2F::Identity());
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE DrawUnderline(void *, float, float, const DWRITE_UNDERLINE *, IUnknown *) override {
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE DrawStrikethrough(void *, float, float, const DWRITE_STRIKETHROUGH *, IUnknown *) override {
        return S_OK;
    }
    HRESULT STDMETHODCALLTYPE DrawInlineObject(void *, float, float, IDWriteInlineObject *, BOOL, BOOL,
                                               IUnknown *) override { return S_OK; }
};

D2D1_COLOR_F color(U c) {
    return D2D1::ColorF(c >> 8, float(c & 255) / 255);
}

struct Canvas {
    ComPtr<IWICImagingFactory> wic;
    ComPtr<IWICBitmap> bitmap;
    ComPtr<ID2D1Factory> factory;
    ComPtr<ID2D1RenderTarget> target;
    ComPtr<ID2D1SolidColorBrush> fill, edge, shadow_brush;
    ComPtr<ID2D1StrokeStyle> round_stroke;
    bool drawing = false;

    ~Canvas() { if (drawing) target->EndDraw(); }

    // Lock one paragraph at a time. Preserve earlier paragraphs at overlaps.
    bool transfer(const BoxInfo &b, uint8_t *pixels, bool write) {
        ComPtr<IWICBitmapLock> lock;
        UINT stride, size;
        BYTE *data;
        if (FAILED(bitmap->Lock(nullptr, write ? WICBitmapLockWrite : WICBitmapLockRead, &lock)) ||
            FAILED(lock->GetStride(&stride)) || FAILED(lock->GetDataPointer(&size, &data)) ||
            stride < 4 * b.width || size < size_t(stride) * (b.height - 1) + 4 * b.width) return false;
        for (U y = 0; y < b.height; ++y) {
            uint8_t *a = pixels + 4 * (size_t(b.y + y) * b.canvas_width + b.x);
            BYTE *row = data + size_t(y) * stride;
            if (write) memcpy(row, a, b.width * 4);
            else memcpy(a, row, b.width * 4);
        }
        return true;
    }

    bool begin(const BoxInfo &b, uint8_t *pixels) {
        // GUID_WICPixelFormat32bppPBGRA, avoiding a windowscodecs import library.
        constexpr GUID imaging = {0xcacaf262,0x9370,0x4615,{0xa1,0x3b,0x9f,0x55,0x39,0xda,0x4c,0x0a}};
        constexpr GUID pbgra = {0x6fddc324,0x4e03,0x4bfe,{0xb1,0x85,0x3d,0x77,0x76,0x8d,0xc9,0x10}};
        const auto props = D2D1::RenderTargetProperties(D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            D2D1::PixelFormat(DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED), 96, 96);
        if (FAILED(CoCreateInstance(imaging, nullptr, CLSCTX_INPROC_SERVER,
                                    IID_PPV_ARGS(&wic))) ||
            FAILED(wic->CreateBitmap(b.width, b.height, pbgra, WICBitmapCacheOnLoad, &bitmap)) ||
            !transfer(b, pixels, true) ||
            FAILED(D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, factory.GetAddressOf())) ||
            FAILED(factory->CreateWicBitmapRenderTarget(bitmap.Get(), props, &target)) ||
            FAILED(target->CreateSolidColorBrush(color(b.background), &fill)) ||
            FAILED(target->CreateSolidColorBrush(color(b.stroke_color), &edge)) ||
            FAILED(target->CreateSolidColorBrush(color(b.shadow_color), &shadow_brush))) return false;
        auto sp = D2D1::StrokeStyleProperties(D2D1_CAP_STYLE_ROUND, D2D1_CAP_STYLE_ROUND,
            D2D1_CAP_STYLE_ROUND, D2D1_LINE_JOIN_ROUND);
        (void)factory->CreateStrokeStyle(sp, nullptr, 0, &round_stroke);
        target->SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target->BeginDraw();
        drawing = true;
        if (b.background & 255) {
            auto rect = D2D1::RectF(0, 0, float(b.width), float(b.height));
            target->FillRoundedRectangle(D2D1::RoundedRect(rect, float(b.radius), float(b.radius)), fill.Get());
        }
        fill->SetColor(color(0xffffffff));
        return true;
    }

    bool finish(const BoxInfo &b, uint8_t *pixels) {
        drawing = false;
        if (FAILED(target->EndDraw())) return false;
        target.Reset();
        return transfer(b, pixels, false);
    }

    bool draw(const BoxInfo &b, IDWriteTextLayout *line, float x, float y) {
        if (b.shadow_color & 255) {
            Outline sh;
            sh.factory = factory.Get();
            sh.target = target.Get();
            sh.brush = shadow_brush.Get();
            sh.width = 0.0f;
            sh.fill_only = true;
            if (FAILED(line->Draw(nullptr, &sh, x + float(b.shadow_x), y + float(b.shadow_y)))) return false;
        }
        if (b.stroke && (b.stroke_color & 255)) {
            Outline stroke;
            stroke.factory = factory.Get();
            stroke.target = target.Get();
            stroke.brush = edge.Get();
            stroke.stroke_style = round_stroke.Get();
            stroke.width = 2.0f * b.stroke;
            stroke.fill_only = false;
            if (FAILED(line->Draw(nullptr, &stroke, x, y))) return false;
        }
        target->DrawTextLayout({x,y}, line, fill.Get(), D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT);
        return true;
    }
};
template <typename T> struct Buffer {
    T *p = nullptr;
    ~Buffer() { free(p); }
    bool allocate(size_t n) {
        p = static_cast<T *>(calloc(n ? n : 1, sizeof(T)));
        return p != nullptr;
    }
    T &operator[](size_t index) { return p[index]; }
};

struct Span {
    const Run *style;
    const wchar_t *family;
    U start, end;
    IDWriteFontCollection *custom;
};

struct Text {
    ComPtr<IDWriteFactory> dw;
    ComPtr<IDWriteTextFormat> format;
    Buffer<wchar_t> text, families;
    Buffer<Span> spans;
    Buffer<WORD> bidi;
    U length = 0, count = 0;
    Canvas canvas;

    bool prepare(uint64_t owner, const Run *runs, size_t n, const uint8_t *data, size_t bytes) {
        if (!text.allocate(bytes + n + 2) || !families.allocate(bytes + n) ||
            !spans.allocate(n) || !bidi.allocate(bytes + n) || FAILED(factory(&dw)) ||
            FAILED(dw->CreateTextFormat(L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12, L"en-us", &format))) return false;
        size_t offset = 0, names = 0;
        for (size_t i = 0; i < n; ++i) {
            const Run &r = runs[i];
            if (size_t(r.family) + r.text > bytes - offset || r.family > 1024 ||
                !r.size || r.size > 4096 || !r.weight || r.weight > 1000 ||
                r.tracking < -4096 || r.tracking > 4096 || r.width > 16384 || r.height > 16384 ||
                (!r.width != !r.height) || (r.width && r.text)) return false;
            Span s = {&r, L"Segoe UI", length, 0, nullptr};
            if (r.family) {
                wchar_t *name = families.p + names;
                int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                    reinterpret_cast<const char *>(data + offset), r.family, name, r.family);
                if (!len || wmemchr(name, 0, len)) return false;
                names += len + 1;
                offset += r.family;
                s.family = name;
                for (Font *f = fonts; f; f = f->next) {
                    BOOL found = FALSE;
                    U index;
                    if (owner == f->owner && SUCCEEDED(f->collection->FindFamilyName(name, &index, &found)) && found) {
                        s.custom = f->collection.Get();
                        break;
                    }
                }
            }
            if (r.width) text[length++] = 0xfffc;
            else if (r.text) {
                int len = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS,
                    reinterpret_cast<const char *>(data + offset), r.text, text.p + length, r.text);
                if (!len) return false;
                offset += r.text;
                length += len;
            } else continue;
            s.end = length;
            spans[count++] = s;
        }
        return offset == bytes && (!length || GetStringTypeW(CT_CTYPE2, text.p, length, bidi.p));
    }

    bool rtl(U begin, U end) {
        for (U i = begin; i < end; ++i) {
            if (bidi[i] == C2_RIGHTTOLEFT) return true;
            if (bidi[i] == C2_LEFTTORIGHT) return false;
        }
        return false;
    }

    bool style(IDWriteTextLayout *layout, const Span &span, DWRITE_TEXT_RANGE part, bool sign) {
        const Run &r = *span.style;
        if (r.width && !sign) {
            void *memory = malloc(sizeof(Emote));
            if (!memory) return false;
            Emote *object = new (BloodDwPlace{}, memory) Emote(r);
            HRESULT hr = layout->SetInlineObject(object, part);
            object->Release();
            return SUCCEEDED(hr);
        }
        if ((span.custom && FAILED(layout->SetFontCollection(span.custom, part))) ||
            FAILED(layout->SetFontFamilyName(span.family, part)) ||
            FAILED(layout->SetFontSize(float(r.size), part)) ||
            FAILED(layout->SetFontWeight(static_cast<DWRITE_FONT_WEIGHT>(r.weight), part)) ||
            FAILED(layout->SetFontStyle(r.italic ? DWRITE_FONT_STYLE_ITALIC : DWRITE_FONT_STYLE_NORMAL, part)))
            return false;
        if (r.tracking) {
            ComPtr<IDWriteTextLayout1> tracking;
            if (FAILED(layout->QueryInterface(IID_PPV_ARGS(&tracking))) ||
                FAILED(tracking->SetCharacterSpacing(0, float(r.tracking), 0, part))) return false;
        }
        if (canvas.target) {
            ComPtr<ID2D1SolidColorBrush> brush;
            if (FAILED(canvas.target->CreateSolidColorBrush(color(r.color), &brush)) ||
                FAILED(layout->SetDrawingEffect(brush.Get(), part))) return false;
        }
        return true;
    }

    // DirectWrite chooses the wrap and cluster boundaries. Rebuild only
    // visible rows so vertical spacing is a per-line minimum, and hidden
    // glyphs and inline objects cannot reappear beyond the line limit.
    bool shape(U start, U end, U first, U width, bool wrap, bool sign, bool right,
               IDWriteTextLayout **out) {
        wchar_t saved = text[end];
        if (sign) text[end] = 0x2026;
        HRESULT hr = dw->CreateTextLayout(text.p + start, end - start + sign, format.Get(),
                                           float(width), 1e8f, out);
        text[end] = saved;
        if (FAILED(hr)) return false;
        auto *line = *out;
        if ((right && (FAILED(line->SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT)) ||
                       FAILED(line->SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)))) ||
            (!wrap && FAILED(line->SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)))) return false;
        U last = first;
        for (U i = first; i < count && spans[i].start < end; ++i) {
            const Span &s = spans[i];
            U a = s.start > start ? s.start : start;
            U z = s.end < end ? s.end : end;
            if (z > a && !style(line, s, {a - start, z - a}, false)) return false;
            last = i;
        }
        return !sign || (last < count && style(line, spans[last], {end - start, 1}, true));
    }
};

int compare_x(const void *a, const void *b) {
    return int(static_cast<const Position *>(a)->x) - int(static_cast<const Position *>(b)->x);
}

struct Paragraph {
    Text t;
    const BoxInfo &b;
    Position *slots;
    size_t capacity;
    Output &out;

    bool placements(IDWriteTextLayout *line, U first, U start, U end, float x, float baseline) {
        U before = out.count;
        for (U i = first; i < t.count && t.spans[i].start < end; ++i) {
            const Span &s = t.spans[i];
            const Run &r = *s.style;
            if (!r.width) continue;
            float at, top;
            DWRITE_HIT_TEST_METRICS hit;
            if (out.count >= capacity || FAILED(line->HitTestTextPosition(s.start - start, FALSE, &at, &top, &hit)))
                return false;
            int left = int(roundf(x + hit.left)), y = int(roundf(baseline)) - int(r.height);
            if (left < 0 || y < 0 || left + r.width > b.width || y + r.height > b.height) {
                out.cut = 1;
                continue;
            }
            slots[out.count++] = {r.id, b.x + U(left), b.y + U(y), r.width, r.height};
        }
        if (out.count - before > 1) qsort(slots + before, out.count - before, sizeof(Position), compare_x);
        return true;
    }

    bool row(U first, U start, U end, U wrap, float align_w, U pad_l, U y, U height, bool sign, bool rtl, bool no_wrap) {
        ComPtr<IDWriteTextLayout> line;
        DWRITE_TEXT_METRICS m;
        // A sign after a hard break also needs to be visible. If it spills,
        // take back whole clusters (never a surrogate half or combining mark).
        for (;;) {
            if (!t.shape(start, end, first, wrap, false, sign, rtl, line.ReleaseAndGetAddressOf()) ||
                FAILED(line->GetMetrics(&m))) return false;
            if (!sign || end == start || m.width <= wrap) break;
            Buffer<DWRITE_CLUSTER_METRICS> clusters;
            U n;
            if (!clusters.allocate(end - start + 1) ||
                FAILED(line->GetClusterMetrics(clusters.p, end - start + 1, &n)) || n < 2) return false;
            float excess = m.width - wrap;
            --n;
            while (n && excess > 0) {
                const auto &c = clusters[--n];
                if (!c.length || c.length > end - start) return false;
                end -= c.length;
                excess -= c.width;
            }
        }
        U visible = U(ceilf(m.width));
        if (!no_wrap && visible > wrap) { visible = wrap; out.cut = 1; }
        if (visible > out.width) out.width = visible;
        DWRITE_LINE_METRICS lm;
        U n;
        if (FAILED(line->GetLineMetrics(&lm, 1, &n)) || n != 1) return false;
        float free_w = align_w > m.width ? (align_w - m.width) : 0.0f;
        float left = float(pad_l) + roundf(free_w * b.horizontal * .5f) - m.left;
        float top = y + floorf((float(height) - lm.height) * .5f);
        if (!placements(line.Get(), first, start, end, left, top + lm.baseline)) return false;
        return !t.canvas.target || t.canvas.draw(b, line.Get(), left, top);
    }

    U line_height(const DWRITE_LINE_METRICS &m) const {
        if ((b.flags & DW_FLAG_EXACT_LH) && b.line_height > 0) return b.line_height;
        U h = U(ceilf(m.height));
        return h > b.line_height ? h : b.line_height;
    }

    bool layout() {
        bool has_shadow = (b.shadow_color & 255) != 0;
        U sx_neg = has_shadow && b.shadow_x < 0 ? U(-b.shadow_x) : 0u;
        U sx_pos = has_shadow && b.shadow_x > 0 ? U(b.shadow_x) : 0u;
        U sy_neg = has_shadow && b.shadow_y < 0 ? U(-b.shadow_y) : 0u;
        U sy_pos = has_shadow && b.shadow_y > 0 ? U(b.shadow_y) : 0u;
        U pad_l = b.padding + b.stroke + sx_neg, pad_r = b.padding + b.stroke + sx_pos;
        U pad_t = b.padding + b.stroke + sy_neg, pad_b = b.padding + b.stroke + sy_pos;
        U width = b.width - pad_l - pad_r, height = b.height - pad_t - pad_b;
        U wrap = b.wrap && b.wrap < width ? b.wrap : width;
        bool no_wrap = (b.flags & DW_FLAG_NO_WRAP) != 0;
        ComPtr<IDWriteTextLayout> flow;
        U n;
        if (!t.shape(0, t.length, 0, wrap, !no_wrap, false, t.rtl(0, t.length), &flow)) return false;
        HRESULT hr = flow->GetLineMetrics(nullptr, 0, &n);
        if (FAILED(hr) && hr != E_NOT_SUFFICIENT_BUFFER) return false;
        Buffer<DWRITE_LINE_METRICS> lines;
        if (!lines.allocate(n) || FAILED(flow->GetLineMetrics(lines.p, n, &n))) return false;
        for (U i = 0; i < n; ++i) {
            U h = line_height(lines[i]);
            if ((b.limit && i >= b.limit) || h > height - out.height) { out.cut = 1; break; }
            ++out.lines;
            out.height += h;
        }
        float align_w = float(width);
        if (no_wrap) {
            DWRITE_TEXT_METRICS fm;
            if (SUCCEEDED(flow->GetMetrics(&fm)) && ceilf(fm.width) > align_w) {
                float w = ceilf(fm.width);
                align_w = w < 8192.0f ? w : 8192.0f;
            }
        }
        const bool hidden = out.cut != 0;
        U y = pad_t + (height - out.height) * b.vertical / 2;
        U start = 0, first = 0;
        bool right = false;
        for (U i = 0; i < out.lines; ++i) {
            const auto &lm = lines[i];
            U end = start + lm.length - lm.newlineLength;
            if (end > t.length) return false;
            if (!i || lines[i-1].newlineLength) {
                U para_end = end;
                for (U j = i; j + 1 < out.lines && !lines[j].newlineLength; ++j)
                    para_end += lines[j+1].length;
                right = t.rtl(start, para_end);
            }
            while (first < t.count && t.spans[first].end <= start) ++first;
            bool sign = hidden && b.ellipsis && i + 1 == out.lines;
            if (sign) while (end > start && (t.text[end-1] == ' ' || t.text[end-1] == '\t')) --end;
            U h = line_height(lm);
            if ((end != start || sign) && !row(first, start, end, wrap, align_w, pad_l, y, h, sign, right, no_wrap)) return false;
            y += h;
            start += lm.length;
        }
        return true;
    }
};
} // namespace

extern "C" int32_t blood_dw_layout(uint64_t owner, const BoxInfo *b, const Run *runs, size_t count,
                                    const uint8_t *strings, size_t bytes, uint8_t *pixels, size_t length,
                                    Position *slots, size_t slot_count, Output *out) {
    if (!b || !out || count > 16384 || bytes > 1048576 || (count && !runs) ||
        (bytes && !strings) || (slot_count && !slots) || b->canvas_width > 16384 || b->canvas_height > 16384 ||
        b->canvas_width * b->canvas_height > 67108864 || b->x >= b->canvas_width || b->y >= b->canvas_height ||
        b->width > b->canvas_width - b->x || b->height > b->canvas_height - b->y ||
        b->horizontal > 2 || b->vertical > 2 || b->padding > 16384 || b->stroke > 256 ||
        b->line_height > 16384 || b->radius > 16384 ||
        b->shadow_x < -1000 || b->shadow_x > 1000 || b->shadow_y < -1000 || b->shadow_y > 1000 ||
        (length && (!pixels || length != size_t(b->canvas_width) * b->canvas_height * 4))) return -1;
    bool has_shadow = (b->shadow_color & 255) != 0;
    U sx = has_shadow ? U(b->shadow_x < 0 ? -b->shadow_x : b->shadow_x) : 0u;
    U sy = has_shadow ? U(b->shadow_y < 0 ? -b->shadow_y : b->shadow_y) : 0u;
    if (2 * (b->padding + b->stroke) + sx >= b->width ||
        2 * (b->padding + b->stroke) + sy >= b->height) return -1;
    *out = {};
    Apartment apartment;
    if (!apartment.ready()) return -1;
    Read lock;
    Paragraph p{{}, *b, slots, slot_count, *out};
    if (!p.t.prepare(owner, runs, count, strings, bytes) || (length && !p.t.canvas.begin(*b, pixels)) ||
        (p.t.length && !p.layout()) || (length && !p.t.canvas.finish(*b, pixels))) return -1;
    return 0;
}
