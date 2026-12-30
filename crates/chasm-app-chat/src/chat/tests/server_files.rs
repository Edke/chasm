//! A chat on a server names the server's files, never this machine's.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use chasm_protocol::{ProjectId, WorktreeRef};
use chasm_ui::inline_text::Link;

use super::remote_files::{Fixture, fixture_with, png};
use super::*;
use crate::chat::file_links::ViewFile;

type Viewed = Rc<RefCell<Vec<(PathBuf, Option<u32>)>>>;

/// The chat in the folder `sub` of a worktree at `root`, a path this machine
/// has too.
fn chat_in(
    root: &std::path::Path,
    rows: Vec<chasm_protocol::TimelineRow>,
    cx: &mut TestAppContext,
) -> (Fixture, Viewed, VisualTestContext) {
    let (it, mut cx) = fixture_with(live(1, ""), rows, cx);
    let cx = &mut cx;
    let viewed: Viewed = Rc::default();
    let seen = viewed.clone();
    cx.update(|_, cx| {
        cx.subscribe(&it.chat, move |_, view: &ViewFile, _| {
            seen.borrow_mut().push((view.path.clone(), view.line));
        })
        .detach();
    });
    let root = root.to_str().unwrap().to_owned();
    it.chat.update(cx, |chat, cx| {
        let mut session = facts(chasm_model::Harness::Claude, format!("{root}/sub"));
        let worktree = WorktreeRef {
            project: ProjectId("p".into()),
            path: root,
        };
        session.worktree = Some((worktree, None));
        chat.facts = Some(session);
        chat.style_links(false, cx);
    });
    (it, viewed, cx.clone())
}

impl Fixture {
    fn cited(&self, text: &str, cx: &mut VisualTestContext) -> Option<Link> {
        let links = (self.chat).read_with(cx, |chat, _| chat.markup.file_links.clone());
        links.unwrap()(text, false)
    }

    fn linked(&self, target: &str, cx: &mut VisualTestContext) -> Option<Link> {
        let links = (self.chat).read_with(cx, |chat, _| chat.markup.explicit_link.clone());
        links.unwrap()(target)
    }

    fn click(&self, link: Option<Link>, cx: &mut VisualTestContext) {
        let Some(Link::Action(link)) = link else {
            panic!("no link");
        };
        cx.update(|window, cx| (link.open)(window, cx));
        self.server.tell(&self.hub, cx);
    }
}

#[gpui::test]
fn links_open_the_servers_files(cx: &mut TestAppContext) {
    let here = tempfile::tempdir().unwrap();
    std::fs::create_dir(here.path().join("sub")).unwrap();
    for name in ["main.rs", "only-here.rs", "shot.png"] {
        std::fs::write(here.path().join(name), "this machine's").unwrap();
    }
    let (it, viewed, mut cx) = chat_in(here.path(), Vec::new(), cx);
    let cx = &mut cx;
    let at = |name: &str| here.path().join(name);
    it.server
        .serve(at("main.rs").to_str().unwrap(), b"fn main() {}", 1);
    it.server
        .serve(at("shot.png").to_str().unwrap(), &png(9), 1);
    it.server.serve("~/notes.txt", b"n", 1);

    // Citations link once the server says the file is there.
    for text in ["main.rs:4", "only-here.rs", "~/notes.txt"] {
        assert!(it.cited(text, cx).is_none(), "{text}");
    }
    it.server.tell(&it.hub, cx);
    assert!(it.cited("only-here.rs", cx).is_none());
    let link = it.cited("main.rs:4", cx);
    it.click(link, cx);
    let link = it.cited("~/notes.txt", cx);
    it.click(link, cx);
    assert_eq!(
        viewed.take(),
        [
            (at("main.rs"), Some(4)),
            (PathBuf::from("~/notes.txt"), None)
        ]
    );

    // A link the agent wrote is one before that: the first file there is
    // opens, or the viewer says why none does.
    let link = it.linked("main.rs#L2", cx);
    it.click(link, cx);
    let link = it.linked("gone.md", cx);
    it.click(link, cx);
    assert_eq!(
        viewed.take(),
        [(at("main.rs"), Some(2)), (at("sub/gone.md"), None)]
    );
    let link = it.linked("~/notes.txt:3", cx);
    it.click(link, cx);
    assert_eq!(viewed.take(), [(PathBuf::from("~/notes.txt"), Some(3))]);
    assert!(it.linked("mailto:a@b.c", cx).is_none());

    // An image shows in the chat's viewer, as the server has it.
    let link = it
        .linked("../shot.png", cx)
        .or_else(|| it.linked("shot.png", cx));
    it.click(link, cx);
    it.chat.update(cx, |chat, cx| {
        let (copy, named) = chat.viewed_file(cx).expect("the image shows");
        assert!(named && copy != at("shot.png"));
        assert_eq!(std::fs::read(&copy).unwrap(), png(9));
        let file = chat.image_menu_file(&copy, cx).unwrap();
        assert!(!file.host.is_local());
        assert_eq!(file.path, "shot.png");
    });
    assert!(viewed.take().is_empty());
}

/// An image that a reply shows, or that a call read there, shows from a
/// copy, never from what this machine has at the path.
#[gpui::test]
fn an_image_a_reply_shows_comes_from_the_server(cx: &mut TestAppContext) {
    use chasm_model::{ImageFrom, ToolImage, ToolKind, ToolOutcome, ToolResult};
    use chasm_protocol::{FetchBody, FetchReq};
    let here = tempfile::tempdir().unwrap();
    std::fs::create_dir(here.path().join("sub")).unwrap();
    let path = here.path().join("sub/shot.png");
    std::fs::write(&path, png(1)).unwrap();
    let text = "Look: ![shot](shot.png)";
    let mut call = reply(2, "", chasm_model::ItemStatus::Complete);
    call.item.body = ItemBody::ToolCall {
        tool: ToolKind::Read,
        name: "Read".into(),
        input: serde_json::json!({"file_path": path}),
        result: Some(ToolResult {
            outcome: ToolOutcome::Success,
            preview: "[image]".into(),
            full: None,
            patch: Vec::new(),
            exit_code: None,
            images: vec![ToolImage {
                from: ImageFrom::File {
                    path: path.display().to_string(),
                },
                size: Some((4, 3)),
                of: None,
            }],
        }),
        ended_ms: None,
        live_tail: None,
    };
    let rows = vec![reply(1, text, chasm_model::ItemStatus::Complete), call];
    let (it, _, mut cx) = chat_in(here.path(), rows, cx);
    let cx = &mut cx;
    let bounds = |cx: &mut VisualTestContext| {
        cx.run_until_parked_with_frame();
        it.chat.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        cx.debug_bounds("markdown-image")
    };
    assert!(bounds(cx).is_none());
    it.server.tell(&it.hub, cx);
    assert!(bounds(cx).is_none(), "drew this machine's image");
    it.server.serve(path.to_str().unwrap(), &png(2), 1);
    cx.update(|_, cx| {
        let files = crate::server_files::ServerFiles::global(cx);
        files.update(cx, |files, _| files.age());
    });
    assert!(bounds(cx).is_none());
    it.server.tell(&it.hub, cx);
    assert!(bounds(cx).is_some());
    let gallery = it.chat.update(cx, |chat, cx| chat.gallery(cx));
    assert_eq!(gallery.len(), 1);

    let asked = it.hub.read_with(cx, |hub, _| {
        (hub.asked().iter())
            .find(|(_, what)| matches!(what, FetchReq::ToolImage { .. }))
            .map(|(id, _)| *id)
    });
    it.hub.update(cx, |hub, cx| {
        let body = FetchBody::ToolImage { path: path.clone() };
        hub.answer(asked.expect("the image asked for"), Ok(body), cx);
    });
    it.server.tell(&it.hub, cx);
    find::tests::frames(cx);
    let preview = cx.debug_bounds("tool-inline-image-0").unwrap();
    cx.simulate_click(preview.center(), gpui::Modifiers::none());
    find::tests::frames(cx);
    it.chat.update(cx, |chat, cx| {
        let (copy, named) = chat.viewed_file(cx).expect("the image shows");
        assert!(named && copy != path);
        assert_eq!(std::fs::read(&copy).unwrap(), png(2));
    });
}

/// `@` completes from the list that the server makes.
#[gpui::test]
fn at_completes_the_servers_files(cx: &mut TestAppContext) {
    let here = tempfile::tempdir().unwrap();
    std::fs::create_dir(here.path().join("sub")).unwrap();
    std::fs::write(here.path().join("sub/mainly-here.rs"), "").unwrap();
    let (it, _, mut cx) = chat_in(here.path(), Vec::new(), cx);
    let cx = &mut cx;
    let there = here.path().join("sub/main-there.rs");
    it.server.serve(there.to_str().unwrap(), b"x", 1);
    cx.simulate_input("@main");
    cx.run_until_parked_with_frame();
    cx.run_until_parked_with_frame();
    let shown = it.chat.read_with(cx, |chat, _| {
        (chat.completing.entries.iter())
            .map(|entry| match &entry.choice {
                completion::Choice::File(path) => path.clone(),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(shown, ["sub/main-there.rs"]);
}

/// Hashes are the server's commits, asked for together, even where this
/// machine has a repository at the same path that names others.
#[gpui::test]
fn commit_hashes_link_to_the_servers_commits(cx: &mut TestAppContext) {
    use chasm_protocol::{FetchBody, FetchError, FetchReq, HistoryCommit};
    let here = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(here.path())
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "here"]);
    let local = git(&["rev-parse", "HEAD"]);
    let there = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
    let (it, _viewed, mut cx) = chat_in(here.path(), Vec::new(), cx);
    let cx = &mut cx;
    let opened: Rc<RefCell<Vec<String>>> = Rc::default();
    cx.update(|_, cx| {
        let opened = opened.clone();
        cx.subscribe(&it.chat, move |_, open: &crate::chat::OpenCommit, _| {
            opened.borrow_mut().push(open.commit.oid.clone());
        })
        .detach();
    });
    let asked = |cx: &mut VisualTestContext| {
        cx.run_until_parked_with_frame();
        it.hub.read_with(cx, |hub, _| {
            let asked = hub.asked().iter().filter_map(|(req, what)| match what {
                FetchReq::NamedCommits { hashes, worktree } => {
                    assert_eq!(worktree.path, here.path().to_str().unwrap());
                    Some((*req, hashes.clone()))
                }
                _ => None,
            });
            asked.collect::<Vec<_>>()
        })
    };

    for hash in [&there[..7], &local] {
        assert!(it.cited(hash, cx).is_none());
    }
    let all = asked(cx);
    let [(req, hashes)] = &all[..] else {
        panic!("{all:?}");
    };
    let commit = HistoryCommit {
        oid: there.into(),
        parents: Vec::new(),
        subject: "there".into(),
        body: String::new(),
        body_cut: false,
        author: "A".into(),
        authored_ms: 0,
        committed_ms: 0,
        turn: None,
        pushed: false,
        cut_off: false,
    };
    let commits = (hashes.iter())
        .map(|hash| there.starts_with(hash.as_str()).then(|| commit.clone()))
        .collect();
    let body = Ok(FetchBody::NamedCommits { commits });
    it.hub.update(cx, |hub, cx| hub.answer(*req, body, cx));
    cx.run_until_parked_with_frame();
    assert!(it.cited(&local, cx).is_none());
    let link = it.cited(&there[..7], cx);
    it.click(link, cx);
    assert_eq!(opened.take(), [there]);

    // An older server can't tell, and the hash stays text.
    assert!(it.cited("abcdef12", cx).is_none());
    let (req, _) = asked(cx).pop().unwrap();
    let old = Err(FetchError::Unsupported {});
    it.hub.update(cx, |hub, cx| hub.answer(req, old, cx));
    cx.run_until_parked_with_frame();
    assert!(it.cited("abcdef12", cx).is_none());
}
