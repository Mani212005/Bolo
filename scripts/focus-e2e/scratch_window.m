// Scratch text fields for focus_e2e.py, driven by one command per line on stdin.
//
//   scratch_window windows   a normal app with two windows, A and B
//   scratch_window panel     a panel that takes the keyboard while another app stays
//                            in front, as Spotlight does
//
// Commands: a, b (focus that window), panel (take the keyboard), hide, clear,
// save, restore (the whole clipboard), picture (copy a picture), clip (print the
// clipboard's text and picture), dump (print the fields). Each answers with one line of
// JSON. The app exits when stdin closes.
#import <AppKit/AppKit.h>

@interface KeyPanel : NSPanel
@end
@implementation KeyPanel
- (BOOL)canBecomeKeyWindow { return YES; }
@end

static NSTextView *addField(NSWindow *window, NSString *title) {
    window.title = title;
    NSTextView *field = [[NSTextView alloc] initWithFrame:window.contentView.bounds];
    field.richText = NO;
    field.autoresizingMask = NSViewWidthSizable | NSViewHeightSizable;
    [window.contentView addSubview:field];
    return field;
}

static NSArray *copyPasteboard(void) {
    NSMutableArray *items = [NSMutableArray new];
    for (NSPasteboardItem *item in NSPasteboard.generalPasteboard.pasteboardItems) {
        NSPasteboardItem *copy = [NSPasteboardItem new];
        for (NSString *type in item.types) {
            NSData *data = [item dataForType:type];
            if (data) [copy setData:data forType:type];
        }
        [items addObject:copy];
    }
    return items;
}

// A small picture, as a screenshot tool would copy it.
static NSData *picture(void) {
    NSBitmapImageRep *pixels = [[NSBitmapImageRep alloc]
        initWithBitmapDataPlanes:NULL pixelsWide:32 pixelsHigh:32 bitsPerSample:8
                 samplesPerPixel:4 hasAlpha:YES isPlanar:NO
                  colorSpaceName:NSDeviceRGBColorSpace bytesPerRow:32 * 4 bitsPerPixel:32];
    for (int i = 0; i < 32 * 32 * 4; i++) pixels.bitmapData[i] = i % 4 == 3 ? 255 : i * 7;
    return [pixels representationUsingType:NSBitmapImageFileTypePNG properties:@{}];
}

int main(int argc, char **argv) {
    @autoreleasepool {
        BOOL panel = argc > 1 && !strcmp(argv[1], "panel");
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:panel ? NSApplicationActivationPolicyAccessory
                                         : NSApplicationActivationPolicyRegular];
        // Cmd+V reaches a text view through the Edit menu.
        NSMenu *bar = [NSMenu new];
        NSMenu *edit = [[NSMenu alloc] initWithTitle:@"Edit"];
        [edit addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
        [bar addItemWithTitle:@"Edit" action:nil keyEquivalent:@""].submenu = edit;
        [NSApp setMainMenu:bar];

        NSWindowStyleMask style = NSWindowStyleMaskTitled;
        NSWindow *a, *b = nil;
        NSTextView *fieldA, *fieldB = nil;
        if (panel) {
            a = [[KeyPanel alloc] initWithContentRect:NSMakeRect(500, 500, 420, 60)
                                            styleMask:style | NSWindowStyleMaskNonactivatingPanel
                                              backing:NSBackingStoreBuffered defer:NO];
            a.level = NSFloatingWindowLevel;
            fieldA = addField(a, @"Bolo scratch panel");
        } else {
            a = [[NSWindow alloc] initWithContentRect:NSMakeRect(200, 400, 420, 160) styleMask:style
                                              backing:NSBackingStoreBuffered defer:NO];
            b = [[NSWindow alloc] initWithContentRect:NSMakeRect(660, 400, 420, 160) styleMask:style
                                              backing:NSBackingStoreBuffered defer:NO];
            fieldA = addField(a, @"Bolo scratch A");
            fieldB = addField(b, @"Bolo scratch B");
        }

        __block NSArray *saved = nil;
        NSDictionary * (^run)(NSString *) = ^NSDictionary *(NSString *command) {
            NSPasteboard *clipboard = NSPasteboard.generalPasteboard;
            if ([command isEqual:@"a"] || [command isEqual:@"b"]) {
                BOOL first = [command isEqual:@"a"];
                [NSApp activateIgnoringOtherApps:YES];
                [first ? a : b makeKeyAndOrderFront:nil];
                [first ? a : b makeFirstResponder:first ? fieldA : fieldB];
            } else if ([command isEqual:@"panel"]) {
                [a makeKeyAndOrderFront:nil];
                [a makeFirstResponder:fieldA];
            } else if ([command isEqual:@"hide"]) {
                [a orderOut:nil];
            } else if ([command isEqual:@"clear"]) {
                fieldA.string = fieldB.string = @"";
            } else if ([command isEqual:@"save"]) {
                saved = copyPasteboard();
            } else if ([command isEqual:@"restore"] && saved) {
                [clipboard clearContents];
                if (saved.count) [clipboard writeObjects:saved];
                saved = nil;
            } else if ([command isEqual:@"picture"]) {
                [clipboard clearContents];
                [clipboard setData:picture() forType:NSPasteboardTypePNG];
            }
            if ([command isEqual:@"clip"] || [command isEqual:@"picture"]) {
                NSData *png = [clipboard dataForType:NSPasteboardTypePNG];
                return @{
                    @"clip" : [clipboard stringForType:NSPasteboardTypeString] ?: @"",
                    @"picture" : [png base64EncodedStringWithOptions:0] ?: @"",
                };
            }
            return @{
                @"a" : fieldA.string,
                @"b" : fieldB ? fieldB.string : @"",
                @"a_key" : @(a.isKeyWindow),
                @"b_key" : @(b != nil && b.isKeyWindow),
                @"active" : @(NSApp.isActive),
            };
        };
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
            char line[64];
            while (fgets(line, sizeof line, stdin)) {
                line[strcspn(line, "\n")] = 0;
                NSString *command = @(line);
                __block NSData *reply;
                dispatch_sync(dispatch_get_main_queue(), ^{
                    reply = [NSJSONSerialization dataWithJSONObject:run(command) options:0 error:nil];
                });
                printf("%.*s\n", (int)reply.length, (const char *)reply.bytes);
                fflush(stdout);
            }
            exit(0);
        });
        [NSApp run];
    }
}
