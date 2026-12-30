use super::*;
use chasm_protocol::{DeviceInspection, SourceCertainty};
use serde_json::json;
use std::{fs, time::UNIX_EPOCH};

fn inspect(files: &[(&str, &str)], views: serde_json::Value) -> DeviceInspection {
    let root = tempfile::tempdir().unwrap();
    for (name, text) in files {
        let path = root.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let raw =
        serde_json::from_value(json!({"density":2,"windows":[{"offset":[8,12],"views":views}]}))
            .unwrap();
    let (parts, notes) =
        AndroidResolver::default().resolve(root.path(), &raw, &[], Some(UNIX_EPOCH), |s| {
            s.replace("secret", "***")
        });
    DeviceInspection {
        parts,
        notes,
        ..Default::default()
    }
}

#[test]
fn material_leaf_keeps_the_app_call_and_its_caller() {
    let screen = inspect(
        &[
            (
                "one/Screen.kt",
                "package app.one\nfun Home() {\n Details()\n}\nfun Details() {\n Button()\n}",
            ),
            ("two/Screen.kt", "package app.two\nfun Details() {}"),
        ],
        json!([{"class":"AndroidComposeView","compose":[
            {"source_info":"C(Home)2@30L7:Screen.kt#d5d8tj"},
            {"parent":0,"source_info":"C(Details):Screen.kt#d5d8tj"},
            {"parent":1,"source_info":"5@52L6"},
            {"parent":2,"source_info":"C(Button)55@200:Button.kt#uh7d8r"},
            {"parent":3,"source_info":"C(Surface)12@300:Surface.kt#uh7d8r",
             "frame":[20,40,120,80],"draws":true},
            {"parent":4,"source_info":"C(Text):Text.kt#uh7d8r",
             "frame":[30,50,40,20],"draws":true,"text":"secret\nlabel"}
        ]}]),
    );
    let leaf = &screen.parts[screen.at(16., 26.).unwrap()];
    assert_eq!(leaf.text.as_deref(), Some("*** label"));
    assert_eq!(leaf.frame, [15., 25., 20., 10.]);
    let source = leaf.source.as_ref().unwrap();
    assert_eq!(source.at.to_string(), "one/Screen.kt:6");
    assert_eq!(source.view.as_deref(), Some("Details"));
    assert_eq!(source.declared.as_ref().unwrap().line, Some(5));
    assert_eq!(source.callers[0].line, Some(3));
    assert_eq!(source.certainty, SourceCertainty::Line);
    assert!(source.edited);
}

#[test]
fn included_layout_restarts_positions_and_owners_resolve_without_xml() {
    let screen = inspect(
        &[
            (
                "res/layout/activity_main.xml",
                "<FrameLayout>\n<include layout=\"@layout/row_item\"/>\n</FrameLayout>",
            ),
            ("res/layout-land/row_item.xml", "<LinearLayout/>"),
            (
                "res/layout/row_item.xml",
                r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
<Button/>
<Button/>
<TextView android:id="@+id/secret"/>
</LinearLayout>"#,
            ),
            (
                "Host.java",
                "package app;\nclass Host {\n static class Row {}\n}",
            ),
            ("Page.kt", "package app\n// class Page\nclass Page"),
        ],
        json!([
            {"class":"FrameLayout","layout":"activity_main"},
            {"parent":0,"class":"LinearLayout","layout":"row_item"},
            {"parent":1,"class":"Button","layout":"row_item"},
            {"parent":1,"class":"android.widget.Button","layout":"row_item"},
            {"parent":1,"class":"Widget","layout":"row_item","id":"secret","activity":"app.Host"},
            {"parent":0,"class":"app.Host$Row"},
            {"parent":0,"class":"Button","fragment":"app.Page","activity":"app.Host"}
        ]),
    );
    let source = |i: usize| screen.parts[i].source.as_ref().unwrap();
    assert_eq!(source(3).at.to_string(), "res/layout/row_item.xml:3");
    assert_eq!(source(4).at.line, Some(4));
    assert_eq!(source(4).callers[0].line, Some(2));
    assert_eq!(screen.parts[4].identifier.as_deref(), Some("***"));
    assert_eq!(source(5).at.to_string(), "Host.java:3");
    assert_eq!(source(6).at.to_string(), "Page.kt:3");
    assert_eq!(source(6).certainty, SourceCertainty::File);
}

#[test]
fn embedded_agent_selects_supported_abis_with_elf_header() {
    let arm64 = agent_for_abi("arm64-v8a").expect("arm64-v8a agent");
    let x86_64 = agent_for_abi("x86_64\n").expect("x86_64 agent");
    assert!(arm64.starts_with(b"\x7fELF"));
    assert!(x86_64.starts_with(b"\x7fELF"));
    assert_ne!(arm64, x86_64);
    assert!(agent_for_abi("armeabi-v7a").is_none());

    let a = socket_token();
    let b = socket_token();
    assert!(a.starts_with("chasm-probe-"));
    assert_ne!(a, b);
    assert_eq!(
        attach_arg("/data/user/0/app/code_cache/libchasm_probe.so", &a),
        format!("/data/user/0/app/code_cache/libchasm_probe.so={a}")
    );
}

#[test]
fn hello_and_snap_frame_over_loopback_tcp() {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            match line.as_str() {
                "HELLO\n" => stream.write_all(b"OK\n").unwrap(),
                "SNAP\n" => {
                    let body = serde_json::to_vec(&json!({
                        "app": "com.example.demo",
                        "density": 2.0,
                        "width": 1080,
                        "height": 2400,
                        "compose_enabled": true,
                        "windows": [{
                            "offset": [0, 0],
                            "views": [{
                                "class": "android.widget.Button",
                                "id": "submit",
                                "layout": "activity_main",
                                "frame": [10, 20, 100, 40],
                                "draws": true,
                                "text": "Go"
                            }]
                        }]
                    }))
                    .unwrap();
                    stream.write_all(&body).unwrap();
                }
                _ => {}
            }
        }
    });

    hello_tcp(port, Duration::from_secs(2)).unwrap();
    let screen = snap_tcp(port, Duration::from_secs(2)).unwrap();
    assert_eq!(screen.app, "com.example.demo");
    assert!(screen.compose_enabled);
    assert_eq!(screen.windows.len(), 1);
    assert_eq!(screen.windows[0].views[0].id.as_deref(), Some("submit"));

    // Third connection: send SNAP to a handler that sends invalid JSON?
    // Instead test closed/empty response via a second tiny listener.
    let _ = std::net::TcpStream::connect(("127.0.0.1", port));
    server.join().unwrap();

    // Closed port returns Absent.
    assert_eq!(
        hello_tcp(port, Duration::from_millis(200)),
        Err(crate::Unread::Absent)
    );

    // Empty reply after reading command returns Busy.
    let empty_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let empty_port = empty_listener.local_addr().unwrap().port();
    let t = thread::spawn(move || {
        let (s, _) = empty_listener.accept().unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        let _ = r.read_line(&mut line);
    });
    assert_eq!(
        snap_tcp(empty_port, Duration::from_secs(1)).unwrap_err(),
        crate::Unread::Busy
    );
    t.join().unwrap();
}
