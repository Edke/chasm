//! The panel driven as a view, its fetches answered by hand.

use chasm_protocol::{FetchError, ProjectId};
use gpui::{TestAppContext, VisualTestContext};

use super::*;
use crate::sync::{Fetched, SyncHub};

mod acting;
mod arrival;
mod clicking;
mod columns;
mod crashed;
mod drafts;
mod memory;
mod reading;
pub(crate) mod recipient;
mod said;
mod server;
pub(crate) mod threads;
mod timeline;
mod together;
mod unchanged;
mod whole;

fn worktree() -> WorktreeRef {
    WorktreeRef {
        project: ProjectId("p".into()),
        path: "/w".into(),
    }
}

fn recipient(working: bool) -> Recipient {
    Recipient {
        id: format!("{:026}", 1).parse().unwrap(),
        title: "agent".into(),
        working,
        harness: None,
    }
}

fn answer(
    view: &Entity<ChangesView>,
    req: FetchId,
    body: Result<FetchBody, FetchError>,
    cx: &mut VisualTestContext,
) {
    view.update(cx, |view, cx| view.fetched(&Fetched { req, body }, cx));
    cx.run_until_parked_with_frame();
}

/// Answers the read of the worktree's state, which the history and the list
/// wait for.
fn state_told(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
    // One asked for again since is read again first.
    while state_counted(view, None, cx) {}
}

/// The same, `moved` changes having been counted before it, answering one
/// read of it; false if none is out.
fn state_counted(
    view: &Entity<ChangesView>,
    moved: Option<u64>,
    cx: &mut VisualTestContext,
) -> bool {
    let Some(req) = view.read_with(cx, |view, _| view.acting.asked()) else {
        return false;
    };
    let state = Box::default();
    answer(view, req, Ok(FetchBody::GitState { state, moved }), cx);
    true
}

fn listing(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<FetchId> {
    state_told(view, cx);
    view.read_with(cx, |view, _| view.listing_req.as_ref().map(|(id, _)| *id))
}

#[track_caller]
fn listed(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
    listed_files(view, &["a.txt"], cx);
}

/// Answers the list asked for with `paths`, which show without waiting for
/// the commits.
#[track_caller]
pub(crate) fn listed_files(view: &Entity<ChangesView>, paths: &[&str], cx: &mut VisualTestContext) {
    told_files(view, paths, cx);
    show_what_is_read(view, cx);
}

/// Has the panel show what it has, as it does in a moment by itself.
fn show_what_is_read(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        view.arrival = None;
        cx.notify();
    });
    cx.run_until_parked_with_frame();
}

/// Answers the list asked for with `paths`.
#[track_caller]
fn told_files(view: &Entity<ChangesView>, paths: &[&str], cx: &mut VisualTestContext) {
    let req = listing(view, cx).expect("the list asked for");
    let changes = Changes {
        files: paths
            .iter()
            .map(|path| ChangedFile {
                path: (*path).into(),
                old_path: None,
                status: 'M',
                lines: Some((1, 1)),
                whitespace_only: false,
            })
            .collect(),
        live: true,
        ..Changes::default()
    };
    answer(view, req, Ok(FetchBody::Changes { changes }), cx);
}

fn patched(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
    cx.run_until_parked_with_frame();
    let req = view.read_with(cx, |view, _| view.asked.first().map(|a| a.id));
    let hunk = chasm_model::Hunk {
        old_start: 1,
        new_start: 1,
        lines: vec!["-a".into(), "+b".into()],
    };
    let patch = FilePatch::Hunks {
        hunks: vec![hunk],
        within: Vec::new(),
        truncated: false,
        ends: None,
        ids: Default::default(),
    };
    answer(
        view,
        req.expect("the patch asked for"),
        Ok(FetchBody::ChangedFile { patch }),
        cx,
    );
}

/// The seen count the panel waits past, if it waits.
fn watched(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<(FetchId, u64)> {
    view.read_with(cx, |view, _| match &view.watch_req {
        Some((id, FetchReq::FilesMoved { seen, .. })) => Some((*id, *seen)),
        _ => None,
    })
}

fn moved(view: &Entity<ChangesView>, moved: u64, cx: &mut VisualTestContext) {
    let (req, _) = watched(view, cx).expect("waiting");
    answer(view, req, Ok(FetchBody::FilesMoved { moved }), cx);
}

/// The panel reads the changes again as the files change and as a
/// turn ends, keeping the file shown and the comment being written,
/// and a change while a read is out reads again after it.
#[gpui::test]
fn the_panel_reads_the_changes_again_as_they_change(cx: &mut TestAppContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_watching(true, cx);
        view.set_target(Some(worktree()), Some(recipient(true)), cx);
    });
    // Without a count from before the state, the first answer may follow a
    // change the list missed: read again.
    listed(&view, cx);
    assert_eq!(watched(&view, cx).map(|(_, seen)| seen), Some(0));
    moved(&view, 10, cx);
    assert_eq!(watched(&view, cx).map(|(_, seen)| seen), Some(10));
    listed(&view, cx);
    patched(&view, cx);
    assert_eq!(listing(&view, cx), None);

    // The files changed: read again; changed again meanwhile: read
    // again after.
    moved(&view, 11, cx);
    assert!(listing(&view, cx).is_some());
    moved(&view, 12, cx);
    listed(&view, cx);
    assert!(listing(&view, cx).is_some(), "read again after the change");
    listed(&view, cx);
    assert_eq!(listing(&view, cx), None);
    patched(&view, cx);
    view.read_with(cx, |view, _| {
        assert_eq!(view.selected_file().map(|f| f.path.as_str()), Some("a.txt"));
    });

    // While a comment is written, a change waits for it.
    view.update_in(cx, |view, window, cx| {
        view.press(0, 1, None, false, window, cx);
        view.open_draft(false, window, cx);
    });
    moved(&view, 13, cx);
    assert_eq!(listing(&view, cx), None);
    view.read_with(cx, |view, _| {
        let drafting = view.drafting.as_ref().expect("a comment being written");
        assert_eq!(drafting.path, "a.txt");
    });
    view.update_in(cx, |view, window, cx| view.cancel_comment(window, cx));
    assert!(listing(&view, cx).is_some(), "read once the comment went");
    listed(&view, cx);

    // The turn ended: read again.
    let asked = view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx)
    });
    assert!(asked);

    // Another worktree: the wait on the last one ends, and one on the
    // new one starts once its state is told.
    let (req, _) = watched(&view, cx).unwrap();
    let mut other = worktree();
    other.path = "/w2".to_owned();
    view.update(cx, |view, cx| {
        view.set_target(Some(other.clone()), Some(recipient(false)), cx)
    });
    state_told(&view, cx);
    let waits: Vec<_> = (fetches(&view, cx).into_iter())
        .map(|(_, what)| what)
        .filter(|what| {
            matches!(
                what,
                FetchReq::FilesMovedEnd { .. } | FetchReq::FilesMoved { .. }
            )
        })
        .collect();
    assert_eq!(
        waits[waits.len() - 2..],
        [
            FetchReq::FilesMovedEnd { req },
            FetchReq::FilesMoved {
                worktree: other,
                seen: 0
            }
        ]
    );

    // Hidden, it stops waiting; an answer still out is ignored.
    let (req, _) = watched(&view, cx).unwrap();
    view.update(cx, |view, cx| view.set_watching(false, cx));
    assert_eq!(
        fetches(&view, cx).last().map(|(_, a)| a.clone()),
        Some(FetchReq::FilesMovedEnd { req })
    );
    listed(&view, cx);
    answer(&view, req, Ok(FetchBody::FilesMoved { moved: 14 }), cx);
    assert_eq!((listing(&view, cx), watched(&view, cx)), (None, None));
}

/// What was asked for since the first `since` fetches, but for patches and
/// the wait for changes.
fn asked_since(
    view: &Entity<ChangesView>,
    since: usize,
    cx: &mut VisualTestContext,
) -> Vec<&'static str> {
    (fetches(view, cx)[since..].iter())
        .filter_map(|(_, what)| match what {
            FetchReq::GitState { .. } => Some("state"),
            FetchReq::WorktreeHistory { .. } => Some("history"),
            FetchReq::Changes { .. } => Some("files"),
            _ => None,
        })
        .collect()
}

/// Opened, opened again or on another worktree, the panel reads everything
/// once, and again only for a change after the count taken before that.
#[gpui::test]
fn opening_reads_everything_once_unless_it_changed(cx: &mut TestAppContext) {
    const ONCE: [&str; 3] = ["state", "history", "files"];
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    let told = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
        timeline::told(view, timeline::history(2, 1), cx);
        listed(view, cx);
    };
    let seen =
        |view: &Entity<ChangesView>, cx: &mut VisualTestContext| watched(view, cx).map(|w| w.1);
    view.update(cx, |view, cx| {
        view.set_watching(true, cx);
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    // Nothing waits before the count is known, and nothing is read before.
    assert_eq!(
        (seen(&view, cx), asked_since(&view, 0, cx).len()),
        (None, 1)
    );
    assert!(state_counted(&view, Some(7), cx));
    assert_eq!(seen(&view, cx), Some(7));
    told(&view, cx);
    // The wait runs out with nothing changed.
    moved(&view, 7, cx);
    assert_eq!(asked_since(&view, 0, cx), ONCE);
    assert_eq!(seen(&view, cx), Some(7));

    // Opened again, it changes while the files are read: the wait began
    // before them, so they are read again.
    let since = fetches(&view, cx).len();
    view.update(cx, |view, cx| {
        view.set_watching(false, cx);
        view.set_watching(true, cx);
        view.refresh(cx);
    });
    assert!(state_counted(&view, Some(7), cx));
    moved(&view, 8, cx);
    told(&view, cx);
    told(&view, cx);
    let asked = asked_since(&view, since, cx);
    let times = |what| asked.iter().filter(|a| **a == what).count();
    assert_eq!((times("history"), times("files")), (2, 2), "{asked:?}");
    assert_eq!((seen(&view, cx), listing(&view, cx)), (Some(8), None));

    // A state on its way when it was closed is from before: neither it nor
    // its count is taken.
    let since = fetches(&view, cx).len();
    view.update(cx, |view, cx| {
        view.refresh(cx);
        view.set_watching(false, cx);
        view.set_watching(true, cx);
        view.refresh(cx);
    });
    assert!(state_counted(&view, Some(8), cx));
    assert_eq!(seen(&view, cx), None);
    assert!(state_counted(&view, Some(9), cx));
    told(&view, cx);
    assert_eq!(seen(&view, cx), Some(9));
    let asked = asked_since(&view, since, cx);
    assert_eq!(asked, ["state", "state", "history", "files"]);

    let since = fetches(&view, cx).len();
    view.update(cx, |view, cx| {
        view.set_target(Some(other_worktree()), Some(recipient(false)), cx)
    });
    assert_eq!(seen(&view, cx), None);
    assert!(state_counted(&view, Some(3), cx));
    told(&view, cx);
    moved(&view, 3, cx);
    assert_eq!(asked_since(&view, since, cx), ONCE);

    // The connection drops. What is read for one scope once it is back
    // doesn't count for the rest, which the next answer has read, once.
    let (req, _) = watched(&view, cx).unwrap();
    answer(&view, req, Err(FetchError::NotFound {}), cx);
    view.update(cx, |view, cx| {
        view.set_scope(ChangeScope::Uncommitted {}, cx)
    });
    assert!(state_counted(&view, Some(5), cx));
    listed(&view, cx);
    assert_eq!(seen(&view, cx), None);
    let since = fetches(&view, cx).len();
    cx.advance_clock(WATCH_RETRY);
    cx.run_until_parked_with_frame();
    assert_eq!(seen(&view, cx), Some(0));
    moved(&view, 5, cx);
    assert!(state_counted(&view, Some(5), cx));
    told(&view, cx);
    moved(&view, 5, cx);
    assert_eq!(asked_since(&view, since, cx), ONCE);
}

/// The paths of the patches asked for and not answered.
fn asked_paths(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Vec<String> {
    view.read_with(cx, |view, _| {
        (view.asked.iter())
            .filter_map(|a| match &a.what {
                FetchReq::ChangedFile { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect()
    })
}

/// In the one scroll, a file's patch is read once its rows come into
/// view, a few at a time; a folded file's or one far below isn't.
#[gpui::test]
fn the_one_scroll_reads_only_the_patches_in_view(cx: &mut TestAppContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    let files = (0..60)
        .map(|i| ChangedFile {
            path: format!("f{i:02}.txt"),
            old_path: None,
            status: 'M',
            lines: Some((1, 1)),
            whitespace_only: false,
        })
        .collect();
    let changes = Changes {
        files,
        ..Changes::default()
    };
    let req = listing(&view, cx).unwrap();
    answer(&view, req, Ok(FetchBody::Changes { changes }), cx);
    show_what_is_read(&view, cx);
    // One file alone: only it.
    assert_eq!(asked_paths(&view, cx), ["f00.txt"]);
    patched(&view, cx);
    // Then its neighbours, ahead of a pick.
    assert_eq!(asked_paths(&view, cx), ["f01.txt", "f02.txt"]);
    patched(&view, cx);
    patched(&view, cx);
    assert_eq!(asked_paths(&view, cx), ["f03.txt"]);
    patched(&view, cx);
    assert!(asked_paths(&view, cx).is_empty());

    view.update(cx, |view, cx| {
        view.folded.insert("f01.txt".into());
        view.set_all_files(true, cx);
    });
    cx.run_until_parked_with_frame();
    assert_eq!(asked_paths(&view, cx), ["f04.txt", "f05.txt", "f06.txt"]);
    let waiting = view.read_with(cx, |view, _| view.wanted.clone());
    assert!(!waiting.is_empty() && !waiting.contains(&59) && !waiting.contains(&1));
    // An answer lets the next one in view be asked.
    patched(&view, cx);
    assert_relisted(&view, cx);
    assert_eq!(asked_paths(&view, cx).len(), FETCHES);
    assert_eq!(asked_paths(&view, cx)[..2], ["f05.txt", "f06.txt"]);
    assert!(!asked_paths(&view, cx).contains(&"f59.txt".to_owned()));
}

/// The items a patch's arrival left are those of a full relist, as
/// are their marks and pairs.
fn assert_relisted(view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
    view.update(cx, |view, _| {
        let (items, marks, pairs) = (view.items.clone(), view.marks.clone(), view.pairs.clone());
        view.relist();
        assert_eq!(items, view.items);
        assert_eq!(marks, view.marks);
        assert_eq!(pairs, view.pairs);
    });
}

/// Answers the first patch asked for with `lines` in one hunk from
/// line 1.
fn patched_with(view: &Entity<ChangesView>, lines: &[&str], cx: &mut VisualTestContext) {
    patched_nth(view, lines, false, cx)
}

fn patched_nth(
    view: &Entity<ChangesView>,
    lines: &[&str],
    latest: bool,
    cx: &mut VisualTestContext,
) {
    cx.run_until_parked_with_frame();
    let req = view.read_with(cx, |view, _| {
        let mut asked = view.asked.iter();
        if latest {
            asked.next_back()
        } else {
            asked.next()
        }
        .map(|a| a.id)
    });
    let hunk = chasm_model::Hunk {
        old_start: 1,
        new_start: 1,
        lines: lines.iter().map(|l| l.to_string()).collect(),
    };
    let patch = FilePatch::Hunks {
        hunks: vec![hunk],
        within: Vec::new(),
        truncated: false,
        ends: None,
        ids: Default::default(),
    };
    let body = Ok(FetchBody::ChangedFile { patch });
    answer(view, req.expect("the patch asked for"), body, cx);
}

fn typed(view: &Entity<ChangesView>, text: &str, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        view.editor.update(cx, |e, cx| e.set_text(text, cx))
    });
}

fn tree_panel(paths: &[&str], cx: &mut TestAppContext) -> (Entity<ChangesView>, VisualTestContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        Actions::init(cx);
        chasm_editor::init(cx);
        init(cx);
    });
    let (view, mut window_cx) =
        cx.add_window_view(|_, cx| ChangesView::new(Actions::global(cx), cx));
    let cx = &mut window_cx;
    cx.simulate_resize(gpui::size(px(900.), px(1000.)));
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx)
    });
    listed_files(&view, paths, cx);
    cx.run_until_parked_with_frame();
    (view, window_cx)
}

fn other_worktree() -> WorktreeRef {
    WorktreeRef {
        project: ProjectId("p".into()),
        path: "/other".into(),
    }
}

/// Both of two files read as 200 lines, in one scroll or the second
/// alone, scrolled into the second.
fn reading_the_second(all: bool, view: &Entity<ChangesView>, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| {
        view.set_all_files(all, cx);
        view.select(1, cx);
    });
    cx.run_until_parked_with_frame();
    let lines: Vec<String> = (0..200).map(|i| format!("+line {i}")).collect();
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    while view.read_with(cx, |view, _| !view.asked.is_empty()) {
        patched_with(view, &lines, cx);
    }
    view.update(cx, |view, _| {
        let at = view.items.iter().position(|i| *i == Item::Row(1, 120));
        view.list.scroll_to(ListOffset {
            item_ix: at.expect("the second file's rows"),
            offset_in_item: px(4.),
        })
    });
    cx.run_until_parked_with_frame();
}

/// The item at the top of the diff, and how far it is scrolled past.
fn at_top(view: &ChangesView) -> (Option<Item>, Pixels) {
    let top = view.list.logical_scroll_top();
    (view.items.get(top.item_ix).copied(), top.offset_in_item)
}

/// Nothing stored refers to a file of a listing that is gone.
fn assert_nothing_listed(view: &ChangesView) {
    assert!(view.files().is_empty());
    assert!(view.rows.is_empty() && view.tree_shown.is_empty());
    assert!(view.items.is_empty() && view.wanted.is_empty());
    assert_eq!((view.selected, view.went_to), (None, None));
    assert!(view.shown_files().is_empty());
}

/// Another worktree can be shown while a file covers the changes,
/// whole or as its diff. The file closes, and the first worktree's
/// changes come back with the file selected and scrolled as they were.
#[gpui::test]
fn another_worktree_shows_while_a_file_is_viewed(cx: &mut TestAppContext) {
    let (view, mut cx) = tree_panel(&["a.txt", "b.txt"], cx);
    let cx = &mut cx;
    for (all, tab) in [(false, Tab::File), (true, Tab::Diff)] {
        reading_the_second(all, &view, cx);
        let (items, top) = view.read_with(cx, |view, _| (view.items.clone(), at_top(view)));
        assert_eq!(top, (Some(Item::Row(1, 120)), px(4.)));
        view.update(cx, |view, cx| {
            view.open_file("b.txt".into(), None, cx);
            view.viewing.as_mut().expect("viewing").tab = tab;
        });
        cx.run_until_parked_with_frame();
        view.update(cx, |view, cx| {
            view.set_target(Some(other_worktree()), Some(recipient(false)), cx);
            assert!(view.viewing.is_none());
            assert_nothing_listed(view);
        });
        cx.run_until_parked_with_frame();
        // Shorter than the list left.
        listed_files(&view, &["c.txt"], cx);
        view.update(cx, |view, cx| {
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
            assert_eq!(view.selected, Some(1));
            assert_eq!(view.items, items);
            assert_eq!(at_top(view), top);
        });
        listed_files(&view, &["a.txt", "b.txt"], cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.selected, Some(1));
            assert_eq!(at_top(view), top);
        });
        view.update(cx, |view, _| {
            view.kept.clear();
            view.asked.clear();
        });
    }
}

/// A turn opened at a file over changes already up shows that file once
/// its list is in, not the first.
#[gpui::test]
fn a_turn_opens_at_its_file_over_what_is_up(cx: &mut TestAppContext) {
    let (view, mut cx) = tree_panel(&["a.txt", "b.txt"], cx);
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_all_files(false, cx);
        let turn = ChangeScope::Turn {
            session: recipient(false).id,
            prompt: format!("{:026}", 1).parse().unwrap(),
        };
        view.show_scope(turn, cx);
        view.show_turn_file("c.txt".into(), cx);
    });
    listed_files(&view, &["a.txt", "b.txt", "c.txt"], cx);
    let shown = view.read_with(cx, |view, _| view.selected_file().map(|f| f.path.clone()));
    assert_eq!(shown.as_deref(), Some("c.txt"));
}

/// A folder with no git, another scope and a turn whose agent is no
/// longer the recipient each replace the changes under a file viewed.
#[gpui::test]
fn the_changes_under_a_viewed_file_can_go(cx: &mut TestAppContext) {
    let (view, mut cx) = tree_panel(&["a.txt", "b.txt"], cx);
    let cx = &mut cx;
    for all in [false, true] {
        view.update(cx, |view, cx| {
            view.set_all_files(all, cx);
            view.select(1, cx);
            view.open_file("b.txt".into(), None, cx);
            let turn = ChangeScope::Turn {
                session: recipient(false).id,
                prompt: format!("{:026}", 1).parse().unwrap(),
            };
            view.set_scope(turn, cx);
            assert_nothing_listed(view);
            view.reset_places(cx);
        });
        // The first answer is for the scope left.
        for _ in 0..2 {
            if view.read_with(cx, |view, _| view.files().is_empty()) {
                listed_files(&view, &["a.txt", "b.txt"], cx);
            }
        }
        view.update(cx, |view, cx| {
            view.open_file("b.txt".into(), None, cx);
            view.set_target(Some(worktree()), None, cx);
            assert!(view.viewing.is_some());
            view.reset_places(cx);
            assert_eq!(view.files().len(), 2);

            view.open_file("b.txt".into(), None, cx);
            let folder = NoGit {
                project: ProjectId("f".into()),
                name: "f".into(),
                path: "/f".into(),
                home: false,
            };
            view.set_folder(Some(folder), cx);
            view.set_target(None, None, cx);
            assert_nothing_listed(view);
            view.set_folder(None, cx);
            view.set_target(Some(worktree()), Some(recipient(false)), cx);
            assert_eq!(view.files().len(), 2);
            view.kept.clear();
        });
    }
}

/// Comments sit on ranges of lines in their hunk, stay put while one
/// with text is open, show as outdated once their lines change, and
/// are listed as out of view in a scope that hasn't their file.
#[gpui::test]
fn comments_sit_on_their_lines_wherever_they_show(cx: &mut TestAppContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    listed(&view, cx);
    let lines = [" keep", "-old", "+new", "+newer", " tail"];
    patched_with(&view, &lines, cx);

    // Press on the first row's number and drag past the end: the
    // range ends at the hunk's last line.
    view.update_in(cx, |view, window, cx| {
        view.press(0, 1, None, false, window, cx);
        view.drag_to("a.txt", 3, None, cx);
        view.open_draft(false, window, cx);
    });
    view.read_with(cx, |view, _| {
        let anchor = &view.drafting.as_ref().unwrap().anchor;
        assert_eq!(anchor.range, "2-3 (+1 removed)");
        assert_eq!(anchor.excerpt, ["-old", "+new", "+newer"]);
        // It opens under its last line.
        let draft = view.items.iter().position(|i| *i == Item::Draft(0));
        let last = view.items.iter().position(|i| *i == Item::Row(0, 3));
        assert_eq!(draft, last.map(|l| l + 1));
    });

    // Hiding the panel keeps the selection, scroll and draft together.
    typed(&view, "Why two lines?", cx);
    view.update(cx, |view, cx| {
        view.set_watching(true, cx);
        let start = selectable::Pos {
            key: (0, 0),
            offset: 0,
        };
        let end = selectable::Pos { offset: 2, ..start };
        view.selection.update(cx, |s, cx| s.select(start, end, cx));
        view.list.scroll_to(ListOffset {
            item_ix: 2,
            offset_in_item: px(3.),
        });
        let top = view.list.logical_scroll_top();
        let items = view.items.clone();
        view.set_watching(false, cx);
        view.set_watching(true, cx);
        assert_eq!(view.items, items);
        assert_eq!(view.list.logical_scroll_top(), top);
        assert_eq!(view.selection.read(cx).range(), Some((start, end)));
        assert_eq!(view.editor.read(cx).text(), "Why two lines?");
        assert!(view.file_target(0, cx).unwrap().diff.is_some());
    });
    // With text in it, another pick doesn't replace it; shift-press
    // extends it.
    view.update_in(cx, |view, window, cx| {
        view.press(0, 0, None, false, window, cx)
    });
    view.read_with(cx, |view, _| {
        assert!(view.pick.is_none());
        assert_eq!(view.nudged, 1);
        assert_eq!(
            view.drafting.as_ref().unwrap().anchor.range,
            "2-3 (+1 removed)"
        );
    });
    view.update_in(cx, |view, window, cx| {
        view.press(0, 4, None, true, window, cx)
    });
    view.read_with(cx, |view, cx| {
        assert_eq!(
            view.drafting.as_ref().unwrap().anchor.range,
            "2-4 (+1 removed)"
        );
        assert_eq!(view.editor.read(cx).text(), "Why two lines?");
    });
    view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
    let id = view.read_with(cx, |view, _| {
        assert!(view.drafting.is_none());
        let comment = &view.pending()[0];
        assert!(view.items.contains(&Item::Card(0, comment.id)));
        assert_eq!(view.away(&comment.path, &comment.anchor), None);
        comment.id
    });

    // Edited in place, it takes the lines it was extended to: from
    // the line it was pressed on to the one shift-pressed.
    view.update_in(cx, |view, window, cx| view.edit_comment(id, window, cx));
    view.update_in(cx, |view, window, cx| {
        view.press(0, 0, None, true, window, cx)
    });
    typed(&view, "Why three lines?", cx);
    view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
    view.read_with(cx, |view, _| {
        assert_eq!(view.pending().len(), 1);
        assert_eq!(view.pending()[0].text, "Why three lines?");
        assert_eq!(view.pending()[0].anchor.range, "1 (+1 removed)");
    });
    assert_relisted(&view, cx);

    // Its lines changed: outdated, and not drawn.
    view.update(cx, |view, cx| view.refresh(cx));
    listed(&view, cx);
    patched_with(&view, &[" keep", "-older", "+new", " tail"], cx);
    view.read_with(cx, |view, _| {
        let comment = &view.pending()[0];
        assert_eq!(view.away(&comment.path, &comment.anchor), Some("outdated"));
        assert!(!view.items.contains(&Item::Card(0, id)));
    });

    // A scope without its file: out of view; going to it goes back to
    // the branch's changes.
    view.update(cx, |view, cx| {
        view.set_scope(ChangeScope::Uncommitted {}, cx)
    });
    let req = listing(&view, cx).unwrap();
    let empty = Changes::default();
    answer(&view, req, Ok(FetchBody::Changes { changes: empty }), cx);
    view.update(cx, |view, cx| {
        let comment = view.pending()[0].clone();
        assert_eq!(
            view.away(&comment.path, &comment.anchor),
            Some("not in this view")
        );
        view.go(comment.path, comment.anchor, cx);
        assert_eq!(view.scope, ChangeScope::Branch {});
    });
}

/// Send waits while a saved comment is edited, so it can't send the
/// old text; saved, it is still one comment.
#[gpui::test]
fn a_comment_being_edited_holds_the_send(cx: &mut TestAppContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    listed(&view, cx);
    patched_with(&view, &[" keep", "-old", "+new"], cx);
    view.update_in(cx, |view, window, cx| {
        view.press(0, 2, None, false, window, cx);
        view.open_draft(false, window, cx);
    });
    typed(&view, "first", cx);
    view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
    let id = view.read_with(cx, |view, _| view.pending()[0].id);

    view.update_in(cx, |view, window, cx| view.edit_comment(id, window, cx));
    typed(&view, "second", cx);
    view.update(cx, |view, cx| view.send(cx));
    view.read_with(cx, |view, _| {
        assert!(view.sending.is_none() && view.outcome.is_none());
        assert_eq!(view.pending().len(), 1);
    });
    view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
    view.read_with(cx, |view, _| {
        assert_eq!(view.pending().len(), 1);
        assert_eq!(view.pending()[0].text, "second");
    });

    // Removed while edited, the edit goes too: Send is back, and
    // nothing is saved again.
    view.update_in(cx, |view, window, cx| {
        view.edit_comment(id, window, cx);
        view.remove_comment(id, cx);
    });
    view.read_with(cx, |view, _| {
        assert!(view.drafting.is_none() && !view.editing());
        assert!(view.pending().is_empty());
    });
}

/// A diff with a comment, "saved", collected on its first line, the
/// panel's keys bound, and chasmd taking actions.
fn commented(cx: &mut TestAppContext) -> (Entity<ChangesView>, VisualTestContext) {
    cx.update(|cx| {
        let hub = SyncHub::init_offline(cx);
        hub.update(cx, |hub, cx| {
            let ready = chasm_client::Event::State(chasm_client::ConnState::Ready);
            hub.apply_events(vec![chasm_client::Event::DaemonReady, ready], cx)
        });
        Actions::init(cx);
        chasm_editor::init(cx);
        init(cx);
    });
    let (view, mut window_cx) =
        cx.add_window_view(|_, cx| ChangesView::new(Actions::global(cx), cx));
    let cx = &mut window_cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(true)), cx);
    });
    listed(&view, cx);
    patched_with(&view, &[" keep", "-old", "+new"], cx);
    write(&view, 0, "saved", cx);
    cx.simulate_keystrokes("enter");
    assert_eq!(saved(&view, cx), ["saved"]);
    (view, window_cx)
}

/// Opens a comment on `row` of the first file, saying `text`.
fn write(view: &Entity<ChangesView>, row: usize, text: &str, cx: &mut VisualTestContext) {
    view.update_in(cx, |view, window, cx| {
        view.press(0, row, None, false, window, cx);
        view.open_draft(false, window, cx);
    });
    typed(view, text, cx);
    cx.run_until_parked_with_frame();
}

fn saved(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Vec<String> {
    view.read_with(cx, |view, _| {
        view.pending().iter().map(|c| c.text.clone()).collect()
    })
}

/// The prompts sent, and to whom.
fn prompts(cx: &mut VisualTestContext) -> Vec<(ActionId, SessionId, String)> {
    cx.update(|_, cx| {
        (SyncHub::global(cx).read(cx).acted().iter())
            .filter_map(|(id, action)| match action {
                chasm_protocol::Action::Send {
                    session,
                    text,
                    mode: chasm_protocol::SendMode::Queue,
                    ..
                }
                | chasm_protocol::Action::SendReview {
                    session,
                    text,
                    mode: chasm_protocol::SendMode::Queue,
                    ..
                } => Some((*id, *session, text.clone())),
                _ => None,
            })
            .collect()
    })
}

fn ack(action_id: ActionId, result: ActResult, cx: &mut VisualTestContext) {
    cx.update(|_, cx| {
        SyncHub::global(cx).update(cx, |hub, cx| {
            hub.apply_events(vec![chasm_client::Event::Ack { action_id, result }], cx)
        })
    });
    cx.run_until_parked_with_frame();
}

fn outcome(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<(String, bool)> {
    view.read_with(cx, |view, cx| view.told(cx))
}

fn connected(on: bool, cx: &mut VisualTestContext) {
    use chasm_client::{ConnState, Event};
    let mut events = vec![Event::DaemonReady, Event::State(ConnState::Ready)];
    if !on {
        let welcome = Event::Welcome {
            instance: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
            build_id: "b".into(),
            build_seq: 1,
            projection_epoch: 1,
            phase: chasm_protocol::DaemonPhase::Ready {},
            store_id: String::new(),
        };
        events = vec![welcome, Event::State(ConnState::Disconnected)];
    }
    cx.update(|_, cx| SyncHub::global(cx).update(cx, |hub, cx| hub.apply_events(events, cx)));
    cx.run_until_parked_with_frame();
}

/// chasmd tells of `session`, which holds up actions until it does.
fn idle(session: SessionId, cx: &mut VisualTestContext) {
    acting::tells_of(session, &crate::fixtures::live(1, ""), cx);
}

const SEND_COMMENT: &str = chasm_editor::secondary!("enter");

#[gpui::test]
fn a_comment_sends_by_itself_and_the_saved_ones_stay(cx: &mut TestAppContext) {
    let (view, mut cx) = commented(cx);
    let cx = &mut cx;
    write(&view, 2, "  ", cx);
    cx.simulate_keystrokes(SEND_COMMENT);
    assert!(prompts(cx).is_empty(), "no text, nothing sent");
    assert!(view.read_with(cx, |view, _| view.drafting.is_some()));

    typed(&view, "now", cx);
    cx.simulate_keystrokes(SEND_COMMENT);
    let sent = prompts(cx);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1, recipient(true).id);
    assert_eq!(
        sent[0].2,
        "Review comment on the branch's changes:\n\na.txt:2\n```diff\n+new\n```\nnow\n"
    );
    assert_eq!(saved(&view, cx), ["saved"]);
    view.update_in(cx, |view, window, _| {
        assert!(view.drafting.is_none());
        assert!(view.focus.is_focused(window));
    });

    // Another waits in its box until this one is acknowledged.
    write(&view, 1, "next", cx);
    cx.simulate_keystrokes(SEND_COMMENT);
    assert_eq!(prompts(cx).len(), 1);
    assert!(view.read_with(cx, |view, cx| view.draft_has_text(cx)));
    assert_eq!(outcome(&view, cx).map(|o| o.1), Some(false));

    ack(
        sent[0].0,
        ActResult::Done {
            created: None,
            draft_rev: None,
        },
        cx,
    );
    let says = Some(("Sent 1 comment to agent.".to_owned(), true));
    assert_eq!(outcome(&view, cx), says);
    idle(recipient(true).id, cx);
    let button = cx.debug_bounds("changes-send-one").unwrap();
    cx.simulate_click(button.center(), gpui::Modifiers::default());
    assert!(prompts(cx)[1].2.ends_with("-old\n```\nnext\n"));
    assert_eq!(saved(&view, cx), ["saved"]);
    assert_relisted(&view, cx);
}

#[gpui::test]
fn a_refused_comment_is_saved(cx: &mut TestAppContext) {
    let (view, mut cx) = commented(cx);
    let cx = &mut cx;
    write(&view, 2, "now", cx);
    cx.simulate_keystrokes(SEND_COMMENT);
    let id = prompts(cx)[0].0;
    let reason = chasm_protocol::Rejection::RunUnavailable {};
    ack(id, ActResult::Rejected { reason }, cx);
    assert_eq!(saved(&view, cx), ["saved", "now"]);
    let (why, ok) = outcome(&view, cx).unwrap();
    assert!(!ok && why.starts_with("Not sent: "), "{why}");
    let ids = view.read_with(cx, |view, _| {
        view.pending().iter().map(|c| c.id).collect::<Vec<_>>()
    });
    assert_ne!(ids[0], ids[1]);
    assert_relisted(&view, cx);
}

#[gpui::test]
fn a_comment_that_cant_be_sent_stays_in_its_box(cx: &mut TestAppContext) {
    let (view, mut cx) = commented(cx);
    let cx = &mut cx;
    write(&view, 2, "now", cx);
    let kept = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
        view.update_in(cx, |view, window, cx| {
            assert_eq!(view.editor.read(cx).text(), "now");
            assert!(view.drafting.is_some());
            assert!(view.editor_focus.is_focused(window));
        });
        assert!(prompts(cx).is_empty());
        assert_eq!(saved(view, cx), ["saved"]);
    };
    view.update(cx, |view, cx| view.set_target(Some(worktree()), None, cx));
    cx.simulate_keystrokes(SEND_COMMENT);
    kept(&view, cx);
    assert_eq!(
        outcome(&view, cx),
        Some((
            "Not sent: no agent works in this worktree".to_owned(),
            false
        ))
    );

    // Nor without chasmd.
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx)
    });
    cx.update(|_, cx| {
        let gone = chasm_client::Event::State(chasm_client::ConnState::Disconnected);
        SyncHub::global(cx).update(cx, |hub, cx| hub.apply_events(vec![gone], cx))
    });
    cx.simulate_keystrokes(SEND_COMMENT);
    kept(&view, cx);
    assert_eq!(
        outcome(&view, cx),
        Some(("Not sent: Chasm is still starting".to_owned(), false))
    );
    // Why is over once it is back, that it wasn't sent isn't.
    connected(true, cx);
    assert_eq!(outcome(&view, cx), Some(("Not sent".to_owned(), false)));
    view.update(cx, |view, cx| view.set_target(Some(worktree()), None, cx));
    cx.simulate_keystrokes(SEND_COMMENT);
    kept(&view, cx);
    assert!(outcome(&view, cx).is_some());
    // Dropped, why it wasn't sent goes too.
    cx.simulate_keystrokes("escape");
    assert_eq!(outcome(&view, cx), None);
}

#[gpui::test]
fn an_edited_comment_sent_leaves_the_saved_ones(cx: &mut TestAppContext) {
    let (view, mut cx) = commented(cx);
    let cx = &mut cx;
    write(&view, 2, "other", cx);
    cx.simulate_keystrokes("enter");
    let id = view.read_with(cx, |view, _| view.pending()[0].id);
    view.update_in(cx, |view, window, cx| view.edit_comment(id, window, cx));
    typed(&view, "edited", cx);
    cx.simulate_keystrokes(SEND_COMMENT);
    assert_eq!(saved(&view, cx), ["other"]);
    let sent = prompts(cx);
    assert!(sent[0].2.ends_with("\nedited\n") && !sent[0].2.contains("saved"));

    // Refused, it comes back where it was, as edited.
    let reason = chasm_protocol::Rejection::RunUnavailable {};
    ack(sent[0].0, ActResult::Rejected { reason }, cx);
    assert_eq!(saved(&view, cx), ["edited", "other"]);
    assert_eq!(view.read_with(cx, |view, _| view.pending()[0].id), id);
    assert_relisted(&view, cx);
}

/// A comment being written stays with its worktree: it goes when
/// another shows and comes back, text and lines, when it shows again.
#[gpui::test]
fn an_unfinished_comment_waits_in_its_worktree(cx: &mut TestAppContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    listed(&view, cx);
    patched_with(&view, &[" keep", "-old", "+new"], cx);
    view.update_in(cx, |view, window, cx| {
        view.press(0, 2, None, false, window, cx);
        view.open_draft(false, window, cx);
    });
    typed(&view, "half a thought", cx);
    let anchor = view.read_with(cx, |view, _| view.drafting.as_ref().unwrap().anchor.clone());

    let mut other = worktree();
    other.path = "/w2".to_owned();
    view.update(cx, |view, cx| {
        view.set_target(Some(other.clone()), Some(recipient(false)), cx)
    });
    view.read_with(cx, |view, cx| {
        assert!(view.drafting.is_none());
        assert_eq!(view.editor.read(cx).text(), "");
    });
    let req = listing(&view, cx).unwrap();
    let empty = Changes::default();
    answer(&view, req, Ok(FetchBody::Changes { changes: empty }), cx);

    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx)
    });
    listed(&view, cx);
    patched_with(&view, &[" keep", "-old", "+new"], cx);
    view.read_with(cx, |view, cx| {
        let drafting = view.drafting.as_ref().expect("the comment came back");
        assert_eq!(
            (drafting.path.as_str(), &drafting.anchor),
            ("a.txt", &anchor)
        );
        assert_eq!(view.editor.read(cx).text(), "half a thought");
        assert!(view.items.contains(&Item::Draft(0)));
        assert!(view.parked.is_empty());
    });
    assert_relisted(&view, cx);
}

/// The comments not sent, and the one being written, pass through the
/// file a restart keeps them in to the next process's panel.
#[gpui::test]
fn comments_come_back_after_a_restart(cx: &mut TestAppContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
    });
    let (view, mut cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut cx;
    view.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    listed(&view, cx);
    patched_with(&view, &[" keep", "-old", "+new"], cx);
    for (row, text) in [(1, "why?"), (2, "half a thought")] {
        view.update_in(cx, |view, window, cx| {
            view.press(0, row, None, false, window, cx);
            view.open_draft(false, window, cx);
        });
        typed(&view, text, cx);
        if row == 1 {
            view.update_in(cx, |view, window, cx| view.add_comment(window, cx));
        }
    }
    let kept = view.read_with(cx, |view, cx| view.kept_comments(true, cx).unwrap());
    let json = serde_json::to_vec(&kept).unwrap();
    let read: KeptComments = serde_json::from_slice(&json).unwrap();
    assert_eq!(read, kept);

    let (next, mut cx) = cx.cx.add_window_view(|_, cx| {
        let mut view = ChangesView::new(crate::actions::Actions::global(cx), cx);
        view.restore_comments(read, cx);
        view
    });
    let cx = &mut cx;
    next.update(cx, |view, cx| {
        view.set_target(Some(worktree()), Some(recipient(false)), cx);
    });
    next.read_with(cx, |view, cx| {
        assert_eq!(view.pending()[0].text, "why?");
        assert!(view.drafting.is_some());
        assert_eq!(view.editor.read(cx).text(), "half a thought");
        assert_eq!(view.kept_comments(true, cx).as_ref(), Some(&kept));
    });
}

/// A panel on the worktree at `dir`, its uncommitted changes listed
/// as `changed`.
fn file_panel(
    dir: &std::path::Path,
    changed: &[&str],
    cx: &mut TestAppContext,
) -> (Entity<ChangesView>, VisualTestContext) {
    cx.update(|cx| {
        SyncHub::init_offline(cx);
        crate::actions::Actions::init(cx);
        chasm_editor::init(cx);
        init(cx);
    });
    let (view, mut window_cx) =
        cx.add_window_view(|_, cx| ChangesView::new(crate::actions::Actions::global(cx), cx));
    let cx = &mut window_cx;
    let worktree = WorktreeRef {
        project: ProjectId("p".into()),
        path: dir.to_str().unwrap().into(),
    };
    view.update_in(cx, |view, window, cx| {
        view.set_target(Some(worktree), Some(recipient(false)), cx);
        window.focus(&view.focus, cx);
    });
    listed_files(&view, changed, cx);
    (view, window_cx)
}

fn numbered(path: &std::path::Path, lines: u32) {
    let text: String = (1..=lines).map(|n| format!("line {n}\n")).collect();
    std::fs::write(path, text).unwrap();
}

/// Answers what the file shown asked of the branch: that it changed
/// `changed`.
fn branch_changed(view: &Entity<ChangesView>, changed: &[&str], cx: &mut VisualTestContext) {
    cx.run_until_parked_with_frame();
    let req = view.read_with(cx, |view, _| {
        let viewing = view.viewing.as_ref().expect("viewing");
        viewing.git_req.as_ref().map(|(id, _)| *id)
    });
    let changes = Changes {
        files: changed
            .iter()
            .map(|path| ChangedFile {
                path: (*path).into(),
                old_path: None,
                status: 'M',
                lines: Some((1, 1)),
                whitespace_only: false,
            })
            .collect(),
        live: true,
        ..Changes::default()
    };
    let body = Ok(FetchBody::Changes { changes });
    answer(view, req.expect("the branch asked"), body, cx);
}

/// The path shown whole and its marked line, or none on the changes.
fn shown(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<(String, Option<u32>)> {
    view.read_with(cx, |view, _| {
        view.viewing.as_ref().map(|v| (v.path.clone(), v.line))
    })
}

fn count(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Option<String> {
    view.read_with(cx, |view, _| {
        view.find.as_ref().and_then(|f| f.count()).map(|(c, _)| c)
    })
}

fn find(view: &Entity<ChangesView>, query: &str, cx: &mut VisualTestContext) {
    view.update_in(cx, |view, window, cx| {
        view.open_find(Some(query), window, cx)
    });
    cx.run_until_parked_with_frame();
}

/// A file a chat cites shows whole in place of the changes, read-only,
/// its line marked and in view, whatever scope the changes are on; one
/// that leads out of the worktree doesn't show.
#[cfg(unix)]
#[gpui::test]
fn a_cited_file_shows_whole_at_its_line(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    numbered(&dir.path().join("b.txt"), 500);
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::os::unix::fs::symlink(outside.path(), dir.path().join("out.txt")).unwrap();
    let (view, mut cx) = file_panel(dir.path(), &["a.txt"], cx);
    let cx = &mut cx;
    view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(20), cx));
    cx.run_until_parked_with_frame();
    view.read_with(cx, |view, _| {
        let viewing = view.whole().expect("the whole file");
        let Some(Patch::Ready { prepared, .. }) = &viewing.patch else {
            panic!("not read");
        };
        assert_eq!(prepared.rows.len(), 500);
        let row = review::nearest_row(prepared, 20).unwrap();
        assert_eq!(prepared.text(row), Some("line 20"));
        let top = viewing.list.logical_scroll_top().item_ix;
        assert!(top <= row && row < top + 40, "line 20 off the top at {top}");
        assert_eq!(viewing.git, Git::Unknown);
    });
    // The branch left it alone: it has no diff to switch to.
    branch_changed(&view, &["a.txt"], cx);
    view.update(cx, |view, cx| view.show_tab(Tab::Diff, cx));
    view.read_with(cx, |view, _| {
        let viewing = view.whole().expect("still the whole file");
        assert_eq!(viewing.git, Git::Unchanged);
        assert!(viewing.marks.is_empty());
    });
    // The keys scroll the file, not the changes under it.
    let (whole, hidden) = view.update_in(cx, |view, window, cx| {
        window.focus(&view.focus, cx);
        (
            view.viewing.as_ref().unwrap().list.clone(),
            view.list.clone(),
        )
    });
    let (was, before) = (whole.logical_scroll_top(), hidden.logical_scroll_top());
    cx.simulate_keystrokes("pagedown");
    assert!(whole.logical_scroll_top().item_ix > was.item_ix);
    assert_eq!(hidden.logical_scroll_top(), before);
    // A line past the end is the last one.
    view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(900), cx));
    cx.run_until_parked_with_frame();
    let went = view.update(cx, |view, cx| view.go_to_line(900, cx));
    assert_eq!(went, Some((500, Some(500))));
    view.update(cx, |view, cx| view.open_file("out.txt".into(), None, cx));
    cx.run_until_parked_with_frame();
    view.read_with(cx, |view, _| {
        let viewing = view.viewing.as_ref().expect("viewing");
        assert!(matches!(&viewing.patch, Some(Patch::Note(n)) if n.contains("outside")));
    });
    // Picking a changed file goes back to the changes.
    view.update(cx, |view, cx| {
        view.go_to("a.txt".into(), Goal::Line(None), cx)
    });
    assert_eq!(shown(&view, cx), None);
}

/// A Markdown file shows rendered, others as their lines. Switched to
/// its source, it stays on the same part and shows so again when
/// opened again; find and go to line work on either.
#[gpui::test]
fn markdown_shows_rendered_until_switched_to_its_source(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut text = String::from("# Guide\n\nSee [the other](other.md).\n\n");
    for n in 1..=40 {
        text.push_str(&format!("## Part {n}\n\nThe needle of part {n}.\n\n"));
    }
    std::fs::write(dir.path().join("guide.md"), &text).unwrap();
    std::fs::write(dir.path().join("other.md"), "# Other\n").unwrap();
    numbered(&dir.path().join("b.txt"), 10);
    let (view, mut cx) = file_panel(dir.path(), &["a.txt"], cx);
    let cx = &mut cx;
    let rendered = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _| view.rendered().is_some())
    };

    view.update(cx, |view, cx| view.open_file("b.txt".into(), None, cx));
    cx.run_until_parked_with_frame();
    assert!(!rendered(&view, cx));

    view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
    cx.run_until_parked_with_frame();
    assert!(rendered(&view, cx));
    view.read_with(cx, |view, _| {
        let r = view.rendered().unwrap();
        // The title, the paragraph, then a heading and a paragraph a
        // part.
        assert_eq!(r.list.item_count(), 82);
        assert_eq!(r.line_of_item(2), Some(5));
        assert_eq!(r.item_of_line(6), 2);
    });

    // Find searches the rendered text; a line's number goes to the
    // block it is in.
    find(&view, "needle", cx);
    assert_eq!(count(&view, cx).as_deref(), Some("1/40"));
    view.read_with(cx, |view, _| {
        let hit = &view.find.as_ref().unwrap().hits[1];
        assert_eq!((hit.row, hit.para, hit.range.clone()), (5, 1, 4..10));
    });
    find(&view, ":43", cx);
    assert_eq!(count(&view, cx).as_deref(), Some("line 43 of 164"));
    let top = |view: &Entity<ChangesView>, cx: &mut VisualTestContext| {
        view.read_with(cx, |view, _| view.shown_list().logical_scroll_top().item_ix)
    };
    // Line 43 is part 10's paragraph.
    assert_eq!(top(&view, cx), 21);
    cx.simulate_keystrokes("enter");

    // The source shows the line the block at the top starts on, and
    // the rendered view the block again.
    view.update(cx, |view, cx| view.show_source(true, cx));
    assert!(!rendered(&view, cx));
    assert_eq!(top(&view, cx), 42);
    let edit = view.read_with(cx, |view, _| view.file_in_view().unwrap().1);
    assert_eq!(edit, Some(43));
    view.update(cx, |view, cx| view.show_source(false, cx));
    assert!(rendered(&view, cx));
    assert_eq!(top(&view, cx), 21);
    let edit = view.read_with(cx, |view, _| view.file_in_view().unwrap().1);
    assert_eq!(edit, Some(43));

    // The source holds for the file, opened again, but not another.
    view.update(cx, |view, cx| view.show_source(true, cx));
    view.update(cx, |view, cx| view.open_file("other.md".into(), None, cx));
    cx.run_until_parked_with_frame();
    assert!(rendered(&view, cx));
    view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
    cx.run_until_parked_with_frame();
    assert!(!rendered(&view, cx));
    view.update(cx, |view, cx| view.show_source(false, cx));
    view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
    cx.run_until_parked_with_frame();
    assert!(rendered(&view, cx));
}

/// Details in a rendered file open and close by their summary, stay so when
/// the file is read again, and open for a match, line or heading in them.
#[gpui::test]
fn details_open_by_a_click_a_match_a_line_and_a_heading(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("guide.md");
    let text = "[go](#inner-part)\n\n<details>\n<summary>More</summary>\n\nThe needle.\n\n\
                <details>\n<summary>Deep</summary>\n\n<h3 align=\"center\">Inner part</h3>\n\n\
                thread\n\n</details>\n\n</details>\n\nAfter.\n";
    std::fs::write(&file, text).unwrap();
    let (view, mut cx) = file_panel(dir.path(), &["a.txt"], cx);
    let cx = &mut cx;
    view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
    cx.run_until_parked_with_frame();
    let open = |cx: &mut VisualTestContext| {
        cx.run_until_parked_with_frame();
        view.read_with(cx, |view, _| view.rendered().unwrap().open_details())
    };
    assert_eq!(open(cx), [false, false]);
    assert!(cx.debug_bounds("details-1-1").is_none());

    let summary = cx.debug_bounds("details-1-0").expect("a summary");
    cx.simulate_click(summary.center(), gpui::Modifiers::none());
    assert_eq!(open(cx), [true, false]);
    assert!(cx.debug_bounds("details-1-1").is_some());

    // Read again with more above it, it is still open.
    std::fs::write(&file, format!("New.\n\n{text}")).unwrap();
    cx.advance_clock(std::time::Duration::from_secs(2));
    assert_eq!(open(cx), [true, false]);
    let summary = cx.debug_bounds("details-2-0").expect("a summary");
    cx.simulate_click(summary.center(), gpui::Modifiers::none());
    assert_eq!(open(cx), [false, false]);

    // Find counts what is hidden, and shows it when it gets there.
    find(&view, "needle", cx);
    assert_eq!(count(&view, cx).as_deref(), Some("1/1"));
    assert_eq!(open(cx), [true, false]);
    find(&view, "thread", cx);
    assert_eq!(open(cx), [true, true]);

    let close = |cx: &mut VisualTestContext| {
        view.update(cx, |view, cx| {
            view.toggle_details(2, 1, cx);
            view.toggle_details(2, 0, cx);
        })
    };
    close(cx);
    assert_eq!(open(cx), [false, false]);
    view.update(cx, |view, cx| view.go_to_anchor("inner-part", cx));
    assert_eq!(open(cx), [true, true]);

    close(cx);
    view.read_with(cx, |view, _| view.rendered().unwrap().scroll_to_line(8));
    assert_eq!(open(cx), [true, false]);
}

/// Compressed or not.
#[gpui::test]
fn an_svg_in_rendered_markdown_opens_no_file(cx: &mut TestAppContext) {
    use crate::svg_draw::naming_files::{SHOWN, compressed, drawing, shown};
    let dir = tempfile::tempdir().unwrap();
    let svg = drawing(dir.path());
    std::fs::write(dir.path().join("a.svg"), &svg).unwrap();
    std::fs::write(dir.path().join("b.svg"), compressed(&svg)).unwrap();
    std::fs::write(dir.path().join("guide.md"), "![](a.svg)\n\n![](b.svg)\n").unwrap();
    let (view, mut cx) = file_panel(dir.path(), &["a.txt"], cx);
    let cx = &mut cx;
    view.update(cx, |view, cx| view.open_file("guide.md".into(), None, cx));
    cx.run_until_parked_with_frame();
    for name in ["a.svg", "b.svg"] {
        let file = dir.path().join(name).into();
        let read = cx.update(|_, cx| {
            assert!(cx.has_asset::<rendered::Drawing>(&file), "{name}");
            cx.fetch_asset::<rendered::Drawing>(&file)
        });
        let image = read.expect("it was read").unwrap();
        assert_eq!(shown(&image), SHOWN, "{name}");
    }
}

/// In the changes, find searches the rows of the diffs shown, and
/// again as they are read.
#[gpui::test]
fn find_searches_the_diffs_shown(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (view, mut cx) = file_panel(dir.path(), &["a.txt"], cx);
    let cx = &mut cx;
    find(&view, "beta", cx);
    assert_eq!(count(&view, cx).as_deref(), Some("No matches"));
    patched_with(&view, &[" alpha", "-beta", "+beta beta", " gamma"], cx);
    assert_eq!(count(&view, cx).as_deref(), Some("1/3"));
    view.read_with(cx, |view, _| {
        let find = view.find.as_ref().unwrap();
        assert!(find.hits.iter().all(|hit| hit.file == Some(0)));
    });
    view.update(cx, |view, cx| view.step_find(false, cx));
    assert_eq!(count(&view, cx).as_deref(), Some("3/3"));
}

/// The file shown is read again when it changes on disk, staying
/// where it is scrolled.
#[gpui::test]
fn a_viewed_file_is_read_again_as_it_changes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("b.txt");
    numbered(&file, 300);
    let (view, mut cx) = file_panel(dir.path(), &["a.txt"], cx);
    let cx = &mut cx;
    view.update(cx, |view, cx| view.open_file("b.txt".into(), Some(100), cx));
    branch_changed(&view, &[], cx);
    let list = view.read_with(cx, |view, _| view.whole().unwrap().list.clone());
    list.scroll_to(ListOffset {
        item_ix: 120,
        offset_in_item: px(0.),
    });
    numbered(&file, 280);
    cx.advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked_with_frame();
    view.read_with(cx, |view, _| {
        let viewing = view.whole().expect("the whole file");
        let Some(Patch::Ready { prepared, .. }) = &viewing.patch else {
            panic!("not read");
        };
        assert_eq!(prepared.rows.len(), 280);
        assert_eq!(viewing.list.logical_scroll_top().item_ix, 120);
        // What the branch did to it is asked again.
        assert!(viewing.git_req.is_some());
    });
    // Gone, it says so.
    std::fs::remove_file(&file).unwrap();
    cx.advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked_with_frame();
    assert!(view.read_with(cx, |view, _| {
        matches!(view.viewing.as_ref().unwrap().patch, Some(Patch::Note(_)))
    }));
}

#[cfg(unix)]
#[test]
fn local_files_read_as_text_at_most_the_cap_and_never_binary() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);

    let big = path("big.log");
    let line = "é".repeat(39) + "\n";
    let text = line.repeat((VIEW_BYTES as usize / line.len()) + 100);
    std::fs::write(&big, &text).unwrap();
    let read = read_text(&big).unwrap();
    assert_eq!(read.cut, Some(text.len() as u64));
    let shown: usize = read.lines.iter().map(|l| l.len() + 1).sum();
    assert!(shown <= VIEW_BYTES as usize + 1 && shown > VIEW_BYTES as usize - line.len());

    let exact = path("exact.log");
    std::fs::write(&exact, "a".repeat(VIEW_BYTES as usize)).unwrap();
    assert_eq!(read_text(&exact).unwrap().cut, None);

    std::fs::write(path("nul.bin"), b"text\0more").unwrap();
    assert!(read_text(&path("nul.bin")).unwrap_err().contains("binary"));
    std::fs::write(path("latin1.txt"), b"caf\xe9\n").unwrap();
    assert!(
        read_text(&path("latin1.txt"))
            .unwrap_err()
            .contains("UTF-8")
    );
    std::fs::write(path("empty.txt"), b"").unwrap();
    assert!(read_text(&path("empty.txt")).unwrap_err().contains("empty"));
    assert!(read_text(dir.path()).unwrap_err().contains("isn't a file"));
    assert!(read_text(&path("missing")).is_err());

    // A pipe isn't read, so nothing waits on a writer.
    let fifo = path("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    assert!(read_text(&fifo).unwrap_err().contains("isn't a file"));
}

/// Every fetch the panel asked, in order.
fn fetches(view: &Entity<ChangesView>, cx: &mut VisualTestContext) -> Vec<(FetchId, FetchReq)> {
    view.read_with(cx, |view, cx| view.hub.read(cx).asked().to_vec())
}
