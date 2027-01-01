/*
 * Native macOS CoreGraphics/AppKit decoupled hardware cursor capture shim for `unbezel-stream-hw`.
 *
 * Shared Apple AudioToolbox low-latency output lives in `src/apple_audio.m` so both macOS and
 * iOS compile the exact same lock-free SPSC `AudioQueue` output implementation.
 */

#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>

#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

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
