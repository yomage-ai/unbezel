#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Carbon/Carbon.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>

#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

// Implemented in mac_sck.m so cached SCContentFilter immediately excludes curtain windows.
extern void unbezel_mac_sck_invalidate_filter_cache(void);

// Must match UNBEZEL_EVENT_TAG in mac.rs so synthetic remote Escape presses never dismiss
// the local user's physical privacy curtain.
static const int64_t UNBEZEL_SYNTHETIC_EVENT_TAG = 0x554E425ALL;
static const uint16_t MAC_VK_ESCAPE = 53;
static const double TRIPLE_ESC_WINDOW_SECS = 1.2;

static NSString *const UNBEZEL_CURTAIN_TITLE = @"Unbezel Privacy Curtain";
static NSString *const UNBEZEL_CURTAIN_NOTIFICATION = @"UnbezelPrivacyCurtainDidChange";

// ============================================================================
// Privacy Curtain (NSWindowSharingNone + click-through + Esc×3 escape monitor)
// ============================================================================

@interface UnbezelCurtainWindow : NSWindow
@end

@implementation UnbezelCurtainWindow
- (BOOL)canBecomeKeyWindow {
    return NO;
}
- (BOOL)canBecomeMainWindow {
    return NO;
}
@end

typedef void (*UnbezelCurtainEscapeFn)(uint64_t generation);

static NSLock *g_curtain_lock = nil;
static NSMutableArray<NSWindow *> *g_curtain_windows = nil;
static id g_curtain_global_esc_monitor = nil;
static id g_curtain_local_esc_monitor = nil;
static id g_curtain_screen_observer = nil;
static NSString *g_curtain_hint = nil;
static uint64_t g_curtain_active_gen = 0;
static uint64_t g_curtain_min_valid_gen = 0;
static UnbezelCurtainEscapeFn g_curtain_escape_cb = NULL;
static double g_esc_stamps[3] = {0.0, 0.0, 0.0};
static int g_esc_count = 0;

static void init_curtain_state_once(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        g_curtain_lock = [[NSLock alloc] init];
        g_curtain_windows = [[NSMutableArray alloc] init];
    });
}

static NSMutableArray<NSWindow *> *create_curtain_windows_on_main(NSString *hint) {
    NSMutableArray<NSWindow *> *created = [[NSMutableArray alloc] init];
    NSArray<NSScreen *> *screens = [NSScreen screens];
    NSColor *bg = [NSColor colorWithSRGBRed:0.051 green:0.059 blue:0.078 alpha:1.0];
    NSColor *fg = [NSColor colorWithSRGBRed:0.86 green:0.89 blue:0.95 alpha:0.92];

    for (NSScreen *screen in screens) {
        NSRect frame = screen.frame;
        UnbezelCurtainWindow *win = [[UnbezelCurtainWindow alloc]
            initWithContentRect:frame
                      styleMask:NSWindowStyleMaskBorderless
                        backing:NSBackingStoreBuffered
                          defer:NO];
        if (win == nil) {
            continue;
        }
        win.title = UNBEZEL_CURTAIN_TITLE;
        win.opaque = YES;
        win.hasShadow = NO;
        win.backgroundColor = bg;
        win.ignoresMouseEvents = YES;
        win.releasedWhenClosed = NO;
        win.hidesOnDeactivate = NO;
        win.level = NSScreenSaverWindowLevel;
        win.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
                                 NSWindowCollectionBehaviorStationary |
                                 NSWindowCollectionBehaviorIgnoresCycle |
                                 NSWindowCollectionBehaviorFullScreenAuxiliary;
        // Exclude window content from CoreGraphics / ScreenCaptureKit capture so remote
        // viewers keep seeing the real desktop beneath while onlookers see the curtain.
        win.sharingType = NSWindowSharingNone;

        NSView *content = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, frame.size.width, frame.size.height)];
        content.wantsLayer = YES;
        content.layer.backgroundColor = bg.CGColor;

        NSTextField *label = [NSTextField labelWithString:hint];
        label.alignment = NSTextAlignmentCenter;
        label.textColor = fg;
        label.font = [NSFont systemFontOfSize:17.0 weight:NSFontWeightMedium];
        label.drawsBackground = NO;
        label.bezeled = NO;
        label.editable = NO;
        label.selectable = NO;
        [label sizeToFit];
        NSRect lblFrame = label.frame;
        lblFrame.size.width = MIN(MAX(lblFrame.size.width + 32.0, 320.0), MAX(frame.size.width - 48.0, 120.0));
        lblFrame.size.height = MAX(lblFrame.size.height + 12.0, 34.0);
        lblFrame.origin.x = (frame.size.width - lblFrame.size.width) * 0.5;
        lblFrame.origin.y = (frame.size.height - lblFrame.size.height) * 0.5;
        label.frame = lblFrame;
        [content addSubview:label];

        win.contentView = content;
        [win setFrame:frame display:YES];
        [created addObject:win];
    }
    return created;
}

static void rebuild_curtain_windows_on_main(uint64_t expected_gen) {
    init_curtain_state_once();
    NSString *hint = nil;
    [g_curtain_lock lock];
    if (expected_gen == 0 || g_curtain_active_gen != expected_gen) {
        [g_curtain_lock unlock];
        return;
    }
    hint = g_curtain_hint;
    [g_curtain_lock unlock];
    if (hint == nil) {
        hint = @"Unbezel 远程控制中 · 连续按 Esc × 3 退出隐私模式";
    }

    NSMutableArray<NSWindow *> *fresh = create_curtain_windows_on_main(hint);
    for (NSWindow *win in fresh) {
        [win orderFrontRegardless];
    }

    NSArray<NSWindow *> *old_windows = nil;
    bool keep_fresh = false;
    [g_curtain_lock lock];
    if (g_curtain_active_gen == expected_gen) {
        old_windows = [g_curtain_windows copy];
        [g_curtain_windows removeAllObjects];
        [g_curtain_windows addObjectsFromArray:fresh];
        keep_fresh = true;
    }
    [g_curtain_lock unlock];

    if (!keep_fresh) {
        for (NSWindow *win in fresh) {
            [win orderOut:nil];
            [win close];
        }
        return;
    }

    for (NSWindow *win in old_windows) {
        [win orderOut:nil];
        [win close];
    }

    unbezel_mac_sck_invalidate_filter_cache();
    [[NSNotificationCenter defaultCenter] postNotificationName:UNBEZEL_CURTAIN_NOTIFICATION
                                                        object:nil];
}

static void teardown_curtain_on_main_locked_check(uint64_t target_gen, bool force_all) {
    init_curtain_state_once();
    [g_curtain_lock lock];
    if (!force_all && target_gen != 0 && g_curtain_active_gen != target_gen) {
        [g_curtain_lock unlock];
        return;
    }
    NSArray<NSWindow *> *windows = [g_curtain_windows copy];
    [g_curtain_windows removeAllObjects];
    id global_mon = g_curtain_global_esc_monitor;
    g_curtain_global_esc_monitor = nil;
    id local_mon = g_curtain_local_esc_monitor;
    g_curtain_local_esc_monitor = nil;
    id screen_obs = g_curtain_screen_observer;
    g_curtain_screen_observer = nil;
    g_curtain_hint = nil;
    g_curtain_active_gen = 0;
    g_curtain_escape_cb = NULL;
    g_esc_count = 0;
    [g_curtain_lock unlock];

    if (screen_obs != nil) {
        [[NSNotificationCenter defaultCenter] removeObserver:screen_obs];
    }
    if (global_mon != nil) {
        [NSEvent removeMonitor:global_mon];
    }
    if (local_mon != nil) {
        [NSEvent removeMonitor:local_mon];
    }
    for (NSWindow *win in windows) {
        [win orderOut:nil];
        [win close];
    }

    unbezel_mac_sck_invalidate_filter_cache();
    [[NSNotificationCenter defaultCenter] postNotificationName:UNBEZEL_CURTAIN_NOTIFICATION
                                                        object:nil];
}

static void handle_escape_event_on_main(NSEvent *event) {
    if (event == nil || event.keyCode != MAC_VK_ESCAPE || event.isARepeat) {
        return;
    }
    CGEventRef cg = [event CGEvent];
    if (cg != NULL) {
        int64_t tag = CGEventGetIntegerValueField(cg, kCGEventSourceUserData);
        if (tag == UNBEZEL_SYNTHETIC_EVENT_TAG) {
            return;
        }
    }

    double now = CACurrentMediaTime();
    UnbezelCurtainEscapeFn cb = NULL;
    uint64_t gen = 0;
    bool triggered = false;

    [g_curtain_lock lock];
    if (g_curtain_active_gen != 0) {
        double kept[3] = {0.0, 0.0, 0.0};
        int kept_n = 0;
        for (int i = 0; i < g_esc_count && i < 3; i++) {
            if (now - g_esc_stamps[i] <= TRIPLE_ESC_WINDOW_SECS) {
                kept[kept_n++] = g_esc_stamps[i];
            }
        }
        if (kept_n >= 2) {
            g_esc_count = 0;
            gen = g_curtain_active_gen;
            cb = g_curtain_escape_cb;
            triggered = true;
        } else {
            kept[kept_n++] = now;
            for (int i = 0; i < kept_n; i++) {
                g_esc_stamps[i] = kept[i];
            }
            g_esc_count = kept_n;
        }
    }
    [g_curtain_lock unlock];

    if (triggered) {
        teardown_curtain_on_main_locked_check(gen, false);
        if (cb != NULL) {
            cb(gen);
        }
    }
}

static void show_curtain_on_main(uint64_t gen, NSString *hint, UnbezelCurtainEscapeFn escape_cb) {
    init_curtain_state_once();
    if (!AXIsProcessTrusted()) {
        return;
    }
    [g_curtain_lock lock];
    if (gen < g_curtain_min_valid_gen) {
        [g_curtain_lock unlock];
        return;
    }
    [g_curtain_lock unlock];

    // Tear down any previous curtain cleanly before installing the new generation.
    teardown_curtain_on_main_locked_check(0, true);

    // Install global + local Esc×3 monitors BEFORE creating/showing any curtain window so the
    // physical user can never be trapped behind an NSScreenSaverWindowLevel overlay.
    id global_mon = [NSEvent addGlobalMonitorForEventsMatchingMask:NSEventMaskKeyDown
                                                           handler:^(NSEvent *event) {
                                                               handle_escape_event_on_main(event);
                                                           }];
    id local_mon = [NSEvent addLocalMonitorForEventsMatchingMask:NSEventMaskKeyDown
                                                         handler:^NSEvent *(NSEvent *event) {
                                                             handle_escape_event_on_main(event);
                                                             return event;
                                                         }];
    if (global_mon == nil) {
        if (local_mon != nil) {
            [NSEvent removeMonitor:local_mon];
        }
        return;
    }

    NSMutableArray<NSWindow *> *created = create_curtain_windows_on_main(hint);

    id screen_obs = [[NSNotificationCenter defaultCenter]
        addObserverForName:NSApplicationDidChangeScreenParametersNotification
                    object:nil
                     queue:[NSOperationQueue mainQueue]
                usingBlock:^(NSNotification * _Nonnull note) {
                    (void)note;
                    rebuild_curtain_windows_on_main(gen);
                }];

    [g_curtain_lock lock];
    if (gen < g_curtain_min_valid_gen) {
        [g_curtain_lock unlock];
        if (screen_obs != nil) {
            [[NSNotificationCenter defaultCenter] removeObserver:screen_obs];
        }
        [NSEvent removeMonitor:global_mon];
        if (local_mon != nil) {
            [NSEvent removeMonitor:local_mon];
        }
        for (NSWindow *win in created) {
            [win orderOut:nil];
            [win close];
        }
        return;
    }
    [g_curtain_windows addObjectsFromArray:created];
    g_curtain_global_esc_monitor = global_mon;
    g_curtain_local_esc_monitor = local_mon;
    g_curtain_screen_observer = screen_obs;
    g_curtain_hint = [hint copy];
    g_curtain_active_gen = gen;
    g_curtain_escape_cb = escape_cb;
    g_esc_count = 0;
    [g_curtain_lock unlock];

    for (NSWindow *win in created) {
        [win orderFrontRegardless];
    }

    unbezel_mac_sck_invalidate_filter_cache();
    [[NSNotificationCenter defaultCenter] postNotificationName:UNBEZEL_CURTAIN_NOTIFICATION
                                                        object:nil];
}

int32_t unbezel_mac_privacy_curtain_enable(
    uint64_t generation,
    const char *hint_utf8,
    UnbezelCurtainEscapeFn escape_cb,
    char *err_buf,
    size_t err_buf_len
) {
    init_curtain_state_once();
    @autoreleasepool {
        @try {
            // Never invoke AppKit methods (like `[NSApp isRunning]`) off the main thread.
            if (NSApp == nil || ([NSThread isMainThread] && ![NSApp isRunning])) {
                if (err_buf != NULL && err_buf_len > 0) {
                    snprintf(
                        err_buf,
                        err_buf_len,
                        "macOS privacy curtain requires an active AppKit UI runloop"
                    );
                }
                return 1;
            }
            // CRITICAL: Global Esc×3 emergency escape relies on NSEvent global keydown monitoring,
            // which macOS silently disables without Accessibility trust. Never raise an
            // NSScreenSaverWindowLevel curtain unless AXIsProcessTrusted() is verified true.
            if (!AXIsProcessTrusted()) {
                if (err_buf != NULL && err_buf_len > 0) {
                    snprintf(
                        err_buf,
                        err_buf_len,
                        "macOS Accessibility permission is required for privacy curtain Esc x 3 emergency escape (System Settings -> Privacy & Security -> Accessibility)"
                    );
                }
                return 2;
            }
            NSString *hint = (hint_utf8 != NULL && hint_utf8[0] != '\0')
                                 ? [NSString stringWithUTF8String:hint_utf8]
                                 : @"Unbezel 远程控制中 · 连续按 Esc × 3 退出隐私模式";
            if (hint == nil) {
                hint = @"Unbezel 远程控制中 · 连续按 Esc × 3 退出隐私模式";
            }

            [g_curtain_lock lock];
            if (generation > g_curtain_min_valid_gen) {
                g_curtain_min_valid_gen = generation;
            }
            [g_curtain_lock unlock];

            if ([NSThread isMainThread]) {
                show_curtain_on_main(generation, hint, escape_cb);
            } else {
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            if (NSApp != nil && [NSApp isRunning]) {
                                show_curtain_on_main(generation, hint, escape_cb);
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                });
            }
            return 0;
        } @catch (NSException *ex) {
            if (err_buf != NULL && err_buf_len > 0) {
                const char *name = ex.name ? ex.name.UTF8String : "NSException";
                const char *reason = ex.reason ? ex.reason.UTF8String : "unknown";
                snprintf(err_buf, err_buf_len, "macOS privacy curtain exception (%s): %s", name, reason);
            }
            return 3;
        }
    }
}

void unbezel_mac_privacy_curtain_disable(uint64_t generation) {
    init_curtain_state_once();
    @autoreleasepool {
        @try {
            [g_curtain_lock lock];
            if (generation >= g_curtain_min_valid_gen) {
                g_curtain_min_valid_gen = generation + 1;
            }
            [g_curtain_lock unlock];

            if (NSApp == nil) {
                return;
            }
            if ([NSThread isMainThread]) {
                if ([NSApp isRunning]) {
                    teardown_curtain_on_main_locked_check(generation, false);
                }
            } else {
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            if (NSApp != nil && [NSApp isRunning]) {
                                teardown_curtain_on_main_locked_check(generation, false);
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                });
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

// ============================================================================
// Carbon Global Hotkey Glue (zero Accessibility permission required)
// ============================================================================

typedef void (*UnbezelMacHotkeyFn)(uint32_t token);

static const OSType UNBEZEL_HOTKEY_SIGNATURE = 'UNBZ';
static NSLock *g_hotkey_lock = nil;
static EventHandlerRef g_hotkey_handler_ref = NULL;
static UnbezelMacHotkeyFn g_hotkey_callback = NULL;

static void init_hotkey_lock_once(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        g_hotkey_lock = [[NSLock alloc] init];
    });
}

static OSStatus unbezel_carbon_hotkey_handler(
    EventHandlerCallRef next_handler,
    EventRef event,
    void *user_data
) {
    (void)next_handler;
    (void)user_data;
    EventHotKeyID hk_id;
    memset(&hk_id, 0, sizeof(hk_id));
    OSStatus st = GetEventParameter(
        event,
        kEventParamDirectObject,
        typeEventHotKeyID,
        NULL,
        sizeof(hk_id),
        NULL,
        &hk_id
    );
    if (st == noErr && hk_id.signature == UNBEZEL_HOTKEY_SIGNATURE) {
        init_hotkey_lock_once();
        [g_hotkey_lock lock];
        UnbezelMacHotkeyFn cb = g_hotkey_callback;
        [g_hotkey_lock unlock];
        if (cb != NULL) {
            cb(hk_id.id);
        }
    }
    return noErr;
}

static void init_hotkey_handler_on_main(UnbezelMacHotkeyFn cb) {
    init_hotkey_lock_once();
    [g_hotkey_lock lock];
    if (cb != NULL) {
        g_hotkey_callback = cb;
    }
    bool need_install = (g_hotkey_handler_ref == NULL);
    [g_hotkey_lock unlock];

    if (need_install) {
        EventTypeSpec spec;
        spec.eventClass = kEventClassKeyboard;
        spec.eventKind = kEventHotKeyPressed;
        EventHandlerRef installed = NULL;
        OSStatus st = InstallEventHandler(
            GetEventDispatcherTarget(),
            unbezel_carbon_hotkey_handler,
            1,
            &spec,
            NULL,
            &installed
        );
        if (st == noErr && installed != NULL) {
            [g_hotkey_lock lock];
            if (g_hotkey_handler_ref == NULL) {
                g_hotkey_handler_ref = installed;
                [g_hotkey_lock unlock];
            } else {
                [g_hotkey_lock unlock];
                (void)RemoveEventHandler(installed);
            }
        }
    }
}

static OSStatus register_hotkey_on_main(
    uint32_t token,
    uint32_t keycode,
    uint32_t carbon_modifiers,
    UnbezelMacHotkeyFn cb,
    EventHotKeyRef *out_ref
) {
    init_hotkey_handler_on_main(cb);

    EventHotKeyID hk_id;
    hk_id.signature = UNBEZEL_HOTKEY_SIGNATURE;
    hk_id.id = token;

    EventHotKeyRef ref = NULL;
    OSStatus st = RegisterEventHotKey(
        keycode,
        carbon_modifiers,
        hk_id,
        GetEventDispatcherTarget(),
        0,
        &ref
    );
    if (st == noErr && out_ref != NULL) {
        *out_ref = ref;
    }
    return st;
}

int32_t unbezel_mac_register_hotkey(
    uint32_t token,
    uint32_t keycode,
    uint32_t carbon_modifiers,
    UnbezelMacHotkeyFn cb,
    void **out_ref
) {
    if (out_ref == NULL) {
        return -50; // paramErr
    }
    *out_ref = NULL;

    @autoreleasepool {
        @try {
            // HIToolbox / Carbon hotkey APIs are strictly main-thread only.
            if ([NSThread isMainThread]) {
                EventHotKeyRef ref = NULL;
                OSStatus st = register_hotkey_on_main(token, keycode, carbon_modifiers, cb, &ref);
                if (st != noErr) {
                    return (int32_t)st;
                }
                *out_ref = (void *)ref;
                return 0;
            }

            NSLock *done_lock = [[NSLock alloc] init];
            __block BOOL timed_out = NO;
            __block OSStatus result_status = -1712; // errAETimeout
            __block EventHotKeyRef result_ref = NULL;
            dispatch_semaphore_t sem = dispatch_semaphore_create(0);

            dispatch_async(dispatch_get_main_queue(), ^{
                @autoreleasepool {
                    EventHotKeyRef ref = NULL;
                    OSStatus st = -50;
                    @try {
                        st = register_hotkey_on_main(token, keycode, carbon_modifiers, cb, &ref);
                    } @catch (NSException *ex) {
                        (void)ex;
                        st = -50;
                        ref = NULL;
                    }
                    [done_lock lock];
                    if (timed_out) {
                        [done_lock unlock];
                        if (st == noErr && ref != NULL) {
                            (void)UnregisterEventHotKey(ref);
                        }
                    } else {
                        result_status = st;
                        result_ref = ref;
                        [done_lock unlock];
                    }
                    dispatch_semaphore_signal(sem);
                }
            });

            dispatch_time_t deadline = dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC);
            if (dispatch_semaphore_wait(sem, deadline) != 0) {
                [done_lock lock];
                timed_out = YES;
                EventHotKeyRef late_ref = result_ref;
                result_ref = NULL;
                [done_lock unlock];
                if (late_ref != NULL) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        @autoreleasepool {
                            (void)UnregisterEventHotKey(late_ref);
                        }
                    });
                }
                return -1712; // errAETimeout
            }

            if (result_status != noErr) {
                return (int32_t)result_status;
            }
            *out_ref = (void *)result_ref;
            return 0;
        } @catch (NSException *ex) {
            (void)ex;
            return -50; // paramErr
        }
    }
}

void unbezel_mac_unregister_hotkey(void *raw_ref) {
    if (raw_ref == NULL) {
        return;
    }
    @autoreleasepool {
        @try {
            EventHotKeyRef ref = (EventHotKeyRef)raw_ref;
            if ([NSThread isMainThread]) {
                (void)UnregisterEventHotKey(ref);
            } else {
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            (void)UnregisterEventHotKey(ref);
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                });
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

// ============================================================================
// App Nap Prevention (NSProcessInfo beginActivityWithOptions / endActivity)
// ============================================================================

void *unbezel_mac_begin_background_activity(const char *reason_utf8) {
    @autoreleasepool {
        @try {
            NSString *reason = (reason_utf8 != NULL && reason_utf8[0] != '\0')
                ? [NSString stringWithUTF8String:reason_utf8]
                : @"Unbezel remote reachability";
            if (reason == nil) {
                reason = @"Unbezel remote reachability";
            }
            NSActivityOptions opts = NSActivityBackground | NSActivityLatencyCritical;
            id<NSObject> token = [[NSProcessInfo processInfo]
                beginActivityWithOptions:opts
                                  reason:reason];
            if (token == nil) {
                return NULL;
            }
            return (__bridge_retained void *)token;
        } @catch (NSException *ex) {
            (void)ex;
            return NULL;
        }
    }
}

void unbezel_mac_end_background_activity(void *raw_token) {
    if (raw_token == NULL) {
        return;
    }
    @autoreleasepool {
        @try {
            id<NSObject> token = (__bridge_transfer id<NSObject>)raw_token;
            [[NSProcessInfo processInfo] endActivity:token];
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}
