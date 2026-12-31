// Sends mouse events, or with the argument `keys` key events, through a
// window that is never shown to a ChasmBrowser in it, and checks what the
// page hears, which native menus would open and what is typed.
// With `store` and what to do, checks what a store keeps for its pages.
// With `capture`, checks pictures of a page out of view.
// `native.rs` builds and runs it as a process of its own, whose main thread
// AppKit needs.
#include "WebView.m"
#import <Carbon/Carbon.h>
#import <sqlite3.h>

static NSString *const PAGE =
    @"<!doctype html><style>*{margin:0}body>*{position:absolute;left:0;width:300px;height:40px}"
     "</style>"
     "<div id=custom style='top:0'>custom</div>"
     "<a id=link style='top:50px' href='http://localhost/next'>link</a>"
     "<p id=text style='top:100px'>words</p>"
     "<input id=field style='top:150px' value=typed>"
     "<script>window.log=[];"
     "for(const k of ['mousedown','mouseup','click','contextmenu'])"
     "addEventListener(k,e=>{log.push(k+' '+e.button);"
     "if(k=='contextmenu'&&e.target.id=='custom')e.preventDefault()},true)</script>";

static int failures;
// What each native menu that would have opened held, after the view had its
// say.
static NSMutableArray<NSArray<NSString *> *> *menus;

static void check(NSString *what, id got, id want) {
    if ([got isEqual:want])
        return;
    failures++;
    fprintf(stderr, "%s:\n  got  %s\n  want %s\n", what.UTF8String, [got description].UTF8String,
            [want description].UTF8String);
}

static void spin(NSTimeInterval seconds) {
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:seconds];
    while (end.timeIntervalSinceNow > 0)
        [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode beforeDate:end];
}

static void waitUntil(NSString *what, BOOL (^done)(void)) {
    NSDate *end = [NSDate dateWithTimeIntervalSinceNow:20];
    while (!done()) {
        if (end.timeIntervalSinceNow < 0) {
            fprintf(stderr, "timed out: %s\n", what.UTF8String);
            exit(1);
        }
        // Returns as soon as anything happens.
        [NSRunLoop.mainRunLoop runMode:NSDefaultRunLoopMode
                            beforeDate:[NSDate dateWithTimeIntervalSinceNow:0.01]];
    }
}

static id run(ChasmBrowser *web, NSString *script) {
    __block id value = nil;
    __block BOOL done = NO;
    [web evaluateJavaScript:script
          completionHandler:^(id result, NSError *error) {
            value = result ?: error;
            done = YES;
          }];
    waitUntil(script, ^{
      return done;
    });
    return value;
}

@interface CursorWindow : NSWindow
@property NSUInteger cursorInvalidations;
@end
@implementation CursorWindow
- (void)invalidateCursorRectsForView:(NSView *)view {
    if (view == self.contentView)
        self.cursorInvalidations++;
    [super invalidateCursorRectsForView:view];
}
@end

// GPUI's view, under the page.
@interface Parent : NSView
@property NSUInteger rightPresses;
@end
@implementation Parent
- (BOOL)isFlipped {
    return YES;
}
- (BOOL)acceptsFirstResponder {
    return YES;
}
- (void)rightMouseDown:(NSEvent *)event {
    self.rightPresses++;
}
@end

@implementation NSMenu (Test)
// Stands in for AppKit's, which would track the menu on the screen.
+ (void)test_popUpContextMenu:(NSMenu *)menu withEvent:(NSEvent *)event forView:(NSView *)view {
    [view willOpenMenu:menu withEvent:event];
    NSMutableArray *items = [NSMutableArray new];
    for (NSMenuItem *item in menu.itemArray)
        [items addObject:item.separatorItem ? @"-" : (item.identifier ?: item.title)];
    [menus addObject:items];
    [view didCloseMenu:menu withEvent:event];
}
@end

// Gives the event to the view AppKit would. The window itself drops the
// mouse events of a window that isn't shown.
static void mouse(NSWindow *window, NSEventType type, NSEventModifierFlags flags, CGFloat y) {
    static NSInteger number;
    BOOL down = type == NSEventTypeLeftMouseDown || type == NSEventTypeRightMouseDown;
    NSPoint at = NSMakePoint(20, NSHeight(window.contentView.bounds) - y);
    NSEvent *event = [NSEvent mouseEventWithType:type
                                        location:at
                                   modifierFlags:flags
                                       timestamp:NSProcessInfo.processInfo.systemUptime
                                    windowNumber:window.windowNumber
                                         context:nil
                                     eventNumber:++number
                                      clickCount:1
                                        pressure:down ? 1 : 0];
    NSView *view = [window.contentView hitTest:at];
    if (type == NSEventTypeLeftMouseDown) {
        if (view.acceptsFirstResponder)
            [window makeFirstResponder:view];
        [view mouseDown:event];
    } else if (type == NSEventTypeLeftMouseUp) {
        [view mouseUp:event];
    } else if (type == NSEventTypeRightMouseDown) {
        [view rightMouseDown:event];
    } else {
        [view rightMouseUp:event];
    }
}

static void nothing(void *context, const char *text) {
}
static void took_focus(void *context) {
    (*(int *)context)++;
}
static void no_focus(void *context) {
}
static void no_history(void *context, bool back, bool forward) {
}
static void no_move(void *context, const char *url, bool sent) {
}
static void no_ask(void *context, uint32_t id, int kind, const char *message, const char *initial) {
}
static void no_pick(void *context, uint32_t id, bool multiple, bool directories) {
}
static void no_found(void *context, bool matched, bool has_total, uint32_t total, int32_t current,
                     bool capped) {
}

// The one window, which AppKit wouldn't call key as it is never shown.
static NSWindow *testWindow;

@interface KeyWindow : NSWindow
@end
@implementation KeyWindow
- (BOOL)isKeyWindow {
    return YES;
}
@end

// AppKit's own drops the keys of an app that isn't active, those WebKit
// sends again when the page left them unused among them. This gives them to
// the window as AppKit would.
@interface KeyApp : NSApplication
@end
@implementation KeyApp
- (void)sendEvent:(NSEvent *)event {
    if (event.type != NSEventTypeKeyDown && event.type != NSEventTypeKeyUp)
        return [super sendEvent:event];
    NSEventModifierFlags offered =
        NSEventModifierFlagCommand | NSEventModifierFlagControl | NSEventModifierFlagFunction;
    if (event.type == NSEventTypeKeyDown && event.modifierFlags & offered &&
        [testWindow performKeyEquivalent:event])
        return;
    [testWindow sendEvent:event];
}
@end

// GPUI's view as far as keys go: each goes to the shortcuts, and to the
// view's input context, first when it types nothing.
@interface KeyParent : Parent <NSTextInputClient>
// Whether it handles keys at all.
@property BOOL listens;
// The key code of its one shortcut, and what it heard.
@property unsigned short shortcut;
@property NSMutableArray<NSString *> *heard;
@property NSMutableString *typed;
@property BOOL commanded;
@end
@implementation KeyParent
- (BOOL)look:(NSEvent *)event {
    [self.heard addObject:[NSString stringWithFormat:@"%d", event.keyCode]];
    return self.shortcut && event.keyCode == self.shortcut;
}
- (BOOL)hear:(NSEvent *)event equivalent:(BOOL)equivalent {
    if (!self.listens)
        return NO;
    NSString *text = event.charactersIgnoringModifiers;
    unichar c = text.length ? [text characterAtIndex:0] : 0;
    BOOL chord =
        event.modifierFlags & (NSEventModifierFlagCommand | NSEventModifierFlagControl);
    BOOL silent = !chord && (c >= NSUpArrowFunctionKey || c == 0x1b || c == 0x7f);
    self.commanded = NO;
    if (silent) {
        BOOL taken = [self.inputContext handleEvent:event];
        if (taken && !self.commanded)
            return YES;
        return [self look:event];
    }
    if ([self look:event])
        return YES;
    return !equivalent && [self.inputContext handleEvent:event];
}
- (BOOL)performKeyEquivalent:(NSEvent *)event {
    return [self hear:event equivalent:YES];
}
- (void)keyDown:(NSEvent *)event {
    [self hear:event equivalent:NO];
}
- (void)keyUp:(NSEvent *)event {
}
- (void)doCommandBySelector:(SEL)selector {
    self.commanded = YES;
}
- (void)insertText:(id)text replacementRange:(NSRange)range {
    [self.typed appendString:text];
}
- (void)setMarkedText:(id)text selectedRange:(NSRange)selected replacementRange:(NSRange)range {
}
- (void)unmarkText {
}
- (BOOL)hasMarkedText {
    return NO;
}
- (NSRange)markedRange {
    return NSMakeRange(NSNotFound, 0);
}
- (NSRange)selectedRange {
    return NSMakeRange(NSNotFound, 0);
}
- (NSAttributedString *)attributedSubstringForProposedRange:(NSRange)range
                                                actualRange:(NSRangePointer)actual {
    return nil;
}
- (NSArray<NSAttributedStringKey> *)validAttributesForMarkedText {
    return @[];
}
- (NSRect)firstRectForCharacterRange:(NSRange)range actualRange:(NSRangePointer)actual {
    return NSZeroRect;
}
- (NSUInteger)characterIndexForPoint:(NSPoint)point {
    return NSNotFound;
}
@end

static NSString *const KEYS_PAGE =
    @"<!doctype html><style>*{margin:0;font:16px monospace}"
     "body>*{position:absolute;left:0;width:300px;height:60px;box-sizing:border-box}</style>"
     "<input id=input style='top:0'>"
     "<textarea id=textarea style='top:70px'></textarea>"
     "<div id=editable contenteditable style='top:140px'></div>"
     "<script>window.log=[];window.taken=false;"
     "for(const k of ['keydown','beforeinput','input','keyup'])addEventListener(k,e=>{"
     "log.push(k+' '+(e.key||e.inputType));if(k=='keydown'&&taken)e.preventDefault()},true);"
     // Text to edit, with the caret inside it.
     "function ready(id){const e=document.getElementById(id);document.activeElement.blur();"
     "if(id=='editable'){e.textContent='one two three'}else e.value='one two three'}"
     "function caret(id){const e=document.getElementById(id);e.focus();"
     "if(id=='editable')getSelection().collapse(e.firstChild,5);else e.setSelectionRange(5,5);"
     "log.length=0}"
     "function state(id){const e=document.getElementById(id),s=getSelection();"
     "return JSON.stringify(id=='editable'?[e.textContent,s.anchorOffset,s.focusOffset,log]"
     ":[e.value,e.selectionStart,e.selectionEnd,e.selectionDirection,log])}</script>";

// Presses and releases a key as the keyboard does: macOS's text input reads
// the event beneath the NSEvent, so one made by AppKit alone won't do.
// Nothing is posted, so no other app can hear it.
static void press(unsigned short code, NSEventModifierFlags flags) {
    for (int down = 1; down >= 0; down--) {
        CGEventRef raw = CGEventCreateKeyboardEvent(NULL, code, down);
        CGEventSetFlags(raw, (CGEventFlags)flags);
        [NSApp sendEvent:[NSEvent eventWithCGEvent:raw]];
        CFRelease(raw);
    }
}

// What the current layout types for a key, given the dead key before it.
static NSString *typedBy(unsigned short code, UInt32 modifiers, UInt32 *dead) {
    TISInputSourceRef source = TISCopyCurrentKeyboardLayoutInputSource();
    CFDataRef data = TISGetInputSourceProperty(source, kTISPropertyUnicodeKeyLayoutData);
    UniChar text[4];
    UniCharCount length = 0;
    if (data)
        UCKeyTranslate((const UCKeyboardLayout *)CFDataGetBytePtr(data), code, kUCKeyActionDown,
                       modifiers, LMGetKbdType(), 0, dead, 4, &length, text);
    CFRelease(source);
    return [NSString stringWithCharacters:text length:length];
}

static int keys(void) {
    [KeyApp sharedApplication];
    NSApp.activationPolicy = NSApplicationActivationPolicyProhibited;
    NSWindow *window = [[KeyWindow alloc] initWithContentRect:NSMakeRect(0, 0, 400, 300)
                                                    styleMask:NSWindowStyleMaskBorderless
                                                      backing:NSBackingStoreBuffered
                                                        defer:NO];
    testWindow = window;
    KeyParent *parent = [[KeyParent alloc] initWithFrame:NSMakeRect(0, 0, 400, 300)];
    parent.heard = [NSMutableArray new];
    parent.typed = [NSMutableString new];
    window.contentView = parent;
    int focuses = 0;
    ChasmBrowser *web = (__bridge ChasmBrowser *)chasm_browser_new(
        &focuses, nothing, took_focus, no_history, no_move, nothing, no_ask, no_pick, nothing,
        no_found, "", "", NULL, NULL);
    chasm_browser_show(web, parent, 0, 0, 400, 300);
    [web loadHTMLString:KEYS_PAGE baseURL:[NSURL URLWithString:@"http://localhost/"]];
    waitUntil(@"the page", ^BOOL {
      return !web.loading;
    });

    NSDictionary<NSString *, NSNumber *> *rows =
        @{@"input" : @30, @"textarea" : @100, @"editable" : @170};
    // Gives the page the keys, in the field `id`, by a click or a script.
    void (^enter)(NSString *, BOOL) = ^(NSString *id, BOOL click) {
      [window makeFirstResponder:parent];
      run(web, [NSString stringWithFormat:@"ready('%@')", id]);
      if (click) {
          mouse(window, NSEventTypeLeftMouseDown, 0, rows[id].doubleValue);
          mouse(window, NSEventTypeLeftMouseUp, 0, rows[id].doubleValue);
          waitUntil(@"the click", ^BOOL {
            return [run(web, [NSString stringWithFormat:@"document.activeElement.id=='%@'", id])
                boolValue];
          });
      } else {
          [window makeFirstResponder:web];
      }
      run(web, [NSString stringWithFormat:@"caret('%@')", id]);
      // As AppKit does for the first responder of an active app.
      [web.inputContext activate];
      [parent.heard removeAllObjects];
    };
    // What the page holds once it heard `downs` keys go down and `ups` come
    // up, in either order: an input method can hold the first back. WebKit
    // hands a key the page left unused back to AppKit before it tells the
    // page of the release, and what that types reaches the page before the
    // next script.
    NSString * (^state)(NSString *, int, int) = ^(NSString *id, int downs, int ups) {
      NSString *heard = [NSString
          stringWithFormat:@"log.filter(l=>l.startsWith('keydown')).length>=%d&&"
                            "log.filter(l=>l.startsWith('keyup')).length>=%d",
                           downs, ups];
      waitUntil(@"the keys", ^BOOL {
        return [run(web, heard) boolValue];
      });
      run(web, @"0");
      return (NSString *)run(web, [NSString stringWithFormat:@"state('%@')", id]);
    };

    const NSEventModifierFlags fn = NSEventModifierFlagFunction;
    const NSEventModifierFlags arrow = fn | NSEventModifierFlagNumericPad;
    const NSEventModifierFlags word = NSEventModifierFlagShift | NSEventModifierFlagOption;
    // One key of each kind, and each field and way of focusing: they share
    // the path a key takes. The left arrow alone is checked below.
    NSArray<NSArray *> *presses = @[
        @[ @"input", @YES, @(kVK_LeftArrow), @(arrow | NSEventModifierFlagCommand) ],
        @[ @"input", @YES, @(kVK_Home), @(fn) ],
        @[ @"input", @YES, @(kVK_ForwardDelete), @(fn) ],
        @[ @"input", @YES, @(kVK_F5), @(fn) ],
        @[ @"input", @YES, @(kVK_Escape), @0 ],
        @[ @"input", @YES, @(kVK_Tab), @0 ],
        @[ @"input", @YES, @(kVK_Delete), @0 ],
        @[ @"input", @YES, @(kVK_ANSI_X), @0 ],
        @[ @"textarea", @NO, @(kVK_LeftArrow), @(arrow | word) ],
        @[ @"editable", @NO, @(kVK_DownArrow), @(arrow) ],
    ];

    // Each key does what it does in a page alone, and types nothing.
    NSCharacterSet *control = NSCharacterSet.controlCharacterSet;
    for (NSArray *each in presses) {
        NSString *id = each[0];
        NSNumber *click = each[1], *code = each[2], *flags = each[3];
        NSMutableArray<NSString *> *states = [NSMutableArray new];
        for (NSNumber *listens in @[ @NO, @YES ]) {
            parent.listens = listens.boolValue;
            enter(id, click.boolValue);
            press(code.unsignedShortValue, flags.unsignedIntegerValue);
            [states addObject:state(id, 1, 1)];
        }
        NSString *what = [NSString stringWithFormat:@"key %@ with %lx in %@, focused by %@", code,
                                                    flags.unsignedIntegerValue, id,
                                                    click.boolValue ? @"click" : @"script"];
        check(what, states[1], states[0]);
        NSArray *held = [NSJSONSerialization
            JSONObjectWithData:[states[1] dataUsingEncoding:NSUTF8StringEncoding]
                       options:0
                         error:NULL];
        check([what stringByAppendingString:@": control characters"],
              @([held[0] rangeOfCharacterFromSet:control].length), @0);
        NSPredicate *down = [NSPredicate predicateWithFormat:@"SELF BEGINSWITH 'keydown'"];
        NSArray *downs = [held.lastObject filteredArrayUsingPredicate:down];
        check([what stringByAppendingString:@": keydowns"], @(downs.count), @1);
    }
    parent.listens = YES;

    enter(@"input", YES);
    press(kVK_LeftArrow, arrow);
    check(@"left arrow", state(@"input", 1, 1),
          @"[\"one two three\",4,4,\"none\",[\"keydown ArrowLeft\",\"keyup ArrowLeft\"]]");

    // A key the page leaves unused is offered as it is pressed, then again
    // both ways as it comes back.
    enter(@"input", YES);
    press(kVK_Home, fn);
    state(@"input", 1, 1);
    check(@"unused Home", parent.heard, (@[ @"115", @"115", @"115" ]));

    // And its shortcuts come before the page.
    parent.shortcut = kVK_RightArrow;
    enter(@"input", YES);
    press(kVK_RightArrow, arrow | NSEventModifierFlagCommand);
    press(kVK_RightArrow, arrow);
    check(@"shortcut", state(@"input", 0, 2),
          @"[\"one two three\",5,5,\"none\",[\"keyup ArrowRight\",\"keyup ArrowRight\"]]");
    parent.shortcut = 0;

    // A key the page takes for itself moves nothing.
    enter(@"input", YES);
    run(web, @"taken=true");
    press(kVK_LeftArrow, arrow);
    press(kVK_ANSI_X, 0);
    NSArray *took = [NSJSONSerialization
        JSONObjectWithData:[state(@"input", 2, 2) dataUsingEncoding:NSUTF8StringEncoding]
                   options:0
                     error:NULL];
    check(@"keys the page takes", [took subarrayWithRange:NSMakeRange(0, 2)],
          (@[ @"one two three", @5 ]));
    run(web, @"taken=false");

    // While the page holds its keys, they are chasm's alone.
    enter(@"input", YES);
    chasm_browser_hold_keys(web, true);
    press(kVK_LeftArrow, arrow);
    press(kVK_ANSI_X, 0);
    press(kVK_Escape, 0);
    check(@"held keys in the page", state(@"input", 0, 0), @"[\"one two three\",5,5,\"none\",[]]");
    for (NSString *code in @[ @"123", @"7", @"53" ])
        check([@"held key heard: " stringByAppendingString:code],
              @([parent.heard containsObject:code]), @YES);
    chasm_browser_hold_keys(web, false);

    // An input method's text: an arrow while it composes adds nothing.
    NSString *composed = @"[\"one t\u304bwo three\",7,7,";
    NSString *after = nil;
    // Now and then the first arrow after a composition in a new process
    // leaves the caret where it is, in a page alone too, so it gets a few
    // tries.
    for (int tries = 0; tries < 5 && ![after isEqual:composed]; tries++) {
        enter(@"input", YES);
        spin(0.2);
        [(id<NSTextInputClient>)web setMarkedText:@"\u304b"
                                    selectedRange:NSMakeRange(1, 0)
                                 replacementRange:NSMakeRange(NSNotFound, 0)];
        [(id<NSTextInputClient>)web insertText:@"\u304b"
                              replacementRange:NSMakeRange(NSNotFound, 0)];
        press(kVK_RightArrow, arrow);
        after = [state(@"input", 1, 1) substringToIndex:composed.length];
    }
    check(@"composed text", after, composed);

    // A dead key and the letter after it, on a layout that has one.
    for (UInt32 modifiers = 0, found = 0; modifiers <= 8 && !found; modifiers += 8)
        for (unsigned short code = 0; code < 50 && !found; code++) {
            UInt32 dead = 0;
            typedBy(code, modifiers, &dead);
            if (!dead)
                continue;
            NSString *letter = typedBy(kVK_ANSI_E, 0, &dead);
            if (letter.length != 1)
                continue;
            found = 1;
            NSString *want = [NSString stringWithFormat:@"[\"one t%@wo three\",", letter];
            NSString *got = nil;
            // Now and then macOS loses a dead key pressed in a process that
            // isn't active, in a page alone too, so it gets a few tries.
            for (int tries = 0; tries < 5 && ![got isEqual:want]; tries++) {
                enter(@"input", YES);
                // WebKit gives up a composition when it hears of a moved
                // caret, some time after the script that moved it.
                spin(0.2);
                press(code, modifiers ? NSEventModifierFlagOption : 0);
                press(kVK_ANSI_E, 0);
                got = [state(@"input", 2, 2) substringToIndex:want.length];
            }
            check(@"dead key", got, want);
        }

    // Edit commands on selected page text and fields; save and restore the
    // pasteboard so the test never leaves the user's clipboard altered.
    NSPasteboard *pb = NSPasteboard.generalPasteboard;
    NSMutableArray<NSDictionary<NSPasteboardType, NSData *> *> *saved = [NSMutableArray new];
    for (NSPasteboardItem *item in pb.pasteboardItems) {
        NSMutableDictionary *dict = [NSMutableDictionary new];
        for (NSPasteboardType type in item.types) {
            NSData *data = [item dataForType:type];
            if (data)
                dict[type] = data;
        }
        [saved addObject:dict];
    }
    @try {
        [window makeFirstResponder:web];
        run(web, @"const p=document.createElement('p');p.id='page';p.style.top='210px';"
                  "p.textContent='page words';document.body.appendChild(p);"
                  "document.activeElement.blur();const r=document.createRange();"
                  "r.selectNodeContents(p);getSelection().removeAllRanges();"
                  "getSelection().addRange(r);");
        [pb clearContents];
        check(@"edit copy accepted", @(chasm_browser_edit(web, 3)), @YES);
        waitUntil(@"copied page text", ^BOOL {
          return [[pb stringForType:NSPasteboardTypeString] isEqual:@"page words"];
        });

        run(web, @"getSelection().removeAllRanges();");
        check(@"edit selectAll accepted", @(chasm_browser_edit(web, 7)), @YES);
        waitUntil(@"selected page text", ^BOOL {
          return [(NSString *)run(web, @"String(getSelection())") containsString:@"page words"];
        });
        run(web, @"page.remove();");

        enter(@"input", YES);
        check(@"edit selectAll input", @(chasm_browser_edit(web, 7)), @YES);
        waitUntil(@"selected input", ^BOOL {
          return [run(web, @"input.selectionStart==0&&input.selectionEnd==13") boolValue];
        });
        [pb clearContents];
        check(@"edit cut input", @(chasm_browser_edit(web, 2)), @YES);
        waitUntil(@"cut input", ^BOOL {
          return [run(web, @"input.value==''") boolValue] &&
                 [[pb stringForType:NSPasteboardTypeString] isEqual:@"one two three"];
        });
        check(@"edit paste input", @(chasm_browser_edit(web, 4)), @YES);
        waitUntil(@"pasted input", ^BOOL {
          return [run(web, @"input.value=='one two three'") boolValue];
        });
        check(@"edit undo input", @(chasm_browser_edit(web, 0)), @YES);
        waitUntil(@"undid input", ^BOOL {
          return [run(web, @"input.value==''") boolValue];
        });
        check(@"edit redo input", @(chasm_browser_edit(web, 1)), @YES);
        waitUntil(@"redid input", ^BOOL {
          return [run(web, @"input.value=='one two three'") boolValue];
        });
        run(web, @"input.setSelectionRange(0,4);");
        check(@"edit delete input", @(chasm_browser_edit(web, 6)), @YES);
        waitUntil(@"deleted input", ^BOOL {
          return [run(web, @"input.value=='two three'") boolValue];
        });

        enter(@"editable", YES);
        [pb clearContents];
        [pb setString:@"<i>plain</i>" forType:NSPasteboardTypeHTML];
        [pb setString:@"plain" forType:NSPasteboardTypeString];
        run(web, @"editable.innerHTML='<b>bold</b>';getSelection().collapse(editable,0);");
        check(@"edit pasteAsPlainText", @(chasm_browser_edit(web, 5)), @YES);
        waitUntil(@"pasted plain text", ^BOOL {
          return [run(web, @"editable.textContent=='plainbold'&&!editable.querySelector('i')")
              boolValue];
        });

        // While holding keys or unfocused, the page refuses edit commands.
        chasm_browser_hold_keys(web, true);
        check(@"edit refused while holding keys", @(chasm_browser_edit(web, 3)), @NO);
        chasm_browser_hold_keys(web, false);
        chasm_browser_focus(web);
        check(@"edit refused without focus", @(chasm_browser_edit(web, 3)), @NO);
    } @finally {
        [pb clearContents];
        NSMutableArray<NSPasteboardItem *> *items = [NSMutableArray new];
        for (NSDictionary<NSPasteboardType, NSData *> *dict in saved) {
            NSPasteboardItem *item = [NSPasteboardItem new];
            for (NSPasteboardType type in dict)
                [item setData:dict[type] forType:type];
            [items addObject:item];
        }
        if (items.count)
            [pb writeObjects:items];
    }

    // GPUI's own fields type once they have the keys back.
    chasm_browser_focus(web);
    [parent.inputContext activate];
    press(kVK_ANSI_X, 0);
    check(@"typed in chasm", parent.typed, typedBy(kVK_ANSI_X, 0, &(UInt32){0}));
    return failures ? 1 : 0;
}

// Where the page was stopped on its way to, and whether it loaded.
static NSString *movedTo;
static BOOL loaded;
static void hear_move(void *context, const char *url, bool sent) {
    movedTo = [NSString stringWithFormat:@"%s %d", url, sent];
}
static void hear_status(void *context, const char *text) {
    loaded = !text;
}

static NSMutableArray<NSNumber *> *ports;
static void hear_call(void *context, uint16_t port) { [ports addObject:@(port)]; }

// With the arguments `guard page other one both` and the scripts
// `calls_page.js`, `calls.js` and `calls_test.js`: loads the page of the
// loopback port `page` under the rules `one`, which stop it from `other`,
// then under `both`, which don't.
static int guard(char **argv) {
    [NSApplication sharedApplication];
    NSApp.activationPolicy = NSApplicationActivationPolicyProhibited;
    NSString *page = [NSString stringWithFormat:@"http://127.0.0.1:%s/", argv[2]];
    NSString *other = [NSString stringWithFormat:@"http://127.0.0.1:%s/", argv[3]];
    int focuses = 0;
    ChasmBrowser *web = (__bridge ChasmBrowser *)chasm_browser_new(
        &focuses, hear_status, took_focus, no_history, hear_move, nothing, no_ask, no_pick, nothing,
        no_found, "", "", NULL, NULL);
    ports = [NSMutableArray new];
    chasm_browser_watch(web, NULL, hear_call, argv[6], argv[7]);
    // The load waits for the rules.
    chasm_browser_guard(web, argv[4]);
    chasm_browser_load(web, page.UTF8String);
    waitUntil(@"the page", ^BOOL {
      return loaded;
    });
    NSString * (^reach)(void) = ^NSString * {
      run(web, [NSString stringWithFormat:@"window.got='';fetch('%@',{mode:'no-cors'}).then("
                                           "()=>got='reached',()=>got='blocked');1",
                                          other]);
      waitUntil(@"the call", ^BOOL {
        return [run(web, @"got") length] > 0;
      });
      return run(web, @"got");
    };
    check(@"a call to a port not allowed", reach(), @"blocked");
    waitUntil(@"word of the call", ^BOOL {
      return ports.count > 1;
    });
    check(@"the ports called", ports, (@[ @0, @(atoi(argv[3])) ]));
    __block id calls = nil;
    [web callAsyncJavaScript:@(argv[8])
                   arguments:nil
                     inFrame:nil
              inContentWorld:WKContentWorld.pageWorld
           completionHandler:^(id result, NSError *error) {
             calls = result ?: error;
           }];
    waitUntil(@"every way to call", ^BOOL {
      return calls != nil;
    });
    check(@"the page's own view of its calls", calls, @"ok");
    for (int port = 40001; port <= 40007; port++)
        check([NSString stringWithFormat:@"word of port %d", port],
              @([ports containsObject:@(port)]), @YES);
    run(web, [NSString stringWithFormat:@"location.href='%@';1", other]);
    waitUntil(@"the move", ^BOOL {
      return movedTo != nil;
    });
    check(@"where it went", movedTo, [other stringByAppendingString:@" 0"]);
    check(@"the page after", web.URL.absoluteString, page);
    movedTo = nil;
    run(web, [NSString stringWithFormat:@"{const f=document.createElement('form');f.method='post';"
                                         "f.action='%@';document.body.append(f);f.submit()};1",
                                        other]);
    waitUntil(@"the form", ^BOOL {
      return movedTo != nil;
    });
    check(@"where the form went", movedTo, [other stringByAppendingString:@" 1"]);

    // They open to the page that is loaded.
    chasm_browser_guard(web, argv[5]);
    waitUntil(@"the new rules", ^BOOL {
      return !web.rulesPending;
    });
    check(@"a call to a port allowed since", reach(), @"reached");

    // Rules that WebKit doesn't take let nothing load.
    chasm_browser_guard(web, "[{}]");
    waitUntil(@"the bad rules", ^BOOL {
      return !web.rulesPending;
    });
    loaded = YES;
    chasm_browser_load(web, page.UTF8String);
    check(@"a load without rules", @(loaded), @NO);
    chasm_browser_drop((__bridge void *)web);
    return failures ? 1 : 0;
}

// What a capture of the page has at its middle, and the page's own word.
static NSString *seen;
static void hear_capture(void *token, const void *data, size_t w, size_t h, const char *before,
                         const char *after, bool changed) {
    (void)before, (void)after, (void)changed;
    const uint8_t *p = data ? (const uint8_t *)data + (h / 2 * w + w / 2) * 4 : NULL;
    seen = !p ? @"none" : p[0] > 200 ? @"light" : p[2] > 200 ? @"dark" : @"neither";
}

// Whether the view is light under the page: 1, 0 or none.
static NSString *under(ChasmBrowser *web) {
    [web layoutSubtreeIfNeeded];
    [web displayIfNeeded];
    CGColorRef color = web.layer.backgroundColor;
    NSColor *rgb = color ? [[NSColor colorWithCGColor:color]
                               colorUsingColorSpace:NSColorSpace.sRGBColorSpace]
                         : nil;
    return [NSString stringWithFormat:@"%@", rgb ? @(rgb.brightnessComponent > 0.5) : @"none"];
}

// Under an app that is dark, then light, turns the page light and dark.
static int dark(void) {
    [NSApplication sharedApplication];
    NSApp.activationPolicy = NSApplicationActivationPolicyProhibited;
    NSApp.appearance = [NSAppearance appearanceNamed:NSAppearanceNameDarkAqua];
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 400, 300)
                                                   styleMask:NSWindowStyleMaskBorderless
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    Parent *parent = [[Parent alloc] initWithFrame:NSMakeRect(0, 0, 400, 300)];
    window.contentView = parent;
    int focuses = 0;
    ChasmBrowser *web = (__bridge ChasmBrowser *)chasm_browser_new(
        &focuses, nothing, took_focus, no_history, no_move, nothing, no_ask, no_pick, nothing,
        no_found, "", "", NULL, NULL);
    chasm_browser_dark(web, false);
    chasm_browser_show(web, parent, 0, 0, 400, 300);
    // Before a page paints, so that none flashes.
    check(@"under a light page", under(web), @"1");
    chasm_browser_dark(web, true);
    check(@"under a dark page", under(web), @"0");
    chasm_browser_dark(web, false);
    void (^load)(void) = ^{
      [web loadHTMLString:@"<!doctype html><style>:root{color-scheme:light dark}"
                           "body{background:rgb(0,0,255)}"
                           "@media(prefers-color-scheme:dark){body{background:rgb(255,0,0)}}"
                           "</style>"
                  baseURL:[NSURL URLWithString:@"http://localhost/"]];
      waitUntil(@"the page", ^BOOL {
        return !web.loading && web.alphaValue == 1;
      });
    };
    // The web process's own empty document, which is white, never shows.
    check(@"a view before its first page", @(web.alphaValue), @0);
    spin(0.6);
    check(@"a view still without a page", @(web.alphaValue), @0);
    load();
    kill([[web valueForKey:@"_webProcessIdentifier"] intValue], SIGKILL);
    waitUntil(@"the page to stop", ^BOOL {
      return web.alphaValue == 0;
    });
    load();
    run(web, @"window.kept=1");
    NSString *asked = @"matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light'";
    for (NSAppearanceName app in @[ NSAppearanceNameDarkAqua, NSAppearanceNameAqua ]) {
        NSApp.appearance = [NSAppearance appearanceNamed:app];
        for (NSString *want in @[ @"light", @"dark" ]) {
            chasm_browser_dark(web, [want isEqual:@"dark"]);
            // A capture asked for at once has it.
            seen = nil;
            chasm_browser_freeze(web, "'still'", NULL, hear_capture);
            waitUntil(@"the capture", ^BOOL {
              return seen != nil;
            });
            check([NSString stringWithFormat:@"a capture under %@", app], seen, want);
            check([NSString stringWithFormat:@"the page under %@", app], run(web, asked), want);
            check(@"the app's own", window.effectiveAppearance.name, app);
            NSMenu *menu = [NSMenu new];
            keepClipboardItems(menu);
            check(@"chasm's menu on the page", menu.appearance.name, app);
        }
    }
    check(@"not loaded again", run(web, @"window.kept"), @1);

    // Turned dark and back out of view, it stays clear until it has painted.
    chasm_browser_dark(web, false);
    check(@"a page turned in view", @(web.alphaValue), @1);
    chasm_browser_hide(web);
    chasm_browser_dark(web, true);
    seen = nil;
    chasm_browser_freeze(web, "'still'", NULL, hear_capture);
    waitUntil(@"the capture out of view", ^BOOL {
      return seen != nil;
    });
    check(@"a capture out of view", seen, @"dark");
    chasm_browser_dark(web, false);
    chasm_browser_show(web, parent, 0, 0, 400, 300);
    check(@"a page not painted yet", @(web.alphaValue), @0);
    check(@"the page back in view", run(web, asked), @"light");
    waitUntil(@"the page to show", ^BOOL {
      return web.alphaValue == 1;
    });
    chasm_browser_drop((__bridge void *)web);
    return failures ? 1 : 0;
}

static ChasmBrowser *storePage(const char *identifier, const char *sessions) {
    static int context;
    ChasmBrowser *web = (__bridge_transfer ChasmBrowser *)chasm_browser_new(
        &context, nothing, took_focus, no_history, no_move, nothing, no_ask, no_pick, nothing,
        no_found, "", "", identifier, sessions);
    __block BOOL loading = NO;
    [web.store step:^(dispatch_block_t done) {
      [web loadHTMLString:@"<!doctype html>" baseURL:[NSURL URLWithString:@"http://localhost/"]];
      loading = YES;
      done();
    }];
    waitUntil(@"a page of the store", ^BOOL {
      return loading && !web.loading;
    });
    return web;
}

// Whether local storage of store `identifier` has a value on disk, where
// WebKit writes it a while after the page set it.
static BOOL storedOnDisk(const char *identifier) {
    NSString *dir = [NSHomeDirectory()
        stringByAppendingFormat:@"/Library/WebKit/web-view-test/WebsiteDataStore/%s", identifier];
    BOOL found = NO;
    for (NSString *path in [NSFileManager.defaultManager enumeratorAtPath:dir]) {
        if (![path.lastPathComponent isEqual:@"localstorage.sqlite3"])
            continue;
        sqlite3 *db = NULL;
        sqlite3_stmt *row = NULL;
        const char *file = [dir stringByAppendingPathComponent:path].fileSystemRepresentation;
        if (sqlite3_open_v2(file, &db, SQLITE_OPEN_READONLY, NULL) == SQLITE_OK &&
            sqlite3_prepare_v2(db, "SELECT 1 FROM ItemTable WHERE key='k'", -1, &row, NULL) ==
                SQLITE_OK)
            found |= sqlite3_step(row) == SQLITE_ROW;
        sqlite3_finalize(row);
        sqlite3_close(db);
    }
    return found;
}

// `fill` signs in on a page of store `mine`; `kept`, in the next process,
// finds that, but not in store `other`, and clears it under an open page.
static void testStore(const char *what, const char *mine, const char *mineSessions,
                      const char *other, const char *otherSessions) {
    NSString *const has = @"document.cookie+' '+localStorage.k";
    NSString *file = @(mineSessions);
    ChasmBrowser *web = storePage(mine, mineSessions);
    if (!strcmp(what, "fill")) {
        ChasmBrowser *second = storePage(mine, mineSessions);
        run(web, @"document.cookie='s=in';localStorage.k='v';0");
        waitUntil(@"another page to be signed in", ^BOOL {
          return [run(second, has) isEqual:@"s=in v"];
        });
        waitUntil(@"the value on disk", ^BOOL {
          return storedOnDisk(mine);
        });
        waitUntil(@"the session's cookies", ^BOOL {
          return [NSFileManager.defaultManager fileExistsAtPath:file];
        });
        NSDictionary *is = [NSFileManager.defaultManager attributesOfItemAtPath:file error:NULL];
        check(@"who can read them", @(is.filePosixPermissions), @0600);
        return;
    }
    check(@"after a restart", run(web, has), @"s=in v");
    check(@"another store", run(storePage(other, otherSessions), has), @" undefined");
    __block BOOL cleared = NO;
    [web.store clear:^{
      cleared = YES;
    }];
    web = storePage(mine, mineSessions);
    check(@"loads wait for the clearing", @(cleared), @YES);
    check(@"cleared", run(web, has), @" undefined");
    spin(0.3);
    check(@"cookies after clearing", @([NSFileManager.defaultManager fileExistsAtPath:file]), @NO);
}

// Blocks of 40 pt from the top left, by what the page did: laid out for a
// phone, heard its new size, faded in, ended a transition, and a spinner and
// a countdown that must stay at their start.
static NSString *const OUT_OF_VIEW =
    @"<!doctype html><style>*{margin:0}body{background:#fff}"
     "div{position:absolute;top:0;width:40px;height:40px;background:#00f}"
     "#media{left:0}@media(max-width:500px){#media{background:#0f0}}"
     "#heard{left:40px}"
     "#fade{left:80px;background:#0f0;animation:fade .4s .2s both}@keyframes fade{from{opacity:0}}"
     "#slide{left:120px;transition:background .5s}"
     "#spin{left:160px;animation:turn 1s linear infinite}@keyframes turn{to{background:#0f0}}"
     "#count{left:200px;animation:turn 9s linear both}</style>"
     "<div id=media></div><div id=heard></div><div id=fade></div><div id=slide></div>"
     "<div id=spin></div><div id=count></div>"
     "<script>addEventListener('resize',()=>{heard.style.background='#0f0';"
     "slide.style.background='#0f0'})</script>";

static NSString *settled;
static void took_answer(void *token, bool ok, const char *text) {
    settled = @(text);
}

// The picture's size in points, and a letter for each block's colour.
static NSString *pictured;
static void took_picture(void *token, const void *pixels, size_t w, size_t h, const char *layout,
                         const char *after, bool changed) {
    (void)after, (void)changed;
    if (!pixels) {
        pictured = @"none";
        return;
    }
    NSData *json = [NSData dataWithBytes:layout length:strlen(layout)];
    NSDictionary *size = [NSJSONSerialization JSONObjectWithData:json options:0 error:NULL];
    double scale = w / [size[@"width"] doubleValue];
    NSMutableString *seen =
        [NSMutableString stringWithFormat:@"%gx%g ", w / scale, h / scale];
    for (int i = 0; i < 6; i++) {
        const uint8_t *bgra = (const uint8_t *)pixels +
                              4 * ((size_t)(20 * scale) * w + (size_t)((40 * i + 20) * scale));
        BOOL blue = bgra[0] > 200, green = bgra[1] > 200;
        [seen appendString:blue && green ? @"-" : blue ? @"B" : green ? @"G" : @"?"];
    }
    pictured = seen;
}

// What Chasm does for an agent's screenshot of a page out of view.
static NSString *capture(ChasmBrowser *web, uint32_t w, uint32_t h) {
    if (w)
        chasm_browser_lay_out(web, w, h);
    NSString *file = [[@(__FILE__) stringByDeletingLastPathComponent]
        stringByAppendingPathComponent:@"settle.js"];
    NSString *settle = [NSString stringWithContentsOfFile:file
                                                 encoding:NSUTF8StringEncoding
                                                    error:NULL];
    NSString *args = w ? [NSString stringWithFormat:@"[%u,%u]", w, h] : @"null";
    NSString *body =
        [NSString stringWithFormat:@"const args = {\"size\":%@};\n%@", args, settle];
    settled = pictured = nil;
    chasm_browser_call(web, body.UTF8String, false, NULL, took_answer);
    waitUntil(@"the page to settle", ^BOOL {
      return settled != nil;
    });
    check(@"settled", settled, @"{\"ok\":true,\"text\":\"\"}");
    chasm_browser_freeze(web, "JSON.stringify({width: innerWidth, height: innerHeight})", NULL,
                         took_picture);
    waitUntil(@"the picture", ^BOOL {
      return pictured != nil;
    });
    return pictured;
}

static void testCapture(void) {
    ChasmBrowser *web = (__bridge ChasmBrowser *)chasm_browser_new(
        NULL, nothing, no_focus, no_history, no_move, nothing, no_ask, no_pick, nothing, no_found,
        "", "", NULL, NULL);
    void (^load)(void) = ^{
      [web loadHTMLString:OUT_OF_VIEW baseURL:[NSURL URLWithString:@"http://localhost/"]];
      waitUntil(@"the page", ^BOOL {
        return !web.loading;
      });
    };
    load();
    // Never shown, in no window.
    check(@"never shown", capture(web, 0, 0), @"1280x800 BBGBBB");
    check(@"phone", capture(web, 390, 844), @"390x844 GGGGBB");
    check(@"keeps its size", capture(web, 0, 0), @"390x844 GGGGBB");

    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 600, 500)
                                                   styleMask:NSWindowStyleMaskBorderless
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    Parent *parent = [[Parent alloc] initWithFrame:NSMakeRect(0, 0, 600, 500)];
    window.contentView = parent;
    chasm_browser_show(web, parent, 10, 20, 580, 440);
    chasm_browser_lay_out(web, 390, 844);
    check(@"a page in view keeps its place", NSStringFromRect(web.frame),
          @"{{10, 20}, {580, 440}}");
    waitUntil(@"the page at the pane's size", ^BOOL {
      return [run(web, @"innerWidth+'x'+innerHeight") isEqual:@"580x440"];
    });
    chasm_browser_hide(web);
    load();
    check(@"hidden", capture(web, 0, 0), @"580x440 BBGBBB");
    check(@"hidden desktop", capture(web, 1440, 900), @"1440x900 BGGGBB");
    chasm_browser_show(web, parent, 10, 20, 580, 440);
    check(@"shown again", NSStringFromRect(web.frame), @"{{10, 20}, {580, 440}}");
}

// What `script` finds on `page` for each of `cases`, read from those files.
static int look(const char *script, const char *page, const char *cases) {
    [NSApplication sharedApplication];
    NSApp.activationPolicy = NSApplicationActivationPolicyProhibited;
    NSString * (^text)(const char *) = ^(const char *path) {
      return [NSString stringWithContentsOfFile:@(path) encoding:NSUTF8StringEncoding error:NULL];
    };
    int focuses = 0;
    ChasmBrowser *web = (__bridge ChasmBrowser *)chasm_browser_new(
        &focuses, nothing, took_focus, no_history, no_move, nothing, no_ask, no_pick, nothing,
        no_found, "", "", NULL, NULL);
    [web loadHTMLString:text(page) baseURL:[NSURL URLWithString:@"http://localhost/"]];
    waitUntil(@"the page", ^BOOL {
      return !web.loading;
    });
    NSDictionary * (^seen)(NSDictionary *) = ^(NSDictionary *args) {
      NSData *json = [NSJSONSerialization dataWithJSONObject:args options:0 error:NULL];
      NSString *body = [NSString
          stringWithFormat:@"const args = %@;\n%@",
                           [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding],
                           text(script)];
      __block id answer = nil;
      [web callAsyncJavaScript:body
                     arguments:nil
                       inFrame:nil
                inContentWorld:WKContentWorld.defaultClientWorld
             completionHandler:^(id result, NSError *error) {
               answer = result ?: error.description;
             }];
      waitUntil(body, ^BOOL {
        return answer != nil;
      });
      return (NSDictionary *)[NSJSONSerialization
          JSONObjectWithData:[answer dataUsingEncoding:NSUTF8StringEncoding]
                     options:0
                       error:NULL];
    };
    NSArray *all = [NSJSONSerialization
        JSONObjectWithData:[text(cases) dataUsingEncoding:NSUTF8StringEncoding]
                   options:0
                     error:NULL];
    check(@"cases", @(all.count > 0), @YES);
    for (NSDictionary *one in all)
        check(one.description, seen(one)[@"shows"], one[@"shows"]);
    waitUntil(@"what fades", ^BOOL {
      return [seen(@{@"text" : @"faded in"})[@"shows"] boolValue] &&
             ![seen(@{@"target" : @"#leaves"})[@"shows"] boolValue];
    });
    check(@"no selector", seen(@{@"target" : @"p[", @"given" : @0})[@"ok"], @NO);
    chasm_browser_drop((__bridge void *)web);
    return failures ? 1 : 0;
}

typedef struct {
    int calls;
    bool loaded;
    bool matched, has_total, capped;
    uint32_t total;
    int32_t current;
} FindState;

static void hear_find_status(void *ctx, const char *message) {
    FindState *s = ctx;
    if (!message)
        s->loaded = true;
}

static void hear_found(void *ctx, bool matched, bool has_total, uint32_t total, int32_t current,
                       bool capped) {
    FindState *s = ctx;
    s->matched = matched;
    s->has_total = has_total;
    s->total = total;
    s->current = current;
    s->capped = capped;
    s->calls++;
}

static int testFind(void) {
    [NSApplication sharedApplication];
    NSApp.activationPolicy = NSApplicationActivationPolicyProhibited;
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 400, 300)
                                                   styleMask:NSWindowStyleMaskBorderless
                                                     backing:NSBackingStoreBuffered
                                                       defer:NO];
    Parent *parent = [[Parent alloc] initWithFrame:NSMakeRect(0, 0, 400, 300)];
    window.contentView = parent;
    FindState state = {0};
    FindState *sp = &state;
    ChasmBrowser *web = (__bridge_transfer ChasmBrowser *)chasm_browser_new(
        sp, hear_find_status, no_focus, no_history, no_move, nothing, no_ask, no_pick, nothing,
        hear_found, "", "", NULL, NULL);
    chasm_browser_show(web, parent, 0, 0, 400, 300);
    NSString *html = @"<!doctype html><style>body{margin:0}.sp{height:1400px}</style>"
                      "<p>Needle one</p><div class=sp></div>"
                      "<p>needle two</p><div class=sp></div>"
                      "<p>NEEDLE three</p>";
    [web loadHTMLString:html baseURL:[NSURL URLWithString:@"http://localhost/"]];
    waitUntil(@"find page", ^BOOL {
      return sp->loaded;
    });

    __block int expected = 0;
    void (^awaitFind)(NSString *) = ^(NSString *what) {
      int want = ++expected;
      waitUntil(what, ^BOOL {
        return sp->calls >= want;
      });
    };

    // Initial search finds 3 matches and starts at index 0.
    chasm_browser_find(web, "nee", false, false, 1000);
    awaitFind(@"initial find");
    check(@"matched", @(state.matched), @YES);
    check(@"total", @(state.total), @3);
    check(@"index 0", @(state.current), @0);
    check(@"not capped", @(state.capped), @NO);

    // Extending the query with keep_index stays on match 0.
    chasm_browser_find(web, "needle", false, true, 1000);
    awaitFind(@"incremental find");
    check(@"incremental index 0", @(state.current), @0);

    // Next match advances to index 1 and scrolls down.
    chasm_browser_find(web, "needle", false, false, 1000);
    awaitFind(@"next match");
    check(@"index 1", @(state.current), @1);
    check(@"scrolled down", @([run(web, @"window.scrollY") doubleValue] > 800), @YES);

    // Previous match returns to index 0 and scrolls back up.
    chasm_browser_find(web, "needle", true, false, 1000);
    awaitFind(@"previous match");
    check(@"back to index 0", @(state.current), @0);
    check(@"scrolled up", @([run(web, @"window.scrollY") doubleValue] < 100), @YES);

    // No matches reports matched=NO.
    chasm_browser_find(web, "nonexistent-xyz", false, false, 1000);
    awaitFind(@"no matches");
    check(@"no match", @(state.matched), @NO);

    // Capped match count reports capped=YES at the cap.
    chasm_browser_find(web, "needle", false, false, 2);
    awaitFind(@"capped find");
    check(@"capped", @(state.capped), @YES);
    check(@"capped total", @(state.total), @2);

    // Clearing find does not alter the DOM.
    chasm_browser_find_clear(web);
    check(@"dom intact", run(web, @"document.querySelectorAll('p').length"), @3);
    return failures ? 1 : 0;
}

int main(int argc, char **argv) {
    @autoreleasepool {
        if (argc > 1 && !strcmp(argv[1], "find"))
            return testFind();
        if (argc == 5 && !strcmp(argv[1], "look"))
            return look(argv[2], argv[3], argv[4]);
        if (argc > 1 && !strcmp(argv[1], "keys"))
            return keys();
        if (argc > 1 && !strcmp(argv[1], "dark"))
            return dark();
        if (argc > 8 && !strcmp(argv[1], "guard"))
            return guard(argv);
        [NSApplication sharedApplication];
        NSApp.activationPolicy = NSApplicationActivationPolicyProhibited;
        if (argc == 7 && !strcmp(argv[1], "store")) {
            testStore(argv[2], argv[3], argv[4], argv[5], argv[6]);
            return failures ? 1 : 0;
        }
        if (argc > 1 && !strcmp(argv[1], "capture")) {
            testCapture();
            return failures ? 1 : 0;
        }
        menus = [NSMutableArray new];
        method_exchangeImplementations(
            class_getClassMethod(NSMenu.class, @selector(popUpContextMenu:withEvent:forView:)),
            class_getClassMethod(NSMenu.class,
                                 @selector(test_popUpContextMenu:withEvent:forView:)));

        CursorWindow *window = [[CursorWindow alloc] initWithContentRect:NSMakeRect(0, 0, 400, 300)
                                                               styleMask:NSWindowStyleMaskBorderless
                                                                 backing:NSBackingStoreBuffered
                                                                   defer:NO];
        Parent *parent = [[Parent alloc] initWithFrame:NSMakeRect(0, 0, 400, 300)];
        window.contentView = parent;
        int focuses = 0;
        ChasmBrowser *web = (__bridge ChasmBrowser *)chasm_browser_new(
            &focuses, nothing, took_focus, no_history, no_move, nothing, no_ask, no_pick, nothing,
            no_found, "", "", NULL, NULL);
        chasm_browser_show(web, parent, 0, 0, 400, 300);
        [web loadHTMLString:PAGE baseURL:[NSURL URLWithString:@"http://localhost/"]];
        waitUntil(@"the page", ^BOOL {
          return !web.loading;
        });

        // Presses and releases a button 20 pt into the row at `y`, and gives
        // what the page heard once it heard `last`.
        NSString * (^click)(BOOL, NSEventModifierFlags, CGFloat, NSString *) =
            ^(BOOL right, NSEventModifierFlags flags, CGFloat y, NSString *last) {
              [window makeFirstResponder:parent];
              [menus removeAllObjects];
              run(web, @"log.length=0");
              mouse(window, right ? NSEventTypeRightMouseDown : NSEventTypeLeftMouseDown, flags, y);
              mouse(window, right ? NSEventTypeRightMouseUp : NSEventTypeLeftMouseUp, flags, y);
              waitUntil([NSString stringWithFormat:@"%@ at %g", last, y], ^BOOL {
                return [run(web, [NSString stringWithFormat:@"log.includes('%@')", last]) boolValue];
              });
              return (NSString *)run(web, @"log.join()");
            };
        // As a click at `y` opens, once it does.
        NSArray * (^menu)(BOOL, CGFloat) = ^(BOOL right, CGFloat y) {
          click(right, right ? 0 : NSEventModifierFlagControl, y,
                right ? @"contextmenu 2" : @"contextmenu 0");
          waitUntil([NSString stringWithFormat:@"the menu at %g", y], ^BOOL {
            return menus.count > 0;
          });
          return menus.firstObject;
        };
        NSString *left = @"mousedown 0,mouseup 0,click 0";
        const CGFloat custom = 20, link = 70, text = 110, field = 170;

        // The page's own menu, and none of WebKit's.
        check(@"right click", click(YES, 0, custom, @"mouseup 2"),
              @"mousedown 2,contextmenu 2,mouseup 2");
        check(@"keys after a right click", @(chasm_browser_has_focus(web)), @YES);
        check(@"chasm told of the keys", @(focuses), @1);
        check(@"control-click", click(NO, NSEventModifierFlagControl, custom, @"click 0"),
              @"mousedown 0,contextmenu 0,mouseup 0,click 0");
        spin(0.3);
        check(@"menus over the page's own", menus, @[]);
        check(@"left click after", click(NO, 0, custom, @"click 0"), left);

        // WebKit's menu, by either click, has only the clipboard's items.
        for (NSNumber *right in @[ @YES, @NO ]) {
            check(@"link menu", menu(right.boolValue, link), @[ @"WKMenuItemIdentifierCopyLink" ]);
            check(@"text menu", menu(right.boolValue, text), @[ @"WKMenuItemIdentifierCopy" ]);
            check(@"field menu", menu(right.boolValue, field),
                  @[ @"WKMenuItemIdentifierCopy", @"WKMenuItemIdentifierPaste" ]);
            // With nothing left for it to hold, no menu opens at all: AppKit
            // would track an empty one until the next click.
            click(right.boolValue, right.boolValue ? 0 : NSEventModifierFlagControl, 250,
                  right.boolValue ? @"contextmenu 2" : @"contextmenu 0");
            spin(0.3);
            check(@"blank page menus", menus, @[]);
            check(@"left click after a menu", click(NO, 0, custom, @"click 0"), left);
        }

        // A control-click with no menu to open doesn't click either, and the
        // next click does.
        run(web, @"log.length=0");
        mouse(window, NSEventTypeLeftMouseDown, NSEventModifierFlagControl, 250);
        waitUntil(@"the menu declined", ^BOOL {
          return web.menuless;
        });
        mouse(window, NSEventTypeLeftMouseUp, NSEventModifierFlagControl, 250);
        spin(0.3);
        check(@"control-click without a menu", run(web, @"log.join()"),
              @"mousedown 0,contextmenu 0");
        check(@"left click after it", click(NO, 0, custom, @"click 0"), left);

        // A right press while the page holds its keys for chasm leaves them held.
        [window makeFirstResponder:web];
        chasm_browser_hold_keys(web, true);
        mouse(window, NSEventTypeRightMouseDown, 0, custom);
        mouse(window, NSEventTypeRightMouseUp, 0, custom);
        check(@"held keys", @(web.holdingKeys), @YES);
        chasm_browser_hold_keys(web, false);

        // Under a floating layer the press is GPUI's, and beside it the page's.
        const float hole[] = {0, 0, 300, 40, 0};
        chasm_browser_holes(web, hole, 1);
        [window makeFirstResponder:parent];
        run(web, @"log.length=0");
        mouse(window, NSEventTypeRightMouseDown, 0, custom);
        mouse(window, NSEventTypeRightMouseUp, 0, custom);
        spin(0.3);
        check(@"presses on the layer", @(parent.rightPresses), @1);
        check(@"page under the layer", run(web, @"log.join()"), @"");
        check(@"keys under the layer", @(chasm_browser_has_focus(web)), @NO);
        check(@"menu beside the layer", menu(YES, link), @[ @"WKMenuItemIdentifierCopyLink" ]);

        // The layer's shadow is on the page while the layer is over it.
        const float shadow[] = {0, 16, 300, 40, 8, 40, 0, 0, 0, 0.5};
        chasm_browser_shadows(web, shadow, 1);
        check(@"shadows", @(web.shade.sublayers.count), @1);
        check(@"shadows in the page", @(web.shade.superlayer == web.layer), @YES);
        CALayer *shade = web.shade;
        chasm_browser_shadows(web, shadow, 1);
        check(@"unchanged shadows kept", @(web.shade == shade), @YES);
        chasm_browser_holes(web, NULL, 0);
        chasm_browser_shadows(web, NULL, 0);
        check(@"shadows once the layer is gone", @(web.shade != nil || shade.superlayer != nil),
              @NO);

        // While a menu of GPUI's is open the page shows, without the keys,
        // and a press anywhere on it is GPUI's.
        [window makeFirstResponder:web];
        run(web, @"log.length=0");
        chasm_browser_take_input(web, false);
        check(@"page beside a menu", @(web.hidden), @NO);
        check(@"keys beside a menu", @(chasm_browser_has_focus(web)), @NO);
        mouse(window, NSEventTypeRightMouseDown, 0, custom);
        mouse(window, NSEventTypeRightMouseUp, 0, custom);
        spin(0.3);
        check(@"presses beside a menu", @(parent.rightPresses), @2);
        check(@"page's presses beside a menu", run(web, @"log.join()"), @"");
        chasm_browser_take_input(web, true);
        check(@"menu after it", menu(YES, link), @[ @"WKMenuItemIdentifierCopyLink" ]);

        // Hiding the page invalidates GPUI's cursor rects now and after the
        // main queue drains; syncing while hidden re-invalidates only when
        // WebKit left a non-crosshair cursor behind.
        window.cursorInvalidations = 0;
        chasm_browser_hide(web);
        check(@"hide invalidates cursor rects", @(window.cursorInvalidations), @1);
        spin(0.05);
        check(@"hide drains pending cursor updates", @(window.cursorInvalidations), @2);
        NSCursor *saved = NSCursor.currentCursor;
        [NSCursor.pointingHandCursor set];
        window.cursorInvalidations = 0;
        chasm_browser_sync_cursor(web);
        check(@"sync repairs overwritten cursor", @(window.cursorInvalidations), @1);
        [NSCursor.crosshairCursor set];
        window.cursorInvalidations = 0;
        chasm_browser_sync_cursor(web);
        check(@"sync skips crosshair cursor", @(window.cursorInvalidations), @0);
        [saved set];
        return failures ? 1 : 0;
    }
}
