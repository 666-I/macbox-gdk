#!/bin/sh
# Builds the lightweight native macOS Dino Runner displayed while cold shaders precompile.
# Usage: sh tools/macos/dino-precompile.sh <output_binary>
set -eu
OUT="${1:?usage: dino-precompile.sh <output_binary>}"
mkdir -p "$(dirname "$OUT")"
TMP="${OUT}.tmp.$$.m"
trap 'rm -f "$TMP"' EXIT
cat <<'OBJC_EOF' > "$TMP"
// Lightweight native macOS Dino Runner displayed while cold shaders precompile.
// Build: clang -O2 -fobjc-arc -framework Cocoa tools/macos/dino-precompile.m -o target/metal/macbox-dino
// Usage: macbox-dino <cache_shaders_dir> <expected_count> <worker_pid>
// Exit codes: 0 = precompile finished, 1 = user pressed K to skip, 2 = user closed window (abort).

#import <Cocoa/Cocoa.h>
#include <dirent.h>
#include <signal.h>
#include <sys/stat.h>
#include <unistd.h>

typedef struct {
    CGFloat x;
    CGFloat w;
    CGFloat h;
} Cactus;

static NSUInteger count_cached_shaders(NSString *rootDir) {
    if (!rootDir.length) return 0;
    DIR *top = opendir(rootDir.UTF8String);
    if (!top) return 0;
    NSUInteger best = 0;
    struct dirent *de;
    while ((de = readdir(top)) != NULL) {
        if (de->d_name[0] == '.') continue;
        NSString *sub = [rootDir stringByAppendingPathComponent:[NSString stringWithUTF8String:de->d_name]];
        DIR *d1 = opendir(sub.UTF8String);
        if (!d1) continue;
        NSUInteger total = 0;
        struct dirent *e1;
        while ((e1 = readdir(d1)) != NULL) {
            if (e1->d_name[0] == '.') continue;
            NSString *bucket = [sub stringByAppendingPathComponent:[NSString stringWithUTF8String:e1->d_name]];
            DIR *d2 = opendir(bucket.UTF8String);
            if (!d2) continue;
            struct dirent *e2;
            while ((e2 = readdir(d2)) != NULL) {
                if (e2->d_name[0] != '.') total++;
            }
            closedir(d2);
        }
        closedir(d1);
        if (total > best) best = total;
    }
    closedir(top);
    return best;
}

@interface DinoView : NSView
@property (nonatomic, copy) NSString *cacheDir;
@property (nonatomic, assign) NSUInteger expected;
@property (nonatomic, assign) pid_t workerPid;
@property (nonatomic, assign) NSUInteger compiled;
@property (nonatomic, assign) int exitCode;
@end

@implementation DinoView {
    CGFloat _dinoY;
    CGFloat _dinoVy;
    BOOL _onGround;
    BOOL _gameOver;
    CGFloat _speed;
    CGFloat _dist;
    NSUInteger _score;
    NSUInteger _highScore;
    NSUInteger _tick;
    Cactus _cacti[4];
    int _cactusCount;
    CGFloat _spawnCooldown;
    NSTimer *_frameTimer;
    NSTimer *_pollTimer;
}

- (instancetype)initWithFrame:(NSRect)frame {
    self = [super initWithFrame:frame];
    if (self) {
        _exitCode = 2;
        [self resetGame];
    }
    return self;
}

- (BOOL)acceptsFirstResponder { return YES; }

- (void)resetGame {
    _dinoY = 0;
    _dinoVy = 0;
    _onGround = YES;
    _gameOver = NO;
    _speed = 6.2;
    _dist = 0;
    _score = 0;
    _cactusCount = 0;
    _spawnCooldown = 45;
}

- (void)startTimers {
    _frameTimer = [NSTimer scheduledTimerWithTimeInterval:1.0 / 60.0
                                                   target:self
                                                 selector:@selector(stepFrame)
                                                 userInfo:nil
                                                  repeats:YES];
    _pollTimer = [NSTimer scheduledTimerWithTimeInterval:0.5
                                                  target:self
                                                selector:@selector(pollWorker)
                                                userInfo:nil
                                                 repeats:YES];
    [self pollWorker];
}

- (void)pollWorker {
    self.compiled = count_cached_shaders(self.cacheDir);
    if (self.workerPid > 0 && kill(self.workerPid, 0) != 0) {
        self.exitCode = 0;
        [_frameTimer invalidate];
        [_pollTimer invalidate];
        [NSApp terminate:nil];
    }
}

- (void)jumpOrRestart {
    if (_gameOver) {
        [self resetGame];
        return;
    }
    if (_onGround) {
        _dinoVy = 12.8;
        _onGround = NO;
    }
}

- (void)keyDown:(NSEvent *)event {
    NSString *chars = event.charactersIgnoringModifiers.lowercaseString;
    unsigned short kc = event.keyCode;
    if (kc == 49 || kc == 126) { // Space or Up Arrow
        [self jumpOrRestart];
        return;
    }
    if ([chars isEqualToString:@"k"]) {
        self.exitCode = 1;
        if (self.workerPid > 0) kill(self.workerPid, SIGTERM);
        [_frameTimer invalidate];
        [_pollTimer invalidate];
        [NSApp terminate:nil];
        return;
    }
    if (kc == 53) { // Esc -> abort
        self.exitCode = 2;
        if (self.workerPid > 0) kill(self.workerPid, SIGTERM);
        [_frameTimer invalidate];
        [_pollTimer invalidate];
        [NSApp terminate:nil];
        return;
    }
}

- (void)stepFrame {
    _tick++;
    if (!_gameOver) {
        _dinoY += _dinoVy;
        if (!_onGround) {
            _dinoVy -= 0.72;
            if (_dinoY <= 0) {
                _dinoY = 0;
                _dinoVy = 0;
                _onGround = YES;
            }
        }
        _speed = fmin(12.5, 6.2 + _dist * 0.00025);
        _dist += _speed;
        _score = (NSUInteger)(_dist / 10.0);
        if (_score > _highScore) _highScore = _score;

        _spawnCooldown -= 1.0;
        if (_spawnCooldown <= 0 && _cactusCount < 4) {
            Cactus c;
            c.x = self.bounds.size.width + 20;
            c.w = (arc4random_uniform(2) == 0) ? 16 : 26;
            c.h = 26 + (CGFloat)arc4random_uniform(20);
            _cacti[_cactusCount++] = c;
            _spawnCooldown = 48 + (CGFloat)arc4random_uniform(45);
        }

        NSRect dinoBox = NSMakeRect(76, 62 + _dinoY + 2, 24, 34);
        int kept = 0;
        for (int i = 0; i < _cactusCount; i++) {
            _cacti[i].x -= _speed;
            if (_cacti[i].x + _cacti[i].w > -10) {
                NSRect cBox = NSMakeRect(_cacti[i].x + 2, 62, _cacti[i].w - 4, _cacti[i].h - 3);
                if (NSIntersectsRect(dinoBox, cBox)) {
                    _gameOver = YES;
                }
                _cacti[kept++] = _cacti[i];
            }
        }
        _cactusCount = kept;
    }
    [self setNeedsDisplay:YES];
}

- (void)drawRect:(NSRect)dirtyRect {
    NSRect b = self.bounds;
    [[NSColor colorWithSRGBRed:0.09 green:0.10 blue:0.12 alpha:1.0] setFill];
    NSRectFill(b);

    // Top progress header
    CGFloat pct = self.expected > 0 ? fmin(1.0, (CGFloat)self.compiled / (CGFloat)self.expected) : 0.0;
    NSString *title = [NSString stringWithFormat:@"MacBox GDK  —  Precompiling Shaders: %lu / ~%lu (%.0f%%)",
                       (unsigned long)self.compiled, (unsigned long)self.expected, pct * 100.0];
    NSDictionary *titleAttrs = @{
        NSFontAttributeName: [NSFont monospacedSystemFontOfSize:14 weight:NSFontWeightSemibold],
        NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:0.92 green:0.94 blue:0.98 alpha:1.0]
    };
    [title drawAtPoint:NSMakePoint(24, b.size.height - 34) withAttributes:titleAttrs];

    NSRect barBg = NSMakeRect(24, b.size.height - 56, b.size.width - 48, 12);
    [[NSColor colorWithSRGBRed:0.20 green:0.22 blue:0.27 alpha:1.0] setFill];
    [[NSBezierPath bezierPathWithRoundedRect:barBg xRadius:6 yRadius:6] fill];
    if (pct > 0.005) {
        NSRect barFg = NSMakeRect(24, b.size.height - 56, (b.size.width - 48) * pct, 12);
        [[NSColor colorWithSRGBRed:0.28 green:0.82 blue:0.48 alpha:1.0] setFill];
        [[NSBezierPath bezierPathWithRoundedRect:barFg xRadius:6 yRadius:6] fill];
    }

    // Score
    NSString *scoreStr = [NSString stringWithFormat:@"HI %05lu   %05lu",
                          (unsigned long)_highScore, (unsigned long)_score];
    NSDictionary *scoreAttrs = @{
        NSFontAttributeName: [NSFont monospacedSystemFontOfSize:13 weight:NSFontWeightMedium],
        NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:0.70 green:0.75 blue:0.82 alpha:1.0]
    };
    NSSize ss = [scoreStr sizeWithAttributes:scoreAttrs];
    [scoreStr drawAtPoint:NSMakePoint(b.size.width - ss.width - 24, b.size.height - 82) withAttributes:scoreAttrs];

    // Ground line
    CGFloat groundY = 62;
    [[NSColor colorWithSRGBRed:0.45 green:0.50 blue:0.58 alpha:1.0] setFill];
    NSRectFill(NSMakeRect(20, groundY - 2, b.size.width - 40, 2));

    // Pixel-art Dino
    CGFloat dx = 72, dy = groundY + _dinoY;
    [[NSColor colorWithSRGBRed:0.35 green:0.90 blue:0.55 alpha:1.0] setFill];
    NSRectFill(NSMakeRect(dx + 12, dy + 24, 18, 14)); // head
    NSRectFill(NSMakeRect(dx + 4, dy + 10, 20, 16));  // body
    NSRectFill(NSMakeRect(dx, dy + 14, 6, 8));        // tail
    NSRectFill(NSMakeRect(dx + 22, dy + 16, 6, 4));   // arm
    BOOL legToggle = ((_tick / 6) % 2) == 0 || !_onGround;
    NSRectFill(NSMakeRect(dx + 7, dy + (legToggle ? 0 : 4), 5, 10));
    NSRectFill(NSMakeRect(dx + 16, dy + (legToggle ? 4 : 0), 5, 10));
    [[NSColor colorWithSRGBRed:0.09 green:0.10 blue:0.12 alpha:1.0] setFill];
    NSRectFill(NSMakeRect(dx + 22, dy + 32, 3, 3));   // eye

    // Cacti
    [[NSColor colorWithSRGBRed:0.95 green:0.45 blue:0.35 alpha:1.0] setFill];
    for (int i = 0; i < _cactusCount; i++) {
        Cactus c = _cacti[i];
        NSRectFill(NSMakeRect(c.x + c.w * 0.3, groundY, c.w * 0.4, c.h));
        NSRectFill(NSMakeRect(c.x, groundY + c.h * 0.4, c.w * 0.35, 5));
        NSRectFill(NSMakeRect(c.x, groundY + c.h * 0.4, 4, c.h * 0.3));
        NSRectFill(NSMakeRect(c.x + c.w * 0.65, groundY + c.h * 0.55, c.w * 0.35, 5));
        NSRectFill(NSMakeRect(c.x + c.w - 4, groundY + c.h * 0.55, 4, c.h * 0.25));
    }

    if (_gameOver) {
        NSString *go = @"GAME OVER  —  Press SPACE to play again";
        NSDictionary *goAttrs = @{
            NSFontAttributeName: [NSFont monospacedSystemFontOfSize:15 weight:NSFontWeightBold],
            NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:0.98 green:0.78 blue:0.30 alpha:1.0]
        };
        NSSize gs = [go sizeWithAttributes:goAttrs];
        [go drawAtPoint:NSMakePoint((b.size.width - gs.width) / 2.0, 140) withAttributes:goAttrs];
    }

    // Bottom hint bar
    NSString *hint = @"SPACE / UP: Jump    |    Press K to skip precompile & launch now    |    ESC: Cancel";
    NSDictionary *hintAttrs = @{
        NSFontAttributeName: [NSFont monospacedSystemFontOfSize:12 weight:NSFontWeightRegular],
        NSForegroundColorAttributeName: [NSColor colorWithSRGBRed:0.65 green:0.70 blue:0.78 alpha:1.0]
    };
    NSSize hs = [hint sizeWithAttributes:hintAttrs];
    [hint drawAtPoint:NSMakePoint((b.size.width - hs.width) / 2.0, 20) withAttributes:hintAttrs];
}
@end

@interface DinoDelegate : NSObject <NSApplicationDelegate, NSWindowDelegate>
@property (nonatomic, strong) NSWindow *window;
@property (nonatomic, strong) DinoView *view;
@end

@implementation DinoDelegate
- (void)windowWillClose:(NSNotification *)notification {
    if (self.view.workerPid > 0) kill(self.view.workerPid, SIGTERM);
    [NSApp terminate:nil];
}
@end

int main(int argc, const char *argv[]) {
    @autoreleasepool {
        if (argc < 4) return 0;
        NSString *cacheDir = [NSString stringWithUTF8String:argv[1]];
        NSUInteger expected = (NSUInteger)strtoull(argv[2], NULL, 10);
        pid_t workerPid = (pid_t)atoi(argv[3]);

        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyRegular];

        NSRect frame = NSMakeRect(0, 0, 720, 280);
        NSWindow *win = [[NSWindow alloc] initWithContentRect:frame
                                                    styleMask:(NSWindowStyleMaskTitled | NSWindowStyleMaskClosable)
                                                      backing:NSBackingStoreBuffered
                                                        defer:NO];
        [win setTitle:@"MacBox GDK — Precompiling Shaders"];
        [win center];

        DinoView *view = [[DinoView alloc] initWithFrame:frame];
        view.cacheDir = cacheDir;
        view.expected = expected > 0 ? expected : 3000;
        view.workerPid = workerPid;

        DinoDelegate *del = [DinoDelegate new];
        del.window = win;
        del.view = view;
        win.delegate = del;
        app.delegate = del;

        [win setContentView:view];
        [win makeFirstResponder:view];
        [win makeKeyAndOrderFront:nil];
        [app activateIgnoringOtherApps:YES];
        [view startTimers];
        [app run];
        return view.exitCode;
    }
}
OBJC_EOF
clang -O2 -fobjc-arc -framework Cocoa "$TMP" -o "$OUT"
