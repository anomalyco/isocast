#import <WebKit/WebKit.h>

// One helper, one main-thread page. Only file reads, rasterization and pipe
// writes leave the main thread; no worker calls WebKit.
@interface LocalFiles : NSObject <WKURLSchemeHandler>
@property(nonatomic, readonly) NSURL *entry;
- (instancetype)initWithPath:(NSString *)path root:(NSString *)rootPath suffix:(NSURLComponents *)url own:(BOOL)own noNetwork:(BOOL)noNetwork;
@end

uint64_t nowUS(void);
NSMutableData *record(const char tag[4], size_t length);
NSData *audioRecord(NSString *message);
NSMutableData *picture(uint32_t width, uint32_t height, CGImageRef image, NSData *pdf);
void endInput(void);

@interface Records : NSObject
@property(nonatomic, readonly) BOOL failed;
@property(nonatomic, readonly) BOOL finished;
@property(nonatomic, readonly) BOOL pendingFrame;
- (void)send:(NSData *)data;
- (void)frame:(NSMutableData *)data captured:(uint64_t)when;
- (void)clearFrame;
- (void)fail:(NSString *)reason;
@end
