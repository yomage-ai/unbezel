/*
 * Shared Apple (macOS + iOS) low-latency AudioToolbox output queue (`48 kHz` stereo `i16`)
 * backed by a lock-free SPSC ring buffer with automatic 45 ms low-latency backlog trimming.
 *
 * Uses zero AppKit/UIKit APIs so the exact same translation unit compiles cleanly for
 * macOS (`arm64` / `x86_64`), iOS (`aarch64-apple-ios`), and iOS Simulator (`aarch64-apple-ios-sim`).
 */

#import <AudioToolbox/AudioToolbox.h>

#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define UNBEZEL_AUDIO_SAMPLE_RATE 48000
#define UNBEZEL_AUDIO_CHANNELS 2
#define UNBEZEL_AUDIO_QUEUE_BUFFERS 3
/* 5 ms per AudioQueue buffer = 240 stereo frames = 480 int16 samples = 960 bytes. */
#define UNBEZEL_AUDIO_BUF_SAMPLES (240 * UNBEZEL_AUDIO_CHANNELS)
#define UNBEZEL_AUDIO_BUF_BYTES (UNBEZEL_AUDIO_BUF_SAMPLES * sizeof(int16_t))
/* Power-of-two ring capacity (32768 samples ~= 341 ms); consumer trims excess above 45 ms. */
#define UNBEZEL_AUDIO_RING_CAP 32768u
#define UNBEZEL_AUDIO_RING_MASK (UNBEZEL_AUDIO_RING_CAP - 1u)
#define UNBEZEL_AUDIO_MAX_QUEUED ((size_t)(UNBEZEL_AUDIO_SAMPLE_RATE * UNBEZEL_AUDIO_CHANNELS * 45 / 1000))

typedef struct UnbezelAppleAudioOut {
    AudioQueueRef queue;
    AudioQueueBufferRef buffers[UNBEZEL_AUDIO_QUEUE_BUFFERS];
    _Atomic uint64_t write_pos;
    _Atomic uint64_t read_pos;
    _Atomic bool muted;
    _Atomic bool stopped;
    int16_t ring[UNBEZEL_AUDIO_RING_CAP];
} UnbezelAppleAudioOut;

static void unbezel_audio_out_callback(
    void *user_data,
    AudioQueueRef queue,
    AudioQueueBufferRef buffer
) {
    UnbezelAppleAudioOut *out = (UnbezelAppleAudioOut *)user_data;
    if (out == NULL || buffer == NULL) {
        return;
    }
    if (atomic_load_explicit(&out->stopped, memory_order_acquire)) {
        return;
    }

    size_t needed_samples = buffer->mAudioDataBytesCapacity / sizeof(int16_t);
    int16_t *dst = (int16_t *)buffer->mAudioData;
    bool is_muted = atomic_load_explicit(&out->muted, memory_order_acquire);

    uint64_t w = atomic_load_explicit(&out->write_pos, memory_order_acquire);
    uint64_t r = atomic_load_explicit(&out->read_pos, memory_order_relaxed);
    uint64_t avail_u64 = (w >= r) ? (w - r) : 0ULL;
    size_t avail = avail_u64 > (uint64_t)UNBEZEL_AUDIO_RING_CAP
        ? (size_t)UNBEZEL_AUDIO_RING_CAP
        : (size_t)avail_u64;

    /* Consumer-side 45 ms low-latency trim (race-free SPSC, strictly stereo-aligned). */
    if (avail > UNBEZEL_AUDIO_MAX_QUEUED) {
        size_t drop = (avail - UNBEZEL_AUDIO_MAX_QUEUED + 1u) & ~(size_t)1u;
        if (drop > avail) {
            drop = avail & ~(size_t)1u;
        }
        r += (uint64_t)drop;
        avail -= drop;
    }

    size_t to_read = avail < needed_samples ? avail : needed_samples;
    if (is_muted) {
        /* Drain queued samples while muted so unmuting resumes live audio without stale delay. */
        memset(dst, 0, needed_samples * sizeof(int16_t));
    } else {
        for (size_t i = 0; i < to_read; i++) {
            dst[i] = out->ring[(size_t)((r + (uint64_t)i) & (uint64_t)UNBEZEL_AUDIO_RING_MASK)];
        }
        if (to_read < needed_samples) {
            memset(dst + to_read, 0, (needed_samples - to_read) * sizeof(int16_t));
        }
    }
    atomic_store_explicit(&out->read_pos, r + (uint64_t)to_read, memory_order_release);

    buffer->mAudioDataByteSize = (UInt32)(needed_samples * sizeof(int16_t));
    (void)AudioQueueEnqueueBuffer(queue, buffer, 0, NULL);
}

int32_t unbezel_mac_audio_out_create(void **out_handle) {
    if (out_handle == NULL) {
        return -1;
    }
    *out_handle = NULL;

    UnbezelAppleAudioOut *ctx = (UnbezelAppleAudioOut *)calloc(1, sizeof(UnbezelAppleAudioOut));
    if (ctx == NULL) {
        return -2;
    }
    atomic_init(&ctx->write_pos, 0ULL);
    atomic_init(&ctx->read_pos, 0ULL);
    atomic_init(&ctx->muted, false);
    atomic_init(&ctx->stopped, false);

    AudioStreamBasicDescription fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.mSampleRate = (Float64)UNBEZEL_AUDIO_SAMPLE_RATE;
    fmt.mFormatID = kAudioFormatLinearPCM;
    fmt.mFormatFlags = kLinearPCMFormatFlagIsSignedInteger | kLinearPCMFormatFlagIsPacked;
    fmt.mFramesPerPacket = 1;
    fmt.mChannelsPerFrame = UNBEZEL_AUDIO_CHANNELS;
    fmt.mBitsPerChannel = 16;
    fmt.mBytesPerFrame = UNBEZEL_AUDIO_CHANNELS * sizeof(int16_t);
    fmt.mBytesPerPacket = fmt.mBytesPerFrame;

    OSStatus st = AudioQueueNewOutput(
        &fmt,
        unbezel_audio_out_callback,
        ctx,
        NULL,
        NULL,
        0,
        &ctx->queue
    );
    if (st != noErr || ctx->queue == NULL) {
        free(ctx);
        return (int32_t)st;
    }

    for (int i = 0; i < UNBEZEL_AUDIO_QUEUE_BUFFERS; i++) {
        st = AudioQueueAllocateBuffer(ctx->queue, (UInt32)UNBEZEL_AUDIO_BUF_BYTES, &ctx->buffers[i]);
        if (st != noErr || ctx->buffers[i] == NULL) {
            atomic_store_explicit(&ctx->stopped, true, memory_order_release);
            AudioQueueDispose(ctx->queue, true);
            free(ctx);
            return (int32_t)st;
        }
        memset(ctx->buffers[i]->mAudioData, 0, UNBEZEL_AUDIO_BUF_BYTES);
        ctx->buffers[i]->mAudioDataByteSize = (UInt32)UNBEZEL_AUDIO_BUF_BYTES;
        (void)AudioQueueEnqueueBuffer(ctx->queue, ctx->buffers[i], 0, NULL);
    }

    st = AudioQueueStart(ctx->queue, NULL);
    if (st != noErr) {
        atomic_store_explicit(&ctx->stopped, true, memory_order_release);
        AudioQueueDispose(ctx->queue, true);
        free(ctx);
        return (int32_t)st;
    }

    *out_handle = ctx;
    return 0;
}

void unbezel_mac_audio_out_write(void *raw_handle, const int16_t *pcm, size_t sample_count) {
    UnbezelAppleAudioOut *ctx = (UnbezelAppleAudioOut *)raw_handle;
    if (ctx == NULL || pcm == NULL || sample_count < 2) {
        return;
    }
    if (atomic_load_explicit(&ctx->stopped, memory_order_acquire) ||
        atomic_load_explicit(&ctx->muted, memory_order_acquire)) {
        return;
    }

    /* Enforce stereo frame alignment. */
    sample_count &= ~(size_t)1u;
    if (sample_count > UNBEZEL_AUDIO_MAX_QUEUED) {
        size_t trim = (sample_count - UNBEZEL_AUDIO_MAX_QUEUED) & ~(size_t)1u;
        pcm += trim;
        sample_count -= trim;
    }

    uint64_t w = atomic_load_explicit(&ctx->write_pos, memory_order_relaxed);
    uint64_t r = atomic_load_explicit(&ctx->read_pos, memory_order_acquire);
    uint64_t used_u64 = (w >= r) ? (w - r) : 0ULL;
    size_t used = used_u64 > (uint64_t)UNBEZEL_AUDIO_RING_CAP
        ? (size_t)UNBEZEL_AUDIO_RING_CAP
        : (size_t)used_u64;
    size_t free_space = ((size_t)UNBEZEL_AUDIO_RING_CAP - used) & ~(size_t)1u;
    if (free_space == 0) {
        return;
    }
    if (sample_count > free_space) {
        pcm += (sample_count - free_space);
        sample_count = free_space;
    }

    for (size_t i = 0; i < sample_count; i++) {
        ctx->ring[(size_t)((w + (uint64_t)i) & (uint64_t)UNBEZEL_AUDIO_RING_MASK)] = pcm[i];
    }
    atomic_store_explicit(&ctx->write_pos, w + (uint64_t)sample_count, memory_order_release);
}

void unbezel_mac_audio_out_set_muted(void *raw_handle, uint8_t muted) {
    UnbezelAppleAudioOut *ctx = (UnbezelAppleAudioOut *)raw_handle;
    if (ctx == NULL) {
        return;
    }
    atomic_store_explicit(&ctx->muted, muted != 0, memory_order_release);
}

void unbezel_mac_audio_out_destroy(void *raw_handle) {
    UnbezelAppleAudioOut *ctx = (UnbezelAppleAudioOut *)raw_handle;
    if (ctx == NULL) {
        return;
    }
    atomic_store_explicit(&ctx->stopped, true, memory_order_release);
    if (ctx->queue != NULL) {
        (void)AudioQueueStop(ctx->queue, true);
        (void)AudioQueueDispose(ctx->queue, true);
        ctx->queue = NULL;
    }
    free(ctx);
}
