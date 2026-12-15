// macOS 14.2+: expose only this host process's mono playout through a public Core Audio tap.
// The audio engine starts with an empty ring. Its output is muted by the tap before Rust can
// write any voice, and stopped before we remove the tap (also on partial setup failures).
#import <AVFAudio/AVFAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <Foundation/Foundation.h>
#include <unistd.h>
#include "pcm.h"

@interface AHMicSamples : NSObject { @public AHPCM pcm; }
@end
@implementation AHMicSamples
@end

@interface AHMicOutput : NSObject {
@public
    AHMicSamples *samples;
    AVAudioEngine *engine;
    AudioObjectID tap, device;
}
@end
@implementation AHMicOutput
@end

static OSStatus translate(AudioObjectPropertySelector selector, UInt32 size, const void *key,
                          AudioObjectID *object) {
    AudioObjectPropertyAddress prop = {selector, kAudioObjectPropertyScopeGlobal,
                                       kAudioObjectPropertyElementMain};
    UInt32 bytes = sizeof(*object);
    *object = kAudioObjectUnknown;
    return AudioObjectGetPropertyData(kAudioObjectSystemObject, &prop, size, key, &bytes, object);
}

static int failure(char *error, size_t size, const char *operation, OSStatus status) {
    snprintf(error, size, "%s (Core Audio %d)", operation, (int)status);
    return -1;
}

// Look up only our two per-user identifiers. Try both even if one object no longer exists.
static int cleanup(const char *uid, const char *uuid, char *error, size_t size) API_AVAILABLE(macos(14.2)) {
    NSString *keys[] = {@(uid), @(uuid)};
    AudioObjectPropertySelector selectors[] = {kAudioHardwarePropertyTranslateUIDToDevice,
                                                kAudioHardwarePropertyTranslateUIDToTap};
    int result = 0;
    for (int i = 0; i < 2; ++i) {
        CFStringRef key = (__bridge CFStringRef)keys[i];
        AudioObjectID id;
        OSStatus status = translate(selectors[i], sizeof(key), &key, &id);
        if (!status && id != kAudioObjectUnknown) {
            status = i == 0 ? AudioHardwareDestroyAggregateDevice(id) : AudioHardwareDestroyProcessTap(id);
        }
        if (status) result = failure(error, size, i == 0 ? "remove Airhand Microphone" : "remove Airhand audio tap", status);
    }
    return result;
}

static int ah_mic_check_input_device(AudioObjectID dev, char *error, size_t err_size) {
    AudioObjectPropertyAddress streamProp = {kAudioDevicePropertyStreamConfiguration,
                                             kAudioDevicePropertyScopeInput,
                                             kAudioObjectPropertyElementMain};
    UInt32 dataSize = 0;
    OSStatus status = AudioObjectGetPropertyDataSize(dev, &streamProp, 0, NULL, &dataSize);
    if (status != noErr) {
        return failure(error, err_size, "query input stream configuration size", status);
    }
    if (dataSize < sizeof(AudioBufferList)) {
        return 0;
    }
    AudioBufferList *list = (AudioBufferList *)malloc(dataSize);
    if (!list) {
        snprintf(error, err_size, "out of memory querying input stream configuration");
        return -1;
    }
    status = AudioObjectGetPropertyData(dev, &streamProp, 0, NULL, &dataSize, list);
    UInt32 channels = 0;
    if (status == noErr) {
        for (UInt32 i = 0; i < list->mNumberBuffers; ++i) {
            channels += list->mBuffers[i].mNumberChannels;
        }
    }
    free(list);
    if (status != noErr) {
        return failure(error, err_size, "query input stream configuration", status);
    }
    if (channels == 0) {
        return 0;
    }
    AudioObjectPropertyAddress canDefaultProp = {kAudioDevicePropertyDeviceCanBeDefaultDevice,
                                                 kAudioDevicePropertyScopeInput,
                                                 kAudioObjectPropertyElementMain};
    if (AudioObjectHasProperty(dev, &canDefaultProp)) {
        UInt32 canDefault = 0;
        UInt32 canSize = sizeof(canDefault);
        status = AudioObjectGetPropertyData(dev, &canDefaultProp, 0, NULL, &canSize, &canDefault);
        if (status != noErr) {
            return failure(error, err_size, "query device can be default input", status);
        }
        if (canDefault == 0) {
            return 0;
        }
    }
    return 1;
}

int ah_mic_get_default_input_uid(char *buf, size_t size, char *error, size_t err_size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        AudioObjectPropertyAddress prop = {kAudioHardwarePropertyDefaultInputDevice,
                                           kAudioObjectPropertyScopeGlobal,
                                           kAudioObjectPropertyElementMain};
        AudioObjectID dev = kAudioObjectUnknown;
        UInt32 bytes = sizeof(dev);
        OSStatus status = AudioObjectGetPropertyData(kAudioObjectSystemObject, &prop, 0, NULL, &bytes, &dev);
        if (status != noErr) {
            return failure(error, err_size, "get default input device", status);
        }
        if (dev == kAudioObjectUnknown) {
            return 0;
        }
        AudioObjectPropertyAddress uidProp = {kAudioDevicePropertyDeviceUID,
                                              kAudioObjectPropertyScopeGlobal,
                                              kAudioObjectPropertyElementMain};
        CFStringRef uid = NULL;
        UInt32 uidBytes = sizeof(uid);
        status = AudioObjectGetPropertyData(dev, &uidProp, 0, NULL, &uidBytes, &uid);
        if (status != noErr || !uid) {
            if (uid) CFRelease(uid);
            return failure(error, err_size, "get default input device UID", status);
        }
        Boolean ok = CFStringGetCString(uid, buf, (CFIndex)size, kCFStringEncodingUTF8);
        CFRelease(uid);
        if (!ok || buf[0] == '\0') {
            snprintf(error, err_size, "default input device UID buffer too small or empty");
            return -1;
        }
        return 1;
    }
}

int ah_mic_input_device_exists(const char *uid, char *error, size_t err_size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        if (!uid || uid[0] == '\0') return 0;
        NSString *nsUid = @(uid);
        CFStringRef key = (__bridge CFStringRef)nsUid;
        AudioObjectID dev = kAudioObjectUnknown;
        OSStatus status = translate(kAudioHardwarePropertyTranslateUIDToDevice, sizeof(key), &key, &dev);
        if (status != noErr) {
            return failure(error, err_size, "translate input device UID", status);
        }
        if (dev == kAudioObjectUnknown) {
            return 0;
        }
        return ah_mic_check_input_device(dev, error, err_size);
    }
}

int ah_mic_set_default_input_uid(const char *uid, char *error, size_t err_size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        if (!uid || uid[0] == '\0') {
            snprintf(error, err_size, "empty input device UID");
            return -1;
        }
        NSString *nsUid = @(uid);
        CFStringRef key = (__bridge CFStringRef)nsUid;
        AudioObjectID dev = kAudioObjectUnknown;
        OSStatus status = translate(kAudioHardwarePropertyTranslateUIDToDevice, sizeof(key), &key, &dev);
        if (status != noErr) {
            return failure(error, err_size, "translate input device UID", status);
        }
        if (dev == kAudioObjectUnknown) {
            snprintf(error, err_size, "input device not found");
            return -1;
        }
        int valid = ah_mic_check_input_device(dev, error, err_size);
        if (valid < 0) return -1;
        if (valid == 0) {
            snprintf(error, err_size, "device cannot be default input");
            return -1;
        }
        AudioObjectPropertyAddress prop = {kAudioHardwarePropertyDefaultInputDevice,
                                           kAudioObjectPropertyScopeGlobal,
                                           kAudioObjectPropertyElementMain};
        status = AudioObjectSetPropertyData(kAudioObjectSystemObject, &prop, 0, NULL, sizeof(dev), &dev);
        if (status != noErr) {
            return failure(error, err_size, "set default input device", status);
        }
        return 0;
    }
}

// The Rust entry points check objc2::available!(macos = 14.2) before entering these APIs.
int ah_mic_cleanup(const char *uid, const char *uuid, char *error, size_t size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool { return cleanup(uid, uuid, error, size); }
}

static OSStatus closeOutput(AHMicOutput *output) API_AVAILABLE(macos(14.2)) {
    [output->engine stop];
    OSStatus deviceStatus = output->device ? AudioHardwareDestroyAggregateDevice(output->device) : noErr;
    OSStatus tapStatus = output->tap ? AudioHardwareDestroyProcessTap(output->tap) : noErr;
    return deviceStatus ? deviceStatus : tapStatus;
}

static bool startEngine(AHMicOutput *output, char *error, size_t size) {
    AHMicSamples *samples = [AHMicSamples new];
    output->samples = samples;
    AVAudioFormat *format = [[AVAudioFormat alloc] initStandardFormatWithSampleRate:AH_PCM_RATE channels:1];
    AVAudioSourceNode *source = [[AVAudioSourceNode alloc] initWithFormat:format renderBlock:
        ^OSStatus(BOOL *silence, const AudioTimeStamp *time, AVAudioFrameCount count, AudioBufferList *buffers) {
            (void)time;
            ah_read(&samples->pcm, buffers->mBuffers[0].mData, count);
            *silence = NO;
            return noErr;
        }];
    output->engine = [AVAudioEngine new];
    [output->engine attachNode:source];
    [output->engine connect:source to:output->engine.mainMixerNode format:format];
    NSError *cause = nil;
    if (![output->engine startAndReturnError:&cause]) {
        snprintf(error, size, "start microphone audio engine (%s %ld)", cause.domain.UTF8String, (long)cause.code);
        return false;
    }
    return true;
}

static void *openOutput(const char *uid, const char *uuid, const char *name, char *error, size_t size) API_AVAILABLE(macos(14.2)) {
    // Rust native::open() runs default_input::recover_stale() + ah_mic_cleanup() before opening.
    AHMicOutput *output = [AHMicOutput new];
    @try {
        if (!startEngine(output, error, size)) return NULL;
        pid_t pid = getpid();
        AudioObjectID process;
        OSStatus status = translate(kAudioHardwarePropertyTranslatePIDToProcessObject, sizeof(pid), &pid, &process);
        if (status || !process) {
            failure(error, size, "find the microphone playout process", status);
        } else {
            CATapDescription *desc = [[CATapDescription alloc] initMonoMixdownOfProcesses:@[@(process)]];
            desc.name = @(name);
            desc.UUID = [[NSUUID alloc] initWithUUIDString:@(uuid)];
            desc.privateTap = NO;
            desc.muteBehavior = CATapMuted;
            status = AudioHardwareCreateProcessTap(desc, &output->tap);
            if (status) {
                failure(error, size, "create microphone tap", status);
            } else {
                NSDictionary *settings = @{
                    @kAudioAggregateDeviceUIDKey: @(uid), @kAudioAggregateDeviceNameKey: @(name),
                    @kAudioAggregateDeviceIsPrivateKey: @0,
                    @kAudioAggregateDeviceTapListKey: @[@{@kAudioSubTapUIDKey: desc.UUID.UUIDString,
                                                          @kAudioSubTapDriftCompensationKey: @YES}]
                };
                status = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)settings, &output->device);
                if (!status) return (__bridge_retained void *)output;
                failure(error, size, "publish Airhand Microphone", status);
            }
        }
    } @catch (NSException *exception) {
        // AVAudioEngine may raise when an output device disappears during graph setup.
        snprintf(error, size, "configure microphone audio engine (%s)", exception.name.UTF8String);
    }
    closeOutput(output);
    return NULL;
}

void *ah_mic_open(const char *uid, const char *uuid, const char *name, char *error, size_t size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool { return openOutput(uid, uuid, name, error, size); }
}

int ah_mic_queued(void *handle, char *error, size_t size) {
    AHMicOutput *output = (__bridge AHMicOutput *)handle;
    if (!output->engine.running) {
        snprintf(error, size, "microphone audio engine stopped");
        return -1;
    }
    return (int)ah_queued(&output->samples->pcm);
}

void ah_mic_write(void *handle, const uint8_t *bytes, uint32_t frames) {
    AHMicOutput *output = (__bridge AHMicOutput *)handle;
    ah_write(&output->samples->pcm, bytes, frames);
}

int ah_mic_close(void *handle, char *error, size_t size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        AHMicOutput *output = (__bridge_transfer AHMicOutput *)handle;
        OSStatus status = closeOutput(output);
        return status ? failure(error, size, "close Airhand Microphone", status) : 0;
    }
}
