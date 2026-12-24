// Flat 2D CoreGraphics/AppKit NSPanel and chat-feed view for isocast-chat-hud.
// Palette: #0b0b0c canvas, #141416 chrome/surface, 1px #26262a borders.
// Zero Metal, zero gradients, zero glow, zero shadows, zero side-rule accents,
// zero HTML/markup parsing, zero logging, zero disk writes.
#if !__has_feature(objc_arc)
#error "hud_view.m requires -fobjc-arc"
#endif

#import <AppKit/AppKit.h>
#import <Foundation/Foundation.h>
#include "hud_mac.h"
#include <math.h>

static NSColor *rgb(uint32_t hex) {
    return [NSColor colorWithSRGBRed:((hex >> 16) & 0xff) / 255.0
                               green:((hex >> 8) & 0xff) / 255.0
                                blue:(hex & 0xff) / 255.0
                               alpha:1.0];
}

static NSString *utf8_str(const uint8_t *p, size_t n) {
    if (!p || n == 0) return @"";
    NSString *s = [[NSString alloc] initWithBytes:p length:n encoding:NSUTF8StringEncoding];
    return s ? s : @"";
}

// Lift dark viewer-chosen colors so they remain clearly legible on #0b0b0c.
static NSColor *author_color(uint32_t hex, bool has_color) {
    static const uint32_t kFallback[6] = {
        0x7aa2f7, 0x7dcfff, 0x9ece6a, 0xe0af68, 0xbb9af7, 0xf28b9c
    };
    if (!has_color) return rgb(kFallback[hex % 6]);
    double r = ((hex >> 16) & 0xff) / 255.0;
    double g = ((hex >> 8) & 0xff) / 255.0;
    double b = (hex & 0xff) / 255.0;
    double lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if (lum < 0.50) {
        double t = (0.52 - lum) / (1.0 - lum + 1e-6);
        if (t > 0.78) t = 0.78;
        r = r + (0.92 - r) * t;
        g = g + (0.92 - g) * t;
        b = b + (0.94 - b) * t;
    }
    return [NSColor colorWithSRGBRed:r green:g blue:b alpha:1.0];
}

static void fill_rect(NSRect r, NSColor *c) {
    [c setFill];
    NSRectFill(r);
}

static void draw_box(NSRect r, CGFloat radius, NSColor *fill, NSColor *stroke, CGFloat px) {
    NSRect ir = NSInsetRect(r, px * 0.5, px * 0.5);
    NSBezierPath *path = radius > 0
        ? [NSBezierPath bezierPathWithRoundedRect:ir xRadius:radius yRadius:radius]
        : [NSBezierPath bezierPathWithRect:ir];
    [fill setFill];
    [path fill];
    if (stroke) {
        path.lineWidth = px;
        [stroke setStroke];
        [path stroke];
    }
}

static NSString *role_label(uint32_t roles, uint32_t *bg, uint32_t *bd, uint32_t *fg) {
    if (roles & ISOHUD_ROLE_OWNER) { *bg = 0x291514; *bd = 0x5e2623; *fg = 0xff7068; return @"HOST"; }
    if (roles & ISOHUD_ROLE_MOD)   { *bg = 0x112517; *bd = 0x245432; *fg = 0x4ade72; return @"MOD"; }
    if (roles & ISOHUD_ROLE_VIP)   { *bg = 0x241629; *bd = 0x4f2c5c; *fg = 0xd896f0; return @"VIP"; }
    if (roles & ISOHUD_ROLE_MEMBER){ *bg = 0x262113; *bd = 0x52441e; *fg = 0xf2c14e; return @"SUB"; }
    return nil;
}

@interface IsoHudRow : NSObject
@property (nonatomic, copy) NSString *timeStr;
@property (nonatomic, copy) NSString *channel;
@property (nonatomic, copy) NSString *author;
@property (nonatomic, strong) NSColor *color;
@property (nonatomic, assign) uint32_t roles;
@property (nonatomic, copy) NSString *text;
@property (nonatomic, copy) NSString *reply;
@property (nonatomic, copy) NSString *paid;
@property (nonatomic, copy) NSString *notice;
// Cached layout for a given inner width.
@property (nonatomic, assign) CGFloat cachedW;
@property (nonatomic, assign) CGFloat height;
@property (nonatomic, assign) CGFloat noticeH;
@property (nonatomic, assign) CGFloat replyH;
@property (nonatomic, assign) CGFloat bodyH;
@property (nonatomic, assign) CGFloat badgeW;
@property (nonatomic, assign) CGFloat paidW;
@property (nonatomic, strong) NSAttributedString *bodyAttr;
@property (nonatomic, strong) NSAttributedString *noticeAttr;
@end
@implementation IsoHudRow
@end

@interface IsoHudPanel : NSPanel
@end
@implementation IsoHudPanel
- (BOOL)canBecomeKeyWindow { return YES; }
- (BOOL)canBecomeMainWindow { return NO; }
- (void)keyDown:(NSEvent *)event {
    NSEventModifierFlags m = event.modifierFlags & NSEventModifierFlagDeviceIndependentFlagsMask;
    NSString *ch = event.charactersIgnoringModifiers;
    if (event.keyCode == 53 || ((m & NSEventModifierFlagCommand) && ([ch isEqualToString:@"w"] || [ch isEqualToString:@"q"]))) {
        isohud_push_event(ISOHUD_EV_QUIT);
        return;
    }
    [super keyDown:event];
}
@end

static const CGFloat kHeaderH = 40.0;
static const CGFloat kCoverBannerH = 24.0;
static const CGFloat kFooterH = 28.0;
static const CGFloat kPadX = 12.0;
static const CGFloat kPadY = 12.0;
static const CGFloat kRowGap = 8.0;
static const CGFloat kTimeColW = 36.0;

@interface IsoHudView : NSView {
@public
    BOOL _demo;
    uint32_t _rec, _live, _cover, _dot;
    BOOL _showChannel;
    NSString *_footerL, *_footerR, *_emptyTitle, *_emptySub;
    NSMutableArray<IsoHudRow *> *_rows;
    NSMutableArray<IsoHudRow *> *_staging;
    BOOL _stagingShowChan;
    CGFloat _scrollFromBottom;
    CGFloat _lastContentH;
    CGFloat _lastFeedH;
    NSRect _closeRect;
    NSRect _jumpRect;
    BOOL _hoverClose;
    NSTrackingArea *_track;
    // Cached fonts.
    NSFont *_fTitle, *_fPill, *_fBadge, *_fTime, *_fAuthor, *_fBody, *_fMeta, *_fNotice;
}
- (instancetype)initWithFrame:(NSRect)frame demo:(BOOL)demo;
- (void)clearAll;
@end

@implementation IsoHudView

- (BOOL)isFlipped { return YES; }
- (BOOL)isOpaque { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }

- (instancetype)initWithFrame:(NSRect)frame demo:(BOOL)demo {
    self = [super initWithFrame:frame];
    if (self) {
        _demo = demo;
        _footerL = @"Waiting for isocastd…";
        _footerR = @"";
        _emptyTitle = @"No messages yet";
        _emptySub = @"Waiting for isocastd…";
        _rows = [NSMutableArray array];
        _fTitle  = [NSFont systemFontOfSize:13.0 weight:NSFontWeightSemibold];
        _fPill   = [NSFont systemFontOfSize:10.0 weight:NSFontWeightSemibold];
        _fBadge  = [NSFont systemFontOfSize:8.5 weight:NSFontWeightBold];
        _fTime   = [NSFont monospacedDigitSystemFontOfSize:10.5 weight:NSFontWeightRegular];
        _fAuthor = [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold];
        _fBody   = [NSFont systemFontOfSize:12.5 weight:NSFontWeightRegular];
        _fMeta   = [NSFont monospacedDigitSystemFontOfSize:11.0 weight:NSFontWeightRegular];
        _fNotice = [NSFont systemFontOfSize:11.5 weight:NSFontWeightMedium];
        self.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    }
    return self;
}

- (void)clearAll {
    [_rows removeAllObjects];
    [_staging removeAllObjects];
    _staging = nil;
    _scrollFromBottom = 0;
}

- (void)updateTrackingAreas {
    [super updateTrackingAreas];
    if (_track) [self removeTrackingArea:_track];
    _track = [[NSTrackingArea alloc] initWithRect:self.bounds
                                          options:NSTrackingMouseMoved | NSTrackingMouseEnteredAndExited | NSTrackingActiveAlways
                                            owner:self
                                         userInfo:nil];
    [self addTrackingArea:_track];
}

- (void)mouseMoved:(NSEvent *)event {
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    BOOL h = NSPointInRect(p, _closeRect);
    if (h != _hoverClose) { _hoverClose = h; [self setNeedsDisplayInRect:_closeRect]; }
}

- (void)mouseExited:(NSEvent *)event {
    (void)event;
    if (_hoverClose) { _hoverClose = NO; [self setNeedsDisplayInRect:_closeRect]; }
}

- (void)mouseDown:(NSEvent *)event {
    NSPoint p = [self convertPoint:event.locationInWindow fromView:nil];
    if (NSPointInRect(p, _closeRect)) {
        isohud_push_event(ISOHUD_EV_QUIT);
        return;
    }
    if (_scrollFromBottom > 0 && NSPointInRect(p, _jumpRect)) {
        _scrollFromBottom = 0;
        [self setNeedsDisplay:YES];
        return;
    }
    if (p.y <= kHeaderH) {
        [self.window performWindowDragWithEvent:event];
        return;
    }
    [super mouseDown:event];
}

- (void)scrollWheel:(NSEvent *)event {
    CGFloat maxScroll = fmax(0.0, _lastContentH - _lastFeedH);
    if (maxScroll <= 0.0) {
        if (_scrollFromBottom != 0.0) { _scrollFromBottom = 0.0; [self setNeedsDisplay:YES]; }
        return;
    }
    CGFloat dy = event.hasPreciseScrollingDeltas ? event.scrollingDeltaY : event.scrollingDeltaY * 18.0;
    CGFloat next = fmin(maxScroll, fmax(0.0, _scrollFromBottom + dy));
    if (fabs(next - _scrollFromBottom) > 0.25) {
        _scrollFromBottom = next;
        [self setNeedsDisplay:YES];
    }
}

- (CGFloat)measurePill:(NSString *)label hasDot:(BOOL)hasDot font:(NSFont *)font padX:(CGFloat)padX kern:(CGFloat)kern {
    NSDictionary *a = @{ NSFontAttributeName: font, NSKernAttributeName: @(kern) };
    CGFloat tw = ceil([label sizeWithAttributes:a].width);
    return padX * 2.0 + (hasDot ? 10.0 : 0.0) + tw;
}

- (void)drawPill:(NSRect)r label:(NSString *)label bg:(uint32_t)bg bd:(uint32_t)bd
              fg:(uint32_t)fg dot:(uint32_t)dot hasDot:(BOOL)hasDot font:(NSFont *)font
            padX:(CGFloat)padX kern:(CGFloat)kern px:(CGFloat)px {
    draw_box(r, 3.0, rgb(bg), rgb(bd), px);
    CGFloat tx = r.origin.x + padX;
    if (hasDot) {
        CGFloat ds = 6.0;
        NSRect dr = NSMakeRect(tx, floor(r.origin.y + (r.size.height - ds) * 0.5), ds, ds);
        [rgb(dot) setFill];
        [[NSBezierPath bezierPathWithOvalInRect:dr] fill];
        tx += ds + 4.0;
    }
    NSDictionary *a = @{
        NSFontAttributeName: font,
        NSForegroundColorAttributeName: rgb(fg),
        NSKernAttributeName: @(kern),
    };
    CGSize sz = [label sizeWithAttributes:a];
    CGFloat ty = round(r.origin.y + (r.size.height - sz.height) * 0.5);
    [label drawAtPoint:NSMakePoint(tx, ty) withAttributes:a];
}

- (void)layoutRow:(IsoHudRow *)row width:(CGFloat)w {
    if (fabs(row.cachedW - w) < 0.1) return;
    row.cachedW = w;
    BOOL card = (row.notice.length > 0 || row.paid.length > 0);
    CGFloat innerW = card ? fmax(60.0, w - 18.0) : w;
    CGFloat h = card ? 14.0 : 0.0;

    row.paidW = 0;
    row.noticeH = 0;
    row.noticeAttr = nil;
    if (card) {
        CGFloat indent = 0;
        if (row.paid.length > 0) {
            row.paidW = [self measurePill:row.paid hasDot:NO font:_fBadge padX:5.0 kern:0.3];
            indent = row.paidW + 6.0;
        }
        if (row.notice.length > 0) {
            NSMutableParagraphStyle *ps = [[NSMutableParagraphStyle alloc] init];
            ps.baseWritingDirection = NSWritingDirectionLeftToRight;
            ps.lineBreakMode = NSLineBreakByWordWrapping;
            ps.firstLineHeadIndent = indent;
            ps.minimumLineHeight = 15.0;
            ps.maximumLineHeight = 16.0;
            row.noticeAttr = [[NSAttributedString alloc] initWithString:row.notice attributes:@{
                NSFontAttributeName: _fNotice,
                NSForegroundColorAttributeName: rgb(0xd8d8de),
                NSParagraphStyleAttributeName: ps,
            }];
            NSRect nb = [row.noticeAttr boundingRectWithSize:NSMakeSize(innerW, 10000.0)
                                                     options:NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingUsesFontLeading];
            row.noticeH = fmax(16.0, ceil(nb.size.height));
        } else {
            row.noticeH = 16.0;
        }
        h += row.noticeH;
        if (row.text.length > 0) h += 4.0;
    }

    row.replyH = 0;
    if (row.reply.length > 0 && row.text.length > 0) {
        row.replyH = 15.0;
        h += row.replyH + 1.0;
    }

    row.badgeW = 0;
    row.bodyH = 0;
    row.bodyAttr = nil;
    if (row.text.length > 0 || !card) {
        uint32_t bg = 0, bd = 0, fg = 0;
        NSString *rl = role_label(row.roles, &bg, &bd, &fg);
        CGFloat lead = card ? 0.0 : kTimeColW;
        CGFloat firstLead = lead;
        if (rl) {
            row.badgeW = [self measurePill:rl hasDot:NO font:_fBadge padX:4.0 kern:0.4];
            firstLead += row.badgeW + 5.0;
        }
        NSMutableParagraphStyle *ps = [[NSMutableParagraphStyle alloc] init];
        ps.baseWritingDirection = NSWritingDirectionLeftToRight;
        ps.lineBreakMode = NSLineBreakByWordWrapping;
        ps.firstLineHeadIndent = firstLead;
        ps.headIndent = lead;
        ps.minimumLineHeight = 17.0;
        ps.maximumLineHeight = 18.0;

        NSMutableAttributedString *ms = [[NSMutableAttributedString alloc] init];
        if (_showChannel && row.channel.length > 0) {
            NSString *ct = [NSString stringWithFormat:@"#%@ ", row.channel];
            [ms appendAttributedString:[[NSAttributedString alloc] initWithString:ct attributes:@{
                NSFontAttributeName: _fTime,
                NSForegroundColorAttributeName: rgb(0x6e6e78),
                NSParagraphStyleAttributeName: ps,
            }]];
        }
        NSString *an = row.author.length > 0 ? row.author : @"viewer";
        [ms appendAttributedString:[[NSAttributedString alloc] initWithString:an attributes:@{
            NSFontAttributeName: _fAuthor,
            NSForegroundColorAttributeName: row.color,
            NSParagraphStyleAttributeName: ps,
        }]];
        if (row.text.length > 0) {
            NSString *sep = [@"  " stringByAppendingString:row.text];
            [ms appendAttributedString:[[NSAttributedString alloc] initWithString:sep attributes:@{
                NSFontAttributeName: _fBody,
                NSForegroundColorAttributeName: rgb(0xe6e6ec),
                NSParagraphStyleAttributeName: ps,
            }]];
        }
        row.bodyAttr = ms;
        NSRect bb = [ms boundingRectWithSize:NSMakeSize(innerW, 20000.0)
                                     options:NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingUsesFontLeading];
        row.bodyH = fmax(17.0, ceil(bb.size.height));
        h += row.bodyH;
    }
    row.height = h;
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    NSRect b = self.bounds;
    CGFloat W = b.size.width;
    CGFloat H = b.size.height;
    CGFloat scale = self.window ? fmax(1.0, self.window.backingScaleFactor) : 1.0;
    CGFloat px = 1.0 / scale;

    // Base canvas.
    fill_rect(b, rgb(0x0b0b0c));

    // Header bar (#141416).
    fill_rect(NSMakeRect(0, 0, W, kHeaderH), rgb(0x141416));
    fill_rect(NSMakeRect(0, kHeaderH - px, W, px), rgb(0x26262a));

    // Title + optional DEMO badge.
    NSDictionary *ta = @{ NSFontAttributeName: _fTitle, NSForegroundColorAttributeName: rgb(0xf2f2f5) };
    CGSize tsz = [@"Chat" sizeWithAttributes:ta];
    [@"Chat" drawAtPoint:NSMakePoint(kPadX, floor((kHeaderH - tsz.height) * 0.5)) withAttributes:ta];
    if (_demo) {
        CGFloat dw = [self measurePill:@"DEMO" hasDot:NO font:_fBadge padX:5.0 kern:0.6];
        NSRect dr = NSMakeRect(kPadX + ceil(tsz.width) + 8.0, round((kHeaderH - 16.0) * 0.5), dw, 16.0);
        [self drawPill:dr label:@"DEMO" bg:0x262113 bd:0x5c4b1e fg:0xf2c14e dot:0 hasDot:NO font:_fBadge padX:5.0 kern:0.6 px:px];
    }

    // Close button (far right).
    _closeRect = NSMakeRect(W - 30.0, floor((kHeaderH - 22.0) * 0.5), 22.0, 22.0);
    if (_hoverClose) {
        draw_box(_closeRect, 3.0, rgb(0x202024), rgb(0x2e2e34), px);
    }
    NSBezierPath *xp = [NSBezierPath bezierPath];
    CGFloat cx = floor(NSMidX(_closeRect)) + 0.5;
    CGFloat cy = floor(NSMidY(_closeRect)) + 0.5;
    [xp moveToPoint:NSMakePoint(cx - 4.0, cy - 4.0)];
    [xp lineToPoint:NSMakePoint(cx + 4.0, cy + 4.0)];
    [xp moveToPoint:NSMakePoint(cx + 4.0, cy - 4.0)];
    [xp lineToPoint:NSMakePoint(cx - 4.0, cy + 4.0)];
    xp.lineWidth = 1.25;
    xp.lineCapStyle = NSLineCapStyleSquare;
    [rgb(_hoverClose ? 0xf2f2f5 : 0x6e6e78) setStroke];
    [xp stroke];

    // Tally pills: REC | LIVE | COVER (right-aligned before close button).
    NSString *recLbl = (_rec == ISOHUD_REC_PAUSED) ? @"PAUSED" : @"REC";
    uint32_t recBg = 0x101012, recBd = 0x26262a, recFg = 0x63636d, recDot = 0x383842;
    if (_rec == ISOHUD_REC_ON) { recBg = 0x2a1211; recBd = 0x6b2522; recFg = 0xff6b63; recDot = 0xff4d43; }
    else if (_rec == ISOHUD_REC_STARTING || _rec == ISOHUD_REC_PAUSED) { recBg = 0x262113; recBd = 0x5c4b1e; recFg = 0xf2c14e; recDot = 0xf2c14e; }

    NSString *liveLbl = @"LIVE";
    uint32_t liveBg = 0x101012, liveBd = 0x26262a, liveFg = 0x63636d, liveDot = 0x383842;
    if (!_demo) {
        if (_live == ISOHUD_LIVE_ON) { liveBg = 0x102617; liveBd = 0x245933; liveFg = 0x4ade72; liveDot = 0x3dcb63; }
        else if (_live == ISOHUD_LIVE_CONNECTING) { liveLbl = @"CONN"; liveBg = 0x262113; liveBd = 0x5c4b1e; liveFg = 0xf2c14e; liveDot = 0xf2c14e; }
        else if (_live == ISOHUD_LIVE_RECONNECTING) { liveLbl = @"RETRY"; liveBg = 0x262113; liveBd = 0x5c4b1e; liveFg = 0xf2c14e; liveDot = 0xf2c14e; }
        else if (_live == ISOHUD_LIVE_FAILED) { liveLbl = @"ERR"; liveBg = 0x2a1211; liveBd = 0x6b2522; liveFg = 0xff6b63; liveDot = 0xff4d43; }
    }

    uint32_t covBg = 0x101012, covBd = 0x26262a, covFg = 0x63636d, covDot = 0x383842;
    if (_cover != 0) { covBg = 0xedb93e; covBd = 0xf2c14e; covFg = 0x1a1408; covDot = 0x1a1408; }

    CGFloat pillH = 20.0;
    CGFloat py = floor((kHeaderH - pillH) * 0.5);
    CGFloat rx = _closeRect.origin.x - 8.0;
    CGFloat cw = [self measurePill:@"COVER" hasDot:YES font:_fPill padX:6.0 kern:0.5];
    rx -= cw;
    [self drawPill:NSMakeRect(rx, py, cw, pillH) label:@"COVER" bg:covBg bd:covBd fg:covFg dot:covDot hasDot:YES font:_fPill padX:6.0 kern:0.5 px:px];
    CGFloat lw = [self measurePill:liveLbl hasDot:YES font:_fPill padX:6.0 kern:0.5];
    rx -= (lw + 5.0);
    [self drawPill:NSMakeRect(rx, py, lw, pillH) label:liveLbl bg:liveBg bd:liveBd fg:liveFg dot:liveDot hasDot:YES font:_fPill padX:6.0 kern:0.5 px:px];
    CGFloat rw = [self measurePill:recLbl hasDot:YES font:_fPill padX:6.0 kern:0.5];
    rx -= (rw + 5.0);
    [self drawPill:NSMakeRect(rx, py, rw, pillH) label:recLbl bg:recBg bd:recBd fg:recFg dot:recDot hasDot:YES font:_fPill padX:6.0 kern:0.5 px:px];

    // Optional Cover banner when Cover is active.
    CGFloat feedTop = kHeaderH;
    if (_cover != 0) {
        fill_rect(NSMakeRect(0, feedTop, W, kCoverBannerH), rgb(0x211c0f));
        fill_rect(NSMakeRect(0, feedTop + kCoverBannerH - px, W, px), rgb(0x4a3c18));
        NSDictionary *ca = @{ NSFontAttributeName: _fNotice, NSForegroundColorAttributeName: rgb(0xf2c14e) };
        NSString *ct = @"Program covered · viewers hidden, mics muted";
        CGSize csz = [ct sizeWithAttributes:ca];
        [ct drawAtPoint:NSMakePoint(kPadX, floor(feedTop + (kCoverBannerH - csz.height) * 0.5)) withAttributes:ca];
        feedTop += kCoverBannerH;
    }

    // Feed region.
    CGFloat feedH = fmax(0.0, H - feedTop - kFooterH);
    NSRect feedRect = NSMakeRect(px, feedTop, fmax(0.0, W - 2.0 * px), feedH);
    _lastFeedH = feedH;
    _jumpRect = NSZeroRect;

    [NSGraphicsContext saveGraphicsState];
    NSRectClip(feedRect);

    if (_rows.count == 0) {
        _lastContentH = 0;
        NSDictionary *e1 = @{ NSFontAttributeName: _fAuthor, NSForegroundColorAttributeName: rgb(0x9a9aa4) };
        NSDictionary *e2 = @{ NSFontAttributeName: _fMeta, NSForegroundColorAttributeName: rgb(0x63636d) };
        CGSize s1 = [_emptyTitle sizeWithAttributes:e1];
        CGSize s2 = [_emptySub sizeWithAttributes:e2];
        CGFloat total = s1.height + (_emptySub.length > 0 ? 4.0 + s2.height : 0.0);
        CGFloat ey = floor(feedTop + (feedH - total) * 0.5);
        [_emptyTitle drawAtPoint:NSMakePoint(floor((W - s1.width) * 0.5), ey) withAttributes:e1];
        if (_emptySub.length > 0) {
            [_emptySub drawAtPoint:NSMakePoint(floor((W - s2.width) * 0.5), ey + s1.height + 4.0) withAttributes:e2];
        }
    } else {
        CGFloat rowW = fmax(80.0, W - kPadX * 2.0);
        CGFloat contentH = kPadY * 2.0;
        for (NSUInteger i = 0; i < _rows.count; i++) {
            IsoHudRow *r = _rows[i];
            [self layoutRow:r width:rowW];
            contentH += r.height + (i + 1 < _rows.count ? kRowGap : 0.0);
        }
        _lastContentH = contentH;
        CGFloat maxScroll = fmax(0.0, contentH - feedH);
        if (_scrollFromBottom > maxScroll) _scrollFromBottom = maxScroll;
        CGFloat startY = (contentH <= feedH)
            ? (feedTop + kPadY)
            : (feedTop + feedH - contentH + _scrollFromBottom + kPadY);

        NSDictionary *timeAttr = @{ NSFontAttributeName: _fTime, NSForegroundColorAttributeName: rgb(0x62626c) };
        NSMutableParagraphStyle *rps = [[NSMutableParagraphStyle alloc] init];
        rps.baseWritingDirection = NSWritingDirectionLeftToRight;
        rps.lineBreakMode = NSLineBreakByTruncatingTail;
        NSDictionary *replyAttr = @{
            NSFontAttributeName: _fMeta,
            NSForegroundColorAttributeName: rgb(0x7c7c86),
            NSParagraphStyleAttributeName: rps,
        };

        CGFloat y = startY;
        for (IsoHudRow *r in _rows) {
            CGFloat rh = r.height;
            if (y + rh >= feedTop && y <= feedTop + feedH) {
                BOOL card = (r.notice.length > 0 || r.paid.length > 0);
                CGFloat ix = kPadX;
                CGFloat iw = rowW;
                CGFloat iy = floor(y);
                if (card) {
                    draw_box(NSMakeRect(kPadX, iy, rowW, rh), 3.0, rgb(0x141416), rgb(0x26262a), px);
                    ix += 9.0;
                    iw -= 18.0;
                    iy += 7.0;
                    if (r.paid.length > 0) {
                        [self drawPill:NSMakeRect(ix, iy + 1.0, r.paidW, 14.0) label:r.paid
                                    bg:0x262113 bd:0x5c4b1e fg:0xf2c14e dot:0 hasDot:NO
                                  font:_fBadge padX:5.0 kern:0.3 px:px];
                    }
                    if (r.noticeAttr) {
                        [r.noticeAttr drawWithRect:NSMakeRect(ix, iy, iw, r.noticeH)
                                           options:NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingUsesFontLeading];
                    }
                    iy += r.noticeH + (r.text.length > 0 ? 4.0 : 0.0);
                }
                CGFloat lead = card ? 0.0 : kTimeColW;
                if (r.replyH > 0) {
                    NSString *rt = [NSString stringWithFormat:@"↳ Replying to @%@", r.reply];
                    [rt drawInRect:NSMakeRect(ix + lead, iy, fmax(20.0, iw - lead), r.replyH) withAttributes:replyAttr];
                    iy += r.replyH + 1.0;
                }
                if (r.bodyAttr) {
                    if (!card && r.timeStr.length > 0) {
                        [r.timeStr drawAtPoint:NSMakePoint(ix, iy + 3.0) withAttributes:timeAttr];
                    }
                    if (r.badgeW > 0) {
                        uint32_t bg = 0, bd = 0, fg = 0;
                        NSString *rl = role_label(r.roles, &bg, &bd, &fg);
                        if (rl) {
                            [self drawPill:NSMakeRect(ix + lead, iy + 2.0, r.badgeW, 14.0)
                                     label:rl bg:bg bd:bd fg:fg dot:0 hasDot:NO
                                      font:_fBadge padX:4.0 kern:0.4 px:px];
                        }
                    }
                    [r.bodyAttr drawWithRect:NSMakeRect(ix, iy, iw, r.bodyH)
                                     options:NSStringDrawingUsesLineFragmentOrigin | NSStringDrawingUsesFontLeading];
                }
            }
            y += rh + kRowGap;
        }

        if (maxScroll > 0.0 && _scrollFromBottom > 0.0) {
            CGFloat thumbH = fmax(24.0, (feedH / contentH) * (feedH - 8.0));
            CGFloat frac = 1.0 - (_scrollFromBottom / maxScroll);
            CGFloat ty = feedTop + 4.0 + frac * (feedH - 8.0 - thumbH);
            fill_rect(NSMakeRect(W - 5.0, floor(ty), 3.0, floor(thumbH)), rgb(0x32323a));

            CGFloat jw = [self measurePill:@"Jump to latest" hasDot:NO font:_fMeta padX:10.0 kern:0.0];
            _jumpRect = NSMakeRect(floor((W - jw) * 0.5), feedTop + feedH - 30.0, jw, 22.0);
            [self drawPill:_jumpRect label:@"Jump to latest" bg:0x141416 bd:0x34343c fg:0xe2e2e8 dot:0 hasDot:NO font:_fMeta padX:10.0 kern:0.0 px:px];
        }
    }
    [NSGraphicsContext restoreGraphicsState];

    // Footer bar (#141416).
    CGFloat fy = H - kFooterH;
    fill_rect(NSMakeRect(0, fy, W, kFooterH), rgb(0x141416));
    fill_rect(NSMakeRect(0, fy, W, px), rgb(0x26262a));

    uint32_t dotHex = 0x5c5c66;
    if (_dot == ISOHUD_DOT_OK) dotHex = 0x3dcb63;
    else if (_dot == ISOHUD_DOT_WARN) dotHex = 0xf2c14e;
    else if (_dot == ISOHUD_DOT_BAD) dotHex = 0xff4d43;
    [rgb(dotHex) setFill];
    [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(kPadX, floor(fy + (kFooterH - 6.0) * 0.5), 6.0, 6.0)] fill];

    NSDictionary *fra = @{ NSFontAttributeName: _fMeta, NSForegroundColorAttributeName: rgb(0x6e6e78) };
    CGFloat rightW = 0;
    if (_footerR.length > 0) {
        CGSize rsz = [_footerR sizeWithAttributes:fra];
        rightW = ceil(rsz.width) + 10.0;
        [_footerR drawAtPoint:NSMakePoint(W - kPadX - ceil(rsz.width), floor(fy + (kFooterH - rsz.height) * 0.5)) withAttributes:fra];
    }
    NSMutableParagraphStyle *fps = [[NSMutableParagraphStyle alloc] init];
    fps.lineBreakMode = NSLineBreakByTruncatingTail;
    fps.baseWritingDirection = NSWritingDirectionLeftToRight;
    NSDictionary *fla = @{
        NSFontAttributeName: _fMeta,
        NSForegroundColorAttributeName: rgb(0x8e8e98),
        NSParagraphStyleAttributeName: fps,
    };
    CGFloat lx = kPadX + 12.0;
    CGFloat lmax = fmax(20.0, W - lx - kPadX - rightW);
    CGFloat lh = ceil([@"Ag" sizeWithAttributes:fla].height);
    [_footerL drawInRect:NSMakeRect(lx, floor(fy + (kFooterH - lh) * 0.5), lmax, lh) withAttributes:fla];

    // Outer 1px #26262a border (all 4 sides, exact physical pixel).
    NSColor *bd = rgb(0x26262a);
    fill_rect(NSMakeRect(0, 0, W, px), bd);
    fill_rect(NSMakeRect(0, H - px, W, px), bd);
    fill_rect(NSMakeRect(0, 0, px, H), bd);
    fill_rect(NSMakeRect(W - px, 0, px, H), bd);
}

@end

static IsoHudPanel *s_panel = nil;
static IsoHudView *s_view = nil;

NSPanel *isohud_create_panel(uint32_t w, uint32_t h, bool always_on_top, bool demo_mode) {
    NSWindowStyleMask mask = NSWindowStyleMaskBorderless | NSWindowStyleMaskResizable | NSWindowStyleMaskNonactivatingPanel;
    NSRect rect = NSMakeRect(80, 80, (CGFloat)w, (CGFloat)h);
    NSScreen *scr = NSScreen.mainScreen;
    if (scr) {
        NSRect vf = scr.visibleFrame;
        rect.origin.x = floor(vf.origin.x + (vf.size.width - (CGFloat)w) * 0.5);
        rect.origin.y = floor(vf.origin.y + (vf.size.height - (CGFloat)h) * 0.5);
    }
    s_panel = [[IsoHudPanel alloc] initWithContentRect:rect
                                             styleMask:mask
                                               backing:NSBackingStoreBuffered
                                                 defer:NO];
    s_panel.releasedWhenClosed = NO;
    s_panel.restorable = NO;
    s_panel.hasShadow = NO;
    s_panel.opaque = YES;
    s_panel.hidesOnDeactivate = NO;
    s_panel.becomesKeyOnlyIfNeeded = YES;
    s_panel.sharingType = NSWindowSharingReadOnly;
    s_panel.title = demo_mode ? @"Isocast Chat (Demo)" : @"Isocast Chat";
    s_panel.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    s_panel.backgroundColor = rgb(0x0b0b0c);
    s_panel.minSize = NSMakeSize(260, 180);
    if (always_on_top) {
        s_panel.floatingPanel = YES;
        s_panel.level = NSFloatingWindowLevel;
        s_panel.collectionBehavior = NSWindowCollectionBehaviorCanJoinAllSpaces | NSWindowCollectionBehaviorFullScreenAuxiliary;
    } else {
        s_panel.floatingPanel = NO;
        s_panel.level = NSNormalWindowLevel;
    }
    s_view = [[IsoHudView alloc] initWithFrame:NSMakeRect(0, 0, (CGFloat)w, (CGFloat)h) demo:demo_mode];
    s_panel.contentView = s_view;
    [s_panel orderFrontRegardless];
    [s_panel displayIfNeeded];
    return s_panel;
}

void isohud_destroy_panel(void) {
    if (s_view) { [s_view clearAll]; s_view = nil; }
    if (s_panel) { [s_panel orderOut:nil]; [s_panel close]; s_panel = nil; }
}

void isohud_view_set_tally(uint32_t rec, uint32_t live, uint32_t cover, uint32_t dot,
                           const uint8_t *fl, size_t fl_len,
                           const uint8_t *fr, size_t fr_len,
                           const uint8_t *et, size_t et_len,
                           const uint8_t *es, size_t es_len) {
    if (!s_view) return;
    s_view->_rec = rec;
    s_view->_live = live;
    s_view->_cover = cover;
    s_view->_dot = dot;
    s_view->_footerL = utf8_str(fl, fl_len);
    s_view->_footerR = utf8_str(fr, fr_len);
    s_view->_emptyTitle = utf8_str(et, et_len);
    s_view->_emptySub = utf8_str(es, es_len);
    [s_view setNeedsDisplay:YES];
}

void isohud_view_begin_rows(uint32_t count, uint32_t show_channel) {
    if (!s_view) return;
    s_view->_staging = [NSMutableArray arrayWithCapacity:count];
    s_view->_stagingShowChan = (show_channel != 0);
}

void isohud_view_push_row(const uint8_t *ts, size_t ts_len,
                          const uint8_t *ch, size_t ch_len,
                          const uint8_t *au, size_t au_len,
                          uint32_t color_rgb, uint32_t has_color, uint32_t roles,
                          const uint8_t *tx, size_t tx_len,
                          const uint8_t *rp, size_t rp_len,
                          const uint8_t *pd, size_t pd_len,
                          const uint8_t *nt, size_t nt_len) {
    if (!s_view || !s_view->_staging) return;
    IsoHudRow *r = [[IsoHudRow alloc] init];
    r.timeStr = utf8_str(ts, ts_len);
    r.channel = utf8_str(ch, ch_len);
    r.author = utf8_str(au, au_len);
    r.color = author_color(color_rgb, has_color != 0);
    r.roles = roles;
    r.text = utf8_str(tx, tx_len);
    r.reply = utf8_str(rp, rp_len);
    r.paid = utf8_str(pd, pd_len);
    r.notice = utf8_str(nt, nt_len);
    r.cachedW = -1.0;
    [s_view->_staging addObject:r];
}

void isohud_view_end_rows(void) {
    if (!s_view || !s_view->_staging) return;
    s_view->_rows = s_view->_staging;
    s_view->_staging = nil;
    s_view->_showChannel = s_view->_stagingShowChan;
    [s_view setNeedsDisplay:YES];
}
