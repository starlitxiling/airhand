// AirhandAudio.driver — macOS CoreAudio AudioServerPlugIn virtual microphone.
//
// Exposes two devices inside coreaudiod with zero external IPC and zero Seatbelt sandbox access:
//   1. "Airhand Mic Feed" (UID app.airhand.audio.feed, output-only, hidden=1, canBeDefault=0):
//      Accepts exclusive audio from Airhand.app (`app.airhand.client`) via standard CoreAudio IOProc.
//   2. "Airhand Microphone" (UID app.airhand.audio.mic, input-only, hidden=0, canBeDefaultInput=1):
//      Dynamically published ONLY while Airhand Mic Feed has active IO, so zero ghost microphone
//      exists when idle or after an Airhand crash (coreaudiod automatically invokes StopIO).

#include "AirhandAudioCore.h"
#include "AirhandAudioAuth.h"

#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CoreFoundation.h>
#include <dispatch/dispatch.h>
#include <dlfcn.h>
#include <limits.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <string.h>

#define AH_DRIVER_VERSION_STR "1.0.2"
#define AH_RING_PERIOD_FRAMES 512u
#define AH_SAFETY_OFFSET      64u
#define AH_PROP_DRIVER_VER    ((AudioObjectPropertySelector)'ahdv')

// Plug-in singleton state.
static pthread_mutex_t gControlLock = PTHREAD_MUTEX_INITIALIZER;
static AudioServerPlugInHostRef gHost = NULL;
static dispatch_queue_t gNotifyQueue = NULL;
static AHCoreState gCore;
static double gHostTicksPerFrame = 0.0;
static uint64_t gMaxStaleHostTicks = 0u;
static _Atomic uint32_t gRefCount = 0u;
static uint8_t gDriverCertSha256[32];
static bool gHasDriverCert = false;

static void load_own_driver_cert_sha256(void) {
    gHasDriverCert = false;
    memset(gDriverCertSha256, 0, sizeof(gDriverCertSha256));

    Dl_info dl_info;
    memset(&dl_info, 0, sizeof(dl_info));
    if (dladdr((const void *)&load_own_driver_cert_sha256, &dl_info) == 0 ||
        dl_info.dli_fname == NULL) {
        return;
    }

    // Locate ".../AirhandAudio.driver" by trimming "/Contents/MacOS/<binary>" from dli_fname.
    const char *marker = "/Contents/MacOS/";
    const char *hit = NULL;
    const char *cursor = dl_info.dli_fname;
    while ((cursor = strstr(cursor, marker)) != NULL) {
        hit = cursor;
        cursor += 1;
    }
    if (hit == NULL) {
        return;
    }
    size_t bundle_len = (size_t)(hit - dl_info.dli_fname);
    if (bundle_len == 0u || bundle_len >= PATH_MAX) {
        return;
    }
    char bundle_path[PATH_MAX];
    memcpy(bundle_path, dl_info.dli_fname, bundle_len);
    bundle_path[bundle_len] = '\0';

    if (ah_extract_bundle_cert_sha256(bundle_path, gDriverCertSha256)) {
        gHasDriverCert = true;
    }
}

static void notify_device_list_changed_async(void) {
    AudioServerPlugInHostRef host = gHost;
    dispatch_queue_t q = gNotifyQueue;
    if (host == NULL || q == NULL) {
        return;
    }
    dispatch_async(q, ^{
        AudioObjectPropertyAddress addrs[2] = {
            { kAudioPlugInPropertyDeviceList, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain },
            { kAudioObjectPropertyOwnedObjects, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain },
        };
        host->PropertiesChanged(host, AH_OBJ_PLUGIN, 2, addrs);
    });
}

static void notify_device_running_changed_async(AudioObjectID dev_id) {
    AudioServerPlugInHostRef host = gHost;
    dispatch_queue_t q = gNotifyQueue;
    if (host == NULL || q == NULL) {
        return;
    }
    dispatch_async(q, ^{
        AudioObjectPropertyAddress addr = {
            kAudioDevicePropertyDeviceIsRunning,
            kAudioObjectPropertyScopeGlobal,
            kAudioObjectPropertyElementMain,
        };
        host->PropertiesChanged(host, dev_id, 1, &addr);
    });
}

static AudioStreamBasicDescription make_pcm_format(void) {
    AudioStreamBasicDescription fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.mSampleRate = (Float64)AH_AUDIO_SAMPLE_RATE;
    fmt.mFormatID = kAudioFormatLinearPCM;
    fmt.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
    fmt.mBytesPerPacket = AH_AUDIO_BYTES_PER_FRAME;
    fmt.mFramesPerPacket = 1u;
    fmt.mBytesPerFrame = AH_AUDIO_BYTES_PER_FRAME;
    fmt.mChannelsPerFrame = AH_AUDIO_CHANNELS;
    fmt.mBitsPerChannel = 32u;
    return fmt;
}

static AudioStreamRangedDescription make_ranged_pcm_format(void) {
    AudioStreamRangedDescription ranged;
    ranged.mFormat = make_pcm_format();
    ranged.mSampleRateRange.mMinimum = (Float64)AH_AUDIO_SAMPLE_RATE;
    ranged.mSampleRateRange.mMaximum = (Float64)AH_AUDIO_SAMPLE_RATE;
    return ranged;
}

static bool object_exists(AudioObjectID obj) {
    switch (obj) {
        case AH_OBJ_PLUGIN:
        case AH_OBJ_FEED_DEV:
        case AH_OBJ_FEED_STREAM:
            return true;
        case AH_OBJ_MIC_DEV:
        case AH_OBJ_MIC_STREAM:
            return ah_core_is_mic_published(&gCore);
        default:
            return false;
    }
}

// ───────────────────────────── IUnknown ─────────────────────────────

static HRESULT STDMETHODCALLTYPE ah_query_interface(void *inDriver, REFIID inUUID, LPVOID *outInterface) {
    if (outInterface == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    CFUUIDRef requested = CFUUIDCreateFromUUIDBytes(NULL, inUUID);
    if (requested == NULL) {
        *outInterface = NULL;
        return E_NOINTERFACE;
    }
    bool match = CFEqual(requested, IUnknownUUID) ||
                 CFEqual(requested, kAudioServerPlugInDriverInterfaceUUID);
    CFRelease(requested);
    if (match) {
        atomic_fetch_add_explicit(&gRefCount, 1u, memory_order_relaxed);
        *outInterface = inDriver;
        return S_OK;
    }
    *outInterface = NULL;
    return E_NOINTERFACE;
}

static ULONG STDMETHODCALLTYPE ah_add_ref(void *inDriver) {
    (void)inDriver;
    return atomic_fetch_add_explicit(&gRefCount, 1u, memory_order_relaxed) + 1u;
}

static ULONG STDMETHODCALLTYPE ah_release(void *inDriver) {
    (void)inDriver;
    uint32_t prev = atomic_fetch_sub_explicit(&gRefCount, 1u, memory_order_relaxed);
    return prev > 0u ? (prev - 1u) : 0u;
}

// ───────────────────────────── Lifecycle ─────────────────────────────

static OSStatus ah_initialize(AudioServerPlugInDriverRef inDriver, AudioServerPlugInHostRef inHost) {
    (void)inDriver;
    pthread_mutex_lock(&gControlLock);
    gHost = inHost;
    if (gNotifyQueue == NULL) {
        gNotifyQueue = dispatch_queue_create("app.airhand.audio.notify", DISPATCH_QUEUE_SERIAL);
    }
    ah_core_init(&gCore);
    load_own_driver_cert_sha256();

    mach_timebase_info_data_t tb;
    mach_timebase_info(&tb);
    double ticks_per_sec = 1e9 * (double)tb.denom / (double)tb.numer;
    gHostTicksPerFrame = ticks_per_sec / (double)AH_AUDIO_SAMPLE_RATE;
    // Expire buffered audio if writer stops feeding for > 250 ms.
    gMaxStaleHostTicks = (uint64_t)(ticks_per_sec * 0.25);
    pthread_mutex_unlock(&gControlLock);
    return kAudioHardwareNoError;
}

static OSStatus ah_create_device(
    AudioServerPlugInDriverRef inDriver,
    CFDictionaryRef inDescription,
    const AudioServerPlugInClientInfo *inClientInfo,
    AudioObjectID *outDeviceObjectID
) {
    (void)inDriver;
    (void)inDescription;
    (void)inClientInfo;
    (void)outDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus ah_destroy_device(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID) {
    (void)inDriver;
    (void)inDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus ah_add_device_client(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    const AudioServerPlugInClientInfo *inClientInfo
) {
    (void)inDriver;
    if (inClientInfo == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    if (inDeviceObjectID == AH_OBJ_FEED_DEV) {
        // Verify the connecting process's kernel-enforced code signature (CS_VALID && !CS_ADHOC),
        // signing identifier == AH_ALLOWED_BUNDLE_ID, kernel CDHash, detached CMS signature over
        // that CodeDirectory, and exact leaf signing certificate SHA-256 matching this driver.
        pthread_mutex_lock(&gControlLock);
        bool has_cert = gHasDriverCert;
        uint8_t expected_cert[32];
        memcpy(expected_cert, gDriverCertSha256, sizeof(expected_cert));
        pthread_mutex_unlock(&gControlLock);

        bool is_auth = has_cert && ah_verify_pid_identity(
            inClientInfo->mProcessID,
            AH_ALLOWED_BUNDLE_ID,
            expected_cert
        );
        if (!is_auth) {
            return kAudioHardwareIllegalOperationError;
        }
        pthread_mutex_lock(&gControlLock);
        if (!ah_core_can_attach_feed_pid(&gCore, (int32_t)inClientInfo->mProcessID)) {
            pthread_mutex_unlock(&gControlLock);
            return kAudioHardwareIllegalOperationError;
        }
        AHCoreStatus st = ah_core_add_feed_client(
            &gCore,
            inClientInfo->mClientID,
            (int32_t)inClientInfo->mProcessID,
            AH_ALLOWED_BUNDLE_ID,
            false
        );
        pthread_mutex_unlock(&gControlLock);
        return (st == AH_OK) ? kAudioHardwareNoError : kAudioHardwareIllegalOperationError;
    }
    return kAudioHardwareNoError;
}

static OSStatus ah_remove_device_client(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    const AudioServerPlugInClientInfo *inClientInfo
) {
    (void)inDriver;
    if (inClientInfo == NULL) {
        return kAudioHardwareNoError;
    }
    if (inDeviceObjectID == AH_OBJ_FEED_DEV) {
        bool changed = false;
        pthread_mutex_lock(&gControlLock);
        ah_core_remove_feed_client(&gCore, inClientInfo->mClientID, &changed);
        pthread_mutex_unlock(&gControlLock);
        if (changed) {
            notify_device_running_changed_async(AH_OBJ_FEED_DEV);
            notify_device_list_changed_async();
        }
    }
    return kAudioHardwareNoError;
}

static OSStatus ah_perform_device_configuration_change(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt64 inChangeAction,
    void *inChangeInfo
) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inChangeAction;
    (void)inChangeInfo;
    return kAudioHardwareNoError;
}

static OSStatus ah_abort_device_configuration_change(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt64 inChangeAction,
    void *inChangeInfo
) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inChangeAction;
    (void)inChangeInfo;
    return kAudioHardwareNoError;
}

// ───────────────────────────── Properties ─────────────────────────────

static Boolean ah_has_property(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inObjectID,
    pid_t inClientProcessID,
    const AudioObjectPropertyAddress *inAddress
) {
    (void)inDriver;
    (void)inClientProcessID;
    if (inAddress == NULL || !object_exists(inObjectID)) {
        return false;
    }
    AudioObjectPropertySelector sel = inAddress->mSelector;
    AudioObjectPropertyScope scope = inAddress->mScope;

    if (inObjectID == AH_OBJ_PLUGIN) {
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
            case kAudioObjectPropertyOwner:
            case kAudioObjectPropertyManufacturer:
            case kAudioObjectPropertyOwnedObjects:
            case kAudioPlugInPropertyDeviceList:
            case kAudioPlugInPropertyTranslateUIDToDevice:
            case kAudioPlugInPropertyResourceBundle:
            case kAudioObjectPropertyCustomPropertyInfoList:
            case AH_PROP_DRIVER_VER:
                return true;
            default:
                return false;
        }
    }

    if (inObjectID == AH_OBJ_FEED_DEV || inObjectID == AH_OBJ_MIC_DEV) {
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
            case kAudioObjectPropertyOwner:
            case kAudioObjectPropertyName:
            case kAudioObjectPropertyManufacturer:
            case kAudioObjectPropertyOwnedObjects:
            case kAudioDevicePropertyDeviceUID:
            case kAudioDevicePropertyModelUID:
            case kAudioDevicePropertyTransportType:
            case kAudioDevicePropertyRelatedDevices:
            case kAudioDevicePropertyClockDomain:
            case kAudioDevicePropertyDeviceIsAlive:
            case kAudioDevicePropertyDeviceIsRunning:
            case kAudioDevicePropertyDeviceCanBeDefaultDevice:
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyIsHidden:
            case kAudioDevicePropertyLatency:
            case kAudioDevicePropertyStreams:
            case kAudioObjectPropertyControlList:
            case kAudioDevicePropertySafetyOffset:
            case kAudioDevicePropertyNominalSampleRate:
            case kAudioDevicePropertyAvailableNominalSampleRates:
            case kAudioDevicePropertyZeroTimeStampPeriod:
            case kAudioDevicePropertyPreferredChannelsForStereo:
            case kAudioDevicePropertyPreferredChannelLayout:
            case kAudioDevicePropertyClockIsStable:
                (void)scope;
                return true;
            case kAudioObjectPropertyCustomPropertyInfoList:
            case AH_PROP_DRIVER_VER:
                return inObjectID == AH_OBJ_FEED_DEV;
            default:
                return false;
        }
    }

    if (inObjectID == AH_OBJ_FEED_STREAM || inObjectID == AH_OBJ_MIC_STREAM) {
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
            case kAudioObjectPropertyOwner:
            case kAudioStreamPropertyIsActive:
            case kAudioStreamPropertyDirection:
            case kAudioStreamPropertyTerminalType:
            case kAudioStreamPropertyStartingChannel:
            case kAudioStreamPropertyLatency:
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat:
            case kAudioStreamPropertyAvailableVirtualFormats:
            case kAudioStreamPropertyAvailablePhysicalFormats:
                return true;
            default:
                return false;
        }
    }

    return false;
}

static OSStatus ah_is_property_settable(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inObjectID,
    pid_t inClientProcessID,
    const AudioObjectPropertyAddress *inAddress,
    Boolean *outIsSettable
) {
    (void)inDriver;
    (void)inClientProcessID;
    if (inAddress == NULL || outIsSettable == NULL || !object_exists(inObjectID)) {
        return kAudioHardwareBadObjectError;
    }
    *outIsSettable = false;
    return kAudioHardwareNoError;
}

static OSStatus ah_get_property_data_size(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inObjectID,
    pid_t inClientProcessID,
    const AudioObjectPropertyAddress *inAddress,
    UInt32 inQualifierDataSize,
    const void *inQualifierData,
    UInt32 *outDataSize
) {
    (void)inDriver;
    (void)inClientProcessID;
    (void)inQualifierDataSize;
    (void)inQualifierData;
    if (inAddress == NULL || outDataSize == NULL || !object_exists(inObjectID)) {
        return kAudioHardwareBadObjectError;
    }
    AudioObjectPropertySelector sel = inAddress->mSelector;
    AudioObjectPropertyScope scope = inAddress->mScope;

    if (inObjectID == AH_OBJ_PLUGIN) {
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwner:
            case kAudioPlugInPropertyTranslateUIDToDevice:
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyManufacturer:
            case kAudioPlugInPropertyResourceBundle:
            case AH_PROP_DRIVER_VER:
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyCustomPropertyInfoList:
                *outDataSize = sizeof(AudioServerPlugInCustomPropertyInfo);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioPlugInPropertyDeviceList: {
                uint32_t n = ah_core_get_device_list(&gCore, NULL, 0u);
                *outDataSize = n * (UInt32)sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            }
            default:
                return kAudioHardwareUnknownPropertyError;
        }
    }

    if (inObjectID == AH_OBJ_FEED_DEV || inObjectID == AH_OBJ_MIC_DEV) {
        bool is_feed = (inObjectID == AH_OBJ_FEED_DEV);
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwner:
            case kAudioDevicePropertyRelatedDevices:
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyName:
            case kAudioObjectPropertyManufacturer:
            case kAudioDevicePropertyDeviceUID:
            case kAudioDevicePropertyModelUID:
            case AH_PROP_DRIVER_VER:
                if (sel == AH_PROP_DRIVER_VER && !is_feed) {
                    return kAudioHardwareUnknownPropertyError;
                }
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyCustomPropertyInfoList:
                if (!is_feed) {
                    return kAudioHardwareUnknownPropertyError;
                }
                *outDataSize = sizeof(AudioServerPlugInCustomPropertyInfo);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyTransportType:
            case kAudioDevicePropertyClockDomain:
            case kAudioDevicePropertyDeviceIsAlive:
            case kAudioDevicePropertyDeviceIsRunning:
            case kAudioDevicePropertyDeviceCanBeDefaultDevice:
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyIsHidden:
            case kAudioDevicePropertyLatency:
            case kAudioDevicePropertySafetyOffset:
            case kAudioDevicePropertyZeroTimeStampPeriod:
            case kAudioDevicePropertyClockIsStable:
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioDevicePropertyStreams: {
                bool has_stream =
                    (scope == kAudioObjectPropertyScopeGlobal) ||
                    (is_feed && scope == kAudioObjectPropertyScopeOutput) ||
                    (!is_feed && scope == kAudioObjectPropertyScopeInput);
                *outDataSize = has_stream ? (UInt32)sizeof(AudioObjectID) : 0u;
                return kAudioHardwareNoError;
            }
            case kAudioObjectPropertyControlList:
                *outDataSize = 0u;
                return kAudioHardwareNoError;
            case kAudioDevicePropertyNominalSampleRate:
                *outDataSize = sizeof(Float64);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyAvailableNominalSampleRates:
                *outDataSize = sizeof(AudioValueRange);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyPreferredChannelsForStereo:
                *outDataSize = 2u * (UInt32)sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyPreferredChannelLayout:
                *outDataSize = (UInt32)offsetof(AudioChannelLayout, mChannelDescriptions[1]);
                return kAudioHardwareNoError;
            default:
                return kAudioHardwareUnknownPropertyError;
        }
    }

    if (inObjectID == AH_OBJ_FEED_STREAM || inObjectID == AH_OBJ_MIC_STREAM) {
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
            case kAudioObjectPropertyClass:
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwner:
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyIsActive:
            case kAudioStreamPropertyDirection:
            case kAudioStreamPropertyTerminalType:
            case kAudioStreamPropertyStartingChannel:
            case kAudioStreamPropertyLatency:
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat:
                *outDataSize = sizeof(AudioStreamBasicDescription);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyAvailableVirtualFormats:
            case kAudioStreamPropertyAvailablePhysicalFormats:
                *outDataSize = sizeof(AudioStreamRangedDescription);
                return kAudioHardwareNoError;
            default:
                return kAudioHardwareUnknownPropertyError;
        }
    }

    return kAudioHardwareBadObjectError;
}

static OSStatus ah_get_property_data(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inObjectID,
    pid_t inClientProcessID,
    const AudioObjectPropertyAddress *inAddress,
    UInt32 inQualifierDataSize,
    const void *inQualifierData,
    UInt32 inDataSize,
    UInt32 *outDataSize,
    void *outData
) {
    (void)inDriver;
    (void)inClientProcessID;
    if (inAddress == NULL || outDataSize == NULL || (inDataSize > 0u && outData == NULL) ||
        !object_exists(inObjectID)) {
        return kAudioHardwareBadObjectError;
    }
    AudioObjectPropertySelector sel = inAddress->mSelector;
    AudioObjectPropertyScope scope = inAddress->mScope;

    if (inObjectID == AH_OBJ_PLUGIN) {
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
                if (inDataSize < sizeof(AudioClassID)) return kAudioHardwareBadPropertySizeError;
                *(AudioClassID *)outData = kAudioObjectClassID;
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyClass:
                if (inDataSize < sizeof(AudioClassID)) return kAudioHardwareBadPropertySizeError;
                *(AudioClassID *)outData = kAudioPlugInClassID;
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwner:
                if (inDataSize < sizeof(AudioObjectID)) return kAudioHardwareBadPropertySizeError;
                *(AudioObjectID *)outData = kAudioObjectUnknown;
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyManufacturer:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = CFSTR("Airhand");
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioPlugInPropertyResourceBundle:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = CFSTR("");
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case AH_PROP_DRIVER_VER:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = CFSTR(AH_DRIVER_VERSION_STR);
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyCustomPropertyInfoList: {
                if (inDataSize < sizeof(AudioServerPlugInCustomPropertyInfo)) {
                    return kAudioHardwareBadPropertySizeError;
                }
                AudioServerPlugInCustomPropertyInfo *info =
                    (AudioServerPlugInCustomPropertyInfo *)outData;
                info->mSelector = AH_PROP_DRIVER_VER;
                info->mPropertyDataType = kAudioServerPlugInCustomPropertyDataTypeCFString;
                info->mQualifierDataType = kAudioServerPlugInCustomPropertyDataTypeNone;
                *outDataSize = sizeof(AudioServerPlugInCustomPropertyInfo);
                return kAudioHardwareNoError;
            }
            case kAudioObjectPropertyOwnedObjects:
            case kAudioPlugInPropertyDeviceList: {
                uint32_t max_ids = inDataSize / (UInt32)sizeof(AudioObjectID);
                uint32_t ids[2] = {0, 0};
                uint32_t total = ah_core_get_device_list(&gCore, ids, 2u);
                uint32_t copy_n = (total < max_ids) ? total : max_ids;
                for (uint32_t i = 0; i < copy_n; ++i) {
                    ((AudioObjectID *)outData)[i] = (AudioObjectID)ids[i];
                }
                *outDataSize = copy_n * (UInt32)sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            }
            case kAudioPlugInPropertyTranslateUIDToDevice: {
                if (inDataSize < sizeof(AudioObjectID) ||
                    inQualifierDataSize < sizeof(CFStringRef) || inQualifierData == NULL) {
                    return kAudioHardwareBadPropertySizeError;
                }
                CFStringRef uid_cf = *(const CFStringRef *)inQualifierData;
                char uid_buf[128];
                uid_buf[0] = '\0';
                if (uid_cf != NULL) {
                    CFStringGetCString(uid_cf, uid_buf, (CFIndex)sizeof(uid_buf), kCFStringEncodingUTF8);
                }
                uint32_t resolved = ah_core_translate_uid(&gCore, uid_buf);
                *(AudioObjectID *)outData = (resolved != 0u) ? (AudioObjectID)resolved : kAudioObjectUnknown;
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            }
            default:
                return kAudioHardwareUnknownPropertyError;
        }
    }

    if (inObjectID == AH_OBJ_FEED_DEV || inObjectID == AH_OBJ_MIC_DEV) {
        bool is_feed = (inObjectID == AH_OBJ_FEED_DEV);
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
                if (inDataSize < sizeof(AudioClassID)) return kAudioHardwareBadPropertySizeError;
                *(AudioClassID *)outData = kAudioObjectClassID;
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyClass:
                if (inDataSize < sizeof(AudioClassID)) return kAudioHardwareBadPropertySizeError;
                *(AudioClassID *)outData = kAudioDeviceClassID;
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwner:
                if (inDataSize < sizeof(AudioObjectID)) return kAudioHardwareBadPropertySizeError;
                *(AudioObjectID *)outData = AH_OBJ_PLUGIN;
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyRelatedDevices:
                if (inDataSize < sizeof(AudioObjectID)) return kAudioHardwareBadPropertySizeError;
                *(AudioObjectID *)outData = inObjectID;
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyName:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = is_feed ? CFSTR("Airhand Mic Feed") : CFSTR("Airhand Microphone");
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyManufacturer:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = CFSTR("Airhand");
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyDeviceUID:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = is_feed ? CFSTR(AH_UID_FEED) : CFSTR(AH_UID_MIC);
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyModelUID:
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = is_feed
                    ? CFSTR("app.airhand.audio.feed.model")
                    : CFSTR("app.airhand.audio.mic.model");
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case AH_PROP_DRIVER_VER:
                if (!is_feed) return kAudioHardwareUnknownPropertyError;
                if (inDataSize < sizeof(CFStringRef)) return kAudioHardwareBadPropertySizeError;
                *(CFStringRef *)outData = CFSTR(AH_DRIVER_VERSION_STR);
                *outDataSize = sizeof(CFStringRef);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyCustomPropertyInfoList: {
                if (!is_feed) return kAudioHardwareUnknownPropertyError;
                if (inDataSize < sizeof(AudioServerPlugInCustomPropertyInfo)) {
                    return kAudioHardwareBadPropertySizeError;
                }
                AudioServerPlugInCustomPropertyInfo *info =
                    (AudioServerPlugInCustomPropertyInfo *)outData;
                info->mSelector = AH_PROP_DRIVER_VER;
                info->mPropertyDataType = kAudioServerPlugInCustomPropertyDataTypeCFString;
                info->mQualifierDataType = kAudioServerPlugInCustomPropertyDataTypeNone;
                *outDataSize = sizeof(AudioServerPlugInCustomPropertyInfo);
                return kAudioHardwareNoError;
            }
            case kAudioDevicePropertyTransportType:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                // Report USB transport on the user-facing Airhand Microphone (`AH_OBJ_MIC_DEV`) so
                // macOS Dictation / Siri / Voice Control (`DictationServices` SOAudioDeviceManager)
                // scores `app.airhand.audio.mic` at suitabilityScore = 151 (>= 100 "Automatic"
                // threshold) instead of blacklisting `kAudioDeviceTransportTypeVirtual` ('virt' ->
                // suitabilityScore = 1 <= 49). Keep hidden feed (`AH_OBJ_FEED_DEV`) as Virtual.
                *(UInt32 *)outData = is_feed
                    ? kAudioDeviceTransportTypeVirtual
                    : kAudioDeviceTransportTypeUSB;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyClockDomain:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 0u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyDeviceIsAlive:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = (is_feed || ah_core_is_mic_published(&gCore)) ? 1u : 0u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyDeviceIsRunning: {
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                pthread_mutex_lock(&gControlLock);
                UInt32 running = is_feed ? (gCore.active_feed_io_count > 0u ? 1u : 0u)
                                         : (gCore.active_mic_io_count > 0u ? 1u : 0u);
                pthread_mutex_unlock(&gControlLock);
                *(UInt32 *)outData = running;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            }
            case kAudioDevicePropertyDeviceCanBeDefaultDevice: {
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                // Only Airhand Microphone in Input scope can become the system default input device.
                UInt32 can_def = (!is_feed && scope == kAudioObjectPropertyScopeInput) ? 1u : 0u;
                *(UInt32 *)outData = can_def;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            }
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
                // System alert device is output-only per AudioHardwareBase.h.
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 0u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyIsHidden:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = is_feed ? 1u : 0u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyLatency:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 0u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertySafetyOffset:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = AH_SAFETY_OFFSET;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyZeroTimeStampPeriod:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = AH_RING_PERIOD_FRAMES;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyClockIsStable:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 1u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwnedObjects:
            case kAudioDevicePropertyStreams: {
                bool has_stream =
                    (scope == kAudioObjectPropertyScopeGlobal) ||
                    (is_feed && scope == kAudioObjectPropertyScopeOutput) ||
                    (!is_feed && scope == kAudioObjectPropertyScopeInput);
                if (!has_stream) {
                    *outDataSize = 0u;
                    return kAudioHardwareNoError;
                }
                if (inDataSize < sizeof(AudioObjectID)) return kAudioHardwareBadPropertySizeError;
                *(AudioObjectID *)outData = is_feed ? AH_OBJ_FEED_STREAM : AH_OBJ_MIC_STREAM;
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            }
            case kAudioObjectPropertyControlList:
                *outDataSize = 0u;
                return kAudioHardwareNoError;
            case kAudioDevicePropertyNominalSampleRate:
                if (inDataSize < sizeof(Float64)) return kAudioHardwareBadPropertySizeError;
                *(Float64 *)outData = (Float64)AH_AUDIO_SAMPLE_RATE;
                *outDataSize = sizeof(Float64);
                return kAudioHardwareNoError;
            case kAudioDevicePropertyAvailableNominalSampleRates: {
                if (inDataSize < sizeof(AudioValueRange)) return kAudioHardwareBadPropertySizeError;
                AudioValueRange *r = (AudioValueRange *)outData;
                r->mMinimum = (Float64)AH_AUDIO_SAMPLE_RATE;
                r->mMaximum = (Float64)AH_AUDIO_SAMPLE_RATE;
                *outDataSize = sizeof(AudioValueRange);
                return kAudioHardwareNoError;
            }
            case kAudioDevicePropertyPreferredChannelsForStereo: {
                if (inDataSize < 2u * sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                UInt32 *ch = (UInt32 *)outData;
                ch[0] = 1u;
                ch[1] = 1u;
                *outDataSize = 2u * sizeof(UInt32);
                return kAudioHardwareNoError;
            }
            case kAudioDevicePropertyPreferredChannelLayout: {
                UInt32 needed = (UInt32)offsetof(AudioChannelLayout, mChannelDescriptions[1]);
                if (inDataSize < needed) return kAudioHardwareBadPropertySizeError;
                AudioChannelLayout *layout = (AudioChannelLayout *)outData;
                memset(layout, 0, needed);
                layout->mChannelLayoutTag = kAudioChannelLayoutTag_Mono;
                *outDataSize = needed;
                return kAudioHardwareNoError;
            }
            default:
                return kAudioHardwareUnknownPropertyError;
        }
    }

    if (inObjectID == AH_OBJ_FEED_STREAM || inObjectID == AH_OBJ_MIC_STREAM) {
        bool is_feed = (inObjectID == AH_OBJ_FEED_STREAM);
        switch (sel) {
            case kAudioObjectPropertyBaseClass:
                if (inDataSize < sizeof(AudioClassID)) return kAudioHardwareBadPropertySizeError;
                *(AudioClassID *)outData = kAudioObjectClassID;
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyClass:
                if (inDataSize < sizeof(AudioClassID)) return kAudioHardwareBadPropertySizeError;
                *(AudioClassID *)outData = kAudioStreamClassID;
                *outDataSize = sizeof(AudioClassID);
                return kAudioHardwareNoError;
            case kAudioObjectPropertyOwner:
                if (inDataSize < sizeof(AudioObjectID)) return kAudioHardwareBadPropertySizeError;
                *(AudioObjectID *)outData = is_feed ? AH_OBJ_FEED_DEV : AH_OBJ_MIC_DEV;
                *outDataSize = sizeof(AudioObjectID);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyIsActive:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 1u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyDirection:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = is_feed ? 0u : 1u; // 0 = output, 1 = input
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyTerminalType:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = is_feed ? kAudioStreamTerminalTypeSpeaker : kAudioStreamTerminalTypeMicrophone;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyStartingChannel:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 1u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyLatency:
                if (inDataSize < sizeof(UInt32)) return kAudioHardwareBadPropertySizeError;
                *(UInt32 *)outData = 0u;
                *outDataSize = sizeof(UInt32);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyVirtualFormat:
            case kAudioStreamPropertyPhysicalFormat:
                if (inDataSize < sizeof(AudioStreamBasicDescription)) return kAudioHardwareBadPropertySizeError;
                *(AudioStreamBasicDescription *)outData = make_pcm_format();
                *outDataSize = sizeof(AudioStreamBasicDescription);
                return kAudioHardwareNoError;
            case kAudioStreamPropertyAvailableVirtualFormats:
            case kAudioStreamPropertyAvailablePhysicalFormats:
                if (inDataSize < sizeof(AudioStreamRangedDescription)) return kAudioHardwareBadPropertySizeError;
                *(AudioStreamRangedDescription *)outData = make_ranged_pcm_format();
                *outDataSize = sizeof(AudioStreamRangedDescription);
                return kAudioHardwareNoError;
            default:
                return kAudioHardwareUnknownPropertyError;
        }
    }

    return kAudioHardwareBadObjectError;
}

static OSStatus ah_set_property_data(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inObjectID,
    pid_t inClientProcessID,
    const AudioObjectPropertyAddress *inAddress,
    UInt32 inQualifierDataSize,
    const void *inQualifierData,
    UInt32 inDataSize,
    const void *inData
) {
    (void)inDriver;
    (void)inObjectID;
    (void)inClientProcessID;
    (void)inAddress;
    (void)inQualifierDataSize;
    (void)inQualifierData;
    (void)inDataSize;
    (void)inData;
    return kAudioHardwareUnsupportedOperationError;
}

// ───────────────────────────── Real-Time IO ─────────────────────────────

static OSStatus ah_start_io(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt32 inClientID
) {
    (void)inDriver;
    uint64_t now = mach_absolute_time();
    if (inDeviceObjectID == AH_OBJ_FEED_DEV) {
        bool changed = false;
        pthread_mutex_lock(&gControlLock);
        uint32_t effective_id = (inClientID != kAudioServerPlugInHostClientID)
            ? inClientID
            : ah_core_resolve_engine_feed_client(&gCore);
        AHCoreStatus st = ah_core_start_feed_io(&gCore, effective_id, now, &changed);
        pthread_mutex_unlock(&gControlLock);
        if (st != AH_OK) {
            return kAudioHardwareIllegalOperationError;
        }
        if (changed) {
            notify_device_running_changed_async(AH_OBJ_FEED_DEV);
            notify_device_list_changed_async();
        }
        return kAudioHardwareNoError;
    }
    if (inDeviceObjectID == AH_OBJ_MIC_DEV) {
        pthread_mutex_lock(&gControlLock);
        bool was_idle = (gCore.active_mic_io_count == 0u);
        AHCoreStatus st = ah_core_start_mic_io(&gCore, now);
        pthread_mutex_unlock(&gControlLock);
        if (st != AH_OK) {
            return kAudioHardwareNotRunningError;
        }
        if (was_idle) {
            notify_device_running_changed_async(AH_OBJ_MIC_DEV);
        }
        return kAudioHardwareNoError;
    }
    return kAudioHardwareBadObjectError;
}

static OSStatus ah_stop_io(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt32 inClientID
) {
    (void)inDriver;
    if (inDeviceObjectID == AH_OBJ_FEED_DEV) {
        bool changed = false;
        pthread_mutex_lock(&gControlLock);
        uint32_t effective_id = (inClientID != kAudioServerPlugInHostClientID)
            ? inClientID
            : atomic_load_explicit(&gCore.active_feed_client_id, memory_order_acquire);
        ah_core_stop_feed_io(&gCore, effective_id, &changed);
        pthread_mutex_unlock(&gControlLock);
        if (changed) {
            notify_device_running_changed_async(AH_OBJ_FEED_DEV);
            notify_device_list_changed_async();
        }
        return kAudioHardwareNoError;
    }
    if (inDeviceObjectID == AH_OBJ_MIC_DEV) {
        pthread_mutex_lock(&gControlLock);
        bool was_running = (gCore.active_mic_io_count > 0u);
        ah_core_stop_mic_io(&gCore);
        bool now_idle = (gCore.active_mic_io_count == 0u);
        pthread_mutex_unlock(&gControlLock);
        if (was_running && now_idle) {
            notify_device_running_changed_async(AH_OBJ_MIC_DEV);
        }
        return kAudioHardwareNoError;
    }
    return kAudioHardwareBadObjectError;
}

static OSStatus ah_get_zero_timestamp(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt32 inClientID,
    Float64 *outSampleTime,
    UInt64 *outHostTime,
    UInt64 *outSeed
) {
    (void)inDriver;
    (void)inClientID;
    if (outSampleTime == NULL || outHostTime == NULL || outSeed == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    if (inDeviceObjectID != AH_OBJ_FEED_DEV && inDeviceObjectID != AH_OBJ_MIC_DEV) {
        return kAudioHardwareBadObjectError;
    }
    uint64_t now = mach_absolute_time();
    double sample_time = 0.0;
    uint64_t host_time = 0u;
    uint64_t seed = 1u;
    if (!ah_core_get_zero_timestamp(
            &gCore,
            now,
            gHostTicksPerFrame,
            AH_RING_PERIOD_FRAMES,
            &sample_time,
            &host_time,
            &seed)) {
        return kAudioHardwareNotRunningError;
    }
    *outSampleTime = sample_time;
    *outHostTime = host_time;
    *outSeed = seed;
    return kAudioHardwareNoError;
}

static OSStatus ah_will_do_io_operation(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt32 inClientID,
    UInt32 inOperationID,
    Boolean *outWillDo,
    Boolean *outWillDoInPlace
) {
    (void)inDriver;
    (void)inClientID;
    if (outWillDo == NULL || outWillDoInPlace == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    bool will_do = false;
    if (inDeviceObjectID == AH_OBJ_FEED_DEV && inOperationID == kAudioServerPlugInIOOperationWriteMix) {
        will_do = true;
    } else if (inDeviceObjectID == AH_OBJ_MIC_DEV && inOperationID == kAudioServerPlugInIOOperationReadInput) {
        will_do = true;
    }
    *outWillDo = will_do;
    *outWillDoInPlace = true;
    return kAudioHardwareNoError;
}

static OSStatus ah_begin_io_operation(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt32 inClientID,
    UInt32 inOperationID,
    UInt32 inIOBufferFrameSize,
    const AudioServerPlugInIOCycleInfo *inIOCycleInfo
) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inClientID;
    (void)inOperationID;
    (void)inIOBufferFrameSize;
    (void)inIOCycleInfo;
    return kAudioHardwareNoError;
}

static OSStatus ah_do_io_operation(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    AudioObjectID inStreamObjectID,
    UInt32 inClientID,
    UInt32 inOperationID,
    UInt32 inIOBufferFrameSize,
    const AudioServerPlugInIOCycleInfo *inIOCycleInfo,
    void *ioMainBuffer,
    void *ioSecondaryBuffer
) {
    (void)inDriver;
    (void)inStreamObjectID;
    (void)inIOCycleInfo;
    (void)ioSecondaryBuffer;

    if (ioMainBuffer == NULL || inIOBufferFrameSize == 0u) {
        return kAudioHardwareNoError;
    }
    uint64_t now = mach_absolute_time();
    if (inDeviceObjectID == AH_OBJ_FEED_DEV && inOperationID == kAudioServerPlugInIOOperationWriteMix) {
        uint32_t effective_id = (inClientID != kAudioServerPlugInHostClientID)
            ? inClientID
            : atomic_load_explicit(&gCore.active_feed_client_id, memory_order_acquire);
        ah_core_write_mix(&gCore, effective_id, (const float *)ioMainBuffer, inIOBufferFrameSize, now);
    } else if (inDeviceObjectID == AH_OBJ_MIC_DEV && inOperationID == kAudioServerPlugInIOOperationReadInput) {
        ah_core_read_input(&gCore, (float *)ioMainBuffer, inIOBufferFrameSize, now, gMaxStaleHostTicks);
    }
    return kAudioHardwareNoError;
}

static OSStatus ah_end_io_operation(
    AudioServerPlugInDriverRef inDriver,
    AudioObjectID inDeviceObjectID,
    UInt32 inClientID,
    UInt32 inOperationID,
    UInt32 inIOBufferFrameSize,
    const AudioServerPlugInIOCycleInfo *inIOCycleInfo
) {
    (void)inDriver;
    (void)inDeviceObjectID;
    (void)inClientID;
    (void)inOperationID;
    (void)inIOBufferFrameSize;
    (void)inIOCycleInfo;
    return kAudioHardwareNoError;
}

// ───────────────────────────── PlugIn Factory ─────────────────────────────

static AudioServerPlugInDriverInterface gDriverInterface = {
    NULL,
    ah_query_interface,
    ah_add_ref,
    ah_release,
    ah_initialize,
    ah_create_device,
    ah_destroy_device,
    ah_add_device_client,
    ah_remove_device_client,
    ah_perform_device_configuration_change,
    ah_abort_device_configuration_change,
    ah_has_property,
    ah_is_property_settable,
    ah_get_property_data_size,
    ah_get_property_data,
    ah_set_property_data,
    ah_start_io,
    ah_stop_io,
    ah_get_zero_timestamp,
    ah_will_do_io_operation,
    ah_begin_io_operation,
    ah_do_io_operation,
    ah_end_io_operation,
};

static AudioServerPlugInDriverInterface *gDriverInterfacePtr = &gDriverInterface;

__attribute__((visibility("default")))
void *AirhandAudio_Create(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID) {
    (void)inAllocator;
    if (inRequestedTypeUUID == NULL || !CFEqual(inRequestedTypeUUID, kAudioServerPlugInTypeUUID)) {
        return NULL;
    }
    atomic_fetch_add_explicit(&gRefCount, 1u, memory_order_relaxed);
    return &gDriverInterfacePtr;
}
