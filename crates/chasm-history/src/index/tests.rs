use std::fs::{self, OpenOptions};
use std::io::Write;

use super::*;
use crate::adapters::{Agy, Changes, Claude, Pi};

// Sync writes on the calling thread, even with multiple readers.
thread_local! {
    pub(super) static TEXT_REFRESHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct Fixture {
    tmp: tempfile::TempDir,
    index: Index,
}

#[cfg(windows)]
#[test]
fn deletion_with_mixed_separators() {
    let mut f = Fixture::new();
    let root = f.tmp.path().display().to_string().replace('\\', "/");
    f.index.adapters = vec![Box::new(Claude::at(PathBuf::from(root).join("claude")))];
    let rel = "claude/projects/-a/a1.jsonl";
    fs::write(
        f.path(rel),
        claude_line("a1", "user", "2026-01-01T00:00:00Z", "alpha"),
    )
    .unwrap();
    assert_eq!(f.sync().files, 1);
    fs::remove_file(f.path(rel)).unwrap();
    assert_eq!(f.sync_changed(&[rel]).0.removed, 1);
}

#[test]
fn opencode_tracks_the_root_projection_through_wal_updates_and_deletes() {
    let mut f = Fixture::new();
    let path = f.path("oc/opencode.db");
    f.index
        .adapters
        .push(Box::new(crate::opencode::OpenCode(Some(path.clone()))));
    assert_eq!(f.sync().files, 0);
    assert!(!path.exists());
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    db.execute_batch(include_str!("../../fixtures/opencode.sql"))
        .unwrap();
    let cwd = f.path("worktrees/blue");
    db.execute(
        "UPDATE session_v2 SET directory=?1",
        [cwd.to_str().unwrap()],
    )
    .unwrap();
    assert!(f.changes(&["oc/opencode.db-shm"]).is_empty());
    let wal = ["oc/opencode.db-wal"];
    assert_eq!(f.sync_changed(&wal).0.replaced, 1);
    assert_eq!(f.sync().unchanged, 1);
    let hits = f.search("");
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit.cwd, crate::canonical_dir(cwd.to_str().unwrap()));
    assert_eq!(hit.native_id, "ses_main");
    assert_eq!(hit.title, "Pick a color");
    let adapter = f.index.adapter(Harness::OpenCode).unwrap();
    assert!(
        adapter
            .deleted(&hit.native_id, std::slice::from_ref(&path))
            .is_empty()
    );
    let argv = adapter.resume(&crate::SessionRef {
        native_id: &hit.native_id,
        cwd: Some(&hit.cwd),
        path: &hit.path,
    });
    assert_eq!(&argv[1..], ["--session", "ses_main"]);
    let search = Searcher::open(&f.path(INDEX_FILE)).unwrap();
    let messages = || {
        search
            .messages_page(Harness::OpenCode, "ses_main", None, 20, None)
            .unwrap()
            .unwrap()
            .messages
    };
    let items = messages();
    assert_eq!(items.len(), 5, "{items:?}");
    assert_eq!(items[0].text, "Show colors");
    let call: crate::ToolCall = serde_json::from_str(&items[1].text).unwrap();
    assert_eq!(call.tool, crate::ToolKind::Bash);
    assert_eq!(call.input["command"], "echo blue");
    assert_eq!(call.input["shellID"], "sh_123");
    assert_eq!(items[2].text, "Started.");
    assert_eq!(items[3].text, "Finished.");
    let failed: crate::ToolCall = serde_json::from_str(&items[4].text).unwrap();
    assert_eq!(failed.input["file_path"], "missing");
    for hidden in ["thoughtonly", "outputonly", "wakeonly", "childonly"] {
        assert!(f.search(hidden).is_empty());
    }
    db.execute_batch("UPDATE session_part SET data='{\"type\":\"text\",\"text\":\"Revised\"}' WHERE message_id='b' AND ordinal=1; UPDATE event_sequence SET seq=43;").unwrap();
    assert_eq!(f.sync_changed(&wal).0.replaced, 1);
    assert_eq!(messages().len(), 5);
    assert!(f.search("Finished").is_empty());
    assert_eq!(f.search("Revised").len(), 1);
    db.execute_batch("UPDATE session_v2 SET title=NULL")
        .unwrap();
    assert_eq!(f.sync().replaced, 1);
    assert_eq!(f.search("")[0].title, "Show colors");
    db.execute_batch("ALTER TABLE session_v2 RENAME TO incompatible")
        .unwrap();
    assert_eq!(f.sync().failed, 1);
    assert_eq!(messages().len(), 5);
    db.execute_batch("ALTER TABLE incompatible RENAME TO session_v2; DELETE FROM session_v2")
        .unwrap();
    assert_eq!(f.sync_changed(&wal).0.removed, 1);
    assert!(f.search("").is_empty());
}

#[test]
fn opencode_side_chat_stays_hidden_after_purge() {
    let mut f = Fixture::new();
    let path = f.path("oc/db");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(include_str!("../../fixtures/opencode.sql"))
        .unwrap();
    f.index.adapters = vec![Box::new(crate::opencode::OpenCode(Some(path)))];
    f.index
        .set_side_chats(&HashSet::from([(Harness::OpenCode, "ses_main".to_owned())]))
        .unwrap();
    f.sync();
    f.index.set_side_chats(&HashSet::new()).unwrap();
    assert!(f.search("").is_empty());
}

fn claude_line(sid: &str, kind: &str, ts: &str, text: &str) -> String {
    let content = if kind == "assistant" {
        format!(r#"[{{"type":"text","text":"{text}"}}]"#)
    } else {
        format!("\"{text}\"")
    };
    format!(
        r#"{{"type":"{kind}","sessionId":"{sid}","cwd":"/code/proj/wt","timestamp":"{ts}","message":{{"id":"{text}","content":{content}}}}}"#
    ) + "\n"
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_owned();
        let adapters: Vec<Box<dyn Adapter>> = vec![
            Box::new(Claude::at(root.join("claude"))),
            Box::new(Pi::at(root.join("pi"))),
            Box::new(Agy {
                root: root.join("agy"),
            }),
        ];
        let index = Index::open(&root.join(INDEX_FILE), adapters).unwrap();
        Self { tmp, index }
    }

    fn path(&self, rel: &str) -> PathBuf {
        let p = self.tmp.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        p
    }

    fn sync(&mut self) -> SyncStats {
        let stop = AtomicBool::new(false);
        self.index
            .sync(SyncOptions {
                readers: 2,
                stop: &stop,
                progress: &mut |_, _| {},
            })
            .unwrap()
    }

    /// What changes at `rels` ask of the index.
    fn changes(&self, rels: &[&str]) -> Changes {
        let mut changes = Changes::default();
        for rel in rels {
            self.index.note(&self.tmp.path().join(rel), &mut changes);
        }
        changes
    }

    /// Syncs what changed at `rels`.
    fn sync_changed(&mut self, rels: &[&str]) -> (SyncStats, Option<Vec<i64>>) {
        let changes = self.changes(rels);
        let stop = AtomicBool::new(false);
        self.index
            .sync_changes(
                &changes,
                SyncOptions {
                    readers: 2,
                    stop: &stop,
                    progress: &mut |_, _| {},
                },
            )
            .unwrap()
    }

    fn search(&self, q: &str) -> Vec<Hit> {
        Searcher::open(&self.tmp.path().join(INDEX_FILE))
            .unwrap()
            .search(q, 20)
            .unwrap()
    }

    fn sync_text(&mut self, rel: &str, expected: usize) -> SyncStats {
        TEXT_REFRESHES.set(0);
        let stats = self.sync_changed(&[rel]).0;
        assert_eq!(TEXT_REFRESHES.get(), expected, "{rel}");
        stats
    }

    fn text_count(&self) -> i64 {
        self.index
            .conn
            .query_row("SELECT COUNT(*) FROM sessions_text", [], |r| r.get(0))
            .unwrap()
    }

    fn browse(&self, query: &str) -> Vec<Hit> {
        Searcher::open(&self.tmp.path().join(INDEX_FILE))
            .unwrap()
            .browse(query, &Filter::default(), None, 10)
            .unwrap()
            .hits
    }
}

fn ids(hits: &[Hit]) -> Vec<&str> {
    hits.iter().map(|h| h.native_id.as_str()).collect()
}

#[test]
fn finds_sessions_by_message_title_and_place() {
    let mut f = Fixture::new();
    fs::write(
        f.path("claude/projects/-a/a1.jsonl"),
        claude_line("a1", "user", "2026-01-01T00:00:00Z", "refactor the parser")
            + &claude_line(
                "a1",
                "assistant",
                "2026-01-01T00:00:01Z",
                "The parser is tidy now",
            ),
    )
    .unwrap();
    fs::write(
        f.path("claude/projects/-a/a2.jsonl"),
        claude_line("a2", "user", "2026-02-01T00:00:00Z", "parsing dates"),
    )
    .unwrap();
    fs::write(
        f.path("pi/sessions/--x--/t_p1.jsonl"),
        concat!(
            r#"{"type":"session","id":"p1","timestamp":"2026-03-01T00:00:00Z","cwd":"/code/other"}"#,
            "\n",
            r#"{"type":"session_info","name":"Release notes"}"#,
            "\n",
        ),
    )
    .unwrap();
    let s = f.sync();
    assert_eq!((s.files, s.replaced, s.items), (3, 3, 3));

    let hits = f.search("pars");
    assert_eq!(ids(&hits), ["a2", "a1"]);
    let a1 = &hits[1];
    assert_eq!(a1.title, "refactor the parser");
    assert_eq!(a1.cwd, "/code/proj/wt");
    let snip = a1.snippet.as_ref().unwrap();
    assert_eq!(snip.role, Role::User);
    assert_eq!(&snip.text[snip.matches[0].0..snip.matches[0].1], "pars");
    // A finished word no longer matches as a prefix.
    assert_eq!(ids(&f.search("pars ")), Vec::<&str>::new());

    let notes = f.search("release");
    assert_eq!(ids(&notes), ["p1"]);
    assert!(notes[0].snippet.is_none());
    assert_eq!(notes[0].title_matches, [(0, 7)]);
    assert_eq!(ids(&f.search("other")), ["p1"]);
    assert_eq!(ids(&f.search("")), ["p1", "a2", "a1"]);
    assert_eq!(ids(&f.search("parser tidy")), ["a1"]);

    // Each directory's latest session.
    let mut latest = Searcher::open(&f.tmp.path().join(INDEX_FILE))
        .unwrap()
        .latest_by_cwd()
        .unwrap();
    latest.sort();
    let ms = |s: &str| crate::adapters::parse_time(s).unwrap();
    assert_eq!(
        latest,
        [
            (
                "/code/other".into(),
                Harness::Pi,
                ms("2026-03-01T00:00:00Z")
            ),
            (
                "/code/proj/wt".into(),
                Harness::Claude,
                ms("2026-02-01T00:00:00Z")
            ),
        ]
    );

    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let messages = searcher.messages(Harness::Claude, "a1").unwrap();
    let roles: Vec<(Role, &str)> = messages.iter().map(|m| (m.role, m.text.as_str())).collect();
    assert_eq!(
        roles,
        [
            (Role::User, "refactor the parser"),
            (Role::Assistant, "The parser is tidy now")
        ]
    );
    assert_eq!(messages[0].at_ms, Some(1_767_225_600_000));
    assert!(searcher.messages(Harness::Pi, "a1").unwrap().is_empty());
}

#[test]
fn session_text_skips_unsearchable_appends() {
    let mut f = Fixture::new();
    let rel = "claude/projects/-a/a1.jsonl";
    let path = f.path(rel);
    let tool = r#"{"type":"assistant","cwd":"/code/proj/wt","sessionId":"a1","message":{"content":[{"type":"tool_use","id":"u1","name":"Bash","input":{"command":"zebrafish"}}]}}"#;
    let notice = r#"{"type":"system","subtype":"compact_boundary"}"#;
    let title = r#"{"type":"custom-title","customTitle":"Starfish"}"#;
    append(&path, "{}\n");
    assert_eq!(f.sync_text(rel, 1).replaced, 1);
    assert_eq!(f.text_count(), 1);
    append(&path, &format!("{title}\n"));
    assert_eq!(f.sync_text(rel, 1).appended, 1);
    assert_eq!(ids(&f.browse("starfish")), ["a1"]);

    for (line, items, writes) in [
        (r#"{"cwd":"/code/proj/wt"}"#, 0, 1),
        (tool, 1, 0),
        (notice, 1, 0),
        ("{}", 0, 0),
        (title, 0, 0),
        (r#"{"cwd":"/other/proj/wt"}"#, 0, 0),
    ] {
        append(&path, &format!("{line}\n"));
        let stats = f.sync_text(rel, writes);
        assert_eq!((stats.appended, stats.items), (1, items), "{line}");
        assert_eq!(ids(&f.browse("starfish proj")), ["a1"]);
    }
    assert_eq!(f.browse("proj")[0].cwd, "/other/proj/wt");
    assert!(f.browse("zebrafish").is_empty());
    assert!(f.browse("compacted").is_empty());

    append(&path, &format!("{}\n", title.replace("Starfish", "Coral")));
    assert_eq!(f.sync_text(rel, 1).appended, 1);
    assert!(f.browse("starfish").is_empty());
    for (kind, word) in [("user", "alpha"), ("assistant", "beta")] {
        append(
            &path,
            &claude_line("a1", kind, "2026-01-01T00:00:00Z", word),
        );
        assert_eq!(f.sync_text(rel, 1).appended, 1);
        assert_eq!(ids(&f.browse(word)), ["a1"]);
    }
    assert_eq!(ids(&f.browse("alpha beta coral")), ["a1"]);
    fs::write(&path, format!("{tool}\n")).unwrap();
    assert_eq!(f.sync_text(rel, 1).replaced, 1);
    assert!(f.browse("alpha").is_empty());
    assert!(f.browse("beta").is_empty());
    assert_eq!(ids(&f.browse("proj")), ["a1"]);
    fs::remove_file(path).unwrap();
    assert_eq!(f.sync_text(rel, 1).removed, 1);
    assert_eq!(f.text_count(), 0);
    assert!(f.browse("proj").is_empty());
}

/// A long session's text stands a while before more messages write it
/// again, and what it is owed outlasts the index's connection.
#[test]
fn long_session_text_is_written_again_only_after_a_while() {
    let mut f = Fixture::new();
    let rel = "claude/projects/-a/a1.jsonl";
    let path = f.path(rel);
    let say = |word: &str| {
        append(
            &path,
            &claude_line("a1", "assistant", "2026-01-01T00:00:00Z", word),
        );
    };
    say(&"filler ".repeat(200 << 10 >> 3));
    f.sync_text(rel, 1);
    assert_eq!(f.index.owed_at(), None);
    say("betafish");
    say("gammafish");
    f.sync_text(rel, 0);
    assert!(f.browse("betafish").is_empty());
    // A search of messages finds it already.
    assert_eq!(ids(&f.search("betafish")), ["a1"]);
    let due = f.index.owed_at().unwrap();
    assert!(due > Instant::now() && due <= Instant::now() + TEXT_STANDS_MAX);
    f.index.write_owed().unwrap();
    assert!(f.browse("betafish").is_empty());
    for text in f.index.texts.0.borrow_mut().values_mut() {
        text.until = Instant::now();
    }
    f.index.write_owed().unwrap();
    assert_eq!(ids(&f.browse("betafish gammafish")), ["a1"]);
    assert_eq!(f.index.owed_at(), None);

    say("deltafish");
    f.sync_text(rel, 0);
    // One that can't be written isn't due again at once.
    for text in f.index.texts.0.borrow_mut().values_mut() {
        text.until = Instant::now();
    }
    (f.index.conn)
        .execute_batch("ALTER TABLE text_owed RENAME TO away")
        .unwrap();
    assert!(f.index.write_owed().is_err());
    assert!(f.index.owed_at().unwrap() > Instant::now());
    (f.index.conn)
        .execute_batch("ALTER TABLE away RENAME TO text_owed")
        .unwrap();
    f.index = Index::open(&f.tmp.path().join(INDEX_FILE), Vec::new()).unwrap();
    assert!(f.browse("deltafish").is_empty());
    f.index.write_owed().unwrap();
    assert_eq!(ids(&f.browse("deltafish")), ["a1"]);
    assert_eq!(f.index.owed_at(), None);

    // A session placed elsewhere is found there at once, with all it has.
    say("epsilonfish");
    f.sync_text(rel, 0);
    let elsewhere = [(Harness::Claude, "a1".to_owned(), "/code/zetafish".into())];
    f.index.place(&elsewhere).unwrap();
    assert_eq!(ids(&f.browse("epsilonfish zetafish")), ["a1"]);
    assert_eq!(f.index.owed_at(), None);
}

#[test]
fn session_text_keeps_an_explicit_title_matching_the_first_prompt() {
    let mut f = Fixture::new();
    let old = "claude/projects/-a/old.jsonl";
    let new = "claude/projects/-a/new.jsonl";
    fs::write(
        f.path(old),
        claude_line("s1", "user", "2026-01-01T00:00:00Z", "alpha"),
    )
    .unwrap();
    fs::write(
        f.path(new),
        claude_line("s1", "user", "2026-02-01T00:00:00Z", "beta"),
    )
    .unwrap();
    f.sync();
    append(
        &f.path(new),
        "{\"type\":\"custom-title\",\"customTitle\":\"alpha\"}\n",
    );
    assert_eq!(f.sync_text(new, 0).appended, 1);
    fs::remove_file(f.path(old)).unwrap();
    f.sync_text(old, 1);
    assert_eq!(f.browse("beta")[0].title, "alpha");
    assert_eq!(ids(&f.browse("alpha")), ["s1"]);
}

#[test]
fn session_text_retitles_after_a_file_changes_sessions() {
    let mut f = Fixture::new();
    let old = "claude/projects/-a/old.jsonl";
    let new = "claude/projects/-a/new.jsonl";
    let line = |sid, word| claude_line(sid, "user", "2026-01-01T00:00:00Z", word);
    fs::write(f.path(old), line("s1", "alpha")).unwrap();
    f.sync_text(old, 1);
    fs::write(
        f.path(new),
        claude_line("s1", "user", "2026-02-01T00:00:00Z", "beta"),
    )
    .unwrap();
    f.sync_text(new, 1);
    assert_eq!(f.browse("beta")[0].title, "alpha");
    fs::write(f.path(old), line("s2", "gammafish")).unwrap();
    assert_eq!(f.sync_text(old, 2).replaced, 1);
    assert!(f.browse("alpha").is_empty());
    assert_eq!(f.browse("beta")[0].title, "beta");
    assert_eq!(ids(&f.browse("gammafish")), ["s2"]);

    fs::write(f.path(old), line("s1", "alpha")).unwrap();
    assert_eq!(f.sync_text(old, 2).replaced, 1);
    assert_eq!(f.browse("beta")[0].title, "alpha");
    fs::remove_file(f.path(old)).unwrap();
    assert_eq!(f.sync_text(old, 1).removed, 1);
    assert!(f.browse("alpha").is_empty());
    assert_eq!(f.browse("beta")[0].title, "beta");
}

#[test]
fn appends_add_to_the_index_and_rewrites_replace_it() {
    let mut f = Fixture::new();
    let path = f.path("claude/projects/-a/a1.jsonl");
    fs::write(
        &path,
        claude_line("a1", "user", "2026-01-01T00:00:00Z", "alpha"),
    )
    .unwrap();
    f.sync();
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(claude_line("a1", "assistant", "2026-01-02T00:00:00Z", "beta").as_bytes())
        .unwrap();
    let s = f.sync();
    assert_eq!((s.appended, s.items, s.unchanged), (1, 1, 0));
    assert_eq!(ids(&f.search("alpha")), ["a1"]);
    assert_eq!(ids(&f.search("beta")), ["a1"]);
    assert_eq!(f.search("beta")[0].last_ms, 1_767_312_000_000);

    let s = f.sync();
    assert_eq!((s.unchanged, s.appended, s.replaced), (1, 0, 0));

    fs::write(
        &path,
        claude_line("a1", "user", "2026-01-01T00:00:00Z", "gamma"),
    )
    .unwrap();
    let s = f.sync();
    assert_eq!(s.replaced, 1);
    assert!(f.search("alpha").is_empty());
    assert!(f.search("beta").is_empty());
    assert_eq!(ids(&f.search("gamma")), ["a1"]);

    fs::remove_file(&path).unwrap();
    let s = f.sync();
    assert_eq!(s.removed, 1);
    assert!(f.search("").is_empty());
}

#[test]
fn a_change_reads_only_the_transcript_it_names() {
    let mut f = Fixture::new();
    let a = f.path("claude/projects/-a/a1.jsonl");
    let b = f.path("claude/projects/-a/b1.jsonl");
    for (path, id) in [(&a, "a1"), (&b, "b1")] {
        fs::write(path, claude_line(id, "user", "2026-01-01T00:00:00Z", id)).unwrap();
    }
    f.sync();

    // A new transcript is read once its change is noted; one beside it
    // isn't looked at.
    let c = "claude/projects/-a/c1.jsonl";
    fs::write(
        f.path(c),
        claude_line("c1", "user", "2026-01-01T00:00:00Z", "gamma"),
    )
    .unwrap();
    append(
        &b,
        &claude_line("b1", "assistant", "2026-01-02T00:00:00Z", "unseen"),
    );
    let (s, sessions) = f.sync_changed(&[c]);
    assert_eq!((s.files, s.replaced, s.appended), (1, 1, 0));
    assert_eq!(sessions.map(|s| s.len()), Some(1));
    assert_eq!(ids(&f.search("gamma")), ["c1"]);
    assert!(f.search("unseen").is_empty());

    // An append is read on from where it was left.
    append(
        &a,
        &claude_line("a1", "assistant", "2026-01-02T00:00:00Z", "delta"),
    );
    let (s, _) = f.sync_changed(&["claude/projects/-a/a1.jsonl"]);
    assert_eq!((s.appended, s.items), (1, 1));
    assert_eq!(ids(&f.search("delta")), ["a1"]);
    assert_eq!(f.sync_changed(&[c]).0.unchanged, 1);

    // A deleted one is forgotten.
    fs::remove_file(&a).unwrap();
    let (s, sessions) = f.sync_changed(&["claude/projects/-a/a1.jsonl"]);
    assert_eq!(s.removed, 1);
    assert_eq!(sessions.map(|s| s.len()), Some(1));
    assert!(f.search("delta").is_empty());

    // What isn't a transcript asks nothing; a directory listing them
    // asks for every one.
    let none = [
        "claude/projects/-a/c1/subagents/agent-1.jsonl",
        "claude/projects/-a/notes.txt",
        "claude/settings.json",
        "elsewhere/x.jsonl",
    ];
    assert!(f.changes(&none).is_empty());
    assert!(f.changes(&["claude/projects/-b"]).rescan);
    assert!(f.changes(&["claude/projects"]).rescan);
    let (s, sessions) = f.sync_changed(&["claude/projects/-b"]);
    assert_eq!((s.files, s.appended, sessions), (2, 1, None));
    assert_eq!(ids(&f.search("unseen")), ["b1"]);
}

#[test]
fn an_agy_change_looks_at_both_transcripts_of_its_conversation() {
    let mut f = Fixture::new();
    let logs = "agy/brain/c1/.system_generated/logs";
    fs::write(f.path("agy/conversations/c1.db"), "").unwrap();
    let short = include_str!("../../fixtures/agy/transcript.jsonl").replace(
        "Two findings; details sent.",
        "Two findings; shortonly sent.",
    );
    let short_path = format!("{logs}/transcript.jsonl");
    fs::write(f.path(&short_path), short).unwrap();
    f.sync_changed(&[&short_path]);
    assert_eq!(ids(&f.search("shortonly")), ["c1"]);

    let full_path = format!("{logs}/transcript_full.jsonl");
    fs::write(
        f.path(&full_path),
        include_str!("../../fixtures/agy/transcript_full.jsonl"),
    )
    .unwrap();
    let (s, _) = f.sync_changed(&[&full_path]);
    assert_eq!((s.removed, s.replaced), (1, 1));
    assert!(f.search("shortonly").is_empty());
    assert_eq!(ids(&f.search("uncommitted")), ["c1"]);

    // `agy conversations clean` deletes the database, not the brain.
    fs::remove_file(f.path("agy/conversations/c1.db")).unwrap();
    assert_eq!(f.sync_changed(&["agy/conversations/c1.db"]).0.removed, 1);
    assert!(f.search("uncommitted").is_empty());
    assert!(f.changes(&["agy/conversation_summaries.db-wal"]).metadata);
    assert!(f.changes(&["agy/brain"]).rescan);
    for dir in [
        "agy/brain/c1",
        "agy/brain/c1/.system_generated",
        "agy/brain/c1/.system_generated/logs",
    ] {
        assert_eq!(f.changes(&[dir]).sources.len(), 2, "{dir}");
    }
    let none = [
        "agy/brain/c1/.system_generated/steps",
        "agy/cli.log",
        "agy/brain/c1/scratch/x",
        "agy/conversation_summaries.db-shm",
    ];
    assert!(f.changes(&none).is_empty());
}

#[test]
fn an_index_of_another_version_is_rebuilt() {
    let mut f = Fixture::new();
    fs::write(
        f.path("claude/projects/-a/a1.jsonl"),
        claude_line("a1", "user", "2026-01-01T00:00:00Z", "alpha"),
    )
    .unwrap();
    f.sync();
    let db = f.tmp.path().join(INDEX_FILE);
    Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", 0)
        .unwrap();
    let adapters: Vec<Box<dyn Adapter>> = vec![Box::new(Claude::at(f.tmp.path().join("claude")))];
    drop(f.index);
    f.index = Index::open(&db, adapters).unwrap();
    assert!(f.search("").is_empty());
    assert_eq!(f.sync().replaced, 1);
    assert_eq!(ids(&f.search("alpha")), ["a1"]);
}

#[test]
fn a_database_that_isnt_an_index_is_left_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("other.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE keep (x); INSERT INTO keep VALUES (1);")
        .unwrap();
    drop(conn);
    assert!(Index::open(&db, Vec::new()).is_err());
    let kept: i64 = Connection::open(&db)
        .unwrap()
        .query_row("SELECT x FROM keep", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 1);
}

#[test]
fn a_session_continues_from_its_newest_file_still_there() {
    let mut f = Fixture::new();
    let old = f.path("claude/projects/-a/old.jsonl");
    let new = f.path("claude/projects/-b/new.jsonl");
    fs::write(
        &old,
        claude_line("s1", "user", "2026-01-01T00:00:00Z", "alpha"),
    )
    .unwrap();
    fs::write(
        &new,
        claude_line("s1", "user", "2026-02-01T00:00:00Z", "beta"),
    )
    .unwrap();
    f.sync();
    let hits = f.search("alpha");
    assert_eq!(ids(&hits), ["s1"]);
    assert_eq!(hits[0].path, new);
    assert_eq!(hits[0].last_ms, 1_769_904_000_000);

    fs::remove_file(&new).unwrap();
    f.sync();
    let hits = f.search("alpha");
    assert_eq!(hits[0].path, old);
    assert!(f.search("beta").is_empty());
}

#[test]
fn a_session_whose_id_could_be_an_option_is_not_kept() {
    let mut f = Fixture::new();
    fs::write(
        f.path("claude/projects/-a/x.jsonl"),
        claude_line("--evil", "user", "2026-01-01T00:00:00Z", "alpha"),
    )
    .unwrap();
    f.sync();
    assert!(f.search("alpha").is_empty());
}

#[test]
fn a_conversation_agy_cleaned_is_dropped_though_its_brain_stays() {
    let mut f = Fixture::new();
    let transcript = include_str!("../../fixtures/agy/transcript_full.jsonl");
    for id in ["kept", "cleaned"] {
        fs::write(
            f.path(&format!(
                "agy/brain/{id}/.system_generated/logs/transcript_full.jsonl"
            )),
            transcript,
        )
        .unwrap();
        fs::write(f.path(&format!("agy/conversations/{id}.db")), "").unwrap();
    }
    f.sync();
    let mut found = ids(&f.search("uncommitted")).join(" ");
    assert!(
        found == "kept cleaned" || found == "cleaned kept",
        "{found}"
    );

    // `agy conversations clean` deletes the database, not the brain.
    fs::remove_file(f.path("agy/conversations/cleaned.db")).unwrap();
    assert_eq!(f.sync().removed, 1);
    assert_eq!(ids(&f.search("uncommitted")), ["kept"]);
    // Not found again.
    f.sync();
    found = ids(&f.search("uncommitted")).join(" ");
    assert_eq!(found, "kept");
}

#[test]
fn a_forgotten_session_is_gone_from_search_and_comes_back_only_with_its_file() {
    let mut f = Fixture::new();
    claude_session(&f, "s1", "/code/proj/wt", 1, "tidy the yak", "tidied");
    claude_session(&f, "s2", "/code/proj/wt", 2, "shave the yak", "shaved");
    f.sync();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let file = f.path("claude/projects/-p/s1.jsonl");
    assert_eq!(
        searcher.files(Harness::Claude, "s1").unwrap(),
        std::slice::from_ref(&file)
    );

    let moved = f.tmp.path().join("s1.jsonl");
    fs::rename(&file, &moved).unwrap();
    assert!(f.index.forget(Harness::Claude, "s1").unwrap());
    assert!(!f.index.forget(Harness::Claude, "s1").unwrap());
    assert_eq!(ids(&f.search("yak")), ["s2"]);
    assert_eq!(ids(&f.search("tidied")), Vec::<&str>::new());
    assert!(searcher.files(Harness::Claude, "s1").unwrap().is_empty());
    assert!(searcher.messages(Harness::Claude, "s1").unwrap().is_empty());
    assert_eq!(f.text_count(), 1);

    // Not found again while its file is away; put back, it is.
    f.sync();
    assert_eq!(ids(&f.search("yak")), ["s2"]);
    fs::rename(&moved, &file).unwrap();
    f.sync();
    assert_eq!(ids(&f.search("yak")), ["s2", "s1"]);
}

/// A Claude session `sid` in `cwd`: a prompt at `minute` past midnight
/// of 2026-01-01 and a reply a second later.
fn claude_session(f: &Fixture, sid: &str, cwd: &str, minute: u32, prompt: &str, reply: &str) {
    let ts = |s: u32| format!("2026-01-01T00:{minute:02}:{s:02}Z");
    let text =
        claude_line(sid, "user", &ts(0), prompt) + &claude_line(sid, "assistant", &ts(1), reply);
    let text = text.replace("/code/proj/wt", cwd);
    fs::write(f.path(&format!("claude/projects/-p/{sid}.jsonl")), text).unwrap();
}

fn browse_all(f: &Fixture, q: &str, filter: &Filter, per_page: usize) -> Vec<Vec<String>> {
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let mut pages = Vec::new();
    let mut after = None;
    loop {
        let page = searcher.browse(q, filter, after, per_page).unwrap();
        pages.push(page.hits.iter().map(|h| h.native_id.clone()).collect());
        match page.next {
            Some(next) => after = Some(next),
            None => return pages,
        }
    }
}

#[test]
fn browsing_pages_through_every_session_once_newest_first() {
    let mut f = Fixture::new();
    for (i, sid) in ["s0", "s1", "s2", "s3", "s4"].into_iter().enumerate() {
        claude_session(&f, sid, "/code/a", i as u32, &format!("prompt {i}"), "ok");
    }
    // Two sessions active at the same moment still page apart.
    claude_session(&f, "t4", "/code/a", 4, "prompt tie", "ok");
    f.sync();
    let pages = browse_all(&f, "", &Filter::default(), 2);
    let flat: Vec<&str> = pages.iter().flatten().map(String::as_str).collect();
    assert_eq!(pages.len(), 3);
    assert_eq!(flat.len(), 6);
    assert_eq!(&flat[2..], ["s3", "s2", "s1", "s0"]);
    assert!(flat[..2].contains(&"s4") && flat[..2].contains(&"t4"));
    // A last page that is exactly full says there is no other.
    assert_eq!(browse_all(&f, "", &Filter::default(), 3).len(), 2);
}

#[test]
fn a_browse_finds_every_matching_session_with_its_newest_match() {
    let mut f = Fixture::new();
    claude_session(&f, "old", "/code/a", 1, "fix the parser", "parser fixed");
    claude_session(&f, "mid", "/code/a", 2, "unrelated", "nothing");
    claude_session(&f, "new", "/code/b", 3, "parse more", "done");
    // Matched by its directory alone.
    claude_session(&f, "dir", "/code/parsers", 4, "hello", "hi");
    f.sync();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let page = searcher
        .browse("pars", &Filter::default(), None, 10)
        .unwrap();
    assert_eq!(ids(&page.hits), ["dir", "new", "old"]);
    assert_eq!(page.next, None);
    let old = &page.hits[2];
    let snippet = old.snippet.as_ref().unwrap();
    // The newest matching message: the reply.
    assert_eq!(snippet.role, Role::Assistant);
    assert_eq!(snippet.text, "parser fixed");
    assert_eq!(old.title_matches, [(8, 12)]);
    assert!(page.hits[0].snippet.is_none());
    assert_eq!(
        browse_all(&f, "pars", &Filter::default(), 1),
        [vec!["dir"], vec!["new"], vec!["old"]]
    );
    assert_eq!(
        browse_all(&f, "p", &Filter::default(), 2),
        [vec!["dir", "new"], vec!["old"]]
    );
}

/// The native IDs `q` lists by best match, `per_page` at a time.
fn best(f: &Fixture, q: &str, filter: &Filter, per_page: usize) -> Vec<String> {
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let (mut found, mut after) = (Vec::new(), None);
    loop {
        let page = searcher
            .browse_with_titles(q, filter, Order::Best, after, per_page, &[])
            .unwrap();
        found.extend(page.hits.into_iter().map(|h| h.native_id));
        after = page.next;
        if after.is_none() {
            return found;
        }
    }
}

/// Sessions about nothing in particular, so that a word is rare.
fn filler(f: &Fixture) {
    for i in 0..12 {
        claude_session(f, &format!("f{i}"), "/code/z", 40, "hello there", "hi");
    }
}

#[test]
fn a_browse_lists_the_best_match_first() {
    let mut f = Fixture::new();
    filler(&f);
    let passing = format!("{} the parser {}", "word ".repeat(400), "word ".repeat(400));
    claude_session(&f, "topic", "/code/a", 1, "fix the parser", "parser fixed");
    claude_session(
        &f,
        "reply",
        "/code/a",
        2,
        "look around",
        "the parser is odd",
    );
    claude_session(&f, "passing", "/code/a", 3, "look around", &passing);
    f.sync();
    let every = Filter::default();
    let ranked = ["topic", "reply", "passing"];
    for per_page in [1, 2, 10] {
        assert_eq!(best(&f, "parser", &every, per_page), ranked);
    }
    // The same sessions by time.
    let newest = browse_all(&f, "parser", &every, 1).concat();
    assert_eq!(newest, ["passing", "reply", "topic"]);
    // Another query between two pages leaves them as they were.
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let page =
        |q, after| (searcher.browse_with_titles(q, &every, Order::Best, after, 1, &[])).unwrap();
    let first = page("parser", None);
    page("hello", None);
    let second = page("parser", first.next);
    assert_eq!(ids(&second.hits), ["reply"]);
}

#[test]
fn a_session_missing_a_word_comes_after_those_as_good_that_have_it() {
    let mut f = Fixture::new();
    filler(&f);
    claude_session(
        &f,
        "review",
        "/code/a",
        9,
        "review the parser security",
        "ok",
    );
    claude_session(&f, "audit", "/code/a", 1, "audit the parser security", "ok");
    // Holds one word of it, in passing.
    let passing = format!("{} security {}", "word ".repeat(400), "word ".repeat(400));
    claude_session(&f, "weak", "/code/a", 10, "look around", &passing);
    f.sync();
    let every = Filter::default();
    let query = "parser security audit ";
    assert_eq!(best(&f, query, &every, 1), ["audit", "review"]);
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let page = searcher
        .browse_with_titles(query, &every, Order::Best, None, 10, &[])
        .unwrap();
    assert!(page.hits[0].missing.is_empty());
    assert_eq!(page.hits[1].missing, ["audit"]);
    assert_eq!(
        page.hits[1].snippet.as_ref().unwrap().text,
        "review the parser security"
    );
}

#[test]
fn words_are_found_written_together_or_apart() {
    let mut f = Fixture::new();
    filler(&f);
    claude_session(&f, "together", "/code/a", 1, "check browsermcp now", "ok");
    claude_session(&f, "apart", "/code/a", 2, "check browser mcp now", "ok");
    claude_session(&f, "far", "/code/a", 3, "mcp is on, a browser is not", "ok");
    f.sync();
    let every = Filter::default();
    let found = |q: &str| {
        let mut found = best(&f, q, &every, 10);
        found.sort();
        found
    };
    assert_eq!(found("browser mcp"), ["apart", "far", "together"]);
    assert_eq!(found("browser mc"), ["apart", "far", "together"]);
    // Split, the parts have to be next to each other.
    assert_eq!(found("browsermcp"), ["apart", "together"]);
    assert_eq!(found("browsermc"), ["apart", "together"]);
    let mut hits = f.search("browser mcp");
    hits.sort_by(|a, b| a.native_id.cmp(&b.native_id));
    assert_eq!(ids(&hits), ["apart", "far", "together"]);
    let marked = |hit: &Hit| {
        let s = hit.snippet.as_ref().unwrap();
        let marked: Vec<_> = s
            .matches
            .iter()
            .map(|&(a, b)| s.text[a..b].to_owned())
            .collect();
        marked
    };
    assert_eq!(marked(&hits[2]), ["browsermcp"]);
    assert_eq!(marked(&hits[0]), ["browser", "mcp"]);
}

#[test]
fn a_browse_of_only_some_sessions_pages_through_them_all() {
    let mut f = Fixture::new();
    for i in 0..9 {
        claude_session(&f, &format!("s{i}"), "/code/a", i, "prompt", "ok");
    }
    f.sync();
    let only = |ids: &[&str], harness| Filter {
        only: Some(ids.iter().map(|id| (harness, (*id).to_owned())).collect()),
        ..Filter::default()
    };
    let old = only(&["s0", "s1", "s4", "gone"], Harness::Claude);
    let pages = [vec!["s4", "s1"], vec!["s0"]];
    assert_eq!(browse_all(&f, "", &old, 2), pages);
    assert_eq!(browse_all(&f, "prompt", &old, 2), pages);
    // Another harness's session of the same ID is another session.
    let other = only(&["s0"], Harness::Pi);
    assert!(browse_all(&f, "", &other, 2).concat().is_empty());
    assert!(
        browse_all(&f, "", &only(&[], Harness::Claude), 2)
            .concat()
            .is_empty()
    );
}

#[test]
fn a_browse_filters_by_harness_time_and_place() {
    let mut f = Fixture::new();
    claude_session(&f, "main", "/code/acme", 1, "one", "ok");
    claude_session(&f, "nested", "/code/acme/.worktrees/feat", 2, "two", "ok");
    claude_session(
        &f,
        "deep",
        "/code/acme/.worktrees/feat/src",
        3,
        "three",
        "ok",
    );
    claude_session(&f, "else", "/tmp/scratch", 4, "four", "ok");
    fs::write(
        f.path("pi/sessions/--code-acme--/2026-01-01T00-05-00-000Z_pi1.jsonl"),
        r#"{"type":"session","id":"pi1","timestamp":"2026-01-01T00:05:00.000Z","cwd":"/code/acme"}
{"type":"message","timestamp":"2026-01-01T00:05:01.000Z","message":{"role":"user","content":[{"type":"text","text":"pi prompt"}]}}
"#,
    )
    .unwrap();
    f.sync();
    let all = |filter: Filter| -> Vec<String> { browse_all(&f, "", &filter, 10).concat() };
    assert_eq!(
        all(Filter {
            harness: Some(Harness::Pi),
            ..Filter::default()
        }),
        ["pi1"]
    );
    let minute = |m: i64| 1_767_225_600_000 + m * 60_000;
    assert_eq!(
        all(Filter {
            since_ms: Some(minute(2)),
            until_ms: Some(minute(4)),
            ..Filter::default()
        }),
        ["deep", "nested"]
    );
    // The main worktree without the linked one nested in it.
    let acme_main = Scope {
        roots: vec![
            ("/code/acme".into(), true),
            ("/code/acme/.worktrees/feat".into(), false),
        ],
        exact: Vec::new(),
        others: false,
    };
    assert_eq!(
        all(Filter {
            harness: Some(Harness::Claude),
            scope: Some(acme_main),
            ..Filter::default()
        }),
        ["main"]
    );
    let feat = Scope {
        roots: vec![
            ("/code/acme".into(), false),
            ("/code/acme/.worktrees/feat/".into(), true),
        ],
        exact: Vec::new(),
        others: false,
    };
    assert_eq!(
        all(Filter {
            scope: Some(feat),
            ..Filter::default()
        }),
        ["deep", "nested"]
    );
    let others = Scope {
        roots: vec![("/code/acme".into(), false)],
        exact: Vec::new(),
        others: true,
    };
    assert_eq!(
        all(Filter {
            scope: Some(others),
            ..Filter::default()
        }),
        ["else"]
    );
}

/// The sessions of a worktree: those that ran in it or below it, then
/// those elsewhere whose messages mention its path, each newest first.
#[test]
fn a_worktrees_sessions_come_before_those_that_mention_it() {
    let mut f = Fixture::new();
    let fix = "/code/acme__worktrees/fix";
    let main = "/code/acme";
    claude_session(&f, "in-old", fix, 1, "one", "ok");
    // It names the worktree it ran in, and is listed once.
    let own = format!("tidy {fix}");
    claude_session(&f, "in-new", &format!("{fix}/src"), 2, &own, "ok");
    claude_session(&f, "asked", main, 3, &format!("Look at `{fix}`."), "ok");
    let short = "It is in acme__worktrees/fix/src now.";
    claude_session(&f, "told", main, 4, "make a worktree", short);
    // The bare name, and worktrees whose names only begin or end so.
    claude_session(&f, "bare", main, 5, "fix the acme worktrees", "ok");
    let longer = "see acme__worktrees/fix-2, acme__worktrees/fix.old";
    claude_session(&f, "longer", main, 6, longer, "ok");
    let other = "see /code/big-acme__worktrees/fix";
    claude_session(&f, "other", main, 7, other, "ok");
    claude_session(&f, "side", main, 8, &format!("aside {fix}"), "ok");
    f.sync();
    let side: HashSet<_> = [(Harness::Claude, "side".to_owned())].into();
    f.index.set_side_chats(&side).unwrap();

    let filter = Filter {
        scope: Some(Scope {
            roots: vec![(main.into(), false), (fix.into(), true)],
            ..Scope::default()
        }),
        mentions: Some(fix.into()),
        ..Filter::default()
    };
    let want = ["in-new", "in-old", "told", "asked"];
    for per_page in 1..=5 {
        let pages = browse_all(&f, "", &filter, per_page);
        assert_eq!(pages.concat(), want, "{per_page} per page");
    }
    // A query narrows both groups, and so do the other filters.
    assert_eq!(browse_all(&f, "tidy", &filter, 1).concat(), ["in-new"]);
    assert_eq!(browse_all(&f, "make", &filter, 1).concat(), ["told"]);
    // By best match too, each group in its own order.
    let mut found = best(&f, "ok", &filter, 1);
    found[..2].sort();
    assert_eq!(found, ["in-new", "in-old", "asked"]);
    let only = Filter {
        only: Some(vec![
            (Harness::Claude, "asked".into()),
            (Harness::Claude, "in-old".into()),
        ]),
        ..filter.clone()
    };
    assert_eq!(browse_all(&f, "", &only, 1).concat(), ["in-old", "asked"]);
    // A worktree nothing ran in or mentions has none.
    let none = Filter {
        scope: Some(Scope {
            roots: vec![("/code/acme__worktrees/idle".into(), true)],
            ..Scope::default()
        }),
        mentions: Some("/code/acme__worktrees/idle".into()),
        ..Filter::default()
    };
    assert_eq!(browse_all(&f, "", &none, 5), [Vec::<String>::new()]);
}

/// A worktree in a directory every repository may have is named with the
/// repository.
#[test]
fn a_mention_of_a_nested_worktree_names_its_repository() {
    let mut f = Fixture::new();
    let see = |path: &str| format!("see {path} for it");
    claude_session(&f, "acme", "/x", 1, &see("~/acme/.worktrees/fix"), "ok");
    claude_session(&f, "beta", "/x", 2, &see("~/beta/.worktrees/fix"), "ok");
    let nested = "~/acme/.claude/worktrees/fix";
    claude_session(&f, "nested", "/x", 3, &see(nested), "ok");
    f.sync();
    let mentions = |path: &str| {
        let filter = Filter {
            scope: Some(Scope {
                roots: vec![(path.into(), true)],
                ..Scope::default()
            }),
            mentions: Some(path.into()),
            ..Filter::default()
        };
        browse_all(&f, "", &filter, 5).concat()
    };
    assert_eq!(mentions("/code/acme/.worktrees/fix"), ["acme"]);
    assert_eq!(mentions("/code/acme/.claude/worktrees/fix"), ["nested"]);
}

#[test]
#[cfg(unix)]
fn a_session_run_through_a_symlink_belongs_to_the_worktree_it_points_at() {
    let mut f = Fixture::new();
    let real = fs::canonicalize(f.tmp.path()).unwrap().join("code/acme");
    fs::create_dir_all(real.join("src")).unwrap();
    let link = f.tmp.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let at = |p: &Path| p.to_str().unwrap().to_owned();
    claude_session(&f, "linked", &at(&link.join("src")), 1, "one", "ok");
    // Removed since, under the link.
    claude_session(&f, "gone", &at(&link.join("old")), 2, "two", "ok");
    claude_session(&f, "else", "/nowhere/else", 3, "three", "ok");
    f.sync();
    let scope = Scope {
        roots: vec![(at(&real), true)],
        exact: Vec::new(),
        others: false,
    };
    let filter = Filter {
        scope: Some(scope),
        ..Filter::default()
    };
    assert_eq!(browse_all(&f, "", &filter, 10).concat(), ["gone", "linked"]);
    let page = Searcher::open(&f.tmp.path().join(INDEX_FILE))
        .unwrap()
        .browse("", &filter, None, 10)
        .unwrap();
    assert_eq!(page.hits[1].cwd, at(&real.join("src")));
    assert_eq!(page.hits[0].cwd, at(&real.join("old")));
}

#[test]
fn a_scope_takes_the_deepest_root_by_whole_components() {
    let scope = Scope {
        roots: vec![("/a".into(), true), ("/a/b".into(), false)],
        exact: Vec::new(),
        others: false,
    };
    assert!(scope.admits("/a"));
    assert!(scope.admits("/a/c"));
    assert!(scope.admits("/a/bc"));
    assert!(!scope.admits("/a/b"));
    assert!(!scope.admits("/a/b/c"));
    assert!(!scope.admits("/ab"));
    assert!(!scope.admits(""));
    let root = Scope {
        roots: vec![("/".into(), true), ("/x/".into(), false)],
        exact: Vec::new(),
        others: false,
    };
    assert!(root.admits("/a"));
    assert!(!root.admits("/x"));
    assert!(!root.admits("/x/y"));
    assert!(root.admits("/xy"));
    assert!(!root.admits(""));
    // A folder project's folder holds only itself.
    let home = Scope {
        roots: vec![("/u".into(), true), ("/u/code".into(), false)],
        exact: vec!["/u".into()],
        others: false,
    };
    assert!(home.admits("/u"));
    assert!(!home.admits("/u/Downloads"));
    assert!(!home.admits("/u/code/x"));
    let elsewhere = Scope {
        exact: vec!["/u".into()],
        roots: vec![("/u".into(), false)],
        others: true,
    };
    assert!(!elsewhere.admits("/u"));
    assert!(elsewhere.admits("/u/Downloads"));
}

#[test]
fn a_sessions_messages_page_back_from_the_newest() {
    let mut f = Fixture::new();
    let mut text = String::new();
    for i in 0..5 {
        let ts = format!("2026-01-01T00:00:{:02}Z", i * 2);
        text += &claude_line("m", "user", &ts, &format!("q{i}"));
        let ts = format!("2026-01-01T00:00:{:02}Z", i * 2 + 1);
        text += &claude_line("m", "assistant", &ts, &format!("a{i}"));
    }
    fs::write(f.path("claude/projects/-p/m.jsonl"), text).unwrap();
    f.sync();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let texts =
        |m: &Messages| -> Vec<String> { m.messages.iter().map(|m| m.text.clone()).collect() };
    let last = searcher
        .messages_page(Harness::Claude, "m", None, 4, None)
        .unwrap()
        .unwrap();
    assert_eq!(texts(&last), ["q3", "a3", "q4", "a4"]);
    assert!(last.earlier);
    assert_eq!(last.messages[0].role, Role::User);
    let before = last.messages[0].id;
    let rest = searcher
        .messages_page(Harness::Claude, "m", Some(before), 10, None)
        .unwrap()
        .unwrap();
    assert_eq!(texts(&rest), ["q0", "a0", "q1", "a1", "q2", "a2"]);
    assert!(!rest.earlier);
    // A page asked to reach back to a message goes past its limit there.
    let reach = |before, until| {
        (searcher.messages_page(Harness::Claude, "m", before, 1, Some(until)))
            .unwrap()
            .unwrap()
    };
    let (q1, a4) = (rest.messages[2].id, last.messages[3].id);
    assert_eq!(texts(&reach(Some(before), q1)), ["q1", "a1", "q2", "a2"]);
    assert!(reach(None, q1).earlier);
    assert_eq!(texts(&reach(None, a4)), ["a4"]);
    assert_eq!(reach(None, 0).messages.len(), 10);
    // A search's snippet names its message, which is read by that name.
    let hits = searcher.search("a1", 5).unwrap();
    let snippet = hits[0].snippet.as_ref().unwrap();
    assert_eq!(snippet.message, rest.messages[3].id);
    assert_eq!(snippet.find, ["a1"]);
    let message = |harness, id| searcher.message(harness, "m", id).unwrap();
    assert_eq!(
        message(Harness::Claude, snippet.message).as_ref(),
        Some(&rest.messages[3])
    );
    assert_eq!(message(Harness::Pi, snippet.message), None);
    assert_eq!(message(Harness::Claude, 1), None);
    assert_eq!(
        searcher
            .messages_page(Harness::Pi, "m", None, 4, None)
            .unwrap(),
        None
    );
}

#[test]
fn tool_calls_page_with_the_messages_but_are_never_searched() {
    let mut f = Fixture::new();
    let call = r#"{"type":"assistant","sessionId":"t","cwd":"/code/proj/wt","timestamp":"2026-01-01T00:00:02Z","message":{"id":"m2","content":[{"type":"tool_use","id":"u1","name":"Bash","input":{"command":"zebrafish --count"}}]}}"#;
    let text = claude_line("t", "user", "2026-01-01T00:00:00Z", "count the fish")
        + &claude_line("t", "assistant", "2026-01-01T00:00:01Z", "Counting.")
        + call
        + "\n"
        + &claude_line("t", "assistant", "2026-01-01T00:00:03Z", "Seven.");
    fs::write(f.path("claude/projects/-p/t.jsonl"), text).unwrap();
    f.sync();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let page = searcher
        .messages_page(Harness::Claude, "t", None, 10, None)
        .unwrap()
        .unwrap();
    let roles: Vec<Role> = page.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        [Role::User, Role::Assistant, Role::Tool, Role::Assistant]
    );
    let call: crate::ToolCall = serde_json::from_str(&page.messages[2].text).unwrap();
    assert_eq!(call.tool, crate::ToolKind::Bash);
    assert_eq!(call.input["command"], "zebrafish --count");

    assert!(f.search("zebrafish").is_empty());
    assert_eq!(
        browse_all(&f, "zebrafish", &Filter::default(), 10),
        [Vec::<String>::new()]
    );
    assert_eq!(browse_all(&f, "fish", &Filter::default(), 10), [["t"]]);
    let messages = searcher.messages(Harness::Claude, "t").unwrap();
    assert!(messages.iter().all(|m| m.role != Role::Tool));
}

/// Fills the index with `sessions` sessions of 12 messages each, of random
/// words over a vocabulary like a heavy user's, one every 10 minutes.
fn seed_sessions(f: &Fixture, sessions: i64) {
    const COMMON: &[&str] = &[
        "the", "fix", "test", "error", "run", "build", "file", "add", "change", "check", "branch",
        "commit", "review", "index", "query", "session", "worktree", "agent", "window", "render",
        "panel", "sidebar", "history", "search", "page", "list", "row", "jump", "quick", "zoom",
        "yank", "vault", "xterm", "keep", "open", "close",
    ];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    let syllables = [
        "ka", "re", "sto", "mi", "lu", "an", "ver", "po", "di", "gem", "ul", "tra", "be", "so",
        "nix", "ja", "qu", "wo", "ze", "fy", "hal", "co", "ri", "ex",
    ];
    let vocab: Vec<String> = (0..3000)
        .map(|i| match i % 3 {
            0 => COMMON[i / 3 % COMMON.len()].to_owned(),
            _ => (0..2 + i % 3)
                .map(|j| syllables[(i * 7 + j * 13) % syllables.len()])
                .collect(),
        })
        .collect();
    let tx = f.index.conn.unchecked_transaction().unwrap();
    let mut session = tx
        .prepare(
            "INSERT INTO sessions (id, harness, native_id, title, cwd, place, path, last_ms) \
             VALUES (?1, 'claude', ?2, ?3, '/code/p', 'code/p', '/t', ?4)",
        )
        .unwrap();
    let mut item = tx
        .prepare(
            "INSERT INTO items (id, session_id, file_id, role, text) VALUES (?1, ?2, 0, ?3, ?4)",
        )
        .unwrap();
    for s in 0..sessions {
        let start = 1_700_000_000_000 + s * 600_000;
        let title = &vocab[next(vocab.len())];
        let last_ms = start + 11_000;
        session
            .execute(params![s + 1, format!("s{s}"), title, last_ms])
            .unwrap();
        for m in 0..12_i64 {
            let count = 20 + next(120);
            let text: Vec<&str> = (0..count)
                .map(|_| vocab[next(vocab.len())].as_str())
                .collect();
            let id = (start + m * 1000) << TIME_SHIFT;
            item.execute(params![id, s + 1, m % 2, text.join(" ")])
                .unwrap();
        }
        refresh_text(&tx, &Texts::default(), s + 1).unwrap();
    }
    drop((session, item));
    tx.commit().unwrap();
}

/// First-page latency for single-letter searches over 6400
/// sessions of 12 messages each. A wall-clock budget, so it runs alone,
/// outside the gate: `just bench-history`.
#[test]
#[ignore = "wall-clock budget; run alone with `just bench-history`"]
fn a_one_letter_browse_answers_within_50_ms_over_thousands_of_sessions() {
    let f = Fixture::new();
    seed_sessions(&f, 6400);
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let letters: Vec<String> = ('a'..='z').map(String::from).collect();
    // Warm the page cache, as a running chasmd has it.
    for q in &letters {
        searcher.browse(q, &Filter::default(), None, 50).unwrap();
    }
    let mut times: Vec<Duration> = Vec::new();
    for _ in 0..3 {
        for q in &letters {
            let t = Instant::now();
            let page = searcher.browse(q, &Filter::default(), None, 50).unwrap();
            times.push(t.elapsed());
            assert!(page.hits.len() <= 50);
        }
    }
    times.sort();
    let p95 = times[times.len() * 95 / 100];
    assert!(
        p95 < Duration::from_millis(50),
        "p95 {p95:?}, slowest {:?}",
        times.last()
    );
}

fn consult_log(f: &Fixture) -> chasm_config::HiddenSource {
    let [mut source, _] = chasm_config::HiddenSource::consult_llm(|_| None, f.tmp.path());
    source.path = f.path("state/history.jsonl");
    source
}

fn consult_line(backend: &str, thread: &str) -> String {
    format!(
        r#"{{"ts":"2026-01-01T00:00:00Z","backend":"{backend}","thread_id":"{thread}","success":true}}"#
    ) + "\n"
}

fn append(path: &Path, text: &str) {
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn listed(f: &Fixture, q: &str) -> (Vec<String>, Vec<String>, Vec<String>) {
    let all = |hidden| {
        let filter = Filter {
            hidden,
            ..Filter::default()
        };
        browse_all(f, q, &filter, 50).concat()
    };
    let searched = f.search(q).into_iter().map(|h| h.native_id).collect();
    (all(false), searched, all(true))
}

#[test]
fn sessions_a_tool_logged_are_hidden_from_lists_and_search_but_kept_ones_are_not() {
    let mut f = Fixture::new();
    for (i, sid) in ["mine", "c1", "c2", "c3"].into_iter().enumerate() {
        claude_session(&f, sid, "/code/a", i as u32, "yak shaving", "done");
    }
    f.sync();
    let log = consult_log(&f);
    // No log yet: nothing hidden.
    assert_eq!(
        f.index.sync_hidden(std::slice::from_ref(&log)).unwrap(),
        HiddenStats::default()
    );
    append(
        &log.path,
        &(consult_line("claude_cli", "c1")
            + &consult_line("codex_cli", "c2")
            + "not json\n"
            + &consult_line("api", "c3")),
    );
    let s = f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    // c2 is logged as a Codex session, not the Claude one indexed.
    assert_eq!((s.read, s.hidden), (1, 2));
    let (browsed, searched, all) = listed(&f, "yak");
    assert_eq!(browsed, ["c3", "c2", "mine"]);
    assert_eq!(searched, ["c3", "c2", "mine"]);
    assert_eq!(all, ["c3", "c2", "c1", "mine"]);
    assert_eq!(ids(&f.search("")), ["c3", "c2", "mine"]);
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    // A lookup of one still finds it.
    assert!(searcher.session(Harness::Claude, "c1").unwrap().is_some());

    // Only the new line is read; a line still being written waits.
    append(&log.path, &consult_line("claude_cli", "c3"));
    append(&log.path, r#"{"backend":"claude_cli","thread_id":"mi"#);
    let s = f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    append(&log.path, "ne\"}\n");
    let s = f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    assert_eq!(listed(&f, "yak").0, ["c2"]);
    // Unchanged: nothing read.
    assert_eq!(
        f.index.sync_hidden(std::slice::from_ref(&log)).unwrap(),
        HiddenStats::default()
    );

    // A session chasm runs stays listed.
    let kept = [(Harness::Claude, "mine".to_owned())];
    assert_eq!(f.index.keep(&kept).unwrap(), 1);
    assert_eq!(f.index.keep(&kept).unwrap(), 0);
    assert_eq!(listed(&f, "yak").0, ["c2", "mine"]);
    assert_eq!(ids(&f.search("")), ["c2", "mine"]);

    // A session logged before its transcript is indexed is hidden once it is.
    append(&log.path, &consult_line("claude_cli", "late"));
    f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    claude_session(&f, "late", "/code/a", 9, "yak", "ok");
    f.sync();
    assert_eq!(listed(&f, "yak").0, ["c2", "mine"]);

    // A log no longer configured hides nothing.
    f.index.sync_hidden(&[]).unwrap();
    assert_eq!(listed(&f, "yak").0, ["late", "c3", "c2", "c1", "mine"]);
}

/// Sessions chasm side chats ran are left out of lists and search, kept or
/// not and with the hidden ones listed, until they are no longer named.
#[test]
fn side_chats_sessions_are_never_listed() {
    let mut f = Fixture::new();
    for (i, sid) in ["main", "side"].into_iter().enumerate() {
        claude_session(&f, sid, "/code/a", i as u32, "yak shaving", "done");
    }
    f.sync();
    let both = [
        (Harness::Claude, "main".to_owned()),
        (Harness::Claude, "side".to_owned()),
    ];
    f.index.keep(&both).unwrap();
    let side: HashSet<_> = [both[1].clone()].into();
    f.index.set_side_chats(&side).unwrap();
    let main = vec!["main".to_owned()];
    assert_eq!(listed(&f, "yak"), (main.clone(), main.clone(), main));
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    assert!(searcher.session(Harness::Claude, "side").unwrap().is_some());
    f.index.set_side_chats(&HashSet::new()).unwrap();
    assert_eq!(listed(&f, "yak").0, ["side", "main"]);
}

/// A session placed in a directory is listed and found by it, not by the
/// one its file names, and again once its file was read anew.
#[test]
fn a_placed_session_is_listed_where_it_is() {
    let mut f = Fixture::new();
    claude_session(&f, "moved", "/code/proj/old", 0, "yak", "ok");
    f.sync();
    let places = [(Harness::Claude, "moved".to_owned(), "/code/proj/new".into())];
    let here = |f: &Fixture, dir: &str| {
        let filter = Filter {
            scope: Some(Scope {
                roots: vec![(dir.into(), true)],
                ..Scope::default()
            }),
            ..Filter::default()
        };
        browse_all(f, "", &filter, 5).concat()
    };
    f.index.place(&places).unwrap();
    for _ in 0..2 {
        assert_eq!(here(&f, "/code/proj/new"), ["moved"]);
        assert!(here(&f, "/code/proj/old").is_empty());
        assert_eq!(f.search("new").len(), 1);
        assert!(f.search("old").is_empty());
        claude_session(&f, "moved", "/code/proj/old", 1, "yak again", "ok");
        f.sync();
        f.index.place(&places).unwrap();
    }
}

#[test]
fn a_rotated_log_is_read_again_and_keeps_what_it_hid() {
    let mut f = Fixture::new();
    for (i, sid) in ["c1", "c2", "c3"].into_iter().enumerate() {
        claude_session(&f, sid, "/code/a", i as u32, "yak", "ok");
    }
    f.sync();
    let log = consult_log(&f);
    append(
        &log.path,
        &(consult_line("claude_cli", "c1") + &consult_line("claude_cli", "c2")),
    );
    f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    assert_eq!(listed(&f, "yak").0, ["c3"]);
    // Truncated and written anew: shorter than what was read.
    fs::write(&log.path, consult_line("claude_cli", "c3")).unwrap();
    let s = f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    assert_eq!(listed(&f, "yak").0, Vec::<String>::new());
    // Replaced by a new file of the same size.
    for (i, sid) in ["d1", "d2"].into_iter().enumerate() {
        claude_session(&f, sid, "/code/a", 10 + i as u32, "yak", "ok");
    }
    f.sync();
    let tmp = f.path("state/new.jsonl");
    fs::write(&tmp, consult_line("claude_cli", "d1")).unwrap();
    fs::rename(&tmp, &log.path).unwrap();
    let s = f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    assert_eq!(listed(&f, "yak").0, ["d2"]);
    // Rewritten in place to the same size: d1 swapped for d2.
    let text = fs::read_to_string(&log.path).unwrap().replace("d1", "d2");
    OpenOptions::new()
        .write(true)
        .open(&log.path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let s = f.index.sync_hidden(std::slice::from_ref(&log)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    assert_eq!(listed(&f, "yak").0, Vec::<String>::new());
}

#[test]
fn sessions_a_tool_has_running_are_hidden_and_stay_hidden_once_done() {
    let mut f = Fixture::new();
    for (i, sid) in ["c1", "c2", "c3"].into_iter().enumerate() {
        claude_session(&f, sid, "/code/a", i as u32, "yak", "ok");
    }
    f.sync();
    let [_, mut runs] = chasm_config::HiddenSource::consult_llm(|_| None, f.tmp.path());
    runs.path = f.path("state/active/x").parent().unwrap().to_owned();
    // Written as consult-llm does: to a temporary file, renamed over.
    let run = |name: &str, thread: &str| {
        let text = format!(r#"{{"v":1,"backend":"claude_cli","thread_id":{thread}}}"#);
        let tmp = runs.path.join("next.tmp");
        fs::write(&tmp, text).unwrap();
        fs::rename(&tmp, runs.path.join(name)).unwrap();
    };
    // Not named yet, still being written, or not a run file.
    run("r1.json", "null");
    fs::write(runs.path.join("r2.json"), r#"{"backend":"claude_"#).unwrap();
    run("r3.json.tmp", r#""c3""#);
    let s = f.index.sync_hidden(std::slice::from_ref(&runs)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 0));
    assert_eq!(
        f.index.sync_hidden(std::slice::from_ref(&runs)).unwrap(),
        HiddenStats::default()
    );
    // Named, at the same size.
    run("r1.json", r#""c1""#);
    let s = f.index.sync_hidden(std::slice::from_ref(&runs)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    run("r2.json", r#""c2""#);
    let s = f.index.sync_hidden(std::slice::from_ref(&runs)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 1));
    assert_eq!(listed(&f, "yak").0, ["c3"]);
    // The runs end and their files go: what they named stays hidden.
    fs::remove_file(runs.path.join("r1.json")).unwrap();
    fs::remove_file(runs.path.join("r2.json")).unwrap();
    let s = f.index.sync_hidden(std::slice::from_ref(&runs)).unwrap();
    assert_eq!((s.read, s.hidden), (1, 0));
    assert_eq!(listed(&f, "yak").0, ["c3"]);
    fs::remove_dir_all(&runs.path).unwrap();
    f.index.sync_hidden(std::slice::from_ref(&runs)).unwrap();
    assert_eq!(listed(&f, "yak").0, ["c3"]);
}

#[test]
fn search_ranks_the_visible_name_and_checks_ownership_once_per_candidate() {
    let mut f = Fixture::new();
    claude_session(&f, "a", "/a", 1, "other topic", "done");
    claude_session(&f, "b", "/b", 2, "cafe menu tomorrow", "done");
    claude_session(&f, "c", "/c", 3, "unrelated", "done");
    f.sync();
    f.index.attribute(|_| Some("work".into())).unwrap();
    f.index
        .conn
        .execute(
            "UPDATE sessions SET title='cafe menu' WHERE native_id='c'",
            [],
        )
        .unwrap();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let names = [TitleMatch {
        harness: "claude".into(),
        native_id: "a".into(),
        profile: "work".into(),
        matched: 1,
        remaining: String::new(),
    }];
    let calls = std::cell::Cell::new(0);
    let hits = searcher
        .search_with_titles("cafe menu", None, 10, &names, |_, native, _| {
            calls.set(calls.get() + 1);
            match native {
                "a" => Some(SearchOwner {
                    id: "01JEB6R2A1B2C3D4E5F6G7H8J9".parse().unwrap(),
                    title: Some("Café menu"),
                    open: false,
                }),
                "c" => Some(SearchOwner {
                    id: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
                    title: Some("infra cleanup"),
                    open: true,
                }),
                _ => None,
            }
        })
        .unwrap();
    assert_eq!(calls.get(), 3);
    assert_eq!(ids(&hits), ["a", "b"]);
}

#[test]
fn displayed_name_beats_newer_names_and_messages_before_the_cutoff() {
    let mut f = Fixture::new();
    claude_session(&f, "a", "/a", 1, "other topic", "done");
    for n in 2..55 {
        claude_session(&f, &format!("s{n}"), "/b", n, "add more", "added");
    }
    f.sync();
    f.index.attribute(|_| Some("work".into())).unwrap();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let names = [TitleMatch {
        harness: "claude".into(),
        native_id: "a".into(),
        profile: "work".into(),
        matched: 1,
        remaining: String::new(),
    }];
    let hits = searcher
        .search_with_titles("add", Some("work"), 1, &names, |_, native, _| {
            (native == "a").then(|| SearchOwner {
                id: "01JEB6R2A1B2C3D4E5F6G7H8J9".parse().unwrap(),
                open: false,
                title: Some("Add"),
            })
        })
        .unwrap();
    assert_eq!(ids(&hits), ["a"]);
    assert_eq!(f.search("")[0].native_id, "s54");
    assert_eq!(f.search("add")[0].native_id, "s54");
}

#[test]
fn open_breaks_ties_and_a_prompt_can_beat_scattered_name_words() {
    let mut f = Fixture::new();
    claude_session(&f, "a", "/a", 1, "restore project", "restoring projects");
    claude_session(&f, "b", "/b", 2, "restore deleted project", "done");
    claude_session(&f, "c", "/c", 3, "files", "restore project");
    claude_session(&f, "d", "/d", 4, "tabs", "restore projects");
    claude_session(&f, "e", "/e", 5, "restore project files", "done");
    f.sync();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let hits = searcher
        .search_with_titles("restore project", None, 10, &[], |_, native, _| {
            (native == "a").then(|| SearchOwner {
                id: "01JEB6R2A1B2C3D4E5F6G7H8J9".parse().unwrap(),
                open: true,
                title: Some("unrelated"),
            })
        })
        .unwrap();
    assert_eq!(ids(&hits), ["e", "a", "b", "c", "d"]);
    assert_eq!(hits[1].snippet.as_ref().unwrap().role, Role::User);
    assert_eq!(ids(&f.search("restore project ")), ["a", "e", "b", "c"]);
}

#[test]
fn chasm_title_matches_obey_profiles_limits_and_history_paging() {
    let mut f = Fixture::new();
    claude_session(&f, "a", "/a", 1, "first", "done");
    claude_session(&f, "b", "/b", 2, "second", "done");
    f.sync();
    f.index.attribute(|_| Some("work".into())).unwrap();
    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let names = [("a", "work"), ("b", "other")].map(|(native_id, profile)| TitleMatch {
        harness: "claude".into(),
        native_id: native_id.into(),
        profile: profile.into(),
        matched: 1,
        remaining: String::new(),
    });
    let search = |q, profile, limit| {
        searcher
            .search_with_titles(q, profile, limit, &names, |_, _, _| None)
            .unwrap()
    };
    assert!(search("alias", Some("other"), 10).is_empty());
    let hits = search("alias", None, 10);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].native_id, "a");
    assert_eq!(search("first", None, 10).len(), 1);
    assert_eq!(search("second", None, 1)[0].native_id, "b");
    let page = |after| {
        searcher
            .browse_with_titles("second", &Filter::default(), Order::Best, after, 1, &names)
            .unwrap()
    };
    let first = page(None);
    assert_eq!(first.hits[0].native_id, "b");
    let second = page(Some(first.next.unwrap()));
    assert_eq!(second.hits[0].native_id, "a");
    assert!(second.next.is_none());
}

/// Each session takes the profile its owner names, again whenever that
/// changes, and searches and browses of a profile list only its sessions.
#[test]
fn sessions_are_found_by_the_profile_they_are_attributed_to() {
    let mut f = Fixture::new();
    claude_session(&f, "c1", "/code/a", 1, "deploy the app", "deployed");
    claude_session(&f, "c2", "/work/b", 2, "deploy the api", "deployed");
    fs::write(
        f.path("pi/sessions/--work--/2026-01-01T00-05-00-000Z_p1.jsonl"),
        r#"{"type":"session","id":"p1","timestamp":"2026-01-01T00:05:00.000Z","cwd":"/work/b"}
{"type":"message","timestamp":"2026-01-01T00:05:01.000Z","message":{"role":"user","content":[{"type":"text","text":"deploy from pi"}]}}
"#,
    )
    .unwrap();
    f.sync();
    let by_cwd = |o: &Owned<'_>| match o.cwd.starts_with("/work") {
        true => Some("work".to_owned()),
        false => Some("personal".to_owned()),
    };
    assert_eq!(f.index.attribute(by_cwd).unwrap(), 3);
    assert_eq!(f.index.attribute(by_cwd).unwrap(), 0);

    let searcher = Searcher::open(&f.tmp.path().join(INDEX_FILE)).unwrap();
    let search = |q: &str, profile| {
        let hits = searcher.search_in(q, profile, 20).unwrap();
        hits.into_iter()
            .map(|h| (h.native_id, h.profile.unwrap()))
            .collect::<Vec<_>>()
    };
    let pair = |id: &str, p: &str| (id.to_owned(), p.to_owned());
    assert_eq!(
        search("deploy", Some("work")),
        [pair("p1", "work"), pair("c2", "work")]
    );
    assert_eq!(search("", Some("personal")), [pair("c1", "personal")]);
    assert_eq!(search("deploy", None).len(), 3);
    let browse = |f: &Fixture, profile: Option<&str>| {
        let filter = Filter {
            profile: profile.map(str::to_owned),
            ..Filter::default()
        };
        browse_all(f, "deploy", &filter, 10).concat()
    };
    assert_eq!(browse(&f, Some("personal")), ["c1"]);
    assert_eq!(browse(&f, Some("work")), ["p1", "c2"]);
    assert_eq!(browse(&f, None), ["p1", "c2", "c1"]);

    // An owner that no longer knows a session leaves it in no profile.
    let only_pi = |o: &Owned<'_>| (o.harness == Harness::Pi).then(|| "work".to_owned());
    assert_eq!(f.index.attribute(only_pi).unwrap(), 2);
    assert_eq!(browse(&f, Some("work")), ["p1"]);
    assert_eq!(browse(&f, None), ["p1", "c2", "c1"]);
}

#[test]
fn bulk_sync_restores_writer_defaults() {
    let mut f = Fixture::new();
    for i in 0..BULK_SYNC_FILES {
        let sid = format!("s{i:03}");
        fs::write(
            f.path(&format!("claude/projects/-a/{sid}.jsonl")),
            claude_line(&sid, "user", "2026-01-01T00:00:00Z", &format!("token_{i}")),
        )
        .unwrap();
    }
    let stats = f.sync();
    assert_eq!(stats.replaced, BULK_SYNC_FILES);
    assert_eq!(ids(&f.search("token_0")), ["s000"]);
    assert_eq!(
        ids(&f.search(&format!("token_{}", BULK_SYNC_FILES - 1))),
        [format!("s{:03}", BULK_SYNC_FILES - 1)]
    );

    let check_defaults = |conn: &Connection| {
        let cache: i64 = conn
            .pragma_query_value(None, "cache_size", |r| r.get(0))
            .unwrap();
        assert_eq!(cache, -DEFAULT_CACHE_KB);
        let ckpt: i64 = conn
            .pragma_query_value(None, "wal_autocheckpoint", |r| r.get(0))
            .unwrap();
        assert_eq!(ckpt, DEFAULT_WAL_AUTOCHECKPOINT);
        let mode: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let sync: i64 = conn
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1); // NORMAL
        for tbl in FTS_TABLES {
            let am: i64 = conn
                .query_row(
                    &format!("SELECT v FROM {tbl}_config WHERE k = 'automerge'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(am, DEFAULT_FTS_AUTOMERGE, "{tbl} automerge");
            let cm: i64 = conn
                .query_row(
                    &format!("SELECT v FROM {tbl}_config WHERE k = 'crisismerge'"),
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(cm, DEFAULT_FTS_CRISISMERGE, "{tbl} crisismerge");
        }
    };
    check_defaults(&f.index.conn);

    // Stopping mid-bulk-sync also restores every default.
    for i in BULK_SYNC_FILES..(BULK_SYNC_FILES * 2) {
        let sid = format!("s{i:03}");
        fs::write(
            f.path(&format!("claude/projects/-a/{sid}.jsonl")),
            claude_line(&sid, "user", "2026-01-01T00:00:00Z", &format!("token_{i}")),
        )
        .unwrap();
    }
    let stop = AtomicBool::new(true);
    f.index
        .sync(SyncOptions {
            readers: 2,
            stop: &stop,
            progress: &mut |_, _| {},
        })
        .unwrap();
    check_defaults(&f.index.conn);
}

#[test]
fn initial_sync_with_external_metadata_refreshes_sessions_text_once() {
    let mut f = Fixture::new();
    let agy_root = f.path("agy");
    fs::create_dir_all(agy_root.join("conversations")).unwrap();
    let logs = agy_root.join("brain/g1/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(agy_root.join("conversations/g1.db"), "").unwrap();
    fs::write(
        logs.join("transcript_full.jsonl"),
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-01-01T00:00:00Z","content":"<USER_REQUEST>\ninitial prompt\n</USER_REQUEST>"}"#,
    )
    .unwrap();
    let db = Connection::open(agy_root.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (conversation_id TEXT, title TEXT, workspace_uris TEXT, nesting_depth INTEGER);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO conversation_summaries VALUES ('g1', 'Named Title', '[\"file:///work/alpha\"]', 0)",
        [],
    )
    .unwrap();
    drop(db);

    TEXT_REFRESHES.set(0);
    f.sync();
    assert_eq!(TEXT_REFRESHES.get(), 1);
    let hits = f.search("Named Title");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Named Title");
    assert_eq!(hits[0].cwd, crate::canonical_dir("/work/alpha"));
}

#[test]
fn browse_best_message_handles_title_only_and_early_rare_word_hits() {
    use std::fmt::Write as _;
    let mut f = Fixture::new();
    let proj = f.path("claude/projects/-w");
    fs::create_dir_all(&proj).unwrap();

    // s1: rareword only in title, commonword in every message.
    // s2: rareword only in earliest message, commonword in every message.
    for (sid, title, early_rare) in [("s1", "rareword title", false), ("s2", "plain title", true)] {
        let mut body = String::new();
        writeln!(
            body,
            r#"{{"type":"custom-title","sessionId":"{sid}","customTitle":"{title}"}}"#
        )
        .unwrap();
        for j in 0..20 {
            let extra = if early_rare && j == 0 {
                " rareword"
            } else {
                ""
            };
            writeln!(
                body,
                r#"{{"type":"user","sessionId":"{sid}","cwd":"/w","timestamp":"2026-01-01T00:00:{j:02}Z","message":{{"content":"msg {j} commonword{extra}"}}}}"#
            )
            .unwrap();
        }
        fs::write(proj.join(format!("{sid}.jsonl")), &body).unwrap();
    }
    f.sync();
    let searcher = Searcher::open(&f.path(INDEX_FILE)).unwrap();
    let filter = Filter::default();

    // Single rare word: s1 has no snippet (title-only), s2 finds msg 0.
    let page = searcher
        .browse_with_titles("rareword ", &filter, Order::Best, None, 10, &[])
        .unwrap();
    let s1 = page.hits.iter().find(|h| h.native_id == "s1").unwrap();
    let s2 = page.hits.iter().find(|h| h.native_id == "s2").unwrap();
    assert!(s1.snippet.is_none());
    assert!(s2.snippet.as_ref().unwrap().text.contains("msg 0"));

    // Multi-word (rareword + commonword): s1 falls back to newest commonword
    // message (msg 19); s2 finds msg 0 which holds both words.
    let page = searcher
        .browse_with_titles("rareword commonword ", &filter, Order::Best, None, 10, &[])
        .unwrap();
    let s1 = page.hits.iter().find(|h| h.native_id == "s1").unwrap();
    let s2 = page.hits.iter().find(|h| h.native_id == "s2").unwrap();
    assert!(s1.snippet.as_ref().unwrap().text.contains("msg 19"));
    assert!(s2.snippet.as_ref().unwrap().text.contains("msg 0"));
}
