// The page process behind `browser_engine`: a WebKitGTK view for each of a
// project's pages, in a GtkOffscreenWindow of its own on a private broadway
// display that no one watches. The pages share one store of cookies and site
// data, which only one process can have open. chasm-app hands over a socket
// for each page through the one on fd 3, and talks to the page on it using
// the framing in `browser_engine/protocol.rs`; everything else this process
// spawns gets no copy of those sockets. All GTK work happens on its main
// loop.
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ftw.h>
#include <glib-unix.h>
#include <glib/gstdio.h>
#include <gtk/gtk.h>
#include <math.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#include <webkit2/webkit2.h>

enum { FD = 3 };
// Largest viewport and capture, in pixels, matching WebView.m's bound.
enum { MAX_SIDE = 8192, MAX_PIXELS = 16000000 };
// Live frames go out at most this often.
enum { FRAME_MS = 33 };
// A freeze that hasn't finished by then fails, as when a page script spins.
enum { FREEZE_MS = 5000 };

static const char LOADING[] = "Loading…";
static const char NOT_LOCAL[] = "Only local web pages can open here.";

typedef struct Freeze Freeze;
typedef enum { NO_THEME, LIGHT, DARK } Theme;

// One page. Its view holds it, so it is there in every callback of the
// view's, also in those that WebKit answers after the page closed.
typedef struct {
    // chasm-app's socket, or -1 once the page closes.
    int fd;
    guint source, closing;
    GtkWidget *window;
    WebKitWebView *web;
    GByteArray *inbox;
    gboolean visible, focused, dirty, awaiting_ack, blocked, failed;
    guint frame_timer;
    gint64 last_frame;
    guint generation;
    char *pending;
    // The last local address the view showed. It stands in for an empty
    // document the page sent itself to, which `refused` marks.
    char *last_local;
    gboolean refused;
    // Where the page is on its way to, by its last redirect if it had one,
    // and whether with a form's content.
    char *heading;
    gboolean sending;
    // Whether chasm-app is told of the ports the page calls.
    gboolean watching;
    // The content rules in force, those asked for since, and what was to
    // load meanwhile: its address, empty to retry or reload. A page whose
    // rules WebKit doesn't take loads nothing.
    WebKitUserContentFilter *rules;
    guint rules_asked;
    gboolean rules_pending, rules_failed;
    char *held;
    // Which ways the history was last said to go, or -1.
    int history;
    // The page's size in points, which are its CSS pixels, and in the view's
    // pixels, `zoom` times as many. Broadway has no scale factor, so WebKit's
    // device scale stays 1 and page zoom gives the page its detail: text,
    // shapes and positions draw at the view's pixels, and devicePixelRatio is
    // `zoom`. What reads the device scale doesn't see it: srcset and
    // image-set pick 1x images, resolution media queries see 1, and a border
    // thinner than a CSS pixel rounds up to a whole one.
    struct {
        int width, height;
        int pixel_width, pixel_height;
        double zoom;
    } size;
    guint buttons;
    // Counts the scales `show` gave the page, the ends of its own theme and
    // the web processes it started in: the look it has now, the one WebKit
    // says it has drawn, and the one the window's surface shows. The
    // surface's own size can't tell, as 640x400 points at one pixel each and
    // 320x200 at two have the same pixels.
    guint scale_now, scale_rendered, scale_painted;
    // Whether the web process has had a document of the page's. Until then
    // the view paints GTK's background or WebKit's empty document, neither in
    // the page's colours, and no frame goes out.
    gboolean committed;
    // The freeze still waiting on WebKit, and the one asked for since, which
    // starts once WebKit answers it, as when Annotate is cancelled and tried
    // again, and once GTK has given the page the size it was last shown at. A
    // page whose scripts spin holds the first until it stops spinning, and
    // the next times out meanwhile. A newer request replaces a waiting one,
    // which fails.
    Freeze *freezing, *queued;
    // The page's dialogs and file requests that wait for chasm-app's answer,
    // by the id it was sent with. The page's script waits with them.
    GHashTable *dialogs, *choosers;
    uint32_t last_asked;
    // The page's own theme, whatever the other pages have, how many of the
    // inspectors that gave it one WebKit is still closing, and the view of
    // the one that does now.
    Theme theme;
    guint closings;
    GtkWidget *inspector;
    // The cap passed to the current find-in-page search, for reporting capped totals.
    uint32_t find_max;
    // The search under way is a step to another match.
    gboolean find_stepping;
} Page;

static GPid broadway;
// The open pages.
static GList *pages;
// Marks clipboard data placed by chasm-app so copy checks know when WebKit
// wrote new content to Broadway's clipboard.
static GObject *clipboard_owner;
static char *clipboard_held;

static Page *page_of(gpointer web) {
    return g_object_get_data(G_OBJECT(web), "chasm-page");
}

static void close_page(Page *p);

static gboolean close_later(gpointer data) {
    Page *p = data;
    p->closing = 0;
    close_page(p);
    return G_SOURCE_REMOVE;
}

static void stop_broadway(void);
static void remove_runtime(void);
static void stop_broadway(void);
static void remove_runtime(void);

// Ends this process without returning to GTK, as when chasm-app is gone.
static void quit_now(int code) {
    stop_broadway();
    remove_runtime();
    _exit(code);
}

// --- Writing to chasm-app ---------------------------------------------------

static gboolean put_all(int fd, const void *data, size_t len) {
    const char *at = data;
    while (len) {
        ssize_t n = write(fd, at, len);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            return FALSE;
        at += n;
        len -= (size_t)n;
    }
    return TRUE;
}

// A page chasm-app let go of hears nothing, and closes once its caller is
// done with it.
static void put(Page *p, const void *data, size_t len) {
    if (p->fd < 0 || p->closing || put_all(p->fd, data, len))
        return;
    p->closing = g_idle_add(close_later, p);
}

static void put_u32(Page *p, uint32_t v) {
    uint8_t b[4] = {v, v >> 8, v >> 16, v >> 24};
    put(p, b, 4);
}

static void header(Page *p, char kind, size_t body) {
    put_u32(p, (uint32_t)body + 1);
    put(p, &kind, 1);
}

static void send_text(Page *p, char kind, const char *text) {
    size_t len = text ? strlen(text) : 0;
    header(p, kind, len);
    put(p, text, len);
}

static void status(Page *p, const char *message) {
    uint8_t some = message != NULL;
    size_t len = message ? strlen(message) : 0;
    header(p, 'S', 1 + len);
    put(p, &some, 1);
    put(p, message, len);
}

// Tells chasm-app, for all pages, why there will be none.
static void fatal(const char *message) {
    uint32_t len = (uint32_t)strlen(message) + 1;
    uint8_t start[5] = {len, len >> 8, len >> 16, len >> 24, 'X'};
    if (put_all(FD, start, sizeof start))
        put_all(FD, message, len - 1);
    quit_now(1);
}

// --- The local page rule, as WebView.m and BrowserUrl state it -------------

static gboolean local(const char *text) {
    if (!text)
        return FALSE;
    g_autoptr(GUri) uri = g_uri_parse(text, G_URI_FLAGS_ENCODED, NULL);
    if (!uri)
        return FALSE;
    const char *scheme = g_uri_get_scheme(uri), *host = g_uri_get_host(uri);
    if (g_ascii_strcasecmp(scheme, "http") && g_ascii_strcasecmp(scheme, "https"))
        return FALSE;
    if (g_uri_get_userinfo(uri) || !host || g_uri_get_port(uri) == 0)
        return FALSE;
    if (!g_ascii_strcasecmp(host, "localhost"))
        return TRUE;
    struct in_addr v4;
    struct in6_addr v6;
    if (inet_pton(AF_INET, host, &v4) == 1)
        return (ntohl(v4.s_addr) >> 24) == 127;
    return inet_pton(AF_INET6, host, &v6) == 1 && IN6_IS_ADDR_LOOPBACK(&v6);
}

static gboolean blank(const char *text) {
    return text && (!strcmp(text, "about:blank") || !strcmp(text, "about:srcdoc"));
}

// --- Pixels ----------------------------------------------------------------

// Copies an image surface as tightly packed premultiplied BGRA, the layout
// of little-endian cairo ARGB32. Returns NULL for anything else or too big.
static uint8_t *bgra(cairo_surface_t *surface, int *w, int *h) {
    if (!surface || cairo_surface_get_type(surface) != CAIRO_SURFACE_TYPE_IMAGE)
        return NULL;
    cairo_surface_flush(surface);
    cairo_format_t format = cairo_image_surface_get_format(surface);
    *w = cairo_image_surface_get_width(surface);
    *h = cairo_image_surface_get_height(surface);
    if ((format != CAIRO_FORMAT_ARGB32 && format != CAIRO_FORMAT_RGB24) || *w <= 0 || *h <= 0 ||
        *w > MAX_SIDE || *h > MAX_SIDE || (gint64)*w * *h > MAX_PIXELS)
        return NULL;
    int stride = cairo_image_surface_get_stride(surface);
    const uint8_t *src = cairo_image_surface_get_data(surface);
    if (!src || stride < *w * 4)
        return NULL;
    uint8_t *out = g_malloc((size_t)*w * *h * 4);
    for (int y = 0; y < *h; y++) {
        uint8_t *row = out + (size_t)y * *w * 4;
        memcpy(row, src + (size_t)y * stride, (size_t)*w * 4);
        if (format == CAIRO_FORMAT_RGB24)
            for (int x = 0; x < *w; x++)
                row[x * 4 + 3] = 0xff;
    }
    return out;
}

static void write_le32(uint8_t *dst, uint32_t v) {
    dst[0] = v;
    dst[1] = v >> 8;
    dst[2] = v >> 16;
    dst[3] = v >> 24;
}

static gboolean send_frame(gpointer data) {
    Page *p = data;
    p->frame_timer = 0;
    // A page not yet drawn at the scale last shown sends nothing, so
    // chasm-app keeps the frame it has. `drawn` sends the first that is.
    if (!p->visible || p->awaiting_ack || !p->dirty || p->scale_painted != p->scale_now)
        return G_SOURCE_REMOVE;
    // A surface GTK hasn't yet given the size last shown would be drawn at
    // the wrong size. The page paints once it has, which sends it.
    cairo_surface_t *surface = gtk_offscreen_window_get_surface(GTK_OFFSCREEN_WINDOW(p->window));
    if (!surface || cairo_surface_get_type(surface) != CAIRO_SURFACE_TYPE_IMAGE ||
        cairo_image_surface_get_width(surface) != p->size.pixel_width ||
        cairo_image_surface_get_height(surface) != p->size.pixel_height)
        return G_SOURCE_REMOVE;
    cairo_surface_flush(surface);
    cairo_format_t format = cairo_image_surface_get_format(surface);
    int w = cairo_image_surface_get_width(surface);
    int h = cairo_image_surface_get_height(surface);
    int stride = cairo_image_surface_get_stride(surface);
    const uint8_t *src = cairo_image_surface_get_data(surface);
    g_autofree uint8_t *copied = NULL;
    const uint8_t *pixels = NULL;
    if (format == CAIRO_FORMAT_ARGB32 && src && w > 0 && h > 0 && w <= MAX_SIDE && h <= MAX_SIDE &&
        (gint64)w * h <= MAX_PIXELS && stride == w * 4) {
        pixels = src;
    } else {
        copied = bgra(surface, &w, &h);
        pixels = copied;
    }
    if (!pixels)
        return G_SOURCE_REMOVE;
    p->dirty = FALSE;
    p->awaiting_ack = TRUE;
    p->last_frame = g_get_monotonic_time();
    size_t len = (size_t)w * h * 4;
    uint8_t hdr[21];
    write_le32(hdr, (uint32_t)(17 + len));
    hdr[4] = 'I';
    write_le32(hdr + 5, (uint32_t)p->size.width);
    write_le32(hdr + 9, (uint32_t)p->size.height);
    write_le32(hdr + 13, (uint32_t)w);
    write_le32(hdr + 17, (uint32_t)h);
    put(p, hdr, sizeof hdr);
    put(p, pixels, len);
    return G_SOURCE_REMOVE;
}

static void schedule_frame(Page *p) {
    if (!p->visible || p->awaiting_ack || !p->dirty || p->frame_timer)
        return;
    gint64 wait = FRAME_MS - (g_get_monotonic_time() - p->last_frame) / 1000;
    p->frame_timer = g_timeout_add(wait > 0 ? (guint)wait : 0, send_frame, p);
}

static gboolean damaged(GtkWidget *widget, GdkEvent *event, gpointer data) {
    Page *p = data;
    p->dirty = TRUE;
    schedule_frame(p);
    return FALSE;
}

// --- Drawing at a new scale -------------------------------------------------

// Whether GTK has laid the page out at the size it was last shown at,
// which it does after the show.
static gboolean laid_out(Page *p) {
    GtkAllocation at;
    gtk_widget_get_allocation(GTK_WIDGET(p->web), &at);
    return at.width == p->size.pixel_width && at.height == p->size.pixel_height;
}

// Settles in the second animation frame from now. WebKit starts one only
// once its compositor has taken the frame before, which has whatever
// reached the page before this script did.
static const char TWO_FRAMES[] =
    "await new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done)))";

static void page_rendered(GObject *source, GAsyncResult *result, gpointer data) {
    Page *p = page_of(source);
    g_autoptr(JSCValue) value =
        webkit_web_view_call_async_javascript_function_finish(p->web, result, NULL);
    // A document that went away answers nothing; the next one is asked as it
    // commits.
    if (!value || GPOINTER_TO_UINT(data) != p->scale_now)
        return;
    p->scale_rendered = p->scale_now;
    // WebKit's frame may still wait for GTK to paint it, or be on the
    // surface already with no paint to come.
    gtk_widget_queue_draw(GTK_WIDGET(p->web));
}

static void size_arrived(GObject *source, GAsyncResult *result, gpointer data) {
    Page *p = page_of(source);
    g_autoptr(JSCValue) value =
        webkit_web_view_call_async_javascript_function_finish(p->web, result, NULL);
    if (value && GPOINTER_TO_UINT(data) == p->scale_now)
        webkit_web_view_call_async_javascript_function(p->web, TWO_FRAMES, -1, NULL, "chasm", NULL,
                                                       NULL, page_rendered, data);
}

// Asks the page to say when it has drawn at the scale last shown, if it
// hasn't, once its size is on the way too. WebKit sends the page a size only
// once it has answered the one before, so an empty script goes first,
// answered after that size. A new size alone waits for nothing, so the page
// keeps up as its pane is dragged.
static void await_drawing(Page *p) {
    if (p->committed && p->visible && p->scale_rendered != p->scale_now && laid_out(p))
        webkit_web_view_call_async_javascript_function(p->web, "", -1, NULL, "chasm", NULL, NULL,
                                                       size_arrived, GUINT_TO_POINTER(p->scale_now));
}

// GTK painted the page, with WebKit's newest frame.
static gboolean drawn(GtkWidget *widget, cairo_t *cr, gpointer data) {
    Page *p = data;
    if (p->scale_painted != p->scale_now && p->scale_rendered == p->scale_now) {
        p->scale_painted = p->scale_now;
        p->dirty = TRUE;
        schedule_frame(p);
    }
    return FALSE;
}

// --- Freeze ----------------------------------------------------------------

struct Freeze {
    Page *page;
    uint32_t id;
    guint generation;
    char *url;
    char *script;
    char *before;
    char *after;
    cairo_surface_t *image;
    guint timeout;
    gboolean done;
    gboolean changed;
};

static void finish(Freeze *f, cairo_surface_t *image) {
    Page *p = f->page;
    if (!f->done) {
        int w = 0, h = 0;
        g_autofree uint8_t *pixels = image ? bgra(image, &w, &h) : NULL;
        uint8_t changed = !pixels && f->changed;
        size_t before = pixels && f->before ? strlen(f->before) : 0;
        size_t after = pixels && f->after ? strlen(f->after) : 0;
        size_t len = pixels ? (size_t)w * h * 4 : 0;
        header(p, 'Z', 21 + before + after + len);
        put_u32(p, f->id);
        put_u32(p, pixels ? w : 0);
        put_u32(p, pixels ? h : 0);
        put(p, &changed, 1);
        put_u32(p, before);
        put_u32(p, after);
        put(p, f->before, before);
        put(p, f->after, after);
        put(p, pixels, len);
    }
    f->done = TRUE;
}

static void start_freeze(Freeze *f);

static void freeze_free(Freeze *f) {
    Page *p = f->page;
    if (p->queued == f)
        p->queued = NULL;
    if (p->freezing == f) {
        p->freezing = NULL;
        if (p->queued) {
            Freeze *next = p->queued;
            p->queued = NULL;
            start_freeze(next);
        }
    }
    if (f->timeout)
        g_source_remove(f->timeout);
    if (f->image)
        cairo_surface_destroy(f->image);
    g_free(f->url);
    g_free(f->script);
    g_free(f->before);
    g_free(f->after);
    g_free(f);
}

static gboolean freeze_timeout(gpointer data) {
    Freeze *f = data;
    Page *p = f->page;
    f->timeout = 0;
    finish(f, NULL);
    // WebKit holds no callback of a freeze that never started.
    if (f == p->queued)
        freeze_free(f);
    return G_SOURCE_REMOVE;
}

static char *layout_result(GObject *source, GAsyncResult *result) {
    g_autoptr(GError) error = NULL;
    g_autoptr(JSCValue) value = 
        webkit_web_view_evaluate_javascript_finish(WEBKIT_WEB_VIEW(source), result, &error);
    return value && jsc_value_is_string(value) ? jsc_value_to_string(value) : NULL;
}

static gboolean current(Freeze *f) {
    Page *p = f->page;
    return !f->done && f->generation == p->generation &&
           !g_strcmp0(f->url, webkit_web_view_get_uri(p->web));
}

static void after_layout(GObject *source, GAsyncResult *result, gpointer data);

static void snapshotted(GObject *source, GAsyncResult *result, gpointer data) {
    Page *p = page_of(source);
    Freeze *f = data;
    g_autoptr(GError) error = NULL;
    f->image = webkit_web_view_get_snapshot_finish(p->web, result, &error);
    if (!f->image || !current(f)) {
        f->changed = !f->done && !current(f);
        finish(f, NULL);
        return freeze_free(f);
    }
    webkit_web_view_evaluate_javascript(p->web, f->script, -1, "chasm", NULL, NULL, after_layout, f);
}

static void after_layout(GObject *source, GAsyncResult *result, gpointer data) {
    Freeze *f = data;
    f->after = layout_result(source, result);
    if (!f->after || !current(f)) {
        f->changed = !f->done && !current(f);
        finish(f, NULL);
    } else {
        finish(f, f->image);
    }
    freeze_free(f);
}

static void before_layout(GObject *source, GAsyncResult *result, gpointer data) {
    Page *p = page_of(source);
    Freeze *f = data;
    f->before = layout_result(source, result);
    if (!f->before || !current(f)) {
        f->changed = !f->done && !current(f);
        finish(f, NULL);
        return freeze_free(f);
    }
    webkit_web_view_get_snapshot(p->web, WEBKIT_SNAPSHOT_REGION_VISIBLE, WEBKIT_SNAPSHOT_OPTIONS_NONE,
                                 NULL, snapshotted, f);
}

// Whether the page can be captured now.
static gboolean capturable(Page *p) {
    return p->visible && !webkit_web_view_is_loading(p->web) && !p->pending &&
           local(webkit_web_view_get_uri(p->web));
}

static void start_freeze(Freeze *f) {
    Page *p = f->page;
    // What changed while it waited fails it, as it would have once started.
    if (f->done || f->generation != p->generation || !capturable(p)) {
        f->changed = !f->done && f->generation != p->generation;
        finish(f, NULL);
        return freeze_free(f);
    }
    if (!laid_out(p)) {
        p->queued = f;
        return;
    }
    f->url = g_strdup(webkit_web_view_get_uri(p->web));
    p->freezing = f;
    webkit_web_view_evaluate_javascript(p->web, f->script, -1, "chasm", NULL, NULL, before_layout, f);
}

static void freeze(Page *p, uint32_t id, const char *script, size_t len) {
    Freeze *f = g_new0(Freeze, 1);
    f->page = p;
    f->id = id;
    f->generation = p->generation;
    if (!capturable(p)) {
        f->changed = p->visible && (webkit_web_view_is_loading(p->web) || p->pending);
        finish(f, NULL);
        return freeze_free(f);
    }
    f->script = g_strndup(script, len);
    f->timeout = g_timeout_add(FREEZE_MS, freeze_timeout, f);
    if (p->queued) {
        Freeze *replaced = p->queued;
        finish(replaced, NULL);
        freeze_free(replaced);
    }
    if (p->freezing)
        p->queued = f;
    else
        start_freeze(f);
}

static void allocated(GtkWidget *widget, GdkRectangle *at, gpointer data) {
    Page *p = data;
    await_drawing(p);
    if (!p->freezing && p->queued && laid_out(p)) {
        Freeze *next = p->queued;
        p->queued = NULL;
        start_freeze(next);
    }
}

// --- Scripts chasm-app runs for an agent ------------------------------------

static void answer(Page *p, uint32_t id, gboolean ok, const char *text) {
    size_t len = text ? strlen(text) : 0;
    uint8_t flag = ok != FALSE;
    header(p, 'E', 5 + len);
    put_u32(p, id);
    put(p, &flag, 1);
    put(p, text, len);
}

static void called(GObject *source, GAsyncResult *result, gpointer data) {
    Page *p = page_of(source);
    uint32_t id = GPOINTER_TO_UINT(data);
    g_autoptr(GError) error = NULL;
    g_autoptr(JSCValue) value =
        webkit_web_view_call_async_javascript_function_finish(p->web, result, &error);
    if (!value)
        return answer(p, id, FALSE, error ? error->message : "The script failed.");
    if (!jsc_value_is_string(value))
        return answer(p, id, FALSE, "The script returned no text.");
    g_autofree char *text = jsc_value_to_string(value);
    answer(p, id, TRUE, text);
}

// Runs `body` as an async function in the page's world, or else in chasm's,
// answering once it settles. A committed local page is required.
static void call(Page *p, uint32_t id, gboolean page, const char *body, size_t len) {
    if (!local(webkit_web_view_get_uri(p->web)))
        return answer(p, id, FALSE, "The browser shows no local page.");
    g_autofree char *script = g_strndup(body, len);
    webkit_web_view_call_async_javascript_function(p->web, script, -1, NULL, page ? NULL : "chasm",
                                                   NULL, NULL, called, GUINT_TO_POINTER(id));
}

// Where text is selected, from `selection.js`.
static void selected(WebKitUserContentManager *content, WebKitJavascriptResult *result,
                     gpointer data) {
    JSCValue *value = webkit_javascript_result_get_js_value(result);
    g_autofree char *where = jsc_value_is_string(value) ? jsc_value_to_string(value) : NULL;
    if (where && strlen(where) <= 512)
        send_text(data, 'K', where);
}

// Runs two scripts, a NUL between them, as each of the page's documents
// starts: the first in the page's world, and the second in chasm's. WebKit
// forgets a script world nothing holds, and what chasm keeps in its world
// with it; the second script holds it for as long as the view.
static void add_scripts(Page *p, const char *scripts, size_t len) {
    g_autofree char *in_page = g_strndup(scripts, len);
    size_t first = strlen(in_page) + 1;
    if (first >= len)
        return;
    g_autofree char *own = g_strndup(scripts + first, len - first);
    WebKitUserContentManager *content = webkit_web_view_get_user_content_manager(p->web);
    WebKitUserScript *user =
        webkit_user_script_new(in_page, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
                               WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
    webkit_user_content_manager_add_script(content, user);
    webkit_user_script_unref(user);
    g_signal_connect(content, "script-message-received::chasmSelection", G_CALLBACK(selected), p);
    webkit_user_content_manager_register_script_message_handler_in_world(content, "chasmSelection",
                                                                         "chasm");
    user = webkit_user_script_new_for_world(own, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
                                            WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, "chasm",
                                            NULL, NULL);
    webkit_user_content_manager_add_script(content, user);
    webkit_user_script_unref(user);
}

static void send_call(Page *p, uint16_t port) {
    uint8_t bytes[2] = {port & 0xff, port >> 8};
    header(p, 'C', 2);
    put(p, bytes, 2);
}

// A port from `calls.js`.
static void called_port(WebKitUserContentManager *content, WebKitJavascriptResult *result,
                        gpointer data) {
    JSCValue *value = webkit_javascript_result_get_js_value(result);
    double port = jsc_value_is_number(value) ? jsc_value_to_double(value) : -1;
    if (port >= 1 && port <= UINT16_MAX)
        send_call(data, (uint16_t)port);
}

// Tells of the loopback ports the page calls from now on. `scripts` are the
// page's world's and chasm's, a NUL between them.
static void watch(Page *p, const char *scripts, size_t len) {
    g_autofree char *in_page = g_strndup(scripts, len);
    size_t first = strlen(in_page) + 1;
    if (first >= len)
        return;
    g_autofree char *own = g_strndup(scripts + first, len - first);
    p->watching = TRUE;
    WebKitUserContentManager *content = webkit_web_view_get_user_content_manager(p->web);
    g_signal_connect(content, "script-message-received::chasmCalls", G_CALLBACK(called_port), p);
    webkit_user_content_manager_register_script_message_handler_in_world(content, "chasmCalls",
                                                                         "chasm");
    WebKitUserScript *user = webkit_user_script_new_for_world(
        own, WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES, WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START,
        "chasm", NULL, NULL);
    webkit_user_content_manager_add_script(content, user);
    webkit_user_script_unref(user);
    user = webkit_user_script_new(in_page, WEBKIT_USER_CONTENT_INJECT_ALL_FRAMES,
                                  WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
    webkit_user_content_manager_add_script(content, user);
    webkit_user_script_unref(user);
}

// --- Input -----------------------------------------------------------------

static guint32 now(void) {
    return (guint32)(g_get_monotonic_time() / 1000);
}

static GdkSeat *seat(void) {
    return gdk_display_get_default_seat(gdk_display_get_default());
}

static GdkEvent *event(Page *p, GdkEventType type, GdkDevice *device) {
    GdkEvent *e = gdk_event_new(type);
    e->any.window = g_object_ref(gtk_widget_get_window(GTK_WIDGET(p->web)));
    e->any.send_event = TRUE;
    gdk_event_set_device(e, device);
    gdk_event_set_source_device(e, device);
    return e;
}

static void dispatch(GdkEvent *e) {
    gtk_main_do_event(e);
    gdk_event_free(e);
}

static guint button_mask(guint button) {
    return button == 1 ? GDK_BUTTON1_MASK : button == 2 ? GDK_BUTTON2_MASK : GDK_BUTTON3_MASK;
}

// kind: 0 move, 1 press, 2 release, 3 leave. x and y are points.
static void pointer(Page *p, uint8_t kind, uint8_t button, guint mods, double x, double y) {
    if (button < 1 || button > 3)
        button = 1;
    x *= p->size.zoom;
    y *= p->size.zoom;
    GdkDevice *device = gdk_seat_get_pointer(seat());
    if (kind == 3) {
        GdkEvent *e = event(p, GDK_LEAVE_NOTIFY, device);
        e->crossing.time = now();
        e->crossing.x = e->crossing.x_root = x;
        e->crossing.y = e->crossing.y_root = y;
        e->crossing.mode = GDK_CROSSING_NORMAL;
        e->crossing.detail = GDK_NOTIFY_ANCESTOR;
        e->crossing.state = mods | p->buttons;
        return dispatch(e);
    }
    if (kind == 0) {
        GdkEvent *e = event(p, GDK_MOTION_NOTIFY, device);
        e->motion.time = now();
        e->motion.x = e->motion.x_root = x;
        e->motion.y = e->motion.y_root = y;
        e->motion.state = mods | p->buttons;
        return dispatch(e);
    }
    GdkEvent *e = event(p, kind == 1 ? GDK_BUTTON_PRESS : GDK_BUTTON_RELEASE, device);
    e->button.time = now();
    e->button.x = e->button.x_root = x;
    e->button.y = e->button.y_root = y;
    e->button.button = button;
    e->button.state = mods | p->buttons;
    if (kind == 1)
        p->buttons |= button_mask(button);
    else
        p->buttons &= ~button_mask(button);
    dispatch(e);
}

// GTK looks up a key's shortcuts through this, and leaves out the modifiers
// it says typing the key used up. Broadway's own never sets those, so GTK
// reads what was on its stack, and Shift, Alt and Control count or not by
// chance. A program's own definition comes before the one GDK gives GTK.
// Here, as on broadway, a key's code is its keysym, which no modifier
// changes, so none is used up.
__attribute__((visibility("default"))) gboolean
gdk_keymap_translate_keyboard_state(GdkKeymap *keymap, guint keycode, GdkModifierType state,
                                    gint group, guint *keyval, gint *effective_group, gint *level,
                                    GdkModifierType *consumed) {
    if (keyval)
        *keyval = keycode;
    if (effective_group)
        *effective_group = 0;
    if (level)
        *level = 0;
    if (consumed)
        *consumed = 0;
    return TRUE;
}

static void set_clipboard(const char *text, size_t len);

static gboolean is_copy_key(guint keyval, guint mods) {
    gboolean ctrl = (mods & GDK_CONTROL_MASK) && !(mods & GDK_MOD1_MASK);
    gboolean shift_only = (mods & GDK_SHIFT_MASK) && !(mods & (GDK_CONTROL_MASK | GDK_MOD1_MASK));
    return (ctrl && (keyval == GDK_KEY_c || keyval == GDK_KEY_C || keyval == GDK_KEY_x ||
                     keyval == GDK_KEY_X || keyval == GDK_KEY_Insert)) ||
           (shift_only && (keyval == GDK_KEY_Delete || keyval == GDK_KEY_KP_Delete));
}

static void clipboard_text(GtkClipboard *clipboard, const gchar *text, gpointer data) {
    g_autoptr(WebKitWebView) web = data;
    Page *p = page_of(web);
    if (!text || !*text || gtk_clipboard_get_owner(clipboard) == clipboard_owner)
        return;
    if (p->fd >= 0)
        send_text(p, 'Y', text);
    set_clipboard(text, strlen(text));
}

static void after_copy_key(GObject *source, GAsyncResult *result, gpointer unused) {
    Page *p = page_of(source);
    g_autoptr(JSCValue) value =
        webkit_web_view_call_async_javascript_function_finish(p->web, result, NULL);
    if (!value || p->fd < 0)
        return;
    GtkClipboard *clipboard = gtk_clipboard_get(GDK_SELECTION_CLIPBOARD);
    if (gtk_clipboard_get_owner(clipboard) != clipboard_owner)
        gtk_clipboard_request_text(clipboard, clipboard_text, g_object_ref(p->web));
}

static void key(Page *p, gboolean pressed, guint keyval, guint mods) {
    GdkEvent *e = event(p, pressed ? GDK_KEY_PRESS : GDK_KEY_RELEASE, gdk_seat_get_keyboard(seat()));
    // chasm-app names a letter pressed with Control in lower case, but
    // shortcuts with Shift are bound to the capital a keyboard gives. Not U:
    // it has GTK take a character's code until a Shift or Control key is let
    // go, and those never come here, so it would keep every key after it.
    if ((mods & GDK_SHIFT_MASK) && (mods & GDK_CONTROL_MASK) && keyval != GDK_KEY_u)
        keyval = gdk_keyval_to_upper(keyval);
    // Key codes have 16 bits. A character's longer keysym keeps clear of the
    // codes of letters and named keys: cut short, U+FF08 is Backspace.
    e->key.hardware_keycode = keyval > 0xffff ? 0x8000 | (keyval & 0x3fff) : keyval;
    // WebKit types U+007F for Delete when it runs no command, as for Cut with
    // nothing selected. The keypad's Delete does the same and types nothing.
    e->key.keyval = keyval == GDK_KEY_Delete ? GDK_KEY_KP_Delete : keyval;
    e->key.time = now();
    e->key.state = mods;
    dispatch(e);
    // GTK 3's text view bindings cover copy, cut, paste and select-all, not
    // undo or redo, so WebKitGTK needs those editing commands explicitly.
    if (pressed && (mods & GDK_CONTROL_MASK) && !(mods & GDK_MOD1_MASK)) {
        if (!(mods & GDK_SHIFT_MASK) && keyval == GDK_KEY_z)
            webkit_web_view_execute_editing_command(p->web, WEBKIT_EDITING_COMMAND_UNDO);
        else if (((mods & GDK_SHIFT_MASK) && keyval == GDK_KEY_Z) ||
                 (!(mods & GDK_SHIFT_MASK) && keyval == GDK_KEY_y))
            webkit_web_view_execute_editing_command(p->web, WEBKIT_EDITING_COMMAND_REDO);
    }
    // Broadway doesn't emit clipboard owner-change events, so after a copy or
    // cut key round-trip through the web process to read what WebKit copied.
    if (pressed && is_copy_key(keyval, mods))
        webkit_web_view_call_async_javascript_function(p->web, "", -1, NULL, "chasm", NULL, NULL,
                                                       after_copy_key, NULL);
}

// WebKitGTK scrolls a mouse wheel's smooth delta by this many pixels per
// unit along a view side this long (WebCore's Scrollbar::pixelsPerLineStep).
static double line_step(int side) {
    return (int)pow(side, 2. / 3.);
}

// All are points, as CSS pixels. Smooth scrolling is off, so the page
// moves by exactly dx and dy: WebKit scrolls the view's pixels, which page
// zoom makes `zoom` to a CSS pixel.
static void scroll(Page *p, guint mods, double x, double y, double dx, double dy) {
    GdkEvent *e = event(p, GDK_SCROLL, gdk_seat_get_pointer(seat()));
    e->scroll.time = now();
    e->scroll.x = e->scroll.x_root = x * p->size.zoom;
    e->scroll.y = e->scroll.y_root = y * p->size.zoom;
    e->scroll.direction = GDK_SCROLL_SMOOTH;
    e->scroll.delta_x = dx * p->size.zoom / line_step(p->size.pixel_width);
    e->scroll.delta_y = dy * p->size.zoom / line_step(p->size.pixel_height);
    // Shift would swap the axes, which chasm-app has already chosen.
    e->scroll.state = (mods & ~GDK_SHIFT_MASK) | p->buttons;
    dispatch(e);
}

static void focus(Page *p, gboolean in) {
    GdkEvent *e = gdk_event_new(GDK_FOCUS_CHANGE);
    e->focus_change.window = g_object_ref(gtk_widget_get_window(p->window));
    e->focus_change.send_event = TRUE;
    e->focus_change.in = in;
    gdk_event_set_device(e, gdk_seat_get_keyboard(seat()));
    if (in)
        gtk_widget_grab_focus(GTK_WIDGET(p->web));
    dispatch(e);
}

// --- Visibility and size ---------------------------------------------------

static void release_buttons(Page *p) {
    for (guint b = 1; b <= 3; b++)
        if (p->buttons & button_mask(b))
            pointer(p, 2, b, 0, -1, -1);
}

// Lays the page out at w by h points, drawn `scale` pixels to the point,
// or as near to that as MAX_SIDE and MAX_PIXELS allow. Showing again at
// the same size and scale changes nothing, so a pane may call it on every
// paint.
static void show(Page *p, int w, int h, double scale) {
    w = CLAMP(w, 1, MAX_SIDE);
    h = MIN(CLAMP(h, 1, MAX_SIDE), MAX_PIXELS / w);
    // One zoom for both sides keeps the page's shape. A point never gets
    // less than a pixel.
    double zoom = isfinite(scale) && scale > 1 ? scale : 1;
    zoom = fmin(zoom, fmin((double)MAX_SIDE / w, (double)MAX_SIDE / h));
    zoom = fmax(1, fmin(zoom, sqrt((double)MAX_PIXELS / ((double)w * h))));
    int pw = (int)lround(w * zoom), ph = (int)lround(h * zoom);
    if ((gint64)pw * ph > MAX_PIXELS) {
        pw = (int)(w * zoom);
        ph = (int)(h * zoom);
    }
    gboolean changed = FALSE;
    if (w != p->size.width || h != p->size.height || zoom != p->size.zoom) {
        p->generation++;
        if (zoom != p->size.zoom)
            p->scale_now++;
        p->size.width = w;
        p->size.height = h;
        p->size.pixel_width = pw;
        p->size.pixel_height = ph;
        p->size.zoom = zoom;
        webkit_web_view_set_zoom_level(p->web, zoom);
        gtk_widget_set_size_request(GTK_WIDGET(p->web), pw, ph);
        gtk_window_resize(GTK_WINDOW(p->window), pw, ph);
        p->dirty = changed = TRUE;
    }
    if (!p->visible) {
        p->visible = TRUE;
        gtk_widget_show(p->window);
        if (p->focused)
            focus(p, TRUE);
        p->dirty = TRUE;
        changed = TRUE;
    }
    if (changed)
        await_drawing(p);
    schedule_frame(p);
}

static void hide(Page *p) {
    p->focused = FALSE;
    if (!p->visible)
        return;
    p->generation++;
    release_buttons(p);
    focus(p, FALSE);
    p->visible = FALSE;
    gtk_widget_hide(p->window);
    if (p->frame_timer)
        g_source_remove(p->frame_timer);
    p->frame_timer = 0;
    // chasm-app drops an unread frame on hiding, so showing again sends one.
    p->awaiting_ack = FALSE;
}

// --- What the page may reach -------------------------------------------------

static const char NO_RULES[] = "Cannot keep the page to the server's ports.";
static WebKitUserContentFilterStore *rule_store;

static void load(Page *p, const char *address, size_t len);

// Rules being compiled for a page, whose view they hold.
typedef struct {
    Page *page;
    WebKitWebView *web;
    guint asked;
    char *name;
} Ruling;

static void ruled(GObject *source, GAsyncResult *result, gpointer data) {
    Ruling *ruling = data;
    Page *p = ruling->page;
    g_autoptr(WebKitWebView) web = ruling->web;
    guint asked = ruling->asked;
    g_autofree char *name = ruling->name;
    g_free(ruling);
    g_autoptr(GError) error = NULL;
    WebKitUserContentFilter *made =
        webkit_user_content_filter_store_save_finish(rule_store, result, &error);
    webkit_user_content_filter_store_remove(rule_store, name, NULL, NULL, NULL);
    if (asked != p->rules_asked || p->fd < 0) {
        g_clear_pointer(&made, webkit_user_content_filter_unref);
        return;
    }
    p->rules_pending = FALSE;
    p->rules_failed = !made;
    if (!made) {
        status(p, NO_RULES);
        return;
    }
    // The new ones first, so the page is never without.
    WebKitUserContentManager *content = webkit_web_view_get_user_content_manager(web);
    webkit_user_content_manager_add_filter(content, made);
    if (p->rules) {
        webkit_user_content_manager_remove_filter(content, p->rules);
        webkit_user_content_filter_unref(p->rules);
    }
    p->rules = made;
    g_autofree char *address = g_steal_pointer(&p->held);
    if (address)
        load(p, address, strlen(address));
}

static void guard(Page *p, const char *json, size_t len) {
    static guint names;
    if (!rule_store) {
        g_autofree char *dir = g_build_filename(g_get_tmp_dir(), "rules", NULL);
        rule_store = webkit_user_content_filter_store_new(dir);
    }
    p->rules_pending = TRUE;
    Ruling *ruling = g_new0(Ruling, 1);
    ruling->page = p;
    ruling->web = g_object_ref(p->web);
    ruling->asked = ++p->rules_asked;
    ruling->name = g_strdup_printf("rules-%u", ++names);
    g_autoptr(GBytes) source = g_bytes_new(json, len);
    webkit_user_content_filter_store_save(rule_store, ruling->name, source, NULL, ruled, ruling);
}

// --- Navigation ------------------------------------------------------------

static void load(Page *p, const char *address, size_t len) {
    if (p->rules_pending) {
        g_free(p->held);
        p->held = g_strndup(address, len);
        return;
    }
    if (p->rules_failed) {
        status(p, NO_RULES);
        return;
    }
    if (!len && !p->pending) {
        if (!local(webkit_web_view_get_uri(p->web)) && p->last_local)
            webkit_web_view_load_uri(p->web, p->last_local);
        else
            webkit_web_view_reload(p->web);
        return;
    }
    g_autofree char *url = len ? g_strndup(address, len) : g_strdup(p->pending);
    if (!local(url))
        return;
    g_free(p->pending);
    p->pending = g_strdup(url);
    webkit_web_view_load_uri(p->web, url);
}

// Goes one page back in the history, or forward, giving up an address
// still on its way.
static void go(Page *p, gboolean forward) {
    if (forward ? !webkit_web_view_can_go_forward(p->web) : !webkit_web_view_can_go_back(p->web))
        return;
    g_clear_pointer(&p->pending, g_free);
    if (forward)
        webkit_web_view_go_forward(p->web);
    else
        webkit_web_view_go_back(p->web);
}

// Has the pages prefer dark or light, which WebKit takes from GTK's setting.
// Captures under way fail, as they could hold either.
static void set_dark(gboolean dark) {
    gboolean was;
    GtkSettings *settings = gtk_settings_get_default();
    g_object_get(settings, "gtk-application-prefer-dark-theme", &was, NULL);
    if (was == dark)
        return;
    for (GList *at = pages; at; at = at->next)
        ((Page *)at->data)->generation++;
    g_object_set(settings, "gtk-application-prefer-dark-theme", dark, NULL);
}

// --- A theme of one page's own ----------------------------------------------

// GTK's setting is every page's. WebKit lets only its inspector give one page
// another, for as long as it is open: also through reloads and to other
// sites, from a new document's start. So a page with a theme has its
// inspector open, with no window and `FRONTEND` in place of the inspector's
// own page. That runs in a process that never loads anything of the page's.
static const char INSPECTOR[] = "/org/webkit/inspector/UserInterface/Main.html";
static const char FRONTEND[] =
    "<!doctype html><script>\n"
    "const theme = \"%s\";\n"
    "let id = 0;\n"
    "const send = (method, params) => InspectorFrontendHost.sendMessageToBackend("
    "JSON.stringify({ id: ++id, method, params }));\n"
    // Each document's process is a target, there before it takes over the page.
    "const heard = (message) => {\n"
    "    if (typeof message === 'string') message = JSON.parse(message);\n"
    "    const target = message.params?.targetInfo;\n"
    "    if (message.method !== 'Target.targetCreated' || target.type !== 'page') return;\n"
    "    const targetId = target.targetId;\n"
    "    const params = { name: 'PrefersColorScheme', value: theme };\n"
    "    send('Target.sendMessageToTarget', { targetId, message: JSON.stringify("
    "{ id: ++id, method: 'Page.overrideUserPreference', params }) });\n"
    "    if (target.isPaused) send('Target.resume', { targetId });\n"
    "};\n"
    "window.InspectorFrontendAPI = { dispatch() {}, dispatchMessage: heard, "
    "dispatchMessageAsync: heard };\n"
    "send('Target.setPauseOnStart', { pauseOnStart: true });\n"
    "InspectorFrontendHost.loaded();\n"
    "</script>\n";
// The file has one theme at a time, so one inspector opens at a time: this
// page's, before those that wait.
static Page *opening;
static guint opening_timeout;
static GQueue unopened = G_QUEUE_INIT;

static char *frontend_file(void) {
    return g_build_filename(g_getenv("XDG_RUNTIME_DIR"), "inspector.html", NULL);
}

// Has the web processes, which take this process's environment, read
// `FRONTEND` for the inspector's page. GTK has read its own by now.
static void replace_inspector(void) {
    g_autofree char *file = frontend_file();
    g_autofree char *overlay = g_strdup_printf("%s=%s", INSPECTOR, file);
    g_setenv("G_RESOURCE_OVERLAYS", overlay, TRUE);
}

static void open_next(void);

static gboolean opening_failed(gpointer unused) {
    opening_timeout = 0;
    opening = NULL;
    open_next();
    return G_SOURCE_REMOVE;
}

// The inspector of `p` has read its page, or never will.
static void opened(Page *p) {
    g_queue_remove(&unopened, p);
    if (opening != p)
        return;
    opening = NULL;
    g_clear_handle_id(&opening_timeout, g_source_remove);
    open_next();
}

static void open_next(void) {
    while (!opening && !g_queue_is_empty(&unopened)) {
        Page *p = g_queue_pop_head(&unopened);
        g_autofree char *file = frontend_file();
        g_autofree char *page = g_strdup_printf(FRONTEND, p->theme == DARK ? "Dark" : "Light");
        if (!g_file_set_contents(file, page, -1, NULL))
            continue;
        opening = p;
        opening_timeout = g_timeout_add(5000, opening_failed, NULL);
        webkit_settings_set_enable_developer_extras(webkit_web_view_get_settings(p->web), TRUE);
        webkit_web_inspector_show(webkit_web_view_get_inspector(p->web));
    }
}

// `FRONTEND` has run to its end, and WebKit would show its view beside the
// page or in a window. Nothing else holds the view, and the inspector closes
// with it.
static gboolean inspector_ready(WebKitWebInspector *inspector, gpointer data) {
    Page *p = data;
    if (!p->inspector)
        p->inspector = g_object_ref_sink(GTK_WIDGET(webkit_web_inspector_get_web_view(inspector)));
    opened(p);
    return TRUE;
}

static void drop_inspector(Page *p) {
    p->theme = NO_THEME;
    webkit_settings_set_enable_developer_extras(webkit_web_view_get_settings(p->web), FALSE);
    GtkWidget *view = g_steal_pointer(&p->inspector);
    if (view) {
        gtk_widget_destroy(view);
        g_object_unref(view);
    }
    opened(p);
}

// The inspector's process stopped, and the theme with it. One that
// `close_inspector` closed says so too, at once or later.
static void inspector_closed(WebKitWebInspector *inspector, gpointer data) {
    Page *p = data;
    if (!p->closings)
        drop_inspector(p);
}

static void open_inspector(Page *p) {
    g_queue_push_tail(&unopened, p);
    open_next();
}

static void closing_done(GObject *source, GAsyncResult *result, gpointer unused) {
    Page *p = page_of(source);
    g_autoptr(JSCValue) value =
        webkit_web_view_call_async_javascript_function_finish(p->web, result, NULL);
    if (!--p->closings && p->theme != NO_THEME && p->fd >= 0)
        open_inspector(p);
}

// The page's process confirms the close later, which would close an inspector
// opened meanwhile. A script's answer comes after that.
static void close_inspector(Page *p) {
    if (p->theme == NO_THEME)
        return;
    p->closings++;
    webkit_web_inspector_close(webkit_web_view_get_inspector(p->web));
    drop_inspector(p);
    webkit_web_view_call_async_javascript_function(p->web, "", -1, NULL, "chasm", NULL, NULL,
                                                   closing_done, NULL);
}

// Gives the page a theme of its own, or none. Captures under way fail, as
// they could hold either. chasm-app hears when no frame it gets from then on
// has the theme that ended.
static void set_theme(Page *p, Theme theme) {
    if (theme != p->theme) {
        p->generation++;
        close_inspector(p);
        if (theme != NO_THEME) {
            p->theme = theme;
            if (!p->closings)
                open_inspector(p);
        }
    }
    if (theme == NO_THEME) {
        p->scale_now++;
        p->dirty = TRUE;
        p->awaiting_ack = FALSE;
        await_drawing(p);
        header(p, 'T', 0);
    }
}

// Says whether the history has a page before this one and after, when
// that changed.
static void history_changed(WebKitBackForwardList *list, WebKitBackForwardListItem *added,
                            gpointer removed, gpointer data) {
    Page *p = data;
    uint8_t flags[2] = {webkit_web_view_can_go_back(p->web), webkit_web_view_can_go_forward(p->web)};
    if (p->history == (flags[0] | flags[1] << 1))
        return;
    p->history = flags[0] | flags[1] << 1;
    header(p, 'N', 2);
    put(p, flags, 2);
}

static void send_url(Page *p) {
    const char *uri = webkit_web_view_get_uri(p->web);
    if (local(uri)) {
        g_free(p->last_local);
        p->last_local = g_strdup(uri);
    }
    send_text(p, 'U', p->last_local);
}

static void uri_changed(GObject *object, GParamSpec *spec, gpointer data) {
    Page *p = data;
    send_url(p);
}

static void load_changed(WebKitWebView *view, WebKitLoadEvent event, gpointer data) {
    Page *p = data;
    const char *uri = webkit_web_view_get_uri(p->web);
    if (event == WEBKIT_LOAD_COMMITTED) {
        p->committed = TRUE;
        await_drawing(p);
        if (p->watching)
            send_call(p, 0);
    }
    if (event == WEBKIT_LOAD_STARTED) {
        p->generation++;
        p->blocked = p->failed = p->refused = FALSE;
        status(p, LOADING);
    } else if (event == WEBKIT_LOAD_COMMITTED && !local(uri)) {
        // Navigation policy lets every frame open an empty document, but
        // this signal is the page's own, which must stay local. WebKitGTK
        // says which frame navigated only now, so the empty page stays
        // until a reload goes back to the last local one.
        p->refused = TRUE;
        status(p, NOT_LOCAL);
    } else if (event == WEBKIT_LOAD_FINISHED && !p->failed && !p->refused) {
        g_clear_pointer(&p->pending, g_free);
        status(p, NULL);
    }
}

static gboolean load_failed(WebKitWebView *view, WebKitLoadEvent event, char *uri, GError *error,
                            gpointer data) {
    Page *p = data;
    p->generation++;
    p->failed = TRUE;
    // WebKit has no name for the error of a load its content rules stopped.
    if (p->rules && error->domain == WEBKIT_POLICY_ERROR && error->code == 104) {
        g_clear_pointer(&p->pending, g_free);
        const char *to = p->heading ? p->heading : uri;
        uint8_t with = p->sending != FALSE;
        header(p, 'M', 1 + strlen(to));
        put(p, &with, 1);
        put(p, to, strlen(to));
        return TRUE;
    }
    gboolean ours = error->domain == WEBKIT_POLICY_ERROR ||
                    g_error_matches(error, WEBKIT_NETWORK_ERROR, WEBKIT_NETWORK_ERROR_CANCELLED);
    if (!p->blocked && !ours)
        status(p, "Cannot load this page. Check the server and try again.");
    return TRUE;
}

static void terminated(WebKitWebView *view, WebKitWebProcessTerminationReason reason,
                       gpointer data) {
    Page *p = data;
    p->generation++;
    // The next process starts with an empty document.
    p->committed = FALSE;
    p->scale_now++;
    // The theme went with the process. chasm-app gives it again.
    close_inspector(p);
    status(p, "Page stopped. Reload to try again.");
}

static gboolean decide(WebKitWebView *view, WebKitPolicyDecision *decision,
                       WebKitPolicyDecisionType type, gpointer data) {
    Page *p = data;
    if (type == WEBKIT_POLICY_DECISION_TYPE_NAVIGATION_ACTION) {
        // WebKitGTK doesn't say which frame navigates, so every frame may
        // also go to an empty document; load_changed refuses the page's own.
        WebKitNavigationAction *action = webkit_navigation_policy_decision_get_navigation_action(
            WEBKIT_NAVIGATION_POLICY_DECISION(decision));
        const char *uri = webkit_uri_request_get_uri(webkit_navigation_action_get_request(action));
        if (local(uri) || blank(uri)) {
            // Any frame's, but only the page's own load fails as one.
            if (local(uri)) {
                WebKitURIRequest *request = webkit_navigation_action_get_request(action);
                const char *method = webkit_uri_request_get_http_method(request);
                g_free(p->heading);
                p->heading = g_strdup(uri);
                p->sending = method && strcmp(method, "GET") != 0;
            }
            webkit_policy_decision_use(decision);
        } else {
            webkit_policy_decision_ignore(decision);
            status(p, NOT_LOCAL);
        }
    } else if (type == WEBKIT_POLICY_DECISION_TYPE_RESPONSE) {
        WebKitResponsePolicyDecision *response = WEBKIT_RESPONSE_POLICY_DECISION(decision);
        gboolean main = webkit_response_policy_decision_is_main_frame_main_resource(response);
        const char *uri =
            webkit_uri_response_get_uri(webkit_response_policy_decision_get_response(response));
        if (webkit_response_policy_decision_is_mime_type_supported(response) &&
            (local(uri) || (!main && blank(uri)))) {
            webkit_policy_decision_use(decision);
        } else {
            webkit_policy_decision_ignore(decision);
            if (main) {
                p->blocked = TRUE;
                status(p, "Cannot open this response.");
            }
        }
    } else if (type == WEBKIT_POLICY_DECISION_TYPE_NEW_WINDOW_ACTION) {
        // On to "create", which hands the address to chasm-app.
        webkit_policy_decision_use(decision);
    } else {
        webkit_policy_decision_ignore(decision);
    }
    return TRUE;
}

// --- Native UI the page must not reach ---------------------------------------

// No window opens: chasm-app shows the address here or in the system
// browser.
static GtkWidget *no_window(WebKitWebView *view, WebKitNavigationAction *action, gpointer data) {
    Page *p = data;
    const char *uri = webkit_uri_request_get_uri(webkit_navigation_action_get_request(action));
    if (uri && *uri)
        send_text(p, 'O', uri);
    return NULL;
}

static gboolean deny_permission(WebKitWebView *view, WebKitPermissionRequest *request,
                                gpointer unused) {
    webkit_permission_request_deny(request);
    return TRUE;
}

static gboolean cancel_authentication(WebKitWebView *view, WebKitAuthenticationRequest *request,
                                      gpointer unused) {
    webkit_authentication_request_cancel(request);
    return TRUE;
}

static gboolean close_option_menu(WebKitWebView *view, WebKitOptionMenu *menu, GdkEvent *event,
                                  GdkRectangle *rect, gpointer unused) {
    webkit_option_menu_close(menu);
    return TRUE;
}

static void cancel_download(WebKitWebContext *context, WebKitDownload *download, gpointer unused) {
    webkit_download_cancel(download);
}

// --- What the page asks chasm-app ------------------------------------------

// Alerts, confirms and prompts go to chasm-app, which shows them or
// answers for an agent. Leaving a page always goes ahead, as in WebView.m.
static gboolean ask(WebKitWebView *view, WebKitScriptDialog *dialog, gpointer data) {
    Page *p = data;
    WebKitScriptDialogType type = webkit_script_dialog_get_dialog_type(dialog);
    if (type == WEBKIT_SCRIPT_DIALOG_BEFORE_UNLOAD_CONFIRM) {
        webkit_script_dialog_confirm_set_confirmed(dialog, TRUE);
        return TRUE;
    }
    uint8_t kind = type == WEBKIT_SCRIPT_DIALOG_ALERT     ? 0
                   : type == WEBKIT_SCRIPT_DIALOG_CONFIRM ? 1
                                                          : 2;
    const char *message = webkit_script_dialog_get_message(dialog);
    const char *initial = kind == 2 ? webkit_script_dialog_prompt_get_default_text(dialog) : NULL;
    message = message ? message : "";
    initial = initial ? initial : "";
    uint32_t id = ++p->last_asked;
    g_hash_table_insert(p->dialogs, GUINT_TO_POINTER(id), webkit_script_dialog_ref(dialog));
    size_t m = strlen(message), d = strlen(initial);
    header(p, 'D', 4 + 1 + 4 + m + d);
    put_u32(p, id);
    put(p, &kind, 1);
    put_u32(p, (uint32_t)m);
    put(p, message, m);
    put(p, initial, d);
    return TRUE;
}

// Closes dialog `id`: OK with `text` for a prompt, or cancelled.
static void answer_dialog(Page *p, uint32_t id, gboolean ok, const char *text, size_t len) {
    WebKitScriptDialog *dialog = NULL;
    if (!g_hash_table_steal_extended(p->dialogs, GUINT_TO_POINTER(id), NULL, (gpointer *)&dialog))
        return;
    switch (webkit_script_dialog_get_dialog_type(dialog)) {
    case WEBKIT_SCRIPT_DIALOG_CONFIRM:
        webkit_script_dialog_confirm_set_confirmed(dialog, ok);
        break;
    case WEBKIT_SCRIPT_DIALOG_PROMPT:
        if (ok) {
            g_autofree char *answer = g_strndup(text, len);
            webkit_script_dialog_prompt_set_text(dialog, answer);
        }
        break;
    default:
        break;
    }
    webkit_script_dialog_close(dialog);
    webkit_script_dialog_unref(dialog);
}

static gboolean choose_files(WebKitWebView *view, WebKitFileChooserRequest *request,
                             gpointer data) {
    Page *p = data;
    uint32_t id = ++p->last_asked;
    g_hash_table_insert(p->choosers, GUINT_TO_POINTER(id), g_object_ref(request));
    uint8_t multiple = webkit_file_chooser_request_get_select_multiple(request);
    header(p, 'J', 5);
    put_u32(p, id);
    put(p, &multiple, 1);
    return TRUE;
}

// Gives request `id` the NUL-ended paths in `paths`, or cancels it with none.
static void chosen(Page *p, uint32_t id, const char *paths, size_t len) {
    WebKitFileChooserRequest *request = NULL;
    if (!g_hash_table_steal_extended(p->choosers, GUINT_TO_POINTER(id), NULL, (gpointer *)&request))
        return;
    g_autoptr(GPtrArray) files = g_ptr_array_new_with_free_func(g_free);
    for (const char *p = paths, *end = paths + len; p < end;) {
        const char *nul = memchr(p, 0, (size_t)(end - p));
        if (!nul)
            break;
        if (nul > p)
            g_ptr_array_add(files, g_strndup(p, (size_t)(nul - p)));
        p = nul + 1;
    }
    gboolean multiple = webkit_file_chooser_request_get_select_multiple(request);
    if (!files->len || (files->len > 1 && !multiple)) {
        webkit_file_chooser_request_cancel(request);
    } else {
        g_ptr_array_add(files, NULL);
        webkit_file_chooser_request_select_files(request, (const char *const *)files->pdata);
    }
    g_object_unref(request);
}

// --- Clipboard --------------------------------------------------------------

static void clipboard_provide(GtkClipboard *clipboard, GtkSelectionData *selection, guint info,
                              gpointer owner) {
    if (clipboard_held)
        gtk_selection_data_set_text(selection, clipboard_held, -1);
}

static void clipboard_cleared(GtkClipboard *clipboard, gpointer owner) {
    g_clear_pointer(&clipboard_held, g_free);
}

static void set_clipboard(const char *text, size_t len) {
    GtkClipboard *clipboard = gtk_clipboard_get(GDK_SELECTION_CLIPBOARD);
    g_clear_pointer(&clipboard_held, g_free);
    if (!len) {
        gtk_clipboard_clear(clipboard);
        return;
    }
    clipboard_held = g_strndup(text, len);
    GtkTargetList *list = gtk_target_list_new(NULL, 0);
    gtk_target_list_add_text_targets(list, 0);
    gint count = 0;
    GtkTargetEntry *targets = gtk_target_table_new_from_list(list, &count);
    gtk_clipboard_set_with_owner(clipboard, targets, (guint)count, clipboard_provide,
                                 clipboard_cleared, clipboard_owner);
    gtk_target_table_free(targets, count);
    gtk_target_list_unref(list);
}

// --- Find in page -------------------------------------------------------------

static const guint32 FIND_OPTIONS =
    WEBKIT_FIND_OPTIONS_CASE_INSENSITIVE | WEBKIT_FIND_OPTIONS_WRAP_AROUND;

static void send_found(Page *p, gboolean matched, gboolean capped, uint32_t total) {
    uint8_t flags[2] = {matched ? 1 : 0, capped ? 1 : 0};
    header(p, '?', 6);
    put(p, flags, 2);
    put_u32(p, total);
}

static void counted_matches(WebKitFindController *fc, guint match_count, gpointer data) {
    (void)fc;
    Page *p = data;
    gboolean capped = match_count == G_MAXUINT;
    uint32_t total = capped ? p->find_max : (uint32_t)match_count;
    send_found(p, match_count > 0, capped, total);
}

static void found_text(WebKitFindController *fc, guint match_count, gpointer data) {
    Page *p = data;
    if (p->find_stepping) {
        // WebKitGTK before 2.54 says 1 for a step, however many there are.
        g_autofree char *query = g_strdup(webkit_find_controller_get_search_text(fc));
        webkit_find_controller_count_matches(fc, query, FIND_OPTIONS, p->find_max);
    } else {
        counted_matches(fc, match_count, p);
    }
    p->dirty = TRUE;
    schedule_frame(p);
}

static void failed_to_find_text(WebKitFindController *fc, gpointer data) {
    (void)fc;
    Page *p = data;
    send_found(p, FALSE, FALSE, 0);
    p->dirty = TRUE;
    schedule_frame(p);
}

static void find_search(Page *p, uint32_t max_count, const char *text, size_t len) {
    if (!len)
        return;
    p->find_max = max_count;
    g_autofree char *query = g_strndup(text, len);
    WebKitFindController *fc = webkit_web_view_get_find_controller(p->web);
    // Reset any prior find session so incremental typing stays on the first
    // match rather than advancing past it.
    webkit_find_controller_search_finish(fc);
    p->find_stepping = FALSE;
    webkit_find_controller_search(fc, query, FIND_OPTIONS, max_count);
}

static void find_step(Page *p, gboolean forward) {
    WebKitFindController *fc = webkit_web_view_get_find_controller(p->web);
    p->find_stepping = TRUE;
    if (forward)
        webkit_find_controller_search_next(fc);
    else
        webkit_find_controller_search_previous(fc);
}

static void find_clear(Page *p) {
    WebKitFindController *fc = webkit_web_view_get_find_controller(p->web);
    webkit_find_controller_search_finish(fc);
    p->dirty = TRUE;
    schedule_frame(p);
}

// --- Commands from chasm-app --------------------------------------------------

static uint32_t u32(const uint8_t *p) {
    return p[0] | p[1] << 8 | p[2] << 16 | (uint32_t)p[3] << 24;
}

static double f64(const uint8_t *p) {
    uint64_t bits = 0;
    for (int i = 7; i >= 0; i--)
        bits = bits << 8 | p[i];
    double v;
    memcpy(&v, &bits, 8);
    return isfinite(v) ? v : 0;
}

static void command(Page *p, const uint8_t *m, size_t len) {
    if (!len)
        return;
    const uint8_t *a = m + 1;
    size_t n = len - 1;
    switch (m[0]) {
    case 'L':
        return load(p, (const char *)a, n);
    case 'S':
        if (n == 16)
            show(p, (int)MIN(u32(a), MAX_SIDE), (int)MIN(u32(a + 4), MAX_SIDE), f64(a + 8));
        return;
    case 'H':
        return hide(p);
    case 'F':
        if (n == 1) {
            p->focused = a[0];
            if (p->visible)
                focus(p, p->focused);
        }
        return;
    case 'P':
        if (n == 22 && p->visible)
            pointer(p, a[0], a[1], u32(a + 2), f64(a + 6), f64(a + 14));
        return;
    case 'K':
        if (n == 9 && p->visible)
            key(p, a[0], u32(a + 1), u32(a + 5));
        return;
    case 'Y':
        set_clipboard((const char *)a, n);
        return;
    case 'W':
        if (n == 36 && p->visible)
            scroll(p, u32(a), f64(a + 4), f64(a + 12), f64(a + 20), f64(a + 28));
        return;
    case 'A':
        p->awaiting_ack = FALSE;
        schedule_frame(p);
        return;
    case 'Z':
        if (n >= 4)
            freeze(p, u32(a), (const char *)a + 4, n - 4);
        return;
    case 'E':
        if (n >= 5)
            call(p, u32(a), a[4] != 0, (const char *)a + 5, n - 5);
        return;
    case 'C':
        return add_scripts(p, (const char *)a, n);
    case 'Q':
        return watch(p, (const char *)a, n);
    case 'B':
        return guard(p, (const char *)a, n);
    case 'G':
        if (n == 1)
            go(p, a[0] != 0);
        return;
    case 'T':
        if (n == 1)
            set_dark(a[0] != 0);
        return;
    case 'V':
        if (n == 1 && a[0] <= DARK)
            set_theme(p, a[0]);
        return;
    case 'D':
        if (n >= 5)
            answer_dialog(p, u32(a), a[4] != 0, (const char *)a + 5, n - 5);
        return;
    case 'J':
        if (n >= 4)
            chosen(p, u32(a), (const char *)a + 4, n - 4);
        return;
    case '?':
        if (n >= 4)
            find_search(p, u32(a), (const char *)a + 4, n - 4);
        return;
    case '/':
        if (n == 1)
            find_step(p, a[0] != 0);
        return;
    case '\\':
        find_clear(p);
        return;
    }
}

static gboolean readable(gint fd, GIOCondition condition, gpointer data) {
    Page *p = data;
    uint8_t buf[65536];
    ssize_t n = read(fd, buf, sizeof buf);
    if (n < 0 && (errno == EINTR || errno == EAGAIN))
        return G_SOURCE_CONTINUE;
    if (n > 0) {
        g_byte_array_append(p->inbox, buf, (guint)n);
        while (p->inbox->len >= 4) {
            uint32_t len = u32(p->inbox->data);
            if (len > 64 * 1024 * 1024) {
                n = 0;
                break;
            }
            if (p->inbox->len < 4 + len)
                break;
            command(p, p->inbox->data + 4, len);
            g_byte_array_remove_range(p->inbox, 0, 4 + len);
        }
    }
    if (n > 0)
        return G_SOURCE_CONTINUE;
    p->source = 0;
    close_page(p);
    return G_SOURCE_REMOVE;
}

static gboolean terminate(gpointer unused) {
    gtk_main_quit();
    return G_SOURCE_REMOVE;
}

// --- Startup ---------------------------------------------------------------

static pid_t parent;

static void die_with_parent(gpointer unused) {
    prctl(PR_SET_PDEATHSIG, SIGKILL);
    if (getppid() != parent)
        _exit(1);
}

static char *find_broadwayd(void) {
    return g_file_test(CHASM_BROADWAYD, G_FILE_TEST_IS_EXECUTABLE)
               ? g_strdup(CHASM_BROADWAYD)
               : g_find_program_in_path("broadwayd");
}

// Before 2.52, WebKit's sandboxed web process opens a display of its own,
// and the sandbox keeps it from the private one.
static gboolean webkit_too_old(void) {
    return webkit_get_major_version() * 1000 + webkit_get_minor_version() < 2052;
}

// Stands in for libc's in GDK, which makes its windows' surfaces with it and
// leaves the names for broadwayd to remove as it maps them. The root window's
// surface never gets there, so its file would outlive this process. Without a
// name the memory goes with whoever maps it, however they end. broadwayd
// can't open such a surface and skips its update, which no one watches.
__attribute__((visibility("default"))) int shm_open(const char *name, int flags, mode_t mode) {
    if (g_str_has_prefix(name, "/bdw-") && (flags & O_CREAT))
        return memfd_create(name + 1, MFD_CLOEXEC);
    g_autofree char *path = g_build_filename("/dev/shm", name, NULL);
    return open(path, flags | O_NOFOLLOW | O_CLOEXEC, mode);
}

// Starts broadwayd on display :0 of the private XDG_RUNTIME_DIR, its web
// side on a socket file there, and waits until GDK can connect. It is the
// one beside the GTK 3 this was built with, or else the one on PATH.
static void start_broadway(void) {
    const char *dir = g_getenv("XDG_RUNTIME_DIR");
    g_autofree char *program = find_broadwayd();
    if (!program)
        fatal("GTK 3's broadwayd is missing from " CHASM_BROADWAYD
              " and PATH (libgtk-3-bin on Ubuntu)");
    g_autofree char *http = g_build_filename(dir, "http", NULL);
    char *argv[] = {program, "--unixsocket", http, ":0", NULL};
    g_autoptr(GError) error = NULL;
    parent = getpid();
    if (!g_spawn_async(NULL, argv, NULL,
                       G_SPAWN_DO_NOT_REAP_CHILD | G_SPAWN_STDOUT_TO_DEV_NULL |
                           G_SPAWN_STDERR_TO_DEV_NULL,
                       die_with_parent, NULL, &broadway, &error)) {
        g_autofree char *message = g_strdup_printf("cannot start %s: %s", program, error->message);
        fatal(message);
    }
    // GDK's client socket for display :0, in the abstract namespace.
    struct sockaddr_un addr = {.sun_family = AF_UNIX};
    int path = snprintf(addr.sun_path + 1, sizeof addr.sun_path - 1, "%s/broadway1.socket", dir);
    if (path <= 0 || (size_t)path >= sizeof addr.sun_path - 1)
        fatal("runtime directory path too long");
    socklen_t size = offsetof(struct sockaddr_un, sun_path) + 1 + path;
    for (int i = 0; i < 500; i++) {
        int s = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        gboolean up = s >= 0 && connect(s, (struct sockaddr *)&addr, size) == 0;
        if (s >= 0)
            close(s);
        if (up)
            return;
        if (waitpid(broadway, NULL, WNOHANG) == broadway) {
            broadway = 0;
            g_autofree char *message = g_strdup_printf("%s exited as it started", program);
            fatal(message);
        }
        g_usleep(10000);
    }
    g_autofree char *message = g_strdup_printf("%s did not start", program);
    fatal(message);
}

static int remove_entry(const char *path, const struct stat *st, int flag, struct FTW *ftw) {
    remove(path);
    return 0;
}

// Removes the private directory chasm-app made for this process, which
// chasm-app also does if this process is killed instead.
static void remove_runtime(void) {
    const char *dir = g_getenv("XDG_RUNTIME_DIR");
    g_autofree char *name = dir ? g_path_get_basename(dir) : NULL;
    if (name && g_str_has_prefix(name, "chasm-webkit-"))
        nftw(dir, remove_entry, 16, FTW_DEPTH | FTW_PHYS);
}

static void stop_broadway(void) {
    if (broadway > 0) {
        kill(broadway, SIGTERM);
        waitpid(broadway, NULL, 0);
        broadway = 0;
    }
}

// --- The project's cookies and site data --------------------------------------

static WebKitWebContext *context;
// The directory that keeps them, or NULL to keep them in memory alone.
static const char *store;
static WebKitCookieManager *cookies;

// WebKit writes only the cookies that expire. Those that last for the
// session, as many sign-ins do, are kept in a file beside its own.
#define SESSION_COOKIES "a(ssssbbi)"
static gboolean saving, save_again;

static char *session_file(void) {
    return g_build_filename(store, "session-cookies", NULL);
}

static void save_session_cookies(void);

static void got_cookies(GObject *source, GAsyncResult *result, gpointer unused) {
    g_autoptr(GError) error = NULL;
    GList *all = webkit_cookie_manager_get_all_cookies_finish(cookies, result, &error);
    if (!error) {
        g_auto(GVariantBuilder) kept = G_VARIANT_BUILDER_INIT(G_VARIANT_TYPE(SESSION_COOKIES));
        for (GList *at = all; at; at = at->next) {
            SoupCookie *c = at->data;
            const char *fields[] = {soup_cookie_get_name(c), soup_cookie_get_value(c),
                                    soup_cookie_get_domain(c), soup_cookie_get_path(c)};
            gboolean text = !soup_cookie_get_expires(c);
            for (size_t i = 0; i < G_N_ELEMENTS(fields); i++)
                text = text && fields[i] && g_utf8_validate(fields[i], -1, NULL);
            if (text)
                g_variant_builder_add(&kept, "(ssssbbi)", fields[0], fields[1], fields[2],
                                      fields[3], soup_cookie_get_secure(c),
                                      soup_cookie_get_http_only(c),
                                      (gint32)soup_cookie_get_same_site_policy(c));
        }
        g_autoptr(GVariant) list = g_variant_ref_sink(g_variant_builder_end(&kept));
        g_autofree char *file = session_file();
        if (g_variant_n_children(list))
            g_file_set_contents_full(file, g_variant_get_data(list), g_variant_get_size(list),
                                     G_FILE_SET_CONTENTS_CONSISTENT, 0600, NULL);
        else
            g_unlink(file);
    }
    g_list_free_full(all, (GDestroyNotify)soup_cookie_free);
    saving = FALSE;
    if (save_again)
        save_session_cookies();
}

static void save_session_cookies(void) {
    save_again = saving;
    if (saving)
        return;
    saving = TRUE;
    webkit_cookie_manager_get_all_cookies(cookies, NULL, got_cookies, NULL);
}

static void listen_for_pages(void);
static guint restoring;

// Pages load only with the cookies in place, and only then are changes
// saved, so that none are dropped.
static void restored(GObject *source, GAsyncResult *result, gpointer unused) {
    if (result)
        webkit_cookie_manager_add_cookie_finish(cookies, result, NULL);
    if (--restoring)
        return;
    if (store)
        g_signal_connect(cookies, "changed", G_CALLBACK(save_session_cookies), NULL);
    listen_for_pages();
}

static void restore_session_cookies(void) {
    restoring = 1;
    g_autofree char *file = store ? session_file() : NULL;
    char *data;
    gsize len;
    if (file && g_file_get_contents(file, &data, &len, NULL)) {
        g_autoptr(GVariant) list = g_variant_ref_sink(g_variant_new_from_data(
            G_VARIANT_TYPE(SESSION_COOKIES), data, len, FALSE, g_free, data));
        GVariantIter all;
        const char *name, *value, *domain, *path;
        gboolean secure, http_only;
        gint32 same_site;
        g_variant_iter_init(&all, list);
        while (g_variant_iter_next(&all, "(&s&s&s&sbbi)", &name, &value, &domain, &path, &secure,
                                   &http_only, &same_site)) {
            SoupCookie *c = soup_cookie_new(name, value, domain, path, -1);
            soup_cookie_set_secure(c, secure);
            soup_cookie_set_http_only(c, http_only);
            soup_cookie_set_same_site_policy(c, (SoupSameSitePolicy)same_site);
            restoring++;
            webkit_cookie_manager_add_cookie(cookies, c, NULL, restored, NULL);
            soup_cookie_free(c);
        }
    }
    restored(NULL, NULL, NULL);
}

static void create_context(void) {
    g_autoptr(WebKitMemoryPressureSettings) memory = webkit_memory_pressure_settings_new();
    webkit_memory_pressure_settings_set_memory_limit(memory, 1024);
    webkit_website_data_manager_set_memory_pressure_settings(memory);
    g_autofree char *kept = store ? g_build_filename(store, "data", NULL) : NULL;
    g_autofree char *cache = store ? g_build_filename(store, "cache", NULL) : NULL;
    WebKitWebsiteDataManager *data =
        store ? webkit_website_data_manager_new("base-data-directory", kept,
                                                "base-cache-directory", cache, NULL)
              : webkit_website_data_manager_new_ephemeral();
    context = g_object_new(WEBKIT_TYPE_WEB_CONTEXT, "website-data-manager", data,
                           "memory-pressure-settings", memory, NULL);
    webkit_web_context_set_sandbox_enabled(context, TRUE);
    webkit_web_context_set_cache_model(context, WEBKIT_CACHE_MODEL_DOCUMENT_VIEWER);
    g_signal_connect(context, "download-started", G_CALLBACK(cancel_download), NULL);
    if (!webkit_web_context_get_sandbox_enabled(context) ||
        webkit_website_data_manager_is_ephemeral(data) != !store)
        fatal("cannot isolate the page");
    cookies = webkit_website_data_manager_get_cookie_manager(data);
    if (store) {
        g_autofree char *file = g_build_filename(store, "cookies.sqlite", NULL);
        webkit_cookie_manager_set_persistent_storage(cookies, file,
                                                     WEBKIT_COOKIE_PERSISTENT_STORAGE_SQLITE);
    }
    g_object_unref(data);
}

// --- Pages ---------------------------------------------------------------------

static WebKitWebView *create_view(Page *p) {
    WebKitSettings *settings = webkit_settings_new_with_settings(
        "enable-developer-extras", FALSE, "javascript-can-open-windows-automatically", FALSE,
        "enable-smooth-scrolling", FALSE, "zoom-text-only", FALSE, "enable-fullscreen", FALSE, "enable-webrtc", FALSE, "enable-media-stream", FALSE,
        "enable-write-console-messages-to-stdout", FALSE, "allow-file-access-from-file-urls", FALSE,
        "allow-universal-access-from-file-urls", FALSE, NULL);
    WebKitWebView *view = g_object_new(WEBKIT_TYPE_WEB_VIEW, "web-context", context, "settings",
                                       settings, NULL);
    g_object_unref(settings);

    g_signal_connect(view, "decide-policy", G_CALLBACK(decide), p);
    g_signal_connect_after(view, "size-allocate", G_CALLBACK(allocated), p);
    g_signal_connect_after(view, "draw", G_CALLBACK(drawn), p);
    g_signal_connect(view, "load-changed", G_CALLBACK(load_changed), p);
    g_signal_connect(view, "load-failed", G_CALLBACK(load_failed), p);
    g_signal_connect(view, "notify::uri", G_CALLBACK(uri_changed), p);
    g_signal_connect(view, "web-process-terminated", G_CALLBACK(terminated), p);
    g_signal_connect(view, "create", G_CALLBACK(no_window), p);
    g_signal_connect(webkit_web_view_get_back_forward_list(view), "changed",
                     G_CALLBACK(history_changed), p);
    g_signal_connect(view, "permission-request", G_CALLBACK(deny_permission), NULL);
    g_signal_connect(view, "run-file-chooser", G_CALLBACK(choose_files), p);
    g_signal_connect(view, "authenticate", G_CALLBACK(cancel_authentication), NULL);
    g_signal_connect(view, "show-option-menu", G_CALLBACK(close_option_menu), NULL);
    g_signal_connect(view, "script-dialog", G_CALLBACK(ask), p);
    WebKitFindController *fc = webkit_web_view_get_find_controller(view);
    g_signal_connect(fc, "found-text", G_CALLBACK(found_text), p);
    g_signal_connect(fc, "counted-matches", G_CALLBACK(counted_matches), p);
    g_signal_connect(fc, "failed-to-find-text", G_CALLBACK(failed_to_find_text), p);
    WebKitWebInspector *inspector = webkit_web_view_get_inspector(view);
    g_signal_connect(inspector, "open-window", G_CALLBACK(inspector_ready), p);
    g_signal_connect(inspector, "attach", G_CALLBACK(inspector_ready), p);
    g_signal_connect(inspector, "bring-to-front", G_CALLBACK(inspector_ready), p);
    g_signal_connect(inspector, "closed", G_CALLBACK(inspector_closed), p);
    const char *quiet[] = {"context-menu", "print", "show-notification", "enter-fullscreen",
                           "run-color-chooser"};
    for (size_t i = 0; i < G_N_ELEMENTS(quiet); i++)
        g_signal_connect(view, quiet[i], G_CALLBACK(gtk_true), NULL);
    return view;
}

static void page_free(gpointer data) {
    Page *p = data;
    g_byte_array_unref(p->inbox);
    g_hash_table_unref(p->dialogs);
    g_hash_table_unref(p->choosers);
    g_free(p->pending);
    g_free(p->last_local);
    g_free(p->heading);
    g_free(p->held);
    g_clear_pointer(&p->rules, webkit_user_content_filter_unref);
    g_free(p);
}

static void open_page(int fd) {
    Page *p = g_new0(Page, 1);
    p->fd = fd;
    p->history = -1;
    p->size.width = p->size.pixel_width = 1280;
    p->size.height = p->size.pixel_height = 800;
    p->size.zoom = 1;
    p->scale_now = 1;
    p->inbox = g_byte_array_new();
    p->dialogs =
        g_hash_table_new_full(NULL, NULL, NULL, (GDestroyNotify)webkit_script_dialog_unref);
    p->choosers = g_hash_table_new_full(NULL, NULL, NULL, g_object_unref);
    p->web = create_view(p);
    g_object_set_data_full(G_OBJECT(p->web), "chasm-page", p, page_free);
    p->window = gtk_offscreen_window_new();
    gtk_widget_set_size_request(GTK_WIDGET(p->web), p->size.pixel_width, p->size.pixel_height);
    gtk_container_add(GTK_CONTAINER(p->window), GTK_WIDGET(p->web));
    gtk_widget_show(GTK_WIDGET(p->web));
    gtk_widget_realize(p->window);
    // Showing once lays the view out at its size, so a page that loads
    // before it is ever shown has a viewport.
    gtk_widget_show(p->window);
    gtk_widget_hide(p->window);
    g_signal_connect(p->window, "damage-event", G_CALLBACK(damaged), p);
    pages = g_list_prepend(pages, p);
    p->source = g_unix_fd_add(fd, G_IO_IN | G_IO_HUP | G_IO_ERR, readable, p);
    send_text(p, 'R', NULL);
}

// Closes the page; its view goes once WebKit has answered what it was asked.
static void close_page(Page *p) {
    if (p->fd < 0)
        return;
    pages = g_list_remove(pages, p);
    close_inspector(p);
    close(p->fd);
    p->fd = -1;
    p->visible = FALSE;
    g_clear_handle_id(&p->source, g_source_remove);
    g_clear_handle_id(&p->closing, g_source_remove);
    g_clear_handle_id(&p->frame_timer, g_source_remove);
    if (p->queued)
        freeze_free(p->queued);
    if (p->freezing) {
        p->freezing->done = TRUE;
        g_clear_handle_id(&p->freezing->timeout, g_source_remove);
    }
    g_hash_table_remove_all(p->dialogs);
    g_hash_table_remove_all(p->choosers);
    gtk_widget_destroy(p->window);
}

// Takes the socket of each new page, until chasm-app closes its end.
static gboolean page_asked(gint fd, GIOCondition condition, gpointer unused) {
    char byte;
    struct iovec data = {&byte, 1};
    union {
        struct cmsghdr header;
        char space[CMSG_SPACE(sizeof(int))];
    } control;
    struct msghdr message = {.msg_iov = &data,
                             .msg_iovlen = 1,
                             .msg_control = &control,
                             .msg_controllen = sizeof control};
    ssize_t n = recvmsg(fd, &message, MSG_CMSG_CLOEXEC);
    if (n < 0 && (errno == EINTR || errno == EAGAIN))
        return G_SOURCE_CONTINUE;
    if (n <= 0) {
        gtk_main_quit();
        return G_SOURCE_REMOVE;
    }
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    if (header && header->cmsg_level == SOL_SOCKET && header->cmsg_type == SCM_RIGHTS) {
        int page;
        memcpy(&page, CMSG_DATA(header), sizeof page);
        open_page(page);
    }
    return G_SOURCE_CONTINUE;
}

static void listen_for_pages(void) {
    g_unix_fd_add(FD, G_IO_IN | G_IO_HUP | G_IO_ERR, page_asked, NULL);
}

static gboolean overdue(gpointer late) {
    *(gboolean *)late = TRUE;
    return G_SOURCE_REMOVE;
}

// Sends what was written to stderr nowhere from now on. chasm-app reads
// what came before, which is where the dynamic loader's complaints land.
static void quiet_stderr(void) {
    int null = open("/dev/null", O_WRONLY | O_CLOEXEC);
    if (null >= 0) {
        dup2(null, STDERR_FILENO);
        close(null);
    }
}

int main(int argc, char **argv) {
    // Linking WebKitGTK and GTK is all `--version` needs, which the
    // installer checks along with the build.
    if (argc == 2 && !strcmp(argv[1], "--version")) {
        printf("chasm-webkit %s\n", CHASM_BUILD_ID);
        return 0;
    }
    // Whether a page could show, without starting one.
    if (argc == 2 && !strcmp(argv[1], "--check")) {
        g_autofree char *broadwayd = find_broadwayd();
        return webkit_too_old() || !broadwayd;
    }
    if (fcntl(FD, F_SETFD, FD_CLOEXEC) < 0)
        return 2;
    signal(SIGPIPE, SIG_IGN);
    // A running chasm-app can outlive the installation it started from.
    const char *build = g_getenv("CHASM_WEBKIT_BUILD");
    if (!build || strcmp(build, CHASM_BUILD_ID))
        fatal("the page helper is from another build of chasm; quit and reopen chasm");
    g_unsetenv("CHASM_WEBKIT_BUILD");
    if (webkit_too_old()) {
        g_autofree char *message =
            g_strdup_printf("WebKitGTK %u.%u is too old; the page needs 2.52 or later",
                            webkit_get_major_version(), webkit_get_minor_version());
        fatal(message);
    }
    start_broadway();
    gdk_set_allowed_backends("broadway");
    if (!gtk_init_check(&argc, &argv))
        fatal("cannot open the private display");
    // Broadway reports no resolution, which WebKit reads as a negative zoom.
    g_object_set(gtk_settings_get_default(), "gtk-xft-dpi", 96 * 1024, NULL);
    gdk_screen_set_resolution(gdk_screen_get_default(), 96.0);
    clipboard_owner = g_object_new(G_TYPE_OBJECT, NULL);

    store = g_getenv("CHASM_WEBKIT_STORE");
    replace_inspector();
    create_context();
    g_unix_signal_add(SIGTERM, terminate, NULL);
    g_unix_signal_add(SIGINT, terminate, NULL);
    quiet_stderr();
    restore_session_cookies();
    gtk_main();

    while (pages)
        close_page(pages->data);
    // What changed the cookies last is still being saved.
    gboolean late = FALSE;
    g_timeout_add(1000, overdue, &late);
    while (saving && !late)
        gtk_main_iteration();
    stop_broadway();
    remove_runtime();
    return 0;
}
