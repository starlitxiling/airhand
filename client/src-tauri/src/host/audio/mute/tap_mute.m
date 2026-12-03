// macOS 14.2+: global Core Audio process tap with CATapMuted, excluding this Airhand host
// process. Silences physical local speakers while delivering unmuted stereo f32 PCM into a
// pre-allocated ring buffer for Airhand's audio capture loop.
#import <CoreAudio/AudioHardwareTapping.h>
#import <CoreAudio/CATapDescription.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>
#include <mach/mach_time.h>
#include <os/lock.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// 2 seconds of stereo frames at 48 kHz (fits up to ~1s at 96 kHz without overflowing).
#define AH_MUTE_RING_FRAMES 96000u

typedef struct {
    AudioObjectID tap;
    AudioObjectID device;
    AudioDeviceIOProcID io_proc;
    uint32_t sample_rate;
    uint32_t channels;
    int non_interleaved;
    int io_started;

    os_unfair_lock lock;
    float *ring; // AH_MUTE_RING_FRAMES * 2 floats (interleaved stereo L/R)
    uint32_t read_pos;
    uint32_t count; // buffered stereo frames
    uint64_t first_host_ns;
    int has_timestamp;
    mach_timebase_info_data_t timebase;
} AHHostMuteTap;

static uint64_t host_ticks_to_ns(uint64_t ticks, mach_timebase_info_data_t tb) {
    if (tb.denom == 0) return 0;
    __uint128_t ns = ((__uint128_t)ticks * (__uint128_t)tb.numer) / (__uint128_t)tb.denom;
    return (uint64_t)ns;
}

static OSStatus translate_obj(AudioObjectPropertySelector selector, UInt32 size, const void *key,
                              AudioObjectID *object) {
    AudioObjectPropertyAddress prop = {selector, kAudioObjectPropertyScopeGlobal,
                                       kAudioObjectPropertyElementMain};
    UInt32 bytes = sizeof(*object);
    *object = kAudioObjectUnknown;
    return AudioObjectGetPropertyData(kAudioObjectSystemObject, &prop, size, key, &bytes, object);
}

static int set_error(char *error, size_t size, const char *op, OSStatus status) {
    if (error && size > 0) {
        snprintf(error, size, "%s (Core Audio %d)", op, (int)status);
    }
    return -1;
}

static int cleanup_ids(const char *uid, const char *uuid, char *error, size_t size)
    API_AVAILABLE(macos(14.2)) {
    NSString *keys[] = {@(uid), @(uuid)};
    AudioObjectPropertySelector selectors[] = {kAudioHardwarePropertyTranslateUIDToDevice,
                                               kAudioHardwarePropertyTranslateUIDToTap};
    int result = 0;
    for (int i = 0; i < 2; ++i) {
        CFStringRef key = (__bridge CFStringRef)keys[i];
        AudioObjectID id = kAudioObjectUnknown;
        OSStatus status = translate_obj(selectors[i], sizeof(key), &key, &id);
        if (status == noErr && id != kAudioObjectUnknown) {
            status = i == 0 ? AudioHardwareDestroyAggregateDevice(id)
                            : AudioHardwareDestroyProcessTap(id);
        }
        if (status != noErr) {
            result = set_error(error, size,
                               i == 0 ? "remove stale Airhand mute device"
                                      : "remove stale Airhand mute tap",
                               status);
        }
    }
    return result;
}

static inline void push_frame_locked(AHHostMuteTap *ctx, float l, float r) {
    if (ctx->count >= AH_MUTE_RING_FRAMES) {
        // Drop oldest frame so tap keeps running cleanly even when no remote audio subscriber reads
        ctx->read_pos = (ctx->read_pos + 1u) % AH_MUTE_RING_FRAMES;
        ctx->count--;
        if (ctx->has_timestamp && ctx->sample_rate > 0) {
            ctx->first_host_ns += (uint64_t)(1000000000ull / (uint64_t)ctx->sample_rate);
        }
    }
    uint32_t write_pos = (ctx->read_pos + ctx->count) % AH_MUTE_RING_FRAMES;
    ctx->ring[write_pos * 2u] = l;
    ctx->ring[write_pos * 2u + 1u] = r;
    ctx->count++;
}

static OSStatus host_mute_io_proc(AudioDeviceID dev, const AudioTimeStamp *now,
                                  const AudioBufferList *in_data, const AudioTimeStamp *in_time,
                                  AudioBufferList *out_data, const AudioTimeStamp *out_time,
                                  void *client_data) {
    (void)dev;
    (void)out_data;
    (void)out_time;
    AHHostMuteTap *ctx = (AHHostMuteTap *)client_data;
    if (!ctx || !in_data || in_data->mNumberBuffers == 0) return noErr;

    uint64_t ts_ticks = 0;
    if (in_time && (in_time->mFlags & kAudioTimeStampHostTimeValid)) {
        ts_ticks = in_time->mHostTime;
    } else if (now && (now->mFlags & kAudioTimeStampHostTimeValid)) {
        ts_ticks = now->mHostTime;
    } else {
        ts_ticks = mach_absolute_time();
    }
    uint64_t ts_ns = host_ticks_to_ns(ts_ticks, ctx->timebase);

    os_unfair_lock_lock(&ctx->lock);
    if (ctx->count == 0) {
        ctx->first_host_ns = ts_ns;
        ctx->has_timestamp = 1;
    }

    if (ctx->non_interleaved) {
        const AudioBuffer *b0 = &in_data->mBuffers[0];
        if (b0->mData && b0->mDataByteSize >= sizeof(float)) {
            uint32_t frames = b0->mDataByteSize / sizeof(float);
            const float *left = (const float *)b0->mData;
            const float *right = left;
            if (in_data->mNumberBuffers >= 2 && in_data->mBuffers[1].mData &&
                in_data->mBuffers[1].mDataByteSize >= frames * sizeof(float)) {
                right = (const float *)in_data->mBuffers[1].mData;
            }
            for (uint32_t i = 0; i < frames; ++i) {
                push_frame_locked(ctx, left[i], right[i]);
            }
        }
    } else {
        const AudioBuffer *b = &in_data->mBuffers[0];
        uint32_t ch = b->mNumberChannels > 0 ? b->mNumberChannels : ctx->channels;
        if (b->mData && ch > 0 && b->mDataByteSize >= ch * sizeof(float)) {
            uint32_t frames = b->mDataByteSize / (ch * sizeof(float));
            const float *src = (const float *)b->mData;
            for (uint32_t i = 0; i < frames; ++i) {
                float l = src[i * ch];
                float r = ch >= 2 ? src[i * ch + 1u] : l;
                push_frame_locked(ctx, l, r);
            }
        }
    }
    os_unfair_lock_unlock(&ctx->lock);
    return noErr;
}

static void destroy_handle(AHHostMuteTap *ctx) API_AVAILABLE(macos(14.2)) {
    if (!ctx) return;
    if (ctx->io_started && ctx->device != kAudioObjectUnknown && ctx->io_proc) {
        AudioDeviceStop(ctx->device, ctx->io_proc);
        ctx->io_started = 0;
    }
    if (ctx->device != kAudioObjectUnknown && ctx->io_proc) {
        AudioDeviceDestroyIOProcID(ctx->device, ctx->io_proc);
        ctx->io_proc = NULL;
    }
    if (ctx->device != kAudioObjectUnknown) {
        AudioHardwareDestroyAggregateDevice(ctx->device);
        ctx->device = kAudioObjectUnknown;
    }
    if (ctx->tap != kAudioObjectUnknown) {
        AudioHardwareDestroyProcessTap(ctx->tap);
        ctx->tap = kAudioObjectUnknown;
    }
    free(ctx->ring);
    free(ctx);
}

int ah_host_mute_cleanup(const char *uid, const char *uuid, char *error, size_t size)
    API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        return cleanup_ids(uid, uuid, error, size);
    }
}

void *ah_host_mute_open(const char *uid, const char *uuid, const char *name, uint32_t *out_rate,
                        char *error, size_t size) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        (void)cleanup_ids(uid, uuid, NULL, 0);

        AHHostMuteTap *ctx = (AHHostMuteTap *)calloc(1, sizeof(AHHostMuteTap));
        if (!ctx) {
            if (error && size > 0) snprintf(error, size, "out of memory");
            return NULL;
        }
        ctx->tap = kAudioObjectUnknown;
        ctx->device = kAudioObjectUnknown;
        ctx->lock = OS_UNFAIR_LOCK_INIT;
        mach_timebase_info(&ctx->timebase);
        ctx->ring = (float *)calloc((size_t)AH_MUTE_RING_FRAMES * 2u, sizeof(float));
        if (!ctx->ring) {
            free(ctx);
            if (error && size > 0) snprintf(error, size, "out of memory for audio ring");
            return NULL;
        }

        // Exclude this Airhand process so controller playback / local feedback is never tapped
        pid_t pid = getpid();
        AudioObjectID proc_obj = kAudioObjectUnknown;
        OSStatus st = translate_obj(kAudioHardwarePropertyTranslatePIDToProcessObject, sizeof(pid),
                                    &pid, &proc_obj);
        NSArray<NSNumber *> *excluded =
            (st == noErr && proc_obj != kAudioObjectUnknown) ? @[@(proc_obj)] : @[];

        CATapDescription *desc =
            [[CATapDescription alloc] initStereoGlobalTapButExcludeProcesses:excluded];
        desc.name = @(name);
        desc.UUID = [[NSUUID alloc] initWithUUIDString:@(uuid)];
        desc.privateTap = YES;
        desc.muteBehavior = CATapMuted;

        st = AudioHardwareCreateProcessTap(desc, &ctx->tap);
        if (st != noErr || ctx->tap == kAudioObjectUnknown) {
            set_error(error, size, "create global muted audio tap", st);
            destroy_handle(ctx);
            return NULL;
        }

        AudioStreamBasicDescription asbd = {0};
        UInt32 asbd_size = sizeof(asbd);
        AudioObjectPropertyAddress fmt_prop = {kAudioTapPropertyFormat,
                                               kAudioObjectPropertyScopeGlobal,
                                               kAudioObjectPropertyElementMain};
        st = AudioObjectGetPropertyData(ctx->tap, &fmt_prop, 0, NULL, &asbd_size, &asbd);
        if (st != noErr || asbd.mSampleRate <= 0 ||
            (asbd.mFormatFlags & kAudioFormatFlagIsFloat) == 0 || asbd.mBitsPerChannel != 32) {
            if (st != noErr) {
                set_error(error, size, "query muted audio tap format", st);
            } else if (error && size > 0) {
                snprintf(error, size, "unsupported muted tap format (rate=%.0f bits=%u flags=0x%x)",
                         asbd.mSampleRate, (unsigned)asbd.mBitsPerChannel,
                         (unsigned)asbd.mFormatFlags);
            }
            destroy_handle(ctx);
            return NULL;
        }

        ctx->sample_rate = (uint32_t)(asbd.mSampleRate + 0.5);
        ctx->channels = asbd.mChannelsPerFrame > 0 ? asbd.mChannelsPerFrame : 2;
        ctx->non_interleaved = (asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0 ? 1 : 0;
        if (out_rate) *out_rate = ctx->sample_rate;

        NSDictionary *agg = @{
            @kAudioAggregateDeviceUIDKey: @(uid),
            @kAudioAggregateDeviceNameKey: @(name),
            @kAudioAggregateDeviceIsPrivateKey: @YES,
            @kAudioAggregateDeviceIsStackedKey: @NO,
            @kAudioAggregateDeviceTapAutoStartKey: @YES,
            @kAudioAggregateDeviceTapListKey: @[
                @{
                    @kAudioSubTapUIDKey: desc.UUID.UUIDString,
                    @kAudioSubTapDriftCompensationKey: @YES,
                }
            ],
        };
        st = AudioHardwareCreateAggregateDevice((__bridge CFDictionaryRef)agg, &ctx->device);
        if (st != noErr || ctx->device == kAudioObjectUnknown) {
            set_error(error, size, "create private muted tap aggregate device", st);
            destroy_handle(ctx);
            return NULL;
        }

        st = AudioDeviceCreateIOProcID(ctx->device, host_mute_io_proc, ctx, &ctx->io_proc);
        if (st != noErr || !ctx->io_proc) {
            set_error(error, size, "create muted tap IOProc", st);
            destroy_handle(ctx);
            return NULL;
        }

        st = AudioDeviceStart(ctx->device, ctx->io_proc);
        if (st != noErr) {
            set_error(error, size, "start muted tap IOProc", st);
            destroy_handle(ctx);
            return NULL;
        }
        ctx->io_started = 1;
        return ctx;
    }
}

uint32_t ah_host_mute_read(void *handle, float *dst_stereo, uint32_t max_frames,
                           double *out_age_secs) {
    AHHostMuteTap *ctx = (AHHostMuteTap *)handle;
    if (!ctx || !dst_stereo || max_frames == 0) return 0;

    uint32_t to_read = 0;
    uint64_t first_ns = 0;
    int has_ts = 0;

    os_unfair_lock_lock(&ctx->lock);
    to_read = ctx->count < max_frames ? ctx->count : max_frames;
    if (to_read > 0) {
        first_ns = ctx->first_host_ns;
        has_ts = ctx->has_timestamp;

        uint32_t first_part = AH_MUTE_RING_FRAMES - ctx->read_pos;
        if (first_part > to_read) first_part = to_read;
        memcpy(dst_stereo, ctx->ring + (size_t)ctx->read_pos * 2u,
               (size_t)first_part * 2u * sizeof(float));
        uint32_t second_part = to_read - first_part;
        if (second_part > 0) {
            memcpy(dst_stereo + (size_t)first_part * 2u, ctx->ring,
                   (size_t)second_part * 2u * sizeof(float));
        }

        ctx->read_pos = (ctx->read_pos + to_read) % AH_MUTE_RING_FRAMES;
        ctx->count -= to_read;
        if (ctx->count == 0) {
            ctx->has_timestamp = 0;
        } else if (has_ts && ctx->sample_rate > 0) {
            ctx->first_host_ns +=
                (uint64_t)(((__uint128_t)to_read * 1000000000ull) / ctx->sample_rate);
        }
    }
    os_unfair_lock_unlock(&ctx->lock);

    if (out_age_secs) {
        if (to_read > 0 && has_ts) {
            uint64_t now_ns = host_ticks_to_ns(mach_absolute_time(), ctx->timebase);
            *out_age_secs = now_ns >= first_ns ? (double)(now_ns - first_ns) / 1e9 : 0.0;
        } else {
            *out_age_secs = -1.0;
        }
    }
    return to_read;
}

void ah_host_mute_close(void *handle) API_AVAILABLE(macos(14.2)) {
    @autoreleasepool {
        destroy_handle((AHHostMuteTap *)handle);
    }
}
