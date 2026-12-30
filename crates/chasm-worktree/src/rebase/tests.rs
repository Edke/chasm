use std::fs;

use super::*;
use crate::changeset::{Side, keep, put, scan, to_head};
use crate::testing::{commit, git, head, read, repo, snapshot, tools, write};

const ASIDE: &str = "refs/chasm/changes/one-aside";
const BACK: &str = "refs/chasm/changes/one-back";

/// Sets everything at `dir` aside.
fn aside(dir: &Path) -> Kept {
    let scan = scan(&tools(), dir).unwrap();
    let files = to_set_aside(&scan);
    let changes = to_head(&tools(), dir, scan.head.as_deref(), &files).unwrap();
    let kept = keep(&tools(), dir, ASIDE, changes, Some(&files), &[], 0).unwrap();
    put(&tools(), dir, &kept, Side::After).unwrap();
    kept
}

fn back(dir: &Path, aside: &Kept, from: &str, markers: bool) -> Result<(), Vec<String>> {
    match put_back(&tools(), dir, aside, from, &head(dir), markers).unwrap() {
        Back::Conflicts(paths) => Err(paths),
        Back::Ready { changes, .. } => {
            let kept = keep(&tools(), dir, BACK, changes, None, &[], 0).unwrap();
            put(&tools(), dir, &kept, Side::Before).unwrap();
            put(&tools(), dir, &kept, Side::After).unwrap();
            Ok(())
        }
    }
}

const LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";

/// `main` a commit ahead of `topic`, checked out with a commit of its own.
fn diverged() -> tempfile::TempDir {
    let tmp = repo(&[("a.txt", LINES), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let dir = tmp.path();
    git(dir, &["switch", "-q", "-c", "topic"]);
    write(dir, "topic.txt", "t\n");
    commit(dir, "topic");
    git(dir, &["switch", "-q", "main"]);
    write(dir, "a.txt", LINES.replace('1', "one"));
    commit(dir, "main moves");
    git(dir, &["switch", "-q", "topic"]);
    tmp
}

fn rebase(dir: &Path) {
    let onto = git(dir, &["rev-parse", "main"]);
    start(&tools(), dir, onto.trim(), None).unwrap();
}

#[test]
fn a_binary_conflict_comes_back_as_it_was_set_aside() {
    let tmp = repo(&[("x.bin", "\0one")]);
    let dir = tmp.path();
    git(dir, &["switch", "-q", "-c", "topic"]);
    write(dir, "t.txt", "t\n");
    commit(dir, "topic");
    git(dir, &["switch", "-q", "main"]);
    write(dir, "x.bin", "\0two");
    commit(dir, "two");
    git(dir, &["switch", "-q", "topic"]);
    write(dir, "x.bin", "\0mine");
    let from = head(dir);
    let kept = aside(dir);
    rebase(dir);
    back(dir, &kept, &from, true).unwrap();
    assert_eq!(read(dir, "x.bin").as_deref(), Some("\0mine"));
}

#[test]
fn a_file_the_commits_deleted_conflicts_and_isnt_lost() {
    let tmp = repo(&[("a.txt", LINES), ("t.txt", "t\n")]);
    let dir = tmp.path();
    git(dir, &["switch", "-q", "-c", "topic"]);
    write(dir, "t.txt", "t2\n");
    commit(dir, "topic");
    git(dir, &["switch", "-q", "main"]);
    git(dir, &["rm", "-q", "a.txt"]);
    commit(dir, "delete");
    git(dir, &["switch", "-q", "topic"]);
    write(dir, "a.txt", LINES.replace('5', "five"));
    let from = head(dir);
    let kept = aside(dir);
    rebase(dir);
    assert_eq!(back(dir, &kept, &from, false), Err(vec!["a.txt".into()]));
    back(dir, &kept, &from, true).unwrap();
    assert_eq!(read(dir, "a.txt").unwrap(), LINES.replace('5', "five"));
}

#[test]
fn a_rename_in_the_commits_takes_the_change_along() {
    let tmp = repo(&[("a.txt", LINES), ("t.txt", "t\n")]);
    let dir = tmp.path();
    git(dir, &["switch", "-q", "-c", "topic"]);
    write(dir, "t.txt", "t2\n");
    commit(dir, "topic");
    git(dir, &["switch", "-q", "main"]);
    git(dir, &["mv", "a.txt", "moved.txt"]);
    commit(dir, "rename");
    git(dir, &["switch", "-q", "topic"]);
    write(dir, "a.txt", LINES.replace('5', "five"));
    let from = head(dir);
    let kept = aside(dir);
    rebase(dir);
    back(dir, &kept, &from, false).unwrap();
    assert_eq!(read(dir, "a.txt"), None);
    assert_eq!(read(dir, "moved.txt").unwrap(), LINES.replace('5', "five"));
}

/// `topic` stopped on a conflict in `a.txt` while it is rebased.
fn stopped() -> tempfile::TempDir {
    let tmp = diverged();
    let dir = tmp.path();
    write(dir, "a.txt", LINES.replace('1', "uno"));
    commit(dir, "conflicts");
    write(dir, "after.txt", "after\n");
    commit(dir, "after");
    let onto = git(dir, &["rev-parse", "main"]);
    start(&tools(), dir, onto.trim(), None).unwrap_err();
    tmp
}

fn left(dir: &Path) -> Vec<String> {
    unresolved(&tools(), dir, &scan(&tools(), dir).unwrap()).unwrap()
}

#[test]
fn going_on_takes_resolved_files_in_and_leaves_untracked_ones() {
    let tmp = stopped();
    let dir = tmp.path();
    assert_eq!(left(dir), ["a.txt"]);
    assert!(under_way(&tools(), dir).unwrap().is_some());
    write(dir, "a.txt", LINES.replace('1', "both"));
    write(dir, "note.txt", "n\n");
    assert_eq!(left(dir), Vec::<String>::new());
    go_on(&tools(), dir, &scan(&tools(), dir).unwrap()).unwrap();
    assert!(under_way(&tools(), dir).unwrap().is_none());
    assert_eq!(git(dir, &["status", "--porcelain"]), "?? note.txt\n");
    assert_eq!(
        git(dir, &["log", "--format=%s", "main.."]),
        "after\nconflicts\ntopic\n"
    );
    assert_eq!(git(dir, &["branch", "--show-current"]).trim(), "topic");
}

#[test]
fn a_file_deleted_on_one_side_is_resolved_only_once_added() {
    let tmp = repo(&[("a.txt", LINES)]);
    let dir = tmp.path();
    git(dir, &["switch", "-q", "-c", "topic"]);
    write(dir, "a.txt", LINES.replace('1', "uno"));
    commit(dir, "edit");
    git(dir, &["switch", "-q", "main"]);
    git(dir, &["rm", "-q", "a.txt"]);
    write(dir, "z.txt", "z\n");
    commit(dir, "delete");
    git(dir, &["switch", "-q", "topic"]);
    let onto = git(dir, &["rev-parse", "main"]);
    start(&tools(), dir, onto.trim(), None).unwrap_err();
    assert_eq!(left(dir), ["a.txt"]);
    git(dir, &["add", "a.txt"]);
    assert_eq!(left(dir), Vec::<String>::new());
}

#[test]
fn moving_back_refuses_to_overwrite_an_ignored_file() {
    let tmp = repo(&[("a.txt", "a\n"), ("gen.txt", "g\n")]);
    let dir = tmp.path();
    let first = head(dir);
    git(dir, &["rm", "-q", "gen.txt"]);
    write(dir, ".gitignore", "gen.txt\n");
    let second = commit(dir, "ignore it");
    write(dir, "gen.txt", "made\n");
    let was = snapshot(dir);
    let e = move_to(&tools(), dir, &first).unwrap_err();
    assert!(e.message.contains("gen.txt"), "{}", e.message);
    assert_eq!((head(dir), snapshot(dir)), (second, was));
    fs::remove_file(dir.join("gen.txt")).unwrap();
    move_to(&tools(), dir, &first).unwrap();
    assert_eq!(head(dir), first);
}

#[test]
fn a_branch_stacked_below_stays_where_it_is() {
    let tmp = diverged();
    let dir = tmp.path();
    git(dir, &["config", "rebase.updateRefs", "true"]);
    git(dir, &["branch", "below"]);
    let below = head(dir);
    write(dir, "more.txt", "m\n");
    commit(dir, "more");
    rebase(dir);
    assert_eq!(git(dir, &["rev-parse", "below"]).trim(), below);
}

/// Any `git status` locks the index for a moment. None of a rebase, or of
/// its undo, fails for one.
#[test]
fn an_index_locked_by_another_git_is_waited_for() {
    let tmp = diverged();
    let dir = tmp.path();
    write(dir, "b.txt", "staged\n");
    git(dir, &["add", "b.txt"]);
    let (from, status) = (head(dir), git(dir, &["status", "--porcelain"]));
    let locked = |act: &dyn Fn()| {
        let lock = dir.join(".git/index.lock");
        fs::write(&lock, "").unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(150));
                fs::remove_file(&lock).unwrap();
            });
            act();
        });
    };
    let kept = std::cell::OnceCell::new();
    locked(&|| assert!(kept.set(aside(dir)).is_ok()));
    let kept = kept.get().unwrap();
    locked(&|| rebase(dir));
    assert_ne!(head(dir), from);
    locked(&|| move_to(&tools(), dir, &from).unwrap());
    assert_eq!(head(dir), from);
    locked(&|| put(&tools(), dir, kept, Side::Before).unwrap());
    assert_eq!(git(dir, &["status", "--porcelain"]), status);
}

/// Every commit of a rebase locks the index, so a `git status` can meet any
/// of them. The rebase goes on, and comes to what it would have.
#[test]
fn a_rebase_goes_on_where_another_git_locked_the_index() {
    let rebased = |disturbed: bool| {
        let tmp = repo(&[("a.txt", LINES), ("b.txt", "b\n")]);
        let dir = tmp.path();
        git(dir, &["switch", "-q", "-c", "topic"]);
        for n in 0..6 {
            write(dir, &format!("t{n}.txt"), "t\n");
            if n == 3 {
                write(dir, "a.txt", LINES.replace('1', "uno"));
            }
            git(dir, &["add", "-A"]);
            let (author, date) = (
                format!("--author=A{n} <a{n}@x>"),
                format!("--date=@{n}00000000 +0100"),
            );
            let message = format!("commit {n}\n\nits body");
            git(dir, &["commit", "-q", &author, &date, "-m", &message]);
        }
        git(dir, &["switch", "-q", "main"]);
        write(dir, "a.txt", LINES.replace('1', "one"));
        commit(dir, "main moves");
        git(dir, &["switch", "-q", "topic"]);
        let onto = git(dir, &["rev-parse", "main"]);
        let done = std::sync::atomic::AtomicBool::new(false);
        let order = std::sync::atomic::Ordering::Relaxed;
        std::thread::scope(|s| {
            s.spawn(|| {
                let lock = dir.join(".git/index.lock");
                while disturbed && !done.load(order) {
                    if fs::File::create_new(&lock).is_ok() {
                        std::thread::sleep(std::time::Duration::from_millis(3));
                        fs::remove_file(&lock).unwrap();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(4));
                }
            });
            let ends = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let e = start(&tools(), dir, onto.trim(), None).unwrap_err();
                assert_eq!(left(dir), ["a.txt"], "{e}");
                write(dir, "a.txt", LINES.replace('1', "both"));
                go_on(&tools(), dir, &scan(&tools(), dir).unwrap()).unwrap();
            }));
            done.store(true, order);
            ends.unwrap_or_else(|e| std::panic::resume_unwind(e));
        });
        assert_eq!(under_way(&tools(), dir).unwrap(), None);
        assert_eq!(git(dir, &["status", "--porcelain"]), "");
        git(dir, &["log", "--format=%T %an %ae %ad %B", "main..topic"])
    };
    let expected = rebased(false);
    for _ in 0..5 {
        assert_eq!(rebased(true), expected);
    }
}

/// git dies where the index is locked between applying a commit and
/// committing it. Each commit is still made as it was, an empty one too.
#[test]
fn a_commit_git_died_on_is_made_as_it_was() {
    let rebased = |locked: Option<&str>| {
        let tmp = diverged();
        let dir = tmp.path();
        let date = "--date=@900000000 +0100";
        git(dir, &["commit", "-q", "--amend", "--no-edit", date]);
        git(dir, &["config", "notes.rewriteRef", "refs/notes/*"]);
        for n in 0..3 {
            if n != 1 {
                write(dir, &format!("t{n}.txt"), "t\n");
                git(dir, &["add", "-A"]);
            }
            let (author, date) = (
                format!("--author=A{n} <a{n}@x>"),
                format!("--date=@{n}00000000 +0100"),
            );
            let message = format!("commit {n}\n\n#{n} is no comment");
            let cleanup = "--cleanup=verbatim";
            let args = ["commit", "-q", "--allow-empty", cleanup, &author, &date];
            git(dir, &[&args[..], &["-m", &message]].concat());
            git(dir, &["notes", "add", "-m", &format!("note {n}")]);
        }
        let hook = dir.join(".git/hooks/reference-transaction");
        if let Some(unlock) = locked {
            // git writes CHERRY_PICK_HEAD between the two.
            let script = format!(
                "#!/bin/sh\n[ \"$1\" = committed ] || exit 0\n\
                 while read -r old new ref; do\n\
                 case \"$ref $new\" in\n\
                 *\" 0000000000000000000000000000000000000000\") ;;\n\
                 \"CHERRY_PICK_HEAD \"*)\n\
                 echo >>.git/met; : >.git/index.lock\n{unlock}\n;;\n\
                 esac\ndone\n"
            );
            fs::create_dir_all(hook.parent().unwrap()).unwrap();
            write(dir, ".git/hooks/reference-transaction", script);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let onto = git(dir, &["rev-parse", "main"]);
        match locked {
            // Stopped by a git of the user's own, and continued by chasm.
            Some("") => {
                let ended = git::run(&tools(), dir, ["rebase", onto.trim()]);
                assert!(ended.unwrap_err().index_locked());
                fs::remove_file(dir.join(".git/index.lock")).unwrap();
                fs::remove_file(&hook).unwrap();
                go_on(&tools(), dir, &scan(&tools(), dir).unwrap()).unwrap();
            }
            _ => start(&tools(), dir, onto.trim(), None).unwrap(),
        }
        let met = read(dir, ".git/met").unwrap_or_default().lines().count();
        assert_eq!(under_way(&tools(), dir).unwrap(), None);
        assert_eq!(git(dir, &["status", "--porcelain"]), "");
        let format = "--format=%T %an %ae %ad %B%N";
        (met, git(dir, &["log", "--notes", format, "main..topic"]))
    };
    let (_, expected) = rebased(None);
    assert_eq!(expected.matches("is no comment").count(), 3);
    assert_eq!(expected.matches("note ").count(), 3);
    let unlock = "(sleep 0.1; rm .git/index.lock) >/dev/null 2>&1 &";
    assert_eq!(rebased(Some(unlock)), (4, expected.clone()));
    assert_eq!(rebased(Some("")), (1, expected));
}

#[test]
fn a_rewrite_a_branch_needs_stays_recorded_while_another_branch_goes() {
    let tmp = diverged();
    let dir = tmp.path();
    let by = || Instant::now() + std::time::Duration::from_secs(30);
    let record = |before: &str| {
        write(dir, "topic.txt", before);
        commit(dir, "rewritten");
        record_rewritten(&tools(), dir, "topic", before, head(dir).trim(), by()).unwrap();
    };
    let first = head(dir).trim().to_owned();
    git(dir, &["branch", "stacked"]);
    git(dir, &["reset", "-q", "--hard", "main"]);
    record(&first);
    // Git fails on it as on a branch deleted after git listed it.
    write(
        dir,
        ".git/refs/heads/going",
        format!("{}\n", "1".repeat(40)),
    );
    let second = head(dir).trim().to_owned();
    git(dir, &["reset", "-q", "--hard", "main"]);
    record(&second);
    let kept = upstream::rewritten(&tools(), dir, "topic", by()).unwrap();
    assert!(kept.iter().any(|old| old.before == first));
}
