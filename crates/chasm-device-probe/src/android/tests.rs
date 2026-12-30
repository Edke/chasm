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
