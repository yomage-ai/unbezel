#import <AppKit/AppKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>

typedef const char *(*PrepareFile)(void *, bool *);
typedef void (*ReleaseFile)(void *);

extern void unbezel_mac_pb_provider_enter(void);
extern void unbezel_mac_pb_provider_leave(void);

// AppKit holds a weak delegate. The provider's userInfo keeps the request alive until
// Finder has finished with it, including when a drag is cancelled without writing.
@interface UnbezelFilePromise : NSObject <NSFilePromiseProviderDelegate>
@property(nonatomic, copy) NSString *name;
@property(nonatomic) void *context;
@property(nonatomic) PrepareFile prepare;
@property(nonatomic) ReleaseFile releaseContext;
@end

@implementation UnbezelFilePromise
- (void)dealloc {
    if (_releaseContext != NULL) {
        _releaseContext(_context);
        _context = NULL;
        _releaseContext = NULL;
    }
}

- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)provider
                 fileNameForType:(NSString *)type {
    (void)provider;
    (void)type;
    return _name;
}

- (NSOperationQueue *)operationQueueForFilePromiseProvider:(NSFilePromiseProvider *)provider {
    (void)provider;
    static NSOperationQueue *queue;
    static dispatch_once_t once;
    dispatch_once(&once, ^{
        queue = [NSOperationQueue new];
        queue.name = @"Unbezel table file promises";
        queue.maxConcurrentOperationCount = 4;
    });
    return queue;
}

- (void)filePromiseProvider:(NSFilePromiseProvider *)provider
         writePromiseToURL:(NSURL *)url
         completionHandler:(void (^)(NSError *))complete {
    (void)provider;
    @autoreleasepool {
        @try {
            bool success = false;
            const char *value = _prepare ? _prepare(_context, &success) : NULL;
            NSString *result = value ? [NSString stringWithUTF8String:value] : nil;
            if (!success || !result) {
                complete([NSError errorWithDomain:@"Unbezel" code:1
                                         userInfo:@{NSLocalizedDescriptionKey: result ?: @"无法取回茶几文件"}]);
                return;
            }
            // Finder supplies the final URL, including any collision rename it negotiated.
            // Moving only our private staging copy preserves the original and refuses overwrites.
            NSError *error = nil;
            [[NSFileManager defaultManager] moveItemAtURL:[NSURL fileURLWithPath:result]
                                                    toURL:url error:&error];
            complete(error);
        } @catch (NSException *ex) {
            NSString *reason = ex.reason ?: @"无法取回茶几文件";
            complete([NSError errorWithDomain:@"Unbezel" code:2
                                     userInfo:@{NSLocalizedDescriptionKey: reason}]);
        }
    }
}
@end

void *unbezel_file_promise(NSString *name, bool folder, void *context,
                           PrepareFile prepare, ReleaseFile releaseContext, NSImage **icon) {
    if (icon != NULL) {
        *icon = nil;
    }
    if (![NSThread isMainThread]) {
        if (releaseContext != NULL && context != NULL) {
            releaseContext(context);
        }
        return NULL;
    }

    NSImage *resolved_icon = nil;
    void *retained_provider = NULL;
    BOOL context_owned_by_delegate = NO;

    @autoreleasepool {
        @try {
            UnbezelFilePromise *delegate = [UnbezelFilePromise new];
            if (delegate == nil) {
                if (releaseContext != NULL && context != NULL) {
                    releaseContext(context);
                }
                return NULL;
            }
            delegate.name = name;
            delegate.context = context;
            delegate.prepare = prepare;
            delegate.releaseContext = releaseContext;
            context_owned_by_delegate = YES;

            NSString *identifier = folder ? @"public.folder" : @"public.data";
            if (@available(macOS 11.0, *)) {
                UTType *type = folder ? UTTypeFolder : UTTypeData;
                if (!folder && name.pathExtension.length) {
                    UTType *candidate = [UTType typeWithFilenameExtension:name.pathExtension];
                    if ([candidate conformsToType:UTTypeData]) type = candidate;
                }
                identifier = type.identifier;
                resolved_icon = [NSWorkspace.sharedWorkspace iconForContentType:type];
            }
            NSFilePromiseProvider *provider =
                [[NSFilePromiseProvider alloc] initWithFileType:identifier delegate:delegate];
            if (provider != nil) {
                provider.userInfo = delegate;
                retained_provider = (__bridge_retained void *)provider;
            }
        } @catch (NSException *ex) {
            (void)ex;
            if (!context_owned_by_delegate && releaseContext != NULL && context != NULL) {
                releaseContext(context);
            }
            resolved_icon = nil;
            retained_provider = NULL;
        }
    }

    if (icon != NULL) {
        *icon = resolved_icon;
    }
    return retained_provider;
}

// Finder consumes file URLs on the general pasteboard, not drag-only file promises.
// Each root retains the shared private download until another copy replaces it.
static NSString *const ClipMarker = @"com.unbezel.remote-file";
@interface UnbezelClipRoot : NSObject <NSPasteboardItemDataProvider>
@property(nonatomic) void *context;
@property(nonatomic) PrepareFile prepare;
@property(nonatomic) ReleaseFile releaseContext;
@end

@implementation UnbezelClipRoot
- (void)dealloc {
    if (_releaseContext && _context) _releaseContext(_context);
}
- (void)pasteboard:(NSPasteboard *)pb item:(NSPasteboardItem *)item provideDataForType:(NSPasteboardType)type {
    (void)pb;
    unbezel_mac_pb_provider_enter();
    @autoreleasepool {
        @try {
            // AppKit can ask on the main thread. Let the application continue to
            // dispatch events while the provider waits for verified bulk data.
            __block NSString *path = nil;
            void (^resolve)(void) = ^{
                @autoreleasepool {
                    @try {
                        bool ok = false;
                        const char *value = self.prepare(self.context, &ok);
                        if (ok && value) path = [NSString stringWithUTF8String:value];
                    } @catch (NSException *exception) { (void)exception; }
                }
            };
            if ([NSThread isMainThread]) {
                dispatch_group_t work = dispatch_group_create();
                dispatch_group_async(work, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), resolve);
                while (dispatch_group_wait(work, DISPATCH_TIME_NOW) != 0) {
                    @autoreleasepool {
                        [NSRunLoop.currentRunLoop runMode:NSDefaultRunLoopMode
                                               beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.02]];
                    }
                }
            } else {
                resolve();
            }
            if (path) [item setString:[NSURL fileURLWithPath:path].absoluteString forType:type];
        } @catch (NSException *exception) { (void)exception; }
        @finally {
            unbezel_mac_pb_provider_leave();
        }
    }
}
@end

bool unbezel_clip_write(NSPasteboard *pb, void *const *contexts, size_t count,
                         PrepareFile prepare, ReleaseFile releaseContext) {
    @autoreleasepool {
        size_t adopted = 0;
        @try {
            if (!pb || !prepare || !releaseContext || count == 0 || !contexts) return false;
            NSMutableArray *items = [NSMutableArray array];
            while (adopted < count) {
                UnbezelClipRoot *root = [UnbezelClipRoot new];
                if (!root) return false;
                root.prepare = prepare;
                root.releaseContext = releaseContext;
                root.context = contexts[adopted++];
                NSPasteboardItem *item = [NSPasteboardItem new];
                if (![item setString:@"1" forType:ClipMarker] ||
                    ![item setDataProvider:root forTypes:@[NSPasteboardTypeFileURL]]) return false;
                [items addObject:item];
            }
            [pb prepareForNewContentsWithOptions:NSPasteboardContentsCurrentHostOnly];
            return [pb writeObjects:items];
        } @catch (NSException *exception) {
            return false;
        } @finally {
            if (releaseContext && contexts) {
                while (adopted < count) releaseContext(contexts[adopted++]);
            }
        }
    }
}

bool unbezel_clip_read(NSPasteboard *pb, void *context, void (*append)(void *, const char *)) {
    @autoreleasepool {
        @try {
            if (!pb || !append) return false;
            NSArray<NSPasteboardType> *types = pb.types;
            if ([types containsObject:ClipMarker] || ![types containsObject:NSPasteboardTypeFileURL]) return true;
            NSArray *items = pb.pasteboardItems;
            if (items.count > 2000) return true;
            for (NSPasteboardItem *item in items) {
                NSString *value = [item stringForType:NSPasteboardTypeFileURL];
                NSURL *url = value ? [NSURL URLWithString:value] : nil;
                if (!url.isFileURL || (url.host.length && ![url.host isEqualToString:@"localhost"]) ||
                    !url.path.isAbsolutePath || !url.fileSystemRepresentation) return false;
                append(context, url.fileSystemRepresentation);
            }
            return true;
        } @catch (NSException *exception) { return false; }
    }
}

// The hub has no window and runs off the AppKit thread. Keep a transparent,
// non-activating source panel alive even when the main window is hidden.
// Drive only our own tracking loop. Never click the application under the cursor.
void unbezel_peer_drag(void *ctx, bool localMouse, int (*step)(void *, void *),
                       void (*finish)(void *)) {
    @autoreleasepool {
        @try {
            dispatch_async(dispatch_get_main_queue(), ^{
                @autoreleasepool {
                    @try {
                        if (![NSThread isMainThread] || !NSApp ||
                            (localMouse && !(NSEvent.pressedMouseButtons & 1))) {
                            finish(ctx);
                            return;
                        }
                        NSPoint p = NSEvent.mouseLocation;
                        NSPanel *panel = [[NSPanel alloc]
                            initWithContentRect:NSMakeRect(p.x, p.y, 1, 1)
                            styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel
                            backing:NSBackingStoreBuffered defer:NO];
                        panel.opaque = NO;
                        panel.backgroundColor = NSColor.clearColor;
                        panel.hasShadow = NO;
                        panel.ignoresMouseEvents = YES;
                        panel.releasedWhenClosed = NO;
                        [panel orderFrontRegardless];
                        if (!panel || step(ctx, (__bridge void *)panel) == 2) {
                            [panel orderOut:nil];
                            finish(ctx);
                            return;
                        }
                        __block NSUInteger ticks = 0;
                        __block BOOL ending = NO;
                        NSTimer *timer = [NSTimer timerWithTimeInterval:0.012 repeats:YES
                            block:^(NSTimer *timer) {
                            @autoreleasepool {
                                @try {
                                    int phase = step(ctx, NULL);
                                    if (phase == 3 || ticks++ > 10200) {
                                        [timer invalidate];
                                        [panel orderOut:nil];
                                        finish(ctx);
                                        return;
                                    }
                                    if (ending) return;
                                    if (phase == 2 || ticks > 10000) {
                                        ending = YES;
                                        [NSApp postEvent:[NSEvent keyEventWithType:NSEventTypeKeyDown
                                            location:NSZeroPoint modifierFlags:0
                                            timestamp:NSProcessInfo.processInfo.systemUptime
                                            windowNumber:panel.windowNumber context:nil characters:@"\033"
                                            charactersIgnoringModifiers:@"\033" isARepeat:NO keyCode:53] atStart:YES];
                                    } else if (!localMouse) {
                                        ending = phase == 1 && ticks > 1;
                                        [NSApp postEvent:[NSEvent mouseEventWithType:ending ?
                                            NSEventTypeLeftMouseUp : NSEventTypeLeftMouseDragged
                                            location:[panel convertPointFromScreen:NSEvent.mouseLocation]
                                            modifierFlags:0 timestamp:NSProcessInfo.processInfo.systemUptime
                                            windowNumber:panel.windowNumber context:nil eventNumber:0
                                            clickCount:1 pressure:ending ? 0 : 1] atStart:NO];
                                    }
                                } @catch (NSException *ex) {
                                    [timer invalidate];
                                    finish(ctx);
                                }
                            }
                        }];
                        [NSRunLoop.mainRunLoop addTimer:timer forMode:NSRunLoopCommonModes];
                    } @catch (NSException *ex) { finish(ctx); }
                }
            });
        } @catch (NSException *ex) { finish(ctx); }
    }
}
