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
    _releaseContext(_context);
}

- (NSString *)filePromiseProvider:(NSFilePromiseProvider *)provider
                 fileNameForType:(NSString *)type {
    return _name;
}

- (NSOperationQueue *)operationQueueForFilePromiseProvider:(NSFilePromiseProvider *)provider {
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
    bool success = false;
    const char *value = _prepare(_context, &success);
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
}
@end

void *unbezel_file_promise(NSString *name, bool folder, void *context,
                           PrepareFile prepare, ReleaseFile releaseContext, NSImage **icon) {
    UnbezelFilePromise *delegate = [UnbezelFilePromise new];
    delegate.name = name;
    delegate.context = context;
    delegate.prepare = prepare;
    delegate.releaseContext = releaseContext;

    NSString *identifier = folder ? @"public.folder" : @"public.data";
    if (@available(macOS 11.0, *)) {
        UTType *type = folder ? UTTypeFolder : UTTypeData;
        if (!folder && name.pathExtension.length) {
            UTType *candidate = [UTType typeWithFilenameExtension:name.pathExtension];
            if ([candidate conformsToType:UTTypeData]) type = candidate;
        }
        identifier = type.identifier;
        *icon = [NSWorkspace.sharedWorkspace iconForContentType:type];
    }
    NSFilePromiseProvider *provider = [[NSFilePromiseProvider alloc] initWithFileType:identifier delegate:delegate];
    provider.userInfo = delegate;
    return (__bridge_retained void *)provider;
}
