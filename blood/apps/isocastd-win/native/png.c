#define WIN32_LEAN_AND_MEAN
#define COBJMACROS
#include <windows.h>
#include <wincodec.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

// Compress into the caller's bounded buffer. Stored DEFLATE blocks alone
// exceed the inline reply budget even for an entirely black 1080p frame.
static uint64_t encode_wic(const uint8_t *src, size_t count, uint32_t w, uint32_t h,
                           bool jpeg, double quality, uint8_t *out, size_t cap) {
    if (!src || !out || !w || w > 8192 || !h || h > 8192 || (uint64_t)w * h * 4 != count ||
        !cap || cap > UINT32_MAX) return 0;
    HRESULT init = CoInitializeEx(NULL, COINIT_MULTITHREADED);
    if (FAILED(init) && init != RPC_E_CHANGED_MODE) return 0;
    IWICImagingFactory *factory = NULL;
    IWICStream *stream = NULL;
    IWICBitmapEncoder *encoder = NULL;
    IWICBitmapFrameEncode *frame = NULL;
    IPropertyBag2 *props = NULL;
    const WICPixelFormatGUID *wanted = jpeg ? &GUID_WICPixelFormat24bppBGR : &GUID_WICPixelFormat32bppBGRA;
    WICPixelFormatGUID format = *wanted;
    UINT step = jpeg ? 3 : 4;
    UINT stride = step * w;
    BYTE *row = malloc(stride);
    uint64_t size = 0;
    if (!row ||
        FAILED(CoCreateInstance(&CLSID_WICImagingFactory, NULL, CLSCTX_INPROC_SERVER,
                                &IID_IWICImagingFactory, (void **)&factory)) ||
        FAILED(IWICImagingFactory_CreateStream(factory, &stream)) ||
        FAILED(IWICStream_InitializeFromMemory(stream, out, (DWORD)cap)) ||
        FAILED(CoCreateInstance(jpeg ? &CLSID_WICJpegEncoder : &CLSID_WICPngEncoder, NULL, CLSCTX_INPROC_SERVER,
                                &IID_IWICBitmapEncoder, (void **)&encoder)) ||
        FAILED(IWICBitmapEncoder_Initialize(encoder, (IStream *)stream, WICBitmapEncoderNoCache)) ||
        FAILED(IWICBitmapEncoder_CreateNewFrame(encoder, &frame, jpeg ? &props : NULL))) goto done;
    if (jpeg && props) {
        double q = (quality == quality) ? quality : 0.75;
        if (q < 0.0) q = 0.0;
        if (q > 1.0) q = 1.0;
        PROPBAG2 opt;
        memset(&opt, 0, sizeof opt);
        opt.pstrName = L"ImageQuality";
        VARIANT val;
        memset(&val, 0, sizeof val);
        val.vt = VT_R4;
        val.fltVal = (FLOAT)q;
        (void)IPropertyBag2_Write(props, 1, &opt, &val);
    }
    if (FAILED(IWICBitmapFrameEncode_Initialize(frame, props)) ||
        FAILED(IWICBitmapFrameEncode_SetSize(frame, w, h)) ||
        FAILED(IWICBitmapFrameEncode_SetPixelFormat(frame, &format)) ||
        !IsEqualGUID(&format, wanted)) goto done;

    for (uint32_t y = 0; y < h; ++y) {
        for (UINT i = 0; i < stride; i += step, src += 4) {
            // Premultiplied BGR already composites over black for opaque JPEG.
            if (jpeg) {
                memcpy(row + i, src, 3);
                continue;
            }
            // PNG requires straight alpha.
            unsigned alpha = src[3];
            for (unsigned c = 0; c < 3; ++c) {
                unsigned v = alpha ? (src[c] * 255u + alpha / 2) / alpha : 0;
                row[i + c] = (BYTE)(v < 255 ? v : 255);
            }
            row[i + 3] = (BYTE)alpha;
        }
        if (FAILED(IWICBitmapFrameEncode_WritePixels(frame, 1, stride, stride, row))) goto done;
    }
    LARGE_INTEGER zero = {0};
    ULARGE_INTEGER end;
    if (SUCCEEDED(IWICBitmapFrameEncode_Commit(frame)) && SUCCEEDED(IWICBitmapEncoder_Commit(encoder)) &&
        SUCCEEDED(IWICStream_Seek(stream, zero, STREAM_SEEK_CUR, &end)) && end.QuadPart <= cap)
        size = end.QuadPart;
done:
    if (props) IPropertyBag2_Release(props);
    if (frame) IWICBitmapFrameEncode_Release(frame);
    if (encoder) IWICBitmapEncoder_Release(encoder);
    if (stream) IWICStream_Release(stream);
    if (factory) IWICImagingFactory_Release(factory);
    free(row);
    if (SUCCEEDED(init)) CoUninitialize();
    return size;
}

uint64_t iso_png(const uint8_t *src, size_t count, uint32_t w, uint32_t h,
                 bool jpeg, uint8_t *out, size_t cap) {
    return encode_wic(src, count, w, h, jpeg, 0.75, out, cap);
}

uint64_t iso_jpeg(const uint8_t *src, size_t count, uint32_t w, uint32_t h,
                  double quality, uint8_t *out, size_t cap) {
    return encode_wic(src, count, w, h, true, quality, out, cap);
}
