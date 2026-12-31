use super::protocol;
use super::*;

#[test]
fn browser_address_takes_only_local_pages() {
    for (text, url) in [
        ("localhost:3000", "http://localhost:3000/"),
        (
            " http://127.0.0.2:5173/p?q=1 ",
            "http://127.0.0.2:5173/p?q=1",
        ),
        ("https://[::1]:8000", "https://[::1]:8000/"),
        ("HTTPS://LOCALHOST/", "https://localhost/"),
    ] {
        assert_eq!(address(text).unwrap().as_str(), url, "{text}");
    }
    for text in [
        "",
        "file:///tmp/foo",
        "https://localhost.example",
        "http://feature-x.demo.localhost:40000",
        "http://feature-x.demo.localhost.example:40000",
        "http://localhost@evil.test/",
        "http://user:pw@localhost",
        "http://0.0.0.0",
        "https://[::2]",
        "http://127.0.0.1.example",
        "javascript:alert(1)",
        "https://example.test/",
    ] {
        assert!(address(text).is_none(), "{text}");
    }
}

#[test]
fn browser_engine_messages_decode_and_reject_bad_input() {
    let mut frame = b"I".to_vec();
    for v in [1u32, 1, 2, 1] {
        frame.extend_from_slice(&v.to_le_bytes());
    }
    frame.extend_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255]);
    let mut empty = frame.clone();
    empty[1..5].copy_from_slice(&0u32.to_le_bytes());
    assert!(protocol::decode(&empty).is_err(), "a page of no points");
    frame.pop();
    assert!(protocol::decode(&frame).is_err(), "short frame");

    assert!(protocol::decode(b"N\x01").is_err(), "short history");
    assert!(protocol::decode(b"M\x01").is_err(), "a move to nowhere");
    assert!(protocol::decode(b"O").is_err(), "open with no address");
    assert!(protocol::decode(b"C\x01").is_err(), "half a port");
    let mut dialog = b"D".to_vec();
    dialog.extend_from_slice(&3u32.to_le_bytes());
    dialog.push(9);
    dialog.extend_from_slice(&5u32.to_le_bytes());
    dialog.extend_from_slice(b"name?def");
    assert!(protocol::decode(&dialog).is_err(), "unknown dialog");
    let err = protocol::decode(b"Xbroadwayd exited").err().unwrap();
    assert_eq!(
        (err.kind(), err.to_string()),
        (io::ErrorKind::Other, "broadwayd exited".into())
    );
    assert!(protocol::decode(b"?").is_err());
    assert!(protocol::decode(b"").is_err());

    let mut stream: &[u8] = &[0, 0, 0, 0];
    assert!(protocol::read(&mut stream).is_err(), "empty message");
    let mut stream: &[u8] = &[];
    assert!(protocol::read(&mut stream).unwrap().is_none(), "clean end");
    let mut stream: &[u8] = &[2, 0, 0, 0, b'U'];
    assert!(protocol::read(&mut stream).is_err(), "cut short");
    let mut stream: &[u8] = &[0xff, 0xff, 0xff, 0xff];
    assert!(protocol::read(&mut stream).is_err(), "too long");
}

#[test]
fn browser_engine_protocol_read_matches_decode_without_extra_bitmap_copy() {
    let framed = |body: &[u8]| {
        let mut wire = (body.len() as u32).to_le_bytes().to_vec();
        wire.extend_from_slice(body);
        wire
    };

    // Valid Frame ('I'): parity with decode().
    let pixels = vec![
        10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255,
    ];
    let mut frame = b"I".to_vec();
    for v in [2u32, 2, 2, 2] {
        frame.extend_from_slice(&v.to_le_bytes());
    }
    frame.extend_from_slice(&pixels);
    let wire = framed(&frame);
    let mut cursor = wire.as_slice();
    let msg = protocol::read(&mut cursor).unwrap().unwrap();
    assert!(cursor.is_empty());
    match (msg, protocol::decode(&frame).unwrap()) {
        (protocol::Message::Frame(a), protocol::Message::Frame(b)) => {
            assert_eq!((a.width, a.height), (b.width, b.height));
            assert_eq!(
                (a.bitmap.width, a.bitmap.height),
                (b.bitmap.width, b.bitmap.height)
            );
            assert_eq!(a.bitmap.bgra, b.bitmap.bgra);
        }
        _ => panic!("expected Frame"),
    }

    // Invalid Frame ('I') errors: truncated header, zero points, wrong pixel len, EOF mid-pixels.
    for bad in [
        framed(b"I\x01\x00"),
        framed(&{
            let mut b = frame.clone();
            b[1..5].copy_from_slice(&0u32.to_le_bytes());
            b
        }),
        framed(&frame[..frame.len() - 1]),
    ] {
        let mut c = bad.as_slice();
        assert!(protocol::read(&mut c).is_err());
    }
    let truncated_stream = &wire[..wire.len() - 2];
    let mut c = truncated_stream;
    assert!(protocol::read(&mut c).is_err());

    // Valid Freeze ('Z') Ready: parity with decode().
    let layout = br#"{"width":2,"height":2,"elements":[]}"#;
    let mut freeze = b"Z".to_vec();
    for v in [7u32, 2, 2] {
        freeze.extend_from_slice(&v.to_le_bytes());
    }
    freeze.push(0);
    freeze.extend_from_slice(&(layout.len() as u32).to_le_bytes());
    freeze.extend_from_slice(&(layout.len() as u32).to_le_bytes());
    freeze.extend_from_slice(layout);
    freeze.extend_from_slice(layout);
    freeze.extend_from_slice(&pixels);
    let wire = framed(&freeze);
    let mut cursor = wire.as_slice();
    match (
        protocol::read(&mut cursor).unwrap().unwrap(),
        protocol::decode(&freeze).unwrap(),
    ) {
        (
            protocol::Message::Frozen(id_a, Freeze::Ready(a)),
            protocol::Message::Frozen(id_b, Freeze::Ready(b)),
        ) => {
            assert_eq!(id_a, id_b);
            assert_eq!(
                (a.bitmap.width, a.bitmap.height),
                (b.bitmap.width, b.bitmap.height)
            );
            assert_eq!(a.bitmap.bgra, b.bitmap.bgra);
            assert_eq!(a.layout, b.layout);
        }
        _ => panic!("expected Frozen::Ready"),
    }

    // Freeze ('Z') Changed & Failed (zero width).
    for (changed, expect_changed) in [(1u8, true), (0u8, false)] {
        let mut f = b"Z".to_vec();
        for v in [9u32, 0, 0] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.push(changed);
        f.extend_from_slice(&0u32.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        let wire = framed(&f);
        let mut c = wire.as_slice();
        match protocol::read(&mut c).unwrap().unwrap() {
            protocol::Message::Frozen(9, Freeze::Changed) => assert!(expect_changed),
            protocol::Message::Frozen(9, Freeze::Failed) => assert!(!expect_changed),
            _ => panic!("unexpected Freeze variant"),
        }
    }
}

#[test]
fn browser_engine_runs_only_the_helper_beside_a_moved_app() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let profile = root.join("target/release");
    let built = profile.join("build/chasm-app/0123/out/chasm-webkit");
    std::fs::create_dir_all(built.parent().unwrap()).unwrap();
    std::fs::write(&built, "helper").unwrap();
    // One of an earlier build, with other bytes.
    let earlier = profile.join("build/chasm-app/0000/out/chasm-webkit");
    std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
    std::fs::write(&earlier, "earlier").unwrap();
    let sha256 = "e81d3b0e9d82feaaf5f6e55bdff24731d7eee08632ffa63801e6397290c5d20a";
    for exe in ["chasm-app", "build/chasm-app/4567/out/chasm_app"] {
        let found = resolve_helper(&profile.join(exe), sha256).unwrap();
        assert_eq!(found, built);
    }

    // Installed, or moved: the build's helper is no stand-in.
    let app = root.join("lib/chasm");
    std::fs::create_dir_all(app.join("chasm-webkit")).unwrap();
    let missing = resolve_helper(&app.join("chasm-app"), sha256).unwrap_err();
    let want = format!(
        "{} is missing; reinstall Chasm",
        app.join("chasm-webkit").display()
    );
    assert_eq!(missing.to_string(), want);
    std::fs::remove_dir(app.join("chasm-webkit")).unwrap();
    assert!(resolve_helper(&app.join("chasm-app"), sha256).is_err());
    std::os::unix::fs::symlink(&built, app.join("chasm-webkit")).unwrap();
    assert!(resolve_helper(&app.join("chasm-app"), sha256).is_err());
    std::fs::remove_file(app.join("chasm-webkit")).unwrap();
    std::fs::write(app.join("chasm-webkit"), "").unwrap();
    let found = resolve_helper(&app.join("chasm-app"), sha256).unwrap();
    assert_eq!(found, app.join("chasm-webkit"));
}

#[test]
fn a_helper_that_cannot_start_shows_no_pages() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let helper = |name: &str, script: &str| {
        let path = tmp.path().join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        path
    };
    // What the dynamic loader exits with when WebKitGTK is missing.
    assert!(!passes_check(&helper("missing", "#!/bin/sh\nexit 127\n")));
    assert!(!passes_check(&tmp.path().join("none")));
    let checked = "#!/bin/sh\n[ \"$1\" = --check ]\n";
    assert!(passes_check(&helper("fine", checked)));
}

/// The real engine, against pages served from this process.
#[cfg(chasm_webkit)]
mod real {
    use super::*;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};

    const WAIT: Duration = Duration::from_secs(30);

    const PAGE: &str = r#"<!doctype html><html><head><title>fixture</title><style>
html, body { margin: 0; background: rgb(255, 255, 255); }
#hit { position: absolute; left: 20px; top: 20px; width: 160px; height: 60px;
       background: rgb(0, 0, 255); border: 0; }
#field { position: absolute; left: 20px; top: 100px; width: 200px; height: 30px; }
#typed { position: absolute; left: 240px; top: 100px; width: 60px; height: 30px;
         background: rgb(0, 0, 0); }
#away { position: absolute; left: 320px; top: 20px; width: 80px; height: 40px;
        display: block; background: rgb(255, 255, 0); }
#edge { position: fixed; right: 0; top: 0; width: 40px; height: 40px;
        background: rgb(0, 255, 0); }
#tick { position: fixed; left: 0; bottom: 0; width: 4px; height: 4px; }
#tall { position: absolute; left: 0; top: 200px; width: 100%; height: 3000px;
        background: rgb(255, 0, 0); }
#ring { position: fixed; left: 420px; top: 20px; width: 40px; height: 40px; }
#field:focus ~ #ring { background: rgb(255, 0, 255); }
</style></head><body>
<button id="hit"></button><input id="field"><div id="typed"></div><div id="ring"></div>
<a id="away" href="https://example.test/"></a>
<a style="position:absolute;left:480px;top:20px;width:40px;height:40px"
   href="http://feature-x.demo.localhost:40000/"></a>
<div id="tall"></div><div id="edge"></div><div id="tick"></div>
<script>
// The layout read runs in its own world, out of the page's reach.
JSON.stringify = () => "spoofed";
hit.onclick = () => hit.style.background = "rgb(255, 128, 0)";
field.onfocus = () => typed.style.background = "rgb(100, 100, 100)";
field.oninput = () => {
    if (field.value === "hi") typed.style.background = "rgb(0, 200, 200)";
};
window.open("http://127.0.0.1:9/");
let on = false;
setInterval(() => tick.style.background = (on = !on) ? "black" : "white", 40);
</script></body></html>"#;

    const STORE: &str = r#"<!doctype html><html><body style="margin:0"><script>
document.body.style.background =
    localStorage.getItem("k") || document.cookie ? "rgb(255, 0, 0)" : "rgb(0, 255, 0)";
localStorage.setItem("k", "1");
document.cookie = "c=1";
</script></body></html>"#;

    /// Signs in, which `/private` then shows in green, else in red.
    const LOGIN: &str = r#"<!doctype html><html><body style="background:rgb(0,0,255)">"#;
    const SIGNED_IN: &str = r#"<!doctype html><html><body style="background:rgb(0,255,0)">"#;
    const SIGNED_OUT: &str = r#"<!doctype html><html><body style="background:rgb(255,0,0)">"#;

    /// Paints nothing on its own. Magenta once the page has focus.
    const STILL: &str = r#"<!doctype html><html><body style="margin:0;background:rgb(0,255,0)">
<a id="next" href="/store" style="position:absolute;left:0;top:0;width:100px;height:40px;
   display:block;background:rgb(0,0,255)"></a>
<button id="blank" style="position:absolute;left:0;top:60px;width:100px;height:30px;
   border:0;background:rgb(255,255,0)"></button>
<script>
// An element's focus event isn't a test: WebKitGTK before 2.54 fires
// it on a page without focus.
const focused = () => document.body.style.background = "rgb(255,0,255)";
if (document.hasFocus()) focused();
addEventListener("focus", focused);
addEventListener("beforeunload", e => { e.preventDefault(); e.returnValue = ""; });
blank.onclick = () => location = "about:blank";
</script></body></html>"#;

    /// Black lines half a point wide with as much white between, which a
    /// page drawn at one pixel to the point can't tell apart, two buttons
    /// that turn orange when clicked, and room to scroll.
    const FINE: &str = r#"<!doctype html><html><head><style>
html, body { margin: 0; background: rgb(255, 255, 255); }
.line { position: absolute; top: 20px; width: 0.5px; height: 20px; background: rgb(0, 0, 0); }
button { position: absolute; top: 100px; width: 60px; height: 40px; border: 0;
         background: rgb(0, 0, 255); }
#tall { position: absolute; left: 0; top: 200px; width: 100%; height: 3000px;
        background: rgb(255, 0, 0); }
</style></head><body>
<button id="one" style="left: 100px"></button><button id="two" style="left: 200px"></button>
<div id="tall"></div>
<script>
for (let i = 0; i < 20; i++) {
    const line = document.createElement("div");
    line.className = "line";
    line.style.left = 20 + i + "px";
    document.body.append(line);
}
for (const b of [one, two]) b.onclick = () => b.style.background = "rgb(255, 128, 0)";
</script></body></html>"#;

    /// Links and a button that open pages in new windows, local and not,
    /// and a window opened as it loads, which no click asked for.
    const OPEN: &str = r#"<!doctype html><html><body style="margin:0;background:rgb(0,255,0)">
<a target="_blank" href="/still" style="position:absolute;left:0;top:0;width:100px;
   height:40px;display:block;background:rgb(0,0,255)"></a>
<a target="_blank" href="https://example.test/x" style="position:absolute;left:0;top:50px;
   width:100px;height:40px;display:block;background:rgb(255,0,0)"></a>
<button id="win" style="position:absolute;left:0;top:100px;width:100px;height:40px;
   border:0;background:rgb(255,255,0)"></button>
<script>
window.open("/store");
win.onclick = () => window.open("/fine");
</script></body></html>"#;

    /// A button that opens an alert, a confirm and a prompt in turn and
    /// puts their answers in the title, and a file input that puts the
    /// chosen file's name and text there.
    const DIALOG: &str = r#"<!doctype html><html><body style="margin:0;background:rgb(0,255,0)">
<button id="ask" style="position:absolute;left:0;top:0;width:100px;height:40px;
   border:0;background:rgb(0,0,255)"></button>
<input id="file" type="file" style="position:absolute;left:0;top:60px;width:200px;height:30px">
<script>
ask.onclick = () => {
    alert("hello");
    const c = confirm("sure?");
    const p = prompt("name?", "def");
    document.title = JSON.stringify([c, p]);
};
file.onchange = async () => document.title = file.files[0].name + ":" + await file.files[0].text();
</script></body></html>"#;

    /// Blue where light is preferred, and orange where dark is.
    const SCHEME: &str = r#"<!doctype html><html><head><style>
:root { color-scheme: light dark; }
body { margin: 0; background: rgb(0, 0, 255); }
@media (prefers-color-scheme: dark) { body { background: rgb(255, 128, 0); } }
</style></head><body></body></html>"#;

    /// Blocks of 40 points: green once laid out for a phone, once told of
    /// a new size and once faded in, else white.
    const FADE: &str = r#"<!doctype html><html><head><style>
body { margin: 0; background: rgb(255, 255, 255); }
div { position: absolute; top: 0; width: 40px; height: 40px; }
@media (max-width: 500px) { #media { background: rgb(0, 255, 0); } }
#heard { left: 40px; }
#fade { left: 80px; background: rgb(0, 255, 0); animation: fade 1s .5s both; }
@keyframes fade { from { opacity: 0; } }
</style></head><body><div id="media"></div><div id="heard"></div><div id="fade"></div>
<script>addEventListener("resize", () => heard.style.background = "rgb(0, 255, 0)");</script>
</body></html>"#;

    /// Text in a paragraph, a field, an editor and a shadow root, each 40
    /// points tall.
    const TEXT: &str = r#"<!doctype html><html><head><style>
body { margin: 0; font: 20px/40px monospace; }
body > * { position: absolute; left: 0; margin: 0; width: 600px; height: 40px; }
#tall { top: 400px; height: 3000px; }
</style></head><body>
<h2 style="top:0">Late agents</h2>
<p style="top:40px">Ask in <b>any chat</b> in plain words.</p>
<input style="top:80px;font:inherit;border:0;padding:0" value="typed in a field">
<div style="top:120px" contenteditable>typed in an editor</div>
<div style="top:160px" id="host"></div><div id="tall"></div>
<script>host.attachShadow({mode: "open"}).innerHTML = "<span>in the shadow</span>";</script>
</body></html>"#;

    /// Serves `TEXT` at `/text`, `wait_page.html` at `/wait`, `SCHEME` at `/scheme` and,
    /// after a while, at `/late`, `STILL` at `/still`, `FADE` at `/fade`, `STORE` at `/store`, `FINE` at `/fine`,
    /// `LOGIN` at `/login`, whether it signed in at `/private`,
    /// `OPEN` at `/open`, `DIALOG` at `/dialog` and `PAGE` at anything else
    /// on a loopback port.
    fn serve() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                std::thread::spawn(move || answer(stream));
            }
        });
        port
    }

    /// Answers the request on `stream`. WebKit also opens connections ahead
    /// of need and can leave one silent, so no other may wait for it.
    fn answer(mut stream: TcpStream) {
        let mut request = [0; 2048];
        let n = stream.read(&mut request).unwrap_or(0);
        if n == 0 {
            return;
        }
        let request = String::from_utf8_lossy(&request[..n]);
        if request.starts_with("GET /late ") {
            std::thread::sleep(Duration::from_millis(300));
        }
        let body = if request.starts_with("GET /late ") {
            SCHEME
        } else if request.starts_with("GET /store ") {
            STORE
        } else if request.starts_with("GET /login ") {
            LOGIN
        } else if request.starts_with("GET /private ") {
            if request.contains("sess=in") {
                SIGNED_IN
            } else {
                SIGNED_OUT
            }
        } else if request.starts_with("GET /scheme ") {
            SCHEME
        } else if request.starts_with("GET /still ") {
            STILL
        } else if request.starts_with("GET /fade ") {
            FADE
        } else if request.starts_with("GET /wait ") {
            include_str!("../shell/browser/wait_page.html")
        } else if request.starts_with("GET /text ") {
            TEXT
        } else if request.starts_with("GET /fine ") {
            FINE
        } else if request.starts_with("GET /open ") {
            OPEN
        } else if request.starts_with("GET /dialog ") {
            DIALOG
        } else if request.starts_with("GET /spinning ") {
            SPINNING
        } else if request.starts_with("GET /find ") {
            FIND_PAGE
        } else {
            PAGE
        };
        // For the session, so WebKit itself writes it nowhere.
        let cookie = if body == LOGIN {
            "Set-Cookie: sess=in; Path=/; HttpOnly; SameSite=Lax\r\n"
        } else {
            ""
        };
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\n{cookie}Content-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    struct Harness {
        engine: Engine,
        status: async_channel::Receiver<Option<String>>,
        seen: Vec<Option<String>>,
        nav: async_channel::Receiver<Nav>,
        navs: Vec<Nav>,
    }

    impl Harness {
        fn new() -> Self {
            let (status_tx, status) = async_channel::unbounded();
            let (frames, _) = async_channel::unbounded();
            let (nav_tx, nav) = async_channel::unbounded();
            Self {
                engine: Engine::new(status_tx, frames, nav_tx),
                status,
                seen: Vec::new(),
                nav,
                navs: Vec::new(),
            }
        }

        /// Waits for `want` among what the page did to its history or
        /// asked to open, after what was seen before.
        fn wait_nav(&mut self, want: Nav) {
            let start = Instant::now();
            while start.elapsed() < WAIT {
                while let Ok(nav) = self.nav.try_recv() {
                    let hit = nav == want;
                    self.navs.push(nav);
                    if hit {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no {want:?}, saw {:?}", self.navs);
        }

        /// The next thing the page asks for that `pick` takes.
        fn wait_ask<T>(&mut self, pick: impl Fn(&Nav) -> Option<T>) -> T {
            let start = Instant::now();
            while start.elapsed() < WAIT {
                while let Ok(nav) = self.nav.try_recv() {
                    let hit = pick(&nav);
                    self.navs.push(nav);
                    if let Some(hit) = hit {
                        return hit;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("not asked; saw {:?}", self.navs);
        }

        fn wait_status(&mut self, want: Option<&str>) {
            let start = Instant::now();
            while start.elapsed() < WAIT {
                while let Ok(s) = self.status.try_recv() {
                    let hit = s.as_deref() == want;
                    self.seen.push(s);
                    if hit {
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no status {want:?}, saw {:?}", self.seen);
        }

        /// The first frame whose pixels `check` accepts.
        fn wait_frame(&self, what: &str, check: impl Fn(&Bitmap) -> bool) -> Frame {
            let start = Instant::now();
            let mut last = None;
            while start.elapsed() < WAIT {
                if let Some(frame) = self.engine.take_frame() {
                    if check(&frame.bitmap) {
                        return frame;
                    }
                    last = Some((frame.bitmap.width, frame.bitmap.height));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("no frame with {what}; last was {last:?}");
        }

        fn freeze(&self) -> Option<Capture> {
            match futures_lite::future::block_on(self.engine.freeze(super::LAYOUT).recv()) {
                Ok(Freeze::Ready(capture)) => Some(capture),
                _ => None,
            }
        }

        fn click(&self, x: f32, y: f32) {
            let none = Modifiers::default();
            self.engine.pointer(Pointer::Move, x, y, none);
            self.engine.pointer(Pointer::Down(Button::Left), x, y, none);
            self.engine.pointer(Pointer::Up(Button::Left), x, y, none);
        }

        fn helper(&self) -> (u32, PathBuf) {
            let process = self.engine.process.borrow();
            let store = &process.as_ref().unwrap().store;
            store.helper.lock().unwrap().clone().unwrap()
        }
    }

    fn rgb(b: &Bitmap, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * b.width + x) * 4) as usize;
        [b.bgra[i + 2], b.bgra[i + 1], b.bgra[i]]
    }

    fn near(b: &Bitmap, x: u32, y: u32, want: [u8; 3]) -> bool {
        rgb(b, x, y)
            .iter()
            .zip(want)
            .all(|(&a, b)| a.abs_diff(b) <= 3)
    }

    fn sized(b: &Bitmap, w: u32, h: u32) -> bool {
        b.width == w && b.height == h
    }

    /// The process IDs under `pid`, with their names.
    fn descendants(pid: u32) -> Vec<(u32, String)> {
        let mut parents = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(id) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            let Some((name, rest)) = stat.split_once(" (").and_then(|(_, r)| r.rsplit_once(") "))
            else {
                continue;
            };
            let ppid = rest.split(' ').nth(1).and_then(|p| p.parse().ok());
            parents.push((id, ppid.unwrap_or(0), name.to_owned()));
        }
        let mut found = vec![(pid, String::new())];
        let mut i = 0;
        while i < found.len() {
            let parent = found[i].0;
            for (id, ppid, name) in &parents {
                if *ppid == parent {
                    found.push((*id, name.clone()));
                }
            }
            i += 1;
        }
        found.remove(0);
        found
    }

    fn mount_namespace(pid: u32) -> PathBuf {
        std::fs::read_link(format!("/proc/{pid}/ns/mnt")).unwrap()
    }

    const BLUE: [u8; 3] = [0, 0, 255];
    const ORANGE: [u8; 3] = [255, 128, 0];
    const RED: [u8; 3] = [255, 0, 0];
    const GREEN: [u8; 3] = [0, 255, 0];
    const WHITE: [u8; 3] = [255, 255, 255];
    const CYAN: [u8; 3] = [0, 200, 200];
    const GRAY: [u8; 3] = [100, 100, 100];
    const MAGENTA: [u8; 3] = [255, 0, 255];

    #[test]
    fn browser_engine_turns_an_open_page_light_or_dark() {
        let page = address(&format!("127.0.0.1:{}/scheme", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(320, 200, 1.);
        h.engine.set_dark(true);
        h.engine.load(Some(&page));
        // Dark from its first frame.
        h.wait_frame("a dark page", |b| {
            let at = rgb(b, 100, 100);
            assert!(near(b, 100, 100, ORANGE), "{at:?} before the page is dark");
            true
        });
        h.wait_status(None);
        let run = |script: &str| {
            futures_lite::future::block_on(h.engine.run(script, true).recv())
                .unwrap()
                .unwrap()
        };
        run("window.kept = 'kept'; return ''");
        for (dark, color) in [(false, BLUE), (true, ORANGE)] {
            h.engine.set_dark(dark);
            // A capture asked for at once has it.
            let capture = h.freeze().expect("a frozen page");
            assert!(near(&capture.bitmap, 100, 100, color), "dark {dark}");
            h.wait_frame("the page turned", |b| near(b, 100, 100, color));
            let is = run("return String(matchMedia('(prefers-color-scheme: dark)').matches)");
            assert_eq!(is, dark.to_string());
        }
        assert_eq!(
            run("return String(window.kept)"),
            "kept",
            "not loaded again"
        );
    }

    /// The server answers late, so that WebKit's empty document and GTK's
    /// background have the time to be painted.
    #[test]
    fn browser_engine_shows_nothing_before_a_page_has_painted() {
        let page = address(&format!("127.0.0.1:{}/late", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(320, 200, 1.);
        h.engine.set_dark(true);
        h.engine.load(Some(&page));
        let painted = |b: &Bitmap| {
            let at = rgb(b, 100, 100);
            assert!(near(b, 100, 100, ORANGE), "{at:?}");
            true
        };
        h.wait_frame("the page", painted);
        h.wait_status(None);

        // As in a web process that starts again.
        let web = descendants(h.helper().0)
            .into_iter()
            .filter(|(_, name)| name.starts_with("WebKitWebProc"));
        for (pid, _) in web {
            // SAFETY: kill takes no pointers.
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        h.wait_status(Some("Page stopped. Reload to try again."));
        // One sent before it stopped may still be there.
        h.engine.take_frame();
        h.engine.load(None);
        h.wait_frame("the page again", painted);
    }

    #[test]
    fn browser_engine_renders_interacts_resizes_and_freezes() {
        let url = address(&format!("127.0.0.1:{}/", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(640, 400, 1.);
        h.engine.load(Some(&url));
        h.wait_status(Some(LOADING));
        h.wait_status(None);
        assert_eq!(h.engine.url().as_deref(), Some(url.as_str()));

        let first = h.wait_frame("the page at 640x400", |b| {
            sized(b, 640, 400) && near(b, 100, 50, BLUE) && near(b, 620, 20, GREEN)
        });
        assert_eq!((first.width, first.height), (640, 400));
        let first = first.bitmap;
        assert!(near(&first, 300, 300, RED) && near(&first, 300, 150, WHITE));

        h.click(100., 50.);
        h.wait_frame("the clicked button", |b| near(b, 100, 50, ORANGE));

        // WebKit queues keys apart from clicks, so a key sent at once
        // could reach the page before the click focuses the field.
        h.engine.focus(true);
        h.click(120., 115.);
        h.wait_frame("the field focused", |b| near(b, 270, 115, GRAY));
        for c in ["h", "i"] {
            for down in [true, false] {
                assert!(h.engine.key(c, Some(c), Modifiers::default(), down));
            }
        }
        h.wait_frame("typed text", |b| near(b, 270, 115, CYAN));

        h.engine.scroll(300., 300., 0., 100., Modifiers::default());
        h.wait_frame("the page scrolled", |b| near(b, 300, 150, RED));
        let capture = h.freeze().expect("a frozen page");
        assert!(sized(&capture.bitmap, 640, 400));
        // What shows only while the page has focus is in the picture.
        assert!(near(&capture.bitmap, 440, 40, MAGENTA));
        let layout: serde_json::Value = serde_json::from_str(&capture.layout).unwrap();
        assert_eq!(
            (layout["width"].as_f64(), layout["height"].as_f64()),
            (Some(640.), Some(400.))
        );
        let scrolled = layout["scroll"][1].as_f64().unwrap();
        assert_eq!(scrolled, 100.);
        // Each element's bounds cover its pixels in the same capture.
        let tall = layout["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|el| el["bounds"][2].as_f64() == Some(640.) && el["display"] == "block")
            .and_then(|el| el["bounds"][1].as_f64())
            .unwrap();
        assert!((tall - (200. - scrolled)).abs() <= 1., "tall at {tall}");
        assert!(near(&capture.bitmap, 300, tall as u32 + 2, RED));
        assert!(near(&capture.bitmap, 300, tall as u32 - 2, WHITE));

        h.engine.scroll(300., 300., 0., -100., Modifiers::default());
        h.engine.show(900, 500, 1.);
        h.wait_frame("the page at 900x500", |b| {
            sized(b, 900, 500) && near(b, 880, 20, GREEN) && near(b, 100, 50, ORANGE)
        });
        let capture = h.freeze().expect("a frozen page");
        assert!(sized(&capture.bitmap, 900, 500));
        assert!(near(&capture.bitmap, 880, 20, GREEN));
        assert!(capture.layout.contains(r#""width":900,"height":500"#));

        // Only local pages open, and popups go nowhere.
        for x in [360., 500.] {
            h.click(x, 40.);
            h.wait_status(Some("Only local web pages can open here."));
            assert_eq!(h.engine.url().as_deref(), Some(url.as_str()));
        }
        // The page's native menus and a middle click open nothing either,
        // while the page hears the right click.
        let none = Modifiers::default();
        let listen = "window.menus = 0; addEventListener('contextmenu', () => menus++); return ''";
        let listening = futures_lite::future::block_on(h.engine.run(listen, true).recv());
        assert!(listening.unwrap().is_ok());
        for button in [Button::Right, Button::Middle] {
            h.engine.pointer(Pointer::Down(button), 360., 40., none);
            h.engine.pointer(Pointer::Up(button), 360., 40., none);
        }
        h.engine.pointer(Pointer::Leave, 0., 0., none);
        h.click(100., 50.);
        assert!(h.freeze().is_some(), "the page still answers");
        assert_eq!(h.engine.url().as_deref(), Some(url.as_str()));
        let menus = futures_lite::future::block_on(h.engine.run("return `${menus}`", true).recv());
        assert_eq!(menus.unwrap().as_deref(), Ok("1"));

        // Annotate cancelled and tried again at once: the second freeze
        // waits for the first instead of failing.
        let answer =
            |rx: async_channel::Receiver<Freeze>| match futures_lite::future::block_on(rx.recv()) {
                Ok(Freeze::Ready(capture)) => Some(capture),
                _ => None,
            };
        let (first, again) = (
            h.engine.freeze(super::LAYOUT),
            h.engine.freeze(super::LAYOUT),
        );
        assert!(answer(first).is_some() && answer(again).is_some());

        // A freeze asked for just after the pane changed size waits for
        // the page at the new size.
        h.engine.show(700, 450, 1.);
        let capture = h.freeze().expect("a page frozen at its new size");
        assert!(
            sized(&capture.bitmap, 700, 450),
            "froze at {}x{}",
            capture.bitmap.width,
            capture.bitmap.height
        );
        assert!(capture.layout.contains(r#""width":700,"height":450"#));
        h.engine.show(900, 500, 1.);

        // A hidden page sends nothing and won't freeze.
        h.engine.hide();
        std::thread::sleep(Duration::from_millis(200));
        h.engine.take_frame();
        std::thread::sleep(Duration::from_millis(150));
        assert!(h.engine.take_frame().is_none());
        assert!(h.freeze().is_none());
        h.engine.show(900, 500, 1.);
        h.wait_frame("the page shown again", |b| sized(b, 900, 500));

        // WebKit's sandbox holds the page's process in its own mounts.
        let (pid, dir) = h.helper();
        let tree = descendants(pid);
        let web = tree
            .iter()
            .find(|(_, name)| name.starts_with("WebKitWebProces"))
            .unwrap_or_else(|| panic!("no web process in {tree:?}"));
        assert_ne!(mount_namespace(web.0), mount_namespace(pid));
        assert!(tree.iter().any(|(_, name)| name == "broadwayd"), "{tree:?}");

        drop(h);
        let start = Instant::now();
        let alive = |id: u32| Path::new(&format!("/proc/{id}")).exists();
        while start.elapsed() < Duration::from_secs(10)
            && (alive(pid) || tree.iter().any(|(id, _)| alive(*id)) || dir.exists())
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(pid) && !dir.exists(), "helper left behind");
        let left: Vec<_> = tree.iter().filter(|(id, _)| alive(*id)).collect();
        assert!(left.is_empty(), "left running: {left:?}");
    }

    #[test]
    fn browser_engine_tells_of_text_that_the_user_selects() {
        let page = address(&format!("127.0.0.1:{}/text", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(640, 400, 1.);
        h.engine.load(Some(&page));
        h.wait_status(None);
        h.engine.focus(true);
        let run = |h: &Harness, body: &str, page: bool| {
            futures_lite::future::block_on(h.engine.run(body, page).recv())
                .unwrap()
                .unwrap()
        };
        let drag = |h: &Harness, y: f32| {
            let none = Modifiers::default();
            h.engine.pointer(Pointer::Move, 2., y, none);
            h.engine.pointer(Pointer::Down(Button::Left), 2., y, none);
            h.engine.pointer(Pointer::Move, 90., y, none);
            h.engine.pointer(Pointer::Move, 180., y, none);
            h.engine.pointer(Pointer::Up(Button::Left), 180., y, none);
        };
        let place = |nav: &Nav| match nav {
            Nav::Selected(place) if !place.is_empty() => Some(place.clone()),
            _ => None,
        };
        let read = "return JSON.stringify(chasmSelection())";

        drag(&h, 60.);
        let sent = h.wait_ask(place);
        let sent: [f64; 10] = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent[..2], [640., 400.]);
        assert!(sent[3] >= 40. && sent[3] + sent[5] <= 80., "{sent:?}");
        let read_now: serde_json::Value = serde_json::from_str(&run(&h, read, false)).unwrap();
        let text = read_now["text"].as_str().unwrap();
        assert!(text.starts_with("Ask in any"), "{read_now}");
        assert_eq!(read_now["heading"], "Late agents");
        let after = read_now["after"].as_str().unwrap();
        assert!(
            format!("{text}{after}").contains("in plain words."),
            "{read_now}"
        );

        // It goes as the page scrolls, and the page can't bring it back.
        h.navs.clear();
        h.engine.scroll(300., 300., 0., 5., Modifiers::default());
        h.wait_nav(Nav::Selected(String::new()));
        assert_eq!(run(&h, "return typeof chasmSelection", true), "undefined");
        assert_eq!(
            run(
                &h,
                "return typeof window.webkit?.messageHandlers?.chasmSelection",
                true
            ),
            "undefined"
        );
        // Longer than a change still counts as the user's.
        std::thread::sleep(Duration::from_millis(400));
        run(
            &h,
            "scrollTo(0, 0); getSelection().selectAllChildren(document.querySelector('h2'));
             for (const kind of ['mousedown', 'mouseup'])
                 document.body.dispatchEvent(new MouseEvent(kind, {bubbles: true}));
             return ''",
            true,
        );
        std::thread::sleep(Duration::from_millis(600));
        while let Ok(nav) = h.nav.try_recv() {
            assert_eq!(place(&nav), None, "the page's own selection");
        }

        // What is typed into isn't told of.
        for y in [100., 140.] {
            drag(&h, y);
            std::thread::sleep(Duration::from_millis(500));
            while let Ok(nav) = h.nav.try_recv() {
                assert_eq!(place(&nav), None, "selected at {y}");
            }
            assert_eq!(run(&h, read, false), "null", "at {y}");
        }
        drag(&h, 180.);
        h.wait_ask(place);
        assert!(run(&h, read, false).contains(r#""text":"in the shadow""#));
    }

    #[test]
    fn browser_engine_captures_a_page_out_of_view_at_a_size() {
        let port = serve();
        let url = address(&format!("127.0.0.1:{port}/")).unwrap();
        let mut h = Harness::new();
        h.engine.load(Some(&url));
        h.wait_status(None);
        {
            let run = |body: &str, page: bool| {
                futures_lite::future::block_on(h.engine.run(body, page).recv()).unwrap()
            };
            // Chasm's world keeps what it holds from one call to the next, out
            // of the page's sight, and the page lays out without being shown.
            let count = "globalThis.n = (globalThis.n || 0) + 1; return String(n)";
            assert_eq!(run(count, false).as_deref(), Ok("1"));
            assert_eq!(run(count, false).as_deref(), Ok("2"));
            assert_eq!(run("return typeof n", true).as_deref(), Ok("undefined"));
            let size = run("return `${innerWidth}x${innerHeight}`", false).unwrap();
            assert_ne!(size, "0x0");
            // The page's console is kept from the document's start.
            let read = r#"console.warn("careful");
                return window[Symbol.for("chasm.console")](false).entries.map((e) => `${e.level} ${e.text}`).join("|")"#;
            assert!(run(read, true).unwrap().contains("warn careful"));
            let failed = run("await Promise.resolve(); throw new Error('nope')", false);
            assert!(failed.is_err_and(|e| e.contains("nope")));
        }
        let url = address(&format!("127.0.0.1:{port}/fade")).unwrap();
        h.engine.load(Some(&url));
        h.wait_status(None);
        let run =
            |body: &str| futures_lite::future::block_on(h.engine.run(body, false).recv()).unwrap();
        let size = "return `${innerWidth}x${innerHeight}`";
        assert_eq!(run(size).as_deref(), Ok("1280x800"));
        let settle = include_str!("../shell/browser/settle.js");
        for (w, h_, scale, blocks) in [
            (390, 844, 2., [GREEN, GREEN, GREEN]),
            (1440, 900, 1., [WHITE, GREEN, GREEN]),
        ] {
            h.engine.show(w, h_, scale);
            let settled = run(&format!("const args = {{ size: [{w}, {h_}] }};\n{settle}"));
            assert_eq!(settled.as_deref(), Ok(r#"{"ok":true,"text":""}"#));
            let picture = h.freeze().expect("a picture").bitmap;
            h.engine.hide();
            let scale = scale as u32;
            assert!(sized(&picture, w * scale, h_ * scale));
            for (i, colour) in blocks.into_iter().enumerate() {
                let x = (40 * i as u32 + 20) * scale;
                assert!(near(&picture, x, 20 * scale, colour), "block {i} at {w}");
            }
            // It keeps the size, for what is done to it next.
            assert_eq!(run(size), Ok(format!("{w}x{h_}")));
        }
    }

    /// What `chasm browser wait` finds on a page out of view, whose frames
    /// and animations stand still.
    #[test]
    fn browser_engine_tells_what_a_page_out_of_view_shows() {
        let url = address(&format!("127.0.0.1:{}/wait", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.load(Some(&url));
        h.wait_status(None);
        let script = include_str!("../shell/browser/wait.js");
        let look = |args: serde_json::Value| -> serde_json::Value {
            let body = format!("const args = {args};\n{script}");
            let said = futures_lite::future::block_on(h.engine.run(&body, false).recv());
            serde_json::from_str(&said.unwrap().unwrap()).unwrap()
        };
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../shell/browser/wait_cases.json")).unwrap();
        let wrong: Vec<_> = (cases.iter())
            .map(|case| (case, look(case.clone())))
            .filter(|(case, seen)| seen["shows"] != case["shows"] || seen["ok"] != true)
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");

        let start = Instant::now();
        let mut seen = (false, true);
        while seen != (true, false) {
            assert!(start.elapsed() < WAIT, "fading: {seen:?}");
            std::thread::sleep(Duration::from_millis(50));
            seen = (
                look(serde_json::json!({ "text": "faded in" }))["shows"] == true,
                look(serde_json::json!({ "target": "#leaves" }))["shows"] == true,
            );
        }

        let error = look(serde_json::json!({ "target": "p[", "given": 0 }));
        assert_eq!(error["ok"], false, "{error}");
        let error = look(serde_json::json!({ "target": "e7", "given": 3 }));
        assert_eq!(error["ok"], false, "{error}");
        let lost = look(serde_json::json!({ "target": "e2", "given": 3 }));
        assert_eq!(lost["lost"], true, "{lost}");
        let unseen = look(serde_json::json!({ "target": "#none", "why": true }));
        assert!(unseen["unseen"].is_string(), "{unseen}");
        assert_eq!(unseen["complete"], true, "{unseen}");
    }

    /// Presses keys in fields of each kind, with a caret and with a
    /// selection. Each does what it does in a WebKitGTK page on an X11
    /// display, except that Shift-Delete with nothing to cut does nothing:
    /// there WebKit types U+007F.
    #[test]
    fn browser_engine_keys_that_type_nothing_only_move_and_delete() {
        const CARET: &str = "one t|wo six";
        const SELECTION: &str = "one [two] six";
        const START: &str = "|one two six";
        const END: &str = "one two six|";
        let url = address(&format!("127.0.0.1:{}/", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(640, 400, 1.);
        h.engine.load(Some(&url));
        h.wait_status(Some(LOADING));
        h.wait_status(None);
        h.engine.focus(true);
        let run = |script: &str| {
            let answer = futures_lite::future::block_on(h.engine.run(script, true).recv());
            answer.unwrap().unwrap()
        };
        run(
            "document.body.innerHTML = '<input id=input><textarea id=textarea></textarea>' +
                 '<div id=editable contenteditable></div>';
             window.ups = 0;
             addEventListener('keyup', () => ups++);
             return ''",
        );
        // Fills a field with a text whose caret is at `|`, or whose
        // selection is in brackets.
        let set = |id: &str, state: &str| {
            let from = state.find(['|', '[']).unwrap();
            let to = state.find(']').map_or(from, |i| i - 1);
            let text = state.replace(['|', '[', ']'], "");
            run(&format!(
                "const e = document.getElementById('{id}');
                 if (e.isContentEditable) e.textContent = '{text}';
                 else e.value = '{text}';
                 e.focus();
                 if (e.isContentEditable)
                     getSelection().setBaseAndExtent(e.firstChild, {from}, e.firstChild, {to});
                 else e.setSelectionRange({from}, {to});
                 return ''"
            ));
        };
        // Presses and lets go of a key named as in `ctrl-shift-left`, or a
        // character, and waits until the page heard it.
        let press = |name: &str| {
            let mut modifiers = Modifiers::default();
            let mut key = name;
            while let Some((modifier, rest)) = key.split_once('-') {
                match modifier {
                    "shift" => modifiers.shift = true,
                    "ctrl" => modifiers.control = true,
                    "alt" => modifiers.alt = true,
                    _ => panic!("{name}"),
                }
                key = rest;
            }
            let types = key.chars().count() == 1 && !modifiers.control;
            run("ups = 0; return ''");
            for down in [true, false] {
                assert!(
                    h.engine.key(key, types.then_some(key), modifiers, down),
                    "{name}"
                );
            }
            let start = Instant::now();
            while run("return `${ups}`") == "0" {
                assert!(start.elapsed() < WAIT, "the page never heard {name}");
            }
        };
        // A field's text, marked as for `set`.
        let read = |id: &str| {
            run(&format!(
                "const e = document.getElementById('{id}');
                 const at = e.isContentEditable
                     ? [getSelection().anchorOffset, getSelection().focusOffset]
                     : [e.selectionStart, e.selectionEnd];
                 const [from, to] = at.sort((a, b) => a - b);
                 const text = (e.isContentEditable ? e.textContent : e.value)
                     .replaceAll('\\u00a0', ' ');
                 return text.slice(0, from) + (from == to ? '|'
                     : '[' + text.slice(from, to) + ']') + text.slice(to)"
            ))
        };

        // What each key leaves of the caret's text, and of the selection's.
        let mut keys = vec![
            ("left", "one |two six", "one |two six"),
            ("right", "one tw|o six", "one two| six"),
            ("up", START, START),
            ("down", END, END),
            ("home", START, START),
            ("end", END, END),
            ("delete", "one t|o six", "one | six"),
            ("backspace", "one |wo six", "one | six"),
            ("shift-left", "one [t]wo six", "one [tw]o six"),
            ("shift-right", "one t[w]o six", "one [two ]six"),
            ("shift-up", "[one t]wo six", "[one ]two six"),
            ("shift-down", "one t[wo six]", "one [two six]"),
            ("shift-home", "[one t]wo six", "[one ]two six"),
            ("shift-end", "one t[wo six]", "one [two six]"),
            // Cut.
            ("shift-delete", CARET, "one | six"),
            ("shift-backspace", "one |wo six", "one | six"),
            ("ctrl-left", "one |two six", "one |two six"),
            ("ctrl-right", "one two| six", END),
            ("ctrl-home", START, START),
            ("ctrl-end", END, END),
            ("ctrl-delete", "one t| six", "one | six"),
            ("ctrl-backspace", "one |wo six", "one | six"),
            ("ctrl-shift-left", "one [t]wo six", "one |two six"),
            ("ctrl-shift-right", "one t[wo] six", "one [two six]"),
            ("ctrl-shift-home", "[one t]wo six", "[one ]two six"),
            ("ctrl-shift-end", "one t[wo six]", "one [two six]"),
            ("ctrl-shift-delete", "one t|", "one | six"),
            ("ctrl-shift-backspace", "|wo six", "one | six"),
            ("ctrl-a", "[one two six]", "[one two six]"),
            ("ctrl-shift-a", START, START),
            ("ctrl-x", CARET, "one | six"),
            ("x", "one tx|wo six", "one x| six"),
            ("é", "one té|wo six", "one é| six"),
            ("€", "one t€|wo six", "one €| six"),
            // Its keysym ends in the 16 bits of Backspace's.
            ("（", "one t（|wo six", "one （| six"),
        ];
        // No shortcut has Alt, and these have none with Shift or Control.
        let inert: Vec<String> = [
            "left",
            "right",
            "up",
            "down",
            "home",
            "end",
            "pageup",
            "pagedown",
            "delete",
            "backspace",
            "insert",
            "escape",
            "f1",
            "f5",
            "f7",
            "f10",
            "f12",
            "x",
        ]
        .iter()
        .flat_map(|key| ["alt-", "alt-shift-", "ctrl-alt-"].map(|m| format!("{m}{key}")))
        .chain(
            ["escape", "f1", "f5", "f7", "f10", "f12"]
                .iter()
                .flat_map(|key| ["", "shift-", "ctrl-"].map(|m| format!("{m}{key}"))),
        )
        .collect();
        for key in &inert {
            set("input", SELECTION);
            press(key);
            assert_eq!(read("input"), SELECTION, "{key}");
        }
        // Turns typing over text on, and off again with the selection.
        keys.push(("insert", CARET, SELECTION));
        for id in ["input", "textarea", "editable"] {
            for (from, selected) in [(CARET, false), (SELECTION, true)] {
                for &(key, caret, selection) in &keys {
                    set(id, from);
                    press(key);
                    let want = if selected { selection } else { caret };
                    assert_eq!(read(id), want, "{key} in {id} from {from}");
                }
                // An input has one line, and no page to move by.
                for (key, want) in [("pageup", START), ("pagedown", END)] {
                    set(id, from);
                    press(key);
                    let want = if id == "input" { from } else { want };
                    assert_eq!(read(id), want, "{key} in {id} from {from}");
                }
                for key in ["tab", "shift-tab"] {
                    set(id, from);
                    press(key);
                    let left = run("return document.activeElement.id");
                    assert_ne!(left, id, "{key} leaves {id}");
                    let text = read(id).replace(['|', '[', ']'], "");
                    assert_eq!(text, "one two six", "{key} in {id}");
                }
            }
            // What Shift-Delete cut comes back with each way to paste.
            for paste in ["shift-insert", "ctrl-v", "ctrl-shift-v"] {
                set(id, SELECTION);
                press("shift-delete");
                press(paste);
                let start = Instant::now();
                while read(id) != "one two| six" {
                    assert!(start.elapsed() < WAIT, "{paste}: {}", read(id));
                }
            }
            // Keys after GTK's shortcut for a character's code still type.
            set(id, CARET);
            press("ctrl-shift-u");
            press("1");
            assert_eq!(read(id), "one t1|wo six", "{id}");
        }

        // Copying selected page text and cutting in a field both send the text
        // out of Broadway's private clipboard, while text placed from the host
        // pastes in without echoing back.
        let wait_clipboard = |want: &str| {
            let start = Instant::now();
            loop {
                while let Ok(nav) = h.nav.try_recv() {
                    if nav == Nav::Clipboard(want.into()) {
                        return;
                    }
                }
                assert!(start.elapsed() < WAIT, "expected clipboard {want:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        run("const p = document.createElement('p');
             p.textContent = 'page words';
             document.body.appendChild(p);
             document.activeElement.blur();
             const r = document.createRange();
             r.selectNodeContents(p);
             getSelection().removeAllRanges();
             getSelection().addRange(r);
             return ''");
        press("ctrl-c");
        wait_clipboard("page words");

        set("input", SELECTION);
        press("ctrl-x");
        wait_clipboard("two");

        while h.nav.try_recv().is_ok() {}
        h.engine.set_clipboard("from host");
        set("input", SELECTION);
        press("ctrl-v");
        let start = Instant::now();
        while read("input") != "one from host| six" {
            assert!(start.elapsed() < WAIT, "paste: {}", read("input"));
        }
        while let Ok(nav) = h.nav.try_recv() {
            assert_ne!(
                nav,
                Nav::Clipboard("from host".into()),
                "host clipboard must not echo back"
            );
        }
        // Undo and redo in the field.
        press("ctrl-z");
        let start = Instant::now();
        while read("input") != SELECTION {
            assert!(start.elapsed() < WAIT, "undo: {}", read("input"));
        }
        press("ctrl-shift-z");
        let start = Instant::now();
        while read("input") != "one from host| six" {
            assert!(start.elapsed() < WAIT, "redo: {}", read("input"));
        }
    }

    /// The page's dialogs and file requests wait for chasm-app, which
    /// answers them OK, with a prompt's text, or Cancel, and gives files.
    #[test]
    fn browser_engine_hands_dialogs_and_file_requests_to_chasm() {
        let url = address(&format!("127.0.0.1:{}/dialog", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(300, 200, 1.);
        h.engine.load(Some(&url));
        h.wait_status(None);
        h.wait_frame("the page", |b| near(b, 50, 20, BLUE));
        let title = |h: &Harness| {
            futures_lite::future::block_on(h.engine.run("return document.title", true).recv())
                .unwrap()
                .unwrap()
        };
        let dialog = |nav: &Nav| match nav {
            Nav::Dialog {
                id,
                kind,
                message,
                default,
            } => Some((*id, *kind, message.clone(), default.clone())),
            _ => None,
        };
        for (ok, text, want) in [
            (true, "typed", r#"[true,"typed"]"#),
            (false, "", "[false,null]"),
        ] {
            h.click(50., 20.);
            let (id, kind, message, _) = h.wait_ask(dialog);
            assert_eq!((kind, message.as_str()), (DialogKind::Alert, "hello"));
            h.engine.answer(id, None);
            let (id, kind, message, _) = h.wait_ask(dialog);
            assert_eq!((kind, message.as_str()), (DialogKind::Confirm, "sure?"));
            h.engine.answer(id, ok.then_some(""));
            let (id, kind, message, default) = h.wait_ask(dialog);
            assert_eq!(
                (kind, message.as_str(), default.as_str()),
                (DialogKind::Prompt, "name?", "def")
            );
            h.engine.answer(id, ok.then_some(text));
            let start = Instant::now();
            while title(&h) != want {
                assert!(start.elapsed() < WAIT, "title {}", title(&h));
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        // A file request cancelled leaves the input empty; one answered
        // gives the page the file to read.
        let files = |nav: &Nav| match nav {
            Nav::Files { id, multiple } => Some((*id, *multiple)),
            _ => None,
        };
        h.click(50., 75.);
        let (id, multiple) = h.wait_ask(files);
        assert!(!multiple);
        h.engine.choose(id, &[]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "from disk").unwrap();
        h.click(50., 75.);
        let (id, _) = h.wait_ask(files);
        h.engine.choose(id, &[path.to_str().unwrap()]);
        let start = Instant::now();
        while title(&h) != "note.txt:from disk" {
            assert!(start.elapsed() < WAIT, "title {}", title(&h));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn browser_engine_follows_the_pane() {
        let port = serve();
        let still = address(&format!("127.0.0.1:{port}/still")).unwrap();
        let store = address(&format!("127.0.0.1:{port}/store")).unwrap();
        let mut h = Harness::new();
        // Nothing opens without an address.
        h.engine.load(None);
        assert!(!h.engine.has_page());

        // Focus given before the page shows still reaches it.
        h.engine.focus(true);
        h.engine.load(Some(&still));
        h.engine.show(200, 100, 1.);
        h.wait_status(None);
        h.wait_frame("the focused page", |b| near(b, 150, 50, MAGENTA));

        // A pane that shows the page on every paint gets no new frames
        // from a page that doesn't change.
        std::thread::sleep(Duration::from_millis(300));
        h.engine.take_frame();
        let mut frames = 0;
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(250) {
            h.engine.show(200, 100, 1.);
            frames += usize::from(h.engine.take_frame().is_some());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(frames, 0, "frames from a still page");

        // A beforeunload handler doesn't hold the page.
        h.click(50., 20.);
        h.wait_status(Some(LOADING));
        h.wait_status(None);
        assert_eq!(h.engine.url().as_deref(), Some(store.as_str()));

        // A page that empties itself is refused, and a reload brings it
        // back.
        h.engine.load(Some(&still));
        h.wait_status(None);
        h.click(50., 75.);
        h.wait_status(Some("Only local web pages can open here."));
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(h.engine.url().as_deref(), Some(still.as_str()));
        assert!(h.freeze().is_none(), "nothing local to freeze");
        h.engine.load(None);
        h.wait_status(None);
        assert!(h.freeze().is_some(), "the page is back");

        // Focus asked for while hidden goes with the next hide.
        h.engine.hide();
        h.engine.focus(true);
        h.engine.hide();
        h.engine.load(Some(&still));
        h.engine.show(200, 100, 1.);
        h.wait_status(None);
        h.wait_frame("the unfocused page", |b| near(b, 150, 50, GREEN));
    }

    #[test]
    fn browser_engine_goes_back_and_forward_and_hands_over_new_windows() {
        let port = serve();
        let open = address(&format!("127.0.0.1:{port}/open")).unwrap();
        let still = address(&format!("127.0.0.1:{port}/still")).unwrap();
        let mut h = Harness::new();
        h.engine.load(Some(&open));
        h.engine.show(200, 200, 1.);
        h.wait_status(None);
        h.wait_frame("the page of links", |b| near(b, 150, 50, GREEN));

        // Each click hands its address over, and the page stays.
        h.click(50., 20.);
        h.wait_nav(Nav::Open(format!("http://127.0.0.1:{port}/still")));
        h.click(50., 70.);
        h.wait_nav(Nav::Open("https://example.test/x".into()));
        h.click(50., 120.);
        h.wait_nav(Nav::Open(format!("http://127.0.0.1:{port}/fine")));
        // The window opened as the page loaded, with no click, isn't.
        let store = format!("http://127.0.0.1:{port}/store");
        assert!(!h.navs.contains(&Nav::Open(store)), "{:?}", h.navs);
        assert_eq!(h.engine.url().as_deref(), Some(open.as_str()));

        // Another page makes one to go back to, and back makes one to go
        // forward to.
        h.engine.load(Some(&still));
        h.wait_status(None);
        h.wait_nav(Nav::History {
            back: true,
            forward: false,
        });
        h.engine.go(false);
        h.wait_nav(Nav::History {
            back: false,
            forward: true,
        });
        h.wait_status(None);
        assert_eq!(h.engine.url().as_deref(), Some(open.as_str()));
        h.engine.go(true);
        h.wait_nav(Nav::History {
            back: true,
            forward: false,
        });
        h.wait_status(None);
        assert_eq!(h.engine.url().as_deref(), Some(still.as_str()));
    }

    /// The rules of a server whose `forwarded` ports, of the server and
    /// here, are open.
    fn rules(forwarded: &[(u16, u16)]) -> String {
        let forwarded = (forwarded.iter())
            .map(|&(remote, local)| chasm_client::tunnel::Forwarded { remote, local })
            .collect();
        crate::remote_ports::ServerPorts {
            server: "build-box".into(),
            forwarded,
        }
        .rules()
    }

    #[test]
    fn browser_engine_keeps_a_page_to_the_ports_its_rules_allow() {
        let (page, other) = (serve(), serve());
        let still = address(&format!("127.0.0.1:{page}/still")).unwrap();
        let elsewhere = format!("http://127.0.0.1:{other}/still");
        let mut h = Harness::new();
        h.engine.guard(&rules(&[(page, page)]));
        h.engine.load(Some(&still));
        h.engine.show(200, 100, 1.);
        h.wait_status(None);

        let reaches = |h: &Harness| {
            let script = format!(
                "return await fetch('{elsewhere}', {{mode: 'no-cors'}}).then(() => 'reached', \
                 () => 'blocked')"
            );
            let answer = h.engine.run(&script, true);
            format!(
                "{:?}",
                futures_lite::future::block_on(answer.recv()).unwrap()
            )
        };
        assert!(reaches(&h).contains("blocked"));
        h.wait_nav(Nav::Called(other));

        // Every way to call is told of, and looks as it did to the page.
        let calls = include_str!("../shell/browser/calls_test.js");
        let answer = h.engine.run(calls, true);
        let answer = futures_lite::future::block_on(answer.recv()).unwrap();
        assert_eq!(answer.as_deref(), Ok("ok"));
        for port in 40001..=40007 {
            h.wait_nav(Nav::Called(port));
        }

        // It says where it was going, and stays.
        let go = format!("location.href = '{elsewhere}'; return 1");
        let _ = futures_lite::future::block_on(h.engine.run(&go, true).recv());
        h.wait_nav(Nav::Moved {
            url: elsewhere.clone(),
            sent: false,
        });
        assert_eq!(h.engine.url().as_deref(), Some(still.as_str()));

        // The port opens to the page that is loaded.
        h.engine.guard(&rules(&[(page, page), (other, other)]));
        let start = Instant::now();
        while !reaches(&h).contains("reached") {
            assert!(start.elapsed() < WAIT, "still blocked");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn browser_engine_pages_without_a_store_keep_no_data_and_restart() {
        let store = address(&format!("127.0.0.1:{}/store", serve())).unwrap();
        let open = |h: &mut Harness, address: Option<&BrowserUrl>, want: [u8; 3]| {
            h.engine.load(address);
            h.wait_status(None);
            h.wait_frame("the stored state", |b| near(b, 10, 10, want));
        };
        let mut a = Harness::new();
        a.engine.show(200, 100, 1.);
        open(&mut a, Some(&store), GREEN);
        open(&mut a, None, RED);

        let mut b = Harness::new();
        b.engine.show(200, 100, 1.);
        open(&mut b, Some(&store), GREEN);

        let (pid, _) = a.helper();
        // SAFETY: signals the helper this test started.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        a.wait_status(Some("Page stopped. Reload to try again."));
        assert!(!a.engine.has_page());
        assert!(a.freeze().is_none());
        open(&mut a, None, GREEN);
        assert!(a.engine.has_page());
    }

    /// The shared memory that `pid` and the processes under it have mapped,
    /// by the names in their maps.
    fn shared_memory(pid: u32) -> Vec<String> {
        let mut ids: Vec<_> = descendants(pid).into_iter().map(|(id, _)| id).collect();
        ids.push(pid);
        let mut found: Vec<_> = (ids.iter())
            .filter_map(|id| std::fs::read_to_string(format!("/proc/{id}/maps")).ok())
            .flat_map(|maps| {
                (maps.lines())
                    .filter_map(|line| line.find('/').map(|at| line[at..].to_owned()))
                    .filter(|name| name.starts_with("/dev/shm/") || name.starts_with("/memfd:"))
                    .collect::<Vec<_>>()
            })
            .collect();
        found.sort();
        found.dedup();
        found
    }

    #[test]
    fn browser_engine_leaves_no_shared_memory_behind() {
        let url = address(&format!("127.0.0.1:{}/scheme", serve())).unwrap();
        for kill in [false, true] {
            let mut h = Harness::new();
            h.engine.show(200, 100, 1.);
            h.engine.load(Some(&url));
            h.wait_status(None);
            h.engine.show(300, 200, 1.);
            h.wait_frame("the page resized", |b| sized(b, 300, 200));
            let (pid, dir) = h.helper();
            let memory = shared_memory(pid);
            assert!(
                memory.iter().any(|name| name.contains("bdw-")),
                "no broadway surface in {memory:?}"
            );
            if kill {
                // SAFETY: signals the helper this test started.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                h.wait_status(Some("Page stopped. Reload to try again."));
            }
            drop(h);
            let start = Instant::now();
            while dir.exists() && start.elapsed() < WAIT {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!dir.exists(), "helper left behind");
            let left: Vec<_> = (memory.iter())
                .filter(|name| name.starts_with("/dev/shm/") && Path::new(name).exists())
                .collect();
            assert!(left.is_empty(), "killed: {kill}, left {left:?}");
        }
    }

    /// Two pages of one store and one of another, through a sign-in, every
    /// page closing and clearing.
    #[test]
    fn browser_engine_pages_of_a_store_share_a_sign_in_until_cleared() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (ours, theirs) = (tmp.path().join("a/site"), tmp.path().join("b/site"));
        let port = serve();
        let at = |path: &str| address(&format!("127.0.0.1:{port}{path}")).unwrap();
        let page = |dir: &Path| {
            let h = Harness::new();
            h.engine.keep_in(Some(dir.to_owned()));
            h.engine.show(200, 100, 1.);
            h
        };
        let shows = |h: &mut Harness, path: &str, want: [u8; 3]| {
            h.engine.load(Some(&at(path)));
            h.wait_status(None);
            h.wait_frame(path, |b| near(b, 100, 50, want));
        };
        let (mut a, mut b, mut c) = (page(&ours), page(&ours), page(&theirs));
        shows(&mut b, "/private", RED);
        shows(&mut c, "/login", BLUE);
        shows(&mut c, "/private", GREEN);
        shows(&mut a, "/private", RED);
        shows(&mut a, "/store", GREEN);
        shows(&mut a, "/login", BLUE);
        shows(&mut b, "/private", GREEN);
        shows(&mut b, "/store", RED);
        assert_eq!(a.helper(), b.helper());
        assert_ne!(a.helper(), c.helper());

        // One page closing leaves the other as it was.
        let (pid, _) = a.helper();
        a.engine.close();
        shows(&mut b, "/private", GREEN);
        assert_eq!(b.helper().0, pid);

        // With every page closed the helper ends; the next takes up what
        // it left.
        b.engine.close();
        shows(&mut a, "/private", GREEN);
        assert_ne!(a.helper().0, pid);
        shows(&mut a, "/store", RED);
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&ours), 0o700);
        assert_eq!(mode(&ours.join("session-cookies")), 0o600);

        // Clearing ends the open pages; those that load meanwhile wait.
        shows(&mut b, "/private", GREEN);
        a.engine.close();
        b.engine.close();
        let cleared = clear(&ours);
        shows(&mut a, "/private", RED);
        shows(&mut b, "/store", GREEN);
        cleared.recv_blocking().unwrap().unwrap();
        assert!(!ours.with_extension("cleared").exists());
        shows(&mut c, "/private", GREEN);
    }

    const SPINNING: &str = r#"<!doctype html><html><head><style>
html, body { margin: 0; background: rgb(255, 255, 255); }
#static { position: absolute; left: 20px; top: 20px; width: 120px; height: 40px;
          background: rgb(0, 0, 255); border: 0; }
#spinner { position: absolute; left: 200px; top: 20px; width: 20px; height: 20px;
           background: rgb(255, 0, 0); animation: working 1.1s linear infinite; }
@keyframes working { from { transform: rotate(0deg); } to { transform: rotate(1turn); } }
</style></head><body>
<button id="static"></button>
<div id="spinner"></div>
<script>
let angle = 0;
setInterval(() => {
    angle = (angle + 17) % 360;
    spinner.style.transform = `rotate(${angle}deg)`;
}, 4);
</script>
</body></html>"#;

    #[test]
    fn browser_engine_freezes_page_with_spinning_icon() {
        let url = address(&format!("127.0.0.1:{}/spinning", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(640, 400, 1.);
        h.engine.load(Some(&url));
        h.wait_status(None);
        h.wait_frame("the spinning page", |b| near(b, 80, 40, BLUE));

        // Several freezes in a row all succeed despite the rotating icon,
        // keeping the static button in the layout.
        for _ in 0..30 {
            let capture = h.freeze().expect("a frozen page with a spinning icon");
            assert!(near(&capture.bitmap, 80, 40, BLUE));
            let layout: serde_json::Value = serde_json::from_str(&capture.layout).unwrap();
            let elements = layout["elements"].as_array().unwrap();
            assert!(
                elements
                    .iter()
                    .any(|el| el["bounds"] == serde_json::json!([20, 20, 120, 40])),
                "static button missing: {elements:?}"
            );
        }
    }

    const FIND_PAGE: &str = r#"<!doctype html><html><head><style>
html, body { margin: 0; font: 16px sans-serif; }
.spacer { height: 1400px; }
</style></head><body>
<p id="top">Needle one</p>
<div class="spacer"></div>
<p id="mid">needle two</p>
<div class="spacer"></div>
<p id="bot">NEEDLE three</p>
</body></html>"#;

    #[test]
    fn browser_engine_finds_steps_and_clears_in_the_page() {
        let url = address(&format!("127.0.0.1:{}/find", serve())).unwrap();
        let mut h = Harness::new();
        h.engine.show(400, 300, 1.);
        h.engine.load(Some(&url));
        h.wait_status(None);

        let wait_found = |h: &mut Harness| -> (bool, u32, bool) {
            let start = Instant::now();
            loop {
                let left = WAIT.saturating_sub(start.elapsed());
                assert!(!left.is_zero(), "timed out waiting for Nav::Found");
                if let Nav::Found {
                    matched,
                    total,
                    capped,
                } = h.nav.recv_blocking().unwrap()
                {
                    return (matched, total, capped);
                }
            }
        };

        // Initial search finds all 3 case-insensitive matches.
        h.engine.find("needle", 1000);
        assert_eq!(wait_found(&mut h), (true, 3, false));
        let top_y: f64 = h
            .engine
            .run("return String(window.scrollY)", true)
            .recv_blocking()
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!(top_y < 100., "first match should be near top, got {top_y}");

        // Next match scrolls down to the middle match.
        h.engine.find_step(true);
        assert_eq!(wait_found(&mut h), (true, 3, false));
        let mid_y: f64 = h
            .engine
            .run("return String(window.scrollY)", true)
            .recv_blocking()
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!(mid_y > 800., "second match should scroll down, got {mid_y}");

        // Previous match scrolls back up.
        h.engine.find_step(false);
        assert_eq!(wait_found(&mut h), (true, 3, false));
        let back_y: f64 = h
            .engine
            .run("return String(window.scrollY)", true)
            .recv_blocking()
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            back_y < 100.,
            "previous match should scroll back up, got {back_y}"
        );

        // Query with no matches reports matched=false.
        h.engine.find("nonexistent-xyz", 1000);
        assert_eq!(wait_found(&mut h), (false, 0, false));

        // Capped match count reports capped=true at the cap.
        h.engine.find("needle", 2);
        assert_eq!(wait_found(&mut h), (true, 2, true));

        // Clearing find does not modify the DOM.
        h.engine.find_clear();
        let paragraphs: usize = h
            .engine
            .run("return String(document.querySelectorAll('p').length)", true)
            .recv_blocking()
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(paragraphs, 3);
    }
}
