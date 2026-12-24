#include "AirhandAudioCore.h"

#include <string.h>

static bool is_authorized_bundle(const char *bundle_id, bool allow_unbundled_for_test) {
    if (bundle_id != NULL && strcmp(bundle_id, AH_ALLOWED_BUNDLE_ID) == 0) {
        return true;
    }
    if (allow_unbundled_for_test && (bundle_id == NULL || bundle_id[0] == '\0')) {
        return true;
    }
    return false;
}

static AHFeedClient *find_feed_client(AHCoreState *core, uint32_t client_id) {
    for (uint32_t i = 0; i < AH_MAX_CLIENTS; ++i) {
        if (atomic_load_explicit(&core->feed_clients[i].used, memory_order_acquire) &&
            atomic_load_explicit(&core->feed_clients[i].client_id, memory_order_relaxed) == client_id) {
            return &core->feed_clients[i];
        }
    }
    return NULL;
}

static bool is_same_authorized_feed_pid(
    const AHCoreState *core,
    uint32_t active_id,
    uint32_t client_id
) {
    if (active_id == 0u || client_id == 0u) {
        return false;
    }
    int32_t active_pid = 0;
    int32_t caller_pid = 0;
    bool found_active = false;
    bool found_caller = false;
    for (uint32_t i = 0; i < AH_MAX_CLIENTS; ++i) {
        const AHFeedClient *entry = &core->feed_clients[i];
        if (!atomic_load_explicit(&entry->used, memory_order_acquire) ||
            !atomic_load_explicit(&entry->authorized, memory_order_acquire)) {
            continue;
        }
        uint32_t cid = atomic_load_explicit(&entry->client_id, memory_order_acquire);
        int32_t pid = atomic_load_explicit(&entry->pid, memory_order_acquire);
        // Re-check liveness & authorization after reading cid/pid so concurrent removal
        // on the control plane cannot pair stale fields across slot reuse.
        if (!atomic_load_explicit(&entry->used, memory_order_acquire) ||
            !atomic_load_explicit(&entry->authorized, memory_order_acquire) ||
            atomic_load_explicit(&entry->client_id, memory_order_relaxed) != cid) {
            continue;
        }
        if (cid == active_id) {
            active_pid = pid;
            found_active = true;
        }
        if (cid == client_id) {
            caller_pid = pid;
            found_caller = true;
        }
    }
    return found_active && found_caller && active_pid != 0 && caller_pid == active_pid;
}

static void clock_start_if_idle(AHCoreState *core, uint64_t now_host_time) {
    if (!atomic_load_explicit(&core->clock_running, memory_order_relaxed)) {
        uint64_t seq = atomic_load_explicit(&core->clock_seq, memory_order_relaxed);
        atomic_store_explicit(&core->clock_seq, seq + 1u, memory_order_release);
        atomic_store_explicit(&core->anchor_host_time, now_host_time, memory_order_relaxed);
        uint64_t next_seed = atomic_load_explicit(&core->clock_seed, memory_order_relaxed) + 1u;
        atomic_store_explicit(&core->clock_seed, next_seed, memory_order_relaxed);
        atomic_store_explicit(&core->clock_running, true, memory_order_relaxed);
        atomic_store_explicit(&core->clock_seq, seq + 2u, memory_order_release);
    }
}

static void clock_stop_if_idle(AHCoreState *core) {
    if (core->active_feed_io_count == 0 && core->active_mic_io_count == 0) {
        uint64_t seq = atomic_load_explicit(&core->clock_seq, memory_order_relaxed);
        atomic_store_explicit(&core->clock_seq, seq + 1u, memory_order_release);
        atomic_store_explicit(&core->clock_running, false, memory_order_relaxed);
        atomic_store_explicit(&core->clock_seq, seq + 2u, memory_order_release);
    }
}

void ah_core_init(AHCoreState *core) {
    memset(core, 0, sizeof(*core));
    core->next_gen = 1;
    atomic_store_explicit(&core->clock_seq, 0u, memory_order_relaxed);
    atomic_store_explicit(&core->anchor_host_time, 0u, memory_order_relaxed);
    atomic_store_explicit(&core->clock_seed, 1u, memory_order_relaxed);
    atomic_store_explicit(&core->clock_running, false, memory_order_relaxed);
    atomic_store_explicit(&core->active_feed_client_id, 0, memory_order_relaxed);
    atomic_store_explicit(&core->active_slot_idx, 0, memory_order_relaxed);
    atomic_store_explicit(&core->active_gen, 0, memory_order_relaxed);
    atomic_store_explicit(&core->mic_published, false, memory_order_relaxed);
    for (uint32_t i = 0; i < AH_RING_SLOTS; ++i) {
        atomic_store_explicit(&core->slots[i].gen, 0, memory_order_relaxed);
        atomic_store_explicit(&core->slots[i].in_flight_readers, 0, memory_order_relaxed);
        atomic_store_explicit(&core->slots[i].write_pos, 0, memory_order_relaxed);
        atomic_store_explicit(&core->slots[i].read_pos, 0, memory_order_relaxed);
        memset(core->slots[i].frame_ts, 0, sizeof(core->slots[i].frame_ts));
    }
}

bool ah_core_can_attach_feed_pid(const AHCoreState *core, int32_t pid) {
    if (core->active_feed_io_count == 0u) {
        return true;
    }
    uint32_t active_id = atomic_load_explicit(&core->active_feed_client_id, memory_order_acquire);
    if (active_id == 0u) {
        return true;
    }
    for (uint32_t i = 0; i < AH_MAX_CLIENTS; ++i) {
        if (atomic_load_explicit(&core->feed_clients[i].used, memory_order_acquire) &&
            atomic_load_explicit(&core->feed_clients[i].client_id, memory_order_relaxed) == active_id) {
            return atomic_load_explicit(&core->feed_clients[i].pid, memory_order_relaxed) == pid;
        }
    }
    return true;
}

AHCoreStatus ah_core_add_feed_client(
    AHCoreState *core,
    uint32_t client_id,
    int32_t pid,
    const char *bundle_id,
    bool allow_unbundled_for_test
) {
    bool is_auth = is_authorized_bundle(bundle_id, allow_unbundled_for_test);
    AHFeedClient *existing = find_feed_client(core, client_id);
    if (existing != NULL) {
        atomic_store_explicit(&existing->authorized, false, memory_order_release);
        atomic_store_explicit(&existing->pid, pid, memory_order_release);
        atomic_store_explicit(&existing->authorized, is_auth, memory_order_release);
        return AH_OK;
    }
    for (uint32_t i = 0; i < AH_MAX_CLIENTS; ++i) {
        if (!atomic_load_explicit(&core->feed_clients[i].used, memory_order_acquire)) {
            atomic_store_explicit(&core->feed_clients[i].client_id, client_id, memory_order_relaxed);
            atomic_store_explicit(&core->feed_clients[i].pid, pid, memory_order_relaxed);
            atomic_store_explicit(&core->feed_clients[i].authorized, is_auth, memory_order_release);
            core->feed_clients[i].feed_io_active = false;
            core->feed_clients[i].feed_io_count = 0;
            atomic_store_explicit(&core->feed_clients[i].used, true, memory_order_release);
            return AH_OK;
        }
    }
    return AH_ERR_FULL;
}

void ah_core_remove_feed_client(
    AHCoreState *core,
    uint32_t client_id,
    bool *device_list_changed
) {
    if (device_list_changed != NULL) {
        *device_list_changed = false;
    }
    AHFeedClient *client = find_feed_client(core, client_id);
    if (client == NULL) {
        return;
    }
    uint32_t active_id = atomic_load_explicit(&core->active_feed_client_id, memory_order_acquire);
    if (client->feed_io_active && active_id == client_id) {
        if (core->active_feed_io_count > client->feed_io_count) {
            core->active_feed_io_count -= client->feed_io_count;
        } else {
            core->active_feed_io_count = 0;
        }
        if (core->active_feed_io_count == 0) {
            atomic_store_explicit(&core->mic_published, false, memory_order_release);
            atomic_store_explicit(&core->active_feed_client_id, 0, memory_order_release);
            clock_stop_if_idle(core);
            if (device_list_changed != NULL) {
                *device_list_changed = true;
            }
        }
    }
    atomic_store_explicit(&client->used, false, memory_order_release);
    atomic_store_explicit(&client->authorized, false, memory_order_release);
    atomic_store_explicit(&client->client_id, 0u, memory_order_relaxed);
    atomic_store_explicit(&client->pid, 0, memory_order_relaxed);
    client->feed_io_active = false;
    client->feed_io_count = 0u;
}

AHCoreStatus ah_core_start_feed_io(
    AHCoreState *core,
    uint32_t client_id,
    uint64_t now_host_time,
    bool *device_list_changed
) {
    if (device_list_changed != NULL) {
        *device_list_changed = false;
    }
    AHFeedClient *client = find_feed_client(core, client_id);
    if (client == NULL || !atomic_load_explicit(&client->authorized, memory_order_acquire)) {
        return AH_ERR_UNAUTHORIZED;
    }

    uint32_t cur_owner = atomic_load_explicit(&core->active_feed_client_id, memory_order_acquire);
    if (cur_owner != 0 && cur_owner != client_id) {
        return AH_ERR_BUSY;
    }

    if (core->active_feed_io_count == 0) {
        // Select a generation-isolated ring slot with zero active readers so rapid StopIO -> StartIO
        // can never race with an in-flight ReadInput on an older slot.
        uint64_t gen = core->next_gen++;
        uint32_t chosen = UINT32_MAX;
        for (uint32_t offset = 0; offset < AH_RING_SLOTS; ++offset) {
            uint32_t idx = (uint32_t)((gen + offset) % AH_RING_SLOTS);
            if (atomic_load_explicit(&core->slots[idx].in_flight_readers, memory_order_acquire) == 0) {
                chosen = idx;
                break;
            }
        }
        if (chosen == UINT32_MAX) {
            return AH_ERR_NO_FREE_SLOT;
        }

        AHRingSlot *slot = &core->slots[chosen];
        atomic_store_explicit(&slot->write_pos, 0, memory_order_relaxed);
        atomic_store_explicit(&slot->read_pos, 0, memory_order_relaxed);
        // Zero chunk timestamps and sample storage only while in_flight_readers == 0 and before publishing gen.
        memset(slot->frame_ts, 0, sizeof(slot->frame_ts));
        memset(slot->samples, 0, sizeof(slot->samples));
        atomic_store_explicit(&slot->gen, gen, memory_order_release);

        atomic_store_explicit(&core->active_slot_idx, chosen, memory_order_release);
        atomic_store_explicit(&core->active_gen, gen, memory_order_release);
        atomic_store_explicit(&core->active_feed_client_id, client_id, memory_order_release);
        clock_start_if_idle(core, now_host_time);
        atomic_store_explicit(&core->mic_published, true, memory_order_release);

        if (device_list_changed != NULL) {
            *device_list_changed = true;
        }
    }

    core->active_feed_io_count += 1;
    client->feed_io_active = true;
    client->feed_io_count += 1;
    return AH_OK;
}

void ah_core_stop_feed_io(
    AHCoreState *core,
    uint32_t client_id,
    bool *device_list_changed
) {
    if (device_list_changed != NULL) {
        *device_list_changed = false;
    }
    uint32_t cur_owner = atomic_load_explicit(&core->active_feed_client_id, memory_order_acquire);
    if (cur_owner == 0 || cur_owner != client_id) {
        return;
    }
    AHFeedClient *client = find_feed_client(core, client_id);
    if (client != NULL && client->feed_io_count > 0) {
        client->feed_io_count -= 1;
        if (client->feed_io_count == 0) {
            client->feed_io_active = false;
        }
    }
    if (core->active_feed_io_count > 0) {
        core->active_feed_io_count -= 1;
    }
    if (core->active_feed_io_count == 0) {
        atomic_store_explicit(&core->mic_published, false, memory_order_release);
        atomic_store_explicit(&core->active_feed_client_id, 0, memory_order_release);
        clock_stop_if_idle(core);
        if (device_list_changed != NULL) {
            *device_list_changed = true;
        }
    }
}

uint32_t ah_core_resolve_engine_feed_client(const AHCoreState *core) {
    uint32_t active_id = atomic_load_explicit(&core->active_feed_client_id, memory_order_acquire);
    if (active_id != 0u) {
        for (uint32_t i = 0; i < AH_MAX_CLIENTS; ++i) {
            if (atomic_load_explicit(&core->feed_clients[i].used, memory_order_acquire) &&
                atomic_load_explicit(&core->feed_clients[i].client_id, memory_order_relaxed) == active_id &&
                atomic_load_explicit(&core->feed_clients[i].authorized, memory_order_acquire)) {
                return active_id;
            }
        }
    }
    for (uint32_t i = 0; i < AH_MAX_CLIENTS; ++i) {
        if (atomic_load_explicit(&core->feed_clients[i].used, memory_order_acquire) &&
            atomic_load_explicit(&core->feed_clients[i].authorized, memory_order_acquire)) {
            uint32_t cid = atomic_load_explicit(&core->feed_clients[i].client_id, memory_order_relaxed);
            if (cid != 0u) {
                return cid;
            }
        }
    }
    return 0u;
}

AHCoreStatus ah_core_start_mic_io(AHCoreState *core, uint64_t now_host_time) {
    if (!atomic_load_explicit(&core->mic_published, memory_order_acquire)) {
        return AH_ERR_NOT_FOUND;
    }
    clock_start_if_idle(core, now_host_time);
    core->active_mic_io_count += 1;
    return AH_OK;
}

void ah_core_stop_mic_io(AHCoreState *core) {
    if (core->active_mic_io_count > 0) {
        core->active_mic_io_count -= 1;
    }
    clock_stop_if_idle(core);
}

uint32_t ah_core_get_device_list(const AHCoreState *core, uint32_t *out_ids, uint32_t max_ids) {
    bool pub = atomic_load_explicit(&core->mic_published, memory_order_acquire);
    uint32_t count = pub ? 2u : 1u;
    if (out_ids != NULL) {
        if (max_ids >= 1u) {
            out_ids[0] = AH_OBJ_FEED_DEV;
        }
        if (pub && max_ids >= 2u) {
            out_ids[1] = AH_OBJ_MIC_DEV;
        }
    }
    return count;
}

uint32_t ah_core_translate_uid(const AHCoreState *core, const char *uid) {
    if (uid == NULL) {
        return 0u;
    }
    if (strcmp(uid, AH_UID_FEED) == 0) {
        return AH_OBJ_FEED_DEV;
    }
    if (strcmp(uid, AH_UID_MIC) == 0 &&
        atomic_load_explicit(&core->mic_published, memory_order_acquire)) {
        return AH_OBJ_MIC_DEV;
    }
    return 0u;
}

bool ah_core_is_mic_published(const AHCoreState *core) {
    return atomic_load_explicit(&core->mic_published, memory_order_acquire);
}

bool ah_core_get_zero_timestamp(
    const AHCoreState *core,
    uint64_t now_host_time,
    double host_ticks_per_frame,
    uint32_t ring_period_frames,
    double *out_sample_time,
    uint64_t *out_host_time,
    uint64_t *out_seed
) {
    if (host_ticks_per_frame <= 0.0 || ring_period_frames == 0u) {
        return false;
    }
    // Bounded lock-free seqlock snapshot (at most 4 retries, never spins unbounded on RT thread).
    bool running = false;
    uint64_t anchor = 0u;
    uint64_t seed = 1u;
    bool consistent = false;
    for (int attempt = 0; attempt < 4; ++attempt) {
        uint64_t s1 = atomic_load_explicit(&core->clock_seq, memory_order_acquire);
        if ((s1 & 1u) != 0u) {
            continue;
        }
        running = atomic_load_explicit(&core->clock_running, memory_order_relaxed);
        anchor = atomic_load_explicit(&core->anchor_host_time, memory_order_relaxed);
        seed = atomic_load_explicit(&core->clock_seed, memory_order_relaxed);
        atomic_thread_fence(memory_order_acquire);
        uint64_t s2 = atomic_load_explicit(&core->clock_seq, memory_order_relaxed);
        if (s1 == s2) {
            consistent = true;
            break;
        }
    }
    if (!consistent || !running) {
        return false;
    }
    double ticks_per_cycle = host_ticks_per_frame * (double)ring_period_frames;
    uint64_t elapsed = (now_host_time >= anchor) ? (now_host_time - anchor) : 0u;
    uint64_t cycle = (uint64_t)((double)elapsed / ticks_per_cycle);
    *out_sample_time = (double)(cycle * (uint64_t)ring_period_frames);
    *out_host_time = anchor + (uint64_t)((double)cycle * ticks_per_cycle);
    *out_seed = seed;
    return true;
}

void ah_core_write_mix(
    AHCoreState *core,
    uint32_t client_id,
    const float *in_samples,
    uint32_t frames,
    uint64_t now_host_time
) {
    if (in_samples == NULL || frames == 0u) {
        return;
    }
    if (!atomic_load_explicit(&core->mic_published, memory_order_acquire)) {
        return;
    }
    uint32_t active_id = atomic_load_explicit(&core->active_feed_client_id, memory_order_acquire);
    if (active_id == 0u) {
        return;
    }
    if (client_id != active_id && !is_same_authorized_feed_pid(core, active_id, client_id)) {
        return;
    }
    uint32_t idx = atomic_load_explicit(&core->active_slot_idx, memory_order_acquire);
    uint64_t gen = atomic_load_explicit(&core->active_gen, memory_order_acquire);
    if (idx >= AH_RING_SLOTS) {
        return;
    }
    AHRingSlot *slot = &core->slots[idx];
    if (atomic_load_explicit(&slot->gen, memory_order_acquire) != gen) {
        return;
    }

    uint64_t w = atomic_load_explicit(&slot->write_pos, memory_order_relaxed);
    uint64_t r = atomic_load_explicit(&slot->read_pos, memory_order_acquire);
    uint64_t used = (w >= r) ? (w - r) : 0u;
    uint64_t free_space = (used < AH_RING_CAP) ? (AH_RING_CAP - used) : 0u;

    uint32_t to_write = frames;
    if ((uint64_t)to_write > free_space) {
        uint64_t dropped = (uint64_t)to_write - free_space;
        atomic_fetch_add_explicit(&core->total_dropped_frames, dropped, memory_order_relaxed);
        to_write = (uint32_t)free_space;
    }

    // Bounded write of `to_write` frames; NEVER touches `read_pos` (strict SPSC) and writes
    // immutable per-frame timestamps only for frames actually published via `write_pos` release.
    for (uint32_t i = 0; i < to_write; ++i) {
        uint32_t pos = (uint32_t)((w + i) & AH_RING_MASK);
        slot->samples[pos] = in_samples[i];
        slot->frame_ts[pos] = now_host_time;
    }
    if (to_write > 0u) {
        atomic_store_explicit(&slot->write_pos, w + to_write, memory_order_release);
        atomic_fetch_add_explicit(&core->total_written_frames, to_write, memory_order_relaxed);
    }
}

void ah_core_read_input_hooked(
    AHCoreState *core,
    float *out_samples,
    uint32_t frames,
    uint64_t now_host_time,
    uint64_t max_stale_host_ticks,
    AHReadHook on_before_pin,
    AHReadHook on_after_copy,
    void *hook_ctx
) {
    if (out_samples == NULL || frames == 0u) {
        return;
    }
    if (!atomic_load_explicit(&core->mic_published, memory_order_acquire)) {
        memset(out_samples, 0, frames * sizeof(float));
        return;
    }
    uint32_t idx = atomic_load_explicit(&core->active_slot_idx, memory_order_acquire);
    uint64_t gen = atomic_load_explicit(&core->active_gen, memory_order_acquire);
    if (idx >= AH_RING_SLOTS) {
        memset(out_samples, 0, frames * sizeof(float));
        return;
    }

    if (on_before_pin != NULL) {
        on_before_pin(hook_ctx);
    }

    AHRingSlot *slot = &core->slots[idx];
    atomic_fetch_add_explicit(&slot->in_flight_readers, 1u, memory_order_acq_rel);

    // Re-check BOTH core->active_gen AND slot->gen AND mic_published AFTER registering as an
    // in-flight reader so a rapid StopIO -> StartIO on another slot can never leak prior session audio.
    if (!atomic_load_explicit(&core->mic_published, memory_order_acquire) ||
        atomic_load_explicit(&core->active_gen, memory_order_acquire) != gen ||
        atomic_load_explicit(&slot->gen, memory_order_acquire) != gen) {
        memset(out_samples, 0, frames * sizeof(float));
        atomic_fetch_sub_explicit(&slot->in_flight_readers, 1u, memory_order_release);
        return;
    }

    uint64_t w = atomic_load_explicit(&slot->write_pos, memory_order_acquire);
    uint64_t r = atomic_load_explicit(&slot->read_pos, memory_order_relaxed);

    // Drop any expired buffered frames whose per-frame write timestamp exceeds max_stale_host_ticks.
    if (max_stale_host_ticks > 0u && w > r) {
        bool skipped_stale = false;
        while (r < w) {
            uint64_t ts = slot->frame_ts[r & AH_RING_MASK];
            if (ts != 0u && now_host_time > ts && (now_host_time - ts) > max_stale_host_ticks) {
                r++;
                skipped_stale = true;
            } else {
                break;
            }
        }
        if (skipped_stale) {
            atomic_fetch_add_explicit(&core->total_stale_resets, 1u, memory_order_relaxed);
        }
    }

    // Reader-side latency catch-up on fresh buffered audio: keeps latency bounded without ever
    // letting the writer mutate read_pos.
    uint64_t avail = (w >= r) ? (w - r) : 0u;
    if (avail > AH_MAX_LATENCY_FRAMES) {
        uint64_t target = (frames > AH_TARGET_CUSHION_FRAMES) ? frames : AH_TARGET_CUSHION_FRAMES;
        if (avail > target) {
            r = w - target;
            avail = target;
            atomic_fetch_add_explicit(&core->total_stale_resets, 1u, memory_order_relaxed);
        }
    }

    uint32_t to_read = (avail < (uint64_t)frames) ? (uint32_t)avail : frames;
    for (uint32_t i = 0; i < to_read; ++i) {
        out_samples[i] = slot->samples[(r + i) & AH_RING_MASK];
    }
    if (to_read < frames) {
        memset(out_samples + to_read, 0, (frames - to_read) * sizeof(float));
    }
    atomic_store_explicit(&slot->read_pos, r + to_read, memory_order_release);

    if (on_after_copy != NULL) {
        on_after_copy(hook_ctx);
    }

    // Final pre-delivery generation check: if session stopped or rotated mid-copy, deliver silence.
    if (!atomic_load_explicit(&core->mic_published, memory_order_acquire) ||
        atomic_load_explicit(&core->active_gen, memory_order_acquire) != gen) {
        memset(out_samples, 0, frames * sizeof(float));
    }
    atomic_fetch_sub_explicit(&slot->in_flight_readers, 1u, memory_order_release);
}

void ah_core_read_input(
    AHCoreState *core,
    float *out_samples,
    uint32_t frames,
    uint64_t now_host_time,
    uint64_t max_stale_host_ticks
) {
    ah_core_read_input_hooked(core, out_samples, frames, now_host_time, max_stale_host_ticks, NULL, NULL, NULL);
}
