/*
 * Native iOS VideoToolbox hardware decoder, CVPixelBuffer zero-copy / NEON readback,
 * single-pass Metal Hybrid+CAS + ViewportTransform + 2.2x Loupe + 120Hz Hardware Cursor
 * CAMetalLayer presenter, and CADisplayLink ProMotion VSync bridge.
 *
 * Compiles cleanly with `-fobjc-arc -Wall -Wextra -Werror` on BOTH:
 *   - iOS devices (`aarch64-apple-ios`)
 *   - iOS Simulator (`aarch64-apple-ios-sim`)
 *
 * Explicitly respects all 4 macOS-vs-iOS platform boundaries:
 *   1. No macOS-only `kVTVideoDecoderSpecification_Require/EnableHardwareAcceleratedVideoDecoder`
 *      or `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder` symbols (`TARGET_OS_OSX`).
 *   2. Uses in-process `CVPixelBufferGetIOSurface` (never sandbox-forbidden `IOSurfaceLookup`).
 *   3. Presents directly onto `CAMetalLayer` with synchronous `waitUntilCompleted` drain on
 *      `detach_sync` (`MobileLifecycle.tla::NoGpuSubmitAfterDetach`), never using `NSView`.
 *   4. Graceful Simulator fallback when `CVPixelBufferGetIOSurface` is NULL or VT runs in sim.
 */

#import <TargetConditionals.h>

#if TARGET_OS_IOS

#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurfaceRef.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <UIKit/UIKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <dispatch/dispatch.h>
#import <mach/mach_time.h>

#include <math.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#if defined(__ARM_NEON) || defined(__aarch64__)
#include <arm_neon.h>
#endif

enum {
    UNBEZEL_IOS_OK = 0,
    UNBEZEL_IOS_UNAVAILABLE = 1,
    UNBEZEL_IOS_PERMISSION_DENIED = 2,
    UNBEZEL_IOS_TIMEOUT = 3,
    UNBEZEL_IOS_INVALID_ARG = 4,
    UNBEZEL_IOS_ERROR = 5,
    UNBEZEL_IOS_CODEC_ERROR = 6,
    UNBEZEL_IOS_NO_FRAME = 7,
};

enum {
    UNBEZEL_IOS_CODEC_HEVC = 0,
    UNBEZEL_IOS_CODEC_H264 = 1,
    UNBEZEL_IOS_CODEC_AV1 = 2,
};

enum {
    UNBEZEL_IOS_PIXFMT_BGRA8 = 0,
    UNBEZEL_IOS_PIXFMT_NV12 = 1,
    UNBEZEL_IOS_PIXFMT_P010 = 2,
};

enum {
    UNBEZEL_IOS_CHROMA_420 = 0,
    UNBEZEL_IOS_CHROMA_444 = 1,
};

enum {
    UNBEZEL_IOS_BITDEPTH_8 = 8,
    UNBEZEL_IOS_BITDEPTH_10 = 10,
};

typedef struct UnbezelIosRect {
    uint32_t x;
    uint32_t y;
    uint32_t width;
    uint32_t height;
} UnbezelIosRect;

typedef struct UnbezelIosViewportUniforms {
    float u_scale;
    float v_scale;
    float u_offset;
    float v_offset;
    float src_width;
    float src_height;
    float dst_width;
    float dst_height;
    uint32_t magnifier_active;
    float magnifier_x;
    float magnifier_y;
    float magnifier_zoom;
    uint32_t cursor_visible;
    float cursor_x;
    float cursor_y;
    float cursor_hotspot_x;
    float cursor_hotspot_y;
    float cursor_w;
    float cursor_h;
    uint32_t _pad0;
    float backdrop_r;
    float backdrop_g;
    float backdrop_b;
    float _pad1;
} UnbezelIosViewportUniforms;

typedef struct UnbezelIosComposeOut {
    uint64_t bind_latency_us;
    uint64_t gpu_compose_us;
    uint64_t total_us;
    uint32_t width;
    uint32_t height;
    uint32_t iosurface_id;
    uint32_t sharp_tiles;
    uint32_t video_tiles;
    uint8_t zero_copy;
    uint8_t cas_applied;
    uint8_t hybrid_mask_applied;
    uint8_t _pad0;
} UnbezelIosComposeOut;

typedef struct UnbezelIosCapabilitiesOut {
    uint8_t h264_decode;
    uint8_t hevc_decode;
    uint8_t hevc_main10_decode;
    uint8_t metal_available;
    uint32_t display_refresh_hz;
} UnbezelIosCapabilitiesOut;

static void ios_write_err(char *err_buf, size_t err_buf_len, const char *msg) {
    if (err_buf == NULL || err_buf_len == 0) {
        return;
    }
    if (msg == NULL) {
        err_buf[0] = '\0';
        return;
    }
    snprintf(err_buf, err_buf_len, "%s", msg);
}

static void ios_write_osstatus_err(
    char *err_buf,
    size_t err_buf_len,
    const char *prefix,
    OSStatus status
) {
    if (err_buf == NULL || err_buf_len == 0) {
        return;
    }
    snprintf(err_buf, err_buf_len, "%s (OSStatus=%d)", prefix, (int)status);
}

static void ios_write_nsexception(
    char *err_buf,
    size_t err_buf_len,
    const char *prefix,
    NSException * _Nullable ex
) {
    if (err_buf == NULL || err_buf_len == 0) {
        return;
    }
    const char *name = (ex != nil && ex.name != nil) ? ex.name.UTF8String : "NSException";
    const char *reason = (ex != nil && ex.reason != nil) ? ex.reason.UTF8String : "unknown";
    snprintf(err_buf, err_buf_len, "%s (%s): %s", prefix, name, reason);
}

static uint64_t ios_monotonic_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static uint8_t ios_clamp_u8(int32_t v) {
    if (v < 0) return 0;
    if (v > 255) return 255;
    return (uint8_t)v;
}

static inline uint16_t ios_read_u16_ne(const uint8_t *ptr) {
    uint16_t val = 0;
    memcpy(&val, ptr, sizeof(val));
    return val;
}

static uint32_t ios_cv_type_to_pixfmt(OSType cv_fmt) {
    switch (cv_fmt) {
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
            return UNBEZEL_IOS_PIXFMT_NV12;
        case kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr10BiPlanarFullRange:
        case kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_444YpCbCr10BiPlanarFullRange:
            return UNBEZEL_IOS_PIXFMT_P010;
        case kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_444YpCbCr8BiPlanarFullRange:
        case kCVPixelFormatType_32BGRA:
        default:
            return UNBEZEL_IOS_PIXFMT_BGRA8;
    }
}

typedef enum UnbezelIosYuvMatrix {
    UNBEZEL_IOS_YUV_BT709 = 0,
    UNBEZEL_IOS_YUV_BT2020 = 1,
    UNBEZEL_IOS_YUV_BT601 = 2,
} UnbezelIosYuvMatrix;

static UnbezelIosYuvMatrix ios_detect_yuv_matrix(CVPixelBufferRef pb) {
    CFTypeRef val = CVBufferCopyAttachment(pb, kCVImageBufferYCbCrMatrixKey, NULL);
    UnbezelIosYuvMatrix m = UNBEZEL_IOS_YUV_BT709;
    if (val != NULL) {
        if (CFGetTypeID(val) == CFStringGetTypeID()) {
            CFStringRef s = (CFStringRef)val;
            if (CFEqual(s, kCVImageBufferYCbCrMatrix_ITU_R_2020)) {
                m = UNBEZEL_IOS_YUV_BT2020;
            } else if (CFEqual(s, kCVImageBufferYCbCrMatrix_ITU_R_601_4)) {
                m = UNBEZEL_IOS_YUV_BT601;
            }
        }
        CFRelease(val);
    }
    return m;
}

static void ios_yuv_q10_coeffs(
    UnbezelIosYuvMatrix matrix,
    bool full_range,
    int32_t *c_y,
    int32_t *c_rv,
    int32_t *c_gu,
    int32_t *c_gv,
    int32_t *c_bu
) {
    if (matrix == UNBEZEL_IOS_YUV_BT601) {
        if (full_range) {
            *c_y = 1024; *c_rv = 1436; *c_gu = -352; *c_gv = -731; *c_bu = 1815;
        } else {
            *c_y = 1192; *c_rv = 1634; *c_gu = -401; *c_gv = -833; *c_bu = 2066;
        }
    } else if (matrix == UNBEZEL_IOS_YUV_BT2020) {
        if (full_range) {
            *c_y = 1024; *c_rv = 1510; *c_gu = -168; *c_gv = -585; *c_bu = 1927;
        } else {
            *c_y = 1192; *c_rv = 1719; *c_gu = -192; *c_gv = -666; *c_bu = 2193;
        }
    } else {
        if (full_range) {
            *c_y = 1024; *c_rv = 1613; *c_gu = -192; *c_gv = -479; *c_bu = 1900;
        } else {
            *c_y = 1192; *c_rv = 1836; *c_gu = -218; *c_gv = -546; *c_bu = 2163;
        }
    }
}

/* =========================================================================
 * 1. Runtime Capability Probing & Display Refresh Rate
 * ========================================================================= */

uint32_t unbezel_ios_display_refresh_hz(void) {
    @autoreleasepool {
        @try {
            __block NSInteger max_fps = 60;
            if ([NSThread isMainThread]) {
                UIScreen *screen = [UIScreen mainScreen];
                if (screen != nil && screen.maximumFramesPerSecond >= 24) {
                    max_fps = screen.maximumFramesPerSecond;
                }
            }
            if (max_fps < 24) max_fps = 60;
            if (max_fps > 240) max_fps = 240;
            return (uint32_t)max_fps;
        } @catch (NSException *ex) {
            (void)ex;
            return 60u;
        }
    }
}

void unbezel_ios_probe_capabilities(UnbezelIosCapabilitiesOut *out_caps) {
    if (out_caps == NULL) {
        return;
    }
    memset(out_caps, 0, sizeof(*out_caps));
    @autoreleasepool {
        @try {
            BOOL h264_hw = VTIsHardwareDecodeSupported(kCMVideoCodecType_H264);
            BOOL hevc_hw = VTIsHardwareDecodeSupported(kCMVideoCodecType_HEVC);
            id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
            out_caps->h264_decode = h264_hw ? 1u : 0u;
            out_caps->hevc_decode = hevc_hw ? 1u : 0u;
            /* Every Apple Silicon iOS device with hardware HEVC decode supports Main10 (P010). */
            out_caps->hevc_main10_decode = hevc_hw ? 1u : 0u;
            out_caps->metal_available = (dev != nil) ? 1u : 0u;
            out_caps->display_refresh_hz = unbezel_ios_display_refresh_hz();
        } @catch (NSException *ex) {
            (void)ex;
            out_caps->display_refresh_hz = 60u;
        }
    }
}

/* =========================================================================
 * 2. CVPixelBuffer Retain/Release/Info & Fast Readback (NEON + Scalar)
 * ========================================================================= */

CVPixelBufferRef unbezel_ios_pb_retain(CVPixelBufferRef pb) {
    if (pb == NULL) return NULL;
    return CVPixelBufferRetain(pb);
}

void unbezel_ios_pb_release(CVPixelBufferRef pb) {
    if (pb != NULL) {
        CVPixelBufferRelease(pb);
    }
}

int32_t unbezel_ios_pb_info(
    CVPixelBufferRef pb,
    uint32_t *out_width,
    uint32_t *out_height,
    uint32_t *out_pixfmt,
    uint32_t *out_iosurface_id
) {
    if (pb == NULL) {
        return UNBEZEL_IOS_INVALID_ARG;
    }
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) {
        return UNBEZEL_IOS_ERROR;
    }
    if (out_width != NULL) *out_width = (uint32_t)w;
    if (out_height != NULL) *out_height = (uint32_t)h;
    if (out_pixfmt != NULL) *out_pixfmt = ios_cv_type_to_pixfmt(CVPixelBufferGetPixelFormatType(pb));
    if (out_iosurface_id != NULL) {
        /* In-process CVPixelBufferGetIOSurface only; never sandbox-forbidden IOSurfaceLookup. */
        IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
        *out_iosurface_id = (surf != NULL) ? (uint32_t)IOSurfaceGetID(surf) : 0u;
    }
    return UNBEZEL_IOS_OK;
}

uint32_t unbezel_ios_pb_cv_fourcc(CVPixelBufferRef pb) {
    if (pb == NULL) return 0u;
    return (uint32_t)CVPixelBufferGetPixelFormatType(pb);
}

static int32_t ios_pb_read_packed_4ch(
    CVPixelBufferRef pb,
    uint8_t *dst,
    size_t dst_len,
    bool output_rgba,
    char *err_buf,
    size_t err_buf_len
) {
    if (pb == NULL || dst == NULL) {
        ios_write_err(err_buf, err_buf_len, "null pointer in ios_pb_read");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > SIZE_MAX / 4u) {
        ios_write_err(err_buf, err_buf_len, "invalid CVPixelBuffer dimensions");
        return UNBEZEL_IOS_ERROR;
    }
    size_t row_bytes = w * 4u;
    if (h > SIZE_MAX / row_bytes || dst_len < row_bytes * h) {
        ios_write_err(err_buf, err_buf_len, "destination buffer too small for readback");
        return UNBEZEL_IOS_INVALID_ARG;
    }

    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    CVReturn lock_ret = CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    if (lock_ret != kCVReturnSuccess) {
        ios_write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress failed", (OSStatus)lock_ret);
        return UNBEZEL_IOS_ERROR;
    }

    int32_t result = UNBEZEL_IOS_OK;

    if (fmt == kCVPixelFormatType_32BGRA) {
        const uint8_t *src = (const uint8_t *)CVPixelBufferGetBaseAddress(pb);
        size_t src_stride = CVPixelBufferGetBytesPerRow(pb);
        if (src == NULL || src_stride < row_bytes) {
            ios_write_err(err_buf, err_buf_len, "invalid BGRA base address or stride");
            result = UNBEZEL_IOS_ERROR;
        } else if (!output_rgba) {
            for (size_t y = 0; y < h; y++) {
                memcpy(dst + y * row_bytes, src + y * src_stride, row_bytes);
            }
        } else {
            for (size_t y = 0; y < h; y++) {
                const uint8_t *src_row = src + y * src_stride;
                uint8_t *out_row = dst + y * row_bytes;
                size_t x = 0;
#if defined(__ARM_NEON) || defined(__aarch64__)
                for (; x + 16 <= w; x += 16) {
                    uint8x16x4_t bgra = vld4q_u8(src_row + x * 4);
                    uint8x16x4_t rgba;
                    rgba.val[0] = bgra.val[2];
                    rgba.val[1] = bgra.val[1];
                    rgba.val[2] = bgra.val[0];
                    rgba.val[3] = bgra.val[3];
                    vst4q_u8(out_row + x * 4, rgba);
                }
#endif
                for (; x < w; x++) {
                    size_t o = x * 4;
                    out_row[o + 0] = src_row[o + 2];
                    out_row[o + 1] = src_row[o + 1];
                    out_row[o + 2] = src_row[o + 0];
                    out_row[o + 3] = src_row[o + 3];
                }
            }
        }
    } else if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange) {
        bool is_444 = (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
                       fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);
        bool full_range = (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
                           fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            ios_write_err(err_buf, err_buf_len, "bi-planar 8-bit CVPixelBuffer has < 2 planes");
            result = UNBEZEL_IOS_ERROR;
        } else {
            const uint8_t *y_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            const uint8_t *uv_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);
            size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            if (y_plane == NULL || uv_plane == NULL || y_stride < w || uv_w == 0 || uv_h == 0) {
                ios_write_err(err_buf, err_buf_len, "invalid 8-bit YUV plane pointers");
                result = UNBEZEL_IOS_ERROR;
            } else {
                int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
                ios_yuv_q10_coeffs(ios_detect_yuv_matrix(pb), full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
                const int32_t y_off = full_range ? 0 : 16;
                for (size_t y = 0; y < h; y++) {
                    const uint8_t *y_row = y_plane + y * y_stride;
                    size_t cy = is_444 ? y : (y >> 1);
                    if (cy >= uv_h) cy = uv_h - 1;
                    const uint8_t *uv_row = uv_plane + cy * uv_stride;
                    uint8_t *out_row = dst + y * row_bytes;
                    for (size_t x = 0; x < w; x++) {
                        size_t cx = is_444 ? x : (x >> 1);
                        if (cx >= uv_w) cx = uv_w - 1;
                        int32_t yv = (int32_t)y_row[x] - y_off;
                        int32_t u = (int32_t)uv_row[cx * 2] - 128;
                        int32_t v = (int32_t)uv_row[cx * 2 + 1] - 128;
                        int32_t ys = c_y * yv + 512;
                        uint8_t r = ios_clamp_u8((ys + c_rv * v) >> 10);
                        uint8_t g = ios_clamp_u8((ys + c_gu * u + c_gv * v) >> 10);
                        uint8_t b = ios_clamp_u8((ys + c_bu * u) >> 10);
                        if (output_rgba) {
                            out_row[x * 4 + 0] = r;
                            out_row[x * 4 + 1] = g;
                            out_row[x * 4 + 2] = b;
                        } else {
                            out_row[x * 4 + 0] = b;
                            out_row[x * 4 + 1] = g;
                            out_row[x * 4 + 2] = r;
                        }
                        out_row[x * 4 + 3] = 255u;
                    }
                }
            }
        }
    } else if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange) {
        bool is_444 = (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange ||
                       fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange);
        bool full_range = (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
                           fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange);
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            ios_write_err(err_buf, err_buf_len, "bi-planar 10-bit CVPixelBuffer has < 2 planes");
            result = UNBEZEL_IOS_ERROR;
        } else {
            const uint8_t *y_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            const uint8_t *uv_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);
            size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            if (y_plane == NULL || uv_plane == NULL || y_stride < w * 2 || uv_w == 0 || uv_h == 0) {
                ios_write_err(err_buf, err_buf_len, "invalid 10-bit YUV plane pointers");
                result = UNBEZEL_IOS_ERROR;
            } else {
                int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
                ios_yuv_q10_coeffs(ios_detect_yuv_matrix(pb), full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
                const int32_t y_off = full_range ? 0 : 64;
                for (size_t y = 0; y < h; y++) {
                    const uint8_t *y_row = y_plane + y * y_stride;
                    size_t cy = is_444 ? y : (y >> 1);
                    if (cy >= uv_h) cy = uv_h - 1;
                    const uint8_t *uv_row = uv_plane + cy * uv_stride;
                    uint8_t *out_row = dst + y * row_bytes;
                    for (size_t x = 0; x < w; x++) {
                        size_t cx = is_444 ? x : (x >> 1);
                        if (cx >= uv_w) cx = uv_w - 1;
                        int32_t yv = (int32_t)(ios_read_u16_ne(y_row + x * 2) >> 6) - y_off;
                        int32_t u = (int32_t)(ios_read_u16_ne(uv_row + cx * 4) >> 6) - 512;
                        int32_t v = (int32_t)(ios_read_u16_ne(uv_row + cx * 4 + 2) >> 6) - 512;
                        int32_t ys = c_y * yv + 2048;
                        uint8_t r = ios_clamp_u8((ys + c_rv * v) >> 12);
                        uint8_t g = ios_clamp_u8((ys + c_gu * u + c_gv * v) >> 12);
                        uint8_t b = ios_clamp_u8((ys + c_bu * u) >> 12);
                        if (output_rgba) {
                            out_row[x * 4 + 0] = r;
                            out_row[x * 4 + 1] = g;
                            out_row[x * 4 + 2] = b;
                        } else {
                            out_row[x * 4 + 0] = b;
                            out_row[x * 4 + 1] = g;
                            out_row[x * 4 + 2] = r;
                        }
                        out_row[x * 4 + 3] = 255u;
                    }
                }
            }
        }
    } else {
        ios_write_err(err_buf, err_buf_len, "unsupported iOS CVPixelBuffer pixel format");
        result = UNBEZEL_IOS_UNAVAILABLE;
    }

    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    return result;
}

int32_t unbezel_ios_pb_read_bgra(
    CVPixelBufferRef pb,
    uint8_t *dst,
    size_t dst_len,
    char *err_buf,
    size_t err_buf_len
) {
    return ios_pb_read_packed_4ch(pb, dst, dst_len, false, err_buf, err_buf_len);
}

int32_t unbezel_ios_pb_read_rgba(
    CVPixelBufferRef pb,
    uint8_t *dst,
    size_t dst_len,
    char *err_buf,
    size_t err_buf_len
) {
    return ios_pb_read_packed_4ch(pb, dst, dst_len, true, err_buf, err_buf_len);
}

/* =========================================================================
 * 3. iOS VideoToolbox Hardware Video Decoder (H.264 / HEVC / Main10 / 4:4:4)
 * ========================================================================= */

typedef struct UnbezelIosVtDecoder {
    CMVideoCodecType codec_type;
    OSType output_pixel_format;
    bool low_latency;
    bool hdr;
    bool is_hardware;
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format_desc;
    pthread_mutex_t lock;
    bool callback_fired;
    OSStatus callback_status;
    CVPixelBufferRef out_pixel_buffer;
    uint64_t decode_done_ns;
} UnbezelIosVtDecoder;

static void ios_vt_decode_output_callback(
    void *decompression_output_ref_con,
    void *source_frame_ref_con,
    OSStatus status,
    VTDecodeInfoFlags info_flags,
    CVImageBufferRef image_buffer,
    CMTime pts,
    CMTime duration
) {
    (void)source_frame_ref_con;
    (void)info_flags;
    (void)pts;
    (void)duration;
    UnbezelIosVtDecoder *dec = (UnbezelIosVtDecoder *)decompression_output_ref_con;
    if (dec == NULL) return;
    pthread_mutex_lock(&dec->lock);
    dec->callback_fired = true;
    dec->callback_status = status;
    dec->decode_done_ns = ios_monotonic_now_ns();
    if (dec->out_pixel_buffer != NULL) {
        CVPixelBufferRelease(dec->out_pixel_buffer);
        dec->out_pixel_buffer = NULL;
    }
    if (status == noErr && image_buffer != NULL) {
        dec->out_pixel_buffer = CVPixelBufferRetain((CVPixelBufferRef)image_buffer);
    }
    pthread_mutex_unlock(&dec->lock);
}

static void ios_decoder_teardown_session(UnbezelIosVtDecoder *dec) {
    if (dec == NULL) return;
    if (dec->session != NULL) {
        (void)VTDecompressionSessionWaitForAsynchronousFrames(dec->session);
        VTDecompressionSessionInvalidate(dec->session);
        CFRelease(dec->session);
        dec->session = NULL;
    }
    if (dec->format_desc != NULL) {
        CFRelease(dec->format_desc);
        dec->format_desc = NULL;
    }
    dec->is_hardware = false;
}

static OSType ios_select_decoder_output_cv_type(
    uint32_t output_pixfmt,
    uint32_t chroma_format,
    uint32_t bit_depth,
    uint8_t hdr
) {
    if (output_pixfmt == UNBEZEL_IOS_PIXFMT_BGRA8 &&
        chroma_format == UNBEZEL_IOS_CHROMA_420 &&
        bit_depth != UNBEZEL_IOS_BITDEPTH_10 &&
        hdr == 0) {
        return kCVPixelFormatType_32BGRA;
    }
    bool is_10bit = (bit_depth == UNBEZEL_IOS_BITDEPTH_10) ||
                    (output_pixfmt == UNBEZEL_IOS_PIXFMT_P010) ||
                    (hdr != 0);
    if (chroma_format == UNBEZEL_IOS_CHROMA_444) {
        return is_10bit
            ? kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange
            : kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange;
    }
    return is_10bit
        ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
        : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
}

int32_t unbezel_ios_vt_decoder_create(
    uint32_t codec_id,
    uint32_t output_pixfmt,
    uint8_t low_latency,
    uint32_t chroma_format,
    uint32_t bit_depth,
    uint8_t hdr,
    UnbezelIosVtDecoder **out_dec,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_dec != NULL) *out_dec = NULL;
    if (out_dec == NULL) {
        ios_write_err(err_buf, err_buf_len, "null out_dec");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    CMVideoCodecType codec_type = 0;
    if (codec_id == UNBEZEL_IOS_CODEC_HEVC) {
        codec_type = kCMVideoCodecType_HEVC;
    } else if (codec_id == UNBEZEL_IOS_CODEC_H264) {
        codec_type = kCMVideoCodecType_H264;
    } else {
        ios_write_err(err_buf, err_buf_len, "iOS VideoToolbox decoder supports HEVC and H.264");
        return UNBEZEL_IOS_UNAVAILABLE;
    }

    UnbezelIosVtDecoder *dec = (UnbezelIosVtDecoder *)calloc(1, sizeof(UnbezelIosVtDecoder));
    if (dec == NULL) {
        ios_write_err(err_buf, err_buf_len, "calloc failed for UnbezelIosVtDecoder");
        return UNBEZEL_IOS_ERROR;
    }
    if (pthread_mutex_init(&dec->lock, NULL) != 0) {
        free(dec);
        ios_write_err(err_buf, err_buf_len, "pthread_mutex_init failed");
        return UNBEZEL_IOS_ERROR;
    }
    dec->codec_type = codec_type;
    dec->output_pixel_format =
        ios_select_decoder_output_cv_type(output_pixfmt, chroma_format, bit_depth, hdr);
    dec->low_latency = low_latency != 0;
    dec->hdr = hdr != 0;
    *out_dec = dec;
    return UNBEZEL_IOS_OK;
}

static int32_t ios_decoder_install_format_desc(
    UnbezelIosVtDecoder *dec,
    CMVideoFormatDescriptionRef new_fmt,
    uint8_t *out_is_hardware,
    char *err_buf,
    size_t err_buf_len
) {
    if (dec->session != NULL && VTDecompressionSessionCanAcceptFormatDescription(dec->session, new_fmt)) {
        if (dec->format_desc != NULL) CFRelease(dec->format_desc);
        dec->format_desc = new_fmt;
        if (out_is_hardware != NULL) *out_is_hardware = dec->is_hardware ? 1u : 0u;
        return UNBEZEL_IOS_OK;
    }

    ios_decoder_teardown_session(dec);

    CFMutableDictionaryRef dest_attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (dest_attrs == NULL) {
        CFRelease(new_fmt);
        ios_write_err(err_buf, err_buf_len, "CFDictionaryCreateMutable failed for dest_attrs");
        return UNBEZEL_IOS_ERROR;
    }

    int32_t fmt_val = (int32_t)dec->output_pixel_format;
    CFNumberRef fmt_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &fmt_val);
    if (fmt_num != NULL) {
        CFDictionarySetValue(dest_attrs, kCVPixelBufferPixelFormatTypeKey, fmt_num);
        CFRelease(fmt_num);
    }

    CFDictionaryRef io_props = CFDictionaryCreate(
        kCFAllocatorDefault,
        NULL,
        NULL,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (io_props != NULL) {
        CFDictionarySetValue(dest_attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
        CFRelease(io_props);
    }
    CFDictionarySetValue(dest_attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);

    VTDecompressionOutputCallbackRecord cb_record;
    cb_record.decompressionOutputCallback = ios_vt_decode_output_callback;
    cb_record.decompressionOutputRefCon = dec;

    /* On iOS, VideoToolbox enables hardware acceleration automatically without macOS-only spec keys. */
    VTDecompressionSessionRef session = NULL;
    OSStatus st = VTDecompressionSessionCreate(
        kCFAllocatorDefault,
        new_fmt,
        NULL,
        dest_attrs,
        &cb_record,
        &session
    );
    if ((st != noErr || session == NULL) &&
        dec->output_pixel_format != kCVPixelFormatType_32BGRA) {
        if (session != NULL) {
            VTDecompressionSessionInvalidate(session);
            CFRelease(session);
            session = NULL;
        }
        int32_t bgra_val = (int32_t)kCVPixelFormatType_32BGRA;
        CFNumberRef bgra_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &bgra_val);
        if (bgra_num != NULL) {
            CFDictionarySetValue(dest_attrs, kCVPixelBufferPixelFormatTypeKey, bgra_num);
            CFRelease(bgra_num);
        }
        st = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            new_fmt,
            NULL,
            dest_attrs,
            &cb_record,
            &session
        );
    }

    CFRelease(dest_attrs);

    if (st != noErr || session == NULL) {
        if (session != NULL) {
            VTDecompressionSessionInvalidate(session);
            CFRelease(session);
        }
        CFRelease(new_fmt);
        ios_write_osstatus_err(err_buf, err_buf_len, "iOS VTDecompressionSessionCreate failed", st);
        return UNBEZEL_IOS_CODEC_ERROR;
    }

    if (dec->low_latency) {
        (void)VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    }
    if (dec->hdr) {
        if (@available(iOS 14.0, *)) {
            (void)VTSessionSetProperty(
                session,
                kVTDecompressionPropertyKey_PropagatePerFrameHDRDisplayMetadata,
                kCFBooleanTrue
            );
        }
    }

    dec->session = session;
    dec->format_desc = new_fmt;
#if TARGET_OS_SIMULATOR
    dec->is_hardware = false;
#else
    dec->is_hardware = VTIsHardwareDecodeSupported(dec->codec_type) ? true : false;
#endif
    if (out_is_hardware != NULL) {
        *out_is_hardware = dec->is_hardware ? 1u : 0u;
    }
    return UNBEZEL_IOS_OK;
}

int32_t unbezel_ios_vt_decoder_configure_hevc(
    UnbezelIosVtDecoder *dec,
    const uint8_t *vps,
    size_t vps_len,
    const uint8_t *sps,
    size_t sps_len,
    const uint8_t *pps,
    size_t pps_len,
    uint8_t *out_is_hardware,
    char *err_buf,
    size_t err_buf_len
) {
    if (dec == NULL || vps == NULL || vps_len == 0 || sps == NULL || sps_len == 0 ||
        pps == NULL || pps_len == 0) {
        ios_write_err(err_buf, err_buf_len, "invalid HEVC parameter sets");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    const uint8_t *const ptrs[3] = { vps, sps, pps };
    const size_t sizes[3] = { vps_len, sps_len, pps_len };
    CMVideoFormatDescriptionRef fmt = NULL;
    OSStatus st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        kCFAllocatorDefault, 3, ptrs, sizes, 4, NULL, &fmt
    );
    if (st != noErr || fmt == NULL) {
        ios_write_osstatus_err(err_buf, err_buf_len, "HEVC format desc creation failed", st);
        return UNBEZEL_IOS_CODEC_ERROR;
    }
    return ios_decoder_install_format_desc(dec, fmt, out_is_hardware, err_buf, err_buf_len);
}

int32_t unbezel_ios_vt_decoder_configure_h264(
    UnbezelIosVtDecoder *dec,
    const uint8_t *sps,
    size_t sps_len,
    const uint8_t *pps,
    size_t pps_len,
    uint8_t *out_is_hardware,
    char *err_buf,
    size_t err_buf_len
) {
    if (dec == NULL || sps == NULL || sps_len == 0 || pps == NULL || pps_len == 0) {
        ios_write_err(err_buf, err_buf_len, "invalid H.264 parameter sets");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    const uint8_t *const ptrs[2] = { sps, pps };
    const size_t sizes[2] = { sps_len, pps_len };
    CMVideoFormatDescriptionRef fmt = NULL;
    OSStatus st = CMVideoFormatDescriptionCreateFromH264ParameterSets(
        kCFAllocatorDefault, 2, ptrs, sizes, 4, &fmt
    );
    if (st != noErr || fmt == NULL) {
        ios_write_osstatus_err(err_buf, err_buf_len, "H.264 format desc creation failed", st);
        return UNBEZEL_IOS_CODEC_ERROR;
    }
    return ios_decoder_install_format_desc(dec, fmt, out_is_hardware, err_buf, err_buf_len);
}

int32_t unbezel_ios_vt_decoder_decode(
    UnbezelIosVtDecoder *dec,
    const uint8_t *avcc_data,
    size_t avcc_len,
    uint64_t pts_us,
    CVPixelBufferRef *out_pb,
    uint64_t *out_decode_latency_us,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pb != NULL) *out_pb = NULL;
    if (out_decode_latency_us != NULL) *out_decode_latency_us = 0;
    if (dec == NULL || avcc_data == NULL || avcc_len == 0 || out_pb == NULL) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to ios_vt_decoder_decode");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    if (dec->session == NULL || dec->format_desc == NULL) {
        ios_write_err(err_buf, err_buf_len, "iOS decoder not configured yet");
        return UNBEZEL_IOS_CODEC_ERROR;
    }

    CMBlockBufferRef block = NULL;
    OSStatus st = CMBlockBufferCreateWithMemoryBlock(
        kCFAllocatorDefault, NULL, avcc_len, kCFAllocatorDefault, NULL, 0, avcc_len, 0, &block
    );
    if (st != kCMBlockBufferNoErr || block == NULL) {
        ios_write_osstatus_err(err_buf, err_buf_len, "CMBlockBufferCreateWithMemoryBlock failed", st);
        return UNBEZEL_IOS_ERROR;
    }
    st = CMBlockBufferReplaceDataBytes(avcc_data, block, 0, avcc_len);
    if (st != kCMBlockBufferNoErr) {
        CFRelease(block);
        ios_write_osstatus_err(err_buf, err_buf_len, "CMBlockBufferReplaceDataBytes failed", st);
        return UNBEZEL_IOS_ERROR;
    }

    CMSampleTimingInfo timing;
    timing.duration = kCMTimeInvalid;
    int64_t safe_pts = pts_us > (uint64_t)INT64_MAX ? INT64_MAX : (int64_t)pts_us;
    timing.presentationTimeStamp = CMTimeMake(safe_pts, 1000000);
    timing.decodeTimeStamp = kCMTimeInvalid;
    const size_t sample_size = avcc_len;

    CMSampleBufferRef sample_buf = NULL;
    st = CMSampleBufferCreateReady(
        kCFAllocatorDefault, block, dec->format_desc, 1, 1, &timing, 1, &sample_size, &sample_buf
    );
    CFRelease(block);
    if (st != noErr || sample_buf == NULL) {
        ios_write_osstatus_err(err_buf, err_buf_len, "CMSampleBufferCreateReady failed", st);
        return UNBEZEL_IOS_CODEC_ERROR;
    }

    pthread_mutex_lock(&dec->lock);
    dec->callback_fired = false;
    dec->callback_status = noErr;
    dec->decode_done_ns = 0;
    if (dec->out_pixel_buffer != NULL) {
        CVPixelBufferRelease(dec->out_pixel_buffer);
        dec->out_pixel_buffer = NULL;
    }
    pthread_mutex_unlock(&dec->lock);

    VTDecodeInfoFlags info_flags = 0;
    uint64_t t0_ns = ios_monotonic_now_ns();
    st = VTDecompressionSessionDecodeFrame(dec->session, sample_buf, 0, NULL, &info_flags);
    CFRelease(sample_buf);
    if (st != noErr) {
        ios_write_osstatus_err(err_buf, err_buf_len, "iOS VTDecompressionSessionDecodeFrame failed", st);
        return UNBEZEL_IOS_CODEC_ERROR;
    }

    pthread_mutex_lock(&dec->lock);
    if (!dec->callback_fired) {
        pthread_mutex_unlock(&dec->lock);
        return UNBEZEL_IOS_NO_FRAME;
    }
    if (dec->callback_status != noErr || dec->out_pixel_buffer == NULL) {
        OSStatus cb_st = dec->callback_status;
        if (dec->out_pixel_buffer != NULL) {
            CVPixelBufferRelease(dec->out_pixel_buffer);
            dec->out_pixel_buffer = NULL;
        }
        pthread_mutex_unlock(&dec->lock);
        ios_write_osstatus_err(err_buf, err_buf_len, "iOS VT decode callback failed", cb_st);
        return UNBEZEL_IOS_CODEC_ERROR;
    }

    *out_pb = dec->out_pixel_buffer;
    dec->out_pixel_buffer = NULL;
    if (out_decode_latency_us != NULL) {
        *out_decode_latency_us =
            (dec->decode_done_ns >= t0_ns) ? ((dec->decode_done_ns - t0_ns) / 1000ULL) : 0ULL;
    }
    pthread_mutex_unlock(&dec->lock);
    return UNBEZEL_IOS_OK;
}

void unbezel_ios_vt_decoder_flush(UnbezelIosVtDecoder *dec) {
    if (dec == NULL || dec->session == NULL) return;
    (void)VTDecompressionSessionWaitForAsynchronousFrames(dec->session);
}

void unbezel_ios_vt_decoder_destroy(UnbezelIosVtDecoder *dec) {
    if (dec == NULL) return;
    ios_decoder_teardown_session(dec);
    pthread_mutex_lock(&dec->lock);
    if (dec->out_pixel_buffer != NULL) {
        CVPixelBufferRelease(dec->out_pixel_buffer);
        dec->out_pixel_buffer = NULL;
    }
    pthread_mutex_unlock(&dec->lock);
    pthread_mutex_destroy(&dec->lock);
    free(dec);
}

/* =========================================================================
 * 4. iOS CAMetalLayer Single-Pass Hybrid + CAS + Zoom/Loupe/Cursor Presenter
 * ========================================================================= */

typedef struct UnbezelIosCasUniforms {
    uint32_t width;
    uint32_t height;
    uint32_t tile_size;
    uint32_t mask_cols;
    uint32_t mask_rows;
    uint32_t mode;
    uint32_t has_mask;
    uint32_t _pad0;
    float cas_sharpness;
    float y_off;
    float c_y;
    float c_rv;
    float c_gu;
    float c_gv;
    float c_bu;
    float inv_scale;
} UnbezelIosCasUniforms;

typedef struct UnbezelIosMetalPresenter {
    void *mtl_device_retained;
    void *mtl_queue_retained;
    void *mtl_compose_pso_retained;
    void *mtl_render_pso_retained;
    void *mtl_dummy_rgba_retained;
    void *mtl_dummy_r8u_retained;
    void *mtl_lossless_tex_retained;
    void *mtl_mask_tex_retained;
    void *mtl_composed_tex_retained;
    void *mtl_cursor_tex_retained;
    void *mtl_fallback_plane0_retained;
    void *mtl_fallback_plane1_retained;
    void *metal_layer_retained;
    void *last_cmd_retained;
    CVMetalTextureCacheRef texture_cache;
    CVMetalTextureRef active_planes[2];
    CVPixelBufferRef last_video_pb;
    uint32_t lossless_w;
    uint32_t lossless_h;
    uint32_t mask_w;
    uint32_t mask_h;
    uint32_t composed_w;
    uint32_t composed_h;
    uint32_t cursor_w;
    uint32_t cursor_h;
    uint32_t fallback_p0_w;
    uint32_t fallback_p0_h;
    uint32_t fallback_p1_w;
    uint32_t fallback_p1_h;
    uint32_t drawable_w;
    uint32_t drawable_h;
    float display_scale;
    /* 0 = none, 1 = mtl_composed_tex_retained (hybrid/video), 2 = mtl_lossless_tex_retained (RGBA). */
    uint8_t last_frame_source;
    _Atomic bool detached;
    pthread_mutex_t lock;
} UnbezelIosMetalPresenter;

static NSString *const kUnbezelIosMetalMslSource =
@"#include <metal_stdlib>\n"
"using namespace metal;\n"
"\n"
"struct CasUniforms {\n"
"    uint width;\n"
"    uint height;\n"
"    uint tile_size;\n"
"    uint mask_cols;\n"
"    uint mask_rows;\n"
"    uint mode;\n"
"    uint has_mask;\n"
"    uint _pad0;\n"
"    float cas_sharpness;\n"
"    float y_off;\n"
"    float c_y;\n"
"    float c_rv;\n"
"    float c_gu;\n"
"    float c_gv;\n"
"    float c_bu;\n"
"    float inv_scale;\n"
"};\n"
"\n"
"struct PresentUniforms {\n"
"    float u_scale;\n"
"    float v_scale;\n"
"    float u_offset;\n"
"    float v_offset;\n"
"    float src_width;\n"
"    float src_height;\n"
"    float dst_width;\n"
"    float dst_height;\n"
"    uint magnifier_active;\n"
"    float magnifier_x;\n"
"    float magnifier_y;\n"
"    float magnifier_zoom;\n"
"    uint cursor_visible;\n"
"    float cursor_x;\n"
"    float cursor_y;\n"
"    float cursor_hotspot_x;\n"
"    float cursor_hotspot_y;\n"
"    float cursor_w;\n"
"    float cursor_h;\n"
"    uint _pad0;\n"
"    float backdrop_r;\n"
"    float backdrop_g;\n"
"    float backdrop_b;\n"
"    float _pad1;\n"
"};\n"
"\n"
"static inline float3 sample_video_rgb(\n"
"    uint2 pos,\n"
"    texture2d<float, access::read> plane0,\n"
"    texture2d<float, access::sample> plane1,\n"
"    constant CasUniforms &u\n"
") {\n"
"    uint2 p = uint2(min(pos.x, u.width - 1u), min(pos.y, u.height - 1u));\n"
"    if (u.mode == 0u) {\n"
"        return plane0.read(p).rgb;\n"
"    }\n"
"    float y_raw = plane0.read(p).r;\n"
"    float2 uv_raw;\n"
"    if (u.mode == 1u || u.mode == 2u) {\n"
"        constexpr sampler uv_linear(coord::normalized, filter::linear, address::clamp_to_edge);\n"
"        float2 uv_coord = (float2(p) + 0.5f) / float2(float(u.width), float(u.height));\n"
"        uv_raw = plane1.sample(uv_linear, uv_coord).rg;\n"
"    } else {\n"
"        constexpr sampler uv_point(coord::pixel, filter::nearest, address::clamp_to_edge);\n"
"        float2 cpos = float2(\n"
"            float(min(p.x, plane1.get_width() - 1u)) + 0.5f,\n"
"            float(min(p.y, plane1.get_height() - 1u)) + 0.5f\n"
"        );\n"
"        uv_raw = plane1.sample(uv_point, cpos).rg;\n"
"    }\n"
"    float yv, uu, vv;\n"
"    if (u.mode == 2u || u.mode == 4u) {\n"
"        const float s10 = 65535.0f / 64.0f;\n"
"        yv = y_raw * s10 - u.y_off;\n"
"        uu = uv_raw.x * s10 - 512.0f;\n"
"        vv = uv_raw.y * s10 - 512.0f;\n"
"    } else {\n"
"        yv = y_raw * 255.0f - u.y_off;\n"
"        uu = uv_raw.x * 255.0f - 128.0f;\n"
"        vv = uv_raw.y * 255.0f - 128.0f;\n"
"    }\n"
"    float ys = u.c_y * yv;\n"
"    float r = (ys + u.c_rv * vv) * u.inv_scale;\n"
"    float g = (ys + u.c_gu * uu + u.c_gv * vv) * u.inv_scale;\n"
"    float b = (ys + u.c_bu * uu) * u.inv_scale;\n"
"    return clamp(float3(r, g, b), 0.0f, 1.0f);\n"
"}\n"
"\n"
"kernel void unbezel_ios_hybrid_cas_compose(\n"
"    texture2d<float, access::read> plane0 [[texture(0)]],\n"
"    texture2d<float, access::sample> plane1 [[texture(1)]],\n"
"    texture2d<float, access::read> lossless_tex [[texture(2)]],\n"
"    texture2d<uint, access::read> mask_tex [[texture(3)]],\n"
"    texture2d<float, access::write> out_tex [[texture(4)]],\n"
"    constant CasUniforms &u [[buffer(0)]],\n"
"    uint2 gid [[thread_position_in_grid]]\n"
") {\n"
"    if (gid.x >= u.width || gid.y >= u.height) return;\n"
"    if (u.has_mask != 0u) {\n"
"        uint tx = min(gid.x / u.tile_size, u.mask_cols - 1u);\n"
"        uint ty = min(gid.y / u.tile_size, u.mask_rows - 1u);\n"
"        if (mask_tex.read(uint2(tx, ty)).r == 0u) {\n"
"            float4 lp = lossless_tex.read(gid);\n"
"            out_tex.write(float4(lp.rgb, 1.0f), gid);\n"
"            return;\n"
"        }\n"
"    }\n"
"    float3 c = sample_video_rgb(gid, plane0, plane1, u);\n"
"    if (u.cas_sharpness > 0.001f) {\n"
"        uint xm = (gid.x > 0u) ? (gid.x - 1u) : 0u;\n"
"        uint xp = min(gid.x + 1u, u.width - 1u);\n"
"        uint ym = (gid.y > 0u) ? (gid.y - 1u) : 0u;\n"
"        uint yp = min(gid.y + 1u, u.height - 1u);\n"
"        float3 n = sample_video_rgb(uint2(gid.x, ym), plane0, plane1, u);\n"
"        float3 s = sample_video_rgb(uint2(gid.x, yp), plane0, plane1, u);\n"
"        float3 w = sample_video_rgb(uint2(xm, gid.y), plane0, plane1, u);\n"
"        float3 e = sample_video_rgb(uint2(xp, gid.y), plane0, plane1, u);\n"
"        float3 mn = min(c, min(min(n, s), min(w, e)));\n"
"        float3 mx = max(c, max(max(n, s), max(w, e)));\n"
"        float3 amp = sqrt(clamp(min(mn, 1.0f - mx) / max(mx, float3(1e-4f)), 0.0f, 1.0f));\n"
"        float peak = -1.0f / mix(8.0f, 5.0f, clamp(u.cas_sharpness, 0.0f, 1.0f));\n"
"        float3 wt = amp * peak;\n"
"        c = clamp((c + wt * (n + s + w + e)) / (1.0f + 4.0f * wt), 0.0f, 1.0f);\n"
"    }\n"
"    out_tex.write(float4(c, 1.0f), gid);\n"
"}\n"
"\n"
"struct VsOut {\n"
"    float4 pos [[position]];\n"
"    float2 uv;\n"
"};\n"
"\n"
"vertex VsOut unbezel_ios_present_vs(uint vid [[vertex_id]]) {\n"
"    VsOut o;\n"
"    float2 uv = float2((vid == 1u) ? 2.0f : 0.0f, (vid == 2u) ? 2.0f : 0.0f);\n"
"    o.uv = uv;\n"
"    o.pos = float4(uv.x * 2.0f - 1.0f, 1.0f - uv.y * 2.0f, 0.0f, 1.0f);\n"
"    return o;\n"
"}\n"
"\n"
"static inline float3 sample_desktop_with_cursor(\n"
"    float2 src_uv,\n"
"    texture2d<float, access::sample> desktop_tex,\n"
"    texture2d<float, access::sample> cursor_tex,\n"
"    constant PresentUniforms &u\n"
") {\n"
"    float3 bg = float3(u.backdrop_r, u.backdrop_g, u.backdrop_b);\n"
"    if (src_uv.x < 0.0f || src_uv.x > 1.0f || src_uv.y < 0.0f || src_uv.y > 1.0f) {\n"
"        return bg;\n"
"    }\n"
"    constexpr sampler lin(coord::normalized, filter::linear, address::clamp_to_edge);\n"
"    float3 rgb = desktop_tex.sample(lin, src_uv).rgb;\n"
"    if (u.cursor_visible != 0u && u.cursor_w > 0.5f && u.cursor_h > 0.5f) {\n"
"        float2 src_px = src_uv * float2(u.src_width, u.src_height);\n"
"        float2 cur_origin = float2(u.cursor_x - u.cursor_hotspot_x, u.cursor_y - u.cursor_hotspot_y);\n"
"        float2 cur_local = src_px - cur_origin;\n"
"        if (cur_local.x >= 0.0f && cur_local.x < u.cursor_w &&\n"
"            cur_local.y >= 0.0f && cur_local.y < u.cursor_h) {\n"
"            float2 cur_uv = (cur_local + 0.5f) / float2(u.cursor_w, u.cursor_h);\n"
"            float4 cpx = cursor_tex.sample(lin, cur_uv);\n"
"            rgb = mix(rgb, cpx.rgb, clamp(cpx.a, 0.0f, 1.0f));\n"
"        }\n"
"    }\n"
"    return rgb;\n"
"}\n"
"\n"
"fragment float4 unbezel_ios_present_fs(\n"
"    VsOut in [[stage_in]],\n"
"    texture2d<float, access::sample> desktop_tex [[texture(0)]],\n"
"    texture2d<float, access::sample> cursor_tex [[texture(1)]],\n"
"    constant PresentUniforms &u [[buffer(0)]]\n"
") {\n"
"    float2 src_uv = float2(in.uv.x * u.u_scale + u.u_offset, in.uv.y * u.v_scale + u.v_offset);\n"
"    float3 rgb = sample_desktop_with_cursor(src_uv, desktop_tex, cursor_tex, u);\n"
"\n"
"    if (u.magnifier_active != 0u) {\n"
"        float min_dim = min(u.dst_width, u.dst_height);\n"
"        float radius = clamp(min_dim * 0.145f, 52.0f, 140.0f);\n"
"        float ring_w = max(2.0f, min_dim * 0.0025f);\n"
"        float2 frag_px = in.uv * float2(u.dst_width, u.dst_height);\n"
"        float sx = (u.magnifier_x - u.u_offset) / max(u.u_scale, 1e-5f);\n"
"        float sy = (u.magnifier_y - u.v_offset) / max(u.v_scale, 1e-5f);\n"
"        float2 center_px = clamp(\n"
"            float2(sx * u.dst_width, sy * u.dst_height),\n"
"            float2(radius + 8.0f),\n"
"            max(float2(radius + 8.0f), float2(u.dst_width, u.dst_height) - float2(radius + 8.0f))\n"
"        );\n"
"        float dist = length(frag_px - center_px);\n"
"        float shadow_outer = radius + ring_w + 6.0f;\n"
"        if (dist < shadow_outer) {\n"
"            float inv_mag = 1.0f / max(u.magnifier_zoom, 1.0f);\n"
"            float2 delta_uv = ((frag_px - center_px) / max(float2(u.dst_width, u.dst_height), float2(1.0f)))\n"
"                * float2(u.u_scale, u.v_scale) * inv_mag;\n"
"            float2 mag_uv = float2(u.magnifier_x, u.magnifier_y) + delta_uv;\n"
"            float3 mag_rgb = sample_desktop_with_cursor(mag_uv, desktop_tex, cursor_tex, u);\n"
"            float inner_mask = 1.0f - smoothstep(radius - 1.0f, radius, dist);\n"
"            float ring_mask = smoothstep(radius - 1.0f, radius, dist)\n"
"                * (1.0f - smoothstep(radius + ring_w - 0.5f, radius + ring_w + 0.5f, dist));\n"
"            float shadow_mask = (1.0f - smoothstep(radius + ring_w, shadow_outer, dist))\n"
"                * smoothstep(radius, radius + ring_w, dist);\n"
"            rgb = mix(rgb, rgb * 0.65f, shadow_mask * 0.65f);\n"
"            rgb = mix(rgb, mag_rgb, inner_mask);\n"
"            rgb = mix(rgb, float3(0.95f, 0.97f, 1.0f), ring_mask * 0.88f);\n"
"        }\n"
"    }\n"
"    return float4(rgb, 1.0f);\n"
"}\n";

static id<MTLTexture> ios_metal_ensure_texture(
    id<MTLDevice> device,
    void **slot_retained,
    uint32_t *slot_w,
    uint32_t *slot_h,
    uint32_t w,
    uint32_t h,
    MTLPixelFormat fmt,
    MTLTextureUsage usage,
    bool *out_reallocated
) {
    if (out_reallocated != NULL) *out_reallocated = false;
    if (*slot_retained != NULL && *slot_w == w && *slot_h == h) {
        return (__bridge id<MTLTexture>)(*slot_retained);
    }
    if (*slot_retained != NULL) {
        (void)CFBridgingRelease(*slot_retained);
        *slot_retained = NULL;
        *slot_w = 0;
        *slot_h = 0;
    }
    MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:fmt
                                                                                    width:w
                                                                                   height:h
                                                                                mipmapped:NO];
    desc.storageMode = MTLStorageModeShared;
    desc.usage = usage;
    id<MTLTexture> tex = [device newTextureWithDescriptor:desc];
    if (tex == nil) return nil;
    *slot_retained = (void *)CFBridgingRetain(tex);
    *slot_w = w;
    *slot_h = h;
    if (out_reallocated != NULL) *out_reallocated = true;
    return tex;
}

static void ios_metal_release_active_planes_locked(UnbezelIosMetalPresenter *p) {
    for (size_t i = 0; i < 2; i++) {
        if (p->active_planes[i] != NULL) {
            CFRelease(p->active_planes[i]);
            p->active_planes[i] = NULL;
        }
    }
}

static void ios_metal_upload_rgba_rects(
    id<MTLTexture> tex,
    const uint8_t *rgba,
    uint32_t w,
    uint32_t h,
    const UnbezelIosRect *rects,
    uint32_t rect_count,
    bool full_frame
) {
    size_t row_bytes = (size_t)w * 4u;
    if (full_frame || rects == NULL || rect_count == 0) {
        [tex replaceRegion:MTLRegionMake2D(0, 0, w, h)
               mipmapLevel:0
                 withBytes:rgba
               bytesPerRow:row_bytes];
        return;
    }
    for (uint32_t i = 0; i < rect_count; i++) {
        uint32_t rx = rects[i].x;
        uint32_t ry = rects[i].y;
        uint32_t rw = rects[i].width;
        uint32_t rh = rects[i].height;
        if (rw == 0 || rh == 0 || rx >= w || ry >= h) continue;
        if (rw > w - rx) rw = w - rx;
        if (rh > h - ry) rh = h - ry;
        const uint8_t *src = rgba + ((size_t)ry * row_bytes) + ((size_t)rx * 4u);
        [tex replaceRegion:MTLRegionMake2D(rx, ry, rw, rh)
               mipmapLevel:0
                 withBytes:src
               bytesPerRow:row_bytes];
    }
}

int32_t unbezel_ios_metal_presenter_create(
    UnbezelIosMetalPresenter **out_presenter,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_presenter != NULL) *out_presenter = NULL;
    if (out_presenter == NULL) {
        ios_write_err(err_buf, err_buf_len, "null out_presenter");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    @autoreleasepool {
        @try {
            id<MTLDevice> device = MTLCreateSystemDefaultDevice();
            if (device == nil) {
                ios_write_err(err_buf, err_buf_len, "MTLCreateSystemDefaultDevice returned nil");
                return UNBEZEL_IOS_UNAVAILABLE;
            }
            id<MTLCommandQueue> queue = [device newCommandQueue];
            if (queue == nil) {
                ios_write_err(err_buf, err_buf_len, "MTLDevice newCommandQueue returned nil");
                return UNBEZEL_IOS_ERROR;
            }

            NSError *err = nil;
            id<MTLLibrary> lib = [device newLibraryWithSource:kUnbezelIosMetalMslSource
                                                      options:nil
                                                        error:&err];
            if (lib == nil) {
                ios_write_err(err_buf, err_buf_len, err ? err.localizedDescription.UTF8String : "MSL compile failed");
                return UNBEZEL_IOS_ERROR;
            }
            id<MTLFunction> comp_fn = [lib newFunctionWithName:@"unbezel_ios_hybrid_cas_compose"];
            id<MTLFunction> vs_fn = [lib newFunctionWithName:@"unbezel_ios_present_vs"];
            id<MTLFunction> fs_fn = [lib newFunctionWithName:@"unbezel_ios_present_fs"];
            if (comp_fn == nil || vs_fn == nil || fs_fn == nil) {
                ios_write_err(err_buf, err_buf_len, "failed to look up iOS Metal shader functions");
                return UNBEZEL_IOS_ERROR;
            }

            id<MTLComputePipelineState> comp_pso = [device newComputePipelineStateWithFunction:comp_fn error:&err];
            if (comp_pso == nil) {
                ios_write_err(err_buf, err_buf_len, err ? err.localizedDescription.UTF8String : "compute PSO failed");
                return UNBEZEL_IOS_ERROR;
            }

            MTLRenderPipelineDescriptor *rp_desc = [[MTLRenderPipelineDescriptor alloc] init];
            rp_desc.vertexFunction = vs_fn;
            rp_desc.fragmentFunction = fs_fn;
            rp_desc.colorAttachments[0].pixelFormat = MTLPixelFormatBGRA8Unorm;
            id<MTLRenderPipelineState> render_pso = [device newRenderPipelineStateWithDescriptor:rp_desc error:&err];
            if (render_pso == nil) {
                ios_write_err(err_buf, err_buf_len, err ? err.localizedDescription.UTF8String : "render PSO failed");
                return UNBEZEL_IOS_ERROR;
            }

            MTLTextureDescriptor *d_rgba = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm width:1 height:1 mipmapped:NO];
            d_rgba.storageMode = MTLStorageModeShared;
            d_rgba.usage = MTLTextureUsageShaderRead;
            id<MTLTexture> dummy_rgba = [device newTextureWithDescriptor:d_rgba];

            MTLTextureDescriptor *d_r8u = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR8Uint width:1 height:1 mipmapped:NO];
            d_r8u.storageMode = MTLStorageModeShared;
            d_r8u.usage = MTLTextureUsageShaderRead;
            id<MTLTexture> dummy_r8u = [device newTextureWithDescriptor:d_r8u];
            if (dummy_rgba == nil || dummy_r8u == nil) {
                ios_write_err(err_buf, err_buf_len, "failed to allocate iOS Metal dummy textures");
                return UNBEZEL_IOS_ERROR;
            }

            CVMetalTextureCacheRef cache = NULL;
            CVReturn cv_ret = CVMetalTextureCacheCreate(kCFAllocatorDefault, NULL, device, NULL, &cache);
            if (cv_ret != kCVReturnSuccess || cache == NULL) {
                ios_write_osstatus_err(err_buf, err_buf_len, "CVMetalTextureCacheCreate failed", (OSStatus)cv_ret);
                return UNBEZEL_IOS_ERROR;
            }

            UnbezelIosMetalPresenter *p = (UnbezelIosMetalPresenter *)calloc(1, sizeof(UnbezelIosMetalPresenter));
            if (p == NULL) {
                CFRelease(cache);
                ios_write_err(err_buf, err_buf_len, "calloc failed for UnbezelIosMetalPresenter");
                return UNBEZEL_IOS_ERROR;
            }
            if (pthread_mutex_init(&p->lock, NULL) != 0) {
                CFRelease(cache);
                free(p);
                ios_write_err(err_buf, err_buf_len, "pthread_mutex_init failed");
                return UNBEZEL_IOS_ERROR;
            }
            p->mtl_device_retained = (void *)CFBridgingRetain(device);
            p->mtl_queue_retained = (void *)CFBridgingRetain(queue);
            p->mtl_compose_pso_retained = (void *)CFBridgingRetain(comp_pso);
            p->mtl_render_pso_retained = (void *)CFBridgingRetain(render_pso);
            p->mtl_dummy_rgba_retained = (void *)CFBridgingRetain(dummy_rgba);
            p->mtl_dummy_r8u_retained = (void *)CFBridgingRetain(dummy_r8u);
            p->texture_cache = cache;
            p->display_scale = 1.0f;
            atomic_init(&p->detached, true);

            *out_presenter = p;
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal presenter create threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

int32_t unbezel_ios_metal_presenter_attach(
    UnbezelIosMetalPresenter *p,
    void *raw_metal_layer,
    uint32_t width,
    uint32_t height,
    float scale,
    char *err_buf,
    size_t err_buf_len
) {
    if (p == NULL || raw_metal_layer == NULL || width == 0 || height == 0) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to ios_metal_presenter_attach");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;

            /* Synchronously drain any previous command buffer before rebinding layer. */
            if (p->last_cmd_retained != NULL) {
                id<MTLCommandBuffer> prev_cmd = (id<MTLCommandBuffer>)CFBridgingRelease(p->last_cmd_retained);
                p->last_cmd_retained = NULL;
                [prev_cmd waitUntilCompleted];
            }
            if (p->metal_layer_retained != NULL) {
                (void)CFBridgingRelease(p->metal_layer_retained);
                p->metal_layer_retained = NULL;
            }

            CAMetalLayer *layer = (__bridge CAMetalLayer *)raw_metal_layer;
            if (layer == nil || ![layer isKindOfClass:[CAMetalLayer class]]) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "attached pointer is not a CAMetalLayer");
                return UNBEZEL_IOS_INVALID_ARG;
            }

            id<MTLDevice> device = (__bridge id<MTLDevice>)p->mtl_device_retained;
            [CATransaction begin];
            @try {
                [CATransaction setDisableActions:YES];
                layer.device = device;
                layer.pixelFormat = MTLPixelFormatBGRA8Unorm;
                layer.framebufferOnly = YES;
                layer.drawableSize = CGSizeMake((CGFloat)width, (CGFloat)height);
                if (scale > 0.0f && isfinite(scale)) {
                    layer.contentsScale = (CGFloat)scale;
                }
            } @finally {
                [CATransaction commit];
            }

            p->metal_layer_retained = (void *)CFBridgingRetain(layer);
            p->drawable_w = width;
            p->drawable_h = height;
            p->display_scale = (scale > 0.0f && isfinite(scale)) ? scale : 1.0f;
            atomic_store_explicit(&p->detached, false, memory_order_release);

            locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal attach threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

int32_t unbezel_ios_metal_presenter_resize(
    UnbezelIosMetalPresenter *p,
    uint32_t width,
    uint32_t height,
    float scale,
    char *err_buf,
    size_t err_buf_len
) {
    if (p == NULL || width == 0 || height == 0) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to ios_metal_presenter_resize");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            p->drawable_w = width;
            p->drawable_h = height;
            if (scale > 0.0f && isfinite(scale)) {
                p->display_scale = scale;
            }
            if (p->metal_layer_retained != NULL && !atomic_load_explicit(&p->detached, memory_order_acquire)) {
                CAMetalLayer *layer = (__bridge CAMetalLayer *)p->metal_layer_retained;
                [CATransaction begin];
                @try {
                    [CATransaction setDisableActions:YES];
                    layer.drawableSize = CGSizeMake((CGFloat)width, (CGFloat)height);
                    layer.contentsScale = (CGFloat)p->display_scale;
                } @finally {
                    [CATransaction commit];
                }
            }
            locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal resize threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

int32_t unbezel_ios_metal_presenter_upload_cursor(
    UnbezelIosMetalPresenter *p,
    const uint8_t *rgba,
    uint32_t width,
    uint32_t height,
    char *err_buf,
    size_t err_buf_len
) {
    if (p == NULL || rgba == NULL || width == 0 || height == 0 || width > 256 || height > 256) {
        ios_write_err(err_buf, err_buf_len, "invalid cursor bitmap for iOS Metal upload");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            id<MTLDevice> device = (__bridge id<MTLDevice>)p->mtl_device_retained;
            id<MTLTexture> cur_tex = ios_metal_ensure_texture(
                device,
                &p->mtl_cursor_tex_retained,
                &p->cursor_w,
                &p->cursor_h,
                width,
                height,
                MTLPixelFormatRGBA8Unorm,
                MTLTextureUsageShaderRead,
                NULL
            );
            if (cur_tex == nil) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "failed to allocate iOS Metal cursor texture");
                return UNBEZEL_IOS_ERROR;
            }
            [cur_tex replaceRegion:MTLRegionMake2D(0, 0, width, height)
                       mipmapLevel:0
                         withBytes:rgba
                       bytesPerRow:(size_t)width * 4u];
            locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal cursor upload threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

static int32_t ios_metal_render_to_drawable_locked(
    UnbezelIosMetalPresenter *p,
    id<MTLCommandBuffer> cmd,
    id<MTLTexture> desktop_tex,
    const UnbezelIosViewportUniforms *vp_uniforms,
    char *err_buf,
    size_t err_buf_len
) {
    if (p->metal_layer_retained == NULL || atomic_load_explicit(&p->detached, memory_order_acquire)) {
        ios_write_err(err_buf, err_buf_len, "iOS Metal layer detached");
        return UNBEZEL_IOS_UNAVAILABLE;
    }
    CAMetalLayer *layer = (__bridge CAMetalLayer *)p->metal_layer_retained;
    id<CAMetalDrawable> drawable = [layer nextDrawable];
    if (drawable == nil) {
        ios_write_err(err_buf, err_buf_len, "CAMetalLayer nextDrawable returned nil");
        return UNBEZEL_IOS_TIMEOUT;
    }

    MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
    rpd.colorAttachments[0].texture = drawable.texture;
    rpd.colorAttachments[0].loadAction = MTLLoadActionClear;
    rpd.colorAttachments[0].storeAction = MTLStoreActionStore;
    rpd.colorAttachments[0].clearColor = MTLClearColorMake(
        vp_uniforms->backdrop_r, vp_uniforms->backdrop_g, vp_uniforms->backdrop_b, 1.0
    );

    id<MTLRenderPipelineState> rpso = (__bridge id<MTLRenderPipelineState>)p->mtl_render_pso_retained;
    id<MTLTexture> cursor_tex = (p->mtl_cursor_tex_retained != NULL)
        ? (__bridge id<MTLTexture>)p->mtl_cursor_tex_retained
        : (__bridge id<MTLTexture>)p->mtl_dummy_rgba_retained;

    id<MTLRenderCommandEncoder> renc = [cmd renderCommandEncoderWithDescriptor:rpd];
    [renc setRenderPipelineState:rpso];
    [renc setFragmentTexture:desktop_tex atIndex:0];
    [renc setFragmentTexture:cursor_tex atIndex:1];
    [renc setFragmentBytes:vp_uniforms length:sizeof(*vp_uniforms) atIndex:0];
    [renc drawPrimitives:MTLPrimitiveTypeTriangle vertexStart:0 vertexCount:3];
    [renc endEncoding];
    [cmd presentDrawable:drawable];
    return UNBEZEL_IOS_OK;
}

int32_t unbezel_ios_metal_presenter_present_hybrid(
    UnbezelIosMetalPresenter *p,
    CVPixelBufferRef pb,
    const uint8_t *lossless_rgba,
    size_t lossless_rgba_len,
    const UnbezelIosRect *dirty_rects,
    uint32_t dirty_rect_count,
    const uint8_t *tile_mask_r8,
    uint32_t mask_cols,
    uint32_t mask_rows,
    uint32_t tile_size,
    float cas_sharpness,
    const UnbezelIosViewportUniforms *vp_uniforms,
    UnbezelIosComposeOut *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_info != NULL) memset(out_info, 0, sizeof(*out_info));
    if (p == NULL || pb == NULL || vp_uniforms == NULL || out_info == NULL) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to ios_metal_presenter_present_hybrid");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    if (atomic_load_explicit(&p->detached, memory_order_acquire)) {
        ios_write_err(err_buf, err_buf_len, "iOS Metal presenter detached; GPU submit blocked");
        return UNBEZEL_IOS_UNAVAILABLE;
    }

    uint64_t total_t0_ns = ios_monotonic_now_ns();
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) {
        ios_write_err(err_buf, err_buf_len, "invalid CVPixelBuffer dimensions");
        return UNBEZEL_IOS_ERROR;
    }
    size_t expected_rgba = w * h * 4u;
    bool use_mask = (lossless_rgba != NULL && tile_mask_r8 != NULL &&
                     mask_cols > 0 && mask_rows > 0 && tile_size > 0);
    if (use_mask && lossless_rgba_len < expected_rgba) {
        ios_write_err(err_buf, err_buf_len, "lossless_rgba shorter than width*height*4");
        return UNBEZEL_IOS_INVALID_ARG;
    }

    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    uint8_t plane_count = 0;
    uint32_t shader_mode = 0;
    bool full_range = false;
    MTLPixelFormat mtl_fmt[2] = { MTLPixelFormatInvalid, MTLPixelFormatInvalid };
    size_t plane_w[2] = { 0, 0 };
    size_t plane_h[2] = { 0, 0 };
    size_t bpp[2] = { 4, 0 };

    if (fmt == kCVPixelFormatType_32BGRA) {
        plane_count = 1; shader_mode = 0;
        mtl_fmt[0] = MTLPixelFormatBGRA8Unorm; plane_w[0] = w; plane_h[0] = h; bpp[0] = 4;
    } else if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) return UNBEZEL_IOS_ERROR;
        plane_count = 2; shader_mode = 1;
        full_range = (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR8Unorm; plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0); plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0); bpp[0] = 1;
        mtl_fmt[1] = MTLPixelFormatRG8Unorm; plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1); plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1); bpp[1] = 2;
    } else if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) return UNBEZEL_IOS_ERROR;
        plane_count = 2; shader_mode = 2;
        full_range = (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR16Unorm; plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0); plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0); bpp[0] = 2;
        mtl_fmt[1] = MTLPixelFormatRG16Unorm; plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1); plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1); bpp[1] = 4;
    } else if (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) return UNBEZEL_IOS_ERROR;
        plane_count = 2; shader_mode = 3;
        full_range = (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR8Unorm; plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0); plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0); bpp[0] = 1;
        mtl_fmt[1] = MTLPixelFormatRG8Unorm; plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1); plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1); bpp[1] = 2;
    } else if (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) return UNBEZEL_IOS_ERROR;
        plane_count = 2; shader_mode = 4;
        full_range = (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR16Unorm; plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0); plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0); bpp[0] = 2;
        mtl_fmt[1] = MTLPixelFormatRG16Unorm; plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1); plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1); bpp[1] = 4;
    } else {
        ios_write_err(err_buf, err_buf_len, "unsupported CVPixelBuffer format for iOS Metal");
        return UNBEZEL_IOS_UNAVAILABLE;
    }

    int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
    if (shader_mode != 0) {
        ios_yuv_q10_coeffs(ios_detect_yuv_matrix(pb), full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
    }

    @autoreleasepool {
        BOOL locked = NO;
        CVMetalTextureRef new_tex[2] = { NULL, NULL };
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            if (atomic_load_explicit(&p->detached, memory_order_acquire) || p->metal_layer_retained == NULL) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "iOS Metal presenter detached");
                return UNBEZEL_IOS_UNAVAILABLE;
            }

            id<MTLDevice> device = (__bridge id<MTLDevice>)p->mtl_device_retained;
            id<MTLCommandQueue> queue = (__bridge id<MTLCommandQueue>)p->mtl_queue_retained;
            id<MTLComputePipelineState> comp_pso = (__bridge id<MTLComputePipelineState>)p->mtl_compose_pso_retained;
            id<MTLTexture> dummy_rgba = (__bridge id<MTLTexture>)p->mtl_dummy_rgba_retained;
            id<MTLTexture> dummy_r8u = (__bridge id<MTLTexture>)p->mtl_dummy_r8u_retained;

            uint64_t bind_t0_ns = ios_monotonic_now_ns();
            id<MTLTexture> mtl0 = nil;
            id<MTLTexture> mtl1 = dummy_rgba;
            bool zero_copy = false;
            IOSurfaceRef io_surf = CVPixelBufferGetIOSurface(pb);
            uint32_t surface_id = (io_surf != NULL) ? (uint32_t)IOSurfaceGetID(io_surf) : 0u;

            if (io_surf != NULL && p->texture_cache != NULL) {
                CVReturn cv0 = CVMetalTextureCacheCreateTextureFromImage(
                    kCFAllocatorDefault, p->texture_cache, pb, NULL, mtl_fmt[0], plane_w[0], plane_h[0], 0, &new_tex[0]
                );
                if (cv0 == kCVReturnSuccess && new_tex[0] != NULL) {
                    mtl0 = CVMetalTextureGetTexture(new_tex[0]);
                    if (plane_count == 2) {
                        CVReturn cv1 = CVMetalTextureCacheCreateTextureFromImage(
                            kCFAllocatorDefault, p->texture_cache, pb, NULL, mtl_fmt[1], plane_w[1], plane_h[1], 1, &new_tex[1]
                        );
                        if (cv1 == kCVReturnSuccess && new_tex[1] != NULL) {
                            mtl1 = CVMetalTextureGetTexture(new_tex[1]);
                            zero_copy = true;
                        } else {
                            CFRelease(new_tex[0]); new_tex[0] = NULL;
                            mtl0 = nil;
                        }
                    } else {
                        zero_copy = true;
                    }
                }
            }

            /* Graceful Simulator / non-IOSurface staging texture fallback. */
            if (mtl0 == nil) {
                if (CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
                    locked = NO;
                    pthread_mutex_unlock(&p->lock);
                    ios_write_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress failed in Metal fallback");
                    return UNBEZEL_IOS_ERROR;
                }
                mtl0 = ios_metal_ensure_texture(
                    device, &p->mtl_fallback_plane0_retained, &p->fallback_p0_w, &p->fallback_p0_h,
                    (uint32_t)plane_w[0], (uint32_t)plane_h[0], mtl_fmt[0], MTLTextureUsageShaderRead, NULL
                );
                if (mtl0 != nil) {
                    const void *base0 = (plane_count == 1)
                        ? CVPixelBufferGetBaseAddress(pb)
                        : CVPixelBufferGetBaseAddressOfPlane(pb, 0);
                    size_t stride0 = (plane_count == 1)
                        ? CVPixelBufferGetBytesPerRow(pb)
                        : CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                    if (base0 != NULL && stride0 >= plane_w[0] * bpp[0]) {
                        [mtl0 replaceRegion:MTLRegionMake2D(0, 0, plane_w[0], plane_h[0])
                                mipmapLevel:0 withBytes:base0 bytesPerRow:stride0];
                    }
                }
                if (plane_count == 2) {
                    mtl1 = ios_metal_ensure_texture(
                        device, &p->mtl_fallback_plane1_retained, &p->fallback_p1_w, &p->fallback_p1_h,
                        (uint32_t)plane_w[1], (uint32_t)plane_h[1], mtl_fmt[1], MTLTextureUsageShaderRead, NULL
                    );
                    const void *base1 = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
                    size_t stride1 = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                    if (mtl1 != nil && base1 != NULL && stride1 >= plane_w[1] * bpp[1]) {
                        [mtl1 replaceRegion:MTLRegionMake2D(0, 0, plane_w[1], plane_h[1])
                                mipmapLevel:0 withBytes:base1 bytesPerRow:stride1];
                    }
                }
                CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
                if (mtl0 == nil || (plane_count == 2 && mtl1 == nil)) {
                    locked = NO;
                    pthread_mutex_unlock(&p->lock);
                    ios_write_err(err_buf, err_buf_len, "failed to upload fallback Metal planes");
                    return UNBEZEL_IOS_ERROR;
                }
            }
            uint64_t bind_t1_ns = ios_monotonic_now_ns();

            id<MTLTexture> composed_tex = ios_metal_ensure_texture(
                device, &p->mtl_composed_tex_retained, &p->composed_w, &p->composed_h,
                (uint32_t)w, (uint32_t)h, MTLPixelFormatRGBA8Unorm,
                MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead, NULL
            );
            if (composed_tex == nil) {
                if (new_tex[0] != NULL) CFRelease(new_tex[0]);
                if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "failed to allocate iOS composed texture");
                return UNBEZEL_IOS_ERROR;
            }

            id<MTLTexture> lossless_tex = dummy_rgba;
            id<MTLTexture> mask_tex = dummy_r8u;
            uint32_t sharp_tiles = 0;
            uint32_t video_tiles = 0;

            if (use_mask) {
                bool lossless_realloc = false;
                lossless_tex = ios_metal_ensure_texture(
                    device, &p->mtl_lossless_tex_retained, &p->lossless_w, &p->lossless_h,
                    (uint32_t)w, (uint32_t)h, MTLPixelFormatRGBA8Unorm, MTLTextureUsageShaderRead,
                    &lossless_realloc
                );
                mask_tex = ios_metal_ensure_texture(
                    device, &p->mtl_mask_tex_retained, &p->mask_w, &p->mask_h,
                    mask_cols, mask_rows, MTLPixelFormatR8Uint, MTLTextureUsageShaderRead, NULL
                );
                if (lossless_tex == nil || mask_tex == nil) {
                    if (new_tex[0] != NULL) CFRelease(new_tex[0]);
                    if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                    locked = NO;
                    pthread_mutex_unlock(&p->lock);
                    ios_write_err(err_buf, err_buf_len, "failed to allocate iOS hybrid textures");
                    return UNBEZEL_IOS_ERROR;
                }
                ios_metal_upload_rgba_rects(
                    lossless_tex, lossless_rgba, (uint32_t)w, (uint32_t)h,
                    dirty_rects, dirty_rect_count, lossless_realloc
                );
                [mask_tex replaceRegion:MTLRegionMake2D(0, 0, mask_cols, mask_rows)
                            mipmapLevel:0
                              withBytes:tile_mask_r8
                            bytesPerRow:mask_cols];
                size_t total_mask = (size_t)mask_cols * (size_t)mask_rows;
                for (size_t i = 0; i < total_mask; i++) {
                    if (tile_mask_r8[i] == 0) sharp_tiles++;
                    else video_tiles++;
                }
            }

            UnbezelIosCasUniforms u;
            memset(&u, 0, sizeof(u));
            u.width = (uint32_t)w;
            u.height = (uint32_t)h;
            u.tile_size = use_mask ? tile_size : 64u;
            u.mask_cols = use_mask ? mask_cols : 1u;
            u.mask_rows = use_mask ? mask_rows : 1u;
            u.mode = shader_mode;
            u.has_mask = use_mask ? 1u : 0u;
            u.cas_sharpness = (cas_sharpness > 0.0f) ? cas_sharpness : 0.0f;
            if (shader_mode == 2u || shader_mode == 4u) {
                u.y_off = full_range ? 0.0f : 64.0f;
                u.inv_scale = 1.0f / (4096.0f * 255.0f);
            } else {
                u.y_off = full_range ? 0.0f : 16.0f;
                u.inv_scale = 1.0f / (1024.0f * 255.0f);
            }
            u.c_y = (float)c_y;
            u.c_rv = (float)c_rv;
            u.c_gu = (float)c_gu;
            u.c_gv = (float)c_gv;
            u.c_bu = (float)c_bu;

            uint64_t gpu_t0_ns = ios_monotonic_now_ns();
            id<MTLCommandBuffer> cmd = [queue commandBuffer];
            id<MTLComputeCommandEncoder> cenc = [cmd computeCommandEncoder];
            [cenc setComputePipelineState:comp_pso];
            [cenc setTexture:mtl0 atIndex:0];
            [cenc setTexture:mtl1 atIndex:1];
            [cenc setTexture:lossless_tex atIndex:2];
            [cenc setTexture:mask_tex atIndex:3];
            [cenc setTexture:composed_tex atIndex:4];
            [cenc setBytes:&u length:sizeof(u) atIndex:0];
            [cenc dispatchThreadgroups:MTLSizeMake((w + 15) / 16, (h + 15) / 16, 1)
                 threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
            [cenc endEncoding];

            int32_t render_rc = ios_metal_render_to_drawable_locked(
                p, cmd, composed_tex, vp_uniforms, err_buf, err_buf_len
            );
            if (render_rc != UNBEZEL_IOS_OK) {
                if (new_tex[0] != NULL) CFRelease(new_tex[0]);
                if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                return render_rc;
            }

            [cmd commit];
            if (p->last_cmd_retained != NULL) {
                (void)CFBridgingRelease(p->last_cmd_retained);
            }
            p->last_cmd_retained = (void *)CFBridgingRetain(cmd);
            uint64_t gpu_t1_ns = ios_monotonic_now_ns();

            ios_metal_release_active_planes_locked(p);
            p->active_planes[0] = new_tex[0];
            p->active_planes[1] = new_tex[1];
            new_tex[0] = NULL;
            new_tex[1] = NULL;
            if (p->last_video_pb != NULL) {
                CVPixelBufferRelease(p->last_video_pb);
            }
            p->last_video_pb = CVPixelBufferRetain(pb);
            if (p->texture_cache != NULL) {
                CVMetalTextureCacheFlush(p->texture_cache, 0);
            }

            uint64_t total_t1_ns = ios_monotonic_now_ns();
            out_info->bind_latency_us = (bind_t1_ns >= bind_t0_ns) ? ((bind_t1_ns - bind_t0_ns) / 1000ULL) : 0ULL;
            out_info->gpu_compose_us = (gpu_t1_ns >= gpu_t0_ns) ? ((gpu_t1_ns - gpu_t0_ns) / 1000ULL) : 0ULL;
            out_info->total_us = (total_t1_ns >= total_t0_ns) ? ((total_t1_ns - total_t0_ns) / 1000ULL) : 0ULL;
            out_info->width = (uint32_t)w;
            out_info->height = (uint32_t)h;
            out_info->iosurface_id = surface_id;
            out_info->sharp_tiles = sharp_tiles;
            out_info->video_tiles = video_tiles;
            out_info->zero_copy = zero_copy ? 1u : 0u;
            out_info->cas_applied = (u.cas_sharpness > 0.001f) ? 1u : 0u;
            out_info->hybrid_mask_applied = use_mask ? 1u : 0u;
            p->last_frame_source = 1u;

            locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            if (new_tex[0] != NULL) CFRelease(new_tex[0]);
            if (new_tex[1] != NULL) CFRelease(new_tex[1]);
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal present_hybrid threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

int32_t unbezel_ios_metal_presenter_present_rgba_dirty(
    UnbezelIosMetalPresenter *p,
    const uint8_t *rgba,
    size_t rgba_len,
    uint32_t width,
    uint32_t height,
    const UnbezelIosRect *dirty_rects,
    uint32_t dirty_rect_count,
    const UnbezelIosViewportUniforms *vp_uniforms,
    UnbezelIosComposeOut *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_info != NULL) memset(out_info, 0, sizeof(*out_info));
    if (p == NULL || rgba == NULL || width == 0 || height == 0 || vp_uniforms == NULL || out_info == NULL) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to ios_metal_presenter_present_rgba_dirty");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    if ((size_t)width > SIZE_MAX / 4u || (size_t)height > (SIZE_MAX / 4u) / (size_t)width) {
        ios_write_err(err_buf, err_buf_len, "RGBA dimensions overflow");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    size_t needed = (size_t)width * (size_t)height * 4u;
    if (rgba_len < needed) {
        ios_write_err(err_buf, err_buf_len, "RGBA buffer smaller than width*height*4");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    if (atomic_load_explicit(&p->detached, memory_order_acquire)) {
        ios_write_err(err_buf, err_buf_len, "iOS Metal presenter detached; GPU submit blocked");
        return UNBEZEL_IOS_UNAVAILABLE;
    }

    uint64_t t0_ns = ios_monotonic_now_ns();
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            if (atomic_load_explicit(&p->detached, memory_order_acquire) || p->metal_layer_retained == NULL) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "iOS Metal presenter detached");
                return UNBEZEL_IOS_UNAVAILABLE;
            }
            id<MTLDevice> device = (__bridge id<MTLDevice>)p->mtl_device_retained;
            id<MTLCommandQueue> queue = (__bridge id<MTLCommandQueue>)p->mtl_queue_retained;

            bool reallocated = false;
            id<MTLTexture> desktop_tex = ios_metal_ensure_texture(
                device, &p->mtl_lossless_tex_retained, &p->lossless_w, &p->lossless_h,
                width, height, MTLPixelFormatRGBA8Unorm, MTLTextureUsageShaderRead, &reallocated
            );
            if (desktop_tex == nil) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "failed to allocate iOS RGBA desktop texture");
                return UNBEZEL_IOS_ERROR;
            }
            ios_metal_upload_rgba_rects(
                desktop_tex, rgba, width, height, dirty_rects, dirty_rect_count, reallocated
            );

            id<MTLCommandBuffer> cmd = [queue commandBuffer];
            int32_t render_rc = ios_metal_render_to_drawable_locked(
                p, cmd, desktop_tex, vp_uniforms, err_buf, err_buf_len
            );
            if (render_rc != UNBEZEL_IOS_OK) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                return render_rc;
            }
            [cmd commit];
            if (p->last_cmd_retained != NULL) {
                (void)CFBridgingRelease(p->last_cmd_retained);
            }
            p->last_cmd_retained = (void *)CFBridgingRetain(cmd);
            if (p->last_video_pb != NULL) {
                CVPixelBufferRelease(p->last_video_pb);
                p->last_video_pb = NULL;
            }

            uint64_t t1_ns = ios_monotonic_now_ns();
            out_info->total_us = (t1_ns >= t0_ns) ? ((t1_ns - t0_ns) / 1000ULL) : 0ULL;
            out_info->gpu_compose_us = out_info->total_us;
            out_info->width = width;
            out_info->height = height;
            p->last_frame_source = 2u;
            locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal present_rgba_dirty threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

int32_t unbezel_ios_metal_presenter_re_present(
    UnbezelIosMetalPresenter *p,
    const UnbezelIosViewportUniforms *vp_uniforms,
    char *err_buf,
    size_t err_buf_len
) {
    if (p == NULL || vp_uniforms == NULL) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to ios_metal_presenter_re_present");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    if (atomic_load_explicit(&p->detached, memory_order_acquire)) {
        ios_write_err(err_buf, err_buf_len, "iOS Metal presenter detached; GPU submit blocked");
        return UNBEZEL_IOS_UNAVAILABLE;
    }
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            if (atomic_load_explicit(&p->detached, memory_order_acquire) || p->metal_layer_retained == NULL) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                ios_write_err(err_buf, err_buf_len, "iOS Metal presenter detached");
                return UNBEZEL_IOS_UNAVAILABLE;
            }
            id<MTLTexture> cached_tex = nil;
            if (p->last_frame_source == 1u &&
                p->mtl_composed_tex_retained != NULL &&
                p->composed_w > 0 && p->composed_h > 0) {
                cached_tex = (__bridge id<MTLTexture>)p->mtl_composed_tex_retained;
            } else if (p->last_frame_source == 2u &&
                       p->mtl_lossless_tex_retained != NULL &&
                       p->lossless_w > 0 && p->lossless_h > 0) {
                cached_tex = (__bridge id<MTLTexture>)p->mtl_lossless_tex_retained;
            }
            if (cached_tex == nil) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                return UNBEZEL_IOS_NO_FRAME;
            }
            id<MTLCommandQueue> queue = (__bridge id<MTLCommandQueue>)p->mtl_queue_retained;
            id<MTLCommandBuffer> cmd = [queue commandBuffer];
            int32_t render_rc = ios_metal_render_to_drawable_locked(
                p, cmd, cached_tex, vp_uniforms, err_buf, err_buf_len
            );
            if (render_rc != UNBEZEL_IOS_OK) {
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                return render_rc;
            }
            [cmd commit];
            if (p->last_cmd_retained != NULL) {
                (void)CFBridgingRelease(p->last_cmd_retained);
            }
            p->last_cmd_retained = (void *)CFBridgingRetain(cmd);
            locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal re_present threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

int32_t unbezel_ios_metal_presenter_read_last_bgra(
    UnbezelIosMetalPresenter *p,
    uint8_t *dst,
    size_t dst_len,
    uint32_t *out_width,
    uint32_t *out_height,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_width != NULL) *out_width = 0;
    if (out_height != NULL) *out_height = 0;
    if (p == NULL || dst == NULL || out_width == NULL || out_height == NULL) {
        ios_write_err(err_buf, err_buf_len, "invalid argument to read_last_bgra");
        return UNBEZEL_IOS_INVALID_ARG;
    }
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            if (p->last_cmd_retained != NULL) {
                id<MTLCommandBuffer> cmd = (__bridge id<MTLCommandBuffer>)p->last_cmd_retained;
                [cmd waitUntilCompleted];
            }
            if (p->last_video_pb != NULL) {
                CVPixelBufferRef pb = CVPixelBufferRetain(p->last_video_pb);
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                uint32_t w = (uint32_t)CVPixelBufferGetWidth(pb);
                uint32_t h = (uint32_t)CVPixelBufferGetHeight(pb);
                int32_t rc = ios_pb_read_packed_4ch(pb, dst, dst_len, false, err_buf, err_buf_len);
                CVPixelBufferRelease(pb);
                if (rc == UNBEZEL_IOS_OK) {
                    *out_width = w;
                    *out_height = h;
                }
                return rc;
            }
            if (p->mtl_lossless_tex_retained != NULL && p->lossless_w > 0 && p->lossless_h > 0) {
                uint32_t w = p->lossless_w;
                uint32_t h = p->lossless_h;
                size_t needed = (size_t)w * (size_t)h * 4u;
                if (dst_len < needed) {
                    locked = NO;
                    pthread_mutex_unlock(&p->lock);
                    ios_write_err(err_buf, err_buf_len, "read_last_bgra buffer too small");
                    return UNBEZEL_IOS_INVALID_ARG;
                }
                id<MTLTexture> tex = (__bridge id<MTLTexture>)p->mtl_lossless_tex_retained;
                [tex getBytes:dst bytesPerRow:(size_t)w * 4u fromRegion:MTLRegionMake2D(0, 0, w, h) mipmapLevel:0];
                for (size_t i = 0; i < needed; i += 4u) {
                    uint8_t r = dst[i];
                    dst[i] = dst[i + 2];
                    dst[i + 2] = r;
                    dst[i + 3] = 0xFFu;
                }
                *out_width = w;
                *out_height = h;
                locked = NO;
                pthread_mutex_unlock(&p->lock);
                return UNBEZEL_IOS_OK;
            }
            locked = NO;
            pthread_mutex_unlock(&p->lock);
            ios_write_err(err_buf, err_buf_len, "no frame available for readback");
            return UNBEZEL_IOS_NO_FRAME;
        } @catch (NSException *ex) {
            if (locked) pthread_mutex_unlock(&p->lock);
            ios_write_nsexception(err_buf, err_buf_len, "iOS Metal read_last_bgra threw exception", ex);
            return UNBEZEL_IOS_ERROR;
        }
    }
}

void unbezel_ios_metal_presenter_detach_sync(UnbezelIosMetalPresenter *p) {
    if (p == NULL) return;
    /* Set detached fence BEFORE acquiring lock so any concurrent submitter aborts immediately. */
    atomic_store_explicit(&p->detached, true, memory_order_release);
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            if (p->last_cmd_retained != NULL) {
                id<MTLCommandBuffer> cmd = (id<MTLCommandBuffer>)CFBridgingRelease(p->last_cmd_retained);
                p->last_cmd_retained = NULL;
                /* Synchronously drain in-flight GPU work before iOS suspends app (prevents 0xdead10cc). */
                [cmd waitUntilCompleted];
            }
            if (p->metal_layer_retained != NULL) {
                (void)CFBridgingRelease(p->metal_layer_retained);
                p->metal_layer_retained = NULL;
            }
            ios_metal_release_active_planes_locked(p);
            if (p->texture_cache != NULL) {
                CVMetalTextureCacheFlush(p->texture_cache, 0);
            }
            locked = NO;
            pthread_mutex_unlock(&p->lock);
        } @catch (NSException *ex) {
            (void)ex;
            if (locked) pthread_mutex_unlock(&p->lock);
        }
    }
}

void unbezel_ios_metal_presenter_destroy(UnbezelIosMetalPresenter *p) {
    if (p == NULL) return;
    unbezel_ios_metal_presenter_detach_sync(p);
    @autoreleasepool {
        BOOL locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            locked = YES;
            if (p->last_video_pb != NULL) {
                CVPixelBufferRelease(p->last_video_pb);
                p->last_video_pb = NULL;
            }
            if (p->texture_cache != NULL) {
                CFRelease(p->texture_cache);
                p->texture_cache = NULL;
            }
            void **slots[] = {
                &p->mtl_fallback_plane1_retained,
                &p->mtl_fallback_plane0_retained,
                &p->mtl_cursor_tex_retained,
                &p->mtl_composed_tex_retained,
                &p->mtl_mask_tex_retained,
                &p->mtl_lossless_tex_retained,
                &p->mtl_dummy_r8u_retained,
                &p->mtl_dummy_rgba_retained,
                &p->mtl_render_pso_retained,
                &p->mtl_compose_pso_retained,
                &p->mtl_queue_retained,
                &p->mtl_device_retained,
            };
            for (size_t i = 0; i < sizeof(slots) / sizeof(slots[0]); i++) {
                if (*(slots[i]) != NULL) {
                    (void)CFBridgingRelease(*(slots[i]));
                    *(slots[i]) = NULL;
                }
            }
            locked = NO;
            pthread_mutex_unlock(&p->lock);
        } @catch (NSException *ex) {
            (void)ex;
            if (locked) pthread_mutex_unlock(&p->lock);
        }
        pthread_mutex_destroy(&p->lock);
        free(p);
    }
}

/* =========================================================================
 * 5. iOS 120 Hz ProMotion CADisplayLink Hardware VSync Bridge
 * ========================================================================= */

typedef struct UnbezelIosDisplayLink {
    void *target_retained;
    void *display_link_retained;
    _Atomic uint64_t last_target_vblank_ns;
    _Atomic uint64_t last_callback_ns;
    _Atomic uint64_t period_ns;
    _Atomic bool destroyed;
    /* Refcount tracking caller ownership + any in-flight main-queue dispatch block so
     * `free(dl)` never races a queued `addToRunLoop` or `[link invalidate]` block. */
    _Atomic uint32_t refcount;
    uint32_t timebase_numer;
    uint32_t timebase_denom;
} UnbezelIosDisplayLink;

static uint64_t ios_host_time_to_ns(uint64_t host_time, uint32_t numer, uint32_t denom) {
    if (denom == 0) return host_time;
    __uint128_t scaled = ((__uint128_t)host_time * (__uint128_t)numer) / (__uint128_t)denom;
    return (uint64_t)scaled;
}

@interface UnbezelIosDisplayLinkTarget : NSObject
@property (nonatomic, assign) UnbezelIosDisplayLink *owner;
- (void)onDisplayLink:(CADisplayLink *)link;
@end

@implementation UnbezelIosDisplayLinkTarget
- (void)onDisplayLink:(CADisplayLink *)link {
    UnbezelIosDisplayLink *dl = self.owner;
    if (dl == NULL || atomic_load_explicit(&dl->destroyed, memory_order_acquire)) {
        [link invalidate];
        return;
    }
    CFTimeInterval now_cf = CACurrentMediaTime();
    CFTimeInterval target_cf = link.targetTimestamp;
    CFTimeInterval dur_cf = (target_cf > link.timestamp) ? (target_cf - link.timestamp) : link.duration;
    uint64_t now_ns = ios_host_time_to_ns(mach_absolute_time(), dl->timebase_numer, dl->timebase_denom);
    uint64_t delta_ns = (target_cf > now_cf) ? (uint64_t)((target_cf - now_cf) * 1e9) : 0ULL;
    uint64_t period_ns = (dur_cf > 0.002 && dur_cf < 0.1) ? (uint64_t)(dur_cf * 1e9) : 16666667ULL;

    atomic_store_explicit(&dl->last_target_vblank_ns, now_ns + delta_ns, memory_order_release);
    atomic_store_explicit(&dl->last_callback_ns, now_ns, memory_order_release);
    atomic_store_explicit(&dl->period_ns, period_ns, memory_order_release);
}
@end

int32_t unbezel_ios_display_link_create(UnbezelIosDisplayLink **out_dl) {
    if (out_dl != NULL) *out_dl = NULL;
    if (out_dl == NULL) return UNBEZEL_IOS_INVALID_ARG;
    @autoreleasepool {
        @try {
            UnbezelIosDisplayLink *dl = (UnbezelIosDisplayLink *)calloc(1, sizeof(UnbezelIosDisplayLink));
            if (dl == NULL) return UNBEZEL_IOS_ERROR;
            mach_timebase_info_data_t tb;
            memset(&tb, 0, sizeof(tb));
            if (mach_timebase_info(&tb) == KERN_SUCCESS && tb.denom > 0) {
                dl->timebase_numer = tb.numer;
                dl->timebase_denom = tb.denom;
            } else {
                dl->timebase_numer = 1;
                dl->timebase_denom = 1;
            }
            uint32_t hz = unbezel_ios_display_refresh_hz();
            uint64_t init_period = 1000000000ULL / (hz > 0 ? (uint64_t)hz : 60ULL);
            atomic_init(&dl->last_target_vblank_ns, 0ULL);
            atomic_init(&dl->last_callback_ns, 0ULL);
            atomic_init(&dl->period_ns, init_period);
            atomic_init(&dl->destroyed, false);
            atomic_init(&dl->refcount, 1u);

            UnbezelIosDisplayLinkTarget *target = [[UnbezelIosDisplayLinkTarget alloc] init];
            target.owner = dl;
            CADisplayLink *link = [CADisplayLink displayLinkWithTarget:target selector:@selector(onDisplayLink:)];
            if (@available(iOS 15.0, *)) {
                float max_hz = (float)hz;
                if (max_hz < 60.0f) max_hz = 60.0f;
                link.preferredFrameRateRange = CAFrameRateRangeMake(60.0f, max_hz, max_hz);
            }
            dl->target_retained = (void *)CFBridgingRetain(target);
            dl->display_link_retained = (void *)CFBridgingRetain(link);

            if ([NSThread isMainThread]) {
                [link addToRunLoop:[NSRunLoop mainRunLoop] forMode:NSRunLoopCommonModes];
            } else {
                atomic_fetch_add_explicit(&dl->refcount, 1u, memory_order_acq_rel);
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            if (!atomic_load_explicit(&dl->destroyed, memory_order_acquire)) {
                                [link addToRunLoop:[NSRunLoop mainRunLoop] forMode:NSRunLoopCommonModes];
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                        if (atomic_fetch_sub_explicit(&dl->refcount, 1u, memory_order_acq_rel) == 1u) {
                            free(dl);
                        }
                    }
                });
            }
            *out_dl = dl;
            return UNBEZEL_IOS_OK;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_IOS_ERROR;
        }
    }
}

uint8_t unbezel_ios_display_link_next_vblank(
    UnbezelIosDisplayLink *dl,
    uint64_t *out_delta_us,
    uint64_t *out_period_us
) {
    if (dl == NULL || out_delta_us == NULL || out_period_us == NULL) return 0u;
    uint64_t vblank_ns = atomic_load_explicit(&dl->last_target_vblank_ns, memory_order_acquire);
    uint64_t last_cb_ns = atomic_load_explicit(&dl->last_callback_ns, memory_order_acquire);
    uint64_t period_ns = atomic_load_explicit(&dl->period_ns, memory_order_acquire);
    if (period_ns == 0) period_ns = 16666667ULL;
    *out_period_us = period_ns / 1000ULL;

    uint64_t now_ns = ios_host_time_to_ns(mach_absolute_time(), dl->timebase_numer, dl->timebase_denom);
    uint64_t stale_limit_ns = period_ns * 6ULL;
    if (stale_limit_ns < 150000000ULL) stale_limit_ns = 150000000ULL;
    if (vblank_ns == 0 || last_cb_ns == 0 || now_ns < last_cb_ns ||
        (now_ns - last_cb_ns) > stale_limit_ns) {
        *out_delta_us = *out_period_us / 2ULL;
        return 0u;
    }
    if (vblank_ns <= now_ns) {
        uint64_t elapsed = now_ns - vblank_ns;
        uint64_t steps = (elapsed / period_ns) + 1ULL;
        vblank_ns += steps * period_ns;
    }
    uint64_t delta_ns = vblank_ns - now_ns;
    if (delta_ns > period_ns * 2ULL) delta_ns = delta_ns % period_ns;
    *out_delta_us = delta_ns / 1000ULL;
    return 1u;
}

void unbezel_ios_display_link_destroy(UnbezelIosDisplayLink *dl) {
    if (dl == NULL) return;
    atomic_store_explicit(&dl->destroyed, true, memory_order_release);
    @autoreleasepool {
        @try {
            UnbezelIosDisplayLinkTarget *target = dl->target_retained
                ? (UnbezelIosDisplayLinkTarget *)CFBridgingRelease(dl->target_retained)
                : nil;
            CADisplayLink *link = dl->display_link_retained
                ? (CADisplayLink *)CFBridgingRelease(dl->display_link_retained)
                : nil;
            dl->target_retained = NULL;
            dl->display_link_retained = NULL;
            if ([NSThread isMainThread]) {
                if (target != nil) {
                    target.owner = NULL;
                }
                if (link != nil) {
                    [link invalidate];
                }
                if (atomic_fetch_sub_explicit(&dl->refcount, 1u, memory_order_acq_rel) == 1u) {
                    free(dl);
                }
            } else {
                /* Defer `target.owner = NULL`, `[link invalidate]`, and `free(dl)` onto the
                 * serial main queue so any earlier `create` block and active `onDisplayLink:`
                 * callback complete before `dl` is freed (zero UAF across all thread orderings). */
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            if (target != nil) {
                                target.owner = NULL;
                            }
                            if (link != nil) {
                                [link invalidate];
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                        if (atomic_fetch_sub_explicit(&dl->refcount, 1u, memory_order_acq_rel) == 1u) {
                            free(dl);
                        }
                    }
                });
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

#endif /* TARGET_OS_IOS */
