#pragma once
#include <windows.h>
#include <cstdint>

struct Format {
    uint32_t width, height, fps;
};
struct Receiver;
struct CameraApi {
    Format (*probe)();
    Receiver *(*open)(Format, bool yuy2);
    bool (*fill)(Receiver *, BYTE *, size_t);
    void (*close)(Receiver *);
};
