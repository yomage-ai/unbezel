// macOS frontmost application observer via NSWorkspace + NSApplication notifications.
//
// Keeps all AppKit / NSWorkspace access strictly confined to the macOS main thread so the
// background foreground/fullscreen poller (`unbezel-mac-fg`) never calls
// `AXUIElementCreateSystemWide()` or queries Accessibility attributes on Unbezel's own PID.
#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>

#include <stdbool.h>
#include <stdint.h>
#include <unistd.h>

// Callback contract:
// - `pid > 0`: update/refresh cached frontmost application (`name_utf8` may be NULL).
// - `pid == 0`: clear cached frontmost application (frontmost app unavailable -> fall back to CG).
// - `force_wake`: when true (e.g. active Space transition), wake the poller even if `(pid, name)`
//   matches the previous observation, without marking an in-flight same-app query stale.
typedef void (*UnbezelMacFgAppFn)(int32_t pid, const char *name_utf8, bool force_wake, bool finder);

static NSLock *g_fg_lock = nil;
static uint64_t g_fg_generation = 0;
static UnbezelMacFgAppFn g_fg_callback = NULL;
static bool g_fg_refresh_pending = false;

// Main-thread-only observer bookkeeping (always mutated on the main queue/thread).
static uint64_t g_fg_installed_gen = 0;
static NSMutableArray<id> *g_fg_workspace_observers = nil;
static NSMutableArray<id> *g_fg_app_observers = nil;

static void init_fg_lock_once(void) {
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        g_fg_lock = [[NSLock alloc] init];
    });
}

static void emit_frontmost_event(uint64_t gen, int32_t pid, NSString *name, bool force_wake, bool finder) {
    if (pid < 0) {
        return;
    }
    UnbezelMacFgAppFn cb = NULL;
    [g_fg_lock lock];
    if (g_fg_generation == gen) {
        cb = g_fg_callback;
    }
    [g_fg_lock unlock];
    if (cb == NULL) {
        return;
    }
    const char *utf8 = (pid > 0 && name != nil && name.length > 0) ? name.UTF8String : NULL;
    cb(pid, utf8, force_wake, finder);
}

static void emit_running_app(uint64_t gen, NSRunningApplication *app, bool force_wake) {
    if (app == nil) {
        emit_frontmost_event(gen, 0, nil, force_wake, false);
        return;
    }
    int32_t pid = (int32_t)app.processIdentifier;
    if (pid <= 0) {
        emit_frontmost_event(gen, 0, nil, force_wake, false);
        return;
    }
    NSString *name = app.localizedName;
    if ((name == nil || name.length == 0) && pid == (int32_t)getpid()) {
        name = @"Unbezel";
    }
    emit_frontmost_event(gen, pid, name, force_wake, [app.bundleIdentifier isEqualToString:@"com.apple.finder"]);
}

static void emit_current_frontmost_on_main(uint64_t gen, bool force_wake) {
    NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
    if (front != nil && front.processIdentifier > 0) {
        emit_running_app(gen, front, force_wake);
    } else {
        // Explicitly report no frontmost application (`pid == 0`) so a previously cached PID
        // is cleared; consecutive unchanged `nil` refresh responses are deduplicated on the Rust
        // side so CoreGraphics fallback sampling is never starved.
        emit_frontmost_event(gen, 0, nil, force_wake, false);
    }
}

static void remove_fg_observers_on_main_locked_check(uint64_t stop_gen) {
    if (g_fg_installed_gen == 0 || g_fg_installed_gen > stop_gen) {
        return;
    }
    NSNotificationCenter *ws_center = NSWorkspace.sharedWorkspace.notificationCenter;
    for (id token in g_fg_workspace_observers) {
        [ws_center removeObserver:token];
    }
    [g_fg_workspace_observers removeAllObjects];

    NSNotificationCenter *app_center = NSNotificationCenter.defaultCenter;
    for (id token in g_fg_app_observers) {
        [app_center removeObserver:token];
    }
    [g_fg_app_observers removeAllObjects];

    g_fg_installed_gen = 0;
}

static void install_fg_observers_on_main(uint64_t gen) {
    if (![NSThread isMainThread]) {
        return;
    }
    [g_fg_lock lock];
    bool still_current = (g_fg_generation == gen && g_fg_callback != NULL);
    [g_fg_lock unlock];
    if (!still_current) {
        return;
    }

    if (g_fg_workspace_observers == nil) {
        g_fg_workspace_observers = [[NSMutableArray alloc] init];
    }
    if (g_fg_app_observers == nil) {
        g_fg_app_observers = [[NSMutableArray alloc] init];
    }

    // Tear down any stale observers before registering this generation.
    if (g_fg_installed_gen != 0) {
        remove_fg_observers_on_main_locked_check(g_fg_installed_gen);
    }

    NSOperationQueue *main_queue = NSOperationQueue.mainQueue;
    NSNotificationCenter *ws_center = NSWorkspace.sharedWorkspace.notificationCenter;

    id activate_token = [ws_center
        addObserverForName:NSWorkspaceDidActivateApplicationNotification
                    object:nil
                     queue:main_queue
                usingBlock:^(NSNotification *note) {
                    @autoreleasepool {
                        @try {
                            NSRunningApplication *app = note.userInfo[NSWorkspaceApplicationKey];
                            if (app != nil && app.processIdentifier > 0) {
                                emit_running_app(gen, app, false);
                            } else {
                                emit_current_frontmost_on_main(gen, false);
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                }];
    if (activate_token != nil) {
        [g_fg_workspace_observers addObject:activate_token];
    }

    id space_token = [ws_center
        addObserverForName:NSWorkspaceActiveSpaceDidChangeNotification
                    object:nil
                     queue:main_queue
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    @autoreleasepool {
                        @try {
                            emit_current_frontmost_on_main(gen, true);
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                }];
    if (space_token != nil) {
        [g_fg_workspace_observers addObject:space_token];
    }

    NSArray<NSNotificationName> *refresh_names = @[
        NSWorkspaceDidHideApplicationNotification,
        NSWorkspaceDidTerminateApplicationNotification,
    ];
    for (NSNotificationName name in refresh_names) {
        id token = [ws_center
            addObserverForName:name
                        object:nil
                         queue:main_queue
                    usingBlock:^(NSNotification *note) {
                        (void)note;
                        @autoreleasepool {
                            @try {
                                emit_current_frontmost_on_main(gen, false);
                            } @catch (NSException *ex) {
                                (void)ex;
                            }
                        }
                    }];
        if (token != nil) {
            [g_fg_workspace_observers addObject:token];
        }
    }

    NSNotificationCenter *app_center = NSNotificationCenter.defaultCenter;
    id become_active_token = [app_center
        addObserverForName:NSApplicationDidBecomeActiveNotification
                    object:nil
                     queue:main_queue
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    @autoreleasepool {
                        @try {
                            NSRunningApplication *self_app = NSRunningApplication.currentApplication;
                            NSString *name = (self_app != nil && self_app.localizedName.length > 0)
                                                 ? self_app.localizedName
                                                 : @"Unbezel";
                            emit_frontmost_event(gen, (int32_t)getpid(), name, false, false);
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                }];
    if (become_active_token != nil) {
        [g_fg_app_observers addObject:become_active_token];
    }

    id resign_active_token = [app_center
        addObserverForName:NSApplicationDidResignActiveNotification
                    object:nil
                     queue:main_queue
                usingBlock:^(NSNotification *note) {
                    (void)note;
                    @autoreleasepool {
                        @try {
                            emit_current_frontmost_on_main(gen, false);
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                }];
    if (resign_active_token != nil) {
        [g_fg_app_observers addObject:resign_active_token];
    }

    g_fg_installed_gen = gen;
    emit_current_frontmost_on_main(gen, false);
}

uint64_t unbezel_mac_fg_observer_start(UnbezelMacFgAppFn callback) {
    init_fg_lock_once();
    @autoreleasepool {
        @try {
            if (callback == NULL) {
                return 0;
            }
            [g_fg_lock lock];
            g_fg_generation += 1;
            uint64_t gen = g_fg_generation;
            g_fg_callback = callback;
            g_fg_refresh_pending = false;
            [g_fg_lock unlock];

            if ([NSThread isMainThread]) {
                install_fg_observers_on_main(gen);
            } else {
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            if ([NSThread isMainThread]) {
                                install_fg_observers_on_main(gen);
                            }
                        } @catch (NSException *ex) {
                            (void)ex;
                        }
                    }
                });
            }
            return gen;
        } @catch (NSException *ex) {
            (void)ex;
            return 0;
        }
    }
}

void unbezel_mac_fg_observer_request_refresh(uint64_t generation) {
    init_fg_lock_once();
    @autoreleasepool {
        @try {
            if (generation == 0) {
                return;
            }
            bool should_dispatch = false;
            [g_fg_lock lock];
            if (g_fg_generation == generation && g_fg_callback != NULL && !g_fg_refresh_pending) {
                g_fg_refresh_pending = true;
                should_dispatch = true;
            }
            [g_fg_lock unlock];
            if (!should_dispatch) {
                return;
            }

            void (^refresh_block)(void) = ^{
                @autoreleasepool {
                    @try {
                        bool still_active = false;
                        [g_fg_lock lock];
                        g_fg_refresh_pending = false;
                        still_active = (g_fg_generation == generation && g_fg_callback != NULL);
                        [g_fg_lock unlock];
                        if (still_active && [NSThread isMainThread]) {
                            emit_current_frontmost_on_main(generation, false);
                        }
                    } @catch (NSException *ex) {
                        (void)ex;
                    }
                }
            };

            if ([NSThread isMainThread]) {
                refresh_block();
            } else {
                dispatch_async(dispatch_get_main_queue(), refresh_block);
            }
        } @catch (NSException *ex) {
            (void)ex;
        }
    }
}

void unbezel_mac_fg_observer_stop(uint64_t generation) {
    init_fg_lock_once();
    @autoreleasepool {
        @try {
            if (generation == 0) {
                return;
            }
            [g_fg_lock lock];
            if (g_fg_generation == generation) {
                g_fg_callback = NULL;
                g_fg_refresh_pending = false;
                g_fg_generation += 1;
            }
            [g_fg_lock unlock];

            if ([NSThread isMainThread]) {
                remove_fg_observers_on_main_locked_check(generation);
            } else {
                dispatch_async(dispatch_get_main_queue(), ^{
                    @autoreleasepool {
                        @try {
                            if ([NSThread isMainThread]) {
                                remove_fg_observers_on_main_locked_check(generation);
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
