/*
 * Native macOS low-latency AudioToolbox output queue and CoreGraphics/AppKit
 * decoupled hardware cursor capture shim for `unbezel-stream-hw`.
 */

#import <AppKit/AppKit.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>

#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define UNBEZEL_AUDIO_SAMPLE_RATE 48000
#define UNBEZEL_AUDIO_CHANNELS 2
#define UNBEZEL_AUDIO_QUEUE_BUFFERS 3
/* 5 ms per AudioQueue buffer = 240 stereo frames = 480 int16 samples = 960 bytes. */
#define UNBEZEL_AUDIO_BUF_SAMPLES (240 * UNBEZEL_AUDIO_CHANNELS)
#define UNBEZEL_AUDIO_BUF_BYTES (UNBEZEL_AUDIO_BUF_SAMPLES * sizeof(int16_t))
/* Ring holds up to 200 ms; auto-trims stale excess above 45 ms to hold low latency. */
#define UNBEZEL_AUDIO_RING_CAP (UNBEZEL_AUDIO_SAMPLE_RATE * UNBEZEL_AUDIO_CHANNELS / 5)
#define UNBEZEL_AUDIO_MAX_QUEUED (UNBEZEL_AUDIO_SAMPLE_RATE * UNBEZEL_AUDIO_CHANNELS * 45 / 1000)

typedef struct UnbezelMacAudioOut {
    AudioQueueRef queue;
    AudioQueueBufferRef buffers[UNBEZEL_AUDIO_QUEUE_BUFFERS];
    pthread_mutex_t lock;
    bool lock_init;
    _Atomic bool muted;
    _Atomic bool stopped;
    int16_t ring[UNBEZEL_AUDIO_RING_CAP];
    size_t head;
    size_t count;
} UnbezelMacAudioOut;

static void unbezel_audio_out_callback(
    void *user_data,
    AudioQueueRef queue,
    AudioQueueBufferRef buffer
) {
    UnbezelMacAudioOut *out = (UnbezelMacAudioOut *)user_data;
    if (out == NULL || buffer == NULL) {
        return;
    }
    if (atomic_load_explicit(&out->stopped, memory_order_acquire)) {
        return;
    }

    size_t needed_samples = buffer->mAudioDataBytesCapacity / sizeof(int16_t);
    int16_t *dst = (int16_t *)buffer->mAudioData;
    bool is_muted = atomic_load_explicit(&out->muted, memory_order_acquire);

    pthread_mutex_lock(&out->lock);
    size_t avail = out->count;
    size_t to_read = avail < needed_samples ? avail : needed_samples;
    if (is_muted) {
        /* Drain queued samples while muted so unmuting resumes live audio without stale delay. */
        out->head = (out->head + to_read) % UNBEZEL_AUDIO_RING_CAP;
        out->count -= to_read;
        memset(dst, 0, needed_samples * sizeof(int16_t));
    } else {
        for (size_t i = 0; i < to_read; i++) {
            dst[i] = out->ring[(out->head + i) % UNBEZEL_AUDIO_RING_CAP];
        }
        out->head = (out->head + to_read) % UNBEZEL_AUDIO_RING_CAP;
        out->count -= to_read;
        if (to_read < needed_samples) {
            memset(dst + to_read, 0, (needed_samples - to_read) * sizeof(int16_t));
        }
    }
    pthread_mutex_unlock(&out->lock);

    buffer->mAudioDataByteSize = (UInt32)(needed_samples * sizeof(int16_t));
    (void)AudioQueueEnqueueBuffer(queue, buffer, 0, NULL);
}

int32_t unbezel_mac_audio_out_create(void **out_handle) {
    if (out_handle == NULL) {
        return -1;
    }
    *out_handle = NULL;

    UnbezelMacAudioOut *ctx = (UnbezelMacAudioOut *)calloc(1, sizeof(UnbezelMacAudioOut));
    if (ctx == NULL) {
        return -2;
    }
    if (pthread_mutex_init(&ctx->lock, NULL) != 0) {
        free(ctx);
        return -3;
    }
    ctx->lock_init = true;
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
        pthread_mutex_destroy(&ctx->lock);
        free(ctx);
        return (int32_t)st;
    }

    for (int i = 0; i < UNBEZEL_AUDIO_QUEUE_BUFFERS; i++) {
        st = AudioQueueAllocateBuffer(ctx->queue, (UInt32)UNBEZEL_AUDIO_BUF_BYTES, &ctx->buffers[i]);
        if (st != noErr || ctx->buffers[i] == NULL) {
            atomic_store_explicit(&ctx->stopped, true, memory_order_release);
            AudioQueueDispose(ctx->queue, true);
            pthread_mutex_destroy(&ctx->lock);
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
        pthread_mutex_destroy(&ctx->lock);
        free(ctx);
        return (int32_t)st;
    }

    *out_handle = ctx;
    return 0;
}

void unbezel_mac_audio_out_write(void *raw_handle, const int16_t *pcm, size_t sample_count) {
    UnbezelMacAudioOut *ctx = (UnbezelMacAudioOut *)raw_handle;
    if (ctx == NULL || pcm == NULL || sample_count == 0) {
        return;
    }
    if (atomic_load_explicit(&ctx->stopped, memory_order_acquire) ||
        atomic_load_explicit(&ctx->muted, memory_order_acquire)) {
        return;
    }

    pthread_mutex_lock(&ctx->lock);
    if (sample_count >= UNBEZEL_AUDIO_MAX_QUEUED) {
        pcm += (sample_count - UNBEZEL_AUDIO_MAX_QUEUED);
        sample_count = UNBEZEL_AUDIO_MAX_QUEUED;
        ctx->head = 0;
        ctx->count = 0;
    } else if (ctx->count + sample_count > UNBEZEL_AUDIO_MAX_QUEUED) {
        size_t drop = (ctx->count + sample_count) - UNBEZEL_AUDIO_MAX_QUEUED;
        /* Keep stereo frame alignment (multiple of 2 samples). */
        drop = (drop + 1) & ~(size_t)1;
        if (drop > ctx->count) {
            drop = ctx->count;
        }
        ctx->head = (ctx->head + drop) % UNBEZEL_AUDIO_RING_CAP;
        ctx->count -= drop;
    }

    size_t tail = (ctx->head + ctx->count) % UNBEZEL_AUDIO_RING_CAP;
    for (size_t i = 0; i < sample_count; i++) {
        ctx->ring[(tail + i) % UNBEZEL_AUDIO_RING_CAP] = pcm[i];
    }
    ctx->count += sample_count;
    pthread_mutex_unlock(&ctx->lock);
}

void unbezel_mac_audio_out_set_muted(void *raw_handle, uint8_t muted) {
    UnbezelMacAudioOut *ctx = (UnbezelMacAudioOut *)raw_handle;
    if (ctx == NULL) {
        return;
    }
    atomic_store_explicit(&ctx->muted, muted != 0, memory_order_release);
}

void unbezel_mac_audio_out_destroy(void *raw_handle) {
    UnbezelMacAudioOut *ctx = (UnbezelMacAudioOut *)raw_handle;
    if (ctx == NULL) {
        return;
    }
    atomic_store_explicit(&ctx->stopped, true, memory_order_release);
    if (ctx->queue != NULL) {
        (void)AudioQueueStop(ctx->queue, true);
        (void)AudioQueueDispose(ctx->queue, true);
        ctx->queue = NULL;
    }
    if (ctx->lock_init) {
        pthread_mutex_destroy(&ctx->lock);
        ctx->lock_init = false;
    }
    free(ctx);
}

/* =========================================================================
 * Decoupled macOS hardware cursor position + AppKit NSCursor shape capture
 * ========================================================================= */

#define UNBEZEL_CURSOR_MAX_DIM 64
#define UNBEZEL_CURSOR_MAX_BYTES (UNBEZEL_CURSOR_MAX_DIM * UNBEZEL_CURSOR_MAX_DIM * 4)

typedef struct UnbezelMacCursorSnapshotOut {
    double global_x;
    double global_y;
    uint8_t visible;
    uint8_t has_pixels;
    uint16_t width;
    uint16_t height;
    uint16_t hotspot_x;
    uint16_t hotspot_y;
    uint64_t shape_id;
} UnbezelMacCursorSnapshotOut;

typedef struct UnbezelMacCursorCache {
    pthread_mutex_t lock;
    uint64_t shape_id;
    uint16_t width;
    uint16_t height;
    uint16_t hotspot_x;
    uint16_t hotspot_y;
    uint8_t bgra[UNBEZEL_CURSOR_MAX_BYTES];
} UnbezelMacCursorCache;

static UnbezelMacCursorCache g_cursor_cache = {
    .lock = PTHREAD_MUTEX_INITIALIZER,
    .shape_id = 0,
    .width = 0,
    .height = 0,
    .hotspot_x = 0,
    .hotspot_y = 0,
};
static _Atomic bool g_cursor_refresh_inflight = false;

static uint64_t fnv1a_cursor_hash(
    uint16_t w,
    uint16_t h,
    uint16_t hx,
    uint16_t hy,
    const uint8_t *bgra,
    size_t len
) {
    uint64_t hash = 0xcbf29ce484222325ULL;
    const uint16_t meta[4] = {w, h, hx, hy};
    const uint8_t *meta_bytes = (const uint8_t *)meta;
    for (size_t i = 0; i < sizeof(meta); i++) {
        hash ^= (uint64_t)meta_bytes[i];
        hash *= 0x100000001b3ULL;
    }
    for (size_t i = 0; i < len; i++) {
        hash ^= (uint64_t)bgra[i];
        hash *= 0x100000001b3ULL;
    }
    return hash == 0 ? 1ULL : hash;
}

static void refresh_cursor_shape_on_main_thread(void) {
    @autoreleasepool {
        @try {
        NSCursor *cursor = [NSCursor currentSystemCursor];
        if (cursor == nil) {
            cursor = [NSCursor arrowCursor];
        }
        NSImage *img = cursor.image;
        if (img == nil) {
            return;
        }
        NSSize pt_size = img.size;
        if (pt_size.width <= 0.0 || pt_size.height <= 0.0) {
            return;
        }

        CGImageRef cg_img = [img CGImageForProposedRect:NULL context:nil hints:nil];
        if (cg_img == NULL) {
            return;
        }

        size_t raw_w = CGImageGetWidth(cg_img);
        size_t raw_h = CGImageGetHeight(cg_img);
        if (raw_w == 0 || raw_h == 0) {
            return;
        }

        /* Fit proportionally within 64x64 BGRA8. */
        double scale = 1.0;
        if (raw_w > UNBEZEL_CURSOR_MAX_DIM || raw_h > UNBEZEL_CURSOR_MAX_DIM) {
            double sx = (double)UNBEZEL_CURSOR_MAX_DIM / (double)raw_w;
            double sy = (double)UNBEZEL_CURSOR_MAX_DIM / (double)raw_h;
            scale = sx < sy ? sx : sy;
        }
        uint16_t w = (uint16_t)(raw_w * scale + 0.5);
        uint16_t h = (uint16_t)(raw_h * scale + 0.5);
        if (w < 1) {
            w = 1;
        }
        if (h < 1) {
            h = 1;
        }
        if (w > UNBEZEL_CURSOR_MAX_DIM) {
            w = UNBEZEL_CURSOR_MAX_DIM;
        }
        if (h > UNBEZEL_CURSOR_MAX_DIM) {
            h = UNBEZEL_CURSOR_MAX_DIM;
        }

        NSPoint hs = cursor.hotSpot;
        double hx_f = (hs.x / pt_size.width) * (double)w;
        double hy_f = (hs.y / pt_size.height) * (double)h;
        uint16_t hx = hx_f < 0.0 ? 0 : (hx_f >= (double)w ? (uint16_t)(w - 1) : (uint16_t)hx_f);
        uint16_t hy = hy_f < 0.0 ? 0 : (hy_f >= (double)h ? (uint16_t)(h - 1) : (uint16_t)hy_f);

        uint8_t local_buf[UNBEZEL_CURSOR_MAX_BYTES];
        size_t byte_len = (size_t)w * (size_t)h * 4;
        memset(local_buf, 0, byte_len);

        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        if (cs == NULL) {
            return;
        }
        CGContextRef ctx = CGBitmapContextCreate(
            local_buf,
            (size_t)w,
            (size_t)h,
            8,
            (size_t)w * 4,
            cs,
            (CGBitmapInfo)kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little
        );
        CGColorSpaceRelease(cs);
        if (ctx == NULL) {
            return;
        }
        CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
        CGContextDrawImage(ctx, CGRectMake(0.0, 0.0, (CGFloat)w, (CGFloat)h), cg_img);
        CGContextRelease(ctx);

        uint64_t hash = fnv1a_cursor_hash(w, h, hx, hy, local_buf, byte_len);
        pthread_mutex_lock(&g_cursor_cache.lock);
        g_cursor_cache.shape_id = hash;
        g_cursor_cache.width = w;
        g_cursor_cache.height = h;
        g_cursor_cache.hotspot_x = hx;
        g_cursor_cache.hotspot_y = hy;
        memcpy(g_cursor_cache.bgra, local_buf, byte_len);
        pthread_mutex_unlock(&g_cursor_cache.lock);
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

uint8_t unbezel_mac_cursor_capture(
    uint64_t last_shape_id,
    UnbezelMacCursorSnapshotOut *out_meta,
    uint8_t *out_bgra_buf,
    size_t out_bgra_cap
) {
    if (out_meta == NULL) {
        return 0;
    }
    memset(out_meta, 0, sizeof(*out_meta));

    CGEventRef ev = CGEventCreate(NULL);
    if (ev == NULL) {
        return 0;
    }
    CGPoint pt = CGEventGetLocation(ev);
    CFRelease(ev);

    out_meta->global_x = (double)pt.x;
    out_meta->global_y = (double)pt.y;
    out_meta->visible = 1;

    @autoreleasepool {
        @try {
            if ([NSThread isMainThread]) {
                refresh_cursor_shape_on_main_thread();
            } else if (NSApp != nil) {
                bool expected = false;
                if (atomic_compare_exchange_strong_explicit(
                        &g_cursor_refresh_inflight,
                        &expected,
                        true,
                        memory_order_acq_rel,
                        memory_order_acquire
                    )) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        @autoreleasepool {
                            @try {
                                refresh_cursor_shape_on_main_thread();
                            } @catch (NSException *ex) {
                                (void)ex;
                            }
                            atomic_store_explicit(
                                &g_cursor_refresh_inflight,
                                false,
                                memory_order_release
                            );
                        }
                    });
                }
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }

    pthread_mutex_lock(&g_cursor_cache.lock);
    out_meta->shape_id = g_cursor_cache.shape_id;
    out_meta->width = g_cursor_cache.width;
    out_meta->height = g_cursor_cache.height;
    out_meta->hotspot_x = g_cursor_cache.hotspot_x;
    out_meta->hotspot_y = g_cursor_cache.hotspot_y;
    size_t byte_len = (size_t)g_cursor_cache.width * (size_t)g_cursor_cache.height * 4;
    if (g_cursor_cache.shape_id != 0 &&
        g_cursor_cache.shape_id != last_shape_id &&
        out_bgra_buf != NULL &&
        byte_len > 0 &&
        byte_len <= out_bgra_cap) {
        memcpy(out_bgra_buf, g_cursor_cache.bgra, byte_len);
        out_meta->has_pixels = 1;
    }
    pthread_mutex_unlock(&g_cursor_cache.lock);

    return 1;
}
