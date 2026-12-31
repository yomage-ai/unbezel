// Local extended display. All session state, including SCK delivery, is confined
// to the main queue. Resolve private classes at runtime so absence fails closed.
#import <AppKit/AppKit.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreVideo/CoreVideo.h>
#import <QuartzCore/QuartzCore.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#include <stdbool.h>

@protocol UBDescriptor
@property(copy) NSString *name;
@property uint32_t vendorID, productID, serialNum, maxPixelsWide, maxPixelsHigh;
@property CGSize sizeInMillimeters;
@property CGPoint redPrimary, greenPrimary, bluePrimary, whitePoint;
@property(strong) dispatch_queue_t queue;
@property(copy) void (^terminationHandler)(id, id);
@end
@protocol UBVirtualMode
- (instancetype)initWithWidth:(uint32_t)width height:(uint32_t)height refreshRate:(double)rate;
@end
@protocol UBSettings
@property(copy) NSArray *modes;
@property uint32_t hiDPI;
@end
@protocol UBScreen
- (instancetype)initWithDescriptor:(id<UBDescriptor>)descriptor;
- (BOOL)applySettings:(id<UBSettings>)settings;
@property(readonly) CGDirectDisplayID displayID;
@end

API_AVAILABLE(macos(14.0))
@interface UBLocalMirror : NSObject <SCStreamDelegate, SCStreamOutput>
@property(nonatomic, strong) id<UBScreen> display;
@property(nonatomic, strong) NSWindow *overlay;
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) NSTimer *timer;
@property(nonatomic, strong) id image;
@property(nonatomic) int status;
@property(nonatomic) CGDirectDisplayID host;
@property(nonatomic) CGRect anchor, target;
@property(nonatomic) CGFloat scale;
@property(nonatomic) BOOL left, escapeHeld;
@property(nonatomic) CFTimeInterval startTime, lastEscape, lastFrame, movingSince;
@property(nonatomic) CGPoint lastPoint;
- (void)stop;
- (int)start:(BOOL)left;
@end

static CGDirectDisplayID screenID(NSScreen *screen) {
    return [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
}

@implementation UBLocalMirror
- (void)stop {
    // Release the display even if ordering a disappearing window raises.
    _display = nil;
    [_timer invalidate];
    _timer = nil;
    [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:self];
    [_overlay orderOut:nil];
    _overlay.contentView.layer.contents = nil;
    _overlay = nil;
    _image = nil;
    SCStream *stream = _stream;
    _stream = nil;
    [stream stopCaptureWithCompletionHandler:nil];
}

- (void)fail:(int)code {
    if (_status > 1) return;
    _status = code;
    @try { [self stop]; } @catch (NSException *exception) { _display = nil; }
}

- (void)sleep:(NSNotification *)note {
    @autoreleasepool {
        @try { [self fail:5]; } @catch (NSException *exception) { _status = 5; }
    }
}

- (int)start:(BOOL)left {
    if (!CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess()) return 2;
    Class descClass = NSClassFromString(@"CGVirtualDisplayDescriptor");
    Class modeClass = NSClassFromString(@"CGVirtualDisplayMode");
    Class displayClass = NSClassFromString(@"CGVirtualDisplay");
    Class settingsClass = NSClassFromString(@"CGVirtualDisplaySettings");
    if (!descClass || !modeClass || !displayClass || !settingsClass) return 3;

    _left = left;
    for (NSScreen *screen in NSScreen.screens) {
        CGRect rect = CGDisplayBounds(screenID(screen));
        if (!_host || (left ? CGRectGetMinX(rect) < CGRectGetMinX(_anchor)
                            : CGRectGetMaxX(rect) > CGRectGetMaxX(_anchor))) {
            _host = screenID(screen);
            _anchor = rect;
            _scale = screen.backingScaleFactor;
        }
    }
    if (!_host || CGRectIsEmpty(_anchor)) return 4;
    uint32_t width = (uint32_t)_anchor.size.width, height = (uint32_t)_anchor.size.height;
    _target = CGRectOffset(_anchor, left ? -(CGFloat)width : width, 0);
    id<UBDescriptor> spec = [[descClass alloc] init];
    spec.name = @"Unbezel";
    spec.vendorID = 0x5542;
    spec.productID = 1;
    spec.serialNum = 1;
    spec.queue = dispatch_get_main_queue();
    __weak UBLocalMirror *weak = self;
    spec.terminationHandler = ^(id __unused a, id __unused b) {
        dispatch_async(dispatch_get_main_queue(), ^{
            @autoreleasepool {
                @try { if (weak.display) [weak fail:4]; }
                @catch (NSException *exception) { [weak fail:5]; }
            }
        });
    };
    spec.maxPixelsWide = width * _scale;
    spec.maxPixelsHigh = height * _scale;
    spec.sizeInMillimeters = CGDisplayScreenSize(_host);
    spec.redPrimary = CGPointMake(0.64, 0.33);
    spec.greenPrimary = CGPointMake(0.30, 0.60);
    spec.bluePrimary = CGPointMake(0.15, 0.06);
    spec.whitePoint = CGPointMake(0.3127, 0.3290);
    id<UBVirtualMode> mode = [(id<UBVirtualMode>)[modeClass alloc] initWithWidth:width
                                                height:height refreshRate:60.0];
    if (!mode) return 6;
    id<UBSettings> settings = [[settingsClass alloc] init];
    settings.modes = @[mode];
    settings.hiDPI = _scale > 1;
    _display = [(id<UBScreen>)[displayClass alloc] initWithDescriptor:spec];
    if (![_display applySettings:settings] || !_display.displayID) return 6;

    _startTime = CACurrentMediaTime();
    _timer = [NSTimer timerWithTimeInterval:1.0/120 repeats:YES block:^(NSTimer *__unused timer) {
        @autoreleasepool {
            @try { [weak tick]; } @catch (NSException *exception) { [weak fail:5]; }
        }
    }];
    [NSRunLoop.mainRunLoop addTimer:_timer forMode:NSRunLoopCommonModes];
    [NSWorkspace.sharedWorkspace.notificationCenter addObserver:self selector:@selector(sleep:)
        name:NSWorkspaceWillSleepNotification object:nil];
    return 0;
}

- (void)prepare:(NSScreen *)panel {
    CGDisplayConfigRef config = NULL;
    if (CGBeginDisplayConfiguration(&config) != kCGErrorSuccess) { [self fail:4]; return; }
    if (CGConfigureDisplayOrigin(config, _display.displayID, _target.origin.x,
                                 _target.origin.y) != kCGErrorSuccess) {
        CGCancelDisplayConfiguration(config);
        [self fail:4];
        return;
    }
    if (CGCompleteDisplayConfiguration(config, kCGConfigureForSession) != kCGErrorSuccess) {
        [self fail:4];
        return;
    }
    _overlay = [[NSWindow alloc] initWithContentRect:panel.frame styleMask:NSWindowStyleMaskBorderless
        backing:NSBackingStoreBuffered defer:NO];
    _overlay.opaque = NO;
    _overlay.backgroundColor = NSColor.clearColor;
    _overlay.hasShadow = NO;
    _overlay.ignoresMouseEvents = YES;
    _overlay.releasedWhenClosed = NO;
    _overlay.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces |
        NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
    _overlay.level = NSStatusWindowLevel;
    _overlay.contentView.wantsLayer = YES;
    _overlay.contentView.layer.contentsScale = _scale;
    _overlay.sharingType = NSWindowSharingNone;
    __weak UBLocalMirror *weak = self;
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES
        completionHandler:^(SCShareableContent *content, NSError *error) {
            dispatch_async(dispatch_get_main_queue(), ^{
                @autoreleasepool {
                    @try { if (error) [weak fail:5]; else [weak capture:content]; } @catch (NSException *exception) { [weak fail:5]; }
                }
            });
        }];
}

- (void)capture:(SCShareableContent *)content {
    if (!_display) return;
    for (SCDisplay *candidate in content.displays) {
        if (candidate.displayID != _display.displayID) continue;
        SCStreamConfiguration *format = [SCStreamConfiguration new];
        format.width = _target.size.width * _scale;
        format.height = _target.size.height * _scale;
        format.showsCursor = YES;
        format.queueDepth = 3;
        format.pixelFormat = kCVPixelFormatType_32BGRA;
        format.minimumFrameInterval = CMTimeMake(1, 60);
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:candidate excludingWindows:@[]];
        _stream = [[SCStream alloc] initWithFilter:filter configuration:format delegate:self];
        if (![_stream addStreamOutput:self type:SCStreamOutputTypeScreen
                sampleHandlerQueue:dispatch_get_main_queue() error:NULL]) { [self fail:5]; return; }
        __weak UBLocalMirror *weak = self;
        [_stream startCaptureWithCompletionHandler:^(NSError *error) {
            if (error) dispatch_async(dispatch_get_main_queue(), ^{
                @autoreleasepool { [weak fail:5]; }
            });
        }];
        return;
    }
    [self fail:5];
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    __weak UBLocalMirror *weak = self;
    dispatch_async(dispatch_get_main_queue(), ^{
        @autoreleasepool {
            @try { if (stream == weak.stream) [weak fail:5]; }
            @catch (NSException *exception) { [weak fail:5]; }
        }
    });
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample
        ofType:(SCStreamOutputType)type {
    @autoreleasepool {
        @try {
            if (stream != _stream || type != SCStreamOutputTypeScreen) return;
            CVImageBufferRef image = CMSampleBufferGetImageBuffer(sample);
            if (!image || !CMSampleBufferDataIsReady(sample)) return;
            IOSurfaceRef surface = CVPixelBufferGetIOSurface(image);
            if (!surface) return;
            [CATransaction begin];
            [CATransaction setDisableActions:YES];
            _overlay.contentView.layer.contents = (__bridge id)surface;
            [CATransaction commit];
            _image = (__bridge id)image;
            _lastFrame = CACurrentMediaTime();
            _status = 1;
        } @catch (NSException *exception) { [self fail:5]; }
    }
}

- (void)tick {
    if (!_display) return;
    CFTimeInterval now = CACurrentMediaTime();
    if (!_status && now - _startTime > 6) { [self fail:5]; return; }
    if (!_overlay) {
        NSScreen *host = nil;
        BOOL registered = NO;
        for (NSScreen *screen in NSScreen.screens) {
            if (screenID(screen) == _host) host = screen;
            if (screenID(screen) == _display.displayID) registered = YES;
        }
        if (registered && host) [self prepare:host];
        return;
    }
    if (_status != 1) return;
    if (!CGRectEqualToRect(CGDisplayBounds(_host), _anchor) ||
        !CGRectEqualToRect(CGDisplayBounds(_display.displayID), _target)) {
        [self fail:4];
        return;
    }
    CGEventRef event = CGEventCreate(NULL);
    if (!event) return;
    CGPoint p = CGEventGetLocation(event);
    CFRelease(event);
    BOOL inside = CGRectContainsPoint(_target, p);
    if (!inside) _lastEscape = 0;
    BOOL esc = CGEventSourceKeyState(kCGEventSourceStateHIDSystemState, 53);
    if (inside && esc && !_escapeHeld) {
        if (_lastEscape && now - _lastEscape < 0.55) {
            CGWarpMouseCursorPosition(CGPointMake(CGRectGetMidX(_anchor), CGRectGetMidY(_anchor)));
            inside = NO;
            _lastEscape = 0;
        } else {
            _lastEscape = now;
        }
    }
    _escapeHeld = esc;
    if (inside && !CGPointEqualToPoint(_lastPoint, p) && now - _lastFrame > 3) {
        if (CGRectContainsPoint(_target, _lastPoint)) {
            // A stationary desktop may have emitted no frames for a long time.
            if (_movingSince && now - _movingSince > 2) { [self fail:5]; return; }
            if (!_movingSince) _movingSince = now;
        }
    } else if (!inside || now - _lastFrame < 1) { _movingSince = 0; }
    _lastPoint = p;
    if (inside == _overlay.visible) return;
    if (inside) {
        [_overlay orderFrontRegardless];
        if (!NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion) {
            CABasicAnimation *slide = [CABasicAnimation animationWithKeyPath:@"transform.translation.x"];
            slide.fromValue = @((_left ? -1 : 1) * _anchor.size.width);
            slide.toValue = @0;
            slide.duration = 0.18;
            slide.timingFunction = [CAMediaTimingFunction functionWithName:kCAMediaTimingFunctionEaseOut];
            [_overlay.contentView.layer addAnimation:slide forKey:@"enter"];
        }
    } else { [_overlay orderOut:nil]; }
}
@end

void *unbezel_virtual_start(bool left, int *error) {
    @autoreleasepool {
        if (![NSThread isMainThread]) { *error = 6; return NULL; }
        if (@available(macOS 14.0, *)) {
            UBLocalMirror *mirror = nil;
            @try {
                mirror = [UBLocalMirror new];
                *error = [mirror start:left];
                if (!*error) return (__bridge_retained void *)mirror;
                [mirror stop];
            } @catch (NSException *exception) { *error = 6; [mirror fail:6]; }
        } else { *error = 3; }
        return NULL;
    }
}

int unbezel_virtual_status(void *handle) {
    @autoreleasepool {
        @try {
            if (![NSThread isMainThread]) return 6;
            if (@available(macOS 14.0, *)) return ((__bridge UBLocalMirror *)handle).status;
        } @catch (NSException *exception) { return 6; }
        return 3;
    }
}

void unbezel_virtual_stop(void *handle) {
    @autoreleasepool {
        @try {
            if (![NSThread isMainThread]) return;
            if (@available(macOS 14.0, *)) {
                UBLocalMirror *mirror = (__bridge_transfer UBLocalMirror *)handle;
                [mirror stop];
            }
        } @catch (NSException *exception) {}
    }
}
