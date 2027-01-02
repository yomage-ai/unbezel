// macOS NSPasteboard ARC Objective-C bridge and main-thread executor.
//
// Why this bridge exists:
// 1. AppKit's `[NSPasteboard generalPasteboard]` and `[NSPasteboard pasteboardWithName:NSPasteboardNameDrag]`
//    maintain non-thread-safe internal type caches (`-[NSPasteboard _updateTypeCacheIfNeeded]`).
// 2. In GUI mode (`unbezel-app`), CPUI and AppKit directly access `generalPasteboard` and
//    `draggingPasteboard` on the macOS main thread. Running all Unbezel pasteboard operations on
//    the main thread via a cancellable `dispatch_async(dispatch_get_main_queue(), ...)` executor
//    eliminates cross-thread races with both CPUI/AppKit and background workers without ever using
//    `dispatch_sync(dispatch_get_main_queue(), ...)`.
// 3. Explicit PENDING -> RUNNING -> COMPLETED | CANCELLED waiter states ensure pending work is
//    cancelled atomically before starting, and any mutation that already entered RUNNING reconciles
//    its final `changeCount` / file-clipboard lease back to Rust even if the caller timed out.
// 4. Every exported C entrypoint wraps all Objective-C operations (including lazy state init) in
//    `@autoreleasepool` and `@try/@catch`, and unlocks every acquired lock in `@finally`.
#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <dispatch/dispatch.h>

#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef const char *(*PrepareFile)(void *, bool *);
typedef void (*ReleaseFile)(void *);
typedef void (*AppendClipPath)(void *, const char *);
typedef void (*DragRefreshCallback)(uint64_t generation, bool ok, int64_t change_count, bool has_files);
typedef void (*WriteReconcileFn)(void *ctx, bool count_valid, int64_t change_count);
typedef void (*InstallReconcileFn)(void *ctx, bool ok, int64_t change_count);
typedef void (*ReleaseReconcileCtxFn)(void *ctx);
typedef void (*TestPauseHookFn)(void *ctx);

extern bool unbezel_clip_read(NSPasteboard *pb, void *context, AppendClipPath append);
extern bool unbezel_clip_write(NSPasteboard *pb, void *const *contexts, size_t count,
                               PrepareFile prepare, ReleaseFile releaseContext);

enum {
    UNBEZEL_PB_OK = 0,
    UNBEZEL_PB_UNAVAILABLE = 1,
    UNBEZEL_PB_BUSY = 2,
    UNBEZEL_PB_TIMEOUT = 3,
    UNBEZEL_PB_CANCELLED = 4,
    UNBEZEL_PB_NOT_FOUND = 5,
    UNBEZEL_PB_FAILED = 6,
    UNBEZEL_PB_UNCHANGED = 7,
};

typedef enum {
    UNBEZEL_WAITER_PENDING = 0,
    UNBEZEL_WAITER_RUNNING = 1,
    UNBEZEL_WAITER_COMPLETED = 2,
    UNBEZEL_WAITER_CANCELLED = 3,
} UnbezelWaiterState;

static NSLock *g_pb_state_lock = nil;
static NSMutableArray *g_pb_active_waiters = nil;
static id g_pb_terminate_observer = nil;
static _Atomic bool g_pb_main_thread_mode = false;
static _Atomic bool g_pb_shutting_down = false;
static _Atomic int32_t g_pb_provider_depth = 0;

// Test-only hooks for deterministic timeout/reconciliation tests (always NULL in production).
static _Atomic uintptr_t g_pb_test_pause_fn = 0;
static _Atomic uintptr_t g_pb_test_pause_ctx = 0;
static _Atomic uint32_t g_pb_test_timeout_override_ms = 0;
static _Atomic bool g_pb_test_async_on_bg_queue = false;

static void init_pb_state_once(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        g_pb_state_lock = [[NSLock alloc] init];
        g_pb_active_waiters = [[NSMutableArray alloc] init];
    });
}

@class UnbezelPbPromiseBatch;
@class UnbezelPbReconcileBox;

// ARC-owned waiter box: executor blocks write outputs exclusively to properties on this object
// and never dereference caller stack pointers after a timeout or cancellation.
@interface UnbezelPbWaiter : NSObject
@property(nonatomic, strong) NSCondition *cond;
@property(nonatomic) UnbezelWaiterState state;
@property(nonatomic) BOOL callerTimedOut;
@property(nonatomic) int32_t status;
@property(nonatomic) int64_t changeCount;
@property(nonatomic) BOOL countValid;
@property(nonatomic) BOOL changed;
@property(nonatomic) BOOL hasFiles;
@property(nonatomic) BOOL hasPng;
@property(nonatomic) uint64_t pngLen;
@property(nonatomic) BOOL hasText;
@property(nonatomic) uint64_t textLen;
@property(nonatomic, strong) NSData *bytesData;
@property(nonatomic, strong) NSData *tiffData;
@property(nonatomic, strong) NSArray<NSString *> *paths;
@property(nonatomic, strong) UnbezelPbPromiseBatch *promiseBatch;
@property(nonatomic, strong) UnbezelPbReconcileBox *reconcileBox;
@end

@implementation UnbezelPbWaiter
- (instancetype)init {
    self = [super init];
    if (self) {
        _cond = [[NSCondition alloc] init];
        _state = UNBEZEL_WAITER_PENDING;
        _status = UNBEZEL_PB_FAILED;
    }
    return self;
}
@end

// ARC-owned container for Rust `FilePromise` contexts passed into `install_file_promises`.
// Ensures every boxed context is released exactly once even if dispatch is cancelled, timed out,
// or rejected due to re-entrancy before `unbezel_clip_write` takes ownership.
@interface UnbezelPbPromiseBatch : NSObject
@property(nonatomic) void **contexts;
@property(nonatomic) size_t count;
@property(nonatomic) ReleaseFile releaseContext;
@property(nonatomic) BOOL handedOff;
- (void)releaseNow;
@end

@implementation UnbezelPbPromiseBatch
- (void)releaseNow {
    if (!_handedOff && _releaseContext != NULL && _contexts != NULL) {
        for (size_t i = 0; i < _count; i++) {
            _releaseContext(_contexts[i]);
        }
    }
    if (_contexts != NULL) {
        free(_contexts);
        _contexts = NULL;
    }
    _count = 0;
    _releaseContext = NULL;
}

- (void)dealloc {
    [self releaseNow];
}
@end

// ARC-owned container for Rust mutation-reconciliation context (`last_change_count` / `file_lease`).
@interface UnbezelPbReconcileBox : NSObject
@property(nonatomic) void *ctx;
@property(nonatomic) ReleaseReconcileCtxFn releaseFn;
- (void)releaseNow;
@end

@implementation UnbezelPbReconcileBox
- (void)releaseNow {
    if (_releaseFn != NULL && _ctx != NULL) {
        _releaseFn(_ctx);
        _ctx = NULL;
        _releaseFn = NULL;
    }
}

- (void)dealloc {
    [self releaseNow];
}
@end

void unbezel_mac_pb_provider_enter(void) {
    atomic_fetch_add_explicit(&g_pb_provider_depth, 1, memory_order_acq_rel);
}

void unbezel_mac_pb_provider_leave(void) {
    atomic_fetch_sub_explicit(&g_pb_provider_depth, 1, memory_order_acq_rel);
}

bool unbezel_mac_pb_in_provider(void) {
    return atomic_load_explicit(&g_pb_provider_depth, memory_order_acquire) > 0;
}

bool unbezel_mac_pb_is_main_thread_mode(void) {
    return atomic_load_explicit(&g_pb_main_thread_mode, memory_order_acquire);
}

bool unbezel_mac_pb_is_main_thread(void) {
    @autoreleasepool {
        @try {
            return [NSThread isMainThread] ? true : false;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}

void unbezel_mac_pb_free_bytes(uint8_t *ptr) {
    free(ptr);
}

static void cancel_waiters_array(NSArray<UnbezelPbWaiter *> *waiters) {
    for (UnbezelPbWaiter *waiter in waiters) {
        [waiter.cond lock];
        @try {
            if (waiter.state == UNBEZEL_WAITER_PENDING) {
                waiter.state = UNBEZEL_WAITER_CANCELLED;
                waiter.status = UNBEZEL_PB_CANCELLED;
                [waiter.cond signal];
            } else if (waiter.state == UNBEZEL_WAITER_RUNNING) {
                waiter.callerTimedOut = YES;
                [waiter.cond signal];
            }
        } @finally {
            [waiter.cond unlock];
        }
    }
}

void unbezel_mac_pb_shutdown(void) {
    atomic_store_explicit(&g_pb_shutting_down, true, memory_order_release);
    @autoreleasepool {
        @try {
            init_pb_state_once();
            NSArray<UnbezelPbWaiter *> *snapshot = nil;
            [g_pb_state_lock lock];
            @try {
                snapshot = [g_pb_active_waiters copy];
                [g_pb_active_waiters removeAllObjects];
            } @finally {
                [g_pb_state_lock unlock];
            }
            if (snapshot.count > 0) {
                cancel_waiters_array(snapshot);
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

void unbezel_mac_pb_enable_main_thread_mode(void) {
    atomic_store_explicit(&g_pb_shutting_down, false, memory_order_release);
    atomic_store_explicit(&g_pb_main_thread_mode, true, memory_order_release);
    @autoreleasepool {
        @try {
            init_pb_state_once();
            bool need_observer = false;
            [g_pb_state_lock lock];
            @try {
                need_observer = (g_pb_terminate_observer == nil);
            } @finally {
                [g_pb_state_lock unlock];
            }

            if (need_observer) {
                void (^install_observer)(void) = ^{
                    @autoreleasepool {
                        @try {
                            bool still_needed = false;
                            [g_pb_state_lock lock];
                            @try {
                                still_needed = (g_pb_terminate_observer == nil);
                            } @finally {
                                [g_pb_state_lock unlock];
                            }
                            if (!still_needed) {
                                return;
                            }
                            id token = [NSNotificationCenter.defaultCenter
                                addObserverForName:NSApplicationWillTerminateNotification
                                            object:nil
                                             queue:NSOperationQueue.mainQueue
                                        usingBlock:^(NSNotification *note) {
                                            (void)note;
                                            unbezel_mac_pb_shutdown();
                                        }];
                            id duplicate = nil;
                            [g_pb_state_lock lock];
                            @try {
                                if (g_pb_terminate_observer == nil) {
                                    g_pb_terminate_observer = token;
                                } else {
                                    duplicate = token;
                                }
                            } @finally {
                                [g_pb_state_lock unlock];
                            }
                            if (duplicate != nil) {
                                [NSNotificationCenter.defaultCenter removeObserver:duplicate];
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                };
                if ([NSThread isMainThread]) {
                    install_observer();
                } else {
                    dispatch_async(dispatch_get_main_queue(), install_observer);
                }
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

void unbezel_mac_pb_test_reset_mode(void) {
    atomic_store_explicit(&g_pb_main_thread_mode, false, memory_order_release);
    atomic_store_explicit(&g_pb_shutting_down, false, memory_order_release);
    atomic_store_explicit(&g_pb_test_pause_fn, 0, memory_order_release);
    atomic_store_explicit(&g_pb_test_pause_ctx, 0, memory_order_release);
    atomic_store_explicit(&g_pb_test_timeout_override_ms, 0, memory_order_release);
    atomic_store_explicit(&g_pb_test_async_on_bg_queue, false, memory_order_release);
    @autoreleasepool {
        @try {
            init_pb_state_once();
            NSArray<UnbezelPbWaiter *> *snapshot = nil;
            [g_pb_state_lock lock];
            @try {
                snapshot = [g_pb_active_waiters copy];
                [g_pb_active_waiters removeAllObjects];
            } @finally {
                [g_pb_state_lock unlock];
            }
            if (snapshot.count > 0) {
                cancel_waiters_array(snapshot);
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

size_t unbezel_mac_pb_test_active_waiter_count(void) {
    @autoreleasepool {
        @try {
            init_pb_state_once();
            size_t count = 0;
            [g_pb_state_lock lock];
            @try {
                count = (size_t)g_pb_active_waiters.count;
            } @finally {
                [g_pb_state_lock unlock];
            }
            return count;
        } @catch (NSException *ex) {
            (void)ex;
            return 0;
        }
    }
}

void unbezel_mac_pb_test_configure_async_pause(
    bool async_on_bg_queue,
    uint32_t timeout_override_ms,
    TestPauseHookFn pause_fn,
    void *pause_ctx
) {
    atomic_store_explicit(&g_pb_test_async_on_bg_queue, async_on_bg_queue, memory_order_release);
    atomic_store_explicit(&g_pb_test_timeout_override_ms, timeout_override_ms, memory_order_release);
    atomic_store_explicit(&g_pb_test_pause_fn, (uintptr_t)pause_fn, memory_order_release);
    atomic_store_explicit(&g_pb_test_pause_ctx, (uintptr_t)pause_ctx, memory_order_release);
}

static void maybe_invoke_test_pause_hook(void) {
    uintptr_t fn_raw = atomic_load_explicit(&g_pb_test_pause_fn, memory_order_acquire);
    if (fn_raw != 0) {
        TestPauseHookFn fn = (TestPauseHookFn)fn_raw;
        void *ctx = (void *)atomic_load_explicit(&g_pb_test_pause_ctx, memory_order_acquire);
        fn(ctx);
    }
}

// Resolves the target pasteboard strictly inside the serialized/main-thread executor.
static NSPasteboard *resolve_target_pasteboard(void *test_pb, bool is_drag) {
    if (test_pb != NULL) {
        return (__bridge NSPasteboard *)test_pb;
    }
    if (is_drag) {
        return [NSPasteboard pasteboardWithName:NSPasteboardNameDrag];
    }
    return [NSPasteboard generalPasteboard];
}

static bool pasteboard_types_have_files(NSArray<NSPasteboardType> *types) {
    if (types == nil) {
        return false;
    }
    if ([types containsObject:NSPasteboardTypeFileURL]) {
        return true;
    }
    if ([types containsObject:@"NSFilenamesPboardType"] ||
        [types containsObject:@"com.apple.pasteboard.promised-file-url"]) {
        return true;
    }
    return false;
}

// Extracts PNG bytes from the pasteboard, falling back to `NSPasteboardTypeTIFF` -> PNG when no
// file URLs are present (Finder attaches a file-icon TIFF alongside `public.file-url`, whereas
// macOS screenshot tools, WeChat, and Feishu provide explicit `public.png` or standalone `public.tiff`).
// Captures raw PNG or raw TIFF bytes inside the pasteboard executor without doing any expensive
// image decoding or PNG re-encoding on the macOS main thread.
static void capture_raw_image_on_executor(
    NSPasteboard *pb,
    NSArray<NSPasteboardType> *types,
    bool has_files,
    UnbezelPbWaiter *out
) {
    if (pb == nil || types == nil || out == nil) {
        return;
    }
    if ([types containsObject:NSPasteboardTypePNG]) {
        NSData *png = [pb dataForType:NSPasteboardTypePNG];
        if (png != nil && png.length > 0) {
            out.bytesData = png;
            return;
        }
    }
    if (!has_files && [types containsObject:NSPasteboardTypeTIFF]) {
        NSData *tiff = [pb dataForType:NSPasteboardTypeTIFF];
        // Bound raw TIFF decode input at 64 MiB so malformed huge buffers cannot exhaust memory.
        if (tiff != nil && tiff.length > 0 && tiff.length <= (64u * 1024u * 1024u)) {
            out.tiffData = tiff;
        }
    }
}

// Converts raw TIFF screenshot bytes to PNG via thread-safe CoreGraphics / ImageIO completely off
// the macOS main thread (no AppKit calls).
static NSData *convert_tiff_to_png_off_main_thread(NSData *tiff) {
    if (tiff == nil || tiff.length == 0 || tiff.length > (64u * 1024u * 1024u)) {
        return nil;
    }
    CGImageSourceRef src = CGImageSourceCreateWithData((__bridge CFDataRef)tiff, NULL);
    if (src == NULL) {
        return nil;
    }
    NSData *result = nil;
    CGImageRef image = NULL;
    CGImageDestinationRef dest = NULL;
    @try {
        CFDictionaryRef props = CGImageSourceCopyPropertiesAtIndex(src, 0, NULL);
        NSInteger width = 0;
        NSInteger height = 0;
        if (props != NULL) {
            CFNumberRef wNum = CFDictionaryGetValue(props, kCGImagePropertyPixelWidth);
            CFNumberRef hNum = CFDictionaryGetValue(props, kCGImagePropertyPixelHeight);
            if (wNum != NULL) {
                CFNumberGetValue(wNum, kCFNumberNSIntegerType, &width);
            }
            if (hNum != NULL) {
                CFNumberGetValue(hNum, kCFNumberNSIntegerType, &height);
            }
            CFRelease(props);
        }
        if (width <= 0 || height <= 0 || width > 16384 || height > 16384) {
            image = CGImageSourceCreateImageAtIndex(src, 0, NULL);
            if (image != NULL) {
                size_t iw = CGImageGetWidth(image);
                size_t ih = CGImageGetHeight(image);
                if (iw == 0 || ih == 0 || iw > 16384 || ih > 16384) {
                    CGImageRelease(image);
                    image = NULL;
                }
            }
        } else {
            image = CGImageSourceCreateImageAtIndex(src, 0, NULL);
        }
        if (image != NULL) {
            NSMutableData *pngBuf = [NSMutableData data];
            CFStringRef pngType = (__bridge CFStringRef)UTTypePNG.identifier;
            dest = CGImageDestinationCreateWithData((__bridge CFMutableDataRef)pngBuf, pngType, 1, NULL);
            if (dest != NULL) {
                CGImageDestinationAddImage(dest, image, NULL);
                if (CGImageDestinationFinalize(dest) && pngBuf.length > 0) {
                    result = pngBuf;
                }
            }
        }
    } @finally {
        if (dest != NULL) {
            CFRelease(dest);
        }
        if (image != NULL) {
            CGImageRelease(image);
        }
        CFRelease(src);
    }
    return result;
}

static void collect_clip_path_into_array(void *context, const char *path) {
    if (context == NULL || path == NULL) {
        return;
    }
    NSMutableArray<NSString *> *paths = (__bridge NSMutableArray<NSString *> *)context;
    NSString *str = [NSString stringWithUTF8String:path];
    if (str != nil) {
        [paths addObject:str];
    }
}

// Executes `work` inside the appropriate execution boundary with an explicit
// PENDING -> RUNNING -> COMPLETED | CANCELLED state machine:
// - Pending work is cancelled atomically before starting so timed-out/cancelled pending writes
//   never touch the pasteboard.
// - If work already transitioned to RUNNING before a timeout, it runs to completion and invokes
//   `on_reconcile` so Rust state (`last_change_count`, `file_lease`) is always reconciled.
static int32_t run_on_pb_executor(
    bool is_private_test_pb,
    uint32_t timeout_ms,
    UnbezelPbWaiter *waiter,
    int32_t (^work)(UnbezelPbWaiter *out),
    void (^on_reconcile)(UnbezelPbWaiter *out, int32_t st)
) {
    init_pb_state_once();
    bool test_bg_async = is_private_test_pb &&
                         atomic_load_explicit(&g_pb_test_async_on_bg_queue, memory_order_acquire);
    bool main_mode =
        atomic_load_explicit(&g_pb_main_thread_mode, memory_order_acquire) && !is_private_test_pb;
    bool shutting_down = atomic_load_explicit(&g_pb_shutting_down, memory_order_acquire);

    if (main_mode && shutting_down) {
        [waiter.promiseBatch releaseNow];
        [waiter.reconcileBox releaseNow];
        waiter.promiseBatch = nil;
        waiter.reconcileBox = nil;
        return UNBEZEL_PB_CANCELLED;
    }
    if (unbezel_mac_pb_in_provider()) {
        [waiter.promiseBatch releaseNow];
        [waiter.reconcileBox releaseNow];
        waiter.promiseBatch = nil;
        waiter.reconcileBox = nil;
        return UNBEZEL_PB_BUSY;
    }

    if (!test_bg_async && (!main_mode || [NSThread isMainThread])) {
        @autoreleasepool {
            @try {
                if (unbezel_mac_pb_in_provider()) {
                    [waiter.promiseBatch releaseNow];
                    [waiter.reconcileBox releaseNow];
                    waiter.promiseBatch = nil;
                    waiter.reconcileBox = nil;
                    return UNBEZEL_PB_BUSY;
                }
                waiter.state = UNBEZEL_WAITER_RUNNING;
                int32_t st = work(waiter);
                waiter.status = st;
                waiter.state = UNBEZEL_WAITER_COMPLETED;
                if (on_reconcile != nil) {
                    on_reconcile(waiter, st);
                }
                [waiter.promiseBatch releaseNow];
                [waiter.reconcileBox releaseNow];
                waiter.promiseBatch = nil;
                waiter.reconcileBox = nil;
                return st;
            } @catch (NSException *ex) {
                (void)ex;
                waiter.status = UNBEZEL_PB_FAILED;
                waiter.state = UNBEZEL_WAITER_COMPLETED;
                [waiter.promiseBatch releaseNow];
                [waiter.reconcileBox releaseNow];
                waiter.promiseBatch = nil;
                waiter.reconcileBox = nil;
                return UNBEZEL_PB_FAILED;
            }
        }
    }

    uint32_t override_ms = atomic_load_explicit(&g_pb_test_timeout_override_ms, memory_order_acquire);
    uint32_t effective_timeout_ms = (override_ms > 0) ? override_ms : timeout_ms;

    [g_pb_state_lock lock];
    @try {
        if (main_mode && atomic_load_explicit(&g_pb_shutting_down, memory_order_acquire)) {
            [waiter.promiseBatch releaseNow];
            [waiter.reconcileBox releaseNow];
            waiter.promiseBatch = nil;
            waiter.reconcileBox = nil;
            return UNBEZEL_PB_CANCELLED;
        }
        [g_pb_active_waiters addObject:waiter];
    } @finally {
        [g_pb_state_lock unlock];
    }

    dispatch_queue_t target_queue =
        test_bg_async ? dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0)
                      : dispatch_get_main_queue();

    dispatch_async(target_queue, ^{
        @autoreleasepool {
            @try {
                BOOL should_run = NO;
                [waiter.cond lock];
                @try {
                    if (waiter.state == UNBEZEL_WAITER_PENDING) {
                        waiter.state = UNBEZEL_WAITER_RUNNING;
                        should_run = YES;
                    }
                } @finally {
                    [waiter.cond unlock];
                }
                if (!should_run) {
                    return;
                }

                bool stopping =
                    main_mode && atomic_load_explicit(&g_pb_shutting_down, memory_order_acquire);
                int32_t st = UNBEZEL_PB_FAILED;
                if (stopping) {
                    st = UNBEZEL_PB_CANCELLED;
                } else if (unbezel_mac_pb_in_provider()) {
                    st = UNBEZEL_PB_BUSY;
                } else {
                    st = work(waiter);
                }

                if (on_reconcile != nil && st != UNBEZEL_PB_CANCELLED && st != UNBEZEL_PB_BUSY) {
                    on_reconcile(waiter, st);
                }
                [waiter.promiseBatch releaseNow];
                [waiter.reconcileBox releaseNow];
                waiter.promiseBatch = nil;
                waiter.reconcileBox = nil;

                [waiter.cond lock];
                @try {
                    waiter.status = st;
                    waiter.state = UNBEZEL_WAITER_COMPLETED;
                    [waiter.cond signal];
                } @finally {
                    [waiter.cond unlock];
                }
            } @catch (NSException *ex) {
                (void)ex;
                [waiter.promiseBatch releaseNow];
                [waiter.reconcileBox releaseNow];
                waiter.promiseBatch = nil;
                waiter.reconcileBox = nil;
                [waiter.cond lock];
                @try {
                    waiter.status = UNBEZEL_PB_FAILED;
                    waiter.state = UNBEZEL_WAITER_COMPLETED;
                    [waiter.cond signal];
                } @finally {
                    [waiter.cond unlock];
                }
            }
        }
    });

    NSDate *deadline =
        [NSDate dateWithTimeIntervalSinceNow:((double)effective_timeout_ms) / 1000.0];
    int32_t final_status = UNBEZEL_PB_TIMEOUT;
    BOOL cancelled_before_start = NO;
    [waiter.cond lock];
    @try {
        while (waiter.state != UNBEZEL_WAITER_COMPLETED &&
               waiter.state != UNBEZEL_WAITER_CANCELLED &&
               !waiter.callerTimedOut) {
            if (![waiter.cond waitUntilDate:deadline]) {
                break;
            }
        }
        if (waiter.state == UNBEZEL_WAITER_COMPLETED) {
            final_status = waiter.status;
        } else if (waiter.state == UNBEZEL_WAITER_CANCELLED) {
            final_status = waiter.status;
            cancelled_before_start = YES;
        } else if (waiter.state == UNBEZEL_WAITER_PENDING) {
            // Cancel atomically before the block starts: `work` is guaranteed never to run.
            waiter.state = UNBEZEL_WAITER_CANCELLED;
            waiter.status = UNBEZEL_PB_TIMEOUT;
            final_status = UNBEZEL_PB_TIMEOUT;
            cancelled_before_start = YES;
        } else {
            // Already RUNNING: mark timed out; `on_reconcile` will synchronize Rust state once
            // the in-progress native operation finishes.
            waiter.callerTimedOut = YES;
            final_status = atomic_load_explicit(&g_pb_shutting_down, memory_order_acquire)
                               ? UNBEZEL_PB_CANCELLED
                               : UNBEZEL_PB_TIMEOUT;
        }
    } @finally {
        [waiter.cond unlock];
    }

    if (cancelled_before_start) {
        // Release owned Rust contexts immediately even if the main queue never drains again
        // (e.g., during application termination or in a headless test without a RunLoop).
        [waiter.promiseBatch releaseNow];
        [waiter.reconcileBox releaseNow];
        waiter.promiseBatch = nil;
        waiter.reconcileBox = nil;
    }

    [g_pb_state_lock lock];
    @try {
        [g_pb_active_waiters removeObjectIdenticalTo:waiter];
    } @finally {
        [g_pb_state_lock unlock];
    }

    return final_status;
}

int32_t unbezel_mac_pb_change_count(void *test_pb, int64_t *out_count) {
    @autoreleasepool {
        @try {
            if (out_count == NULL) {
                return UNBEZEL_PB_FAILED;
            }
            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                test_pb != NULL, 1500, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    out.changeCount = (int64_t)pb.changeCount;
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK) {
                *out_count = waiter.changeCount;
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_read_meta(
    void *test_pb,
    int64_t last_seen_count,
    bool has_last_seen,
    int64_t *out_count,
    bool *out_changed,
    bool *out_has_png,
    uint64_t *out_png_len,
    uint8_t **out_png_buf,
    size_t *out_png_buf_len,
    bool *out_has_text,
    uint64_t *out_text_len
) {
    @autoreleasepool {
        @try {
            if (!out_count || !out_changed || !out_has_png || !out_png_len || !out_has_text ||
                !out_text_len) {
                return UNBEZEL_PB_FAILED;
            }
            if (out_png_buf) {
                *out_png_buf = NULL;
            }
            if (out_png_buf_len) {
                *out_png_buf_len = 0;
            }
            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                test_pb != NULL, 2000, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    int64_t count = (int64_t)pb.changeCount;
                    out.changeCount = count;
                    if (has_last_seen && count == last_seen_count) {
                        out.changed = NO;
                        return UNBEZEL_PB_OK;
                    }
                    out.changed = YES;

                    NSArray<NSPasteboardType> *types = pb.types;
                    if (types == nil) {
                        return UNBEZEL_PB_OK;
                    }
                    bool has_files = pasteboard_types_have_files(types);
                    capture_raw_image_on_executor(pb, types, has_files, out);
                    if (!has_files && [types containsObject:NSPasteboardTypeString]) {
                        NSString *str = [pb stringForType:NSPasteboardTypeString];
                        if (str != nil) {
                            NSUInteger utf8_len =
                                [str lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
                            if (utf8_len > 0) {
                                out.hasText = YES;
                                out.textLen = (uint64_t)utf8_len;
                            }
                        }
                    }
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK) {
                NSData *pngData = waiter.bytesData;
                if (pngData == nil && waiter.tiffData != nil) {
                    // Off-main-thread TIFF -> PNG conversion via ImageIO.
                    pngData = convert_tiff_to_png_off_main_thread(waiter.tiffData);
                }
                if (pngData != nil && pngData.length > 0) {
                    waiter.hasPng = YES;
                    waiter.pngLen = (uint64_t)pngData.length;
                    if (out_png_buf != NULL && out_png_buf_len != NULL) {
                        uint8_t *copy = (uint8_t *)malloc(pngData.length);
                        if (copy != NULL) {
                            memcpy(copy, pngData.bytes, pngData.length);
                            *out_png_buf = copy;
                            *out_png_buf_len = (size_t)pngData.length;
                        }
                    }
                }
                *out_count = waiter.changeCount;
                *out_changed = waiter.changed ? true : false;
                *out_has_png = waiter.hasPng ? true : false;
                *out_png_len = waiter.pngLen;
                *out_has_text = waiter.hasText ? true : false;
                *out_text_len = waiter.textLen;
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_read_bytes(
    void *test_pb,
    bool is_png,
    int64_t *out_count,
    uint8_t **out_buf,
    size_t *out_len
) {
    @autoreleasepool {
        @try {
            if (out_buf == NULL || out_len == NULL) {
                return UNBEZEL_PB_FAILED;
            }
            *out_buf = NULL;
            *out_len = 0;
            if (out_count != NULL) {
                *out_count = 0;
            }

            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                test_pb != NULL, 2500, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    out.changeCount = (int64_t)pb.changeCount;
                    if (is_png) {
                        NSArray<NSPasteboardType> *types = pb.types;
                        bool has_files = pasteboard_types_have_files(types);
                        capture_raw_image_on_executor(pb, types, has_files, out);
                        if (out.bytesData == nil && out.tiffData == nil) {
                            return UNBEZEL_PB_NOT_FOUND;
                        }
                    } else {
                        NSString *str = [pb stringForType:NSPasteboardTypeString];
                        if (str == nil) {
                            return UNBEZEL_PB_NOT_FOUND;
                        }
                        NSData *data = [str dataUsingEncoding:NSUTF8StringEncoding];
                        if (data == nil) {
                            return UNBEZEL_PB_FAILED;
                        }
                        out.bytesData = data;
                    }
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK) {
                NSData *finalData = waiter.bytesData;
                if (is_png && finalData == nil && waiter.tiffData != nil) {
                    // Off-main-thread TIFF -> PNG conversion via ImageIO.
                    finalData = convert_tiff_to_png_off_main_thread(waiter.tiffData);
                    if (finalData == nil) {
                        return UNBEZEL_PB_NOT_FOUND;
                    }
                }
                if (out_count != NULL) {
                    *out_count = waiter.changeCount;
                }
                if (finalData != nil) {
                    NSUInteger len = finalData.length;
                    if (len > 0) {
                        uint8_t *copy = (uint8_t *)malloc(len);
                        if (copy == NULL) {
                            return UNBEZEL_PB_FAILED;
                        }
                        memcpy(copy, finalData.bytes, len);
                        *out_buf = copy;
                        *out_len = (size_t)len;
                    }
                }
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_write_bytes(
    void *test_pb,
    bool is_png,
    const uint8_t *bytes,
    size_t len,
    void *reconcile_ctx,
    WriteReconcileFn on_reconcile,
    ReleaseReconcileCtxFn release_ctx
) {
    @autoreleasepool {
        bool reconcileOwned = false;
        @try {
            UnbezelPbReconcileBox *reconcileBox = [[UnbezelPbReconcileBox alloc] init];
            reconcileBox.ctx = reconcile_ctx;
            reconcileBox.releaseFn = release_ctx;
            reconcileOwned = true;
            NSData *inputData = (len > 0 && bytes != NULL)
                                    ? [NSData dataWithBytes:bytes length:len]
                                    : [NSData data];
            if (inputData == nil) {
                return UNBEZEL_PB_FAILED;
            }

            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            waiter.reconcileBox = reconcileBox;
            return run_on_pb_executor(
                test_pb != NULL, 2000, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    maybe_invoke_test_pause_hook();
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    [pb prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];

                    BOOL ok = NO;
                    if (is_png) {
                        ok = [pb setData:inputData forType:NSPasteboardTypePNG];
                    } else {
                        NSString *str = [[NSString alloc] initWithData:inputData
                                                              encoding:NSUTF8StringEncoding];
                        if (str != nil) {
                            ok = [pb setString:str forType:NSPasteboardTypeString];
                        }
                    }
                    out.changeCount = (int64_t)pb.changeCount;
                    out.countValid = YES;
                    return ok ? UNBEZEL_PB_OK : UNBEZEL_PB_FAILED;
                },
                ^(UnbezelPbWaiter *out, int32_t st) {
                    (void)st;
                    if (on_reconcile != NULL && out.countValid && out.reconcileBox != nil) {
                        on_reconcile(out.reconcileBox.ctx, true, out.changeCount);
                    }
                });
        } @catch (NSException *ex) {
            (void)ex;
            if (!reconcileOwned && reconcile_ctx != NULL && release_ctx != NULL) {
                release_ctx(reconcile_ctx);
            }
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_write_sensitive_text(
    void *test_pb,
    const uint8_t *utf8,
    size_t len,
    void *reconcile_ctx,
    WriteReconcileFn on_reconcile,
    ReleaseReconcileCtxFn release_ctx
) {
    @autoreleasepool {
        bool reconcileOwned = false;
        @try {
            UnbezelPbReconcileBox *reconcileBox = [[UnbezelPbReconcileBox alloc] init];
            reconcileBox.ctx = reconcile_ctx;
            reconcileBox.releaseFn = release_ctx;
            reconcileOwned = true;
            NSData *inputData = (len > 0 && utf8 != NULL)
                                    ? [NSData dataWithBytes:utf8 length:len]
                                    : [NSData data];
            if (inputData == nil) {
                return UNBEZEL_PB_FAILED;
            }

            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            waiter.reconcileBox = reconcileBox;
            return run_on_pb_executor(
                test_pb != NULL, 2000, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    maybe_invoke_test_pause_hook();
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    [pb prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];

                    NSString *str = [[NSString alloc] initWithData:inputData
                                                          encoding:NSUTF8StringEncoding];
                    BOOL ok = (str != nil) && [pb setString:str forType:NSPasteboardTypeString];
                    if (ok) {
                        NSData *empty = [NSData data];
                        for (NSString *marker in @[
                                 @"org.nspasteboard.TransientType",
                                 @"org.nspasteboard.ConcealedType",
                             ]) {
                            [pb addTypes:@[marker] owner:nil];
                            [pb setData:empty forType:marker];
                        }
                    }
                    out.changeCount = (int64_t)pb.changeCount;
                    out.countValid = YES;
                    return ok ? UNBEZEL_PB_OK : UNBEZEL_PB_FAILED;
                },
                ^(UnbezelPbWaiter *out, int32_t st) {
                    (void)st;
                    if (on_reconcile != NULL && out.countValid && out.reconcileBox != nil) {
                        on_reconcile(out.reconcileBox.ctx, true, out.changeCount);
                    }
                });
        } @catch (NSException *ex) {
            (void)ex;
            if (!reconcileOwned && reconcile_ctx != NULL && release_ctx != NULL) {
                release_ctx(reconcile_ctx);
            }
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_read_files(
    void *test_pb,
    void *ctx,
    AppendClipPath append
) {
    @autoreleasepool {
        @try {
            if (append == NULL) {
                return UNBEZEL_PB_FAILED;
            }
            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                test_pb != NULL, 2000, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    NSMutableArray<NSString *> *paths = [NSMutableArray array];
                    if (!unbezel_clip_read(pb, (__bridge void *)paths,
                                           collect_clip_path_into_array)) {
                        return UNBEZEL_PB_FAILED;
                    }
                    out.paths = paths;
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK && waiter.paths != nil) {
                for (NSString *path in waiter.paths) {
                    const char *rep = path.fileSystemRepresentation;
                    if (rep != NULL) {
                        append(ctx, rep);
                    }
                }
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_install_file_promises(
    void *test_pb,
    int64_t expected,
    void *const *contexts,
    size_t count,
    PrepareFile prepare,
    ReleaseFile releaseContext,
    void *reconcile_ctx,
    InstallReconcileFn on_reconcile,
    ReleaseReconcileCtxFn release_reconcile_ctx
) {
    @autoreleasepool {
        bool reconcileOwned = false;
        bool batchOwned = false;
        void **copied = NULL;
        @try {
            UnbezelPbReconcileBox *reconcileBox = [[UnbezelPbReconcileBox alloc] init];
            reconcileBox.ctx = reconcile_ctx;
            reconcileBox.releaseFn = release_reconcile_ctx;
            reconcileOwned = true;
            if (count == 0 || contexts == NULL || prepare == NULL || releaseContext == NULL) {
                if (releaseContext != NULL && contexts != NULL) {
                    for (size_t i = 0; i < count; i++) {
                        releaseContext(contexts[i]);
                    }
                }
                return UNBEZEL_PB_FAILED;
            }

            copied = (void **)malloc(count * sizeof(void *));
            if (copied == NULL) {
                for (size_t i = 0; i < count; i++) {
                    releaseContext(contexts[i]);
                }
                return UNBEZEL_PB_FAILED;
            }
            memcpy(copied, contexts, count * sizeof(void *));

            UnbezelPbPromiseBatch *batch = [[UnbezelPbPromiseBatch alloc] init];
            batch.contexts = copied;
            batch.count = count;
            batch.releaseContext = releaseContext;
            batch.handedOff = NO;
            batchOwned = true;

            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            waiter.promiseBatch = batch;
            waiter.reconcileBox = reconcileBox;
            return run_on_pb_executor(
                test_pb != NULL, 2000, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    maybe_invoke_test_pause_hook();
                    NSPasteboard *pb = resolve_target_pasteboard(test_pb, false);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    // Check ownership on the same serialized AppKit turn as the write.
                    // A slow download must never replace a subsequent user copy.
                    if (expected != INT64_MIN && pb.changeCount != expected) {
                        return UNBEZEL_PB_FAILED;
                    }
                    UnbezelPbPromiseBatch *b = out.promiseBatch;
                    if (b == nil) {
                        return UNBEZEL_PB_FAILED;
                    }
                    b.handedOff = YES;
                    if (!unbezel_clip_write(pb, b.contexts, b.count, prepare, releaseContext)) {
                        return UNBEZEL_PB_FAILED;
                    }
                    out.changeCount = (int64_t)pb.changeCount;
                    out.countValid = YES;
                    return UNBEZEL_PB_OK;
                },
                ^(UnbezelPbWaiter *out, int32_t st) {
                    if (on_reconcile != NULL && st == UNBEZEL_PB_OK && out.countValid &&
                        out.reconcileBox != nil) {
                        on_reconcile(out.reconcileBox.ctx, true, out.changeCount);
                    }
                });
        } @catch (NSException *ex) {
            (void)ex;
            if (!batchOwned) {
                if (copied != NULL) {
                    free(copied);
                }
                if (releaseContext != NULL && contexts != NULL) {
                    for (size_t i = 0; i < count; i++) {
                        releaseContext(contexts[i]);
                    }
                }
            }
            if (!reconcileOwned && reconcile_ctx != NULL && release_reconcile_ctx != NULL) {
                release_reconcile_ctx(reconcile_ctx);
            }
            return UNBEZEL_PB_FAILED;
        }
    }
}

int32_t unbezel_mac_pb_drag_snapshot(
    int64_t *out_count,
    bool *out_has_files,
    uint32_t timeout_ms
) {
    @autoreleasepool {
        @try {
            if (out_count == NULL || out_has_files == NULL) {
                return UNBEZEL_PB_FAILED;
            }
            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                false, timeout_ms, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(NULL, true);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    out.changeCount = (int64_t)pb.changeCount;
                    out.hasFiles = pasteboard_types_have_files(pb.types) ? YES : NO;
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK) {
                *out_count = waiter.changeCount;
                *out_has_files = waiter.hasFiles ? true : false;
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

void unbezel_mac_pb_drag_refresh_async(uint64_t generation, DragRefreshCallback on_done) {
    @autoreleasepool {
        @try {
            init_pb_state_once();
            if (on_done == NULL) {
                return;
            }
            dispatch_async(dispatch_get_main_queue(), ^{
                @autoreleasepool {
                    bool ok = false;
                    int64_t count = 0;
                    bool has_files = false;
                    @try {
                        bool stopping =
                            atomic_load_explicit(&g_pb_shutting_down, memory_order_acquire);
                        if (!stopping && !unbezel_mac_pb_in_provider()) {
                            NSPasteboard *pb = resolve_target_pasteboard(NULL, true);
                            if (pb != nil) {
                                count = (int64_t)pb.changeCount;
                                has_files = pasteboard_types_have_files(pb.types);
                                ok = true;
                            }
                        }
                    } @catch (NSException *ex) {
                        (void)ex;
                        ok = false;
                    }
                    on_done(generation, ok, count, has_files);
                }
            });
        } @catch (NSException *ex) {
            (void)ex;
            if (on_done != NULL) {
                on_done(generation, false, 0, false);
            }
        }
    }
}

int32_t unbezel_mac_pb_read_drag_files(void *ctx, AppendClipPath append) {
    @autoreleasepool {
        @try {
            if (append == NULL) {
                return UNBEZEL_PB_FAILED;
            }
            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                false, 250, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(NULL, true);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    NSMutableArray<NSString *> *paths = [NSMutableArray array];
                    if (!unbezel_clip_read(pb, (__bridge void *)paths,
                                           collect_clip_path_into_array)) {
                        return UNBEZEL_PB_FAILED;
                    }
                    out.paths = paths;
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK && waiter.paths != nil) {
                for (NSString *path in waiter.paths) {
                    const char *rep = path.fileSystemRepresentation;
                    if (rep != NULL) {
                        append(ctx, rep);
                    }
                }
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

// Atomically validates that `NSPasteboardNameDrag.changeCount != baseline`, confirms file types,
// and reads the file URLs in one single main-thread/locked snapshot.
int32_t unbezel_mac_pb_read_drag_if_changed(
    int64_t baseline,
    int64_t *out_count,
    bool *out_has_files,
    void *ctx,
    AppendClipPath append
) {
    @autoreleasepool {
        @try {
            if (out_count == NULL || out_has_files == NULL || append == NULL) {
                return UNBEZEL_PB_FAILED;
            }
            UnbezelPbWaiter *waiter = [[UnbezelPbWaiter alloc] init];
            int32_t st = run_on_pb_executor(
                false, 250, waiter,
                ^int32_t(UnbezelPbWaiter *out) {
                    NSPasteboard *pb = resolve_target_pasteboard(NULL, true);
                    if (pb == nil) {
                        return UNBEZEL_PB_UNAVAILABLE;
                    }
                    int64_t count = (int64_t)pb.changeCount;
                    bool has_files = pasteboard_types_have_files(pb.types);
                    out.changeCount = count;
                    out.hasFiles = has_files ? YES : NO;
                    if (count == baseline || !has_files) {
                        return UNBEZEL_PB_UNCHANGED;
                    }
                    NSMutableArray<NSString *> *paths = [NSMutableArray array];
                    if (!unbezel_clip_read(pb, (__bridge void *)paths,
                                           collect_clip_path_into_array)) {
                        return UNBEZEL_PB_FAILED;
                    }
                    out.paths = paths;
                    return UNBEZEL_PB_OK;
                },
                nil);
            if (st == UNBEZEL_PB_OK || st == UNBEZEL_PB_UNCHANGED) {
                *out_count = waiter.changeCount;
                *out_has_files = waiter.hasFiles ? true : false;
            }
            if (st == UNBEZEL_PB_OK && waiter.paths != nil) {
                for (NSString *path in waiter.paths) {
                    const char *rep = path.fileSystemRepresentation;
                    if (rep != NULL) {
                        append(ctx, rep);
                    }
                }
            }
            return st;
        } @catch (NSException *ex) {
            (void)ex;
            return UNBEZEL_PB_FAILED;
        }
    }
}

// ============================================================================
// Private unique-pasteboard helpers used exclusively by Rust `#[cfg(test)]`.
// ============================================================================

void *unbezel_mac_pb_test_create_unique(void) {
    @autoreleasepool {
        @try {
            NSPasteboard *pb = [NSPasteboard pasteboardWithUniqueName];
            if (pb == nil) {
                return NULL;
            }
            return (__bridge_retained void *)pb;
        } @catch (NSException *ex) {
            (void)ex;
            return NULL;
        }
    }
}

void *unbezel_mac_pb_test_retain(void *raw_pb) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL) {
                return NULL;
            }
            NSPasteboard *pb = (__bridge NSPasteboard *)raw_pb;
            return (__bridge_retained void *)pb;
        } @catch (NSException *ex) {
            (void)ex;
            return NULL;
        }
    }
}

void unbezel_mac_pb_test_release(void *raw_pb, bool release_globally) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL) {
                return;
            }
            NSPasteboard *pb = (__bridge_transfer NSPasteboard *)raw_pb;
            if (release_globally) {
                [pb releaseGlobally];
            }
            pb = nil;
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

bool unbezel_mac_pb_test_has_file_url_data(void *raw_pb) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL) {
                return false;
            }
            NSPasteboard *pb = (__bridge NSPasteboard *)raw_pb;
            return [pb dataForType:NSPasteboardTypeFileURL] != nil;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}

bool unbezel_mac_pb_test_contains_type(void *raw_pb, const char *uti_utf8) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL || uti_utf8 == NULL) {
                return false;
            }
            NSPasteboard *pb = (__bridge NSPasteboard *)raw_pb;
            NSString *uti = [NSString stringWithUTF8String:uti_utf8];
            if (uti == nil) {
                return false;
            }
            return [pb.types containsObject:uti] ? true : false;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}

bool unbezel_mac_pb_test_write_file_and_filename(
    void *raw_pb,
    const char *uti_utf8,
    const uint8_t *payload,
    size_t payload_len,
    const char *filename_utf8
) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL || uti_utf8 == NULL || filename_utf8 == NULL) {
                return false;
            }
            NSPasteboard *pb = (__bridge NSPasteboard *)raw_pb;
            NSString *uti = [NSString stringWithUTF8String:uti_utf8];
            NSString *name = [NSString stringWithUTF8String:filename_utf8];
            if (uti == nil || name == nil) {
                return false;
            }
            [pb clearContents];
            if (![pb setString:name forType:NSPasteboardTypeString]) {
                return false;
            }
            [pb addTypes:@[uti] owner:nil];
            NSData *data = (payload_len > 0 && payload != NULL)
                               ? [NSData dataWithBytes:payload length:payload_len]
                               : [NSData data];
            return [pb setData:data forType:uti] ? true : false;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}

bool unbezel_mac_pb_test_write_tiff_from_png(
    void *raw_pb,
    const uint8_t *png_bytes,
    size_t png_len,
    bool also_add_file_url
) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL || png_bytes == NULL || png_len == 0) {
                return false;
            }
            NSPasteboard *pb = (__bridge NSPasteboard *)raw_pb;
            NSData *pngData = [NSData dataWithBytes:png_bytes length:png_len];
            NSBitmapImageRep *rep = [NSBitmapImageRep imageRepWithData:pngData];
            NSData *tiffData = (rep != nil) ? [rep TIFFRepresentation] : nil;
            if (tiffData == nil || tiffData.length == 0) {
                return false;
            }
            [pb clearContents];
            if (![pb setData:tiffData forType:NSPasteboardTypeTIFF]) {
                return false;
            }
            if (also_add_file_url) {
                [pb addTypes:@[NSPasteboardTypeFileURL, NSPasteboardTypeString] owner:nil];
                NSData *urlData = [@"file:///tmp/demo.pdf" dataUsingEncoding:NSUTF8StringEncoding];
                [pb setData:urlData forType:NSPasteboardTypeFileURL];
                [pb setString:@"demo.pdf" forType:NSPasteboardTypeString];
            }
            return true;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}

bool unbezel_mac_pb_test_write_png_and_file_url(
    void *raw_pb,
    const uint8_t *png_bytes,
    size_t png_len,
    const char *file_url_utf8
) {
    @autoreleasepool {
        @try {
            if (raw_pb == NULL || png_bytes == NULL || png_len == 0 || file_url_utf8 == NULL) {
                return false;
            }
            NSPasteboard *pb = (__bridge NSPasteboard *)raw_pb;
            NSData *pngData = [NSData dataWithBytes:png_bytes length:png_len];
            NSString *urlStr = [NSString stringWithUTF8String:file_url_utf8];
            NSData *urlData = [urlStr dataUsingEncoding:NSUTF8StringEncoding];
            if (urlData == nil) {
                return false;
            }
            [pb clearContents];
            if (![pb setData:pngData forType:NSPasteboardTypePNG]) {
                return false;
            }
            [pb addTypes:@[NSPasteboardTypeFileURL, NSPasteboardTypeString] owner:nil];
            [pb setData:urlData forType:NSPasteboardTypeFileURL];
            [pb setString:@"screenshot.png" forType:NSPasteboardTypeString];
            return true;
        } @catch (NSException *ex) {
            (void)ex;
            return false;
        }
    }
}
