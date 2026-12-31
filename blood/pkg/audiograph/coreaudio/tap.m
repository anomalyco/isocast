// A tap-only private aggregate has no physical sub-device (in particular,
// it cannot bring up the input side of the default output). Its IOProc
// uses exactly the same bounded HAL ring and timestamps as a microphone.
#import <Foundation/Foundation.h>
#import <CoreAudio/CoreAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>

AudioObjectID blood_ca_tap_device(const AudioObjectID *processes, size_t count,
                                  bool system, AudioObjectID *tap) {
    @autoreleasepool {
        NSMutableArray *items = [NSMutableArray arrayWithCapacity:count];
        for (size_t i = 0; i < count; ++i) [items addObject:@(processes[i])];
        if (!system && !items.count) return kAudioObjectUnknown;
        CATapDescription *description = system ?
            [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:items] :
            [[CATapDescription alloc] initStereoMixdownOfProcesses:items];
        description.name = @"Isocast audio capture";
        description.privateTap = YES;
        if (AudioHardwareCreateProcessTap(description, tap)) return kAudioObjectUnknown;
        NSDictionary *properties = @{
            @kAudioAggregateDeviceNameKey: description.name,
            @kAudioAggregateDeviceUIDKey: [@"isocast.tap." stringByAppendingString:NSUUID.UUID.UUIDString],
            @kAudioAggregateDeviceIsPrivateKey: @1,
            @kAudioAggregateDeviceIsStackedKey: @0,
            @kAudioAggregateDeviceTapAutoStartKey: @1,
            @kAudioAggregateDeviceTapListKey: @[@{
                @kAudioSubTapUIDKey: description.UUID.UUIDString,
                @kAudioSubTapDriftCompensationKey: @1,
            }],
        };
        AudioObjectID device = kAudioObjectUnknown;
        if (AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)properties, &device)) {
            AudioHardwareDestroyProcessTap(*tap);
            *tap = kAudioObjectUnknown;
            return kAudioObjectUnknown;
        }
        return device;
    }
}

void blood_ca_destroy_tap(AudioObjectID device, AudioObjectID tap) {
    if (tap) {
        AudioHardwareDestroyAggregateDevice(device);
        AudioHardwareDestroyProcessTap(tap);
    }
}
