use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use super::*;
use crate::adapters::{Claude, Pi};
use crate::{Harness, Role};

fn line(text: &str) -> String {
    format!(r#"{{"type":"user","sessionId":"s","message":{{"content":"{text}"}}}}"#) + "\n"
}

fn src(path: PathBuf, harness: Harness) -> Source {
    Source {
        harness,
        path,
        compressed: false,
        native_id: None,
    }
}

fn step(s: &Source, a: &dyn Adapter, prev: Option<&Cursor>) -> (Plan, Vec<String>, Cursor) {
    let stat = Stat::of(&s.path).unwrap();
    let plan = plan(s, a, &stat, prev).unwrap();
    let (parsed, cursor) = read(s, a, &stat, plan, prev).unwrap();
    let texts = parsed.items.iter().map(|i| i.text.clone()).collect();
    (plan, texts, cursor)
}

fn append(path: &std::path::Path, text: &str) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

#[test]
fn a_last_line_without_newline_counts_once_it_is_whole_json() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("s.jsonl");
    fs::write(&path, line("one").trim_end()).unwrap();
    let a = Claude::at(PathBuf::new());
    let s = src(path.clone(), Harness::Claude);
    let (_, t0, c0) = step(&s, &a, None);
    assert_eq!(t0, ["one"]);
    append(&path, &format!("\n{}", line("two")));
    let (plan1, t1, _) = step(&s, &a, Some(&c0));
    assert_eq!((plan1, t1), (Plan::Append, vec!["two".into()]));
}

#[test]
fn rewrites_and_truncations_read_the_whole_file_again() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("s.jsonl");
    fs::write(&path, line("one") + &line("two")).unwrap();
    let a = Claude::at(PathBuf::new());
    let s = src(path.clone(), Harness::Claude);
    let (_, _, c0) = step(&s, &a, None);

    // Same length, different bytes, in place.
    fs::write(&path, line("uno") + &line("two") + &line("three")).unwrap();
    let (plan1, t1, c1) = step(&s, &a, Some(&c0));
    assert_eq!(plan1, Plan::Replace);
    assert_eq!(t1, ["uno", "two", "three"]);

    fs::write(&path, line("one")).unwrap();
    let (plan2, t2, _) = step(&s, &a, Some(&c1));
    assert_eq!((plan2, t2), (Plan::Replace, vec!["one".into()]));
}

#[test]
fn a_middle_edit_then_growth_is_caught_where_files_are_rewritten_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("p.jsonl");
    let msg = |t: &str| {
        format!(r#"{{"type":"message","message":{{"role":"user","content":"{t}"}}}}"#) + "\n"
    };
    // Long enough that the middle is outside both hashed windows.
    let pad: String = (0..400).map(|i| msg(&format!("pad{i:04}"))).collect();
    fs::write(&path, pad.clone() + &msg("middle") + &pad).unwrap();
    let pi = Pi::at(PathBuf::new());
    let s = src(path.clone(), Harness::Pi);
    let (_, _, c0) = step(&s, &pi, None);
    fs::write(&path, pad.clone() + &msg("MIDDLE") + &pad + &msg("new")).unwrap();
    let (plan1, t1, _) = step(&s, &pi, Some(&c0));
    assert_eq!(plan1, Plan::Replace);
    assert!(t1.contains(&"MIDDLE".to_owned()));
}

#[test]
fn compressed_files_are_read_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("r.jsonl.zst");
    let body = r#"{"type":"session_meta","payload":{"id":"c","cwd":"/c"}}
{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"zipped"}]}}"#;
    fs::write(&path, zstd::encode_all(body.as_bytes(), 3).unwrap()).unwrap();
    let a = crate::adapters::Codex::at(PathBuf::new());
    let s = Source {
        harness: Harness::Codex,
        path: path.clone(),
        compressed: true,
        native_id: None,
    };
    let stat = Stat::of(&path).unwrap();
    let (parsed, cursor) = read(&s, &a, &stat, Plan::Replace, None).unwrap();
    assert_eq!(parsed.native_id.as_deref(), Some("c"));
    assert_eq!(parsed.items[0].role, Role::User);
    assert_eq!(parsed.items[0].text, "zipped");
    assert_eq!(plan(&s, &a, &stat, Some(&cursor)).unwrap(), Plan::Unchanged);
}

#[test]
fn plan_and_read_matches_plan_then_read_across_appends_and_rewrites() {
    let tmp = tempfile::tempdir().unwrap();
    let msg = |t: &str| {
        format!(r#"{{"type":"message","message":{{"role":"user","content":"{t}"}}}}"#) + "\n"
    };
    let pi = Pi::at(PathBuf::new());
    let path = tmp.path().join("pi.jsonl");
    let s = src(path.clone(), Harness::Pi);

    // Start smaller than WINDOW, then grow past 2*WINDOW across appends.
    fs::write(&path, msg("first")).unwrap();
    let stat0 = Stat::of(&path).unwrap();
    let (p0, out0) = plan_and_read(&s, &pi, &stat0, None).unwrap();
    let (_, c0_ref) = read(&s, &pi, &stat0, Plan::Replace, None).unwrap();
    let (parsed0, c0) = out0.unwrap();
    assert_eq!(p0, Plan::Replace);
    assert_eq!(c0, c0_ref);
    assert_eq!(parsed0.items.len(), 1);

    let pad: String = (0..400).map(|i| msg(&format!("pad{i:04}"))).collect();
    append(&path, &(pad.clone() + &msg("middle") + &pad));
    let stat1 = Stat::of(&path).unwrap();
    let (p1, out1) = plan_and_read(&s, &pi, &stat1, Some(&c0)).unwrap();
    let (_, c1_ref) = read(&s, &pi, &stat1, Plan::Append, Some(&c0)).unwrap();
    let (_, c1) = out1.unwrap();
    assert_eq!(p1, Plan::Append);
    assert_eq!(c1, c1_ref);

    // Unchanged fast-path.
    assert_eq!(
        plan_and_read(&s, &pi, &stat1, Some(&c1)).unwrap(),
        (Plan::Unchanged, None)
    );

    // Another small append past WINDOW.
    append(&path, &msg("tail"));
    let stat2 = Stat::of(&path).unwrap();
    let (p2, out2) = plan_and_read(&s, &pi, &stat2, Some(&c1)).unwrap();
    let (_, c2_ref) = read(&s, &pi, &stat2, Plan::Append, Some(&c1)).unwrap();
    let (parsed2, c2) = out2.unwrap();
    assert_eq!(p2, Plan::Append);
    assert_eq!(c2, c2_ref);
    assert_eq!(parsed2.items.len(), 1);
    assert_eq!(parsed2.items[0].text, "tail");

    // In-place middle edit followed by growth triggers Replace.
    fs::write(
        &path,
        msg("first") + &pad + &msg("MIDDLE") + &pad + &msg("tail") + &msg("extra"),
    )
    .unwrap();
    let stat3 = Stat::of(&path).unwrap();
    let (p3, out3) = plan_and_read(&s, &pi, &stat3, Some(&c2)).unwrap();
    let (parsed3, _) = out3.unwrap();
    assert_eq!(p3, Plan::Replace);
    assert!(parsed3.items.iter().any(|i| i.text == "MIDDLE"));
}
