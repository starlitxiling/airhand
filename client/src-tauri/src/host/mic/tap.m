// macOS 14.2+: expose only this host process's mono playout through a public Core Audio tap.
// The audio engine starts with an empty ring. Its output is muted by the tap before Rust can
// write any voice, and stopped before we remove the tap (also on partial setup failures).
#import <AVFAudio/AVFAudio.h>
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <Foundation/Foundation.h>
#include <dispatch/dispatch.h>
#include <mach/mach_time.h>
#include <stdatomic.h>
#include <unistd.h>
#include "pcm.h"

#define AH_PROP_DRIVER_VER ((AudioObjectPropertySelector)'ahdv')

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
    if (!AudioObjectHasProperty(dev, &canDefaultProp)) {
        return 0;
    }
    UInt32 canDefault = 0;
    UInt32 canSize = sizeof(canDefault);
    status = AudioObjectGetPropertyData(dev, &canDefaultProp, 0, NULL, &canSize, &canDefault);
    if (status != noErr) {
        return failure(error, err_size, "query device can be default input", status);
    }
    if (canDefault == 0) {
        return 0;
    }
    return 1;
}

int ah_mic_get_default_input_uid(char *buf, size_t size, char *error, size_t err_size) {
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

int ah_mic_input_device_exists(const char *uid, char *error, size_t err_size) {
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

int ah_mic_set_default_input_uid(const char *uid, char *error, size_t err_size) {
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

// ───────────────────────────── AirhandAudio.driver HAL Feed Client ─────────────────────────────

@interface AHHalOutput : NSObject { @public
    AHMicSamples *samples;
    AudioObjectID feedDevice;
    AudioDeviceIOProcID ioProcID;
    dispatch_queue_t listenerQueue;
    AudioObjectPropertyListenerBlock restartListener;
    AudioObjectPropertyListenerBlock aliveListener;
    _Atomic uint64_t ioTicks;
    _Atomic uint64_t lastTickHost;
    _Atomic bool alive;
    _Atomic bool serviceRestarted;
    uint64_t openHostTime;
    uint64_t stallLimitTicks;
}
@end
@implementation AHHalOutput
@end

// Returns:
//   1  = HAL feed device found AND custom version property `'ahdv'` read into `buf` (*out_status = 0)
//   2  = HAL feed device found, but `'ahdv'` could not be read (*out_status = verStatus)
//   0  = CoreAudio responded noErr and confirmed device is absent (*out_status = 0)
//  -1  = CoreAudio translate query failed (e.g. during coreaudiod restart; *out_status = status)
int ah_mic_hal_loaded_version(const char *feed_uid, char *buf, size_t size, int32_t *out_status) {
    @autoreleasepool {
        if (out_status) *out_status = 0;
        if (!feed_uid || feed_uid[0] == '\0' || !buf || size == 0) return -1;
        buf[0] = '\0';
        NSString *nsUid = @(feed_uid);
        CFStringRef key = (__bridge CFStringRef)nsUid;
        AudioObjectID dev = kAudioObjectUnknown;
        OSStatus status = translate(kAudioHardwarePropertyTranslateUIDToDevice, sizeof(key), &key, &dev);
        if (status != noErr) {
            if (out_status) *out_status = (int32_t)status;
            return -1;
        }
        if (dev == kAudioObjectUnknown) {
            return 0;
        }
        AudioObjectPropertyAddress verProp = {AH_PROP_DRIVER_VER,
                                              kAudioObjectPropertyScopeGlobal,
                                              kAudioObjectPropertyElementMain};
        CFStringRef ver = NULL;
        UInt32 verBytes = sizeof(ver);
        if (!AudioObjectHasProperty(dev, &verProp)) {
            if (out_status) *out_status = (int32_t)kAudioHardwareUnknownPropertyError;
            return 2;
        }
        OSStatus verStatus = AudioObjectGetPropertyData(dev, &verProp, 0, NULL, &verBytes, &ver);
        if (verStatus == noErr && ver != NULL) {
            Boolean ok = CFStringGetCString(ver, buf, (CFIndex)size, kCFStringEncodingUTF8);
            CFRelease(ver);
            if (ok && buf[0] != '\0') {
                return 1;
            }
            if (out_status) *out_status = (int32_t)kAudioHardwareBadPropertySizeError;
            return 2;
        }
        if (out_status) *out_status = (int32_t)verStatus;
        // Feed device exists, but custom version property could not be marshaled/read.
        return 2;
    }
}

static OSStatus closeHalOutput(AHHalOutput *out) {
    OSStatus stopStatus = noErr;
    if (out->feedDevice != kAudioObjectUnknown) {
        if (out->ioProcID != NULL) {
            stopStatus = AudioDeviceStop(out->feedDevice, out->ioProcID);
            OSStatus destroyStatus = AudioDeviceDestroyIOProcID(out->feedDevice, out->ioProcID);
            if (stopStatus == noErr) stopStatus = destroyStatus;
            out->ioProcID = NULL;
        }
        if (out->aliveListener != nil && out->listenerQueue != nil) {
            AudioObjectPropertyAddress aliveAddr = {kAudioDevicePropertyDeviceIsAlive,
                                                    kAudioObjectPropertyScopeGlobal,
                                                    kAudioObjectPropertyElementMain};
            AudioObjectRemovePropertyListenerBlock(out->feedDevice, &aliveAddr, out->listenerQueue, out->aliveListener);
            out->aliveListener = nil;
        }
    }
    if (out->restartListener != nil && out->listenerQueue != nil) {
        AudioObjectPropertyAddress restartAddr = {kAudioHardwarePropertyServiceRestarted,
                                                  kAudioObjectPropertyScopeGlobal,
                                                  kAudioObjectPropertyElementMain};
        AudioObjectRemovePropertyListenerBlock(kAudioObjectSystemObject, &restartAddr, out->listenerQueue, out->restartListener);
        out->restartListener = nil;
    }
    if (out->listenerQueue != nil) {
        // Drain any already-enqueued listener callbacks before releasing the handle.
        dispatch_sync(out->listenerQueue, ^{});
        out->listenerQueue = nil;
    }
    return stopStatus;
}

void *ah_mic_hal_open(const char *feed_uid, const char *mic_uid, char *error, size_t size) {
    @autoreleasepool {
        if (!feed_uid || !mic_uid) {
            snprintf(error, size, "missing HAL device UIDs");
            return NULL;
        }
        NSString *nsFeed = @(feed_uid);
        CFStringRef key = (__bridge CFStringRef)nsFeed;
        AudioObjectID feedDev = kAudioObjectUnknown;
        OSStatus status = translate(kAudioHardwarePropertyTranslateUIDToDevice, sizeof(key), &key, &feedDev);
        if (status != noErr || feedDev == kAudioObjectUnknown) {
            failure(error, size, "find AirhandAudio HAL feed device", status);
            return NULL;
        }

        AHHalOutput *out = [AHHalOutput new];
        out->samples = [AHMicSamples new];
        out->feedDevice = feedDev;
        atomic_store_explicit(&out->ioTicks, 0u, memory_order_relaxed);
        atomic_store_explicit(&out->lastTickHost, 0u, memory_order_relaxed);
        atomic_store_explicit(&out->alive, true, memory_order_relaxed);
        atomic_store_explicit(&out->serviceRestarted, false, memory_order_relaxed);

        mach_timebase_info_data_t tb;
        mach_timebase_info(&tb);
        double ticksPerSec = 1e9 * (double)tb.denom / (double)tb.numer;
        out->stallLimitTicks = (uint64_t)(ticksPerSec * 0.6);
        out->openHostTime = mach_absolute_time();

        out->listenerQueue = dispatch_queue_create("app.airhand.mic.hal.listener", DISPATCH_QUEUE_SERIAL);
        __weak AHHalOutput *weakOut = out;

        AudioObjectPropertyAddress restartAddr = {kAudioHardwarePropertyServiceRestarted,
                                                  kAudioObjectPropertyScopeGlobal,
                                                  kAudioObjectPropertyElementMain};
        out->restartListener = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            AHHalOutput *strong = weakOut;
            if (strong != nil) {
                atomic_store_explicit(&strong->serviceRestarted, true, memory_order_release);
            }
        };
        OSStatus restartReg = AudioObjectAddPropertyListenerBlock(
            kAudioObjectSystemObject, &restartAddr, out->listenerQueue, out->restartListener);
        if (restartReg != noErr) {
            out->restartListener = nil;
            failure(error, size, "register CoreAudio service-restarted listener", restartReg);
            closeHalOutput(out);
            return NULL;
        }

        AudioObjectPropertyAddress aliveAddr = {kAudioDevicePropertyDeviceIsAlive,
                                                kAudioObjectPropertyScopeGlobal,
                                                kAudioObjectPropertyElementMain};
        out->aliveListener = ^(UInt32 inNumberAddresses, const AudioObjectPropertyAddress *inAddresses) {
            (void)inNumberAddresses;
            (void)inAddresses;
            AHHalOutput *strong = weakOut;
            if (strong != nil) {
                UInt32 isAlive = 0;
                UInt32 sz = sizeof(isAlive);
                if (AudioObjectGetPropertyData(strong->feedDevice, &aliveAddr, 0, NULL, &sz, &isAlive) != noErr || isAlive == 0) {
                    atomic_store_explicit(&strong->alive, false, memory_order_release);
                }
            }
        };
        OSStatus aliveReg = AudioObjectAddPropertyListenerBlock(
            feedDev, &aliveAddr, out->listenerQueue, out->aliveListener);
        if (aliveReg != noErr) {
            out->aliveListener = nil;
            failure(error, size, "register HAL feed alive listener", aliveReg);
            closeHalOutput(out);
            return NULL;
        }

        AHMicSamples *samples = out->samples;
        status = AudioDeviceCreateIOProcIDWithBlock(
            &out->ioProcID,
            feedDev,
            NULL,
            ^(const AudioTimeStamp *inNow,
              const AudioBufferList *inInputData,
              const AudioTimeStamp *inInputTime,
              AudioBufferList *outOutputData,
              const AudioTimeStamp *inOutputTime) {
                (void)inNow;
                (void)inInputData;
                (void)inInputTime;
                (void)inOutputTime;
                if (outOutputData != NULL && outOutputData->mNumberBuffers > 0 &&
                    outOutputData->mBuffers[0].mData != NULL) {
                    uint32_t frames = outOutputData->mBuffers[0].mDataByteSize / sizeof(float);
                    ah_read(&samples->pcm, (float *)outOutputData->mBuffers[0].mData, frames);
                }
                atomic_store_explicit(&out->lastTickHost, mach_absolute_time(), memory_order_release);
                atomic_fetch_add_explicit(&out->ioTicks, 1u, memory_order_release);
            }
        );
        if (status != noErr) {
            failure(error, size, "create HAL feed IOProc", status);
            closeHalOutput(out);
            return NULL;
        }

        status = AudioDeviceStart(feedDev, out->ioProcID);
        if (status != noErr) {
            failure(error, size, "start HAL feed IOProc", status);
            closeHalOutput(out);
            return NULL;
        }

        bool micReady = false;
        for (int i = 0; i < 50; ++i) {
            if (atomic_load_explicit(&out->serviceRestarted, memory_order_acquire) ||
                !atomic_load_explicit(&out->alive, memory_order_acquire)) {
                break;
            }
            char checkErr[128] = {0};
            if (ah_mic_input_device_exists(mic_uid, checkErr, sizeof(checkErr)) == 1) {
                micReady = true;
                break;
            }
            usleep(20000);
        }
        if (!micReady) {
            snprintf(error, size, "AirhandAudio HAL microphone did not become default-capable within 1s");
            closeHalOutput(out);
            return NULL;
        }
        return (__bridge_retained void *)out;
    }
}

int ah_mic_hal_queued(void *handle, char *error, size_t size) {
    AHHalOutput *out = (__bridge AHHalOutput *)handle;
    if (atomic_load_explicit(&out->serviceRestarted, memory_order_acquire)) {
        snprintf(error, size, "CoreAudio service restarted");
        return -1;
    }
    if (!atomic_load_explicit(&out->alive, memory_order_acquire)) {
        snprintf(error, size, "AirhandAudio HAL feed device went offline");
        return -1;
    }
    uint64_t now = mach_absolute_time();
    uint64_t ticks = atomic_load_explicit(&out->ioTicks, memory_order_acquire);
    uint64_t last = atomic_load_explicit(&out->lastTickHost, memory_order_acquire);
    if (now > out->openHostTime && (now - out->openHostTime) > out->stallLimitTicks) {
        if (ticks == 0 || (last != 0 && now > last && (now - last) > out->stallLimitTicks)) {
            snprintf(error, size, "AirhandAudio HAL feed IOProc stalled");
            return -1;
        }
    }
    return (int)ah_queued(&out->samples->pcm);
}

void ah_mic_hal_write(void *handle, const uint8_t *bytes, uint32_t frames) {
    AHHalOutput *out = (__bridge AHHalOutput *)handle;
    ah_write(&out->samples->pcm, bytes, frames);
}

int ah_mic_hal_close(void *handle, char *error, size_t size) {
    @autoreleasepool {
        AHHalOutput *out = (__bridge_transfer AHHalOutput *)handle;
        OSStatus status = closeHalOutput(out);
        return status ? failure(error, size, "close AirhandAudio HAL feed", status) : 0;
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
