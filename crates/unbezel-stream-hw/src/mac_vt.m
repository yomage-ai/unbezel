#import <AppKit/AppKit.h>
#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <IOSurface/IOSurface.h>
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <dispatch/dispatch.h>
#import <mach/mach_time.h>

#include <errno.h>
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
    UNBEZEL_VT_OK = 0,
    UNBEZEL_VT_UNAVAILABLE = 1,
    UNBEZEL_VT_PERMISSION_DENIED = 2,
    UNBEZEL_VT_TIMEOUT = 3,
    UNBEZEL_VT_INVALID_ARG = 4,
    UNBEZEL_VT_ERROR = 5,
    UNBEZEL_VT_CODEC_ERROR = 6,
    UNBEZEL_VT_NO_FRAME = 7,
};

enum {
    UNBEZEL_CODEC_HEVC = 0,
    UNBEZEL_CODEC_H264 = 1,
    UNBEZEL_CODEC_AV1 = 2,
};

enum {
    UNBEZEL_PIXFMT_BGRA8 = 0,
    UNBEZEL_PIXFMT_NV12 = 1,
    UNBEZEL_PIXFMT_P010 = 2,
};

enum {
    UNBEZEL_CHROMA_420 = 0,
    UNBEZEL_CHROMA_444 = 1,
};

enum {
    UNBEZEL_BITDEPTH_8 = 8,
    UNBEZEL_BITDEPTH_10 = 10,
};

#define UNBEZEL_SCK_MAX_DIRTY_RECTS 64
#define UNBEZEL_SCK_RING_MAX 8
static const int64_t UNBEZEL_SCK_CONTROL_TIMEOUT_SECS = 3;

typedef struct UnbezelVtRect {
    uint32_t x;
    uint32_t y;
    uint32_t width;
    uint32_t height;
} UnbezelVtRect;

typedef struct UnbezelVtEncodedPacket {
    uint8_t *avcc_data;
    size_t avcc_len;
    uint8_t nal_length_size;
    uint8_t is_keyframe;
    uint8_t frame_dropped;
    uint8_t has_ltr_token;
    uint32_t _pad;
    int64_t ltr_token;
    uint64_t encode_latency_us;
    uint8_t *vps;
    size_t vps_len;
    uint8_t *sps;
    size_t sps_len;
    uint8_t *pps;
    size_t pps_len;
} UnbezelVtEncodedPacket;

typedef struct UnbezelMetalPresentOut {
    uint64_t bind_latency_us;
    uint32_t width;
    uint32_t height;
    uint32_t pixfmt;
    uint32_t iosurface_id;
    uint32_t plane0_width;
    uint32_t plane0_height;
    uint32_t plane1_width;
    uint32_t plane1_height;
    uint32_t plane0_mtl_format;
    uint32_t plane1_mtl_format;
    uint8_t plane_count;
    uint8_t zero_copy;
    uint16_t _pad0;
    uint32_t _pad1;
} UnbezelMetalPresentOut;

typedef struct UnbezelMetalComposeOut {
    uint64_t bind_latency_us;
    uint64_t gpu_compose_us;
    uint64_t readback_us;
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
} UnbezelMetalComposeOut;

typedef struct UnbezelSckFrameOut {
    CVPixelBufferRef pixel_buffer;
    uint64_t capture_ts_us;
    uint32_t width;
    uint32_t height;
    uint32_t dirty_rect_count;
    UnbezelVtRect dirty_rects[UNBEZEL_SCK_MAX_DIRTY_RECTS];
} UnbezelSckFrameOut;

static void write_err(char *err_buf, size_t err_buf_len, const char *msg) {
    if (err_buf == NULL || err_buf_len == 0) {
        return;
    }
    if (msg == NULL) {
        err_buf[0] = '\0';
        return;
    }
    snprintf(err_buf, err_buf_len, "%s", msg);
}

static void write_osstatus_err(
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

static void write_nsexception(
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

static void write_nserr(
    char *err_buf,
    size_t err_buf_len,
    const char *prefix,
    NSError * _Nullable error
) {
    if (err_buf == NULL || err_buf_len == 0) {
        return;
    }
    if (error == nil) {
        snprintf(err_buf, err_buf_len, "%s: unknown error", prefix);
        return;
    }
    const char *domain = error.domain ? error.domain.UTF8String : "unknown";
    const char *desc = error.localizedDescription ? error.localizedDescription.UTF8String : "";
    snprintf(
        err_buf,
        err_buf_len,
        "%s (%s code=%ld): %s",
        prefix,
        domain,
        (long)error.code,
        desc
    );
}

static uint64_t monotonic_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

uint64_t unbezel_vt_monotonic_now_us(void) {
    return monotonic_now_ns() / 1000ULL;
}

static OSType pixfmt_to_cv_type(uint32_t fmt) {
    switch (fmt) {
        case UNBEZEL_PIXFMT_NV12:
            return kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
        case UNBEZEL_PIXFMT_P010:
            return kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange;
        case UNBEZEL_PIXFMT_BGRA8:
        default:
            return kCVPixelFormatType_32BGRA;
    }
}

static uint8_t clamp_u8(int32_t v) {
    if (v < 0) {
        return 0;
    }
    if (v > 255) {
        return 255;
    }
    return (uint8_t)v;
}

static uint16_t clamp_u10(int32_t v) {
    if (v < 0) {
        return 0;
    }
    if (v > 1023) {
        return 1023;
    }
    return (uint16_t)v;
}

static inline uint16_t read_u16_ne(const uint8_t *ptr) {
    uint16_t val = 0;
    memcpy(&val, ptr, sizeof(val));
    return val;
}

static inline void write_u16_ne(uint8_t *ptr, uint16_t val) {
    memcpy(ptr, &val, sizeof(val));
}

static uint32_t cv_type_to_unbezel_pixfmt(OSType cv_fmt) {
    switch (cv_fmt) {
        case kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr8BiPlanarFullRange:
            return UNBEZEL_PIXFMT_NV12;
        case kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_420YpCbCr10BiPlanarFullRange:
        case kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange:
        case kCVPixelFormatType_444YpCbCr10BiPlanarFullRange:
            return UNBEZEL_PIXFMT_P010;
        case kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange:
        case kCVPixelFormatType_444YpCbCr8BiPlanarFullRange:
        case kCVPixelFormatType_32BGRA:
        default:
            return UNBEZEL_PIXFMT_BGRA8;
    }
}

static void attach_color_tags(CVPixelBufferRef pb, bool hdr) {
    if (hdr) {
        CVBufferSetAttachment(
            pb,
            kCVImageBufferYCbCrMatrixKey,
            kCVImageBufferYCbCrMatrix_ITU_R_2020,
            kCVAttachmentMode_ShouldPropagate
        );
        CVBufferSetAttachment(
            pb,
            kCVImageBufferColorPrimariesKey,
            kCVImageBufferColorPrimaries_ITU_R_2020,
            kCVAttachmentMode_ShouldPropagate
        );
        CVBufferSetAttachment(
            pb,
            kCVImageBufferTransferFunctionKey,
            kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ,
            kCVAttachmentMode_ShouldPropagate
        );
    } else {
        CVBufferSetAttachment(
            pb,
            kCVImageBufferYCbCrMatrixKey,
            kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            kCVAttachmentMode_ShouldPropagate
        );
        CVBufferSetAttachment(
            pb,
            kCVImageBufferColorPrimariesKey,
            kCVImageBufferColorPrimaries_ITU_R_709_2,
            kCVAttachmentMode_ShouldPropagate
        );
        CVBufferSetAttachment(
            pb,
            kCVImageBufferTransferFunctionKey,
            kCVImageBufferTransferFunction_sRGB,
            kCVAttachmentMode_ShouldPropagate
        );
    }
}

static CFMutableDictionaryRef create_iosurface_metal_pb_attrs(void) {
    CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (attrs == NULL) {
        return NULL;
    }
    CFDictionaryRef io_props = CFDictionaryCreate(
        kCFAllocatorDefault,
        NULL,
        NULL,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (io_props == NULL) {
        CFRelease(attrs);
        return NULL;
    }
    CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFDictionarySetValue(attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
    CFRelease(io_props);
    return attrs;
}

void unbezel_vt_free(void *ptr) {
    free(ptr);
}

/* =========================================================================
 * 1. CVPixelBuffer & IOSurface Zero-Copy Surface Bridge
 * ========================================================================= */

int32_t unbezel_vt_pixel_buffer_create_bgra(
    uint32_t width,
    uint32_t height,
    const uint8_t *bgra,
    size_t bgra_len,
    CVPixelBufferRef *out_pb,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pb != NULL) {
        *out_pb = NULL;
    }
    if (width == 0 || height == 0 || bgra == NULL || out_pb == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to pixel_buffer_create_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t w = (size_t)width;
    size_t h = (size_t)height;
    if (w > SIZE_MAX / 4) {
        write_err(err_buf, err_buf_len, "width overflow in pixel_buffer_create_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t row_bytes = w * 4;
    if (h > SIZE_MAX / row_bytes) {
        write_err(err_buf, err_buf_len, "height overflow in pixel_buffer_create_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t needed = row_bytes * h;
    if (bgra_len < needed) {
        write_err(err_buf, err_buf_len, "source BGRA buffer shorter than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }

    CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (attrs == NULL) {
        write_err(err_buf, err_buf_len, "CFDictionaryCreateMutable failed");
        return UNBEZEL_VT_ERROR;
    }

    CFDictionaryRef io_props = CFDictionaryCreate(
        kCFAllocatorDefault,
        NULL,
        NULL,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (io_props == NULL) {
        CFRelease(attrs);
        write_err(err_buf, err_buf_len, "CFDictionaryCreate for IOSurface properties failed");
        return UNBEZEL_VT_ERROR;
    }

    CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFDictionarySetValue(attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
    CFRelease(io_props);

    CVPixelBufferRef pb = NULL;
    CVReturn cv_ret = CVPixelBufferCreate(
        kCFAllocatorDefault,
        w,
        h,
        kCVPixelFormatType_32BGRA,
        attrs,
        &pb
    );
    CFRelease(attrs);

    if (cv_ret != kCVReturnSuccess || pb == NULL) {
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferCreate failed", (OSStatus)cv_ret);
        return UNBEZEL_VT_ERROR;
    }

    // Tag CPU-uploaded SDR BGRA surfaces as sRGB to match ScreenCaptureKit (`kCGColorSpaceSRGB`)
    // and `VTCompressionSession` (`kCVImageBufferTransferFunction_sRGB`) with zero gamma shift.
    CGColorSpaceRef srgb_cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    if (srgb_cs != NULL) {
        CVBufferSetAttachment(
            pb,
            kCVImageBufferCGColorSpaceKey,
            srgb_cs,
            kCVAttachmentMode_ShouldPropagate
        );
        CFRelease(srgb_cs);
    }

    CVReturn lock_ret = CVPixelBufferLockBaseAddress(pb, 0);
    if (lock_ret != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress failed", (OSStatus)lock_ret);
        return UNBEZEL_VT_ERROR;
    }

    uint8_t *dst_base = (uint8_t *)CVPixelBufferGetBaseAddress(pb);
    size_t dst_stride = CVPixelBufferGetBytesPerRow(pb);
    if (dst_base == NULL || dst_stride < row_bytes) {
        CVPixelBufferUnlockBaseAddress(pb, 0);
        CVPixelBufferRelease(pb);
        write_err(err_buf, err_buf_len, "CVPixelBuffer returned invalid base address or stride");
        return UNBEZEL_VT_ERROR;
    }

    for (size_t y = 0; y < h; y++) {
        memcpy(dst_base + y * dst_stride, bgra + y * row_bytes, row_bytes);
    }

    CVPixelBufferUnlockBaseAddress(pb, 0);
    *out_pb = pb;
    return UNBEZEL_VT_OK;
}

int32_t unbezel_vt_pixel_buffer_create_nv12_from_bgra(
    uint32_t width,
    uint32_t height,
    const uint8_t *bgra,
    size_t bgra_len,
    CVPixelBufferRef *out_pb,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pb != NULL) {
        *out_pb = NULL;
    }
    if (width < 2 || height < 2 || (width & 1U) != 0 || (height & 1U) != 0 ||
        bgra == NULL || out_pb == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to pixel_buffer_create_nv12_from_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t w = (size_t)width;
    size_t h = (size_t)height;
    if (w > SIZE_MAX / 4) {
        write_err(err_buf, err_buf_len, "width overflow in pixel_buffer_create_nv12_from_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t row_bytes = w * 4;
    if (h > SIZE_MAX / row_bytes || bgra_len < row_bytes * h) {
        write_err(err_buf, err_buf_len, "source BGRA buffer shorter than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }

    CFMutableDictionaryRef attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (attrs == NULL) {
        write_err(err_buf, err_buf_len, "CFDictionaryCreateMutable failed");
        return UNBEZEL_VT_ERROR;
    }
    CFDictionaryRef io_props = CFDictionaryCreate(
        kCFAllocatorDefault,
        NULL,
        NULL,
        0,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (io_props == NULL) {
        CFRelease(attrs);
        write_err(err_buf, err_buf_len, "CFDictionaryCreate for IOSurface properties failed");
        return UNBEZEL_VT_ERROR;
    }
    CFDictionarySetValue(attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
    CFDictionarySetValue(attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);
    CFRelease(io_props);

    CVPixelBufferRef pb = NULL;
    CVReturn cv_ret = CVPixelBufferCreate(
        kCFAllocatorDefault,
        w,
        h,
        kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
        attrs,
        &pb
    );
    CFRelease(attrs);
    if (cv_ret != kCVReturnSuccess || pb == NULL) {
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferCreate (NV12) failed", (OSStatus)cv_ret);
        return UNBEZEL_VT_ERROR;
    }

    CVBufferSetAttachment(
        pb,
        kCVImageBufferYCbCrMatrixKey,
        kCVImageBufferYCbCrMatrix_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate
    );
    CVBufferSetAttachment(
        pb,
        kCVImageBufferColorPrimariesKey,
        kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVAttachmentMode_ShouldPropagate
    );
    CVBufferSetAttachment(
        pb,
        kCVImageBufferTransferFunctionKey,
        kCVImageBufferTransferFunction_sRGB,
        kCVAttachmentMode_ShouldPropagate
    );

    CVReturn lock_ret = CVPixelBufferLockBaseAddress(pb, 0);
    if (lock_ret != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress (NV12) failed", (OSStatus)lock_ret);
        return UNBEZEL_VT_ERROR;
    }

    uint8_t *y_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    uint8_t *uv_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
    size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
    size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
    if (CVPixelBufferGetPlaneCount(pb) < 2 || y_plane == NULL || uv_plane == NULL ||
        y_stride < w || uv_stride < w || y_h < h || uv_h < (h >> 1)) {
        CVPixelBufferUnlockBaseAddress(pb, 0);
        CVPixelBufferRelease(pb);
        write_err(err_buf, err_buf_len, "NV12 CVPixelBuffer returned invalid plane pointers or strides");
        return UNBEZEL_VT_ERROR;
    }

    // BT.709 video-range fixed-point Q8 BGRA -> NV12 conversion (2x2 chroma average).
    for (size_t y = 0; y < h; y += 2) {
        const uint8_t *row0 = bgra + y * row_bytes;
        const uint8_t *row1 = bgra + (y + 1) * row_bytes;
        uint8_t *y_dst0 = y_plane + y * y_stride;
        uint8_t *y_dst1 = y_plane + (y + 1) * y_stride;
        uint8_t *uv_dst = uv_plane + (y >> 1) * uv_stride;

        for (size_t x = 0; x < w; x += 2) {
            int32_t b00 = row0[x * 4];
            int32_t g00 = row0[x * 4 + 1];
            int32_t r00 = row0[x * 4 + 2];

            int32_t b01 = row0[(x + 1) * 4];
            int32_t g01 = row0[(x + 1) * 4 + 1];
            int32_t r01 = row0[(x + 1) * 4 + 2];

            int32_t b10 = row1[x * 4];
            int32_t g10 = row1[x * 4 + 1];
            int32_t r10 = row1[x * 4 + 2];

            int32_t b11 = row1[(x + 1) * 4];
            int32_t g11 = row1[(x + 1) * 4 + 1];
            int32_t r11 = row1[(x + 1) * 4 + 2];

            y_dst0[x]     = clamp_u8(((47 * r00 + 157 * g00 + 16 * b00 + 128) >> 8) + 16);
            y_dst0[x + 1] = clamp_u8(((47 * r01 + 157 * g01 + 16 * b01 + 128) >> 8) + 16);
            y_dst1[x]     = clamp_u8(((47 * r10 + 157 * g10 + 16 * b10 + 128) >> 8) + 16);
            y_dst1[x + 1] = clamp_u8(((47 * r11 + 157 * g11 + 16 * b11 + 128) >> 8) + 16);

            int32_t r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            int32_t g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            int32_t b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            int32_t u = ((-26 * r_avg - 87 * g_avg + 112 * b_avg + 128) >> 8) + 128;
            int32_t v = ((112 * r_avg - 102 * g_avg - 10 * b_avg + 128) >> 8) + 128;
            uv_dst[x]     = clamp_u8(u);
            uv_dst[x + 1] = clamp_u8(v);
        }
    }

    CVPixelBufferUnlockBaseAddress(pb, 0);
    *out_pb = pb;
    return UNBEZEL_VT_OK;
}

int32_t unbezel_vt_pixel_buffer_create_p010_from_bgra(
    uint32_t width,
    uint32_t height,
    const uint8_t *bgra,
    size_t bgra_len,
    uint8_t hdr,
    CVPixelBufferRef *out_pb,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pb != NULL) {
        *out_pb = NULL;
    }
    if (width < 2 || height < 2 || (width & 1U) != 0 || (height & 1U) != 0 ||
        bgra == NULL || out_pb == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to pixel_buffer_create_p010_from_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t w = (size_t)width;
    size_t h = (size_t)height;
    if (w > SIZE_MAX / 4) {
        write_err(err_buf, err_buf_len, "width overflow in pixel_buffer_create_p010_from_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t row_bytes = w * 4;
    if (h > SIZE_MAX / row_bytes || bgra_len < row_bytes * h) {
        write_err(err_buf, err_buf_len, "source BGRA buffer shorter than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }

    CFMutableDictionaryRef attrs = create_iosurface_metal_pb_attrs();
    if (attrs == NULL) {
        write_err(err_buf, err_buf_len, "failed to allocate P010 CVPixelBuffer attributes");
        return UNBEZEL_VT_ERROR;
    }

    CVPixelBufferRef pb = NULL;
    CVReturn cv_ret = CVPixelBufferCreate(
        kCFAllocatorDefault,
        w,
        h,
        kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
        attrs,
        &pb
    );
    CFRelease(attrs);
    if (cv_ret != kCVReturnSuccess || pb == NULL) {
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferCreate (P010) failed", (OSStatus)cv_ret);
        return UNBEZEL_VT_ERROR;
    }

    bool is_hdr = hdr != 0;
    attach_color_tags(pb, is_hdr);

    CVReturn lock_ret = CVPixelBufferLockBaseAddress(pb, 0);
    if (lock_ret != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress (P010) failed", (OSStatus)lock_ret);
        return UNBEZEL_VT_ERROR;
    }

    uint8_t *y_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    uint8_t *uv_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
    size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
    size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
    if (CVPixelBufferGetPlaneCount(pb) < 2 || y_plane == NULL || uv_plane == NULL ||
        y_stride < w * 2 || uv_stride < w * 2 || y_h < h || uv_h < (h >> 1)) {
        CVPixelBufferUnlockBaseAddress(pb, 0);
        CVPixelBufferRelease(pb);
        write_err(err_buf, err_buf_len, "P010 CVPixelBuffer returned invalid plane pointers or strides");
        return UNBEZEL_VT_ERROR;
    }

    const int32_t cy_r = is_hdr ? 924 : 748;
    const int32_t cy_g = is_hdr ? 2385 : 2516;
    const int32_t cy_b = is_hdr ? 209 : 254;
    const int32_t cu_r = is_hdr ? -502 : -412;
    const int32_t cu_g = is_hdr ? -1297 : -1387;
    const int32_t cu_b = 1799;
    const int32_t cv_r = 1799;
    const int32_t cv_g = is_hdr ? -1654 : -1634;
    const int32_t cv_b = is_hdr ? -145 : -165;

    for (size_t y = 0; y < h; y += 2) {
        const uint8_t *row0 = bgra + y * row_bytes;
        const uint8_t *row1 = bgra + (y + 1) * row_bytes;
        uint8_t *y_dst0 = y_plane + y * y_stride;
        uint8_t *y_dst1 = y_plane + (y + 1) * y_stride;
        uint8_t *uv_dst = uv_plane + (y >> 1) * uv_stride;

        for (size_t x = 0; x < w; x += 2) {
            int32_t b00 = row0[x * 4];
            int32_t g00 = row0[x * 4 + 1];
            int32_t r00 = row0[x * 4 + 2];

            int32_t b01 = row0[(x + 1) * 4];
            int32_t g01 = row0[(x + 1) * 4 + 1];
            int32_t r01 = row0[(x + 1) * 4 + 2];

            int32_t b10 = row1[x * 4];
            int32_t g10 = row1[x * 4 + 1];
            int32_t r10 = row1[x * 4 + 2];

            int32_t b11 = row1[(x + 1) * 4];
            int32_t g11 = row1[(x + 1) * 4 + 1];
            int32_t r11 = row1[(x + 1) * 4 + 2];

            uint16_t y00 = clamp_u10(((cy_r * r00 + cy_g * g00 + cy_b * b00 + 512) >> 10) + 64);
            uint16_t y01 = clamp_u10(((cy_r * r01 + cy_g * g01 + cy_b * b01 + 512) >> 10) + 64);
            uint16_t y10 = clamp_u10(((cy_r * r10 + cy_g * g10 + cy_b * b10 + 512) >> 10) + 64);
            uint16_t y11 = clamp_u10(((cy_r * r11 + cy_g * g11 + cy_b * b11 + 512) >> 10) + 64);

            write_u16_ne(y_dst0 + x * 2, (uint16_t)(y00 << 6));
            write_u16_ne(y_dst0 + (x + 1) * 2, (uint16_t)(y01 << 6));
            write_u16_ne(y_dst1 + x * 2, (uint16_t)(y10 << 6));
            write_u16_ne(y_dst1 + (x + 1) * 2, (uint16_t)(y11 << 6));

            int32_t r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
            int32_t g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
            int32_t b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

            uint16_t u10 = clamp_u10(((cu_r * r_avg + cu_g * g_avg + cu_b * b_avg + 512) >> 10) + 512);
            uint16_t v10 = clamp_u10(((cv_r * r_avg + cv_g * g_avg + cv_b * b_avg + 512) >> 10) + 512);

            write_u16_ne(uv_dst + x * 2, (uint16_t)(u10 << 6));
            write_u16_ne(uv_dst + x * 2 + 2, (uint16_t)(v10 << 6));
        }
    }

    CVPixelBufferUnlockBaseAddress(pb, 0);
    *out_pb = pb;
    return UNBEZEL_VT_OK;
}

int32_t unbezel_vt_pixel_buffer_create_yuv444_from_bgra(
    uint32_t width,
    uint32_t height,
    const uint8_t *bgra,
    size_t bgra_len,
    uint32_t bit_depth,
    uint8_t hdr,
    CVPixelBufferRef *out_pb,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pb != NULL) {
        *out_pb = NULL;
    }
    if (width < 2 || height < 2 || bgra == NULL || out_pb == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to pixel_buffer_create_yuv444_from_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t w = (size_t)width;
    size_t h = (size_t)height;
    if (w > SIZE_MAX / 4) {
        write_err(err_buf, err_buf_len, "width overflow in pixel_buffer_create_yuv444_from_bgra");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t row_bytes = w * 4;
    if (h > SIZE_MAX / row_bytes || bgra_len < row_bytes * h) {
        write_err(err_buf, err_buf_len, "source BGRA buffer shorter than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }

    CFMutableDictionaryRef attrs = create_iosurface_metal_pb_attrs();
    if (attrs == NULL) {
        write_err(err_buf, err_buf_len, "failed to allocate YUV444 CVPixelBuffer attributes");
        return UNBEZEL_VT_ERROR;
    }

    bool is_10bit = (bit_depth == UNBEZEL_BITDEPTH_10);
    bool is_hdr = hdr != 0;
    OSType cv_fmt = is_10bit
                        ? kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange
                        : kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange;

    CVPixelBufferRef pb = NULL;
    CVReturn cv_ret = CVPixelBufferCreate(
        kCFAllocatorDefault,
        w,
        h,
        cv_fmt,
        attrs,
        &pb
    );
    CFRelease(attrs);
    if (cv_ret != kCVReturnSuccess || pb == NULL) {
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferCreate (YUV444) failed", (OSStatus)cv_ret);
        return UNBEZEL_VT_ERROR;
    }

    attach_color_tags(pb, is_hdr);

    CVReturn lock_ret = CVPixelBufferLockBaseAddress(pb, 0);
    if (lock_ret != kCVReturnSuccess) {
        CVPixelBufferRelease(pb);
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress (YUV444) failed", (OSStatus)lock_ret);
        return UNBEZEL_VT_ERROR;
    }

    uint8_t *y_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
    uint8_t *uv_plane = (uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
    size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
    size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
    size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
    size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
    size_t min_y_stride = is_10bit ? w * 2 : w;
    size_t min_uv_stride = is_10bit ? w * 4 : w * 2;
    if (CVPixelBufferGetPlaneCount(pb) < 2 || y_plane == NULL || uv_plane == NULL ||
        y_stride < min_y_stride || uv_stride < min_uv_stride || y_h < h || uv_h < h) {
        CVPixelBufferUnlockBaseAddress(pb, 0);
        CVPixelBufferRelease(pb);
        write_err(err_buf, err_buf_len, "YUV444 CVPixelBuffer returned invalid plane pointers or strides");
        return UNBEZEL_VT_ERROR;
    }

    if (is_10bit) {
        const int32_t cy_r = is_hdr ? 924 : 748;
        const int32_t cy_g = is_hdr ? 2385 : 2516;
        const int32_t cy_b = is_hdr ? 209 : 254;
        const int32_t cu_r = is_hdr ? -502 : -412;
        const int32_t cu_g = is_hdr ? -1297 : -1387;
        const int32_t cu_b = 1799;
        const int32_t cv_r = 1799;
        const int32_t cv_g = is_hdr ? -1654 : -1634;
        const int32_t cv_b = is_hdr ? -145 : -165;

        for (size_t y = 0; y < h; y++) {
            const uint8_t *src_row = bgra + y * row_bytes;
            uint8_t *y_dst = y_plane + y * y_stride;
            uint8_t *uv_dst = uv_plane + y * uv_stride;
            for (size_t x = 0; x < w; x++) {
                int32_t b = src_row[x * 4];
                int32_t g = src_row[x * 4 + 1];
                int32_t r = src_row[x * 4 + 2];

                uint16_t y10 = clamp_u10(((cy_r * r + cy_g * g + cy_b * b + 512) >> 10) + 64);
                uint16_t u10 = clamp_u10(((cu_r * r + cu_g * g + cu_b * b + 512) >> 10) + 512);
                uint16_t v10 = clamp_u10(((cv_r * r + cv_g * g + cv_b * b + 512) >> 10) + 512);

                write_u16_ne(y_dst + x * 2, (uint16_t)(y10 << 6));
                write_u16_ne(uv_dst + x * 4, (uint16_t)(u10 << 6));
                write_u16_ne(uv_dst + x * 4 + 2, (uint16_t)(v10 << 6));
            }
        }
    } else {
        for (size_t y = 0; y < h; y++) {
            const uint8_t *src_row = bgra + y * row_bytes;
            uint8_t *y_dst = y_plane + y * y_stride;
            uint8_t *uv_dst = uv_plane + y * uv_stride;
            for (size_t x = 0; x < w; x++) {
                int32_t b = src_row[x * 4];
                int32_t g = src_row[x * 4 + 1];
                int32_t r = src_row[x * 4 + 2];

                y_dst[x] = clamp_u8(((47 * r + 157 * g + 16 * b + 128) >> 8) + 16);
                uv_dst[x * 2] = clamp_u8(((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128);
                uv_dst[x * 2 + 1] = clamp_u8(((112 * r - 102 * g - 10 * b + 128) >> 8) + 128);
            }
        }
    }

    CVPixelBufferUnlockBaseAddress(pb, 0);
    *out_pb = pb;
    return UNBEZEL_VT_OK;
}

CVPixelBufferRef unbezel_vt_pixel_buffer_retain(CVPixelBufferRef pb) {
    if (pb == NULL) {
        return NULL;
    }
    return CVPixelBufferRetain(pb);
}

void unbezel_vt_pixel_buffer_release(CVPixelBufferRef pb) {
    if (pb != NULL) {
        CVPixelBufferRelease(pb);
    }
}

int32_t unbezel_vt_pixel_buffer_info(
    CVPixelBufferRef pb,
    uint32_t *out_width,
    uint32_t *out_height,
    uint32_t *out_pixfmt,
    uint32_t *out_iosurface_id
) {
    if (pb == NULL) {
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w > UINT32_MAX || h > UINT32_MAX) {
        return UNBEZEL_VT_ERROR;
    }
    if (out_width != NULL) {
        *out_width = (uint32_t)w;
    }
    if (out_height != NULL) {
        *out_height = (uint32_t)h;
    }
    if (out_pixfmt != NULL) {
        OSType cv_fmt = CVPixelBufferGetPixelFormatType(pb);
        *out_pixfmt = cv_type_to_unbezel_pixfmt(cv_fmt);
    }
    if (out_iosurface_id != NULL) {
        IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
        *out_iosurface_id = surf != NULL ? (uint32_t)IOSurfaceGetID(surf) : 0;
    }
    return UNBEZEL_VT_OK;
}

uint32_t unbezel_vt_pixel_buffer_cv_fourcc(CVPixelBufferRef pb) {
    if (pb == NULL) {
        return 0;
    }
    return (uint32_t)CVPixelBufferGetPixelFormatType(pb);
}

typedef enum UnbezelYuvMatrix {
    UNBEZEL_YUV_MATRIX_BT709 = 0,
    UNBEZEL_YUV_MATRIX_BT601 = 1,
    UNBEZEL_YUV_MATRIX_BT2020 = 2,
} UnbezelYuvMatrix;

static UnbezelYuvMatrix detect_yuv_matrix(CVPixelBufferRef pb) {
    CFTypeRef matrix = NULL;
    if (@available(macOS 12.0, *)) {
        matrix = CVBufferCopyAttachment(pb, kCVImageBufferYCbCrMatrixKey, NULL);
    } else {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
        CFTypeRef borrowed = CVBufferGetAttachment(pb, kCVImageBufferYCbCrMatrixKey, NULL);
        if (borrowed != NULL) {
            matrix = CFRetain(borrowed);
        }
#pragma clang diagnostic pop
    }
    UnbezelYuvMatrix res = UNBEZEL_YUV_MATRIX_BT709;
    if (matrix != NULL) {
        if (CFGetTypeID(matrix) == CFStringGetTypeID()) {
            if (CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4)) {
                res = UNBEZEL_YUV_MATRIX_BT601;
            } else if (CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_2020)) {
                res = UNBEZEL_YUV_MATRIX_BT2020;
            }
        }
        CFRelease(matrix);
    }
    return res;
}

static void yuv_q10_coeffs(
    UnbezelYuvMatrix matrix,
    bool full_range,
    int32_t *c_y,
    int32_t *c_rv,
    int32_t *c_gu,
    int32_t *c_gv,
    int32_t *c_bu
) {
    *c_y = full_range ? 1024 : 1192;
    switch (matrix) {
        case UNBEZEL_YUV_MATRIX_BT601:
            *c_rv = full_range ? 1436 : 1634;
            *c_gu = full_range ? -352 : -401;
            *c_gv = full_range ? -731 : -833;
            *c_bu = full_range ? 1815 : 2066;
            break;
        case UNBEZEL_YUV_MATRIX_BT2020:
            *c_rv = full_range ? 1510 : 1719;
            *c_gu = full_range ? -168 : -192;
            *c_gv = full_range ? -585 : -666;
            *c_bu = full_range ? 1927 : 2193;
            break;
        case UNBEZEL_YUV_MATRIX_BT709:
        default:
            *c_rv = full_range ? 1613 : 1836;
            *c_gu = full_range ? -192 : -218;
            *c_gv = full_range ? -479 : -546;
            *c_bu = full_range ? 1900 : 2163;
            break;
    }
}

#if defined(__ARM_NEON) || defined(__aarch64__)
static inline void yuv_q10_8px_neon(
    uint8x8_t y8,
    uint8x8_t u8,
    uint8x8_t v8,
    int16_t y_off,
    int16_t c_y,
    int16_t c_rv,
    int16_t c_gu,
    int16_t c_gv,
    int16_t c_bu,
    uint8x8_t *r_out,
    uint8x8_t *g_out,
    uint8x8_t *b_out
) {
    int16x8_t y16 = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(y8)), vdupq_n_s16(y_off));
    int16x8_t u16 = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(u8)), vdupq_n_s16(128));
    int16x8_t v16 = vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(v8)), vdupq_n_s16(128));

    int32x4_t bias = vdupq_n_s32(512);

    int16x4_t y_lo = vget_low_s16(y16);
    int16x4_t u_lo = vget_low_s16(u16);
    int16x4_t v_lo = vget_low_s16(v16);
    int32x4_t ys_lo = vmlal_n_s16(bias, y_lo, c_y);
    int16x4_t r_lo = vshrn_n_s32(vmlal_n_s16(ys_lo, v_lo, c_rv), 10);
    int16x4_t g_lo = vshrn_n_s32(vmlal_n_s16(vmlal_n_s16(ys_lo, u_lo, c_gu), v_lo, c_gv), 10);
    int16x4_t b_lo = vshrn_n_s32(vmlal_n_s16(ys_lo, u_lo, c_bu), 10);

    int16x4_t y_hi = vget_high_s16(y16);
    int16x4_t u_hi = vget_high_s16(u16);
    int16x4_t v_hi = vget_high_s16(v16);
    int32x4_t ys_hi = vmlal_n_s16(bias, y_hi, c_y);
    int16x4_t r_hi = vshrn_n_s32(vmlal_n_s16(ys_hi, v_hi, c_rv), 10);
    int16x4_t g_hi = vshrn_n_s32(vmlal_n_s16(vmlal_n_s16(ys_hi, u_hi, c_gu), v_hi, c_gv), 10);
    int16x4_t b_hi = vshrn_n_s32(vmlal_n_s16(ys_hi, u_hi, c_bu), 10);

    *r_out = vqmovun_s16(vcombine_s16(r_lo, r_hi));
    *g_out = vqmovun_s16(vcombine_s16(g_lo, g_hi));
    *b_out = vqmovun_s16(vcombine_s16(b_lo, b_hi));
}

static inline void p010_q12_8px_neon(
    int16x8_t y16,
    int16x8_t u16,
    int16x8_t v16,
    int16_t c_y,
    int16_t c_rv,
    int16_t c_gu,
    int16_t c_gv,
    int16_t c_bu,
    uint8x8_t *r_out,
    uint8x8_t *g_out,
    uint8x8_t *b_out
) {
    int32x4_t bias = vdupq_n_s32(2048);

    int16x4_t y_lo = vget_low_s16(y16);
    int16x4_t u_lo = vget_low_s16(u16);
    int16x4_t v_lo = vget_low_s16(v16);
    int32x4_t ys_lo = vmlal_n_s16(bias, y_lo, c_y);
    int16x4_t r_lo = vshrn_n_s32(vmlal_n_s16(ys_lo, v_lo, c_rv), 12);
    int16x4_t g_lo = vshrn_n_s32(vmlal_n_s16(vmlal_n_s16(ys_lo, u_lo, c_gu), v_lo, c_gv), 12);
    int16x4_t b_lo = vshrn_n_s32(vmlal_n_s16(ys_lo, u_lo, c_bu), 12);

    int16x4_t y_hi = vget_high_s16(y16);
    int16x4_t u_hi = vget_high_s16(u16);
    int16x4_t v_hi = vget_high_s16(v16);
    int32x4_t ys_hi = vmlal_n_s16(bias, y_hi, c_y);
    int16x4_t r_hi = vshrn_n_s32(vmlal_n_s16(ys_hi, v_hi, c_rv), 12);
    int16x4_t g_hi = vshrn_n_s32(vmlal_n_s16(vmlal_n_s16(ys_hi, u_hi, c_gu), v_hi, c_gv), 12);
    int16x4_t b_hi = vshrn_n_s32(vmlal_n_s16(ys_hi, u_hi, c_bu), 12);

    *r_out = vqmovun_s16(vcombine_s16(r_lo, r_hi));
    *g_out = vqmovun_s16(vcombine_s16(g_lo, g_hi));
    *b_out = vqmovun_s16(vcombine_s16(b_lo, b_hi));
}
#endif

static inline void run_striped_rows(size_t h, void (^work)(size_t y_start, size_t y_end)) {
    const size_t stripes = (h >= 256) ? 8 : 1;
    if (stripes == 1) {
        work(0, h);
        return;
    }
    dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0);
    dispatch_apply(stripes, q, ^(size_t s) {
        size_t y0 = (h * s) / stripes;
        size_t y1 = (h * (s + 1)) / stripes;
        if (y0 < y1) {
            work(y0, y1);
        }
    });
}

static int32_t pixel_buffer_read_packed_4ch(
    CVPixelBufferRef pb,
    uint8_t *dst,
    size_t dst_len,
    bool output_rgba,
    char *err_buf,
    size_t err_buf_len
) {
    if (pb == NULL || dst == NULL) {
        write_err(err_buf, err_buf_len, "invalid null pointer in pixel_buffer_read");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > SIZE_MAX / 4) {
        write_err(err_buf, err_buf_len, "invalid CVPixelBuffer dimensions");
        return UNBEZEL_VT_ERROR;
    }
    size_t row_bytes = w * 4;
    if (h > SIZE_MAX / row_bytes || dst_len < row_bytes * h) {
        write_err(err_buf, err_buf_len, "destination buffer too small for pixel readback");
        return UNBEZEL_VT_INVALID_ARG;
    }

    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    CVReturn lock_ret = CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    if (lock_ret != kCVReturnSuccess) {
        write_osstatus_err(err_buf, err_buf_len, "CVPixelBufferLockBaseAddress failed", (OSStatus)lock_ret);
        return UNBEZEL_VT_ERROR;
    }

    int32_t result = UNBEZEL_VT_OK;

    if (fmt == kCVPixelFormatType_32BGRA) {
        const uint8_t *src = (const uint8_t *)CVPixelBufferGetBaseAddress(pb);
        size_t src_stride = CVPixelBufferGetBytesPerRow(pb);
        if (src == NULL || src_stride < row_bytes) {
            write_err(err_buf, err_buf_len, "invalid BGRA base address or stride");
            result = UNBEZEL_VT_ERROR;
        } else if (!output_rgba) {
            run_striped_rows(h, ^(size_t y0, size_t y1) {
                for (size_t y = y0; y < y1; y++) {
                    memcpy(dst + y * row_bytes, src + y * src_stride, row_bytes);
                }
            });
        } else {
            run_striped_rows(h, ^(size_t y0, size_t y1) {
                for (size_t y = y0; y < y1; y++) {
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
                        out_row[o] = src_row[o + 2];
                        out_row[o + 1] = src_row[o + 1];
                        out_row[o + 2] = src_row[o];
                        out_row[o + 3] = src_row[o + 3];
                    }
                }
            });
        }
    } else if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) {
        bool full_range = (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        UnbezelYuvMatrix matrix = detect_yuv_matrix(pb);
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "NV12 CVPixelBuffer has fewer than 2 planes");
            result = UNBEZEL_VT_ERROR;
        } else {
            const uint8_t *y_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            const uint8_t *uv_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
            size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            size_t uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);

            if (y_plane == NULL || uv_plane == NULL || y_stride < w || y_h < h ||
                uv_w == 0 || uv_h == 0 || uv_w > SIZE_MAX / 2 || uv_stride < uv_w * 2) {
                write_err(err_buf, err_buf_len, "invalid NV12 plane pointers or strides");
                result = UNBEZEL_VT_ERROR;
            } else {
                int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
                yuv_q10_coeffs(matrix, full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
                const int32_t y_off = full_range ? 0 : 16;

                run_striped_rows(h, ^(size_t y0, size_t y1) {
#if defined(__ARM_NEON) || defined(__aarch64__)
                    const uint8x16_t alpha_ff = vdupq_n_u8(255);
#endif
                    for (size_t y = y0; y < y1; y++) {
                        const uint8_t *y_row = y_plane + y * y_stride;
                        size_t cy = (y >> 1);
                        if (cy >= uv_h) {
                            cy = uv_h - 1;
                        }
                        const uint8_t *uv_row = uv_plane + cy * uv_stride;
                        uint8_t *out_row = dst + y * row_bytes;
                        size_t x = 0;

#if defined(__ARM_NEON) || defined(__aarch64__)
                        const size_t neon_limit = (w < uv_w * 2) ? w : (uv_w * 2);
                        for (; x + 16 <= neon_limit; x += 16) {
                            uint8x16_t y16_in = vld1q_u8(y_row + x);
                            uint8x8x2_t uv8_in = vld2_u8(uv_row + x);
                            uint8x8x2_t u_dup = vzip_u8(uv8_in.val[0], uv8_in.val[0]);
                            uint8x8x2_t v_dup = vzip_u8(uv8_in.val[1], uv8_in.val[1]);

                            uint8x8_t r0, g0, b0, r1, g1, b1;
                            yuv_q10_8px_neon(
                                vget_low_u8(y16_in), u_dup.val[0], v_dup.val[0],
                                (int16_t)y_off, (int16_t)c_y, (int16_t)c_rv,
                                (int16_t)c_gu, (int16_t)c_gv, (int16_t)c_bu,
                                &r0, &g0, &b0
                            );
                            yuv_q10_8px_neon(
                                vget_high_u8(y16_in), u_dup.val[1], v_dup.val[1],
                                (int16_t)y_off, (int16_t)c_y, (int16_t)c_rv,
                                (int16_t)c_gu, (int16_t)c_gv, (int16_t)c_bu,
                                &r1, &g1, &b1
                            );

                            uint8x16_t r_full = vcombine_u8(r0, r1);
                            uint8x16_t g_full = vcombine_u8(g0, g1);
                            uint8x16_t b_full = vcombine_u8(b0, b1);
                            uint8x16x4_t packed;
                            if (output_rgba) {
                                packed.val[0] = r_full;
                                packed.val[1] = g_full;
                                packed.val[2] = b_full;
                            } else {
                                packed.val[0] = b_full;
                                packed.val[1] = g_full;
                                packed.val[2] = r_full;
                            }
                            packed.val[3] = alpha_ff;
                            vst4q_u8(out_row + x * 4, packed);
                        }
#endif
                        for (; x < w; x++) {
                            size_t cx = (x >> 1);
                            if (cx >= uv_w) {
                                cx = uv_w - 1;
                            }
                            int32_t yv = (int32_t)y_row[x] - y_off;
                            int32_t u = (int32_t)uv_row[cx * 2] - 128;
                            int32_t v = (int32_t)uv_row[cx * 2 + 1] - 128;

                            int32_t y_scaled = c_y * yv + 512;
                            int32_t r = (y_scaled + c_rv * v) >> 10;
                            int32_t g = (y_scaled + c_gu * u + c_gv * v) >> 10;
                            int32_t b = (y_scaled + c_bu * u) >> 10;

                            if (output_rgba) {
                                out_row[x * 4] = clamp_u8(r);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(b);
                            } else {
                                out_row[x * 4] = clamp_u8(b);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(r);
                            }
                            out_row[x * 4 + 3] = 255;
                        }
                    }
                });
            }
        }
    } else if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) {
        bool full_range = (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange);
        UnbezelYuvMatrix matrix = detect_yuv_matrix(pb);
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "P010 CVPixelBuffer has fewer than 2 planes");
            result = UNBEZEL_VT_ERROR;
        } else {
            const uint8_t *y_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            const uint8_t *uv_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
            size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            size_t uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);

            if (y_plane == NULL || uv_plane == NULL || y_h < h || y_stride < w * 2 ||
                uv_w == 0 || uv_h == 0 || uv_w > SIZE_MAX / 4 || uv_stride < uv_w * 4) {
                write_err(err_buf, err_buf_len, "invalid P010 plane pointers or strides");
                result = UNBEZEL_VT_ERROR;
            } else {
                int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
                yuv_q10_coeffs(matrix, full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
                const int32_t y_off = full_range ? 0 : 64;

                run_striped_rows(h, ^(size_t y0, size_t y1) {
#if defined(__ARM_NEON) || defined(__aarch64__)
                    const uint8x16_t alpha_ff = vdupq_n_u8(255);
                    const int16x8_t v_y_off = vdupq_n_s16((int16_t)y_off);
                    const int16x8_t v_uv_off = vdupq_n_s16(512);
#endif
                    for (size_t y = y0; y < y1; y++) {
                        const uint8_t *y_row = y_plane + y * y_stride;
                        size_t cy = (y >> 1);
                        if (cy >= uv_h) {
                            cy = uv_h - 1;
                        }
                        const uint8_t *uv_row = uv_plane + cy * uv_stride;
                        uint8_t *out_row = dst + y * row_bytes;
                        size_t x = 0;

#if defined(__ARM_NEON) || defined(__aarch64__)
                        if ((((uintptr_t)y_row | (uintptr_t)uv_row) & 1u) == 0) {
                            const uint16_t *y_row16 = (const uint16_t *)(const void *)y_row;
                            const uint16_t *uv_row16 = (const uint16_t *)(const void *)uv_row;
                            const size_t neon_limit = (w < uv_w * 2) ? w : (uv_w * 2);
                            for (; x + 16 <= neon_limit; x += 16) {
                                uint16x8_t y0_raw = vshrq_n_u16(vld1q_u16(y_row16 + x), 6);
                                uint16x8_t y1_raw = vshrq_n_u16(vld1q_u16(y_row16 + x + 8), 6);
                                uint16x8x2_t uv8_raw = vld2q_u16(uv_row16 + x);
                                uint16x8_t u8 = vshrq_n_u16(uv8_raw.val[0], 6);
                                uint16x8_t v8 = vshrq_n_u16(uv8_raw.val[1], 6);

                                uint16x4x2_t u_lo_dup = vzip_u16(vget_low_u16(u8), vget_low_u16(u8));
                                uint16x4x2_t u_hi_dup = vzip_u16(vget_high_u16(u8), vget_high_u16(u8));
                                uint16x4x2_t v_lo_dup = vzip_u16(vget_low_u16(v8), vget_low_u16(v8));
                                uint16x4x2_t v_hi_dup = vzip_u16(vget_high_u16(v8), vget_high_u16(v8));

                                int16x8_t y0_s = vsubq_s16(vreinterpretq_s16_u16(y0_raw), v_y_off);
                                int16x8_t y1_s = vsubq_s16(vreinterpretq_s16_u16(y1_raw), v_y_off);
                                int16x8_t u0_s = vsubq_s16(
                                    vreinterpretq_s16_u16(vcombine_u16(u_lo_dup.val[0], u_lo_dup.val[1])),
                                    v_uv_off
                                );
                                int16x8_t u1_s = vsubq_s16(
                                    vreinterpretq_s16_u16(vcombine_u16(u_hi_dup.val[0], u_hi_dup.val[1])),
                                    v_uv_off
                                );
                                int16x8_t v0_s = vsubq_s16(
                                    vreinterpretq_s16_u16(vcombine_u16(v_lo_dup.val[0], v_lo_dup.val[1])),
                                    v_uv_off
                                );
                                int16x8_t v1_s = vsubq_s16(
                                    vreinterpretq_s16_u16(vcombine_u16(v_hi_dup.val[0], v_hi_dup.val[1])),
                                    v_uv_off
                                );

                                uint8x8_t r0, g0, b0, r1, g1, b1;
                                p010_q12_8px_neon(
                                    y0_s, u0_s, v0_s,
                                    (int16_t)c_y, (int16_t)c_rv,
                                    (int16_t)c_gu, (int16_t)c_gv, (int16_t)c_bu,
                                    &r0, &g0, &b0
                                );
                                p010_q12_8px_neon(
                                    y1_s, u1_s, v1_s,
                                    (int16_t)c_y, (int16_t)c_rv,
                                    (int16_t)c_gu, (int16_t)c_gv, (int16_t)c_bu,
                                    &r1, &g1, &b1
                                );

                                uint8x16_t r_full = vcombine_u8(r0, r1);
                                uint8x16_t g_full = vcombine_u8(g0, g1);
                                uint8x16_t b_full = vcombine_u8(b0, b1);
                                uint8x16x4_t packed;
                                if (output_rgba) {
                                    packed.val[0] = r_full;
                                    packed.val[1] = g_full;
                                    packed.val[2] = b_full;
                                } else {
                                    packed.val[0] = b_full;
                                    packed.val[1] = g_full;
                                    packed.val[2] = r_full;
                                }
                                packed.val[3] = alpha_ff;
                                vst4q_u8(out_row + x * 4, packed);
                            }
                        }
#endif
                        for (; x < w; x++) {
                            size_t cx = (x >> 1);
                            if (cx >= uv_w) {
                                cx = uv_w - 1;
                            }
                            uint16_t y_raw = read_u16_ne(y_row + x * 2);
                            uint16_t u_raw = read_u16_ne(uv_row + cx * 4);
                            uint16_t v_raw = read_u16_ne(uv_row + cx * 4 + 2);
                            int32_t yv = (int32_t)(y_raw >> 6) - y_off;
                            int32_t u = (int32_t)(u_raw >> 6) - 512;
                            int32_t v = (int32_t)(v_raw >> 6) - 512;

                            int32_t y_scaled = c_y * yv + 2048;
                            int32_t r = (y_scaled + c_rv * v) >> 12;
                            int32_t g = (y_scaled + c_gu * u + c_gv * v) >> 12;
                            int32_t b = (y_scaled + c_bu * u) >> 12;

                            if (output_rgba) {
                                out_row[x * 4] = clamp_u8(r);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(b);
                            } else {
                                out_row[x * 4] = clamp_u8(b);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(r);
                            }
                            out_row[x * 4 + 3] = 255;
                        }
                    }
                });
            }
        }
    } else if (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange) {
        bool full_range = (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);
        UnbezelYuvMatrix matrix = detect_yuv_matrix(pb);
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "YUV444-8 CVPixelBuffer has fewer than 2 planes");
            result = UNBEZEL_VT_ERROR;
        } else {
            const uint8_t *y_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            const uint8_t *uv_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
            size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            size_t uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);

            if (y_plane == NULL || uv_plane == NULL || y_stride < w || y_h < h ||
                uv_w < w || uv_h < h || uv_stride < w * 2) {
                write_err(err_buf, err_buf_len, "invalid YUV444-8 plane pointers or strides");
                result = UNBEZEL_VT_ERROR;
            } else {
                int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
                yuv_q10_coeffs(matrix, full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
                const int32_t y_off = full_range ? 0 : 16;

                run_striped_rows(h, ^(size_t y0, size_t y1) {
#if defined(__ARM_NEON) || defined(__aarch64__)
                    const uint8x16_t alpha_ff = vdupq_n_u8(255);
#endif
                    for (size_t y = y0; y < y1; y++) {
                        const uint8_t *y_row = y_plane + y * y_stride;
                        const uint8_t *uv_row = uv_plane + y * uv_stride;
                        uint8_t *out_row = dst + y * row_bytes;
                        size_t x = 0;

#if defined(__ARM_NEON) || defined(__aarch64__)
                        for (; x + 16 <= w; x += 16) {
                            uint8x16_t y16_in = vld1q_u8(y_row + x);
                            uint8x16x2_t uv16_in = vld2q_u8(uv_row + x * 2);

                            uint8x8_t r0, g0, b0, r1, g1, b1;
                            yuv_q10_8px_neon(
                                vget_low_u8(y16_in), vget_low_u8(uv16_in.val[0]),
                                vget_low_u8(uv16_in.val[1]),
                                (int16_t)y_off, (int16_t)c_y, (int16_t)c_rv,
                                (int16_t)c_gu, (int16_t)c_gv, (int16_t)c_bu,
                                &r0, &g0, &b0
                            );
                            yuv_q10_8px_neon(
                                vget_high_u8(y16_in), vget_high_u8(uv16_in.val[0]),
                                vget_high_u8(uv16_in.val[1]),
                                (int16_t)y_off, (int16_t)c_y, (int16_t)c_rv,
                                (int16_t)c_gu, (int16_t)c_gv, (int16_t)c_bu,
                                &r1, &g1, &b1
                            );

                            uint8x16_t r_full = vcombine_u8(r0, r1);
                            uint8x16_t g_full = vcombine_u8(g0, g1);
                            uint8x16_t b_full = vcombine_u8(b0, b1);
                            uint8x16x4_t packed;
                            if (output_rgba) {
                                packed.val[0] = r_full;
                                packed.val[1] = g_full;
                                packed.val[2] = b_full;
                            } else {
                                packed.val[0] = b_full;
                                packed.val[1] = g_full;
                                packed.val[2] = r_full;
                            }
                            packed.val[3] = alpha_ff;
                            vst4q_u8(out_row + x * 4, packed);
                        }
#endif
                        for (; x < w; x++) {
                            int32_t yv = (int32_t)y_row[x] - y_off;
                            int32_t u = (int32_t)uv_row[x * 2] - 128;
                            int32_t v = (int32_t)uv_row[x * 2 + 1] - 128;

                            int32_t y_scaled = c_y * yv + 512;
                            int32_t r = (y_scaled + c_rv * v) >> 10;
                            int32_t g = (y_scaled + c_gu * u + c_gv * v) >> 10;
                            int32_t b = (y_scaled + c_bu * u) >> 10;

                            if (output_rgba) {
                                out_row[x * 4] = clamp_u8(r);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(b);
                            } else {
                                out_row[x * 4] = clamp_u8(b);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(r);
                            }
                            out_row[x * 4 + 3] = 255;
                        }
                    }
                });
            }
        }
    } else if (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange) {
        bool full_range = (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange);
        UnbezelYuvMatrix matrix = detect_yuv_matrix(pb);
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "YUV444-10 CVPixelBuffer has fewer than 2 planes");
            result = UNBEZEL_VT_ERROR;
        } else {
            const uint8_t *y_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            const uint8_t *uv_plane = (const uint8_t *)CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            size_t y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            size_t uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            size_t y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
            size_t uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            size_t uv_w = CVPixelBufferGetWidthOfPlane(pb, 1);

            if (y_plane == NULL || uv_plane == NULL || y_stride < w * 2 || y_h < h ||
                uv_w < w || uv_h < h || uv_stride < w * 4) {
                write_err(err_buf, err_buf_len, "invalid YUV444-10 plane pointers or strides");
                result = UNBEZEL_VT_ERROR;
            } else {
                int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
                yuv_q10_coeffs(matrix, full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
                const int32_t y_off = full_range ? 0 : 64;

                run_striped_rows(h, ^(size_t y0, size_t y1) {
                    for (size_t y = y0; y < y1; y++) {
                        const uint8_t *y_row = y_plane + y * y_stride;
                        const uint8_t *uv_row = uv_plane + y * uv_stride;
                        uint8_t *out_row = dst + y * row_bytes;

                        for (size_t x = 0; x < w; x++) {
                            uint16_t y_raw = read_u16_ne(y_row + x * 2);
                            uint16_t u_raw = read_u16_ne(uv_row + x * 4);
                            uint16_t v_raw = read_u16_ne(uv_row + x * 4 + 2);
                            int32_t yv = (int32_t)(y_raw >> 6) - y_off;
                            int32_t u = (int32_t)(u_raw >> 6) - 512;
                            int32_t v = (int32_t)(v_raw >> 6) - 512;

                            int32_t y_scaled = c_y * yv + 2048;
                            int32_t r = (y_scaled + c_rv * v) >> 12;
                            int32_t g = (y_scaled + c_gu * u + c_gv * v) >> 12;
                            int32_t b = (y_scaled + c_bu * u) >> 12;

                            if (output_rgba) {
                                out_row[x * 4] = clamp_u8(r);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(b);
                            } else {
                                out_row[x * 4] = clamp_u8(b);
                                out_row[x * 4 + 1] = clamp_u8(g);
                                out_row[x * 4 + 2] = clamp_u8(r);
                            }
                            out_row[x * 4 + 3] = 255;
                        }
                    }
                });
            }
        }
    } else {
        if (err_buf != NULL && err_buf_len > 0) {
            snprintf(
                err_buf,
                err_buf_len,
                "unsupported CVPixelBuffer pixel format 0x%08x",
                (unsigned int)fmt
            );
        }
        result = UNBEZEL_VT_UNAVAILABLE;
    }

    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    return result;
}

int32_t unbezel_vt_pixel_buffer_read_bgra(
    CVPixelBufferRef pb,
    uint8_t *dst,
    size_t dst_len,
    char *err_buf,
    size_t err_buf_len
) {
    return pixel_buffer_read_packed_4ch(pb, dst, dst_len, false, err_buf, err_buf_len);
}

int32_t unbezel_vt_pixel_buffer_read_rgba(
    CVPixelBufferRef pb,
    uint8_t *dst,
    size_t dst_len,
    char *err_buf,
    size_t err_buf_len
) {
    return pixel_buffer_read_packed_4ch(pb, dst, dst_len, true, err_buf, err_buf_len);
}

/* =========================================================================
 * 2. VideoToolbox Low-Latency Hardware Encoder (VTCompressionSession)
 * ========================================================================= */

typedef struct UnbezelVtEncoder {
    VTCompressionSessionRef session;
    CMVideoCodecType codec_type;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_bps;
    bool low_latency;
    bool low_latency_rc;
    bool is_hardware;
    bool ltr_enabled;
    bool data_rate_limits_applied;
    uint32_t actual_chroma;
    uint32_t actual_bit_depth;

    pthread_mutex_t lock;
    pthread_cond_t cond;
    bool callback_fired;
    bool frame_dropped;
    OSStatus callback_status;
    uint64_t encode_done_ns;
    bool out_is_keyframe;
    bool out_has_ltr_token;
    int64_t out_ltr_token;
    uint8_t out_nal_len_size;
    uint8_t *out_avcc;
    size_t out_avcc_len;
    uint8_t *out_vps;
    size_t out_vps_len;
    uint8_t *out_sps;
    size_t out_sps_len;
    uint8_t *out_pps;
    size_t out_pps_len;
} UnbezelVtEncoder;

static void encoder_clear_staging_locked(UnbezelVtEncoder *enc) {
    free(enc->out_avcc);
    enc->out_avcc = NULL;
    enc->out_avcc_len = 0;

    free(enc->out_vps);
    enc->out_vps = NULL;
    enc->out_vps_len = 0;

    free(enc->out_sps);
    enc->out_sps = NULL;
    enc->out_sps_len = 0;

    free(enc->out_pps);
    enc->out_pps = NULL;
    enc->out_pps_len = 0;

    enc->out_is_keyframe = false;
    enc->out_has_ltr_token = false;
    enc->out_ltr_token = 0;
    enc->out_nal_len_size = 4;
    enc->callback_fired = false;
    enc->frame_dropped = false;
    enc->callback_status = noErr;
    enc->encode_done_ns = 0;
}

static uint8_t *copy_bytes_malloc(const uint8_t *src, size_t len) {
    if (src == NULL || len == 0) {
        return NULL;
    }
    uint8_t *buf = (uint8_t *)malloc(len);
    if (buf == NULL) {
        return NULL;
    }
    memcpy(buf, src, len);
    return buf;
}

static void vt_encode_output_callback(
    void *output_callback_ref_con,
    void *source_frame_ref_con,
    OSStatus status,
    VTEncodeInfoFlags info_flags,
    CMSampleBufferRef sample_buffer
) {
    (void)source_frame_ref_con;
    uint64_t done_ns = monotonic_now_ns();
    UnbezelVtEncoder *enc = (UnbezelVtEncoder *)output_callback_ref_con;
    if (enc == NULL) {
        return;
    }

    pthread_mutex_lock(&enc->lock);
    encoder_clear_staging_locked(enc);
    enc->encode_done_ns = done_ns;
    enc->callback_status = status;
    enc->callback_fired = true;

    if (status != noErr) {
        pthread_cond_signal(&enc->cond);
        pthread_mutex_unlock(&enc->lock);
        return;
    }

    if ((info_flags & kVTEncodeInfo_FrameDropped) != 0 || sample_buffer == NULL) {
        enc->frame_dropped = true;
        pthread_cond_signal(&enc->cond);
        pthread_mutex_unlock(&enc->lock);
        return;
    }

    bool is_keyframe = true;
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
    if (attachments != NULL && CFArrayGetCount(attachments) > 0) {
        CFDictionaryRef dict = (CFDictionaryRef)CFArrayGetValueAtIndex(attachments, 0);
        if (dict != NULL) {
            if (CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync)) {
                CFBooleanRef not_sync =
                    (CFBooleanRef)CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
                if (not_sync != NULL && CFBooleanGetValue(not_sync)) {
                    is_keyframe = false;
                }
            }
            if (@available(macOS 12.0, *)) {
                if (CFDictionaryContainsKey(dict, kVTSampleAttachmentKey_RequireLTRAcknowledgementToken)) {
                    CFTypeRef tok = CFDictionaryGetValue(
                        dict,
                        kVTSampleAttachmentKey_RequireLTRAcknowledgementToken
                    );
                    if (tok != NULL && CFGetTypeID(tok) == CFNumberGetTypeID()) {
                        int64_t val = 0;
                        if (CFNumberGetValue((CFNumberRef)tok, kCFNumberSInt64Type, &val)) {
                            enc->out_has_ltr_token = true;
                            enc->out_ltr_token = val;
                        }
                    }
                }
            }
        }
    }
    enc->out_is_keyframe = is_keyframe;

    CMFormatDescriptionRef fmt = CMSampleBufferGetFormatDescription(sample_buffer);
    int nal_len_hdr = 4;
    if (fmt != NULL) {
        size_t param_count = 0;
        if (enc->codec_type == kCMVideoCodecType_HEVC) {
            OSStatus ps_st = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                fmt,
                0,
                NULL,
                NULL,
                &param_count,
                &nal_len_hdr
            );
            if (ps_st == noErr && is_keyframe) {
                for (size_t i = 0; i < param_count; i++) {
                    const uint8_t *ps_ptr = NULL;
                    size_t ps_size = 0;
                    if (CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                            fmt, i, &ps_ptr, &ps_size, NULL, NULL) == noErr &&
                        ps_ptr != NULL && ps_size >= 2) {
                        uint8_t nal_type = (ps_ptr[0] >> 1) & 0x3F;
                        if (nal_type == 32 && enc->out_vps == NULL) {
                            enc->out_vps = copy_bytes_malloc(ps_ptr, ps_size);
                            enc->out_vps_len = enc->out_vps != NULL ? ps_size : 0;
                        } else if (nal_type == 33 && enc->out_sps == NULL) {
                            enc->out_sps = copy_bytes_malloc(ps_ptr, ps_size);
                            enc->out_sps_len = enc->out_sps != NULL ? ps_size : 0;
                        } else if (nal_type == 34 && enc->out_pps == NULL) {
                            enc->out_pps = copy_bytes_malloc(ps_ptr, ps_size);
                            enc->out_pps_len = enc->out_pps != NULL ? ps_size : 0;
                        }
                    }
                }
            }
        } else if (enc->codec_type == kCMVideoCodecType_H264) {
            OSStatus ps_st = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt,
                0,
                NULL,
                NULL,
                &param_count,
                &nal_len_hdr
            );
            if (ps_st == noErr && is_keyframe) {
                for (size_t i = 0; i < param_count; i++) {
                    const uint8_t *ps_ptr = NULL;
                    size_t ps_size = 0;
                    if (CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                            fmt, i, &ps_ptr, &ps_size, NULL, NULL) == noErr &&
                        ps_ptr != NULL && ps_size >= 1) {
                        uint8_t nal_type = ps_ptr[0] & 0x1F;
                        if (nal_type == 7 && enc->out_sps == NULL) {
                            enc->out_sps = copy_bytes_malloc(ps_ptr, ps_size);
                            enc->out_sps_len = enc->out_sps != NULL ? ps_size : 0;
                        } else if (nal_type == 8 && enc->out_pps == NULL) {
                            enc->out_pps = copy_bytes_malloc(ps_ptr, ps_size);
                            enc->out_pps_len = enc->out_pps != NULL ? ps_size : 0;
                        }
                    }
                }
            }
        }
    }
    enc->out_nal_len_size = (nal_len_hdr == 1 || nal_len_hdr == 2 || nal_len_hdr == 4)
                                ? (uint8_t)nal_len_hdr
                                : 4;

    CMBlockBufferRef block = CMSampleBufferGetDataBuffer(sample_buffer);
    if (block != NULL) {
        size_t total_len = CMBlockBufferGetDataLength(block);
        if (total_len > 0) {
            uint8_t *buf = (uint8_t *)malloc(total_len);
            if (buf == NULL) {
                enc->callback_status = kCVReturnAllocationFailed;
            } else {
                OSStatus copy_st = CMBlockBufferCopyDataBytes(block, 0, total_len, buf);
                if (copy_st != kCMBlockBufferNoErr) {
                    free(buf);
                    enc->callback_status = copy_st;
                } else {
                    enc->out_avcc = buf;
                    enc->out_avcc_len = total_len;
                }
            }
        }
    }

    pthread_cond_signal(&enc->cond);
    pthread_mutex_unlock(&enc->lock);
}

static void vt_set_int_property(
    VTSessionRef session,
    CFStringRef key,
    int32_t value
) {
    CFNumberRef num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &value);
    if (num != NULL) {
        (void)VTSessionSetProperty(session, key, num);
        CFRelease(num);
    }
}

static uint32_t vt_effective_expected_fps(
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    bool low_latency_rc
) {
    if (!low_latency_rc || fps <= 15u || width == 0u || height == 0u) {
        return fps;
    }
    // Apple Silicon `EnableLowLatencyRateControl` runs a strict per-frame VBV leaky bucket sized
    // from `AverageBitRate / ExpectedFrameRate`. At high desktop resolutions (e.g. 2560x1654) and
    // low WAN bitrates (2-5 Mbps), a single 16-40 KB IDR fills 7-10 frames of bucket depth at
    // 60 fps and triggers multi-frame post-IDR drops even when actual bitrate is < 1 Mbps.
    // Scaling `ExpectedFrameRate` smoothly so per-frame budget stays >= ~0.024 bpp (clamped to
    // [15, fps]) while preserving true CMTime PTS pacing prevents multi-frame post-IDR stalls
    // without inflating bitrate.
    uint64_t pixels = (uint64_t)width * (uint64_t)height;
    uint64_t denom = pixels * 24ULL;
    if (denom == 0ULL) {
        return fps;
    }
    uint64_t eff = ((uint64_t)bitrate_bps * 1000ULL) / denom;
    if (eff < 15ULL) {
        eff = 15ULL;
    }
    if (eff > (uint64_t)fps) {
        eff = (uint64_t)fps;
    }
    return (uint32_t)eff;
}

static OSStatus vt_apply_bitrate_properties(
    VTCompressionSessionRef session,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    bool low_latency_rc,
    uint32_t bitrate_bps,
    bool *out_data_rate_limits_applied
) {
    if (out_data_rate_limits_applied != NULL) {
        *out_data_rate_limits_applied = false;
    }
    int32_t avg_bps = bitrate_bps > (uint32_t)INT32_MAX ? INT32_MAX : (int32_t)bitrate_bps;
    CFNumberRef avg_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberSInt32Type, &avg_bps);
    if (avg_num == NULL) {
        return kCVReturnAllocationFailed;
    }
    OSStatus st = VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, avg_num);
    CFRelease(avg_num);

    if (low_latency_rc) {
        uint32_t eff_fps = vt_effective_expected_fps(width, height, fps, bitrate_bps, true);
        vt_set_int_property(session, kVTCompressionPropertyKey_ExpectedFrameRate, (int32_t)eff_fps);
    }

    // Attempt relaxed low-latency VBV DataRateLimits (2.0x bitrate over a 0.5 s window) across
    // both standard and low-latency rate-control sessions. Encoders whose rate controller manages
    // its own VBV ceiling return kVTPropertyNotSupportedErr / kVTParameterErr, which we record
    // explicitly without failing AverageBitRate.
    double window_sec = 0.5;
    double bytes_per_window = ((double)bitrate_bps / 8.0) * 2.0 * window_sec;
    CFNumberRef bytes_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberFloat64Type, &bytes_per_window);
    CFNumberRef secs_num = CFNumberCreate(kCFAllocatorDefault, kCFNumberFloat64Type, &window_sec);
    if (bytes_num != NULL && secs_num != NULL) {
        const void *vals[2] = { bytes_num, secs_num };
        CFArrayRef limits = CFArrayCreate(
            kCFAllocatorDefault,
            vals,
            2,
            &kCFTypeArrayCallBacks
        );
        if (limits != NULL) {
            OSStatus drl_st =
                VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, limits);
            if (drl_st == noErr && out_data_rate_limits_applied != NULL) {
                *out_data_rate_limits_applied = true;
            }
            CFRelease(limits);
        }
    }
    if (bytes_num != NULL) {
        CFRelease(bytes_num);
    }
    if (secs_num != NULL) {
        CFRelease(secs_num);
    }

    return st;
}

static OSStatus create_vt_compression_session(
    UnbezelVtEncoder *enc,
    bool require_hardware,
    bool enable_low_latency_rc,
    VTCompressionSessionRef *out_session
) {
    CFMutableDictionaryRef spec = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (spec == NULL) {
        return kCVReturnAllocationFailed;
    }

    if (require_hardware) {
        CFDictionarySetValue(
            spec,
            kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            kCFBooleanTrue
        );
    } else {
        CFDictionarySetValue(
            spec,
            kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
            kCFBooleanTrue
        );
    }
    if (enable_low_latency_rc) {
        if (@available(macOS 11.3, *)) {
            CFDictionarySetValue(
                spec,
                kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
                kCFBooleanTrue
            );
        }
    }

    CFMutableDictionaryRef src_attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (src_attrs == NULL) {
        CFRelease(spec);
        return kCVReturnAllocationFailed;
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
        CFDictionarySetValue(src_attrs, kCVPixelBufferIOSurfacePropertiesKey, io_props);
        CFRelease(io_props);
    }
    CFDictionarySetValue(src_attrs, kCVPixelBufferMetalCompatibilityKey, kCFBooleanTrue);

    OSStatus st = VTCompressionSessionCreate(
        kCFAllocatorDefault,
        (int32_t)enc->width,
        (int32_t)enc->height,
        enc->codec_type,
        spec,
        src_attrs,
        kCFAllocatorDefault,
        vt_encode_output_callback,
        enc,
        out_session
    );

    CFRelease(src_attrs);
    CFRelease(spec);
    return st;
}

static OSStatus configure_and_prepare_encoder_session(
    UnbezelVtEncoder *enc,
    VTCompressionSessionRef session,
    bool enable_low_latency_rc,
    bool request_ltr,
    CFStringRef profile_level,
    bool strict_profile,
    uint32_t max_keyframe_interval,
    uint32_t bit_depth,
    bool hdr,
    uint8_t slice_count,
    bool *out_ltr_enabled
) {
    if (out_ltr_enabled != NULL) {
        *out_ltr_enabled = false;
    }

    (void)VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
    (void)VTSessionSetProperty(
        session,
        kVTCompressionPropertyKey_AllowFrameReordering,
        kCFBooleanFalse
    );
    vt_set_int_property(session, kVTCompressionPropertyKey_MaxFrameDelayCount, 0);
    vt_set_int_property(session, kVTCompressionPropertyKey_ExpectedFrameRate, (int32_t)enc->fps);
    if (max_keyframe_interval > 0 && max_keyframe_interval <= (uint32_t)INT32_MAX) {
        vt_set_int_property(
            session,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            (int32_t)max_keyframe_interval
        );
    }

    if (profile_level != NULL) {
        OSStatus prof_st = VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_ProfileLevel,
            profile_level
        );
        if (strict_profile && prof_st != noErr) {
            return prof_st;
        }
    }

    if (bit_depth == UNBEZEL_BITDEPTH_10) {
        if (@available(macOS 12.3, *)) {
            vt_set_int_property(session, kVTCompressionPropertyKey_OutputBitDepth, 10);
        }
    }

    // Preserve full Apple Silicon VideoToolbox perceptual quality for <= 90 fps desktop/video
    // streams; only prioritize raw speed over quality at ultra-high refresh (> 90 fps) where
    // encode budget drops below ~8 ms per frame.
    if (enc->low_latency && enc->fps > 90) {
        if (@available(macOS 11.0, *)) {
            (void)VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
                kCFBooleanTrue
            );
        }
    }

    if (slice_count > 1 && enc->codec_type == kCMVideoCodecType_H264) {
        uint64_t denom = (uint64_t)enc->fps * 8ULL * (uint64_t)slice_count;
        uint64_t target = denom > 0 ? ((uint64_t)enc->bitrate_bps / denom) : 4096ULL;
        if (target < 1500ULL) {
            target = 1500ULL;
        }
        if (target > 65536ULL) {
            target = 65536ULL;
        }
        vt_set_int_property(session, kVTCompressionPropertyKey_MaxH264SliceBytes, (int32_t)target);
    }

    if (hdr) {
        (void)VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_ColorPrimaries,
            kCVImageBufferColorPrimaries_ITU_R_2020
        );
        (void)VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_TransferFunction,
            kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ
        );
        (void)VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_YCbCrMatrix,
            kCVImageBufferYCbCrMatrix_ITU_R_2020
        );
        if (@available(macOS 11.0, *)) {
            (void)VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_HDRMetadataInsertionMode,
                kVTHDRMetadataInsertionMode_Auto
            );
        }
    } else {
        (void)VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_ColorPrimaries,
            kCVImageBufferColorPrimaries_ITU_R_709_2
        );
        // Match ScreenCaptureKit's `kCGColorSpaceSRGB` transfer curve so VideoToolbox performs
        // pure linear BT.709 RGB->YCbCr conversion without ColorSync's sRGB(2.2)->Rec.709(1.96)
        // gamma shift (-12 RGB on mid-gray), keeping lossy video seamless with lossless SettleRefine.
        (void)VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_TransferFunction,
            kCVImageBufferTransferFunction_sRGB
        );
        (void)VTSessionSetProperty(
            session,
            kVTCompressionPropertyKey_YCbCrMatrix,
            kCVImageBufferYCbCrMatrix_ITU_R_709_2
        );
    }

    if (request_ltr) {
        if (@available(macOS 12.0, *)) {
            OSStatus ltr_st = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_EnableLTR,
                kCFBooleanTrue
            );
            if (ltr_st == noErr && out_ltr_enabled != NULL) {
                *out_ltr_enabled = true;
            }
        }
    }

    bool drl_applied = false;
    (void)vt_apply_bitrate_properties(
        session,
        enc->width,
        enc->height,
        enc->fps,
        enable_low_latency_rc,
        enc->bitrate_bps,
        &drl_applied
    );
    enc->data_rate_limits_applied = drl_applied;
    return VTCompressionSessionPrepareToEncodeFrames(session);
}

static OSStatus try_build_encoder_session(
    UnbezelVtEncoder *enc,
    bool require_hardware,
    bool enable_low_latency_rc,
    bool request_ltr,
    CFStringRef profile_level,
    bool strict_profile,
    uint32_t max_keyframe_interval,
    uint32_t bit_depth,
    bool hdr,
    uint8_t slice_count,
    VTCompressionSessionRef *out_session,
    bool *out_ltr_enabled
) {
    *out_session = NULL;
    VTCompressionSessionRef session = NULL;
    OSStatus st = create_vt_compression_session(
        enc,
        require_hardware,
        enable_low_latency_rc,
        &session
    );
    if (st != noErr || session == NULL) {
        if (session != NULL) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
        }
        return st != noErr ? st : kVTPropertyNotSupportedErr;
    }

    OSStatus prep_st = configure_and_prepare_encoder_session(
        enc,
        session,
        enable_low_latency_rc,
        request_ltr,
        profile_level,
        strict_profile,
        max_keyframe_interval,
        bit_depth,
        hdr,
        slice_count,
        out_ltr_enabled
    );
    if (prep_st != noErr) {
        VTCompressionSessionInvalidate(session);
        CFRelease(session);
        return prep_st;
    }

    enc->low_latency_rc = enable_low_latency_rc;
    *out_session = session;
    return noErr;
}

int32_t unbezel_vt_encoder_create(
    uint32_t codec_id,
    uint32_t width,
    uint32_t height,
    uint32_t fps,
    uint32_t bitrate_bps,
    uint8_t low_latency,
    uint32_t max_keyframe_interval,
    uint32_t chroma_format,
    uint32_t bit_depth,
    uint8_t hdr,
    uint8_t slice_count,
    uint8_t enable_ltr,
    UnbezelVtEncoder **out_enc,
    uint8_t *out_is_hardware,
    uint8_t *out_ltr_enabled,
    uint32_t *out_actual_chroma,
    uint32_t *out_actual_bit_depth,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_enc != NULL) {
        *out_enc = NULL;
    }
    if (out_is_hardware != NULL) {
        *out_is_hardware = 0;
    }
    if (out_ltr_enabled != NULL) {
        *out_ltr_enabled = 0;
    }
    if (out_actual_chroma != NULL) {
        *out_actual_chroma = UNBEZEL_CHROMA_420;
    }
    if (out_actual_bit_depth != NULL) {
        *out_actual_bit_depth = UNBEZEL_BITDEPTH_8;
    }
    if (out_enc == NULL || width == 0 || height == 0 || fps == 0 || bitrate_bps == 0) {
        write_err(err_buf, err_buf_len, "invalid argument to encoder_create");
        return UNBEZEL_VT_INVALID_ARG;
    }

    CMVideoCodecType codec_type = 0;
    if (codec_id == UNBEZEL_CODEC_HEVC) {
        codec_type = kCMVideoCodecType_HEVC;
    } else if (codec_id == UNBEZEL_CODEC_H264) {
        codec_type = kCMVideoCodecType_H264;
    } else {
        write_err(err_buf, err_buf_len, "VideoToolbox encoder supports HEVC and H.264 only");
        return UNBEZEL_VT_UNAVAILABLE;
    }

    bool want_444 = (chroma_format == UNBEZEL_CHROMA_444);
    bool want_hdr = (hdr != 0);
    bool want_10bit = (bit_depth == UNBEZEL_BITDEPTH_10) || want_hdr;
    if (codec_type == kCMVideoCodecType_H264 && (want_444 || want_10bit || want_hdr)) {
        write_err(
            err_buf,
            err_buf_len,
            "VideoToolbox H.264 encoder supports 8-bit 4:2:0 only; use HEVC for 4:4:4 / 10-bit / HDR"
        );
        return UNBEZEL_VT_UNAVAILABLE;
    }

    UnbezelVtEncoder *enc = (UnbezelVtEncoder *)calloc(1, sizeof(UnbezelVtEncoder));
    if (enc == NULL) {
        write_err(err_buf, err_buf_len, "calloc failed for UnbezelVtEncoder");
        return UNBEZEL_VT_ERROR;
    }

    if (pthread_mutex_init(&enc->lock, NULL) != 0) {
        free(enc);
        write_err(err_buf, err_buf_len, "pthread_mutex_init failed");
        return UNBEZEL_VT_ERROR;
    }
    if (pthread_cond_init(&enc->cond, NULL) != 0) {
        pthread_mutex_destroy(&enc->lock);
        free(enc);
        write_err(err_buf, err_buf_len, "pthread_cond_init failed");
        return UNBEZEL_VT_ERROR;
    }

    enc->codec_type = codec_type;
    enc->width = width;
    enc->height = height;
    enc->fps = fps;
    enc->bitrate_bps = bitrate_bps;
    enc->low_latency = low_latency != 0;

    VTCompressionSessionRef session = NULL;
    bool hw_required_succeeded = false;
    bool ltr_enabled = false;
    bool want_ltr = (enable_ltr != 0);
    uint32_t actual_chroma = want_444 ? UNBEZEL_CHROMA_444 : UNBEZEL_CHROMA_420;
    uint32_t actual_bit_depth = want_10bit ? UNBEZEL_BITDEPTH_10 : UNBEZEL_BITDEPTH_8;
    OSStatus st = kVTPropertyNotSupportedErr;

    if (codec_type == kCMVideoCodecType_HEVC && want_444) {
        CFStringRef target_444 = want_10bit
                                     ? CFSTR("HEVC_Main44410_AutoLevel")
                                     : CFSTR("HEVC_Main444_AutoLevel");
        if (want_ltr) {
            st = try_build_encoder_session(
                enc, true, true, true, target_444, true, max_keyframe_interval,
                actual_bit_depth, want_hdr, slice_count, &session, &ltr_enabled
            );
        }
        if (st == noErr && session != NULL) {
            hw_required_succeeded = true;
        } else {
            st = try_build_encoder_session(
                enc, true, false, want_ltr, target_444, true, max_keyframe_interval,
                actual_bit_depth, want_hdr, slice_count, &session, &ltr_enabled
            );
            if (st == noErr && session != NULL) {
                hw_required_succeeded = true;
            } else {
                st = try_build_encoder_session(
                    enc, false, false, want_ltr, target_444, true, max_keyframe_interval,
                    actual_bit_depth, want_hdr, slice_count, &session, &ltr_enabled
                );
            }
        }
        if (st != noErr || session == NULL) {
            // Clean fallback for older hardware/macOS lacking HEVC 4:4:4 RExt.
            actual_chroma = UNBEZEL_CHROMA_420;
            CFStringRef fallback_prof = want_10bit
                                            ? kVTProfileLevel_HEVC_Main10_AutoLevel
                                            : kVTProfileLevel_HEVC_Main_AutoLevel;
            st = try_build_encoder_session(
                enc, true, false, want_ltr, fallback_prof, false, max_keyframe_interval,
                actual_bit_depth, want_hdr, slice_count, &session, &ltr_enabled
            );
            if (st == noErr && session != NULL) {
                hw_required_succeeded = true;
            } else {
                st = try_build_encoder_session(
                    enc, false, false, want_ltr, fallback_prof, false, max_keyframe_interval,
                    actual_bit_depth, want_hdr, slice_count, &session, &ltr_enabled
                );
            }
        }
    } else if (codec_type == kCMVideoCodecType_HEVC && want_10bit) {
        if (want_ltr) {
            st = try_build_encoder_session(
                enc, true, true, true, kVTProfileLevel_HEVC_Main10_AutoLevel, true,
                max_keyframe_interval, UNBEZEL_BITDEPTH_10, want_hdr, slice_count,
                &session, &ltr_enabled
            );
        }
        if (st == noErr && session != NULL) {
            hw_required_succeeded = true;
        } else {
            st = try_build_encoder_session(
                enc, true, false, want_ltr, kVTProfileLevel_HEVC_Main10_AutoLevel, true,
                max_keyframe_interval, UNBEZEL_BITDEPTH_10, want_hdr, slice_count,
                &session, &ltr_enabled
            );
            if (st == noErr && session != NULL) {
                hw_required_succeeded = true;
            } else {
                st = try_build_encoder_session(
                    enc, false, false, want_ltr, kVTProfileLevel_HEVC_Main10_AutoLevel, true,
                    max_keyframe_interval, UNBEZEL_BITDEPTH_10, want_hdr, slice_count,
                    &session, &ltr_enabled
                );
            }
        }
        if (st != noErr || session == NULL) {
            // Clean fallback for legacy hardware lacking 10-bit Main10.
            actual_bit_depth = UNBEZEL_BITDEPTH_8;
            st = try_build_encoder_session(
                enc, true, false, want_ltr, kVTProfileLevel_HEVC_Main_AutoLevel, false,
                max_keyframe_interval, UNBEZEL_BITDEPTH_8, false, slice_count,
                &session, &ltr_enabled
            );
            if (st == noErr && session != NULL) {
                hw_required_succeeded = true;
            } else {
                st = try_build_encoder_session(
                    enc, false, false, want_ltr, kVTProfileLevel_HEVC_Main_AutoLevel, false,
                    max_keyframe_interval, UNBEZEL_BITDEPTH_8, false, slice_count,
                    &session, &ltr_enabled
                );
            }
        }
    } else {
        CFStringRef profile = (codec_type == kCMVideoCodecType_HEVC)
                                  ? kVTProfileLevel_HEVC_Main_AutoLevel
                                  : kVTProfileLevel_H264_High_AutoLevel;
        if (want_ltr) {
            st = try_build_encoder_session(
                enc, true, true, true, profile, false, max_keyframe_interval,
                UNBEZEL_BITDEPTH_8, false, slice_count, &session, &ltr_enabled
            );
        }
        if (st == noErr && session != NULL) {
            hw_required_succeeded = true;
        } else {
            st = try_build_encoder_session(
                enc, true, false, want_ltr, profile, false, max_keyframe_interval,
                UNBEZEL_BITDEPTH_8, false, slice_count, &session, &ltr_enabled
            );
            if (st == noErr && session != NULL) {
                hw_required_succeeded = true;
            } else {
                st = try_build_encoder_session(
                    enc, false, false, want_ltr, profile, false, max_keyframe_interval,
                    UNBEZEL_BITDEPTH_8, false, slice_count, &session, &ltr_enabled
                );
            }
        }
    }

    if (st != noErr || session == NULL) {
        if (session != NULL) {
            VTCompressionSessionInvalidate(session);
            CFRelease(session);
        }
        pthread_cond_destroy(&enc->cond);
        pthread_mutex_destroy(&enc->lock);
        free(enc);
        write_osstatus_err(err_buf, err_buf_len, "VTCompressionSessionCreate/Prepare failed", st);
        return UNBEZEL_VT_CODEC_ERROR;
    }

    enc->session = session;
    enc->is_hardware = hw_required_succeeded;
    enc->ltr_enabled = ltr_enabled;
    enc->actual_chroma = actual_chroma;
    enc->actual_bit_depth = actual_bit_depth;

    CFBooleanRef hw_flag = NULL;
    if (VTSessionCopyProperty(
            session,
            kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder,
            kCFAllocatorDefault,
            &hw_flag
        ) == noErr &&
        hw_flag != NULL) {
        if (CFGetTypeID(hw_flag) == CFBooleanGetTypeID()) {
            enc->is_hardware = CFBooleanGetValue(hw_flag);
        }
        CFRelease(hw_flag);
    }

    if (out_is_hardware != NULL) {
        *out_is_hardware = enc->is_hardware ? 1 : 0;
    }
    if (out_ltr_enabled != NULL) {
        *out_ltr_enabled = enc->ltr_enabled ? 1 : 0;
    }
    if (out_actual_chroma != NULL) {
        *out_actual_chroma = enc->actual_chroma;
    }
    if (out_actual_bit_depth != NULL) {
        *out_actual_bit_depth = enc->actual_bit_depth;
    }
    *out_enc = enc;
    return UNBEZEL_VT_OK;
}

int32_t unbezel_vt_encoder_set_bitrate(
    UnbezelVtEncoder *enc,
    uint32_t bitrate_bps,
    char *err_buf,
    size_t err_buf_len
) {
    if (enc == NULL || enc->session == NULL || bitrate_bps == 0) {
        write_err(err_buf, err_buf_len, "invalid argument to encoder_set_bitrate");
        return UNBEZEL_VT_INVALID_ARG;
    }
    bool drl_applied = false;
    OSStatus st = vt_apply_bitrate_properties(
        enc->session,
        enc->width,
        enc->height,
        enc->fps,
        enc->low_latency_rc,
        bitrate_bps,
        &drl_applied
    );
    if (st != noErr) {
        write_osstatus_err(err_buf, err_buf_len, "AverageBitRate update failed", st);
        return UNBEZEL_VT_CODEC_ERROR;
    }
    enc->data_rate_limits_applied = drl_applied;
    enc->bitrate_bps = bitrate_bps;
    return UNBEZEL_VT_OK;
}

uint8_t unbezel_vt_encoder_data_rate_limits_applied(const UnbezelVtEncoder *enc) {
    if (enc == NULL) {
        return 0;
    }
    return enc->data_rate_limits_applied ? 1u : 0u;
}

int32_t unbezel_vt_encoder_encode(
    UnbezelVtEncoder *enc,
    CVPixelBufferRef pixel_buffer,
    uint64_t frame_index,
    uint8_t force_keyframe,
    uint8_t force_ltr_refresh,
    uint8_t has_ack_ltr_token,
    int64_t ack_ltr_token,
    UnbezelVtEncodedPacket *out_pkt,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pkt != NULL) {
        memset(out_pkt, 0, sizeof(*out_pkt));
    }
    if (enc == NULL || enc->session == NULL || pixel_buffer == NULL || out_pkt == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to encoder_encode");
        return UNBEZEL_VT_INVALID_ARG;
    }

    bool need_force_kf = (force_keyframe != 0) || (force_ltr_refresh != 0 && !enc->ltr_enabled);
    bool need_ltr_refresh = (force_ltr_refresh != 0) && enc->ltr_enabled && !need_force_kf;
    bool need_ltr_ack = (has_ack_ltr_token != 0) && enc->ltr_enabled;

    CFMutableDictionaryRef frame_props = NULL;
    if (need_force_kf || need_ltr_refresh || need_ltr_ack) {
        frame_props = CFDictionaryCreateMutable(
            kCFAllocatorDefault,
            3,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks
        );
        if (frame_props == NULL) {
            write_err(err_buf, err_buf_len, "CFDictionaryCreateMutable failed for frame_props");
            return UNBEZEL_VT_ERROR;
        }
        if (need_force_kf) {
            CFDictionarySetValue(frame_props, kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue);
        }
        if (@available(macOS 12.0, *)) {
            if (need_ltr_ack) {
                CFNumberRef tok_num = CFNumberCreate(
                    kCFAllocatorDefault,
                    kCFNumberSInt64Type,
                    &ack_ltr_token
                );
                if (tok_num != NULL) {
                    const void *vals[1] = { tok_num };
                    CFArrayRef ack_arr = CFArrayCreate(
                        kCFAllocatorDefault,
                        vals,
                        1,
                        &kCFTypeArrayCallBacks
                    );
                    if (ack_arr != NULL) {
                        CFDictionarySetValue(
                            frame_props,
                            kVTEncodeFrameOptionKey_AcknowledgedLTRTokens,
                            ack_arr
                        );
                        CFRelease(ack_arr);
                    }
                    CFRelease(tok_num);
                }
            }
            if (need_ltr_refresh) {
                CFDictionarySetValue(
                    frame_props,
                    kVTEncodeFrameOptionKey_ForceLTRRefresh,
                    kCFBooleanTrue
                );
            }
        }
    }

    pthread_mutex_lock(&enc->lock);
    encoder_clear_staging_locked(enc);
    pthread_mutex_unlock(&enc->lock);

    CMTime pts = CMTimeMake((int64_t)frame_index, (int32_t)enc->fps);
    CMTime duration = CMTimeMake(1, (int32_t)enc->fps);
    VTEncodeInfoFlags info_flags = 0;

    uint64_t t0_ns = monotonic_now_ns();
    OSStatus enc_st = VTCompressionSessionEncodeFrame(
        enc->session,
        pixel_buffer,
        pts,
        duration,
        frame_props,
        NULL,
        &info_flags
    );
    if (frame_props != NULL) {
        CFRelease(frame_props);
    }
    if (enc_st != noErr) {
        write_osstatus_err(err_buf, err_buf_len, "VTCompressionSessionEncodeFrame failed", enc_st);
        return UNBEZEL_VT_CODEC_ERROR;
    }

    // Wait for the low-latency hardware encode callback without forcing a full pipeline drain.
    // Loop against a monotonic 50ms deadline to handle spurious wakeups cleanly; fall back to
    // `VTCompressionSessionCompleteFrames` only if a frame remains buffered past the deadline.
    pthread_mutex_lock(&enc->lock);
    uint64_t wait_deadline_ns = monotonic_now_ns() + (50ULL * 1000000ULL);
    while (!enc->callback_fired) {
        uint64_t now_ns = monotonic_now_ns();
        if (now_ns >= wait_deadline_ns) {
            break;
        }
        uint64_t rem_ns = wait_deadline_ns - now_ns;
        struct timespec rel;
        rel.tv_sec = (time_t)(rem_ns / 1000000000ULL);
        rel.tv_nsec = (long)(rem_ns % 1000000000ULL);
        int wait_rc = pthread_cond_timedwait_relative_np(&enc->cond, &enc->lock, &rel);
        if (wait_rc == ETIMEDOUT) {
            break;
        }
    }
    bool done = enc->callback_fired;
    pthread_mutex_unlock(&enc->lock);
    if (!done) {
        OSStatus comp_st = VTCompressionSessionCompleteFrames(enc->session, pts);
        if (comp_st != noErr) {
            write_osstatus_err(
                err_buf,
                err_buf_len,
                "VTCompressionSessionCompleteFrames failed",
                comp_st
            );
            return UNBEZEL_VT_CODEC_ERROR;
        }
    }

    pthread_mutex_lock(&enc->lock);
    if (!enc->callback_fired) {
        pthread_mutex_unlock(&enc->lock);
        write_err(err_buf, err_buf_len, "VideoToolbox encoder did not emit frame");
        return UNBEZEL_VT_NO_FRAME;
    }
    if (enc->callback_status != noErr) {
        OSStatus cb_st = enc->callback_status;
        encoder_clear_staging_locked(enc);
        pthread_mutex_unlock(&enc->lock);
        write_osstatus_err(err_buf, err_buf_len, "VideoToolbox encode callback failed", cb_st);
        return UNBEZEL_VT_CODEC_ERROR;
    }

    out_pkt->avcc_data = enc->out_avcc;
    out_pkt->avcc_len = enc->out_avcc_len;
    out_pkt->nal_length_size = enc->out_nal_len_size;
    out_pkt->is_keyframe = enc->out_is_keyframe ? 1 : 0;
    out_pkt->frame_dropped = enc->frame_dropped ? 1 : 0;
    out_pkt->has_ltr_token = enc->out_has_ltr_token ? 1 : 0;
    out_pkt->ltr_token = enc->out_ltr_token;
    out_pkt->encode_latency_us =
        (enc->encode_done_ns >= t0_ns) ? ((enc->encode_done_ns - t0_ns) / 1000ULL) : 0;
    out_pkt->vps = enc->out_vps;
    out_pkt->vps_len = enc->out_vps_len;
    out_pkt->sps = enc->out_sps;
    out_pkt->sps_len = enc->out_sps_len;
    out_pkt->pps = enc->out_pps;
    out_pkt->pps_len = enc->out_pps_len;

    // Transfer ownership of heap buffers to caller.
    enc->out_avcc = NULL;
    enc->out_avcc_len = 0;
    enc->out_vps = NULL;
    enc->out_vps_len = 0;
    enc->out_sps = NULL;
    enc->out_sps_len = 0;
    enc->out_pps = NULL;
    enc->out_pps_len = 0;

    pthread_mutex_unlock(&enc->lock);
    return UNBEZEL_VT_OK;
}

void unbezel_vt_encoder_flush(UnbezelVtEncoder *enc) {
    if (enc == NULL || enc->session == NULL) {
        return;
    }
    (void)VTCompressionSessionCompleteFrames(enc->session, kCMTimeInvalid);
    pthread_mutex_lock(&enc->lock);
    encoder_clear_staging_locked(enc);
    pthread_cond_signal(&enc->cond);
    pthread_mutex_unlock(&enc->lock);
}

void unbezel_vt_encoder_destroy(UnbezelVtEncoder *enc) {
    if (enc == NULL) {
        return;
    }
    if (enc->session != NULL) {
        // Flush and invalidate before releasing so no callback can ever execute after free.
        (void)VTCompressionSessionCompleteFrames(enc->session, kCMTimeInvalid);
        VTCompressionSessionInvalidate(enc->session);
        CFRelease(enc->session);
        enc->session = NULL;
    }
    pthread_mutex_lock(&enc->lock);
    encoder_clear_staging_locked(enc);
    pthread_mutex_unlock(&enc->lock);
    pthread_cond_destroy(&enc->cond);
    pthread_mutex_destroy(&enc->lock);
    free(enc);
}

/* =========================================================================
 * 3. VideoToolbox Low-Latency Hardware Decoder (VTDecompressionSession)
 * ========================================================================= */

typedef struct UnbezelVtDecoder {
    VTDecompressionSessionRef session;
    CMVideoFormatDescriptionRef format_desc;
    CMVideoCodecType codec_type;
    OSType output_pixel_format;
    bool low_latency;
    bool hdr;
    bool is_hardware;

    pthread_mutex_t lock;
    bool callback_fired;
    OSStatus callback_status;
    uint64_t decode_done_ns;
    CVPixelBufferRef out_pixel_buffer;
} UnbezelVtDecoder;

static void vt_decode_output_callback(
    void *decompression_output_ref_con,
    void *source_frame_ref_con,
    OSStatus status,
    VTDecodeInfoFlags info_flags,
    CVImageBufferRef image_buffer,
    CMTime presentation_time_stamp,
    CMTime presentation_duration
) {
    (void)source_frame_ref_con;
    (void)info_flags;
    (void)presentation_time_stamp;
    (void)presentation_duration;

    uint64_t done_ns = monotonic_now_ns();
    UnbezelVtDecoder *dec = (UnbezelVtDecoder *)decompression_output_ref_con;
    if (dec == NULL) {
        return;
    }

    pthread_mutex_lock(&dec->lock);
    dec->decode_done_ns = done_ns;
    dec->callback_status = status;
    dec->callback_fired = true;

    if (dec->out_pixel_buffer != NULL) {
        CVPixelBufferRelease(dec->out_pixel_buffer);
        dec->out_pixel_buffer = NULL;
    }
    if (status == noErr && image_buffer != NULL) {
        dec->out_pixel_buffer = CVPixelBufferRetain(image_buffer);
    }
    pthread_mutex_unlock(&dec->lock);
}

static void decoder_teardown_session(UnbezelVtDecoder *dec) {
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

static OSType select_decoder_output_cv_type(
    uint32_t output_pixfmt,
    uint32_t chroma_format,
    uint32_t bit_depth,
    uint8_t hdr
) {
    if (output_pixfmt == UNBEZEL_PIXFMT_BGRA8) {
        return kCVPixelFormatType_32BGRA;
    }
    bool is_10bit = (bit_depth == UNBEZEL_BITDEPTH_10) || (hdr != 0) ||
                    (output_pixfmt == UNBEZEL_PIXFMT_P010);
    if (chroma_format == UNBEZEL_CHROMA_444) {
        return is_10bit
                   ? kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange
                   : kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange;
    }
    return is_10bit
               ? kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
               : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
}

int32_t unbezel_vt_decoder_create(
    uint32_t codec_id,
    uint32_t output_pixfmt,
    uint8_t low_latency,
    uint32_t chroma_format,
    uint32_t bit_depth,
    uint8_t hdr,
    UnbezelVtDecoder **out_dec,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_dec != NULL) {
        *out_dec = NULL;
    }
    if (out_dec == NULL) {
        write_err(err_buf, err_buf_len, "invalid null out_dec");
        return UNBEZEL_VT_INVALID_ARG;
    }

    CMVideoCodecType codec_type = 0;
    if (codec_id == UNBEZEL_CODEC_HEVC) {
        codec_type = kCMVideoCodecType_HEVC;
    } else if (codec_id == UNBEZEL_CODEC_H264) {
        codec_type = kCMVideoCodecType_H264;
    } else {
        write_err(err_buf, err_buf_len, "VideoToolbox decoder supports HEVC and H.264 only");
        return UNBEZEL_VT_UNAVAILABLE;
    }

    UnbezelVtDecoder *dec = (UnbezelVtDecoder *)calloc(1, sizeof(UnbezelVtDecoder));
    if (dec == NULL) {
        write_err(err_buf, err_buf_len, "calloc failed for UnbezelVtDecoder");
        return UNBEZEL_VT_ERROR;
    }
    if (pthread_mutex_init(&dec->lock, NULL) != 0) {
        free(dec);
        write_err(err_buf, err_buf_len, "pthread_mutex_init failed");
        return UNBEZEL_VT_ERROR;
    }

    dec->codec_type = codec_type;
    dec->output_pixel_format =
        select_decoder_output_cv_type(output_pixfmt, chroma_format, bit_depth, hdr);
    dec->low_latency = low_latency != 0;
    dec->hdr = hdr != 0;
    *out_dec = dec;
    return UNBEZEL_VT_OK;
}

static int32_t decoder_install_format_desc(
    UnbezelVtDecoder *dec,
    CMVideoFormatDescriptionRef new_fmt,
    uint8_t *out_is_hardware,
    char *err_buf,
    size_t err_buf_len
) {
    if (dec->session != NULL && VTDecompressionSessionCanAcceptFormatDescription(dec->session, new_fmt)) {
        if (dec->format_desc != NULL) {
            CFRelease(dec->format_desc);
        }
        dec->format_desc = new_fmt; // Takes caller's +1 retain.
        if (out_is_hardware != NULL) {
            *out_is_hardware = dec->is_hardware ? 1 : 0;
        }
        return UNBEZEL_VT_OK;
    }

    decoder_teardown_session(dec);

    CFMutableDictionaryRef spec = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        2,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (spec == NULL) {
        CFRelease(new_fmt);
        write_err(err_buf, err_buf_len, "CFDictionaryCreateMutable failed for decoder spec");
        return UNBEZEL_VT_ERROR;
    }
    CFDictionarySetValue(
        spec,
        kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder,
        kCFBooleanTrue
    );

    CFMutableDictionaryRef dest_attrs = CFDictionaryCreateMutable(
        kCFAllocatorDefault,
        3,
        &kCFTypeDictionaryKeyCallBacks,
        &kCFTypeDictionaryValueCallBacks
    );
    if (dest_attrs == NULL) {
        CFRelease(spec);
        CFRelease(new_fmt);
        write_err(err_buf, err_buf_len, "CFDictionaryCreateMutable failed for dest_attrs");
        return UNBEZEL_VT_ERROR;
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
    cb_record.decompressionOutputCallback = vt_decode_output_callback;
    cb_record.decompressionOutputRefCon = dec;

    VTDecompressionSessionRef session = NULL;
    bool hw_required_succeeded = false;
    OSStatus st = VTDecompressionSessionCreate(
        kCFAllocatorDefault,
        new_fmt,
        spec,
        dest_attrs,
        &cb_record,
        &session
    );
    if (st == noErr && session != NULL) {
        hw_required_succeeded = true;
    } else {
        if (session != NULL) {
            VTDecompressionSessionInvalidate(session);
            CFRelease(session);
            session = NULL;
        }
        CFDictionaryRemoveValue(
            spec,
            kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder
        );
        CFDictionarySetValue(
            spec,
            kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
            kCFBooleanTrue
        );
        st = VTDecompressionSessionCreate(
            kCFAllocatorDefault,
            new_fmt,
            spec,
            dest_attrs,
            &cb_record,
            &session
        );
    }

    if ((st != noErr || session == NULL) &&
        dec->output_pixel_format != kCVPixelFormatType_32BGRA) {
        // Fallback: allow VideoToolbox to output 32BGRA (e.g. if a specific 4:4:4/10-bit
        // destination format isn't supported directly by the session).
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
            spec,
            dest_attrs,
            &cb_record,
            &session
        );
    }

    CFRelease(dest_attrs);
    CFRelease(spec);

    if (st != noErr || session == NULL) {
        if (session != NULL) {
            VTDecompressionSessionInvalidate(session);
            CFRelease(session);
        }
        CFRelease(new_fmt);
        write_osstatus_err(err_buf, err_buf_len, "VTDecompressionSessionCreate failed", st);
        return UNBEZEL_VT_CODEC_ERROR;
    }

    if (dec->low_latency) {
        (void)VTSessionSetProperty(session, kVTDecompressionPropertyKey_RealTime, kCFBooleanTrue);
    }
    if (dec->hdr) {
        if (@available(macOS 11.0, *)) {
            (void)VTSessionSetProperty(
                session,
                kVTDecompressionPropertyKey_PropagatePerFrameHDRDisplayMetadata,
                kCFBooleanTrue
            );
        }
    }

    dec->session = session;
    dec->format_desc = new_fmt; // Takes caller's +1 retain.
    dec->is_hardware = hw_required_succeeded;

    CFBooleanRef hw_flag = NULL;
    if (VTSessionCopyProperty(
            session,
            kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
            kCFAllocatorDefault,
            &hw_flag
        ) == noErr &&
        hw_flag != NULL) {
        if (CFGetTypeID(hw_flag) == CFBooleanGetTypeID()) {
            dec->is_hardware = CFBooleanGetValue(hw_flag);
        }
        CFRelease(hw_flag);
    }

    if (out_is_hardware != NULL) {
        *out_is_hardware = dec->is_hardware ? 1 : 0;
    }
    return UNBEZEL_VT_OK;
}

int32_t unbezel_vt_decoder_configure_hevc(
    UnbezelVtDecoder *dec,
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
        write_err(err_buf, err_buf_len, "invalid HEVC parameter sets for decoder_configure");
        return UNBEZEL_VT_INVALID_ARG;
    }

    const uint8_t *const ptrs[3] = { vps, sps, pps };
    const size_t sizes[3] = { vps_len, sps_len, pps_len };
    CMVideoFormatDescriptionRef fmt = NULL;
    OSStatus st = CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        kCFAllocatorDefault,
        3,
        ptrs,
        sizes,
        4,
        NULL,
        &fmt
    );
    if (st != noErr || fmt == NULL) {
        write_osstatus_err(
            err_buf,
            err_buf_len,
            "CMVideoFormatDescriptionCreateFromHEVCParameterSets failed",
            st
        );
        return UNBEZEL_VT_CODEC_ERROR;
    }

    return decoder_install_format_desc(dec, fmt, out_is_hardware, err_buf, err_buf_len);
}

int32_t unbezel_vt_decoder_configure_h264(
    UnbezelVtDecoder *dec,
    const uint8_t *sps,
    size_t sps_len,
    const uint8_t *pps,
    size_t pps_len,
    uint8_t *out_is_hardware,
    char *err_buf,
    size_t err_buf_len
) {
    if (dec == NULL || sps == NULL || sps_len == 0 || pps == NULL || pps_len == 0) {
        write_err(err_buf, err_buf_len, "invalid H.264 parameter sets for decoder_configure");
        return UNBEZEL_VT_INVALID_ARG;
    }

    const uint8_t *const ptrs[2] = { sps, pps };
    const size_t sizes[2] = { sps_len, pps_len };
    CMVideoFormatDescriptionRef fmt = NULL;
    OSStatus st = CMVideoFormatDescriptionCreateFromH264ParameterSets(
        kCFAllocatorDefault,
        2,
        ptrs,
        sizes,
        4,
        &fmt
    );
    if (st != noErr || fmt == NULL) {
        write_osstatus_err(
            err_buf,
            err_buf_len,
            "CMVideoFormatDescriptionCreateFromH264ParameterSets failed",
            st
        );
        return UNBEZEL_VT_CODEC_ERROR;
    }

    return decoder_install_format_desc(dec, fmt, out_is_hardware, err_buf, err_buf_len);
}

int32_t unbezel_vt_decoder_decode(
    UnbezelVtDecoder *dec,
    const uint8_t *avcc_data,
    size_t avcc_len,
    uint64_t pts_us,
    CVPixelBufferRef *out_pb,
    uint64_t *out_decode_latency_us,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_pb != NULL) {
        *out_pb = NULL;
    }
    if (out_decode_latency_us != NULL) {
        *out_decode_latency_us = 0;
    }
    if (dec == NULL || avcc_data == NULL || avcc_len == 0 || out_pb == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to decoder_decode");
        return UNBEZEL_VT_INVALID_ARG;
    }
    if (dec->session == NULL || dec->format_desc == NULL) {
        write_err(err_buf, err_buf_len, "decoder not configured with parameter sets yet");
        return UNBEZEL_VT_CODEC_ERROR;
    }

    CMBlockBufferRef block = NULL;
    OSStatus st = CMBlockBufferCreateWithMemoryBlock(
        kCFAllocatorDefault,
        NULL,
        avcc_len,
        kCFAllocatorDefault,
        NULL,
        0,
        avcc_len,
        0,
        &block
    );
    if (st != kCMBlockBufferNoErr || block == NULL) {
        write_osstatus_err(err_buf, err_buf_len, "CMBlockBufferCreateWithMemoryBlock failed", st);
        return UNBEZEL_VT_ERROR;
    }

    st = CMBlockBufferReplaceDataBytes(avcc_data, block, 0, avcc_len);
    if (st != kCMBlockBufferNoErr) {
        CFRelease(block);
        write_osstatus_err(err_buf, err_buf_len, "CMBlockBufferReplaceDataBytes failed", st);
        return UNBEZEL_VT_ERROR;
    }

    CMSampleTimingInfo timing;
    timing.duration = kCMTimeInvalid;
    int64_t safe_pts = pts_us > (uint64_t)INT64_MAX ? INT64_MAX : (int64_t)pts_us;
    timing.presentationTimeStamp = CMTimeMake(safe_pts, 1000000);
    timing.decodeTimeStamp = kCMTimeInvalid;
    const size_t sample_size = avcc_len;

    CMSampleBufferRef sample_buf = NULL;
    st = CMSampleBufferCreateReady(
        kCFAllocatorDefault,
        block,
        dec->format_desc,
        1,
        1,
        &timing,
        1,
        &sample_size,
        &sample_buf
    );
    CFRelease(block); // CMSampleBuffer retains block.
    if (st != noErr || sample_buf == NULL) {
        write_osstatus_err(err_buf, err_buf_len, "CMSampleBufferCreateReady failed", st);
        return UNBEZEL_VT_CODEC_ERROR;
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
    uint64_t t0_ns = monotonic_now_ns();
    // Synchronous decode (flags = 0) guarantees lowest possible latency and deterministic
    // callback completion before returning.
    st = VTDecompressionSessionDecodeFrame(dec->session, sample_buf, 0, NULL, &info_flags);
    CFRelease(sample_buf);
    if (st != noErr) {
        write_osstatus_err(err_buf, err_buf_len, "VTDecompressionSessionDecodeFrame failed", st);
        return UNBEZEL_VT_CODEC_ERROR;
    }

    pthread_mutex_lock(&dec->lock);
    if (!dec->callback_fired) {
        pthread_mutex_unlock(&dec->lock);
        return UNBEZEL_VT_NO_FRAME;
    }
    if (dec->callback_status != noErr || dec->out_pixel_buffer == NULL) {
        OSStatus cb_st = dec->callback_status;
        if (dec->out_pixel_buffer != NULL) {
            CVPixelBufferRelease(dec->out_pixel_buffer);
            dec->out_pixel_buffer = NULL;
        }
        pthread_mutex_unlock(&dec->lock);
        write_osstatus_err(err_buf, err_buf_len, "VideoToolbox decode callback failed", cb_st);
        return UNBEZEL_VT_CODEC_ERROR;
    }

    *out_pb = dec->out_pixel_buffer; // Transfers +1 retain to caller.
    dec->out_pixel_buffer = NULL;
    if (out_decode_latency_us != NULL) {
        *out_decode_latency_us =
            (dec->decode_done_ns >= t0_ns) ? ((dec->decode_done_ns - t0_ns) / 1000ULL) : 0;
    }
    pthread_mutex_unlock(&dec->lock);
    return UNBEZEL_VT_OK;
}

void unbezel_vt_decoder_flush(UnbezelVtDecoder *dec) {
    if (dec == NULL || dec->session == NULL) {
        return;
    }
    (void)VTDecompressionSessionWaitForAsynchronousFrames(dec->session);
}

void unbezel_vt_decoder_destroy(UnbezelVtDecoder *dec) {
    if (dec == NULL) {
        return;
    }
    decoder_teardown_session(dec);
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
 * 4. ScreenCaptureKit Continuous Capture (SCStream)
 * ========================================================================= */

static BOOL is_sck_permission_error(NSError * _Nullable error) {
    if (error == nil) {
        return NO;
    }
    if (@available(macOS 12.3, *)) {
        if ([error.domain isEqualToString:SCStreamErrorDomain]) {
            NSInteger code = error.code;
            if (code == SCStreamErrorUserDeclined ||
                code == SCStreamErrorMissingEntitlements ||
                code == SCStreamErrorUserStopped) {
                return YES;
            }
        }
    }
    NSString *desc = error.localizedDescription;
    if (desc != nil) {
        NSString *lower = desc.lowercaseString;
        if ([lower containsString:@"declined"] ||
            [lower containsString:@"tcc"] ||
            [lower containsString:@"permission"] ||
            [lower containsString:@"not authorized"] ||
            [lower containsString:@"not permitted"]) {
            return YES;
        }
    }
    return NO;
}

typedef struct UnbezelSckSlot {
    CVPixelBufferRef pixel_buffer;
    uint64_t capture_ts_us;
    uint32_t width;
    uint32_t height;
    uint32_t dirty_count;
    UnbezelVtRect dirty_rects[UNBEZEL_SCK_MAX_DIRTY_RECTS];
} UnbezelSckSlot;

#define UNBEZEL_SCK_AUDIO_RING_CAP 19200

API_AVAILABLE(macos(12.3))
@interface UnbezelSckRingState : NSObject {
@public
    pthread_mutex_t _lock;
    pthread_cond_t _cond;
    bool _lock_initialized;
    bool _cond_initialized;
    UnbezelSckSlot _slots[UNBEZEL_SCK_RING_MAX];
    uint32_t _capacity;
    uint32_t _head;
    uint32_t _count;
    int16_t _audio_ring[UNBEZEL_SCK_AUDIO_RING_CAP];
    size_t _audio_head;
    size_t _audio_count;
    bool _stopped;
    bool _errored;
    int32_t _error_code;
    char _error_msg[256];
}
- (instancetype _Nullable)initWithCapacity:(uint32_t)capacity;
- (void)markStoppedAndDrain;
@end

API_AVAILABLE(macos(12.3))
@implementation UnbezelSckRingState

- (instancetype _Nullable)initWithCapacity:(uint32_t)capacity {
    self = [super init];
    if (self != nil) {
        _lock_initialized = false;
        _cond_initialized = false;
        if (pthread_mutex_init(&_lock, NULL) != 0) {
            return nil;
        }
        _lock_initialized = true;
        if (pthread_cond_init(&_cond, NULL) != 0) {
            return nil;
        }
        _cond_initialized = true;
        if (capacity < 1) {
            capacity = 1;
        }
        if (capacity > UNBEZEL_SCK_RING_MAX) {
            capacity = UNBEZEL_SCK_RING_MAX;
        }
        _capacity = capacity;
        _head = 0;
        _count = 0;
        _audio_head = 0;
        _audio_count = 0;
        _stopped = false;
        _errored = false;
        _error_code = UNBEZEL_VT_OK;
        _error_msg[0] = '\0';
        memset(_slots, 0, sizeof(_slots));
    }
    return self;
}

- (void)drainLocked {
    for (uint32_t i = 0; i < _capacity; i++) {
        if (_slots[i].pixel_buffer != NULL) {
            CVPixelBufferRelease(_slots[i].pixel_buffer);
            _slots[i].pixel_buffer = NULL;
        }
        _slots[i].dirty_count = 0;
    }
    _head = 0;
    _count = 0;
    _audio_head = 0;
    _audio_count = 0;
}

- (void)markStoppedAndDrain {
    if (!_lock_initialized) {
        return;
    }
    pthread_mutex_lock(&_lock);
    _stopped = true;
    [self drainLocked];
    if (_cond_initialized) {
        pthread_cond_broadcast(&_cond);
    }
    pthread_mutex_unlock(&_lock);
}

- (void)dealloc {
    if (_lock_initialized) {
        pthread_mutex_lock(&_lock);
        [self drainLocked];
        pthread_mutex_unlock(&_lock);
    }
    if (_cond_initialized) {
        pthread_cond_destroy(&_cond);
        _cond_initialized = false;
    }
    if (_lock_initialized) {
        pthread_mutex_destroy(&_lock);
        _lock_initialized = false;
    }
}

@end

API_AVAILABLE(macos(12.3))
@interface UnbezelSckStreamDelegate : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, strong) UnbezelSckRingState *state;
@end

static inline int16_t f32_to_i16_sample(float v) {
    if (v >= 1.0f) {
        return 32767;
    }
    if (v <= -1.0f) {
        return -32768;
    }
    return (int16_t)(v * 32767.0f);
}

static void sck_push_audio_sample_buffer(UnbezelSckRingState *st, CMSampleBufferRef sampleBuffer) {
    CMFormatDescriptionRef fmt_desc = CMSampleBufferGetFormatDescription(sampleBuffer);
    if (fmt_desc == NULL) {
        return;
    }
    const AudioStreamBasicDescription *asbd = CMAudioFormatDescriptionGetStreamBasicDescription(fmt_desc);
    if (asbd == NULL || asbd->mFormatID != kAudioFormatLinearPCM || asbd->mChannelsPerFrame == 0) {
        return;
    }

    size_t abl_size = 0;
    OSStatus sz_st = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        &abl_size,
        NULL,
        0,
        NULL,
        NULL,
        0,
        NULL
    );
    if (sz_st != noErr || abl_size == 0 || abl_size > 4096) {
        return;
    }
    uint8_t abl_storage[4096];
    AudioBufferList *abl = (AudioBufferList *)abl_storage;
    CMBlockBufferRef block_buf = NULL;
    OSStatus st_code = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
        sampleBuffer,
        NULL,
        abl,
        abl_size,
        NULL,
        NULL,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &block_buf
    );
    if (st_code != noErr || abl->mNumberBuffers == 0) {
        if (block_buf != NULL) {
            CFRelease(block_buf);
        }
        return;
    }

    bool is_float = (asbd->mFormatFlags & kAudioFormatFlagIsFloat) != 0;
    bool is_non_interleaved = (asbd->mFormatFlags & kAudioFormatFlagIsNonInterleaved) != 0;
    int16_t tmp[3840];
    size_t out_samples = 0;

    if (is_float && asbd->mBitsPerChannel == 32) {
        if (is_non_interleaved) {
            const float *left = (const float *)abl->mBuffers[0].mData;
            const float *right = abl->mNumberBuffers > 1 ? (const float *)abl->mBuffers[1].mData : left;
            size_t frames = abl->mBuffers[0].mDataByteSize / sizeof(float);
            if (left != NULL && right != NULL) {
                if (frames > 1920) {
                    frames = 1920;
                }
                for (size_t i = 0; i < frames; i++) {
                    tmp[out_samples++] = f32_to_i16_sample(left[i]);
                    tmp[out_samples++] = f32_to_i16_sample(right[i]);
                }
            }
        } else {
            const float *src = (const float *)abl->mBuffers[0].mData;
            uint32_t ch = asbd->mChannelsPerFrame;
            size_t frames = abl->mBuffers[0].mDataByteSize / (sizeof(float) * ch);
            if (src != NULL) {
                if (frames > 1920) {
                    frames = 1920;
                }
                for (size_t i = 0; i < frames; i++) {
                    float l = src[i * ch];
                    float r = ch > 1 ? src[i * ch + 1] : l;
                    tmp[out_samples++] = f32_to_i16_sample(l);
                    tmp[out_samples++] = f32_to_i16_sample(r);
                }
            }
        }
    } else if (!is_float && asbd->mBitsPerChannel == 16 && !is_non_interleaved) {
        const int16_t *src = (const int16_t *)abl->mBuffers[0].mData;
        uint32_t ch = asbd->mChannelsPerFrame;
        size_t frames = abl->mBuffers[0].mDataByteSize / (sizeof(int16_t) * ch);
        if (src != NULL) {
            if (frames > 1920) {
                frames = 1920;
            }
            for (size_t i = 0; i < frames; i++) {
                int16_t l = src[i * ch];
                int16_t r = ch > 1 ? src[i * ch + 1] : l;
                tmp[out_samples++] = l;
                tmp[out_samples++] = r;
            }
        }
    }

    if (block_buf != NULL) {
        CFRelease(block_buf);
    }
    if (out_samples == 0) {
        return;
    }

    pthread_mutex_lock(&st->_lock);
    if (!st->_stopped) {
        if (st->_audio_count + out_samples > UNBEZEL_SCK_AUDIO_RING_CAP) {
            size_t drop = (st->_audio_count + out_samples) - UNBEZEL_SCK_AUDIO_RING_CAP;
            drop = (drop + 1) & ~(size_t)1;
            if (drop > st->_audio_count) {
                drop = st->_audio_count;
            }
            st->_audio_head = (st->_audio_head + drop) % UNBEZEL_SCK_AUDIO_RING_CAP;
            st->_audio_count -= drop;
        }
        size_t tail = (st->_audio_head + st->_audio_count) % UNBEZEL_SCK_AUDIO_RING_CAP;
        for (size_t i = 0; i < out_samples; i++) {
            st->_audio_ring[(tail + i) % UNBEZEL_SCK_AUDIO_RING_CAP] = tmp[i];
        }
        st->_audio_count += out_samples;
    }
    pthread_mutex_unlock(&st->_lock);
}

static void sck_merge_dirty_rects(
    UnbezelVtRect *dst,
    uint32_t *dst_count,
    const UnbezelVtRect *src,
    uint32_t src_count
) {
    if (dst == NULL || dst_count == NULL) {
        return;
    }
    // Empty dirty-rect list signals full-frame/unknown damage; preserve conservatively.
    if (*dst_count == 0 || src == NULL || src_count == 0) {
        *dst_count = 0;
        return;
    }
    for (uint32_t i = 0; i < src_count; i++) {
        UnbezelVtRect r = src[i];
        if (r.width == 0 || r.height == 0) {
            continue;
        }
        if (*dst_count < UNBEZEL_SCK_MAX_DIRTY_RECTS) {
            dst[*dst_count] = r;
            (*dst_count)++;
        } else {
            UnbezelVtRect *last = &dst[UNBEZEL_SCK_MAX_DIRTY_RECTS - 1];
            uint32_t x1 = last->x < r.x ? last->x : r.x;
            uint32_t y1 = last->y < r.y ? last->y : r.y;
            uint32_t r1 = last->x + last->width;
            uint32_t r2 = r.x + r.width;
            uint32_t b1 = last->y + last->height;
            uint32_t b2 = r.y + r.height;
            last->x = x1;
            last->y = y1;
            last->width = (r1 > r2 ? r1 : r2) - x1;
            last->height = (b1 > b2 ? b1 : b2) - y1;
        }
    }
}

API_AVAILABLE(macos(12.3))
@implementation UnbezelSckStreamDelegate

- (void)stream:(SCStream *)stream
    didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer
                   ofType:(SCStreamOutputType)type {
    (void)stream;
    if (sampleBuffer == NULL) {
        return;
    }

    UnbezelSckRingState *st = self.state;
    if (st == nil) {
        return;
    }

    if (@available(macOS 13.0, *)) {
        if (type == SCStreamOutputTypeAudio) {
            sck_push_audio_sample_buffer(st, sampleBuffer);
            return;
        }
    }
    if (type != SCStreamOutputTypeScreen) {
        return;
    }

    uint64_t ts_us = monotonic_now_ns() / 1000ULL;

    // Inspect frame status and dirty rects attached by ScreenCaptureKit.
    CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
    NSArray *dirty_array = nil;
    if (attachments != NULL && CFArrayGetCount(attachments) > 0) {
        NSDictionary *dict = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
        if ([dict isKindOfClass:[NSDictionary class]]) {
            NSNumber *status_num = dict[SCStreamFrameInfoStatus];
            if (status_num != nil) {
                SCFrameStatus status = (SCFrameStatus)status_num.integerValue;
                if (status != SCFrameStatusComplete) {
                    return;
                }
            }
            id dirty_obj = dict[SCStreamFrameInfoDirtyRects];
            if ([dirty_obj isKindOfClass:[NSArray class]]) {
                dirty_array = (NSArray *)dirty_obj;
            }
        }
    }

    CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
    if (pb == NULL) {
        return;
    }
    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) {
        return;
    }

    UnbezelVtRect rects[UNBEZEL_SCK_MAX_DIRTY_RECTS];
    uint32_t rect_count = 0;
    if (dirty_array != nil) {
        for (id entry in dirty_array) {
            CGRect r = CGRectZero;
            BOOL parsed = NO;
            if ([entry isKindOfClass:[NSDictionary class]]) {
                parsed = CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)entry, &r);
            } else if ([entry isKindOfClass:[NSValue class]]) {
                NSValue *val = (NSValue *)entry;
                if (strcmp(val.objCType, @encode(CGRect)) == 0) {
                    [val getValue:&r size:sizeof(CGRect)];
                    parsed = YES;
                }
            }
            if (!parsed || CGRectIsEmpty(r)) {
                continue;
            }
            if (!isfinite(r.origin.x) || !isfinite(r.origin.y) ||
                !isfinite(r.size.width) || !isfinite(r.size.height)) {
                continue;
            }
            double rx = fmax(0.0, floor(r.origin.x));
            double ry = fmax(0.0, floor(r.origin.y));
            double rw = ceil(r.origin.x + r.size.width) - rx;
            double rh = ceil(r.origin.y + r.size.height) - ry;
            if (!isfinite(rx) || !isfinite(ry) || !isfinite(rw) || !isfinite(rh) ||
                rw <= 0.0 || rh <= 0.0 || rx >= (double)w || ry >= (double)h) {
                continue;
            }
            uint32_t ux = (uint32_t)rx;
            uint32_t uy = (uint32_t)ry;
            uint32_t uw = (uint32_t)fmin(rw, (double)w - rx);
            uint32_t uh = (uint32_t)fmin(rh, (double)h - ry);
            if (uw == 0 || uh == 0) {
                continue;
            }

            if (rect_count < UNBEZEL_SCK_MAX_DIRTY_RECTS) {
                rects[rect_count].x = ux;
                rects[rect_count].y = uy;
                rects[rect_count].width = uw;
                rects[rect_count].height = uh;
                rect_count++;
            } else {
                // Merge overflow rects into the last slot's bounding union so no damage is lost.
                UnbezelVtRect *last = &rects[UNBEZEL_SCK_MAX_DIRTY_RECTS - 1];
                uint32_t x1 = last->x < ux ? last->x : ux;
                uint32_t y1 = last->y < uy ? last->y : uy;
                uint32_t r1 = last->x + last->width;
                uint32_t r2 = ux + uw;
                uint32_t b1 = last->y + last->height;
                uint32_t b2 = uy + uh;
                last->x = x1;
                last->y = y1;
                last->width = (r1 > r2 ? r1 : r2) - x1;
                last->height = (b1 > b2 ? b1 : b2) - y1;
            }
        }
    }

    pthread_mutex_lock(&st->_lock);
    if (st->_stopped) {
        pthread_mutex_unlock(&st->_lock);
        return;
    }

    if (st->_count == st->_capacity) {
        // Drop oldest queued frame to bound latency and surface memory, preserving its damage.
        UnbezelSckSlot *oldest = &st->_slots[st->_head];
        UnbezelVtRect dropped_rects[UNBEZEL_SCK_MAX_DIRTY_RECTS];
        uint32_t dropped_count = oldest->dirty_count;
        if (dropped_count > 0) {
            memcpy(dropped_rects, oldest->dirty_rects, sizeof(UnbezelVtRect) * dropped_count);
        }
        if (oldest->pixel_buffer != NULL) {
            CVPixelBufferRelease(oldest->pixel_buffer);
            oldest->pixel_buffer = NULL;
        }
        oldest->dirty_count = 0;
        st->_head = (st->_head + 1) % st->_capacity;
        st->_count--;
        if (st->_count > 0) {
            UnbezelSckSlot *next_head = &st->_slots[st->_head];
            sck_merge_dirty_rects(
                next_head->dirty_rects,
                &next_head->dirty_count,
                dropped_rects,
                dropped_count
            );
        } else {
            sck_merge_dirty_rects(rects, &rect_count, dropped_rects, dropped_count);
        }
    }

    uint32_t tail = (st->_head + st->_count) % st->_capacity;
    UnbezelSckSlot *slot = &st->_slots[tail];
    slot->pixel_buffer = CVPixelBufferRetain(pb);
    slot->capture_ts_us = ts_us;
    slot->width = (uint32_t)w;
    slot->height = (uint32_t)h;
    slot->dirty_count = rect_count;
    if (rect_count > 0) {
        memcpy(slot->dirty_rects, rects, sizeof(UnbezelVtRect) * rect_count);
    }
    st->_count++;

    pthread_cond_signal(&st->_cond);
    pthread_mutex_unlock(&st->_lock);
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)stream;
    UnbezelSckRingState *st = self.state;
    if (st == nil) {
        return;
    }
    pthread_mutex_lock(&st->_lock);
    st->_errored = true;
    st->_error_code = is_sck_permission_error(error)
                          ? UNBEZEL_VT_PERMISSION_DENIED
                          : UNBEZEL_VT_ERROR;
    write_nserr(st->_error_msg, sizeof(st->_error_msg), "SCStream stopped with error", error);
    pthread_cond_broadcast(&st->_cond);
    pthread_mutex_unlock(&st->_lock);
}

@end

API_AVAILABLE(macos(12.3))
@interface UnbezelSckCaptureHandle : NSObject
@property (nonatomic, strong) NSLock *streamLock;
@property (nonatomic, assign) BOOL stopped;
@property (nonatomic, strong, nullable) SCStream *stream;
@property (nonatomic, strong, nullable) UnbezelSckStreamDelegate *delegate;
@property (nonatomic, strong, nullable) UnbezelSckRingState *state;
@property (nonatomic, strong, nullable) dispatch_queue_t sampleQueue;
@property (nonatomic, assign) CGDirectDisplayID displayID;
@property (nonatomic, strong, nullable) id curtainObserver;
@property (nonatomic, assign) BOOL audioOutputAdded;
@end

API_AVAILABLE(macos(12.3))
static NSArray<SCWindow *> *unbezel_sck_curtain_windows(SCShareableContent *shareable) {
    NSMutableArray<SCWindow *> *excluded = [NSMutableArray array];
    pid_t self_pid = getpid();
    for (SCWindow *w in shareable.windows) {
        if (w.owningApplication != nil &&
            w.owningApplication.processID == self_pid &&
            w.title != nil &&
            [w.title isEqualToString:@"Unbezel Privacy Curtain"]) {
            [excluded addObject:w];
        }
    }
    return excluded;
}

API_AVAILABLE(macos(12.3))
@implementation UnbezelSckCaptureHandle
@end

uint8_t unbezel_sck_has_permission(void) {
    return CGPreflightScreenCaptureAccess() ? 1 : 0;
}

int32_t unbezel_sck_stream_start(
    uint32_t display_index,
    uint32_t req_width,
    uint32_t req_height,
    uint32_t fps,
    uint32_t pixfmt,
    uint8_t show_cursor,
    uint8_t capture_audio,
    uint32_t queue_depth,
    void **out_handle,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_handle != NULL) {
        *out_handle = NULL;
    }
    if (out_handle == NULL || fps == 0) {
        write_err(err_buf, err_buf_len, "invalid argument to sck_stream_start");
        return UNBEZEL_VT_INVALID_ARG;
    }

    @autoreleasepool {
        @try {
        if (NSClassFromString(@"SCStream") == Nil ||
            NSClassFromString(@"SCShareableContent") == Nil) {
            write_err(err_buf, err_buf_len, "ScreenCaptureKit unavailable on this macOS version");
            return UNBEZEL_VT_UNAVAILABLE;
        }

        if (@available(macOS 12.3, *)) {
            if (!CGPreflightScreenCaptureAccess()) {
                write_err(
                    err_buf,
                    err_buf_len,
                    "macOS Screen Recording permission required (System Settings -> Privacy & Security -> Screen & System Audio Recording)"
                );
                return UNBEZEL_VT_PERMISSION_DENIED;
            }

            NSLock *content_lock = [[NSLock alloc] init];
            __block BOOL content_timed_out = NO;
            __block SCShareableContent *shareable = nil;
            __block NSError *content_error = nil;
            dispatch_semaphore_t content_sem = dispatch_semaphore_create(0);

            [SCShareableContent
                getShareableContentExcludingDesktopWindows:NO
                                       onScreenWindowsOnly:YES
                                         completionHandler:^(
                                             SCShareableContent * _Nullable content,
                                             NSError * _Nullable error
                                         ) {
                                             [content_lock lock];
                                             if (!content_timed_out) {
                                                 shareable = content;
                                                 content_error = error;
                                             }
                                             [content_lock unlock];
                                             dispatch_semaphore_signal(content_sem);
                                         }];

            dispatch_time_t deadline =
                dispatch_time(DISPATCH_TIME_NOW, UNBEZEL_SCK_CONTROL_TIMEOUT_SECS * NSEC_PER_SEC);
            if (dispatch_semaphore_wait(content_sem, deadline) != 0) {
                [content_lock lock];
                content_timed_out = YES;
                [content_lock unlock];
                write_err(err_buf, err_buf_len, "SCShareableContent query timed out");
                return UNBEZEL_VT_TIMEOUT;
            }

            if (content_error != nil || shareable == nil) {
                write_nserr(err_buf, err_buf_len, "SCShareableContent failed", content_error);
                return is_sck_permission_error(content_error)
                           ? UNBEZEL_VT_PERMISSION_DENIED
                           : UNBEZEL_VT_ERROR;
            }

            NSArray<SCDisplay *> *displays = shareable.displays;
            if (displays.count == 0) {
                write_err(err_buf, err_buf_len, "SCShareableContent returned no displays");
                return UNBEZEL_VT_ERROR;
            }

            // Order active displays deterministically with CGMainDisplayID() at index 0 so
            // 0-based multi-monitor indices agree with CoreGraphics display profile negotiation.
            NSMutableArray<SCDisplay *> *ordered_displays =
                [NSMutableArray arrayWithCapacity:displays.count];
            CGDirectDisplayID main_id = CGMainDisplayID();
            for (SCDisplay *d in displays) {
                if (d.displayID == main_id) {
                    [ordered_displays addObject:d];
                    break;
                }
            }
            for (SCDisplay *d in displays) {
                if (ordered_displays.count == 0 ||
                    d.displayID != ordered_displays.firstObject.displayID) {
                    [ordered_displays addObject:d];
                }
            }

            SCDisplay *target = nil;
            if ((NSUInteger)display_index < ordered_displays.count) {
                target = ordered_displays[(NSUInteger)display_index];
            } else {
                write_err(err_buf, err_buf_len, "requested display_index out of range");
                return UNBEZEL_VT_INVALID_ARG;
            }

            NSArray<SCWindow *> *excluded_windows = unbezel_sck_curtain_windows(shareable);
            SCContentFilter *filter =
                [[SCContentFilter alloc] initWithDisplay:target excludingWindows:excluded_windows];
            if (filter == nil) {
                write_err(err_buf, err_buf_len, "SCContentFilter initWithDisplay failed");
                return UNBEZEL_VT_ERROR;
            }

            SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
            if (cfg == nil) {
                write_err(err_buf, err_buf_len, "SCStreamConfiguration init failed");
                return UNBEZEL_VT_ERROR;
            }

            size_t out_w = req_width > 0 ? (size_t)req_width : (size_t)(target.width > 0 ? target.width : 1920);
            size_t out_h = req_height > 0 ? (size_t)req_height : (size_t)(target.height > 0 ? target.height : 1080);
            cfg.width = out_w;
            cfg.height = out_h;
            cfg.minimumFrameInterval = CMTimeMake(1, (int32_t)fps);
            cfg.pixelFormat = pixfmt_to_cv_type(pixfmt);
            // Normalize Display P3 Retina capture into sRGB for all SDR captures so lossless
            // SettleRefine tiles and hardware video frames share identical sRGB/BT.709 colorimetry.
            if (pixfmt == UNBEZEL_PIXFMT_BGRA8 || pixfmt == UNBEZEL_PIXFMT_NV12) {
                cfg.colorSpaceName = kCGColorSpaceSRGB;
            }
            if (pixfmt == UNBEZEL_PIXFMT_NV12) {
                cfg.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
            }
            cfg.showsCursor = show_cursor != 0;
            cfg.scalesToFit = YES;
            cfg.queueDepth = (NSInteger)(queue_depth > 0 ? (queue_depth > 8 ? 8 : queue_depth) : 3);
            if (@available(macOS 13.0, *)) {
                if (capture_audio != 0) {
                    cfg.capturesAudio = YES;
                    cfg.sampleRate = 48000;
                    cfg.channelCount = 2;
                    cfg.excludesCurrentProcessAudio = YES;
                }
            }

            UnbezelSckRingState *ring_state =
                [[UnbezelSckRingState alloc] initWithCapacity:queue_depth > 0 ? queue_depth : 3];
            if (ring_state == nil) {
                write_err(err_buf, err_buf_len, "UnbezelSckRingState init failed");
                return UNBEZEL_VT_ERROR;
            }
            UnbezelSckStreamDelegate *delegate = [[UnbezelSckStreamDelegate alloc] init];
            delegate.state = ring_state;

            dispatch_queue_attr_t q_attr = dispatch_queue_attr_make_with_qos_class(
                DISPATCH_QUEUE_SERIAL,
                QOS_CLASS_USER_INTERACTIVE,
                0
            );
            dispatch_queue_t sample_queue =
                dispatch_queue_create("com.unbezel.stream.sck.samples", q_attr);

            SCStream *stream =
                [[SCStream alloc] initWithFilter:filter configuration:cfg delegate:delegate];
            if (stream == nil) {
                write_err(err_buf, err_buf_len, "SCStream initWithFilter failed");
                return UNBEZEL_VT_ERROR;
            }

            NSError *add_err = nil;
            BOOL added = [stream addStreamOutput:delegate
                                            type:SCStreamOutputTypeScreen
                              sampleHandlerQueue:sample_queue
                                           error:&add_err];
            if (!added) {
                write_nserr(err_buf, err_buf_len, "SCStream addStreamOutput failed", add_err);
                return is_sck_permission_error(add_err)
                           ? UNBEZEL_VT_PERMISSION_DENIED
                           : UNBEZEL_VT_ERROR;
            }
            BOOL audio_added = NO;
            if (@available(macOS 13.0, *)) {
                if (capture_audio != 0) {
                    NSError *audio_err = nil;
                    audio_added = [stream addStreamOutput:delegate
                                                     type:SCStreamOutputTypeAudio
                                       sampleHandlerQueue:sample_queue
                                                    error:&audio_err];
                }
            }

            NSLock *start_lock = [[NSLock alloc] init];
            __block BOOL start_timed_out = NO;
            __block NSError *start_error = nil;
            dispatch_semaphore_t start_sem = dispatch_semaphore_create(0);

            [stream startCaptureWithCompletionHandler:^(NSError * _Nullable error) {
                [start_lock lock];
                if (!start_timed_out) {
                    start_error = error;
                }
                [start_lock unlock];
                dispatch_semaphore_signal(start_sem);
            }];

            dispatch_time_t start_deadline =
                dispatch_time(DISPATCH_TIME_NOW, UNBEZEL_SCK_CONTROL_TIMEOUT_SECS * NSEC_PER_SEC);
            if (dispatch_semaphore_wait(start_sem, start_deadline) != 0) {
                [start_lock lock];
                start_timed_out = YES;
                [start_lock unlock];
                [ring_state markStoppedAndDrain];
                [stream stopCaptureWithCompletionHandler:^(NSError * _Nullable ignored) {
                    (void)ignored;
                }];
                write_err(err_buf, err_buf_len, "SCStream startCapture timed out");
                return UNBEZEL_VT_TIMEOUT;
            }

            if (start_error != nil) {
                [ring_state markStoppedAndDrain];
                write_nserr(err_buf, err_buf_len, "SCStream startCapture failed", start_error);
                return is_sck_permission_error(start_error)
                           ? UNBEZEL_VT_PERMISSION_DENIED
                           : UNBEZEL_VT_ERROR;
            }

            UnbezelSckCaptureHandle *handle = [[UnbezelSckCaptureHandle alloc] init];
            handle.streamLock = [[NSLock alloc] init];
            handle.stopped = NO;
            handle.stream = stream;
            handle.delegate = delegate;
            handle.state = ring_state;
            handle.sampleQueue = sample_queue;
            handle.displayID = target.displayID;
            handle.audioOutputAdded = audio_added;

            __weak UnbezelSckCaptureHandle *weak_handle = handle;
            handle.curtainObserver = [[NSNotificationCenter defaultCenter]
                addObserverForName:@"UnbezelPrivacyCurtainDidChange"
                            object:nil
                             queue:nil
                        usingBlock:^(NSNotification * _Nonnull note) {
                            (void)note;
                            UnbezelSckCaptureHandle *strong_handle = weak_handle;
                            if (strong_handle == nil) {
                                return;
                            }
                            [strong_handle.streamLock lock];
                            BOOL is_stopped =
                                strong_handle.stopped || strong_handle.stream == nil;
                            CGDirectDisplayID target_did = strong_handle.displayID;
                            [strong_handle.streamLock unlock];
                            if (is_stopped) {
                                return;
                            }
                            [SCShareableContent
                                getShareableContentExcludingDesktopWindows:NO
                                                       onScreenWindowsOnly:YES
                                                         completionHandler:^(
                                                             SCShareableContent * _Nullable latest,
                                                             NSError * _Nullable err
                                                         ) {
                                                             (void)err;
                                                             UnbezelSckCaptureHandle *h2 = weak_handle;
                                                             if (h2 == nil || latest == nil) {
                                                                 return;
                                                             }
                                                             [h2.streamLock lock];
                                                             BOOL stopped_before =
                                                                 h2.stopped || h2.stream == nil;
                                                             [h2.streamLock unlock];
                                                             if (stopped_before) {
                                                                 return;
                                                             }
                                                             SCDisplay *disp = nil;
                                                             for (SCDisplay *d in latest.displays) {
                                                                 if (d.displayID == target_did) {
                                                                     disp = d;
                                                                     break;
                                                                 }
                                                             }
                                                             if (disp == nil) {
                                                                 disp = latest.displays.firstObject;
                                                             }
                                                             if (disp == nil) {
                                                                 return;
                                                             }
                                                             NSArray<SCWindow *> *excl =
                                                                 unbezel_sck_curtain_windows(latest);
                                                             SCContentFilter *updated =
                                                                 [[SCContentFilter alloc]
                                                                     initWithDisplay:disp
                                                                    excludingWindows:excl];
                                                             if (updated != nil) {
                                                                 [h2.streamLock lock];
                                                                 SCStream *active_stream =
                                                                     h2.stopped ? nil : h2.stream;
                                                                 [h2.streamLock unlock];
                                                                 if (active_stream != nil) {
                                                                     [active_stream
                                                                         updateContentFilter:updated
                                                                           completionHandler:^(NSError * _Nullable update_err) {
                                                                               (void)update_err;
                                                                           }];
                                                                 }
                                                             }
                                                         }];
                        }];

            *out_handle = (void *)CFBridgingRetain(handle);
            return UNBEZEL_VT_OK;
        }

        write_err(err_buf, err_buf_len, "ScreenCaptureKit requires macOS 12.3+");
        return UNBEZEL_VT_UNAVAILABLE;
        } @catch (NSException *ex) {
            write_nsexception(err_buf, err_buf_len, "SCStream start threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

int32_t unbezel_sck_stream_next_frame(
    void *raw_handle,
    uint32_t timeout_ms,
    UnbezelSckFrameOut *out_frame,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_frame != NULL) {
        memset(out_frame, 0, sizeof(*out_frame));
    }
    if (raw_handle == NULL || out_frame == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to sck_stream_next_frame");
        return UNBEZEL_VT_INVALID_ARG;
    }

    @autoreleasepool {
        UnbezelSckRingState *locked_state = nil;
        @try {
        if (@available(macOS 12.3, *)) {
            UnbezelSckCaptureHandle *handle = (__bridge UnbezelSckCaptureHandle *)raw_handle;
            UnbezelSckRingState *st = handle.state;
            if (st == nil) {
                write_err(err_buf, err_buf_len, "SCStream state is missing");
                return UNBEZEL_VT_ERROR;
            }

            pthread_mutex_lock(&st->_lock);
            locked_state = st;
            uint64_t deadline_ns = monotonic_now_ns() + ((uint64_t)timeout_ms * 1000000ULL);
            while (st->_count == 0 && !st->_stopped && !st->_errored) {
                uint64_t now_ns = monotonic_now_ns();
                if (now_ns >= deadline_ns) {
                    break;
                }
                uint64_t rem_ns = deadline_ns - now_ns;
                struct timespec rel;
                rel.tv_sec = (time_t)(rem_ns / 1000000000ULL);
                rel.tv_nsec = (long)(rem_ns % 1000000000ULL);
                int wait_rc = pthread_cond_timedwait_relative_np(&st->_cond, &st->_lock, &rel);
                if (wait_rc == ETIMEDOUT) {
                    break;
                }
            }

            if (st->_count > 0) {
                // Latest-wins drain: skip any stale queued frames while folding their dirty rects
                // into the freshest compositor surface so capture never adds 1-2 frames of lag.
                while (st->_count > 1) {
                    UnbezelSckSlot *stale = &st->_slots[st->_head];
                    uint32_t next_head = (st->_head + 1) % st->_capacity;
                    UnbezelSckSlot *newer = &st->_slots[next_head];
                    sck_merge_dirty_rects(
                        newer->dirty_rects,
                        &newer->dirty_count,
                        stale->dirty_rects,
                        stale->dirty_count
                    );
                    if (stale->pixel_buffer != NULL) {
                        CVPixelBufferRelease(stale->pixel_buffer);
                        stale->pixel_buffer = NULL;
                    }
                    stale->dirty_count = 0;
                    st->_head = next_head;
                    st->_count--;
                }
                UnbezelSckSlot *slot = &st->_slots[st->_head];
                out_frame->pixel_buffer = slot->pixel_buffer; // Transfers +1 retain to caller.
                out_frame->capture_ts_us = slot->capture_ts_us;
                out_frame->width = slot->width;
                out_frame->height = slot->height;
                out_frame->dirty_rect_count = slot->dirty_count;
                if (slot->dirty_count > 0) {
                    memcpy(
                        out_frame->dirty_rects,
                        slot->dirty_rects,
                        sizeof(UnbezelVtRect) * slot->dirty_count
                    );
                }
                slot->pixel_buffer = NULL;
                slot->dirty_count = 0;
                st->_head = (st->_head + 1) % st->_capacity;
                st->_count--;
                locked_state = nil;
                pthread_mutex_unlock(&st->_lock);
                return UNBEZEL_VT_OK;
            }

            if (st->_errored) {
                int32_t code = st->_error_code;
                write_err(err_buf, err_buf_len, st->_error_msg);
                locked_state = nil;
                pthread_mutex_unlock(&st->_lock);
                return code;
            }

            if (st->_stopped) {
                locked_state = nil;
                pthread_mutex_unlock(&st->_lock);
                write_err(err_buf, err_buf_len, "SCStream is stopped");
                return UNBEZEL_VT_ERROR;
            }

            locked_state = nil;
            pthread_mutex_unlock(&st->_lock);
            write_err(err_buf, err_buf_len, "timed out waiting for next SCStream frame");
            return UNBEZEL_VT_TIMEOUT;
        }

        write_err(err_buf, err_buf_len, "ScreenCaptureKit requires macOS 12.3+");
        return UNBEZEL_VT_UNAVAILABLE;
        } @catch (NSException *ex) {
            if (locked_state != nil) {
                pthread_mutex_unlock(&locked_state->_lock);
            }
            write_nsexception(err_buf, err_buf_len, "SCStream next_frame threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

size_t unbezel_sck_stream_drain_audio(
    void *raw_handle,
    int16_t *out_pcm,
    size_t max_samples
) {
    if (raw_handle == NULL || out_pcm == NULL || max_samples == 0) {
        return 0;
    }
    @autoreleasepool {
        UnbezelSckRingState *locked_state = nil;
        @try {
            if (@available(macOS 12.3, *)) {
                UnbezelSckCaptureHandle *handle = (__bridge UnbezelSckCaptureHandle *)raw_handle;
                UnbezelSckRingState *st = handle.state;
                if (st == nil) {
                    return 0;
                }
                pthread_mutex_lock(&st->_lock);
                locked_state = st;
                size_t avail = st->_audio_count;
                size_t count = avail < max_samples ? avail : max_samples;
                /* Keep stereo frame alignment (even sample count). */
                count &= ~(size_t)1;
                for (size_t i = 0; i < count; i++) {
                    out_pcm[i] = st->_audio_ring[(st->_audio_head + i) % UNBEZEL_SCK_AUDIO_RING_CAP];
                }
                st->_audio_head = (st->_audio_head + count) % UNBEZEL_SCK_AUDIO_RING_CAP;
                st->_audio_count -= count;
                locked_state = nil;
                pthread_mutex_unlock(&st->_lock);
                return count;
            }
            return 0;
        } @catch (NSException *ex) {
            (void)ex;
            if (locked_state != nil) {
                pthread_mutex_unlock(&locked_state->_lock);
            }
            return 0;
        }
    }
}

void unbezel_sck_stream_stop_and_destroy(void *raw_handle) {
    if (raw_handle == NULL) {
        return;
    }

    @autoreleasepool {
        @try {
        if (@available(macOS 12.3, *)) {
            UnbezelSckCaptureHandle *handle =
                (UnbezelSckCaptureHandle *)CFBridgingRelease(raw_handle);
            if (handle == nil) {
                return;
            }
            [handle.streamLock lock];
            handle.stopped = YES;
            SCStream *stream = handle.stream;
            handle.stream = nil;
            id obs = handle.curtainObserver;
            handle.curtainObserver = nil;
            [handle.streamLock unlock];

            if (obs != nil) {
                [[NSNotificationCenter defaultCenter] removeObserver:obs];
            }
            if (handle.state != nil) {
                [handle.state markStoppedAndDrain];
            }
            if (stream != nil) {
                dispatch_semaphore_t stop_sem = dispatch_semaphore_create(0);
                [stream stopCaptureWithCompletionHandler:^(NSError * _Nullable ignored) {
                    (void)ignored;
                    dispatch_semaphore_signal(stop_sem);
                }];
                dispatch_time_t deadline = dispatch_time(
                    DISPATCH_TIME_NOW,
                    UNBEZEL_SCK_CONTROL_TIMEOUT_SECS * NSEC_PER_SEC
                );
                (void)dispatch_semaphore_wait(stop_sem, deadline);

                if (handle.delegate != nil) {
                    NSError *rem_err = nil;
                    (void)[stream removeStreamOutput:handle.delegate
                                                type:SCStreamOutputTypeScreen
                                               error:&rem_err];
                    if (@available(macOS 13.0, *)) {
                        if (handle.audioOutputAdded) {
                            (void)[stream removeStreamOutput:handle.delegate
                                                        type:SCStreamOutputTypeAudio
                                                       error:&rem_err];
                        }
                    }
                }
            }
            // Drain any in-flight sample callback on our serial queue before returning.
            if (handle.sampleQueue != nil) {
                dispatch_sync(handle.sampleQueue, ^{});
            }
            if (handle.state != nil) {
                [handle.state markStoppedAndDrain];
            }
            handle.delegate = nil;
            handle.state = nil;
            handle.sampleQueue = nil;
        }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

/* =========================================================================
 * 5. Zero-Copy Metal IOSurface -> CVMetalTextureCache -> MTLTexture Presenter
 * ========================================================================= */

#define UNBEZEL_METAL_OUT_RING_SIZE 6

typedef struct UnbezelMetalPresenter {
    void *mtl_device_retained;
    void *mtl_queue_retained;
    void *mtl_compose_pso_retained;
    void *mtl_output_tex_retained;
    uint32_t output_tex_w;
    uint32_t output_tex_h;
    IOSurfaceRef out_ring_iosurf[UNBEZEL_METAL_OUT_RING_SIZE];
    uint64_t out_ring_gen;
    uint32_t out_ring_w;
    uint32_t out_ring_h;
    uint32_t out_ring_next;
    void *mtl_lossless_tex_retained;
    uint32_t lossless_tex_w;
    uint32_t lossless_tex_h;
    void *mtl_mask_tex_retained;
    uint32_t mask_tex_w;
    uint32_t mask_tex_h;
    void *mtl_dummy_rgba_retained;
    void *mtl_dummy_r8u_retained;
    CVMetalTextureCacheRef texture_cache;
    CVMetalTextureRef active_planes[2];
    uint8_t active_plane_count;
    char device_name[128];
    pthread_mutex_t lock;
} UnbezelMetalPresenter;

typedef struct UnbezelCasUniforms {
    uint32_t width;
    uint32_t height;
    uint32_t tile_size;
    uint32_t mask_cols;
    uint32_t mask_rows;
    uint32_t mode;      // 0=BGRA8, 1=NV12, 2=P010, 3=YUV444-8, 4=YUV444-10
    uint32_t has_mask;  // 0=pure video, 1=R8UI hybrid mask + lossless overlay
    uint32_t _pad0;
    float cas_sharpness;
    float y_off;
    float c_y;
    float c_rv;
    float c_gu;
    float c_gv;
    float c_bu;
    float inv_scale;
} UnbezelCasUniforms;

static NSString *const kUnbezelHybridCasMslSource =
@"#include <metal_stdlib>\n"
"using namespace metal;\n"
"\n"
"struct Uniforms {\n"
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
"static inline float3 sample_video_rgb(\n"
"    uint2 pos,\n"
"    texture2d<float, access::read> plane0,\n"
"    texture2d<float, access::sample> plane1,\n"
"    constant Uniforms &u\n"
") {\n"
"    uint2 p = uint2(min(pos.x, u.width - 1u), min(pos.y, u.height - 1u));\n"
"    if (u.mode == 0u) {\n"
"        return plane0.read(p).rgb;\n"
"    }\n"
"    float y_raw = plane0.read(p).r;\n"
"    float2 uv_raw;\n"
"    if (u.mode == 1u || u.mode == 2u) {\n"
"        // Hardware bilinear 4:2:0 chroma upsampling eliminates 2x2 color staircase artifacts\n"
"        // on colored desktop text and icons.\n"
"        constexpr sampler uv_linear(coord::normalized, filter::linear, address::clamp_to_edge);\n"
"        float2 uv_coord = (float2(p) + 0.5f) / float2(float(u.width), float(u.height));\n"
"        uv_raw = plane1.sample(uv_linear, uv_coord).rg;\n"
"    } else {\n"
"        // Exact 1:1 chroma fetch for full-resolution 4:4:4 planes.\n"
"        constexpr sampler uv_point(coord::pixel, filter::nearest, address::clamp_to_edge);\n"
"        float2 cpos = float2(\n"
"            float(min(p.x, plane1.get_width() - 1u)) + 0.5f,\n"
"            float(min(p.y, plane1.get_height() - 1u)) + 0.5f\n"
"        );\n"
"        uv_raw = plane1.sample(uv_point, cpos).rg;\n"
"    }\n"
"    float yv;\n"
"    float uu;\n"
"    float vv;\n"
"    if (u.mode == 2u || u.mode == 4u) {\n"
"        // P010 / 10-bit bi-planar: 10-bit code placed in upper bits of R16Unorm.\n"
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
"kernel void unbezel_hybrid_cas_compose(\n"
"    texture2d<float, access::read> plane0 [[texture(0)]],\n"
"    texture2d<float, access::sample> plane1 [[texture(1)]],\n"
"    texture2d<float, access::read> lossless_tex [[texture(2)]],\n"
"    texture2d<uint, access::read> mask_tex [[texture(3)]],\n"
"    texture2d<float, access::write> out_tex [[texture(4)]],\n"
"    constant Uniforms &u [[buffer(0)]],\n"
"    uint2 gid [[thread_position_in_grid]]\n"
") {\n"
"    if (gid.x >= u.width || gid.y >= u.height) {\n"
"        return;\n"
"    }\n"
"    if (u.has_mask != 0u) {\n"
"        uint tx = min(gid.x / u.tile_size, u.mask_cols - 1u);\n"
"        uint ty = min(gid.y / u.tile_size, u.mask_rows - 1u);\n"
"        uint m = mask_tex.read(uint2(tx, ty)).r;\n"
"        if (m == 0u) {\n"
"            out_tex.write(lossless_tex.read(gid), gid);\n"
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
"}\n";

static void metal_presenter_release_active_locked(UnbezelMetalPresenter *p) {
    for (size_t i = 0; i < 2; i++) {
        if (p->active_planes[i] != NULL) {
            CFRelease(p->active_planes[i]);
            p->active_planes[i] = NULL;
        }
    }
    p->active_plane_count = 0;
}

static void metal_presenter_release_out_ring_locked(UnbezelMetalPresenter *p) {
    for (size_t i = 0; i < UNBEZEL_METAL_OUT_RING_SIZE; i++) {
        if (p->out_ring_iosurf[i] != NULL) {
            CFRelease(p->out_ring_iosurf[i]);
            p->out_ring_iosurf[i] = NULL;
        }
    }
    p->out_ring_w = 0;
    p->out_ring_h = 0;
    p->out_ring_next = 0;
}

static bool metal_presenter_ensure_out_ring_locked(
    UnbezelMetalPresenter *p,
    uint32_t w,
    uint32_t h
) {
    if (p->out_ring_w == w && p->out_ring_h == h && p->out_ring_iosurf[0] != NULL) {
        return true;
    }
    metal_presenter_release_out_ring_locked(p);

    // Align bytesPerRow to 64 bytes for optimal Metal / Apple Silicon IOSurface DMA.
    size_t bytes_per_row = (((size_t)w * 4u) + 63u) & ~(size_t)63u;
    size_t alloc_size = bytes_per_row * (size_t)h;
    NSDictionary *io_props = @{
        (NSString *)kIOSurfaceWidth : @(w),
        (NSString *)kIOSurfaceHeight : @(h),
        (NSString *)kIOSurfaceBytesPerElement : @4,
        (NSString *)kIOSurfaceBytesPerRow : @(bytes_per_row),
        (NSString *)kIOSurfaceAllocSize : @(alloc_size),
        (NSString *)kIOSurfacePixelFormat : @(kCVPixelFormatType_32BGRA),
    };

    for (size_t i = 0; i < UNBEZEL_METAL_OUT_RING_SIZE; i++) {
        IOSurfaceRef io_surf = IOSurfaceCreate((__bridge CFDictionaryRef)io_props);
        if (io_surf == NULL) {
            metal_presenter_release_out_ring_locked(p);
            return false;
        }
        IOSurfaceSetValue(io_surf, kIOSurfaceColorSpace, kCGColorSpaceSRGB);
        // Ring holds bare `IOSurfaceRef`s (useCount == 0 when idle) — NOT long-lived
        // `CVPixelBuffer` or `CVMetalTextureRef` wrappers that permanently increment useCount.
        // Per-frame `CVPixelBufferCreateWithIOSurface` increments useCount strictly for the
        // returned `MacSurface`'s lifetime, so `IOSurfaceIsInUse()` accurately detects BOTH
        // live Rust consumers and cross-process WindowServer / CoreAnimation scanout.
        p->out_ring_iosurf[i] = io_surf;
    }
    p->out_ring_w = w;
    p->out_ring_h = h;
    p->out_ring_next = 0;
    p->out_ring_gen += 1ULL;
    return true;
}

static int32_t metal_presenter_acquire_out_slot_locked(
    UnbezelMetalPresenter *p,
    uint32_t busy_mask
) {
    const uint32_t full_mask = (1u << UNBEZEL_METAL_OUT_RING_SIZE) - 1u;
    const bool has_unleased_slot = (busy_mask & full_mask) != full_mask;
    // Fast path: pick the first slot that is neither Rust-leased nor externally scanned out.
    // If all unleased slots are transiently `IOSurfaceIsInUse` (e.g. WindowServer mid-scanout),
    // wait up to a strict 3 ms monotonic wall-clock deadline before returning unavailable so we
    // avoid unnecessary GPU->CPU fallback flicker without overrunning under scheduler contention.
    // When all slots are Rust-leased, fail immediately without sleeping.
    const uint64_t deadline_ns = has_unleased_slot ? (monotonic_now_ns() + 3000000ULL) : 0ULL;
    for (;;) {
        for (size_t step = 0; step < UNBEZEL_METAL_OUT_RING_SIZE; step++) {
            size_t idx = (p->out_ring_next + step) % UNBEZEL_METAL_OUT_RING_SIZE;
            if ((busy_mask & (1u << idx)) != 0u) {
                continue;
            }
            IOSurfaceRef surf = p->out_ring_iosurf[idx];
            // System-wide cross-process WindowServer scanout check + explicit Rust lease mask.
            if (surf != NULL && !IOSurfaceIsInUse(surf)) {
                p->out_ring_next = (uint32_t)((idx + 1) % UNBEZEL_METAL_OUT_RING_SIZE);
                return (int32_t)idx;
            }
        }
        if (!has_unleased_slot) {
            break;
        }
        uint64_t now_ns = monotonic_now_ns();
        if (now_ns >= deadline_ns) {
            break;
        }
        uint64_t remaining_us = (deadline_ns - now_ns + 999ULL) / 1000ULL;
        useconds_t sleep_us = (useconds_t)((remaining_us < 200ULL) ? remaining_us : 200ULL);
        if (sleep_us > 0) {
            usleep(sleep_us);
        }
    }
    return -1;
}

static id<MTLTexture> metal_ensure_shared_texture(
    id<MTLDevice> device,
    void **slot_retained,
    uint32_t *slot_w,
    uint32_t *slot_h,
    uint32_t w,
    uint32_t h,
    MTLPixelFormat fmt,
    MTLTextureUsage usage
) {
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
    if (tex == nil) {
        return nil;
    }
    *slot_retained = (void *)CFBridgingRetain(tex);
    *slot_w = w;
    *slot_h = h;
    return tex;
}

int32_t unbezel_metal_presenter_create(
    UnbezelMetalPresenter **out_presenter,
    char *device_name_buf,
    size_t device_name_buf_len,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_presenter != NULL) {
        *out_presenter = NULL;
    }
    if (device_name_buf != NULL && device_name_buf_len > 0) {
        device_name_buf[0] = '\0';
    }
    if (out_presenter == NULL) {
        write_err(err_buf, err_buf_len, "invalid null out_presenter");
        return UNBEZEL_VT_INVALID_ARG;
    }

    @autoreleasepool {
        @try {
        id<MTLDevice> device = MTLCreateSystemDefaultDevice();
        if (device == nil) {
            write_err(err_buf, err_buf_len, "MTLCreateSystemDefaultDevice returned nil");
            return UNBEZEL_VT_UNAVAILABLE;
        }

        id<MTLCommandQueue> queue = [device newCommandQueue];
        if (queue == nil) {
            write_err(err_buf, err_buf_len, "MTLDevice newCommandQueue returned nil");
            return UNBEZEL_VT_ERROR;
        }

        NSError *shader_err = nil;
        id<MTLLibrary> lib = [device newLibraryWithSource:kUnbezelHybridCasMslSource
                                                  options:nil
                                                    error:&shader_err];
        if (lib == nil) {
            const char *msg = shader_err ? shader_err.localizedDescription.UTF8String : "MSL compile failed";
            write_err(err_buf, err_buf_len, msg);
            return UNBEZEL_VT_ERROR;
        }
        id<MTLFunction> fn = [lib newFunctionWithName:@"unbezel_hybrid_cas_compose"];
        if (fn == nil) {
            write_err(err_buf, err_buf_len, "MSL function unbezel_hybrid_cas_compose not found");
            return UNBEZEL_VT_ERROR;
        }
        id<MTLComputePipelineState> pso = [device newComputePipelineStateWithFunction:fn error:&shader_err];
        if (pso == nil) {
            const char *msg = shader_err ? shader_err.localizedDescription.UTF8String : "PSO creation failed";
            write_err(err_buf, err_buf_len, msg);
            return UNBEZEL_VT_ERROR;
        }

        MTLTextureDescriptor *d_rgba = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatRGBA8Unorm
                                                                                          width:1
                                                                                         height:1
                                                                                      mipmapped:NO];
        d_rgba.storageMode = MTLStorageModeShared;
        d_rgba.usage = MTLTextureUsageShaderRead;
        id<MTLTexture> dummy_rgba = [device newTextureWithDescriptor:d_rgba];

        MTLTextureDescriptor *d_r8u = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:MTLPixelFormatR8Uint
                                                                                         width:1
                                                                                        height:1
                                                                                     mipmapped:NO];
        d_r8u.storageMode = MTLStorageModeShared;
        d_r8u.usage = MTLTextureUsageShaderRead;
        id<MTLTexture> dummy_r8u = [device newTextureWithDescriptor:d_r8u];
        if (dummy_rgba == nil || dummy_r8u == nil) {
            write_err(err_buf, err_buf_len, "failed to create dummy Metal placeholder textures");
            return UNBEZEL_VT_ERROR;
        }

        CVMetalTextureCacheRef cache = NULL;
        CVReturn ret = CVMetalTextureCacheCreate(
            kCFAllocatorDefault,
            NULL,
            device,
            NULL,
            &cache
        );
        if (ret != kCVReturnSuccess || cache == NULL) {
            write_osstatus_err(err_buf, err_buf_len, "CVMetalTextureCacheCreate failed", (OSStatus)ret);
            return UNBEZEL_VT_ERROR;
        }

        UnbezelMetalPresenter *p =
            (UnbezelMetalPresenter *)calloc(1, sizeof(UnbezelMetalPresenter));
        if (p == NULL) {
            CFRelease(cache);
            write_err(err_buf, err_buf_len, "calloc failed for UnbezelMetalPresenter");
            return UNBEZEL_VT_ERROR;
        }

        if (pthread_mutex_init(&p->lock, NULL) != 0) {
            CFRelease(cache);
            free(p);
            write_err(err_buf, err_buf_len, "pthread_mutex_init failed for Metal presenter");
            return UNBEZEL_VT_ERROR;
        }

        p->mtl_device_retained = (void *)CFBridgingRetain(device);
        p->mtl_queue_retained = (void *)CFBridgingRetain(queue);
        p->mtl_compose_pso_retained = (void *)CFBridgingRetain(pso);
        p->mtl_dummy_rgba_retained = (void *)CFBridgingRetain(dummy_rgba);
        p->mtl_dummy_r8u_retained = (void *)CFBridgingRetain(dummy_r8u);
        p->texture_cache = cache;
        const char *name = device.name ? device.name.UTF8String : "Apple Metal GPU";
        snprintf(p->device_name, sizeof(p->device_name), "%s", name);
        if (device_name_buf != NULL && device_name_buf_len > 0) {
            snprintf(device_name_buf, device_name_buf_len, "%s", p->device_name);
        }

        *out_presenter = p;
        return UNBEZEL_VT_OK;
        } @catch (NSException *ex) {
            write_nsexception(err_buf, err_buf_len, "Metal presenter create threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

static int32_t metal_presenter_compose_impl(
    UnbezelMetalPresenter *p,
    CVPixelBufferRef pb,
    const uint8_t *lossless_rgba,
    size_t lossless_rgba_len,
    const uint8_t *tile_mask_r8,
    uint32_t mask_cols,
    uint32_t mask_rows,
    uint32_t tile_size,
    float cas_sharpness,
    uint8_t *dst_rgba,
    size_t dst_rgba_len,
    uint64_t expected_ring_gen,
    uint32_t busy_mask,
    CVPixelBufferRef *out_surface_pb,
    uint64_t *out_ring_gen,
    uint32_t *out_slot_index,
    UnbezelMetalComposeOut *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_info != NULL) {
        memset(out_info, 0, sizeof(*out_info));
    }
    if (out_surface_pb != NULL) {
        *out_surface_pb = NULL;
    }
    if (out_ring_gen != NULL) {
        *out_ring_gen = 0;
    }
    if (out_slot_index != NULL) {
        *out_slot_index = 0;
    }
    if (p == NULL || p->texture_cache == NULL || pb == NULL || out_info == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to metal_presenter_compose_hybrid_cas");
        return UNBEZEL_VT_INVALID_ARG;
    }

    uint64_t total_t0_ns = monotonic_now_ns();

    IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
    if (surf == NULL) {
        write_err(err_buf, err_buf_len, "CVPixelBuffer has no backing IOSurface for Metal compose");
        return UNBEZEL_VT_UNAVAILABLE;
    }

    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) {
        write_err(err_buf, err_buf_len, "invalid CVPixelBuffer dimensions for Metal compose");
        return UNBEZEL_VT_ERROR;
    }
    size_t expected_rgba = w * h * 4;
    bool use_mask = (lossless_rgba != NULL && tile_mask_r8 != NULL &&
                     mask_cols > 0 && mask_rows > 0 && tile_size > 0);
    if (use_mask && lossless_rgba_len < expected_rgba) {
        write_err(err_buf, err_buf_len, "lossless_rgba buffer smaller than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }
    if (dst_rgba != NULL && dst_rgba_len < expected_rgba) {
        write_err(err_buf, err_buf_len, "dst_rgba buffer smaller than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }

    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    uint8_t plane_count = 0;
    uint32_t shader_mode = 0;
    bool full_range = false;
    MTLPixelFormat mtl_fmt[2] = { MTLPixelFormatInvalid, MTLPixelFormatInvalid };
    size_t plane_w[2] = { 0, 0 };
    size_t plane_h[2] = { 0, 0 };

    if (fmt == kCVPixelFormatType_32BGRA) {
        plane_count = 1;
        shader_mode = 0;
        mtl_fmt[0] = MTLPixelFormatBGRA8Unorm;
        plane_w[0] = w;
        plane_h[0] = h;
    } else if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "NV12 buffer has fewer than 2 planes");
            return UNBEZEL_VT_ERROR;
        }
        plane_count = 2;
        shader_mode = 1;
        full_range = (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR8Unorm;
        plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0);
        plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0);
        mtl_fmt[1] = MTLPixelFormatRG8Unorm;
        plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1);
        plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1);
    } else if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "P010 buffer has fewer than 2 planes");
            return UNBEZEL_VT_ERROR;
        }
        plane_count = 2;
        shader_mode = 2;
        full_range = (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR16Unorm;
        plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0);
        plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0);
        mtl_fmt[1] = MTLPixelFormatRG16Unorm;
        plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1);
        plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1);
    } else if (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "YUV444-8 buffer has fewer than 2 planes");
            return UNBEZEL_VT_ERROR;
        }
        plane_count = 2;
        shader_mode = 3;
        full_range = (fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR8Unorm;
        plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0);
        plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0);
        mtl_fmt[1] = MTLPixelFormatRG8Unorm;
        plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1);
        plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1);
    } else if (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "YUV444-10 buffer has fewer than 2 planes");
            return UNBEZEL_VT_ERROR;
        }
        plane_count = 2;
        shader_mode = 4;
        full_range = (fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange);
        mtl_fmt[0] = MTLPixelFormatR16Unorm;
        plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0);
        plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0);
        mtl_fmt[1] = MTLPixelFormatRG16Unorm;
        plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1);
        plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1);
    } else {
        write_err(err_buf, err_buf_len, "unsupported CVPixelBuffer format for Metal compose");
        return UNBEZEL_VT_UNAVAILABLE;
    }

    int32_t c_y = 0, c_rv = 0, c_gu = 0, c_gv = 0, c_bu = 0;
    if (shader_mode != 0) {
        UnbezelYuvMatrix matrix = detect_yuv_matrix(pb);
        yuv_q10_coeffs(matrix, full_range, &c_y, &c_rv, &c_gu, &c_gv, &c_bu);
    }

    @autoreleasepool {
        BOOL mutex_locked = NO;
        CVMetalTextureRef new_tex[2] = { NULL, NULL };
        @try {
        pthread_mutex_lock(&p->lock);
        mutex_locked = YES;

        id<MTLDevice> device = (__bridge id<MTLDevice>)p->mtl_device_retained;
        id<MTLCommandQueue> queue = (__bridge id<MTLCommandQueue>)p->mtl_queue_retained;
        id<MTLComputePipelineState> pso = (__bridge id<MTLComputePipelineState>)p->mtl_compose_pso_retained;
        id<MTLTexture> dummy_rgba = (__bridge id<MTLTexture>)p->mtl_dummy_rgba_retained;
        id<MTLTexture> dummy_r8u = (__bridge id<MTLTexture>)p->mtl_dummy_r8u_retained;

        uint64_t bind_t0_ns = monotonic_now_ns();
        CVReturn cv_ret = CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault,
            p->texture_cache,
            pb,
            NULL,
            mtl_fmt[0],
            plane_w[0],
            plane_h[0],
            0,
            &new_tex[0]
        );
        if (cv_ret != kCVReturnSuccess || new_tex[0] == NULL) {
            pthread_mutex_unlock(&p->lock);
            write_osstatus_err(err_buf, err_buf_len, "Metal compose plane 0 bind failed", (OSStatus)cv_ret);
            return UNBEZEL_VT_ERROR;
        }
        if (plane_count == 2) {
            cv_ret = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault,
                p->texture_cache,
                pb,
                NULL,
                mtl_fmt[1],
                plane_w[1],
                plane_h[1],
                1,
                &new_tex[1]
            );
            if (cv_ret != kCVReturnSuccess || new_tex[1] == NULL) {
                CFRelease(new_tex[0]);
                pthread_mutex_unlock(&p->lock);
                write_osstatus_err(err_buf, err_buf_len, "Metal compose plane 1 bind failed", (OSStatus)cv_ret);
                return UNBEZEL_VT_ERROR;
            }
        }

        id<MTLTexture> mtl0 = CVMetalTextureGetTexture(new_tex[0]);
        id<MTLTexture> mtl1 = (plane_count == 2) ? CVMetalTextureGetTexture(new_tex[1]) : dummy_rgba;
        uint32_t expected_surface_id = (uint32_t)IOSurfaceGetID(surf);
        IOSurfaceRef tex0_surf = mtl0.iosurface;
        BOOL is_zero_copy = (tex0_surf != NULL &&
                             (uint32_t)IOSurfaceGetID(tex0_surf) == expected_surface_id &&
                             mtl0.iosurfacePlane == 0);
        if (plane_count == 2) {
            IOSurfaceRef tex1_surf = mtl1.iosurface;
            is_zero_copy = is_zero_copy &&
                           (tex1_surf != NULL &&
                            (uint32_t)IOSurfaceGetID(tex1_surf) == expected_surface_id &&
                            mtl1.iosurfacePlane == 1);
        }
        uint64_t bind_t1_ns = monotonic_now_ns();

        id<MTLTexture> out_tex = nil;
        IOSurfaceRef selected_out_iosurf = NULL;
        int32_t selected_slot_idx = -1;
        uint64_t selected_ring_gen = 0;
        if (out_surface_pb != NULL) {
            if (!metal_presenter_ensure_out_ring_locked(p, (uint32_t)w, (uint32_t)h)) {
                CFRelease(new_tex[0]);
                if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "failed to allocate zero-copy BGRA8 IOSurface output ring");
                return UNBEZEL_VT_ERROR;
            }
            selected_ring_gen = p->out_ring_gen;
            uint32_t effective_busy_mask =
                (selected_ring_gen == expected_ring_gen) ? busy_mask : 0u;
            selected_slot_idx = metal_presenter_acquire_out_slot_locked(p, effective_busy_mask);
            if (selected_slot_idx < 0) {
                CFRelease(new_tex[0]);
                if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "all Metal output ring surfaces are currently leased or in use");
                return UNBEZEL_VT_UNAVAILABLE;
            }
            selected_out_iosurf = p->out_ring_iosurf[(size_t)selected_slot_idx];
            if (selected_out_iosurf != NULL) {
                MTLTextureDescriptor *out_desc = [MTLTextureDescriptor
                    texture2DDescriptorWithPixelFormat:MTLPixelFormatBGRA8Unorm
                                                 width:w
                                                height:h
                                             mipmapped:NO];
                out_desc.usage = MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead;
                if (device.hasUnifiedMemory) {
                    out_desc.storageMode = MTLStorageModeShared;
                }
                out_tex = [device newTextureWithDescriptor:out_desc
                                                 iosurface:selected_out_iosurf
                                                     plane:0];
            }
        } else {
            out_tex = metal_ensure_shared_texture(
                device,
                &p->mtl_output_tex_retained,
                &p->output_tex_w,
                &p->output_tex_h,
                (uint32_t)w,
                (uint32_t)h,
                MTLPixelFormatRGBA8Unorm,
                MTLTextureUsageShaderWrite | MTLTextureUsageShaderRead
            );
        }
        if (out_tex == nil) {
            CFRelease(new_tex[0]);
            if (new_tex[1] != NULL) CFRelease(new_tex[1]);
            pthread_mutex_unlock(&p->lock);
            write_err(err_buf, err_buf_len, "failed to allocate Metal compose output texture");
            return UNBEZEL_VT_ERROR;
        }

        id<MTLTexture> lossless_tex = dummy_rgba;
        id<MTLTexture> mask_tex = dummy_r8u;
        uint32_t sharp_tiles = 0;
        uint32_t video_tiles = 0;

        if (use_mask) {
            lossless_tex = metal_ensure_shared_texture(
                device,
                &p->mtl_lossless_tex_retained,
                &p->lossless_tex_w,
                &p->lossless_tex_h,
                (uint32_t)w,
                (uint32_t)h,
                MTLPixelFormatRGBA8Unorm,
                MTLTextureUsageShaderRead
            );
            mask_tex = metal_ensure_shared_texture(
                device,
                &p->mtl_mask_tex_retained,
                &p->mask_tex_w,
                &p->mask_tex_h,
                mask_cols,
                mask_rows,
                MTLPixelFormatR8Uint,
                MTLTextureUsageShaderRead
            );
            if (lossless_tex == nil || mask_tex == nil) {
                CFRelease(new_tex[0]);
                if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "failed to allocate Metal hybrid mask/lossless textures");
                return UNBEZEL_VT_ERROR;
            }
            [lossless_tex replaceRegion:MTLRegionMake2D(0, 0, w, h)
                            mipmapLevel:0
                              withBytes:lossless_rgba
                            bytesPerRow:w * 4];
            [mask_tex replaceRegion:MTLRegionMake2D(0, 0, mask_cols, mask_rows)
                        mipmapLevel:0
                          withBytes:tile_mask_r8
                        bytesPerRow:mask_cols];
            size_t total_mask = (size_t)mask_cols * (size_t)mask_rows;
            for (size_t i = 0; i < total_mask; i++) {
                if (tile_mask_r8[i] == 0) {
                    sharp_tiles++;
                } else {
                    video_tiles++;
                }
            }
        }

        UnbezelCasUniforms u;
        memset(&u, 0, sizeof(u));
        u.width = (uint32_t)w;
        u.height = (uint32_t)h;
        u.tile_size = use_mask ? tile_size : 64u;
        u.mask_cols = use_mask ? mask_cols : 1u;
        u.mask_rows = use_mask ? mask_rows : 1u;
        u.mode = shader_mode;
        u.has_mask = use_mask ? 1u : 0u;
        u.cas_sharpness = (cas_sharpness > 0.0f) ? cas_sharpness : 0.0f;
        if (shader_mode == 2 || shader_mode == 4) {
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

        uint64_t gpu_t0_ns = monotonic_now_ns();
        MTLCommandBufferStatus cmd_status = MTLCommandBufferStatusCompleted;
        @autoreleasepool {
            id<MTLCommandBuffer> cmd = [queue commandBuffer];
            id<MTLComputeCommandEncoder> enc = [cmd computeCommandEncoder];
            [enc setComputePipelineState:pso];
            [enc setTexture:mtl0 atIndex:0];
            [enc setTexture:mtl1 atIndex:1];
            [enc setTexture:lossless_tex atIndex:2];
            [enc setTexture:mask_tex atIndex:3];
            [enc setTexture:out_tex atIndex:4];
            [enc setBytes:&u length:sizeof(u) atIndex:0];
            MTLSize tg = MTLSizeMake(16, 16, 1);
            MTLSize groups = MTLSizeMake((w + 15) / 16, (h + 15) / 16, 1);
            [enc dispatchThreadgroups:groups threadsPerThreadgroup:tg];
            [enc endEncoding];
            [cmd commit];
            [cmd waitUntilCompleted];
            cmd_status = cmd.status;
        }
        uint64_t gpu_t1_ns = monotonic_now_ns();
        if (out_surface_pb != NULL) {
            // Drop transient Metal IOSurface texture immediately after GPU completion so
            // `IOSurfaceIsInUse()` accurately reflects external/WindowServer consumers only.
            out_tex = nil;
        }

        if (cmd_status == MTLCommandBufferStatusError) {
            CFRelease(new_tex[0]);
            if (new_tex[1] != NULL) CFRelease(new_tex[1]);
            mutex_locked = NO;
            pthread_mutex_unlock(&p->lock);
            write_err(err_buf, err_buf_len, "Metal hybrid CAS compute command buffer failed");
            return UNBEZEL_VT_ERROR;
        }

        uint64_t readback_us = 0;
        if (out_surface_pb != NULL && selected_out_iosurf != NULL) {
            NSDictionary *wrap_attrs = @{
                (NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
            };
            CVPixelBufferRef wrapped_pb = NULL;
            CVReturn wrap_ret = CVPixelBufferCreateWithIOSurface(
                kCFAllocatorDefault,
                selected_out_iosurf,
                (__bridge CFDictionaryRef)wrap_attrs,
                &wrapped_pb
            );
            if (wrap_ret != kCVReturnSuccess || wrapped_pb == NULL) {
                CFRelease(new_tex[0]);
                if (new_tex[1] != NULL) CFRelease(new_tex[1]);
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_osstatus_err(
                    err_buf,
                    err_buf_len,
                    "CVPixelBufferCreateWithIOSurface failed for Metal output",
                    (OSStatus)wrap_ret
                );
                return UNBEZEL_VT_ERROR;
            }
            *out_surface_pb = wrapped_pb;
            if (out_ring_gen != NULL) {
                *out_ring_gen = selected_ring_gen;
            }
            if (out_slot_index != NULL && selected_slot_idx >= 0) {
                *out_slot_index = (uint32_t)selected_slot_idx;
            }
        } else if (dst_rgba != NULL) {
            uint64_t rb_t0_ns = monotonic_now_ns();
            [out_tex getBytes:dst_rgba
                  bytesPerRow:w * 4
                   fromRegion:MTLRegionMake2D(0, 0, w, h)
                  mipmapLevel:0];
            uint64_t rb_t1_ns = monotonic_now_ns();
            readback_us = (rb_t1_ns >= rb_t0_ns) ? ((rb_t1_ns - rb_t0_ns) / 1000ULL) : 0;
        }

        metal_presenter_release_active_locked(p);
        p->active_planes[0] = new_tex[0];
        p->active_planes[1] = new_tex[1];
        new_tex[0] = NULL;
        new_tex[1] = NULL;
        p->active_plane_count = plane_count;
        CVMetalTextureCacheFlush(p->texture_cache, 0);

        uint64_t total_t1_ns = monotonic_now_ns();
        out_info->bind_latency_us = (bind_t1_ns >= bind_t0_ns) ? ((bind_t1_ns - bind_t0_ns) / 1000ULL) : 0;
        out_info->gpu_compose_us = (gpu_t1_ns >= gpu_t0_ns) ? ((gpu_t1_ns - gpu_t0_ns) / 1000ULL) : 0;
        out_info->readback_us = readback_us;
        out_info->total_us = (total_t1_ns >= total_t0_ns) ? ((total_t1_ns - total_t0_ns) / 1000ULL) : 0;
        out_info->width = (uint32_t)w;
        out_info->height = (uint32_t)h;
        if (selected_out_iosurf != NULL) {
            out_info->iosurface_id = (uint32_t)IOSurfaceGetID(selected_out_iosurf);
        } else {
            out_info->iosurface_id = expected_surface_id;
        }
        out_info->sharp_tiles = sharp_tiles;
        out_info->video_tiles = video_tiles;
        out_info->zero_copy = is_zero_copy ? 1 : 0;
        out_info->cas_applied = (u.cas_sharpness > 0.001f) ? 1 : 0;
        out_info->hybrid_mask_applied = use_mask ? 1 : 0;

        mutex_locked = NO;
        pthread_mutex_unlock(&p->lock);
        return UNBEZEL_VT_OK;
        } @catch (NSException *ex) {
            if (new_tex[0] != NULL) {
                CFRelease(new_tex[0]);
            }
            if (new_tex[1] != NULL) {
                CFRelease(new_tex[1]);
            }
            if (mutex_locked) {
                pthread_mutex_unlock(&p->lock);
            }
            write_nsexception(err_buf, err_buf_len, "Metal hybrid CAS compose threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

int32_t unbezel_metal_presenter_compose_hybrid_cas(
    UnbezelMetalPresenter *p,
    CVPixelBufferRef pb,
    const uint8_t *lossless_rgba,
    size_t lossless_rgba_len,
    const uint8_t *tile_mask_r8,
    uint32_t mask_cols,
    uint32_t mask_rows,
    uint32_t tile_size,
    float cas_sharpness,
    uint8_t *dst_rgba,
    size_t dst_rgba_len,
    UnbezelMetalComposeOut *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    return metal_presenter_compose_impl(
        p,
        pb,
        lossless_rgba,
        lossless_rgba_len,
        tile_mask_r8,
        mask_cols,
        mask_rows,
        tile_size,
        cas_sharpness,
        dst_rgba,
        dst_rgba_len,
        0ULL,
        0u,
        NULL,
        NULL,
        NULL,
        out_info,
        err_buf,
        err_buf_len
    );
}

int32_t unbezel_metal_presenter_compose_to_surface(
    UnbezelMetalPresenter *p,
    CVPixelBufferRef pb,
    const uint8_t *lossless_rgba,
    size_t lossless_rgba_len,
    const uint8_t *tile_mask_r8,
    uint32_t mask_cols,
    uint32_t mask_rows,
    uint32_t tile_size,
    float cas_sharpness,
    uint64_t expected_ring_gen,
    uint32_t busy_mask,
    CVPixelBufferRef *out_surface_pb,
    uint64_t *out_ring_gen,
    uint32_t *out_slot_index,
    UnbezelMetalComposeOut *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    @autoreleasepool {
        @try {
            if (out_surface_pb == NULL || out_ring_gen == NULL || out_slot_index == NULL) {
                write_err(err_buf, err_buf_len, "out_surface_pb, out_ring_gen, and out_slot_index must not be null");
                return UNBEZEL_VT_INVALID_ARG;
            }
            return metal_presenter_compose_impl(
                p,
                pb,
                lossless_rgba,
                lossless_rgba_len,
                tile_mask_r8,
                mask_cols,
                mask_rows,
                tile_size,
                cas_sharpness,
                NULL,
                0,
                expected_ring_gen,
                busy_mask,
                out_surface_pb,
                out_ring_gen,
                out_slot_index,
                out_info,
                err_buf,
                err_buf_len
            );
        } @catch (NSException *ex) {
            write_nsexception(err_buf, err_buf_len, "Metal compose_to_surface threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

int32_t unbezel_metal_presenter_upload_bgra_to_surface(
    UnbezelMetalPresenter *p,
    const uint8_t *bgra,
    size_t bgra_len,
    uint32_t width,
    uint32_t height,
    uint64_t expected_ring_gen,
    uint32_t busy_mask,
    CVPixelBufferRef *out_surface_pb,
    uint64_t *out_ring_gen,
    uint32_t *out_slot_index,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_surface_pb != NULL) {
        *out_surface_pb = NULL;
    }
    if (out_ring_gen != NULL) {
        *out_ring_gen = 0;
    }
    if (out_slot_index != NULL) {
        *out_slot_index = 0;
    }
    if (p == NULL || bgra == NULL || width == 0 || height == 0 ||
        out_surface_pb == NULL || out_ring_gen == NULL || out_slot_index == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to upload_bgra_to_surface");
        return UNBEZEL_VT_INVALID_ARG;
    }
    if ((size_t)width > SIZE_MAX / 4u || (size_t)height > (SIZE_MAX / 4u) / (size_t)width) {
        write_err(err_buf, err_buf_len, "BGRA dimensions overflow byte size");
        return UNBEZEL_VT_INVALID_ARG;
    }
    size_t src_bpr = (size_t)width * 4u;
    size_t expected_bytes = src_bpr * (size_t)height;
    if (bgra_len < expected_bytes) {
        write_err(err_buf, err_buf_len, "BGRA input buffer shorter than width*height*4");
        return UNBEZEL_VT_INVALID_ARG;
    }

    @autoreleasepool {
        BOOL mutex_locked = NO;
        IOSurfaceRef locked_surf = NULL;
        @try {
            pthread_mutex_lock(&p->lock);
            mutex_locked = YES;

            if (!metal_presenter_ensure_out_ring_locked(p, width, height)) {
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "failed to allocate BGRA8 IOSurface output ring");
                return UNBEZEL_VT_ERROR;
            }
            uint64_t selected_ring_gen = p->out_ring_gen;
            uint32_t effective_busy_mask =
                (selected_ring_gen == expected_ring_gen) ? busy_mask : 0u;
            int32_t selected_slot_idx =
                metal_presenter_acquire_out_slot_locked(p, effective_busy_mask);
            if (selected_slot_idx < 0) {
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "all Metal output ring surfaces are currently leased or in use");
                return UNBEZEL_VT_UNAVAILABLE;
            }
            IOSurfaceRef surf = p->out_ring_iosurf[(size_t)selected_slot_idx];
            if (surf == NULL) {
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "selected IOSurface ring slot is null");
                return UNBEZEL_VT_ERROR;
            }

            kern_return_t kr = IOSurfaceLock(surf, 0, NULL);
            if (kr != kIOReturnSuccess) {
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_osstatus_err(err_buf, err_buf_len, "IOSurfaceLock failed for BGRA upload", (OSStatus)kr);
                return UNBEZEL_VT_ERROR;
            }
            locked_surf = surf;
            uint8_t *base = (uint8_t *)IOSurfaceGetBaseAddress(surf);
            size_t dst_bpr = IOSurfaceGetBytesPerRow(surf);
            size_t surf_h = IOSurfaceGetHeight(surf);
            if (base == NULL || dst_bpr < src_bpr || surf_h < (size_t)height) {
                IOSurfaceUnlock(surf, 0, NULL);
                locked_surf = NULL;
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_err(err_buf, err_buf_len, "IOSurface layout mismatch during BGRA upload");
                return UNBEZEL_VT_ERROR;
            }
            // Copy packed BGRA8 rows directly into the unified-memory IOSurface while normalizing
            // alpha to 0xFF (Windows DXGI desktop frames can leave alpha=0 in DWM regions).
            for (uint32_t y = 0; y < height; y++) {
                const uint8_t *src_row = bgra + (size_t)y * src_bpr;
                uint8_t *dst_row = base + (size_t)y * dst_bpr;
                for (uint32_t x = 0; x < width; x++) {
                    size_t off = (size_t)x * 4u;
                    dst_row[off + 0] = src_row[off + 0];
                    dst_row[off + 1] = src_row[off + 1];
                    dst_row[off + 2] = src_row[off + 2];
                    dst_row[off + 3] = 0xFFu;
                }
            }
            IOSurfaceUnlock(surf, 0, NULL);
            locked_surf = NULL;

            NSDictionary *wrap_attrs = @{
                (NSString *)kCVPixelBufferMetalCompatibilityKey : @YES,
            };
            CVPixelBufferRef wrapped_pb = NULL;
            CVReturn wrap_ret = CVPixelBufferCreateWithIOSurface(
                kCFAllocatorDefault,
                surf,
                (__bridge CFDictionaryRef)wrap_attrs,
                &wrapped_pb
            );
            if (wrap_ret != kCVReturnSuccess || wrapped_pb == NULL) {
                mutex_locked = NO;
                pthread_mutex_unlock(&p->lock);
                write_osstatus_err(
                    err_buf,
                    err_buf_len,
                    "CVPixelBufferCreateWithIOSurface failed for BGRA upload",
                    (OSStatus)wrap_ret
                );
                return UNBEZEL_VT_ERROR;
            }
            *out_surface_pb = wrapped_pb;
            *out_ring_gen = selected_ring_gen;
            *out_slot_index = (uint32_t)selected_slot_idx;

            mutex_locked = NO;
            pthread_mutex_unlock(&p->lock);
            return UNBEZEL_VT_OK;
        } @catch (NSException *ex) {
            if (locked_surf != NULL) {
                IOSurfaceUnlock(locked_surf, 0, NULL);
            }
            if (mutex_locked) {
                pthread_mutex_unlock(&p->lock);
            }
            write_nsexception(err_buf, err_buf_len, "Metal upload_bgra_to_surface threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

uint8_t unbezel_iosurface_id_is_in_use(uint32_t surface_id) {
    if (surface_id == 0) {
        return 0;
    }
    IOSurfaceRef surf = IOSurfaceLookup(surface_id);
    if (surf == NULL) {
        return 0;
    }
    uint8_t in_use = IOSurfaceIsInUse(surf) ? 1 : 0;
    CFRelease(surf);
    return in_use;
}

void unbezel_iosurface_id_inc_use_count(uint32_t surface_id) {
    if (surface_id == 0) {
        return;
    }
    IOSurfaceRef surf = IOSurfaceLookup(surface_id);
    if (surf != NULL) {
        IOSurfaceIncrementUseCount(surf);
        CFRelease(surf);
    }
}

void unbezel_iosurface_id_dec_use_count(uint32_t surface_id) {
    if (surface_id == 0) {
        return;
    }
    IOSurfaceRef surf = IOSurfaceLookup(surface_id);
    if (surf != NULL) {
        IOSurfaceDecrementUseCount(surf);
        CFRelease(surf);
    }
}

int32_t unbezel_metal_presenter_present(
    UnbezelMetalPresenter *p,
    CVPixelBufferRef pb,
    UnbezelMetalPresentOut *out_info,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_info != NULL) {
        memset(out_info, 0, sizeof(*out_info));
    }
    if (p == NULL || p->texture_cache == NULL || pb == NULL || out_info == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to metal_presenter_present");
        return UNBEZEL_VT_INVALID_ARG;
    }

    IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
    if (surf == NULL) {
        write_err(
            err_buf,
            err_buf_len,
            "CVPixelBuffer has no backing IOSurface; cannot zero-copy bind to Metal"
        );
        return UNBEZEL_VT_UNAVAILABLE;
    }

    size_t w = CVPixelBufferGetWidth(pb);
    size_t h = CVPixelBufferGetHeight(pb);
    if (w == 0 || h == 0 || w > UINT32_MAX || h > UINT32_MAX) {
        write_err(err_buf, err_buf_len, "invalid CVPixelBuffer dimensions for Metal presentation");
        return UNBEZEL_VT_ERROR;
    }

    OSType fmt = CVPixelBufferGetPixelFormatType(pb);
    uint8_t plane_count = 0;
    MTLPixelFormat mtl_fmt[2] = { MTLPixelFormatInvalid, MTLPixelFormatInvalid };
    size_t plane_w[2] = { 0, 0 };
    size_t plane_h[2] = { 0, 0 };

    if (fmt == kCVPixelFormatType_32BGRA) {
        plane_count = 1;
        mtl_fmt[0] = MTLPixelFormatBGRA8Unorm;
        plane_w[0] = w;
        plane_h[0] = h;
    } else if (fmt == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr8BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "bi-planar 8-bit CVPixelBuffer has fewer than 2 planes");
            return UNBEZEL_VT_ERROR;
        }
        plane_count = 2;
        mtl_fmt[0] = MTLPixelFormatR8Unorm;
        plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0);
        plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0);
        mtl_fmt[1] = MTLPixelFormatRG8Unorm;
        plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1);
        plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1);
    } else if (fmt == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_420YpCbCr10BiPlanarFullRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange ||
               fmt == kCVPixelFormatType_444YpCbCr10BiPlanarFullRange) {
        if (CVPixelBufferGetPlaneCount(pb) < 2) {
            write_err(err_buf, err_buf_len, "bi-planar 10-bit CVPixelBuffer has fewer than 2 planes");
            return UNBEZEL_VT_ERROR;
        }
        plane_count = 2;
        mtl_fmt[0] = MTLPixelFormatR16Unorm;
        plane_w[0] = CVPixelBufferGetWidthOfPlane(pb, 0);
        plane_h[0] = CVPixelBufferGetHeightOfPlane(pb, 0);
        mtl_fmt[1] = MTLPixelFormatRG16Unorm;
        plane_w[1] = CVPixelBufferGetWidthOfPlane(pb, 1);
        plane_h[1] = CVPixelBufferGetHeightOfPlane(pb, 1);
    } else {
        if (err_buf != NULL && err_buf_len > 0) {
            snprintf(
                err_buf,
                err_buf_len,
                "unsupported CVPixelBuffer format 0x%08x for Metal texture cache",
                (unsigned int)fmt
            );
        }
        return UNBEZEL_VT_UNAVAILABLE;
    }

    if (plane_w[0] == 0 || plane_h[0] == 0 ||
        (plane_count == 2 && (plane_w[1] == 0 || plane_h[1] == 0))) {
        write_err(err_buf, err_buf_len, "CVPixelBuffer reported zero-sized plane for Metal bind");
        return UNBEZEL_VT_ERROR;
    }

    @autoreleasepool {
        BOOL mutex_locked = NO;
        CVMetalTextureRef new_tex[2] = { NULL, NULL };
        @try {
        pthread_mutex_lock(&p->lock);
        mutex_locked = YES;

        uint64_t t0_ns = monotonic_now_ns();

        CVReturn cv_ret = CVMetalTextureCacheCreateTextureFromImage(
            kCFAllocatorDefault,
            p->texture_cache,
            pb,
            NULL,
            mtl_fmt[0],
            plane_w[0],
            plane_h[0],
            0,
            &new_tex[0]
        );
        if (cv_ret != kCVReturnSuccess || new_tex[0] == NULL) {
            pthread_mutex_unlock(&p->lock);
            write_osstatus_err(
                err_buf,
                err_buf_len,
                "CVMetalTextureCacheCreateTextureFromImage (plane 0) failed",
                (OSStatus)cv_ret
            );
            return UNBEZEL_VT_ERROR;
        }

        if (plane_count == 2) {
            cv_ret = CVMetalTextureCacheCreateTextureFromImage(
                kCFAllocatorDefault,
                p->texture_cache,
                pb,
                NULL,
                mtl_fmt[1],
                plane_w[1],
                plane_h[1],
                1,
                &new_tex[1]
            );
            if (cv_ret != kCVReturnSuccess || new_tex[1] == NULL) {
                CFRelease(new_tex[0]);
                pthread_mutex_unlock(&p->lock);
                write_osstatus_err(
                    err_buf,
                    err_buf_len,
                    "CVMetalTextureCacheCreateTextureFromImage (plane 1) failed",
                    (OSStatus)cv_ret
                );
                return UNBEZEL_VT_ERROR;
            }
        }

        id<MTLTexture> mtl0 = CVMetalTextureGetTexture(new_tex[0]);
        id<MTLTexture> mtl1 = plane_count == 2 ? CVMetalTextureGetTexture(new_tex[1]) : nil;
        if (mtl0 == nil || (plane_count == 2 && mtl1 == nil)) {
            CFRelease(new_tex[0]);
            if (new_tex[1] != NULL) {
                CFRelease(new_tex[1]);
            }
            pthread_mutex_unlock(&p->lock);
            write_err(err_buf, err_buf_len, "CVMetalTextureGetTexture returned nil MTLTexture");
            return UNBEZEL_VT_ERROR;
        }

        uint32_t expected_surface_id = (uint32_t)IOSurfaceGetID(surf);
        IOSurfaceRef tex0_surf = mtl0.iosurface;
        BOOL is_zero_copy = (tex0_surf != NULL &&
                             (uint32_t)IOSurfaceGetID(tex0_surf) == expected_surface_id &&
                             mtl0.iosurfacePlane == 0);
        if (plane_count == 2) {
            IOSurfaceRef tex1_surf = mtl1.iosurface;
            is_zero_copy = is_zero_copy &&
                           (tex1_surf != NULL &&
                            (uint32_t)IOSurfaceGetID(tex1_surf) == expected_surface_id &&
                            mtl1.iosurfacePlane == 1);
        }

        uint64_t t1_ns = monotonic_now_ns();

        // Replace previously presented textures and flush unused cache entries.
        metal_presenter_release_active_locked(p);
        p->active_planes[0] = new_tex[0];
        p->active_planes[1] = new_tex[1];
        new_tex[0] = NULL;
        new_tex[1] = NULL;
        p->active_plane_count = plane_count;
        CVMetalTextureCacheFlush(p->texture_cache, 0);

        out_info->bind_latency_us = (t1_ns >= t0_ns) ? ((t1_ns - t0_ns) / 1000ULL) : 0;
        out_info->width = (uint32_t)w;
        out_info->height = (uint32_t)h;
        out_info->pixfmt = cv_type_to_unbezel_pixfmt(fmt);
        out_info->iosurface_id = expected_surface_id;
        out_info->plane_count = plane_count;
        out_info->zero_copy = is_zero_copy ? 1 : 0;
        out_info->plane0_width = (uint32_t)mtl0.width;
        out_info->plane0_height = (uint32_t)mtl0.height;
        out_info->plane0_mtl_format = (uint32_t)mtl0.pixelFormat;
        if (plane_count == 2) {
            out_info->plane1_width = (uint32_t)mtl1.width;
            out_info->plane1_height = (uint32_t)mtl1.height;
            out_info->plane1_mtl_format = (uint32_t)mtl1.pixelFormat;
        }

        mutex_locked = NO;
        pthread_mutex_unlock(&p->lock);
        return UNBEZEL_VT_OK;
        } @catch (NSException *ex) {
            if (new_tex[0] != NULL) {
                CFRelease(new_tex[0]);
            }
            if (new_tex[1] != NULL) {
                CFRelease(new_tex[1]);
            }
            if (mutex_locked) {
                pthread_mutex_unlock(&p->lock);
            }
            write_nsexception(err_buf, err_buf_len, "Metal presenter present threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

void unbezel_metal_presenter_flush(UnbezelMetalPresenter *p) {
    if (p == NULL) {
        return;
    }
    pthread_mutex_lock(&p->lock);
    metal_presenter_release_active_locked(p);
    if (p->texture_cache != NULL) {
        CVMetalTextureCacheFlush(p->texture_cache, 0);
    }
    pthread_mutex_unlock(&p->lock);
}

void unbezel_metal_presenter_destroy(UnbezelMetalPresenter *p) {
    if (p == NULL) {
        return;
    }
    @autoreleasepool {
        BOOL mutex_locked = NO;
        @try {
            pthread_mutex_lock(&p->lock);
            mutex_locked = YES;
            metal_presenter_release_active_locked(p);
            metal_presenter_release_out_ring_locked(p);
            if (p->texture_cache != NULL) {
                CVMetalTextureCacheFlush(p->texture_cache, 0);
                CFRelease(p->texture_cache);
                p->texture_cache = NULL;
            }
            if (p->mtl_output_tex_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_output_tex_retained);
                p->mtl_output_tex_retained = NULL;
            }
            if (p->mtl_lossless_tex_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_lossless_tex_retained);
                p->mtl_lossless_tex_retained = NULL;
            }
            if (p->mtl_mask_tex_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_mask_tex_retained);
                p->mtl_mask_tex_retained = NULL;
            }
            if (p->mtl_dummy_rgba_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_dummy_rgba_retained);
                p->mtl_dummy_rgba_retained = NULL;
            }
            if (p->mtl_dummy_r8u_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_dummy_r8u_retained);
                p->mtl_dummy_r8u_retained = NULL;
            }
            if (p->mtl_compose_pso_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_compose_pso_retained);
                p->mtl_compose_pso_retained = NULL;
            }
            if (p->mtl_queue_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_queue_retained);
                p->mtl_queue_retained = NULL;
            }
            if (p->mtl_device_retained != NULL) {
                (void)CFBridgingRelease(p->mtl_device_retained);
                p->mtl_device_retained = NULL;
            }
            mutex_locked = NO;
            pthread_mutex_unlock(&p->lock);
        } @catch (NSException *ex) {
            (void)ex;
            if (mutex_locked) {
                pthread_mutex_unlock(&p->lock);
            }
        }
        pthread_mutex_destroy(&p->lock);
        free(p);
    }
}

/* =========================================================================
 * 6. Native Zero-Copy macOS CALayer Video Presenter (NSView sublayer host)
 * ========================================================================= */

typedef struct UnbezelMacVideoLayerHost {
    void *host_layer_retained;
    void *backdrop_layer_retained;
    void *video_layer_retained;
    void *attached_view_ptr;
    const void *last_pb_ptr;
    uint32_t last_iosurface_id;
    uint32_t last_iosurface_seed;
    uint32_t last_backdrop_rgb;
    bool visible;
} UnbezelMacVideoLayerHost;

static CGColorRef create_srgb_cgcolor_from_hex(uint32_t rgb_hex) {
    CGFloat r = ((rgb_hex >> 16) & 0xFF) / 255.0;
    CGFloat g = ((rgb_hex >> 8) & 0xFF) / 255.0;
    CGFloat b = (rgb_hex & 0xFF) / 255.0;
    CGColorSpaceRef cs = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGFloat comps[4] = { r, g, b, 1.0 };
    CGColorRef color = (cs != NULL) ? CGColorCreate(cs, comps) : NULL;
    if (cs != NULL) {
        CGColorSpaceRelease(cs);
    }
    return color;
}

int32_t unbezel_macos_video_layer_create(
    UnbezelMacVideoLayerHost **out_host,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_host != NULL) {
        *out_host = NULL;
    }
    if (out_host == NULL) {
        write_err(err_buf, err_buf_len, "null out_host for video_layer_create");
        return UNBEZEL_VT_INVALID_ARG;
    }
    @autoreleasepool {
        @try {
            if (![NSThread isMainThread]) {
                write_err(err_buf, err_buf_len, "video_layer_create must run on main thread");
                return UNBEZEL_VT_ERROR;
            }
            CALayer *host_layer = [CALayer layer];
            host_layer.anchorPoint = CGPointMake(0.0, 0.0);
            host_layer.geometryFlipped = NO;
            host_layer.zPosition = -1.0;
            host_layer.opaque = NO;
            host_layer.hidden = YES;
            host_layer.autoresizingMask = kCALayerWidthSizable | kCALayerHeightSizable;

            CALayer *backdrop_layer = [CALayer layer];
            backdrop_layer.anchorPoint = CGPointMake(0.0, 0.0);
            backdrop_layer.zPosition = 0.0;
            backdrop_layer.opaque = YES;
            CGColorRef bg = create_srgb_cgcolor_from_hex(0x0F131Cu);
            if (bg != NULL) {
                backdrop_layer.backgroundColor = bg;
                CGColorRelease(bg);
            }
            [host_layer addSublayer:backdrop_layer];

            CALayer *video_layer = [CALayer layer];
            video_layer.anchorPoint = CGPointMake(0.0, 0.0);
            video_layer.zPosition = 1.0;
            video_layer.opaque = YES;
            video_layer.contentsGravity = kCAGravityResize;
            video_layer.minificationFilter = kCAFilterTrilinear;
            video_layer.magnificationFilter = kCAFilterLinear;
            [host_layer addSublayer:video_layer];

            UnbezelMacVideoLayerHost *h =
                (UnbezelMacVideoLayerHost *)calloc(1, sizeof(UnbezelMacVideoLayerHost));
            if (h == NULL) {
                write_err(err_buf, err_buf_len, "calloc failed for UnbezelMacVideoLayerHost");
                return UNBEZEL_VT_ERROR;
            }
            h->host_layer_retained = (void *)CFBridgingRetain(host_layer);
            h->backdrop_layer_retained = (void *)CFBridgingRetain(backdrop_layer);
            h->video_layer_retained = (void *)CFBridgingRetain(video_layer);
            h->attached_view_ptr = NULL;
            h->last_pb_ptr = NULL;
            h->last_iosurface_id = 0;
            h->last_iosurface_seed = 0;
            h->last_backdrop_rgb = 0x0F131Cu;
            h->visible = false;
            *out_host = h;
            return UNBEZEL_VT_OK;
        } @catch (NSException *ex) {
            write_nsexception(err_buf, err_buf_len, "video_layer_create threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

int32_t unbezel_macos_video_layer_sync(
    UnbezelMacVideoLayerHost *h,
    void *raw_ns_view,
    double stage_x,
    double stage_y,
    double stage_w,
    double stage_h,
    double vid_x,
    double vid_y,
    double vid_w,
    double vid_h,
    double backing_scale,
    CVPixelBufferRef pb,
    uint32_t backdrop_rgb,
    char *err_buf,
    size_t err_buf_len
) {
    if (h == NULL || raw_ns_view == NULL || pb == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to video_layer_sync");
        return UNBEZEL_VT_INVALID_ARG;
    }
    @autoreleasepool {
        @try {
            if (![NSThread isMainThread]) {
                write_err(err_buf, err_buf_len, "video_layer_sync must run on main thread");
                return UNBEZEL_VT_ERROR;
            }
            NSView *view = (__bridge NSView *)raw_ns_view;
            if (view == nil) {
                write_err(err_buf, err_buf_len, "nil NSView in video_layer_sync");
                return UNBEZEL_VT_INVALID_ARG;
            }
            [view setWantsLayer:YES];
            CALayer *root = [view layer];
            if (root == nil) {
                write_err(err_buf, err_buf_len, "NSView has no root CALayer");
                return UNBEZEL_VT_ERROR;
            }
            IOSurfaceRef surf = CVPixelBufferGetIOSurface(pb);
            if (surf == NULL) {
                write_err(err_buf, err_buf_len, "CVPixelBuffer has no IOSurface for CALayer");
                return UNBEZEL_VT_UNAVAILABLE;
            }

            CALayer *host_layer = (__bridge CALayer *)h->host_layer_retained;
            CALayer *backdrop_layer = (__bridge CALayer *)h->backdrop_layer_retained;
            CALayer *video_layer = (__bridge CALayer *)h->video_layer_retained;

            // Preserve native drop shadow for titled desktop windows that enabled transparent
            // cpui punch-through for zero-copy video compositing.
            NSWindow *win = [view window];
            if (win != nil && (win.styleMask & NSWindowStyleMaskTitled) != 0 && !win.hasShadow) {
                [win setHasShadow:YES];
            }

            [CATransaction begin];
            @try {
                [CATransaction setDisableActions:YES];

                if (h->attached_view_ptr != raw_ns_view || host_layer.superlayer != root) {
                    [host_layer removeFromSuperlayer];
                    [root addSublayer:host_layer];
                    h->attached_view_ptr = raw_ns_view;
                }

                // Ensure host_layer's sublayer space always has top-left origin without double-flipping
                // flipped AppKit views (e.g. winit's WinitView where root.isGeometryFlipped == YES).
                host_layer.geometryFlipped = root.isGeometryFlipped ? NO : YES;
                double scale = backing_scale > 0.0 ? backing_scale : 1.0;
                host_layer.contentsScale = scale;
                host_layer.frame = root.bounds;
                host_layer.hidden = NO;

                if (backdrop_rgb != h->last_backdrop_rgb) {
                    CGColorRef bg = create_srgb_cgcolor_from_hex(backdrop_rgb);
                    if (bg != NULL) {
                        backdrop_layer.backgroundColor = bg;
                        CGColorRelease(bg);
                    }
                    h->last_backdrop_rgb = backdrop_rgb;
                }
                backdrop_layer.contentsScale = scale;
                backdrop_layer.frame = CGRectMake(stage_x, stage_y, stage_w, stage_h);

                video_layer.contentsScale = scale;
                video_layer.frame = CGRectMake(vid_x, vid_y, vid_w, vid_h);

                uint32_t sid = (uint32_t)IOSurfaceGetID(surf);
                uint32_t seed = IOSurfaceGetSeed(surf);
                // Never blank `video_layer.contents = nil` while visible: doing so on UI repaints,
                // mouse moves, or HUD polls tears down and re-latches the IOSurface 60-120x/s,
                // producing visible flashing. Skip redundant `contents` writes when the exact same
                // retained surface + seed is already presented.
                bool same_surface = h->visible
                    && sid != 0
                    && sid == h->last_iosurface_id
                    && seed == h->last_iosurface_seed
                    && h->last_pb_ptr == (const void *)pb;
                if (!same_surface) {
                    video_layer.contents = (__bridge id)surf;
                    h->last_iosurface_id = sid;
                    h->last_iosurface_seed = seed;
                    h->last_pb_ptr = (const void *)pb;
                }
                h->visible = true;
            } @finally {
                [CATransaction commit];
            }
            return UNBEZEL_VT_OK;
        } @catch (NSException *ex) {
            write_nsexception(err_buf, err_buf_len, "video_layer_sync threw exception", ex);
            return UNBEZEL_VT_ERROR;
        }
    }
}

void unbezel_macos_video_layer_hide(UnbezelMacVideoLayerHost *h) {
    if (h == NULL) {
        return;
    }
    @autoreleasepool {
        @try {
            if (![NSThread isMainThread]) {
                return;
            }
            if (!h->visible) {
                return;
            }
            CALayer *host_layer = (__bridge CALayer *)h->host_layer_retained;
            CALayer *video_layer = (__bridge CALayer *)h->video_layer_retained;
            [CATransaction begin];
            @try {
                [CATransaction setDisableActions:YES];
                host_layer.hidden = YES;
                video_layer.contents = nil;
            } @finally {
                [CATransaction commit];
            }
            h->last_pb_ptr = NULL;
            h->last_iosurface_id = 0;
            h->last_iosurface_seed = 0;
            h->visible = false;
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

void unbezel_macos_video_layer_destroy(UnbezelMacVideoLayerHost *h) {
    if (h == NULL) {
        return;
    }
    @autoreleasepool {
        @try {
            CALayer *host_layer = h->host_layer_retained
                ? (CALayer *)CFBridgingRelease(h->host_layer_retained)
                : nil;
            CALayer *backdrop_layer = h->backdrop_layer_retained
                ? (CALayer *)CFBridgingRelease(h->backdrop_layer_retained)
                : nil;
            CALayer *video_layer = h->video_layer_retained
                ? (CALayer *)CFBridgingRelease(h->video_layer_retained)
                : nil;
            h->host_layer_retained = NULL;
            h->backdrop_layer_retained = NULL;
            h->video_layer_retained = NULL;
            h->attached_view_ptr = NULL;
            free(h);

            if (host_layer != nil) {
                if ([NSThread isMainThread]) {
                    [CATransaction begin];
                    @try {
                        [CATransaction setDisableActions:YES];
                        video_layer.contents = nil;
                        [host_layer removeFromSuperlayer];
                    } @finally {
                        [CATransaction commit];
                    }
                } else {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        @autoreleasepool {
                            @try {
                                [CATransaction begin];
                                @try {
                                    [CATransaction setDisableActions:YES];
                                    video_layer.contents = nil;
                                    (void)backdrop_layer;
                                    [host_layer removeFromSuperlayer];
                                } @finally {
                                    [CATransaction commit];
                                }
                            } @catch (NSException *ex) {
                                (void)ex;
                            }
                        }
                    });
                }
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

/* =========================================================================
 * 7. macOS Display Refresh Rate & CVDisplayLink Hardware VBlank Tracker
 * ========================================================================= */

uint32_t unbezel_macos_main_display_refresh_hz(void) {
    @autoreleasepool {
        @try {
            CGDirectDisplayID main_id = CGMainDisplayID();
            double hz = 0.0;
            CGDisplayModeRef mode = CGDisplayCopyDisplayMode(main_id);
            if (mode != NULL) {
                hz = CGDisplayModeGetRefreshRate(mode);
                CGDisplayModeRelease(mode);
            }
            if (hz < 24.0 || !isfinite(hz)) {
                // Thread-safe CoreVideo nominal refresh period query (handles Apple Silicon
                // ProMotion / built-in panels where CGDisplayModeGetRefreshRate returns 0).
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
                CVDisplayLinkRef dl = NULL;
                if (CVDisplayLinkCreateWithCGDisplay(main_id, &dl) == kCVReturnSuccess && dl != NULL) {
                    CVTime nominal = CVDisplayLinkGetNominalOutputVideoRefreshPeriod(dl);
                    if ((nominal.flags & kCVTimeIsIndefinite) == 0 &&
                        nominal.timeValue > 0 && nominal.timeScale > 0) {
                        hz = (double)nominal.timeScale / (double)nominal.timeValue;
                    }
                    CVDisplayLinkRelease(dl);
                }
#pragma clang diagnostic pop
            }
            if ((hz < 24.0 || !isfinite(hz)) && [NSThread isMainThread]) {
                if (@available(macOS 12.0, *)) {
                    NSScreen *screen = [NSScreen mainScreen];
                    if (screen != nil && screen.maximumFramesPerSecond >= 24) {
                        hz = (double)screen.maximumFramesPerSecond;
                    }
                }
            }
            if (hz < 24.0 || !isfinite(hz)) {
                return 60u;
            }
            if (hz > 240.0) {
                return 240u;
            }
            return (uint32_t)llround(hz);
        } @catch (NSException *ex) {
            (void)ex;
            return 60u;
        }
    }
}

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"

typedef struct UnbezelDisplayLinkVblank {
    CVDisplayLinkRef link;
    _Atomic uint64_t last_output_vblank_ns;
    _Atomic uint64_t last_callback_ns;
    _Atomic uint64_t period_ns;
    uint32_t timebase_numer;
    uint32_t timebase_denom;
} UnbezelDisplayLinkVblank;

static uint64_t host_time_to_ns(uint64_t host_time, uint32_t numer, uint32_t denom) {
    if (denom == 0) {
        return host_time;
    }
    __uint128_t scaled = ((__uint128_t)host_time * (__uint128_t)numer) / (__uint128_t)denom;
    return (uint64_t)scaled;
}

static CVReturn display_link_vblank_callback(
    CVDisplayLinkRef display_link,
    const CVTimeStamp *in_now,
    const CVTimeStamp *in_output_time,
    CVOptionFlags flags_in,
    CVOptionFlags *flags_out,
    void *ctx
) {
    (void)display_link;
    (void)in_now;
    (void)flags_in;
    (void)flags_out;
    UnbezelDisplayLinkVblank *dl = (UnbezelDisplayLinkVblank *)ctx;
    if (dl == NULL || in_output_time == NULL) {
        return kCVReturnSuccess;
    }
    uint64_t now_ns = host_time_to_ns(
        mach_absolute_time(),
        dl->timebase_numer,
        dl->timebase_denom
    );
    uint64_t out_ns = host_time_to_ns(
        in_output_time->hostTime,
        dl->timebase_numer,
        dl->timebase_denom
    );
    atomic_store_explicit(&dl->last_output_vblank_ns, out_ns, memory_order_release);
    atomic_store_explicit(&dl->last_callback_ns, now_ns, memory_order_release);
    if (in_output_time->videoRefreshPeriod > 0 && in_output_time->videoTimeScale > 0) {
        uint64_t per_ns = (uint64_t)(
            ((__uint128_t)in_output_time->videoRefreshPeriod * 1000000000ULL)
            / (__uint128_t)in_output_time->videoTimeScale
        );
        if (per_ns >= 2000000ULL && per_ns <= 100000000ULL) {
            atomic_store_explicit(&dl->period_ns, per_ns, memory_order_release);
        }
    }
    return kCVReturnSuccess;
}

int32_t unbezel_macos_display_link_create(UnbezelDisplayLinkVblank **out_dl) {
    if (out_dl != NULL) {
        *out_dl = NULL;
    }
    if (out_dl == NULL) {
        return UNBEZEL_VT_INVALID_ARG;
    }
    UnbezelDisplayLinkVblank *dl =
        (UnbezelDisplayLinkVblank *)calloc(1, sizeof(UnbezelDisplayLinkVblank));
    if (dl == NULL) {
        return UNBEZEL_VT_ERROR;
    }
    mach_timebase_info_data_t tb;
    memset(&tb, 0, sizeof(tb));
    if (mach_timebase_info(&tb) == KERN_SUCCESS && tb.denom > 0) {
        dl->timebase_numer = tb.numer;
        dl->timebase_denom = tb.denom;
    } else {
        dl->timebase_numer = 1;
        dl->timebase_denom = 1;
    }
    uint32_t hz = unbezel_macos_main_display_refresh_hz();
    uint64_t init_period = 1000000000ULL / (hz > 0 ? (uint64_t)hz : 60ULL);
    atomic_init(&dl->last_output_vblank_ns, 0ULL);
    atomic_init(&dl->last_callback_ns, 0ULL);
    atomic_init(&dl->period_ns, init_period);

    CVDisplayLinkRef link = NULL;
    CVReturn ret = CVDisplayLinkCreateWithActiveCGDisplays(&link);
    if (ret != kCVReturnSuccess || link == NULL) {
        free(dl);
        return UNBEZEL_VT_UNAVAILABLE;
    }
    ret = CVDisplayLinkSetOutputCallback(link, display_link_vblank_callback, dl);
    if (ret != kCVReturnSuccess) {
        CVDisplayLinkRelease(link);
        free(dl);
        return UNBEZEL_VT_ERROR;
    }
    ret = CVDisplayLinkStart(link);
    if (ret != kCVReturnSuccess) {
        CVDisplayLinkRelease(link);
        free(dl);
        return UNBEZEL_VT_UNAVAILABLE;
    }
    dl->link = link;
    *out_dl = dl;
    return UNBEZEL_VT_OK;
}

uint8_t unbezel_macos_display_link_next_vblank(
    UnbezelDisplayLinkVblank *dl,
    uint64_t *out_delta_us,
    uint64_t *out_period_us
) {
    if (dl == NULL || out_delta_us == NULL || out_period_us == NULL) {
        return 0;
    }
    uint64_t vblank_ns = atomic_load_explicit(&dl->last_output_vblank_ns, memory_order_acquire);
    uint64_t last_cb_ns = atomic_load_explicit(&dl->last_callback_ns, memory_order_acquire);
    uint64_t period_ns = atomic_load_explicit(&dl->period_ns, memory_order_acquire);
    if (period_ns == 0) {
        period_ns = 16666667ULL;
    }
    *out_period_us = period_ns / 1000ULL;
    uint64_t now_ns = host_time_to_ns(mach_absolute_time(), dl->timebase_numer, dl->timebase_denom);
    // Reject stale callbacks (e.g. display sleep/disconnect or paused CVDisplayLink) so the
    // receiver never extrapolates expired VBlank timestamps indefinitely.
    uint64_t stale_limit_ns = period_ns * 6ULL;
    if (stale_limit_ns < 150000000ULL) {
        stale_limit_ns = 150000000ULL;
    }
    if (vblank_ns == 0 || last_cb_ns == 0 || now_ns < last_cb_ns ||
        (now_ns - last_cb_ns) > stale_limit_ns) {
        *out_delta_us = *out_period_us / 2ULL;
        return 0;
    }
    if (vblank_ns <= now_ns) {
        uint64_t elapsed = now_ns - vblank_ns;
        uint64_t steps = (elapsed / period_ns) + 1ULL;
        vblank_ns += steps * period_ns;
    }
    uint64_t delta_ns = vblank_ns - now_ns;
    if (delta_ns > period_ns * 2ULL) {
        delta_ns = delta_ns % period_ns;
    }
    *out_delta_us = delta_ns / 1000ULL;
    return 1;
}

void unbezel_macos_display_link_destroy(UnbezelDisplayLinkVblank *dl) {
    if (dl == NULL) {
        return;
    }
    if (dl->link != NULL) {
        CVDisplayLinkStop(dl->link);
        CVDisplayLinkRelease(dl->link);
        dl->link = NULL;
    }
    free(dl);
}

#pragma clang diagnostic pop
