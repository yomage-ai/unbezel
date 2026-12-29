#import <AppKit/AppKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>

typedef const char *(*PrepareFile)(void *, bool *);
typedef void (*ReleaseFile)(void *);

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
