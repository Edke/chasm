//! How far a project's main checkout is behind its remote, checked by a
//! real chasmd against a bare repository, and bringing it up to date.

use crate::support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chasm_client::TopicHandle;
use chasm_model::Harness;
use chasm_protocol::ctl::{Request as Ctl, Response};
use chasm_protocol::{
    ActResult, Action, BusyReason, Created, FetchBody, FetchReq, GitAct, GitDone, GitRefused,
    ProjectId, Rejection, Row, SendMode, Topic, UpdateRefused, UpstreamRow, WorktreeAgentState,
    WorktreeRef,
};
use support::app::App;
use support::live::Live;
use support::wait_until;

use crate::worktrees::index_rows;

/// A second of chasmd's schedule passes in 2 ms: a project is checked every
/// 600 ms, and one that failed tried again after 120 ms.
const UNIT: (&str, &str) = ("CHASM_TEST_PR_UNIT_MS", "2");

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

/// Stands in for a remote's end of a fetch: refuses while `refuse` is
/// beside it, and logs when each began and ended.
const UPLOAD_PACK: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
[ -e "$dir/refuse" ] && { echo "fatal: no route" >&2; exit 1; }
echo begin >> "$dir/log"
git upload-pack "$@"
status=$?
echo end >> "$dir/log"
exit $status
"#;

struct Fixture {
    app: App,
    index: TopicHandle,
    live: Live,
    dir: PathBuf,
    _tmp: tempfile::TempDir,
}

/// A project whose `main` tracks `origin`'s, and a clone that gives
/// `origin` commits.
struct Project {
    id: ProjectId,
    root: PathBuf,
    other: PathBuf,
}

impl Fixture {
    fn new(scripts: &[&str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        let pack = dir.join("upload-pack");
        fs::write(&pack, UPLOAD_PACK).unwrap();
        fs::set_permissions(&pack, fs::Permissions::from_mode(0o755)).unwrap();
        let live = Live::with_vars(
            scripts,
            &[
                (chasm_daemon::publish::pr::GH_BIN_ENV, "/nonexistent/gh"),
                UNIT,
            ],
        );
        let mut app = App::new(&live);
        let index = app.subscribe(Topic::Index {});
        Self {
            app,
            index,
            live,
            dir,
            _tmp: tmp,
        }
    }

    /// [`Self::unlisted`], listed in the sidebar.
    fn project(&mut self, name: &str, behind: usize) -> Project {
        let project = self.unlisted(name, behind);
        self.list(&project);
        project
    }

    fn list(&mut self, project: &Project) {
        let project = project.id.clone();
        let done = self.app.act(Action::ListSidebarProject { project });
        assert!(matches!(done, ActResult::Done { .. }), "{done:?}");
    }

    /// A project named `name`, behind by `behind` commits its repository
    /// hasn't heard of.
    fn unlisted(&self, name: &str, behind: usize) -> Project {
        let bare = self.dir.join(format!("{name}.git"));
        let url = bare.to_str().unwrap();
        git(&self.dir, &["init", "-q", "--bare", "-b", "main", url]);
        let root = self.dir.join(name);
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "t"]);
        git(&root, &["config", "user.email", "t@t"]);
        commit(&root, "README", "hello\n");
        git(&root, &["remote", "add", "origin", url]);
        git(&root, &["push", "-q", "-u", "origin", "main"]);
        let pack = self.dir.join("upload-pack");
        let pack = ["config", "remote.origin.uploadpack", pack.to_str().unwrap()];
        git(&root, &pack);
        let other = self.dir.join(format!("{name}-other"));
        git(&self.dir, &["clone", "-q", url, other.to_str().unwrap()]);
        let mut project = Project {
            id: ProjectId(String::new()),
            root,
            other,
        };
        for n in 0..behind {
            project.push(&format!("newer-{n}"), "newer\n");
        }
        project.id = self.add(&project.root);
        project
    }

    fn add(&self, root: &Path) -> ProjectId {
        match self.live.ctl(Ctl::ProjectAdd {
            path: root.to_owned(),
            name: None,
        }) {
            Response::ProjectAdded { project_id, .. } => ProjectId(project_id),
            other => panic!("{other:?}"),
        }
    }

    #[track_caller]
    fn wait(&mut self, what: &str, id: &ProjectId, cond: impl Fn(Option<&UpstreamRow>) -> bool) {
        let index = self.index;
        self.app.wait(what, |app| {
            index_rows(app, index).iter().any(|row| match row {
                Row::Worktree(w) => w.main && w.project == *id && cond(w.upstream.as_ref()),
                _ => false,
            })
        });
    }

    #[track_caller]
    fn behind(&mut self, project: &Project, n: u64) {
        self.wait(&format!("{n} behind"), &project.id, |up| {
            up.is_some_and(|up| up.behind == Some(n) && up.name == "origin/main" && !up.failed)
        });
    }

    fn update(&mut self, project: &Project, busy: bool) -> ActResult {
        self.app.act(Action::Git {
            worktree: project.worktree(),
            act: GitAct::Update {
                branch: "main".into(),
                busy,
            },
        })
    }

    fn touch(&self, name: &str) {
        fs::write(self.dir.join(name), "").unwrap();
    }
}

impl Project {
    fn push(&self, file: &str, text: &str) -> String {
        let tip = commit(&self.other, file, text);
        git(&self.other, &["push", "-q"]);
        tip
    }

    fn head(&self) -> String {
        git(&self.root, &["rev-parse", "main"])
    }

    fn worktree(&self) -> WorktreeRef {
        WorktreeRef {
            project: self.id.clone(),
            path: self.root.to_str().unwrap().to_owned(),
        }
    }
}

fn updated(result: ActResult) -> u64 {
    let (commits, own) = updated_with(result);
    assert_eq!(own, 0);
    commits
}

/// The commits it gained, and those of its own put on top.
fn updated_with(result: ActResult) -> (u64, u64) {
    match result {
        ActResult::Done {
            created:
                Some(Created::Git(GitDone::Updated {
                    branch,
                    from,
                    commits,
                    own,
                    set_aside,
                })),
            ..
        } => {
            assert_eq!((&*branch, &*from), ("main", "origin/main"));
            assert_eq!(set_aside, None);
            (commits, own)
        }
        other => panic!("not updated: {other:?}"),
    }
}

fn refused(result: ActResult) -> UpdateRefused {
    match result {
        ActResult::Rejected {
            reason: Rejection::Git(GitRefused::Update(why)),
        } => why,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn the_count_follows_the_remote_and_the_branch() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 2);
    let was = project.head();
    fx.behind(&project, 2);
    assert_eq!(project.head(), was, "a check moves nothing");
    project.push("third", "3\n");
    fx.behind(&project, 3);
    // The user's own pull counts at once.
    git(&project.root, &["pull", "-q", "--ff-only"]);
    fx.behind(&project, 0);
}

#[test]
fn a_failed_check_takes_the_count_away_until_one_succeeds() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    fx.behind(&project, 1);
    fx.touch("refuse");
    fx.wait("the failure", &project.id, |up| {
        up.is_some_and(|up| up.failed && up.behind.is_none() && up.checked_ms.is_some())
    });
    // Counting again tells nothing of the remote.
    commit(&project.root, "mine", "mine\n");
    fx.wait("the commit", &project.id, |up| {
        up.is_some_and(|up| up.ahead == 1 && up.behind.is_none())
    });
    fs::remove_file(fx.dir.join("refuse")).unwrap();
    fx.behind(&project, 1);
}

#[test]
fn only_a_branch_that_tracks_a_remotes_has_a_count() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    fx.behind(&project, 1);
    git(&project.root, &["checkout", "-q", "-b", "elsewhere"]);
    fx.wait("no count on another branch", &project.id, |up| up.is_none());
    let update = fx.update(&project, false);
    let what = vec!["HEAD".to_owned()];
    let reason = Rejection::Git(GitRefused::Changed { what });
    assert_eq!(update, ActResult::Rejected { reason });
    git(&project.root, &["checkout", "-q", "main"]);
    fx.behind(&project, 1);
    git(&project.root, &["branch", "--unset-upstream"]);
    fx.wait("no count untracked", &project.id, |up| up.is_none());
    let branch = "main".to_owned();
    let why = refused(fx.update(&project, false));
    assert_eq!(why, UpdateRefused::Untracked { branch });
}

#[test]
fn a_project_is_fetched_once_the_sidebar_lists_it() {
    let mut fx = Fixture::new(&[]);
    let project = fx.unlisted("repo", 1);
    fx.wait("its branch", &project.id, |up| {
        up.is_some_and(|up| up.behind.is_none() && !up.failed)
    });
    let other = fx.project("other", 1);
    fx.behind(&other, 1);
    let log = fs::read_to_string(fx.dir.join("log")).unwrap();
    assert_eq!(log.matches("begin").count(), 1, "{log}");
    fx.list(&project);
    fx.behind(&project, 1);
}

#[test]
fn an_update_moves_main_forward_beside_other_changes() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    fx.behind(&project, 1);
    // One the last check didn't see.
    let tip = project.push("again", "again\n");
    fs::write(project.root.join("README"), "mine\n").unwrap();
    fs::write(project.root.join("loose"), "mine\n").unwrap();
    assert_eq!(updated(fx.update(&project, false)), 2);
    assert_eq!(project.head(), tip);
    assert!(project.root.join("again").exists());
    let status = git(&project.root, &["status", "--porcelain"]);
    assert_eq!(status, "M README\n?? loose");
    fx.behind(&project, 0);
    assert_eq!(updated(fx.update(&project, false)), 0);
}

#[test]
fn an_update_is_refused_with_its_reason_and_changes_nothing() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    fx.behind(&project, 1);
    let was = project.head();
    let from = "origin/main".to_owned();

    fs::write(project.root.join("newer-0"), "mine\n").unwrap();
    let why = refused(fx.update(&project, false));
    let files = vec!["newer-0".to_owned()];
    let from_ = from.clone();
    assert_eq!(why, UpdateRefused::Uncommitted { from: from_, files });
    let mine = fs::read_to_string(project.root.join("newer-0")).unwrap();
    assert_eq!((mine.as_str(), project.head()), ("mine\n", was.clone()));
    fs::remove_file(project.root.join("newer-0")).unwrap();

    fx.touch("refuse");
    match refused(fx.update(&project, false)) {
        UpdateRefused::Unreachable { from: of, .. } => assert_eq!(of, from),
        other => panic!("{other:?}"),
    }
    fs::remove_file(fx.dir.join("refuse")).unwrap();
}

#[test]
fn an_update_under_an_agent_at_work_waits_to_be_agreed_to() {
    let mut fx = Fixture::new(&[&crate::worktrees::mid_turn()]);
    let project = fx.project("repo", 1);
    fx.behind(&project, 1);
    let was = project.head();
    let session = match fx.app.act(Action::NewSession {
        parent: None,
        harness: Harness::Claude,
        cwd: project.root.to_string_lossy().into_owned(),
        resume: None,
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    }) {
        ActResult::Done {
            created: Some(Created::Session { session }),
            ..
        } => session,
        other => panic!("{other:?}"),
    };
    let sent = fx.app.act(Action::Send {
        attachments: Vec::new(),
        session,
        text: "one".into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    });
    assert!(matches!(sent, ActResult::Done { .. }), "{sent:?}");
    let worktree = project.worktree();
    let app = &mut fx.app;
    wait_until("the agent to work", || {
        let worktree = worktree.clone();
        match app.fetch(FetchReq::InspectWorktree { worktree }) {
            Ok(FetchBody::InspectWorktree { inspection }) => (inspection.agents.iter())
                .any(|a| matches!(a.state, WorktreeAgentState::Working {})),
            other => panic!("{other:?}"),
        }
    });
    match fx.update(&project, false) {
        ActResult::Rejected {
            reason:
                Rejection::Busy {
                    reason: BusyReason::Turn {},
                    agent: Some(agent),
                },
        } => assert_eq!(agent.session, session),
        other => panic!("{other:?}"),
    }
    assert_eq!(project.head(), was);
    assert_eq!(updated(fx.update(&project, true)), 1);
    // With nothing to move there is nothing to ask.
    assert_eq!(updated(fx.update(&project, false)), 0);
}

/// The files and refs an update that is refused has to leave alone.
fn everything(project: &Project) -> String {
    [
        git(&project.root, &["for-each-ref", "refs/heads"]),
        git(&project.root, &["symbolic-ref", "HEAD"]),
        git(&project.root, &["status", "--porcelain=v2", "--branch"]),
        git(&project.root, &["diff", "HEAD"]),
    ]
    .join("\n")
}

fn no_rebase(project: &Project) {
    for state in ["rebase-merge", "rebase-apply"] {
        assert!(!project.root.join(".git").join(state).exists(), "{state}");
    }
}

fn subjects(dir: &Path, range: &str) -> String {
    let log = git(dir, &["log", "--topo-order", "--format=%s", range]);
    log.lines().collect::<Vec<_>>().join(" ")
}

#[test]
fn own_commits_go_on_top_of_the_remotes() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 2);
    let root = &project.root;
    commit(root, "one", "1\n");
    // A branch merged into main, as a merge commit.
    git(root, &["checkout", "-q", "-b", "side"]);
    commit(root, "side", "side\n");
    git(root, &["checkout", "-q", "main"]);
    commit(root, "two", "2\n");
    git(root, &["merge", "-q", "--no-ff", "-m", "merged", "side"]);
    fx.behind(&project, 2);
    let theirs = git(&project.other, &["rev-parse", "HEAD"]);
    // Changes in files of the user's own commits, and in no commit.
    fs::write(root.join("one"), "changed\n").unwrap();
    fs::write(root.join("README"), "staged\n").unwrap();
    git(root, &["add", "README"]);
    fs::write(root.join("loose"), "loose\n").unwrap();
    let status = git(root, &["status", "--porcelain"]);

    assert_eq!(updated_with(fx.update(&project, false)), (2, 4));
    no_rebase(&project);
    assert_eq!(git(root, &["merge-base", "main", &theirs]), theirs);
    assert_eq!(subjects(root, "origin/main..main^1"), "two one");
    assert_eq!(subjects(root, "main^1..main"), "merged side");
    assert_eq!(git(root, &["rev-parse", "origin/main"]), theirs);
    assert_eq!(git(root, &["status", "--porcelain"]), status);
    assert_eq!(fs::read_to_string(root.join("one")).unwrap(), "changed\n");
    // Nothing was pushed.
    let bare = fx.dir.join("repo.git");
    assert_eq!(git(&bare, &["rev-parse", "main"]), theirs);
    fx.wait("up to date", &project.id, |up| {
        up.is_some_and(|up| (up.behind, up.ahead) == (Some(0), 4))
    });
}

#[test]
fn a_conflict_leaves_main_as_it_was_and_names_the_files() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    let root = &project.root;
    commit(root, "fine", "fine\n");
    commit(root, "newer-0", "mine\n");
    fx.behind(&project, 1);
    fs::write(root.join("README"), "staged\n").unwrap();
    git(root, &["add", "README"]);
    fs::write(root.join("README"), "and more\n").unwrap();
    fs::write(root.join("loose"), "loose\n").unwrap();
    let was = everything(&project);
    let index = git(root, &["ls-files", "--stage"]);
    assert_eq!(
        refused(fx.update(&project, false)),
        UpdateRefused::Conflicts {
            branch: "main".into(),
            from: "origin/main".into(),
            files: vec!["newer-0".into()],
        }
    );
    no_rebase(&project);
    assert_eq!(everything(&project), was);
    assert_eq!(git(root, &["ls-files", "--stage"]), index);
    assert!(root.join("loose").exists());
}

#[test]
fn changes_the_remotes_commits_touch_stop_an_update_with_own_commits() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    commit(&project.root, "mine", "mine\n");
    fx.behind(&project, 1);
    fs::write(project.root.join("newer-0"), "uncommitted\n").unwrap();
    let was = everything(&project);
    assert_eq!(
        refused(fx.update(&project, false)),
        UpdateRefused::Uncommitted {
            from: "origin/main".into(),
            files: vec!["newer-0".into()],
        }
    );
    assert_eq!(everything(&project), was);
    let text = fs::read_to_string(project.root.join("newer-0")).unwrap();
    assert_eq!(text, "uncommitted\n");
}

fn script(path: &Path, text: &str) {
    fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn failure(result: ActResult) -> String {
    match result {
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(failure),
        } => failure.message,
        other => panic!("{other:?}"),
    }
}

/// Hooks run and commits are signed as in git's own rebase; one that fails
/// or waits for an answer leaves main as it was.
#[test]
fn hooks_and_signing_are_the_users_and_never_hang() {
    let mut fx = Fixture::new(&[]);
    fx.live.kill9();
    fx.live.vars.push(("CHASM_TEST_UPDATE_REBASE_MS", "3000"));
    fx.live.start();
    let project = fx.project("repo", 1);
    let root = &project.root;
    commit(root, "mine", "mine\n");
    fx.behind(&project, 1);
    let was = everything(&project);

    let hook = root.join(".git/hooks/pre-rebase");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    script(&hook, "echo not today >&2; exit 1");
    let why = failure(fx.update(&project, false));
    assert!(why.contains("not today"), "{why}");
    assert_eq!(everything(&project), was);
    fs::remove_file(&hook).unwrap();

    let gpg = fx.dir.join("gpg");
    git(root, &["config", "gpg.program", gpg.to_str().unwrap()]);
    git(root, &["config", "commit.gpgSign", "true"]);
    script(&gpg, "echo no key >&2; exit 1");
    let why = failure(fx.update(&project, false));
    assert!(why.contains("no key"), "{why}");
    no_rebase(&project);
    assert_eq!(everything(&project), was);

    script(&gpg, "exec sleep 60");
    let why = failure(fx.update(&project, false));
    assert!(why.contains("waiting for an answer"), "{why}");
    no_rebase(&project);
    assert_eq!(everything(&project), was);

    script(
        &gpg,
        "cat >/dev/null; echo '[GNUPG:] SIG_CREATED ' >&2; echo SIGNED-HERE",
    );
    assert_eq!(updated_with(fx.update(&project, false)), (1, 1));
    let made = git(root, &["cat-file", "commit", "main"]);
    assert!(made.contains("SIGNED-HERE"), "{made}");
}

/// Whether git got to the end or not when chasmd died, main ends whole and
/// the update sent again is answered.
#[test]
fn an_update_cut_short_leaves_no_rebase_behind() {
    for (point, conflicts) in [
        ("git-put", false),
        ("git-rebased", false),
        ("git-putting-back", false),
        ("git-rebased", true),
        ("git-aborted", true),
    ] {
        let mut fx = Fixture::new(&[]);
        let project = fx.project("repo", 1);
        let root = &project.root;
        let file = if conflicts { "newer-0" } else { "mine" };
        commit(root, file, "mine\n");
        fx.behind(&project, 1);
        fs::write(root.join("README"), "changed\n").unwrap();
        let was = everything(&project);
        fx.live.kill9();
        fx.live.vars.push(("CHASM_TEST_KILL_AT", point));
        fx.live.start();
        let action = Action::Git {
            worktree: project.worktree(),
            act: GitAct::Update {
                branch: "main".into(),
                busy: false,
            },
        };
        let id = chasm_client::new_action_id();
        // The fixture's client all along: it reconnects by itself, and
        // chasmd refuses a second `App` beside it.
        fx.app.client.act_with_id(id, action);
        fx.live.wait_exit();
        fx.live.vars.retain(|(k, _)| *k != "CHASM_TEST_KILL_AT");
        fx.live.start();
        // Unanswered, it is sent again once the client is back.
        let again = fx.app.ack(id);
        no_rebase(&project);
        assert_eq!(git(root, &["status", "--porcelain"]), "M README", "{point}");
        match (conflicts, point) {
            (false, _) => {
                assert_eq!(updated_with(again), (1, 1), "{point}");
                assert_eq!(subjects(root, "origin/main..main"), "mine");
            }
            (true, "git-rebased") => {
                let why = refused(again);
                assert!(matches!(why, UpdateRefused::Conflicts { .. }), "{why:?}");
                assert_eq!(everything(&project), was, "{point}");
            }
            (true, _) => {
                let why = failure(again);
                assert!(why.contains("cut short"), "{why}");
                assert_eq!(everything(&project), was, "{point}");
            }
        }
    }
}

/// Worktrees made from commits an update rewrote, at the last of them and
/// between, one of them recorded as made from that commit.
#[test]
fn worktrees_from_rewritten_commits_rebase_and_merge_without_them() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 0);
    let root = project.root.clone();
    let lines = |first: &str, last: &str| format!("{first}\n2\n3\n{last}\n");
    git(&project.other, &["pull", "-q"]);
    commit(&root, "text", &lines("1", "4"));
    git(&root, &["push", "-q"]);
    git(&project.other, &["pull", "-q"]);
    // The second undoes the line of the first, so that replaying the first
    // again would conflict, and the remote changes what is beside them, so
    // that git can't tell the new commits from the old by their patches.
    let first = commit(&root, "text", &lines("1", "four"));
    let wt = |name: &str, from: &str| {
        let path = fx.dir.join(name);
        let at = path.to_str().unwrap();
        git(&root, &["worktree", "add", "-q", "-b", name, at, from]);
        commit(&path, name, "work\n");
        path
    };
    let early = wt("early", &first);
    git(&root, &["config", "branch.early.chasm-base", &first]);
    commit(&root, "text", &lines("1", "vier"));
    let late = wt("late", "main");
    let merged = wt("merged", "main");
    project.push("text", &lines("one", "4"));
    fx.behind(&project, 1);
    assert_eq!(updated_with(fx.update(&project, false)), (1, 2));
    // Again, so that what the first update made is rewritten too.
    project.push("more", "more\n");
    fx.behind(&project, 1);
    assert_eq!(updated_with(fx.update(&project, false)), (1, 2));

    let reference = |path: &Path| WorktreeRef {
        project: project.id.clone(),
        path: path.to_str().unwrap().to_owned(),
    };
    for path in [&early, &late] {
        let done = fx.app.act(Action::RebaseWorktree {
            worktree: reference(path),
            onto: None,
            from: None,
            set_aside: None,
        });
        let ActResult::Done {
            created: Some(Created::Rebased { commits, .. }),
            ..
        } = done
        else {
            panic!("{path:?}: {done:?}");
        };
        assert_eq!(commits, Some(1));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(subjects(path, "main..HEAD"), name);
    }
    let main = project.head();
    let done = fx.app.act(Action::MergeWorktree {
        worktree: reference(&merged),
        into: None,
        rebase: None,
        no_verify: false,
        from: None,
        remove: false,
        rebase_busy: false,
        wait: false,
    });
    assert!(matches!(done, ActResult::Done { .. }), "{done:?}");
    assert_eq!(subjects(&root, &format!("{main}..main")), "merged");
}

#[test]
fn an_update_never_runs_during_a_merge_into_main() {
    let mut fx = Fixture::new(&[]);
    let project = fx.project("repo", 1);
    let root = project.root.clone();
    let (began, go) = (fx.dir.join("began"), fx.dir.join("go"));
    let hook = format!(
        "touch {}; while [ -d {} ] && [ ! -e {} ]; do sleep 0.05; done",
        began.display(),
        fx.dir.display(),
        go.display()
    );
    let config = format!("worktree: {{hooks: {{pre_merge: ['{hook}']}}}}\n");
    commit(&root, ".chasm.yaml", &config);
    let path = fx.dir.join("topic");
    let at = path.to_str().unwrap();
    git(&root, &["worktree", "add", "-q", "-b", "topic", at]);
    commit(&path, "topic", "topic\n");
    fx.behind(&project, 1);
    let merge = chasm_client::new_action_id();
    let worktree = WorktreeRef {
        project: project.id.clone(),
        path: at.to_owned(),
    };
    let action = Action::MergeWorktree {
        worktree,
        into: None,
        rebase: None,
        no_verify: false,
        from: None,
        remove: false,
        rebase_busy: false,
        wait: false,
    };
    fx.app.client.act_with_id(merge, action);
    wait_until("the merge's hook", || began.exists());
    let was = project.head();
    let reason = Rejection::WorktreeBusy {};
    assert_eq!(fx.update(&project, false), ActResult::Rejected { reason });
    assert_eq!(project.head(), was);
    fs::write(&go, "").unwrap();
    let merged = fx.app.ack(merge);
    assert!(matches!(merged, ActResult::Done { .. }), "{merged:?}");
    assert_eq!(updated_with(fx.update(&project, false)), (1, 2));
    assert_eq!(subjects(&root, "origin/main..main"), "topic .chasm.yaml");
}
