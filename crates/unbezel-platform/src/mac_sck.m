#import <CoreFoundation/CoreFoundation.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <dispatch/dispatch.h>

#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

enum {
    UNBEZEL_SCK_OK = 0,
    UNBEZEL_SCK_UNAVAILABLE = 1,
    UNBEZEL_SCK_PERMISSION_DENIED = 2,
    UNBEZEL_SCK_TIMEOUT = 3,
    UNBEZEL_SCK_INVALID_ARG = 4,
    UNBEZEL_SCK_ERROR = 5,
};

static const int64_t UNBEZEL_SCK_TIMEOUT_SECS = 3;
static const uint64_t UNBEZEL_SCK_FILTER_CACHE_TTL_NS = 2ULL * 1000000000ULL;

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

static BOOL is_permission_denied_error(NSError * _Nullable error) {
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

static uint64_t monotonic_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

API_AVAILABLE(macos(14.0))
@interface UnbezelSckFilterCache : NSObject
@property (nonatomic, strong, nullable) SCContentFilter *filter;
@property (nonatomic, assign) CGDirectDisplayID displayID;
@property (nonatomic, assign) CGRect displayBounds;
@property (nonatomic, assign) uint32_t displayWidth;
@property (nonatomic, assign) uint32_t displayHeight;
@property (nonatomic, assign) uint64_t cachedAtNs;
@property (nonatomic, strong) NSLock *lock;
@end

@implementation UnbezelSckFilterCache
- (instancetype)init {
    self = [super init];
    if (self != nil) {
        _lock = [[NSLock alloc] init];
    }
    return self;
}
@end

API_AVAILABLE(macos(14.0))
static UnbezelSckFilterCache *shared_filter_cache(void) {
    static UnbezelSckFilterCache *cache = nil;
    static dispatch_once_t once_token;
    dispatch_once(&once_token, ^{
        cache = [[UnbezelSckFilterCache alloc] init];
    });
    return cache;
}

API_AVAILABLE(macos(14.0))
static int32_t resolve_display_filter(
    BOOL force_refresh,
    SCContentFilter * __autoreleasing _Nullable * _Nonnull out_filter,
    uint32_t *out_disp_w,
    uint32_t *out_disp_h,
    BOOL *out_from_cache,
    char *err_buf,
    size_t err_buf_len
) {
    CGDirectDisplayID main_id = CGMainDisplayID();
    CGRect main_bounds = CGDisplayBounds(main_id);
    uint64_t now_ns = monotonic_now_ns();
    UnbezelSckFilterCache *cache = shared_filter_cache();

    if (!force_refresh) {
        [cache.lock lock];
        SCContentFilter *cached_filter = cache.filter;
        BOOL fresh = cached_filter != nil &&
                     cache.displayID == main_id &&
                     CGRectEqualToRect(cache.displayBounds, main_bounds) &&
                     now_ns >= cache.cachedAtNs &&
                     (now_ns - cache.cachedAtNs) < UNBEZEL_SCK_FILTER_CACHE_TTL_NS;
        uint32_t cw = cache.displayWidth;
        uint32_t ch = cache.displayHeight;
        [cache.lock unlock];

        if (fresh && cw > 0 && ch > 0) {
            *out_filter = cached_filter;
            *out_disp_w = cw;
            *out_disp_h = ch;
            *out_from_cache = YES;
            return UNBEZEL_SCK_OK;
        }
    }

    NSLock *content_lock = [[NSLock alloc] init];
    __block BOOL content_timed_out = NO;
    __block SCShareableContent *shareable_content = nil;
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
                                         shareable_content = content;
                                         content_error = error;
                                     }
                                     [content_lock unlock];
                                     dispatch_semaphore_signal(content_sem);
                                 }];

    dispatch_time_t content_deadline =
        dispatch_time(DISPATCH_TIME_NOW, UNBEZEL_SCK_TIMEOUT_SECS * NSEC_PER_SEC);
    if (dispatch_semaphore_wait(content_sem, content_deadline) != 0) {
        [content_lock lock];
        content_timed_out = YES;
        [content_lock unlock];
        write_err(err_buf, err_buf_len, "SCShareableContent query timed out");
        return UNBEZEL_SCK_TIMEOUT;
    }

    if (content_error != nil || shareable_content == nil) {
        write_nserr(err_buf, err_buf_len, "SCShareableContent failed", content_error);
        if (is_permission_denied_error(content_error)) {
            return UNBEZEL_SCK_PERMISSION_DENIED;
        }
        return UNBEZEL_SCK_ERROR;
    }

    SCDisplay *target_display = nil;
    for (SCDisplay *display in shareable_content.displays) {
        if (display.displayID == main_id) {
            target_display = display;
            break;
        }
    }
    if (target_display == nil) {
        target_display = shareable_content.displays.firstObject;
    }
    if (target_display == nil) {
        write_err(err_buf, err_buf_len, "SCShareableContent returned no displays");
        return UNBEZEL_SCK_ERROR;
    }

    NSMutableArray<SCWindow *> *excluded_windows = [NSMutableArray array];
    pid_t self_pid = getpid();
    for (SCWindow *w in shareable_content.windows) {
        if (w.owningApplication != nil &&
            w.owningApplication.processID == self_pid &&
            w.title != nil &&
            [w.title isEqualToString:@"Unbezel Privacy Curtain"]) {
            [excluded_windows addObject:w];
        }
    }

    SCContentFilter *filter =
        [[SCContentFilter alloc] initWithDisplay:target_display excludingWindows:excluded_windows];
    if (filter == nil) {
        write_err(err_buf, err_buf_len, "SCContentFilter initWithDisplay failed");
        return UNBEZEL_SCK_ERROR;
    }

    uint32_t disp_w = target_display.width > 0 ? (uint32_t)target_display.width : 1;
    uint32_t disp_h = target_display.height > 0 ? (uint32_t)target_display.height : 1;

    [cache.lock lock];
    cache.filter = filter;
    cache.displayID = target_display.displayID;
    cache.displayBounds = main_bounds;
    cache.displayWidth = disp_w;
    cache.displayHeight = disp_h;
    cache.cachedAtNs = monotonic_now_ns();
    [cache.lock unlock];

    *out_filter = filter;
    *out_disp_w = disp_w;
    *out_disp_h = disp_h;
    *out_from_cache = NO;
    return UNBEZEL_SCK_OK;
}

API_AVAILABLE(macos(14.0))
static void invalidate_cached_filter(SCContentFilter * _Nullable failed_filter) {
    UnbezelSckFilterCache *cache = shared_filter_cache();
    [cache.lock lock];
    if (failed_filter == nil || cache.filter == failed_filter) {
        cache.filter = nil;
        cache.cachedAtNs = 0;
    }
    [cache.lock unlock];
}

void unbezel_mac_sck_invalidate_filter_cache(void) {
    @autoreleasepool {
        @try {
            if (@available(macOS 14.0, *)) {
                invalidate_cached_filter(nil);
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

static int32_t encode_cgimage_png(
    CGImageRef image,
    uint8_t **out_buf,
    size_t *out_len,
    char *err_buf,
    size_t err_buf_len
) {
    if (image == NULL || out_buf == NULL || out_len == NULL) {
        write_err(err_buf, err_buf_len, "invalid argument to encode_cgimage_png");
        return UNBEZEL_SCK_INVALID_ARG;
    }

    CFMutableDataRef data = CFDataCreateMutable(kCFAllocatorDefault, 0);
    if (data == NULL) {
        write_err(err_buf, err_buf_len, "CFDataCreateMutable failed");
        return UNBEZEL_SCK_ERROR;
    }

    CFStringRef png_type = NULL;
    if (@available(macOS 11.0, *)) {
        png_type = (__bridge CFStringRef)UTTypePNG.identifier;
    } else {
        png_type = CFSTR("public.png");
    }

    CGImageDestinationRef dest = CGImageDestinationCreateWithData(data, png_type, 1, NULL);
    if (dest == NULL) {
        CFRelease(data);
        write_err(err_buf, err_buf_len, "CGImageDestinationCreateWithData failed");
        return UNBEZEL_SCK_ERROR;
    }

    CGImageDestinationAddImage(dest, image, NULL);
    bool finalized = CGImageDestinationFinalize(dest);
    CFRelease(dest);

    if (!finalized) {
        CFRelease(data);
        write_err(err_buf, err_buf_len, "CGImageDestinationFinalize failed");
        return UNBEZEL_SCK_ERROR;
    }

    CFIndex length = CFDataGetLength(data);
    if (length <= 0) {
        CFRelease(data);
        write_err(err_buf, err_buf_len, "ImageIO produced empty PNG output");
        return UNBEZEL_SCK_ERROR;
    }

    uint8_t *buf = (uint8_t *)malloc((size_t)length);
    if (buf == NULL) {
        CFRelease(data);
        write_err(err_buf, err_buf_len, "malloc failed for encoded PNG buffer");
        return UNBEZEL_SCK_ERROR;
    }

    memcpy(buf, CFDataGetBytePtr(data), (size_t)length);
    CFRelease(data);

    *out_buf = buf;
    *out_len = (size_t)length;
    return UNBEZEL_SCK_OK;
}

void unbezel_sck_free(void *ptr) {
    free(ptr);
}

int32_t unbezel_imageio_encode_rgba_png(
    const uint8_t *rgba,
    uint32_t w,
    uint32_t h,
    uint8_t **out_buf,
    size_t *out_len
) {
    if (out_buf != NULL) {
        *out_buf = NULL;
    }
    if (out_len != NULL) {
        *out_len = 0;
    }
    if (rgba == NULL || w == 0 || h == 0 || out_buf == NULL || out_len == NULL) {
        return UNBEZEL_SCK_INVALID_ARG;
    }

    size_t width = (size_t)w;
    size_t height = (size_t)h;
    if (width > SIZE_MAX / 4) {
        return UNBEZEL_SCK_INVALID_ARG;
    }
    size_t bytes_per_row = width * 4;
    if (height > SIZE_MAX / bytes_per_row) {
        return UNBEZEL_SCK_INVALID_ARG;
    }
    size_t total_bytes = bytes_per_row * height;

    @autoreleasepool {
        @try {
            CGColorSpaceRef color_space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
            if (color_space == NULL) {
                color_space = CGColorSpaceCreateDeviceRGB();
            }
            if (color_space == NULL) {
                return UNBEZEL_SCK_ERROR;
            }

            CGDataProviderRef provider = CGDataProviderCreateWithData(NULL, rgba, total_bytes, NULL);
            if (provider == NULL) {
                CGColorSpaceRelease(color_space);
                return UNBEZEL_SCK_ERROR;
            }

            CGBitmapInfo bitmap_info =
                (CGBitmapInfo)kCGImageByteOrder32Big | (CGBitmapInfo)kCGImageAlphaLast;
            CGImageRef image = CGImageCreate(
                width,
                height,
                8,
                32,
                bytes_per_row,
                color_space,
                bitmap_info,
                provider,
                NULL,
                false,
                kCGRenderingIntentDefault
            );
            CGDataProviderRelease(provider);
            CGColorSpaceRelease(color_space);

            if (image == NULL) {
                return UNBEZEL_SCK_ERROR;
            }

            int32_t status = encode_cgimage_png(image, out_buf, out_len, NULL, 0);
            CGImageRelease(image);
            return status;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_SCK_ERROR;
        }
    }
}

int32_t unbezel_sck_capture_png(
    uint8_t has_region,
    uint32_t region_x,
    uint32_t region_y,
    uint32_t region_w,
    uint32_t region_h,
    uint32_t max_width,
    uint8_t **out_buf,
    size_t *out_len,
    uint32_t *out_width,
    uint32_t *out_height,
    uint32_t *out_logical_width,
    uint32_t *out_logical_height,
    char *err_buf,
    size_t err_buf_len
) {
    if (out_buf != NULL) {
        *out_buf = NULL;
    }
    if (out_len != NULL) {
        *out_len = 0;
    }
    if (out_width != NULL) {
        *out_width = 0;
    }
    if (out_height != NULL) {
        *out_height = 0;
    }
    if (out_logical_width != NULL) {
        *out_logical_width = 0;
    }
    if (out_logical_height != NULL) {
        *out_logical_height = 0;
    }
    if (err_buf != NULL && err_buf_len > 0) {
        err_buf[0] = '\0';
    }

    if (out_buf == NULL || out_len == NULL || out_width == NULL || out_height == NULL ||
        out_logical_width == NULL || out_logical_height == NULL) {
        write_err(err_buf, err_buf_len, "invalid null output pointer");
        return UNBEZEL_SCK_INVALID_ARG;
    }

    @autoreleasepool {
        @try {
        Class screenshot_mgr_class = NSClassFromString(@"SCScreenshotManager");
        SEL capture_sel = @selector(captureImageWithFilter:configuration:completionHandler:);
        if (screenshot_mgr_class == Nil ||
            ![screenshot_mgr_class respondsToSelector:capture_sel]) {
            write_err(err_buf, err_buf_len, "SCScreenshotManager unavailable on this macOS version");
            return UNBEZEL_SCK_UNAVAILABLE;
        }
        if (NSClassFromString(@"SCShareableContent") == Nil) {
            write_err(err_buf, err_buf_len, "SCShareableContent unavailable on this macOS version");
            return UNBEZEL_SCK_UNAVAILABLE;
        }

        if (@available(macOS 14.0, *)) {
            if (!CGPreflightScreenCaptureAccess()) {
                write_err(
                    err_buf,
                    err_buf_len,
                    "macOS Screen Recording permission required (grant access in System Settings -> Privacy & Security -> Screen & System Audio Recording)"
                );
                return UNBEZEL_SCK_PERMISSION_DENIED;
            }

            for (int attempt = 0; attempt < 2; attempt++) {
                SCContentFilter *filter = nil;
                uint32_t disp_w = 0;
                uint32_t disp_h = 0;
                BOOL from_cache = NO;
                int32_t filter_status = resolve_display_filter(
                    attempt > 0,
                    &filter,
                    &disp_w,
                    &disp_h,
                    &from_cache,
                    err_buf,
                    err_buf_len
                );
                if (filter_status != UNBEZEL_SCK_OK || filter == nil) {
                    return filter_status != UNBEZEL_SCK_OK ? filter_status : UNBEZEL_SCK_ERROR;
                }

                SCStreamConfiguration *config = [[SCStreamConfiguration alloc] init];
                if (config == nil) {
                    write_err(err_buf, err_buf_len, "SCStreamConfiguration init failed");
                    return UNBEZEL_SCK_ERROR;
                }

                float backing_scale = filter.pointPixelScale;
                if (!(backing_scale >= 1.0f && backing_scale <= 8.0f)) {
                    backing_scale = 1.0f;
                }

                uint32_t logical_w = disp_w;
                uint32_t logical_h = disp_h;
                if (has_region != 0) {
                    uint32_t rx = region_x < disp_w ? region_x : (disp_w - 1);
                    uint32_t ry = region_y < disp_h ? region_y : (disp_h - 1);
                    uint32_t max_rw = disp_w - rx;
                    uint32_t max_rh = disp_h - ry;
                    uint32_t rw = region_w > 0 ? region_w : 1;
                    uint32_t rh = region_h > 0 ? region_h : 1;
                    if (rw > max_rw) {
                        rw = max_rw;
                    }
                    if (rh > max_rh) {
                        rh = max_rh;
                    }
                    logical_w = rw;
                    logical_h = rh;
                    config.sourceRect =
                        CGRectMake((CGFloat)rx, (CGFloat)ry, (CGFloat)rw, (CGFloat)rh);
                }

                uint64_t native_px_w = (uint64_t)llround((double)logical_w * (double)backing_scale);
                uint64_t native_px_h = (uint64_t)llround((double)logical_h * (double)backing_scale);
                if (native_px_w < 1) {
                    native_px_w = 1;
                }
                if (native_px_h < 1) {
                    native_px_h = 1;
                }

                uint64_t target_w = native_px_w;
                uint64_t target_h = native_px_h;
                if (max_width > 0 && target_w > (uint64_t)max_width) {
                    target_w = (uint64_t)max_width;
                    target_h = (native_px_h * target_w) / native_px_w;
                    if (target_h < 1) {
                        target_h = 1;
                    }
                }

                config.width = (size_t)target_w;
                config.height = (size_t)target_h;
                config.scalesToFit = YES;
                config.showsCursor = NO;

                NSLock *img_lock = [[NSLock alloc] init];
                __block BOOL img_timed_out = NO;
                __block CGImageRef captured_image = NULL;
                __block NSError *capture_error = nil;
                dispatch_semaphore_t img_sem = dispatch_semaphore_create(0);

                [SCScreenshotManager
                    captureImageWithFilter:filter
                             configuration:config
                         completionHandler:^(
                             CGImageRef _Nullable image,
                             NSError * _Nullable error
                         ) {
                             [img_lock lock];
                             if (!img_timed_out) {
                                 if (image != NULL) {
                                     captured_image = CGImageRetain(image);
                                 }
                                 capture_error = error;
                             }
                             [img_lock unlock];
                             dispatch_semaphore_signal(img_sem);
                         }];

                dispatch_time_t img_deadline =
                    dispatch_time(DISPATCH_TIME_NOW, UNBEZEL_SCK_TIMEOUT_SECS * NSEC_PER_SEC);
                if (dispatch_semaphore_wait(img_sem, img_deadline) != 0) {
                    [img_lock lock];
                    img_timed_out = YES;
                    CGImageRef stale = captured_image;
                    captured_image = NULL;
                    [img_lock unlock];
                    if (stale != NULL) {
                        CGImageRelease(stale);
                    }
                    invalidate_cached_filter(filter);
                    write_err(err_buf, err_buf_len, "SCScreenshotManager capture timed out");
                    return UNBEZEL_SCK_TIMEOUT;
                }

                if (capture_error != nil || captured_image == NULL) {
                    if (captured_image != NULL) {
                        CGImageRelease(captured_image);
                    }
                    if (is_permission_denied_error(capture_error)) {
                        invalidate_cached_filter(filter);
                        write_nserr(
                            err_buf,
                            err_buf_len,
                            "SCScreenshotManager capture failed",
                            capture_error
                        );
                        return UNBEZEL_SCK_PERMISSION_DENIED;
                    }
                    if (from_cache && attempt == 0) {
                        invalidate_cached_filter(filter);
                        continue;
                    }
                    write_nserr(
                        err_buf,
                        err_buf_len,
                        "SCScreenshotManager capture failed",
                        capture_error
                    );
                    return UNBEZEL_SCK_ERROR;
                }

                size_t actual_w = CGImageGetWidth(captured_image);
                size_t actual_h = CGImageGetHeight(captured_image);
                if (actual_w == 0 || actual_h == 0 || actual_w > UINT32_MAX ||
                    actual_h > UINT32_MAX) {
                    CGImageRelease(captured_image);
                    invalidate_cached_filter(filter);
                    write_err(err_buf, err_buf_len, "SCScreenshotManager returned empty CGImage");
                    return UNBEZEL_SCK_ERROR;
                }

                int32_t encode_status =
                    encode_cgimage_png(captured_image, out_buf, out_len, err_buf, err_buf_len);
                CGImageRelease(captured_image);
                if (encode_status != UNBEZEL_SCK_OK) {
                    return encode_status;
                }

                *out_width = (uint32_t)actual_w;
                *out_height = (uint32_t)actual_h;
                *out_logical_width = logical_w;
                *out_logical_height = logical_h;
                return UNBEZEL_SCK_OK;
            }
        }

        write_err(err_buf, err_buf_len, "ScreenCaptureKit screenshots require macOS 14.0+");
        return UNBEZEL_SCK_UNAVAILABLE;
        } @catch (NSException *ex) {
            if (err_buf != NULL && err_buf_len > 0) {
                const char *name = ex.name ? ex.name.UTF8String : "NSException";
                const char *reason = ex.reason ? ex.reason.UTF8String : "unknown";
                snprintf(err_buf, err_buf_len, "SCScreenshotManager exception (%s): %s", name, reason);
            }
            return UNBEZEL_SCK_ERROR;
        }
    }
}
