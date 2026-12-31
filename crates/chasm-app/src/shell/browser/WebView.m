#import <QuartzCore/QuartzCore.h>
#import <WebKit/WebKit.h>
#import <arpa/inet.h>
#import <objc/runtime.h>

static bool local(NSURL *url) {
    NSString *scheme = url.scheme.lowercaseString;
    if (!([scheme isEqual:@"http"] || [scheme isEqual:@"https"]) || url.user || url.password)
        return false;
    NSString *host = url.host.lowercaseString;
    if ([host isEqual:@"localhost"] || [host isEqual:@"::1"] || [host isEqual:@"[::1]"])
        return true;
    struct in_addr ip;
    return host.length &&
           [host lengthOfBytesUsingEncoding:NSUTF8StringEncoding] == strlen(host.UTF8String) &&
           inet_pton(AF_INET, host.UTF8String, &ip) == 1 && (ntohl(ip.s_addr) >> 24) == 127;
}

bool chasm_browser_local(const char *url) { return local([NSURL URLWithString:@(url)]); }

// The name `calls.js` sends its messages to.
static NSString *const CALLS = @"chasmCalls";
// And the one `selection.js` does.
static NSString *const SELECTION = @"chasmSelection";

typedef void (*Status)(void *, const char *);
typedef void (*Focused)(void *);
typedef void (*Receive)(void *, const void *, size_t, size_t, const char *, const char *, bool);
typedef void (*Answer)(void *, bool, const char *);
typedef void (*History)(void *, bool, bool);
typedef void (*Moved)(void *, const char *, bool);
typedef void (*Open)(void *, const char *);
typedef void (*Called)(void *, uint16_t);
typedef void (*Selected)(void *, const char *);
typedef void (*Found)(void *, bool, bool, uint32_t, int32_t, bool);
typedef void (*Ask)(void *, uint32_t, int, const char *, const char *);
typedef void (*Pick)(void *, uint32_t, bool, bool);
// Settles what the page waits for: a dialog with `text`, nil to cancel,
// or a file request with `urls`, nil to cancel.
typedef void (^Settle)(NSString *text, NSArray<NSURL *> *urls);

typedef NS_OPTIONS(NSUInteger, ChasmFindOptions) {
    ChasmFindOptionsCaseInsensitive = 1 << 0,
    ChasmFindOptionsBackwards = 1 << 3,
    ChasmFindOptionsWrapAround = 1 << 4,
    ChasmFindOptionsShowFindIndicator = 1 << 6,
    ChasmFindOptionsShowHighlight = 1 << 7,
    ChasmFindOptionsNoIndexChange = 1 << 8,
    ChasmFindOptionsDetermineMatchIndex = 1 << 9,
};

@interface WKWebView (ChasmFind)
- (void)_findString:(NSString *)string options:(ChasmFindOptions)options maxCount:(NSUInteger)maxCount;
- (void)_hideFindUI;
- (void)_setFindDelegate:(id)delegate;
@end

@class ChasmStore;

@interface ChasmBrowser : WKWebView <WKNavigationDelegate, WKUIDelegate, WKScriptMessageHandler>
@property NSUInteger generation;
@property ChasmStore *store;
@property(copy) NSURL *pendingAddress;
@property BOOL blocked;
@property(copy) void (^status)(const char *);
@property(copy) void (^focused)(void);
@property(copy) void (^history)(bool, bool);
@property(copy) void (^moved)(const char *, bool);
@property(copy) void (^open)(const char *);
@property(copy) void (^called)(uint16_t);
@property(copy) void (^selected)(const char *);
@property(copy) void (^found)(bool, bool, uint32_t, int32_t, bool);
@property uint32_t findMaxCount;
// The content rules in force, those asked for since, and what was to load
// meanwhile. A page whose rules WebKit doesn't take loads nothing.
@property WKContentRuleList *rules;
@property NSUInteger rulesAsked;
@property BOOL rulesPending, rulesFailed;
@property(copy) void (^held)(void);
// Where the page is on its way to, by its last redirect if it had one, and
// whether with a form's content.
@property(copy) NSURL *heading;
@property BOOL sending;
@property(copy) void (^ask)(uint32_t, int, const char *, const char *);
@property(copy) void (^pick)(uint32_t, bool, bool);
// The page's dialogs and file requests that wait for chasm's answer, by
// the id they were sent with.
@property NSMutableDictionary<NSNumber *, Settle> *waiting;
@property uint32_t asked;
// Whether the page turned light or dark out of view, so that what it last
// painted may be the other.
@property BOOL repaint;
// Counts the times it was kept clear until it had painted anew.
@property NSUInteger veils;
// Whether the web process has had a document of the page's. Until then it
// paints an empty one, white also where pages are dark, and the view is clear.
@property BOOL committed;
// Take the keys back once shown again, as they were before it hid.
@property BOOL focusWhenShown;
// Keep the keys, and the page's focus, but pass what is typed to GPUI.
@property BOOL holdingKeys;
// Whether the last press asked for a menu and none opened.
@property BOOL menuless;
// Where GPUI's floating layers are over the page, from its top left: the
// page is cut away there, and clicks there go through to GPUI.
@property(copy) NSArray<NSValue *> *holes;
// The holes, their radii and the page's bounds the mask was drawn for.
@property(copy) NSArray *holeShape;
// The layers' shadows on the page, and what they were drawn for.
@property CALayer *shade;
@property(copy) NSArray *shadeShape;
// GPUI has the keys and the pointer, for a menu or popover of its own.
@property BOOL inert;
@end

// Keeps a page clear until it has painted anew: into the second animation
// frame, as the first can come before that paint. A page whose scripts spin
// shows as it is after a while. One without a document waits for that first.
static void veil(ChasmBrowser *web) {
    NSUInteger veil = ++web.veils;
    web.alphaValue = 0;
    if (!web.committed)
        return;
    __weak ChasmBrowser *weak = web;
    dispatch_block_t lift = ^{
      if (weak.veils == veil)
          weak.alphaValue = 1;
    };
    [web callAsyncJavaScript:@"await new Promise(done => requestAnimationFrame("
                              "() => requestAnimationFrame(done)))"
                   arguments:nil
                     inFrame:nil
              inContentWorld:WKContentWorld.defaultClientWorld
           completionHandler:^(__unused id result, __unused NSError *error) {
             lift();
           }];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 500 * NSEC_PER_MSEC), dispatch_get_main_queue(),
                   lift);
}

@implementation ChasmBrowser
static bool allowed(NSURL *url, BOOL mainFrame) {
    return local(url) || (!mainFrame && ([url.absoluteString isEqual:@"about:blank"] ||
                                         [url.absoluteString isEqual:@"about:srcdoc"]));
}

- (void)webView:(WKWebView *)web
    decidePolicyForNavigationAction:(WKNavigationAction *)action
                    decisionHandler:(void (^)(WKNavigationActionPolicy))decide {
    // A new window's navigation goes on to createWebViewWithConfiguration,
    // which hands its address to chasm instead.
    if (!action.targetFrame) {
        decide(action.shouldPerformDownload ? WKNavigationActionPolicyCancel
                                            : WKNavigationActionPolicyAllow);
        return;
    }
    if (action.targetFrame.mainFrame) {
        self.heading = action.request.URL;
        self.sending = ![action.request.HTTPMethod ?: @"GET" isEqual:@"GET"];
    }
    BOOL allow = action.targetFrame && allowed(action.request.URL, action.targetFrame.mainFrame) &&
                 !action.shouldPerformDownload;
    decide(allow ? WKNavigationActionPolicyAllow : WKNavigationActionPolicyCancel);
    if (!allow && action.targetFrame.mainFrame)
        self.status("Only local web pages can open here.");
}

- (void)webView:(WKWebView *)web
    decidePolicyForNavigationResponse:(WKNavigationResponse *)response
                      decisionHandler:(void (^)(WKNavigationResponsePolicy))decide {
    BOOL allow = response.canShowMIMEType && allowed(response.response.URL, response.forMainFrame);
    if (!allow && response.forMainFrame)
        self.blocked = YES;
    decide(allow ? WKNavigationResponsePolicyAllow : WKNavigationResponsePolicyCancel);
    if (!allow && response.forMainFrame)
        self.status("Cannot open this response.");
}

- (void)webView:(WKWebView *)web didStartProvisionalNavigation:(WKNavigation *)navigation {
    self.generation++;
    self.blocked = NO;
    self.status("Loading…");
}

- (void)webView:(WKWebView *)web didCommitNavigation:(WKNavigation *)navigation {
    if (!self.committed) {
        self.committed = YES;
        // Out of view it paints nothing, so it waits until it shows.
        if (self.hidden)
            self.repaint = YES;
        else
            veil(self);
    }
    if (self.called)
        self.called(0);
}

- (void)webView:(WKWebView *)web didFinishNavigation:(WKNavigation *)navigation {
    self.pendingAddress = nil;
    self.status(NULL);
}

- (void)webView:(WKWebView *)web
    didFailNavigation:(WKNavigation *)navigation
            withError:(NSError *)error {
    self.generation++;
    // WebKit has no public name for the error of a load its content rules
    // stopped.
    if (self.rules && [error.domain isEqual:@"WebKitErrorDomain"] && error.code == 104) {
        self.pendingAddress = nil;
        NSURL *to = self.heading ?: error.userInfo[NSURLErrorFailingURLErrorKey];
        self.moved(to.absoluteString.UTF8String ?: "", self.sending);
        return;
    }
    if (!self.blocked && error.code != NSURLErrorCancelled)
        self.status("Cannot load this page. Check the server and try again.");
}

- (void)webView:(WKWebView *)web
    didFailProvisionalNavigation:(WKNavigation *)navigation
                       withError:(NSError *)error {
    [self webView:web didFailNavigation:navigation withError:error];
}

- (void)webViewWebContentProcessDidTerminate:(WKWebView *)web {
    self.generation++;
    self.committed = NO;
    veil(self);
    self.status("Page stopped. Reload to try again.");
}

- (void)webView:(WKWebView *)web
    requestMediaCapturePermissionForOrigin:(WKSecurityOrigin *)origin
                          initiatedByFrame:(WKFrameInfo *)frame
                                      type:(WKMediaCaptureType)type
                           decisionHandler:(void (^)(WKPermissionDecision))decide {
    decide(WKPermissionDecisionDeny);
}

// No window opens: chasm shows the address here or in the system browser.
- (WKWebView *)webView:(WKWebView *)web
    createWebViewWithConfiguration:(WKWebViewConfiguration *)config
               forNavigationAction:(WKNavigationAction *)action
                    windowFeatures:(WKWindowFeatures *)features {
    const char *url = action.request.URL.absoluteString.UTF8String;
    if (url && *url)
        self.open(url);
    return nil;
}

// A port from `calls.js`, or a place from `selection.js`.
- (void)userContentController:(WKUserContentController *)content
      didReceiveScriptMessage:(WKScriptMessage *)message {
    if ([message.name isEqual:SELECTION]) {
        NSString *where = message.body;
        if ([where isKindOfClass:NSString.class] && where.length <= 512 && self.selected)
            self.selected(where.UTF8String ?: "");
        return;
    }
    if (![message.body isKindOfClass:NSNumber.class])
        return;
    double port = [message.body doubleValue];
    if (port >= 1 && port <= UINT16_MAX && self.called)
        self.called((uint16_t)port);
}

- (uint32_t)wait:(Settle)settle {
    uint32_t id = ++self.asked;
    self.waiting[@(id)] = settle;
    return id;
}

// Alerts, confirms, prompts and file requests go to chasm, which shows
// them or answers for an agent; the page's script waits until then.
- (void)webView:(WKWebView *)web
    runJavaScriptAlertPanelWithMessage:(NSString *)message
                      initiatedByFrame:(WKFrameInfo *)frame
                     completionHandler:(void (^)(void))done {
    uint32_t id = [self wait:^(__unused NSString *text, __unused NSArray<NSURL *> *urls) {
      done();
    }];
    self.ask(id, 0, message.UTF8String ?: "", "");
}

- (void)webView:(WKWebView *)web
    runJavaScriptConfirmPanelWithMessage:(NSString *)message
                        initiatedByFrame:(WKFrameInfo *)frame
                       completionHandler:(void (^)(BOOL))done {
    uint32_t id = [self wait:^(NSString *text, __unused NSArray<NSURL *> *urls) {
      done(text != nil);
    }];
    self.ask(id, 1, message.UTF8String ?: "", "");
}

- (void)webView:(WKWebView *)web
    runJavaScriptTextInputPanelWithPrompt:(NSString *)message
                              defaultText:(NSString *)initial
                         initiatedByFrame:(WKFrameInfo *)frame
                        completionHandler:(void (^)(NSString *))done {
    uint32_t id = [self wait:^(NSString *text, __unused NSArray<NSURL *> *urls) {
      done(text);
    }];
    self.ask(id, 2, message.UTF8String ?: "", initial.UTF8String ?: "");
}

- (void)webView:(WKWebView *)web
    runOpenPanelWithParameters:(WKOpenPanelParameters *)parameters
              initiatedByFrame:(WKFrameInfo *)frame
             completionHandler:(void (^)(NSArray<NSURL *> *))done {
    uint32_t id = [self wait:^(__unused NSString *text, NSArray<NSURL *> *urls) {
      done(urls.count ? urls : nil);
    }];
    self.pick(id, parameters.allowsMultipleSelection, parameters.allowsDirectories);
}

- (void)settle:(uint32_t)id text:(NSString *)text urls:(NSArray<NSURL *> *)urls {
    Settle settle = self.waiting[@(id)];
    if (!settle)
        return;
    [self.waiting removeObjectForKey:@(id)];
    settle(text, urls);
}

- (void)observeValueForKeyPath:(NSString *)path
                      ofObject:(id)object
                        change:(NSDictionary *)change
                       context:(void *)context {
    self.history(self.canGoBack, self.canGoForward);
}

// `_WKFindDelegate` callbacks from `_findString:options:maxCount:`.
- (void)_webView:(WKWebView *)web
    didFindMatches:(NSUInteger)matchCount
         forString:(NSString *)string
    withMatchIndex:(NSInteger)matchIndex {
    (void)web;
    (void)string;
    bool capped = matchCount == UINT_MAX || matchCount > self.findMaxCount;
    uint32_t total = capped ? self.findMaxCount : (uint32_t)matchCount;
    int32_t current = (matchIndex >= 0 && matchIndex <= INT32_MAX) ? (int32_t)matchIndex : -1;
    self.found(true, true, total, current, capped);
}

- (void)_webView:(WKWebView *)web didFailToFindString:(NSString *)string {
    (void)web;
    (void)string;
    self.found(false, true, 0, -1, false);
}

// A click into the page takes the keys natively, out of GPUI's sight.
- (BOOL)becomeFirstResponder {
    BOOL became = [super becomeFirstResponder];
    if (became)
        self.focused();
    return became;
}

- (BOOL)resignFirstResponder {
    BOOL resigned = [super resignFirstResponder];
    if (resigned)
        self.holdingKeys = NO;
    return resigned;
}

- (void)keyDown:(NSEvent *)event {
    if (self.holdingKeys)
        [self.superview keyDown:event];
    else
        [super keyDown:event];
}

- (void)keyUp:(NSEvent *)event {
    if (self.holdingKeys)
        [self.superview keyUp:event];
    else
        [super keyUp:event];
}

// AppKit gives a view the keys on a left press alone; a menu the page draws
// for a right press needs them too.
- (void)rightMouseDown:(NSEvent *)event {
    [self.window makeFirstResponder:self];
    [super rightMouseDown:event];
}

// Of WebKit's own menu, which shows unless the page prevents it, only what
// uses the clipboard stays: the rest includes actions that open URLs in
// other apps, download them or search the web.
static void keepClipboardItems(NSMenu *menu) {
    NSSet *kept = [NSSet setWithObjects:@"WKMenuItemIdentifierCopy", @"WKMenuItemIdentifierCopyLink",
                                        @"WKMenuItemIdentifierPaste", nil];
    for (NSMenuItem *item in menu.itemArray)
        if (!item.identifier || ![kept containsObject:item.identifier])
            [menu removeItem:item];
    // The menu is chasm's, not the page's, which can be light in a dark app.
    menu.appearance = NSApp.effectiveAppearance;
    // Nor does AppKit add other apps' items.
    menu.allowsContextMenuPlugIns = NO;
}

// WebKit's private delegate method, the one place to open no menu: AppKit
// tracks even an empty one, which takes the next click.
- (void)_webView:(WKWebView *)web
    getContextMenuFromProposedMenu:(NSMenu *)menu
                        forElement:(id)element
                          userInfo:(id<NSSecureCoding>)info
                 completionHandler:(void (^)(NSMenu *))done {
    keepClipboardItems(menu);
    self.menuless = !menu.numberOfItems;
    done(menu.numberOfItems ? menu : nil);
}

- (void)mouseDown:(NSEvent *)event {
    self.menuless = NO;
    [super mouseDown:event];
}

// A menu takes the release of the control-click that opens it. With none to,
// the page would take it for a click, as on a button.
- (void)mouseUp:(NSEvent *)event {
    if (!self.menuless)
        [super mouseUp:event];
    self.menuless = NO;
}

// Holds the menu to the same items should WebKit not ask the method above.
- (void)willOpenMenu:(NSMenu *)menu withEvent:(NSEvent *)event {
    [super willOpenMenu:menu withEvent:event];
    keepClipboardItems(menu);
}

// A hole from the top left, in the view's own coordinates.
- (NSRect)viewRect:(NSRect)hole {
    if (!self.isFlipped)
        hole.origin.y = NSHeight(self.bounds) - NSMaxY(hole);
    return hole;
}

- (NSView *)hitTest:(NSPoint)point {
    if (self.inert)
        return nil;
    NSView *hit = [super hitTest:point];
    if (!hit || !self.holes.count)
        return hit;
    NSPoint at = [self convertPoint:point fromView:self.superview];
    for (NSValue *hole in self.holes)
        if (NSPointInRect(at, [self viewRect:hole.rectValue]))
            return nil;
    return hit;
}
@end

typedef void (^Step)(dispatch_block_t done);

// The cookies and site data that the pages of a project share, under an
// identifier WebKit keeps them by. Its steps run one at a time, so a page
// loads only once the cookies are in place, or cleared.
@interface ChasmStore : NSObject <WKHTTPCookieStoreObserver>
@property WKWebsiteDataStore *data;
// Where the cookies that last for the session are kept, as many sign-ins'
// do: WebKit writes only those that expire. Nil in memory.
@property(copy) NSURL *sessions;
@property NSMutableArray<Step> *steps;
@property BOOL stepping, saving, saveAgain;
@end

@implementation ChasmStore
// The store under `identifier`, open for as long as the app runs, so that
// it also outlives its pages where it is in memory: before macOS 14 WebKit
// keeps none by identifier.
+ (ChasmStore *)storeFor:(NSString *)identifier sessions:(NSString *)sessions {
    static NSMutableDictionary<NSString *, ChasmStore *> *stores;
    if (!stores)
        stores = [NSMutableDictionary new];
    ChasmStore *store = stores[identifier];
    if (store)
        return store;
    store = [ChasmStore new];
    store.steps = [NSMutableArray new];
    NSUUID *uuid = [[NSUUID alloc] initWithUUIDString:identifier];
    if (@available(macOS 14.0, *)) {
        if (uuid) {
            store.data = [WKWebsiteDataStore dataStoreForIdentifier:uuid];
            store.sessions = [NSURL fileURLWithPath:sessions];
        }
    }
    if (!store.data)
        store.data = WKWebsiteDataStore.nonPersistentDataStore;
    stores[identifier] = store;
    if (store.sessions)
        [store restore];
    return store;
}

- (void)step:(Step)step {
    [self.steps addObject:step];
    if (!self.stepping)
        [self next];
}

- (void)next {
    Step step = self.steps.firstObject;
    self.stepping = step != nil;
    if (!step)
        return;
    [self.steps removeObjectAtIndex:0];
    step(^{
      [self next];
    });
}

- (void)restore {
    [self step:^(dispatch_block_t done) {
      NSData *kept = [NSData dataWithContentsOfURL:self.sessions];
      NSArray *all = kept ? [NSPropertyListSerialization propertyListWithData:kept
                                                                      options:0
                                                                       format:NULL
                                                                        error:NULL]
                          : nil;
      dispatch_group_t set = dispatch_group_create();
      for (NSDictionary *properties in [all isKindOfClass:NSArray.class] ? all : @[]) {
          NSHTTPCookie *cookie = [properties isKindOfClass:NSDictionary.class]
                                     ? [NSHTTPCookie cookieWithProperties:properties]
                                     : nil;
          if (!cookie)
              continue;
          dispatch_group_enter(set);
          [self.data.httpCookieStore setCookie:cookie
                             completionHandler:^{
                               dispatch_group_leave(set);
                             }];
      }
      dispatch_group_notify(set, dispatch_get_main_queue(), ^{
        // Only now, so that a change saves them all.
        [self.data.httpCookieStore addObserver:self];
        done();
      });
    }];
}

- (void)cookiesDidChangeInCookieStore:(WKHTTPCookieStore *)store {
    self.saveAgain = self.saving;
    if (self.saving)
        return;
    self.saving = YES;
    [store getAllCookies:^(NSArray<NSHTTPCookie *> *cookies) {
      NSMutableArray *kept = [NSMutableArray new];
      for (NSHTTPCookie *cookie in cookies)
          if (cookie.sessionOnly && cookie.properties)
              [kept addObject:cookie.properties];
      [self write:kept];
      self.saving = NO;
      if (self.saveAgain)
          [self cookiesDidChangeInCookieStore:store];
    }];
}

- (void)write:(NSArray *)kept {
    NSFileManager *files = NSFileManager.defaultManager;
    NSData *data = kept.count
                       ? [NSPropertyListSerialization dataWithPropertyList:kept
                                                                    format:NSPropertyListBinaryFormat_v1_0
                                                                   options:0
                                                                     error:NULL]
                       : nil;
    if (!data) {
        [files removeItemAtURL:self.sessions error:NULL];
        return;
    }
    // Only the user can read it, from the start.
    NSURL *next = [self.sessions URLByAppendingPathExtension:@"new"];
    if ([files createFileAtPath:next.path
                       contents:data
                     attributes:@{NSFilePosixPermissions : @0600}])
        rename(next.fileSystemRepresentation, self.sessions.fileSystemRepresentation);
}

- (void)clear:(dispatch_block_t)cleared {
    [self step:^(dispatch_block_t done) {
      // Once the pages just closed are gone, so none stores more.
      dispatch_async(dispatch_get_main_queue(), ^{
        [self.data removeDataOfTypes:WKWebsiteDataStore.allWebsiteDataTypes
                       modifiedSince:NSDate.distantPast
                   completionHandler:^{
                     if (self.sessions) {
                         [NSFileManager.defaultManager removeItemAtURL:self.sessions error:NULL];
                         // Over what a save begun before writes.
                         [self cookiesDidChangeInCookieStore:self.data.httpCookieStore];
                     }
                     cleared();
                     done();
                   }];
      });
    }];
}
@end

typedef void (*Cleared)(void *);

// Deletes what the pages of store `identifier` kept, and says when.
void chasm_browser_clear(const char *identifier, const char *sessions, void *token,
                         Cleared cleared) {
    [[ChasmStore storeFor:@(identifier) sessions:@(sessions)] clear:^{
      cleared(token);
    }];
}

// Rust owns one retained view. Delegates and the status callback are detached
// before its event channel is dropped.
// `console` runs in the page's world as each of its documents starts, and
// `selection` in chasm's, telling `selected` where text is selected. The
// page shares the cookies and site data of store `identifier`, or with NULL
// has its own, in memory.
void *chasm_browser_new(void *context, Status status, Focused focused, History history, Moved moved,
                        Open open, Ask ask, Pick pick, Selected selected, Found found,
                        const char *console, const char *selection, const char *identifier,
                        const char *sessions) {
    WKWebViewConfiguration *config = [WKWebViewConfiguration new];
    ChasmStore *store =
        identifier ? [ChasmStore storeFor:@(identifier) sessions:@(sessions)] : nil;
    config.websiteDataStore = store ? store.data : WKWebsiteDataStore.nonPersistentDataStore;
    config.preferences.javaScriptCanOpenWindowsAutomatically = NO;
    [config.userContentController
        addUserScript:[[WKUserScript alloc] initWithSource:@(console)
                                             injectionTime:WKUserScriptInjectionTimeAtDocumentStart
                                          forMainFrameOnly:YES
                                            inContentWorld:WKContentWorld.pageWorld]];
    [config.userContentController
        addUserScript:[[WKUserScript alloc] initWithSource:@(selection)
                                             injectionTime:WKUserScriptInjectionTimeAtDocumentStart
                                          forMainFrameOnly:YES
                                            inContentWorld:WKContentWorld.defaultClientWorld]];
    // Throttle idle hidden user tabs by default; `chasm_browser_set_active`
    // switches to `WKInactiveSchedulingPolicyNone` while an agent drives the
    // page out of view.
    if (@available(macOS 14.0, *))
        config.preferences.inactiveSchedulingPolicy = WKInactiveSchedulingPolicyThrottle;
    // A page that loads before it is first shown lays out at this size.
    ChasmBrowser *web = [[ChasmBrowser alloc] initWithFrame:NSMakeRect(0, 0, 1280, 800)
                                            configuration:config];
    web.store = store;
    web.navigationDelegate = web;
    web.UIDelegate = web;
    web.status = ^(const char *message) {
      status(context, message);
    };
    web.focused = ^{
      focused(context);
    };
    web.history = ^(bool back, bool forward) {
      history(context, back, forward);
    };
    web.moved = ^(const char *url, bool sent) {
      moved(context, url, sent);
    };
    web.open = ^(const char *url) {
      open(context, url);
    };
    web.ask = ^(uint32_t id, int kind, const char *message, const char *initial) {
      ask(context, id, kind, message, initial);
    };
    web.pick = ^(uint32_t id, bool multiple, bool directories) {
      pick(context, id, multiple, directories);
    };
    web.selected = ^(const char *where) {
      selected(context, where);
    };
    web.found = ^(bool matched, bool has_total, uint32_t total, int32_t current, bool capped) {
      found(context, matched, has_total, total, current, capped);
    };
    if ([web respondsToSelector:@selector(_setFindDelegate:)])
        [web _setFindDelegate:web];
    [web.configuration.userContentController addScriptMessageHandler:web
                                                        contentWorld:WKContentWorld.defaultClientWorld
                                                                name:SELECTION];
    web.waiting = [NSMutableDictionary new];
    [web addObserver:web forKeyPath:@"canGoBack" options:0 context:NULL];
    [web addObserver:web forKeyPath:@"canGoForward" options:0 context:NULL];
    web.hidden = YES;
    veil(web);
    return (__bridge_retained void *)web;
}

// Tells of the loopback ports the page calls from now on, 0 standing for a
// new document. `in_page` runs in the page's world and `own` in chasm's, as
// each document starts in any frame.
void chasm_browser_watch(ChasmBrowser *web, void *context, Called called, const char *in_page,
                         const char *own) {
    web.called = ^(uint16_t port) {
      called(context, port);
    };
    WKUserContentController *content = web.configuration.userContentController;
    WKContentWorld *world = WKContentWorld.defaultClientWorld;
    [content addScriptMessageHandler:web contentWorld:world name:CALLS];
    WKUserScriptInjectionTime start = WKUserScriptInjectionTimeAtDocumentStart;
    [content addUserScript:[[WKUserScript alloc] initWithSource:@(own)
                                                  injectionTime:start
                                               forMainFrameOnly:NO
                                                 inContentWorld:world]];
    [content addUserScript:[[WKUserScript alloc] initWithSource:@(in_page)
                                                  injectionTime:start
                                               forMainFrameOnly:NO
                                                 inContentWorld:WKContentWorld.pageWorld]];
}

bool chasm_browser_has_focus(ChasmBrowser *web) {
    NSResponder *responder = web.window.firstResponder;
    return [responder isKindOfClass:NSView.class] && [(NSView *)responder isDescendantOf:web];
}

void chasm_browser_focus(ChasmBrowser *web) {
    if (chasm_browser_has_focus(web))
        [web.window makeFirstResponder:web.superview];
}

void chasm_browser_focus_when_shown(ChasmBrowser *web) {
    web.holdingKeys = NO;
    web.focusWhenShown = YES;
}

static void resetCursor(ChasmBrowser *web) {
    if (web.window && web.superview)
        [web.window invalidateCursorRectsForView:web.superview];
}

// While the page takes no input it shows, but gives back the keys, and
// presses on it go through to GPUI.
void chasm_browser_take_input(ChasmBrowser *web, bool takes) {
    BOOL wasInert = web.inert;
    web.inert = !takes;
    if (!takes) {
        web.focusWhenShown = NO;
        web.holdingKeys = NO;
        chasm_browser_focus(web);
        if (!wasInert)
            resetCursor(web);
    }
}

void chasm_browser_hold_keys(ChasmBrowser *web, bool hold) {
    web.holdingKeys = hold && chasm_browser_has_focus(web);
}

// Runs an Edit command on the page while it has the keys natively and isn't
// holding them for GPUI. Returns whether the page took it.
bool chasm_browser_edit(ChasmBrowser *web, int op) {
    if (web.holdingKeys || !chasm_browser_has_focus(web))
        return false;
    SEL action = NULL;
    switch (op) {
    case 0:
        [web.undoManager undo];
        return true;
    case 1:
        [web.undoManager redo];
        return true;
    case 2:
        action = @selector(cut:);
        break;
    case 3:
        action = @selector(copy:);
        break;
    case 4:
        action = @selector(paste:);
        break;
    case 5:
        action = @selector(pasteAsPlainText:);
        break;
    case 6:
        action = @selector(delete:);
        break;
    case 7:
        action = @selector(selectAll:);
        break;
    default:
        return false;
    }
    [NSApp sendAction:action to:web from:nil];
    return true;
}

void chasm_browser_find(ChasmBrowser *web, const char *query, bool backwards, bool keep_index,
                        uint32_t max_count) {
    if (!query || !*query)
        return;
    NSString *needle = @(query);
    web.findMaxCount = max_count;
    if ([web respondsToSelector:@selector(_findString:options:maxCount:)]) {
        ChasmFindOptions opts = ChasmFindOptionsCaseInsensitive | ChasmFindOptionsWrapAround |
                                ChasmFindOptionsShowHighlight | ChasmFindOptionsShowFindIndicator |
                                ChasmFindOptionsDetermineMatchIndex;
        if (backwards)
            opts |= ChasmFindOptionsBackwards;
        if (keep_index)
            opts |= ChasmFindOptionsNoIndexChange;
        [web _findString:needle options:opts maxCount:max_count];
        return;
    }
    WKFindConfiguration *config = [WKFindConfiguration new];
    config.backwards = backwards;
    config.caseSensitive = NO;
    config.wraps = YES;
    __weak ChasmBrowser *weak = web;
    [web findString:needle
          withConfiguration:config
          completionHandler:^(WKFindResult *result) {
            if (weak && weak.found)
                weak.found(result.matchFound, false, 0, -1, false);
          }];
}

void chasm_browser_find_clear(ChasmBrowser *web) {
    if ([web respondsToSelector:@selector(_hideFindUI)])
        [web _hideFindUI];
}

void chasm_browser_hide(ChasmBrowser *web) {
    web.focusWhenShown = NO;
    web.holdingKeys = NO;
    if (!web.hidden) {
        web.generation++;
        chasm_browser_focus(web);
        web.hidden = YES;
        // WebKit sets NSCursor directly behind GPUI's back, so invalidate
        // GPUI's cursor rects now and once more after pending main-queue
        // cursor updates from the web process have drained.
        resetCursor(web);
        NSUInteger generation = web.generation;
        __weak ChasmBrowser *weak = web;
        dispatch_async(dispatch_get_main_queue(), ^{
          if (weak && weak.hidden && weak.generation == generation)
              resetCursor(weak);
        });
    }
}

// Re-applies GPUI's cursor rect if WebKit overwrote NSCursor after the page
// hid (for example, from an in-flight SetCursor IPC), since GPUI skips
// invalidation when its cached cursor style hasn't changed.
void chasm_browser_sync_cursor(ChasmBrowser *web) {
    if (!web.hidden || !web.window || !web.superview)
        return;
    if (NSCursor.currentCursor != NSCursor.crosshairCursor)
        [web.window invalidateCursorRectsForView:web.superview];
}

void chasm_browser_drop(void *owned) {
    ChasmBrowser *web = (__bridge_transfer ChasmBrowser *)owned;
    chasm_browser_hide(web);
    web.navigationDelegate = nil;
    web.UIDelegate = nil;
    web.status = ^(const char *message) {
      (void)message;
    };
    web.focused = ^{
    };
    [web removeObserver:web forKeyPath:@"canGoBack"];
    [web removeObserver:web forKeyPath:@"canGoForward"];
    web.history = ^(bool back, bool forward) {
      (void)back, (void)forward;
    };
    web.moved = ^(const char *url, bool sent) {
      (void)url, (void)sent;
    };
    web.called = nil;
    web.selected = nil;
    if ([web respondsToSelector:@selector(_setFindDelegate:)])
        [web _setFindDelegate:nil];
    web.found = ^(bool m, bool h, uint32_t t, int32_t c, bool cap) {
      (void)m, (void)h, (void)t, (void)c, (void)cap;
    };
    // The controller holds the view otherwise.
    for (NSString *name in @[ CALLS, SELECTION ])
        [web.configuration.userContentController
            removeScriptMessageHandlerForName:name
                                 contentWorld:WKContentWorld.defaultClientWorld];
    web.held = nil;
    web.open = ^(const char *url) {
      (void)url;
    };
    web.ask = ^(uint32_t id, int kind, const char *message, const char *initial) {
      (void)id, (void)kind, (void)message, (void)initial;
    };
    web.pick = ^(uint32_t id, bool multiple, bool directories) {
      (void)id, (void)multiple, (void)directories;
    };
    // WebKit requires every completion handler to be called.
    for (NSNumber *id in web.waiting.allKeys)
        [web settle:id.unsignedIntValue text:nil urls:nil];
    [web stopLoading];
    [web removeFromSuperview];
}

// GPUI's view, the window's root, sees many keys before the page: AppKit
// offers it each key with Command, Control or Function, which arrows, Home,
// F5 and their like carry, as a key equivalent. It also hears those the page
// leaves unused, and all of them while the page holds its keys. GPUI gives
// such a key to its view's input context, but macOS types into the active
// context, the page's: U+001C for a left arrow. So the view has no context
// while a page in it has the keys, and GPUI only looks for its shortcuts.
static void leaveTypingToPages(NSView *view) {
    static NSMutableSet<Class> *done;
    if (!done)
        done = [NSMutableSet new];
    Class class = view.class;
    if ([done containsObject:class])
        return;
    [done addObject:class];
    SEL name = @selector(inputContext);
    Method method = class_getInstanceMethod(class, name);
    NSTextInputContext *(*original)(NSView *, SEL) = (void *)method_getImplementation(method);
    IMP context = imp_implementationWithBlock(^NSTextInputContext *(NSView *root) {
      NSResponder *responder = root.window.firstResponder;
      if (responder != root && [responder isKindOfClass:NSView.class])
          for (NSView *v = (NSView *)responder; v && v != root; v = v.superview)
              if ([v isKindOfClass:ChasmBrowser.class])
                  return nil;
      return original(root, name);
    });
    // Adds an override where the class inherits NSView's.
    class_replaceMethod(class, name, context, method_getTypeEncoding(method));
}

void chasm_browser_show(ChasmBrowser *web, NSView *view, float x, float y, float w, float h) {
    if (web.superview != view) {
        leaveTypingToPages(view);
        [view addSubview:web];
    }
    NSRect frame = NSMakeRect(x, view.isFlipped ? y : NSHeight(view.bounds) - y - h, w, h);
    if (!NSEqualRects(frame, web.frame)) {
        web.generation++;
        web.frame = frame;
    }
    web.hidden = NO;
    if (web.repaint) {
        web.repaint = NO;
        veil(web);
    }
    if (web.focusWhenShown) {
        web.focusWhenShown = NO;
        [web.window makeFirstResponder:web];
    }
}

// Lays a page out of view out at `w` by `h` points, until it is shown or
// given another size. One in view keeps the size it shows at.
void chasm_browser_lay_out(ChasmBrowser *web, uint32_t w, uint32_t h) {
    NSSize size = NSMakeSize(w, h);
    if (!web.hidden || NSEqualSizes(size, web.frame.size))
        return;
    web.generation++;
    [web setFrameSize:size];
}

// Cuts the page away under `count` of GPUI's floating layers, five floats
// each (x, y, width, height from its top left, and corner radius), so they
// show over it and take its clicks there.
void chasm_browser_holes(ChasmBrowser *web, const float *holes, size_t count) {
    NSMutableArray<NSValue *> *rects = [NSMutableArray arrayWithCapacity:count];
    NSMutableArray<NSNumber *> *radii = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; i++) {
        const float *h = holes + 5 * i;
        [rects addObject:[NSValue valueWithRect:NSMakeRect(h[0], h[1], h[2], h[3])]];
        [radii addObject:@(h[4])];
    }
    if (count)
        web.wantsLayer = YES;
    CALayer *layer = web.layer;
    NSArray *shape = @[ rects, radii, [NSValue valueWithRect:NSRectFromCGRect(layer.bounds)] ];
    if ([shape isEqualToArray:web.holeShape ?: @[]] || (!count && !layer.mask))
        return;
    web.holeShape = shape;
    web.holes = rects;
    // Nothing animates: a layer appears and goes with GPUI's frame.
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    if (!count || !layer) {
        layer.mask = nil;
    } else {
        // Overlapping, rounded holes: an alpha mask drawn whole, the
        // page's rect filled and each hole cleared.
        CGFloat scale = web.window.backingScaleFactor ?: 2;
        CGSize size = layer.bounds.size;
        size_t w = (size_t)ceil(size.width * scale), h = (size_t)ceil(size.height * scale);
        CGContextRef ctx = CGBitmapContextCreate(NULL, w, h, 8, w, NULL, (CGBitmapInfo)kCGImageAlphaOnly);
        if (!ctx) {
            [CATransaction commit];
            return;
        }
        CGContextScaleCTM(ctx, scale, scale);
        // From the top left, as the holes are.
        CGContextTranslateCTM(ctx, 0, size.height);
        CGContextScaleCTM(ctx, 1, -1);
        CGContextSetRGBFillColor(ctx, 0, 0, 0, 1);
        CGContextFillRect(ctx, CGRectMake(0, 0, size.width, size.height));
        CGContextSetBlendMode(ctx, kCGBlendModeClear);
        for (size_t i = 0; i < count; i++) {
            CGRect r = NSRectToCGRect(rects[i].rectValue);
            CGFloat radius = MIN(radii[i].doubleValue, MIN(r.size.width, r.size.height) / 2);
            CGPathRef path = CGPathCreateWithRoundedRect(r, radius, radius, NULL);
            CGContextAddPath(ctx, path);
            CGContextFillPath(ctx);
            CGPathRelease(path);
        }
        CGImageRef image = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
        CALayer *mask = [CALayer layer];
        mask.frame = layer.bounds;
        mask.contentsScale = scale;
        mask.contents = (__bridge id)image;
        CGImageRelease(image);
        layer.mask = mask;
    }
    [CATransaction commit];
}

// Draws the shadows GPUI's floating layers cast on the page, ten floats
// each: x, y, width and height from its top left, corner radius, blur, and
// red, green, blue and alpha. The mask cuts them away with the page under
// the layers, and at its edges.
void chasm_browser_shadows(ChasmBrowser *web, const float *shadows, size_t count) {
    if (!count && !web.shade)
        return;
    CALayer *layer = web.layer;
    NSArray *shape = @[
        [NSData dataWithBytes:shadows length:count * 10 * sizeof(float)],
        [NSValue valueWithRect:NSRectFromCGRect(layer.bounds)]
    ];
    if ([shape isEqualToArray:web.shadeShape ?: @[]])
        return;
    web.shadeShape = shape;
    [CATransaction begin];
    [CATransaction setDisableActions:YES];
    [web.shade removeFromSuperlayer];
    web.shade = nil;
    if (count && layer) {
        CALayer *shade = [CALayer layer];
        shade.frame = layer.bounds;
        // Over the layers WebKit draws the page in.
        shade.zPosition = 1000;
        // Whether y runs down in the layer, as in the shadows given.
        BOOL down = layer.contentsAreFlipped;
        for (size_t i = 0; i < count; i++) {
            const float *s = shadows + 10 * i;
            CGRect r = CGRectMake(s[0], s[1], s[2], s[3]);
            if (CGRectIsEmpty(r))
                continue;
            if (!down)
                r.origin.y = layer.bounds.size.height - CGRectGetMaxY(r);
            CGFloat radius = MIN(s[4], MIN(r.size.width, r.size.height) / 2);
            CGPathRef path = CGPathCreateWithRoundedRect(r, radius, radius, NULL);
            CGColorRef color = CGColorCreateSRGB(s[6], s[7], s[8], s[9]);
            CALayer *cast = [CALayer layer];
            cast.frame = shade.bounds;
            cast.shadowPath = path;
            cast.shadowColor = color;
            cast.shadowOpacity = 1;
            cast.shadowOffset = CGSizeZero;
            cast.shadowRadius = s[5];
            CGColorRelease(color);
            CGPathRelease(path);
            [shade addSublayer:cast];
        }
        [layer addSublayer:shade];
        web.shade = shade;
    }
    [CATransaction commit];
}

// The committed page's address, copied into buf with its NUL. False when no
// local page is committed or the address doesn't fit.
bool chasm_browser_url(ChasmBrowser *web, char *buf, size_t len) {
    NSURL *url = web.URL;
    const char *text = url.absoluteString.UTF8String;
    if (!text || !local(url) || strlen(text) >= len)
        return false;
    memcpy(buf, text, strlen(text) + 1);
    return true;
}

static char const NO_RULES[] = "Cannot keep the page to the server's ports.";

// Keeps the page to WebKit content rules `json`, in place of any before
// them. What is loaded after this waits for them.
void chasm_browser_guard(ChasmBrowser *web, const char *json) {
    static WKContentRuleListStore *store;
    static NSUInteger made;
    if (!store) {
        NSString *dir = [NSTemporaryDirectory() stringByAppendingPathComponent:@"chasm-rules"];
        [NSFileManager.defaultManager createDirectoryAtPath:dir
                                withIntermediateDirectories:YES
                                                 attributes:nil
                                                      error:nil];
        store = [WKContentRuleListStore storeWithURL:[NSURL fileURLWithPath:dir isDirectory:YES]];
    }
    NSUInteger asked = ++web.rulesAsked;
    web.rulesPending = YES;
    NSString *name = [NSString stringWithFormat:@"rules-%d-%lu", getpid(), (unsigned long)++made];
    [store compileContentRuleListForIdentifier:name
                        encodedContentRuleList:@(json)
                             completionHandler:^(WKContentRuleList *list, __unused NSError *error) {
                               // The list stays, mapped, without its file.
                               [store removeContentRuleListForIdentifier:name
                                                       completionHandler:^(NSError *error) {
                                                         (void)error;
                                                       }];
                               if (asked != web.rulesAsked)
                                   return;
                               web.rulesPending = NO;
                               web.rulesFailed = !list;
                               if (!list)
                                   return web.status(NO_RULES);
                               // The new ones first, so the page is never without.
                               WKUserContentController *content =
                                   web.configuration.userContentController;
                               [content addContentRuleList:list];
                               if (web.rules)
                                   [content removeContentRuleList:web.rules];
                               web.rules = list;
                               void (^held)(void) = web.held;
                               web.held = nil;
                               if (held)
                                   held();
                             }];
}

void chasm_browser_load(ChasmBrowser *web, const char *address) {
    if (web.rulesPending) {
        NSString *later = address ? @(address) : nil;
        __weak ChasmBrowser *weak = web;
        web.held = ^{
          if (weak)
              chasm_browser_load(weak, later.UTF8String);
        };
        return;
    }
    if (web.rulesFailed)
        return web.status(NO_RULES);
    if (!address && !web.pendingAddress) {
        [web reload];
        return;
    }
    NSURL *url = address ? [NSURL URLWithString:@(address)] : web.pendingAddress;
    if (local(url)) {
        web.pendingAddress = url;
        if (!web.store) {
            [web loadRequest:[NSURLRequest requestWithURL:url]];
            return;
        }
        __weak ChasmBrowser *page = web;
        [web.store step:^(dispatch_block_t done) {
          // Unless it closed or went elsewhere meanwhile.
          if ([page.pendingAddress isEqual:url])
              [page loadRequest:[NSURLRequest requestWithURL:url]];
          done();
        }];
    }
}

// Has the page prefer dark or light, whatever the app's appearance, which
// the view would take on. A capture under way fails, as it could hold
// either.
void chasm_browser_set_active(ChasmBrowser *web, bool active) {
    if (@available(macOS 14.0, *)) {
        web.configuration.preferences.inactiveSchedulingPolicy =
            active ? WKInactiveSchedulingPolicyNone : WKInactiveSchedulingPolicyThrottle;
    }
}

void chasm_browser_dark(ChasmBrowser *web, bool dark) {
    web.generation++;
    web.appearance =
        [NSAppearance appearanceNamed:dark ? NSAppearanceNameDarkAqua : NSAppearanceNameAqua];
    web.repaint = web.URL && (web.hidden || !web.superview);
}

// Goes one page back in the page's history, or forward, giving up an
// address still on its way.
void chasm_browser_go(ChasmBrowser *web, bool forward) {
    if (forward ? !web.canGoForward : !web.canGoBack)
        return;
    web.pendingAddress = nil;
    if (forward)
        [web goForward];
    else
        [web goBack];
}

// Answers the page's dialog `id`: NULL cancels it, and text is OK, with
// what a prompt answers.
void chasm_browser_answer(ChasmBrowser *web, uint32_t id, const char *text) {
    [web settle:id text:text ? @(text) : nil urls:nil];
}

// Gives the page's file request `id` these paths, or cancels it with none.
void chasm_browser_choose(ChasmBrowser *web, uint32_t id, const char *const *paths, size_t count) {
    NSMutableArray<NSURL *> *urls = [NSMutableArray arrayWithCapacity:count];
    for (size_t i = 0; i < count; i++)
        [urls addObject:[NSURL fileURLWithPath:@(paths[i])]];
    [web settle:id text:nil urls:urls];
}

static void deliver(NSImage *image, NSString *before, NSString *after, void *token,
                    Receive receive) {
    CGImageRef cg = [image CGImageForProposedRect:NULL context:nil hints:nil];
    if (!cg)
        return receive(token, NULL, 0, 0, NULL, NULL, false);
    size_t w = CGImageGetWidth(cg), h = CGImageGetHeight(cg);
    if (!w || !h || w > 16000000 / h)
        return receive(token, NULL, 0, 0, NULL, NULL, false);
    CGColorSpaceRef space = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
    CGContextRef ctx = CGBitmapContextCreate(
        NULL, w, h, 8, w * 4, space, kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst);
    CGColorSpaceRelease(space);
    if (!ctx)
        return receive(token, NULL, 0, 0, NULL, NULL, false);
    CGContextDrawImage(ctx, CGRectMake(0, 0, w, h), cg);
    receive(token, CGBitmapContextGetData(ctx), w, h, before.UTF8String, after.UTF8String, false);
    CGContextRelease(ctx);
}

// WebKit paints the picture for this, so a page out of view has one too.
void chasm_browser_freeze(ChasmBrowser *web, const char *script, void *token, Receive receive) {
    if (web.loading || web.pendingAddress || !local(web.URL))
        return receive(token, NULL, 0, 0, NULL, NULL,
                       local(web.URL) && (web.loading || web.pendingAddress));
    NSUInteger generation = web.generation;
    NSURL *url = web.URL;
    NSString *read = @(script);
    WKContentWorld *world = WKContentWorld.defaultClientWorld;
    [web evaluateJavaScript:read
                    inFrame:nil
             inContentWorld:world
          completionHandler:^(id before, NSError *error) {
            if (generation != web.generation || ![url isEqual:web.URL])
                return receive(token, NULL, 0, 0, NULL, NULL, true);
            if (error || ![before isKindOfClass:NSString.class])
                return receive(token, NULL, 0, 0, NULL, NULL, false);
            [web takeSnapshotWithConfiguration:nil
                             completionHandler:^(NSImage *image, NSError *error) {
                               if (generation != web.generation || ![url isEqual:web.URL])
                                   return receive(token, NULL, 0, 0, NULL, NULL, true);
                               if (error)
                                   return receive(token, NULL, 0, 0, NULL, NULL, false);
                               [web evaluateJavaScript:read
                                               inFrame:nil
                                        inContentWorld:world
                                     completionHandler:^(id after, NSError *error) {
                                       if (generation != web.generation || ![url isEqual:web.URL])
                                           return receive(token, NULL, 0, 0, NULL, NULL, true);
                                       if (error || ![after isKindOfClass:NSString.class])
                                           return receive(token, NULL, 0, 0, NULL, NULL, false);
                                       deliver(image, before, after, token, receive);
                                     }];
                             }];
          }];
}

// Runs `body` as an async function in the page's world, or else in chasm's
// own, and answers once with its string result or an error. A committed
// local page is required.
void chasm_browser_call(ChasmBrowser *web, const char *body, bool page, void *token, Answer answer) {
    if (!local(web.URL))
        return answer(token, false, "The browser shows no local page.");
    WKContentWorld *world = page ? WKContentWorld.pageWorld : WKContentWorld.defaultClientWorld;
    [web callAsyncJavaScript:@(body)
                   arguments:nil
                     inFrame:nil
              inContentWorld:world
           completionHandler:^(id result, NSError *error) {
             if (error) {
                 NSString *message = error.userInfo[@"WKJavaScriptExceptionMessage"]
                                         ?: error.localizedDescription;
                 return answer(token, false, message.UTF8String ?: "The script failed.");
             }
             if (![result isKindOfClass:NSString.class])
                 return answer(token, false, "The script returned no text.");
             answer(token, true, [(NSString *)result UTF8String] ?: "");
           }];
}
