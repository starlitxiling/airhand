#ifndef AIRHAND_AUDIO_CORE_H
#define AIRHAND_AUDIO_CORE_H

#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

// Fixed CoreAudio HAL object IDs inside AirhandAudio.driver.
#define AH_OBJ_PLUGIN      1u
#define AH_OBJ_FEED_DEV    2u
#define AH_OBJ_FEED_STREAM 3u
#define AH_OBJ_MIC_DEV     4u
#define AH_OBJ_MIC_STREAM  5u

// Fixed device UIDs.
#define AH_UID_FEED "app.airhand.audio.feed"
#define AH_UID_MIC  "app.airhand.audio.mic"

// Fixed PCM stream parameters (mono 48 kHz Float32).
#define AH_AUDIO_SAMPLE_RATE        48000u
#define AH_AUDIO_CHANNELS           1u
#define AH_AUDIO_BYTES_PER_FRAME    4u
#define AH_RING_SLOTS               4u
#define AH_RING_CAP                 8192u
#define AH_RING_MASK                (AH_RING_CAP - 1u)
#define AH_MAX_LATENCY_FRAMES       2400u  // 50 ms catch-up ceiling
#define AH_TARGET_CUSHION_FRAMES    960u   // 20 ms catch-up target
#define AH_MAX_CLIENTS              16u
#define AH_BUNDLE_ID_MAX            128u
#define AH_ALLOWED_BUNDLE_ID        "app.airhand.client"

// Status codes returned by control-plane operations.
typedef enum {
    AH_OK = 0,
    AH_ERR_UNAUTHORIZED = 1,
    AH_ERR_BUSY = 2,
    AH_ERR_FULL = 3,
    AH_ERR_NOT_FOUND = 4,
    AH_ERR_NO_FREE_SLOT = 5,
} AHCoreStatus;

typedef struct {
    _Atomic uint64_t gen;
    _Atomic uint32_t in_flight_readers;
    _Atomic uint64_t write_pos;
    _Atomic uint64_t read_pos;
    // Per-frame write timestamp: written before advancing `write_pos` (release) and never
    // mutated while visible to the reader, preventing both partial-bucket stale renewal and races.
    uint64_t frame_ts[AH_RING_CAP];
    float samples[AH_RING_CAP];
} AHRingSlot;

typedef struct {
    _Atomic bool used;
    _Atomic uint32_t client_id;
    _Atomic int32_t pid;
    _Atomic bool authorized;
    bool feed_io_active;
    uint32_t feed_io_count;
} AHFeedClient;

typedef struct {
    // Control-plane state (caller serializes control methods with a mutex).
    AHFeedClient feed_clients[AH_MAX_CLIENTS];
    uint32_t active_feed_io_count;
    uint32_t active_mic_io_count;
    uint64_t next_gen;

    // Shared clock anchor & seed across both devices (seqlock-protected for lock-free RT reads).
    _Atomic uint64_t clock_seq;
    _Atomic uint64_t anchor_host_time;
    _Atomic uint64_t clock_seed;
    _Atomic bool clock_running;

    // Atomic state read by real-time IO threads (lock-free, zero allocs).
    _Atomic uint32_t active_feed_client_id;
    _Atomic uint32_t active_slot_idx;
    _Atomic uint64_t active_gen;
    _Atomic bool mic_published;
    _Atomic uint64_t total_written_frames;
    _Atomic uint64_t total_dropped_frames;
    _Atomic uint64_t total_stale_resets;

    AHRingSlot slots[AH_RING_SLOTS];
} AHCoreState;

void ah_core_init(AHCoreState *core);

// Control-plane methods (caller must hold control mutex).
bool ah_core_can_attach_feed_pid(const AHCoreState *core, int32_t pid);

AHCoreStatus ah_core_add_feed_client(
    AHCoreState *core,
    uint32_t client_id,
    int32_t pid,
    const char *bundle_id,
    bool allow_unbundled_for_test
);

// Removes a feed client. Sets *device_list_changed = true if active mic was unpublished.
void ah_core_remove_feed_client(
    AHCoreState *core,
    uint32_t client_id,
    bool *device_list_changed
);

// Starts IO on Feed device. Sets *device_list_changed = true on 0 -> 1 publish transition.
AHCoreStatus ah_core_start_feed_io(
    AHCoreState *core,
    uint32_t client_id,
    uint64_t now_host_time,
    bool *device_list_changed
);

// Stops IO on Feed device. Sets *device_list_changed = true on 1 -> 0 unpublish transition.
void ah_core_stop_feed_io(
    AHCoreState *core,
    uint32_t client_id,
    bool *device_list_changed
);

// Resolves the effective authorized feed client ID when macOS HALS_IOEngine2 invokes
// device-level StartIO / StopIO / WriteMix with inClientID == 0. Returns 0 if none is authorized.
uint32_t ah_core_resolve_engine_feed_client(const AHCoreState *core);

// Starts / stops IO on Mic device (shared clock anchor without resetting active timeline).
AHCoreStatus ah_core_start_mic_io(AHCoreState *core, uint64_t now_host_time);
void ah_core_stop_mic_io(AHCoreState *core);

// Device list & UID lookup (consistent with mic_published).
uint32_t ah_core_get_device_list(const AHCoreState *core, uint32_t *out_ids, uint32_t max_ids);
uint32_t ah_core_translate_uid(const AHCoreState *core, const char *uid);
bool ah_core_is_mic_published(const AHCoreState *core);

// Shared zero-timestamp calculation (pure math, host_ticks_per_ring = ticks for ring_period_frames).
bool ah_core_get_zero_timestamp(
    const AHCoreState *core,
    uint64_t now_host_time,
    double host_ticks_per_frame,
    uint32_t ring_period_frames,
    double *out_sample_time,
    uint64_t *out_host_time,
    uint64_t *out_seed
);

// Real-time lock-free IO operations (NEVER lock, NEVER allocate, NEVER block).
void ah_core_write_mix(
    AHCoreState *core,
    uint32_t client_id,
    const float *in_samples,
    uint32_t frames,
    uint64_t now_host_time
);

typedef void (*AHReadHook)(void *ctx);

void ah_core_read_input(
    AHCoreState *core,
    float *out_samples,
    uint32_t frames,
    uint64_t now_host_time,
    uint64_t max_stale_host_ticks
);

// Same production ReadInput body with optional test-only synchronization hooks right before
// reader registration (`on_before_pin`) and right after sample copy (`on_after_copy`).
void ah_core_read_input_hooked(
    AHCoreState *core,
    float *out_samples,
    uint32_t frames,
    uint64_t now_host_time,
    uint64_t max_stale_host_ticks,
    AHReadHook on_before_pin,
    AHReadHook on_after_copy,
    void *hook_ctx
);

#ifdef __cplusplus
}
#endif

#endif // AIRHAND_AUDIO_CORE_H
