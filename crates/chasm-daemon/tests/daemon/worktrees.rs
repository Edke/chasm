//! Worktree operations end to end: a real chasmd creating, removing and
//! restoring worktrees of a disposable repository whose `.chasm.yaml`
//! runs its hooks through a recording `hook_shell`.

use crate::support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use chasm_client::ctl::{Request as Ctl, Response};
use chasm_client::{TopicHandle, View};
use chasm_daemon::worktree::NAMING_BIN_ENV;
use chasm_model::{ActionId, SessionId, TerminalId};
use chasm_protocol::{
    ActResult, Action, CleanupReason, ClientKind, Created, FetchBody, FetchReq, Hold, ProjectId,
    Rejection, RemovalPolicy, RemovedBranch, Row, SendMode, SetupStage, TerminalLifecycle,
    TerminalRow, Topic, WorktreeAgentState, WorktreeFailure, WorktreeOpKind, WorktreeOpRow,
    WorktreeOpState, WorktreeRef, WorktreeStage,
};
use support::app::App;
use support::live::{Live, link_script};
use support::wait_until;

/// Logs each call, then runs the command with sh.
const RECORDER: &str = r#"#!/bin/sh
printf '%s|%s|%s|%s|%s\n' "$(printf '%s\n' "$2" | head -n 1)" "$(pwd -P)" "$CHASM_HANDLE" "$CHASM_WORKTREE" "$CHASM_PROJECT_ROOT" >> "$(dirname "$0")/calls"
exec sh -c "$2"
"#;

/// Hooks by the branch's prefix: `fail-` fails unless `ok` is in the
/// project, `gate-` waits for `release` beside it, `slow-` outlasts any
/// timeout; every branch gets the first hook. Removing a `hold-` one
/// waits for `release` in its second `pre_remove` hook.
const HOOKS: &str = r#"post_create:
  - echo "hello from $CHASM_HANDLE"
  - |
    case "$CHASM_HANDLE" in
      fail-*) test -e "$CHASM_PROJECT_ROOT/ok" || { echo installing; exit 3; } ;;
      gate-*)
        echo $$ > "$CHASM_PROJECT_ROOT/../hook.pid"
        echo waiting
        while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -e "$CHASM_PROJECT_ROOT/../release" ]; do sleep 0.05; done ;;
      slow-*) echo started; sleep 60 ;;
    esac
pre_remove:
  - echo "removing $CHASM_HANDLE"
  - |
    case "$CHASM_HANDLE" in
      hold-*)
        echo $$ > "$CHASM_PROJECT_ROOT/../remove.pid"
        while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -e "$CHASM_PROJECT_ROOT/../release" ]; do sleep 0.05; done ;;
    esac
"#;

pub(crate) struct Fixture {
    pub(crate) live: Live,
    /// Holds the repository, its worktrees and the recorder.
    pub(crate) dir: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) project: ProjectId,
    _tmp: tempfile::TempDir,
}

/// Stands in for `claude` naming a branch: logs its last argument, the
/// task, waits while `name-gate` exists and answers what `name` holds.
/// Removing the fixture directory also releases a cancelled namer.
const NAMER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
for last; do :; done
printf '%s\n' "$last" >> "$dir/named"
while [ -e "$dir/name-gate" ]; do sleep 0.05; done
cat "$dir/name"
"#;

impl Fixture {
    fn new(timeout_ms: u64) -> Self {
        Self::with(timeout_ms, "", &[])
    }

    /// With `extra` added to the project's `.chasm.yaml`.
    fn with_config(timeout_ms: u64, extra: &str) -> Self {
        Self::with(timeout_ms, extra, &[])
    }

    /// Agents play `scripts`, one per run started; shells are `/bin/sh`.
    pub(crate) fn with_scripts(timeout_ms: u64, scripts: &[&str]) -> Self {
        Self::with(timeout_ms, "", scripts)
    }

    fn with(timeout_ms: u64, extra: &str, scripts: &[&str]) -> Self {
        Self::with_hooks(timeout_ms, HOOKS, extra, scripts)
    }

    /// With `hooks` in place of [`HOOKS`].
    fn with_hooks(timeout_ms: u64, hooks: &str, extra: &str, scripts: &[&str]) -> Self {
        Self::build(timeout_ms, hooks, extra, scripts, None, "1000")
    }

    /// A repository on GitHub, known to chasmd as such, on a machine with
    /// no `gh`.
    fn on_github(timeout_ms: u64) -> Self {
        let fx = Self::build(timeout_ms, HOOKS, "", &[], Some(GITHUB_REMOTE), "1000");
        let mut app = App::new(&fx.live);
        let index = app.subscribe(Topic::Index {});
        app.wait("its repository", |app| {
            index_rows(app, index)
                .iter()
                .any(|r| matches!(r, Row::Project(p) if p.github.is_some()))
        });
        fx
    }

    fn with_naming_wait(timeout_ms: u64, naming_wait_ms: &'static str) -> Self {
        Self::build(timeout_ms, HOOKS, "", &[], None, naming_wait_ms)
    }

    fn build(
        timeout_ms: u64,
        hooks: &str,
        extra: &str,
        scripts: &[&str],
        remote: Option<&str>,
        naming_wait_ms: &'static str,
    ) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        let recorder = dir.join("recorder");
        link_script(&recorder, RECORDER);
        let namer = dir.join("namer");
        link_script(&namer, NAMER);
        fs::write(dir.join("name"), "Fix Login Page\n").unwrap();
        let root = dir.join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        fs::write(
            root.join(".chasm.yaml"),
            chasm_worktree::workmux::convert(&format!("{hooks}{extra}"), None)
                .unwrap()
                .project,
        )
        .unwrap();
        fs::write(root.join("README"), "hello\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        if let Some(url) = remote {
            git(&root, &["remote", "add", "origin", url]);
        }
        let leak = |s: String| -> &'static str { Box::leak(s.into_boxed_str()) };
        let live = Live::with_config(
            scripts,
            &[
                (NAMING_BIN_ENV, leak(namer.to_string_lossy().into_owned())),
                // Codex can't start, whatever the machine has installed.
                (chasm_codex::launch::BIN_ENV, "/nonexistent/codex"),
                (chasm_daemon::publish::pr::GH_BIN_ENV, "/nonexistent/gh"),
                ("CHASM_TEST_PR_UNIT_MS", "10"),
                // Refs are read again every 200 ms.
                ("CHASM_TEST_PR_PROBE_MS", "200"),
                ("CHASM_TEST_NAMING_WAIT_MS", naming_wait_ms),
            ],
            &format!(
                "terminal: {{ shell: /bin/sh }}\nworktree: {{ hook_timeout: {timeout_ms}ms, hook_shell: ['{}', -c] }}\n",
                recorder.display()
            ),
        );
        let project = match live.ctl(Ctl::ProjectAdd {
            path: root.clone(),
            name: None,
        }) {
            Response::ProjectAdded { project_id, .. } => ProjectId(project_id),
            other => panic!("{other:?}"),
        };
        Self {
            live,
            dir,
            root,
            project,
            _tmp: tmp,
        }
    }

    pub(crate) fn create(&self, name: &str, agent: bool) -> Action {
        Action::CreateWorktree {
            start: None,
            project: self.project.clone(),
            name: name.into(),
            base: None,
            pr: None,
            prompt: agent.then(|| "go".to_owned()),
            attachments: Vec::new(),
            agent,
            harness: chasm_model::Harness::Claude,
            from: None,
            model: None,
            effort: None,
            issue: None,
            issue_title: None,
            mode: None,
            last_picked: false,
        }
    }

    pub(crate) fn path(&self, handle: &str) -> PathBuf {
        self.dir.join("repo__worktrees").join(handle)
    }

    pub(crate) fn worktree(&self, handle: &str) -> WorktreeRef {
        WorktreeRef {
            project: self.project.clone(),
            path: self.path(handle).to_string_lossy().into_owned(),
        }
    }

    /// Each hook call: command, cwd, handle, worktree path, project root.
    pub(crate) fn calls(&self) -> Vec<Vec<String>> {
        fs::read_to_string(self.dir.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.split('|').map(str::to_owned).collect())
            .collect()
    }

    /// The session's current run, if one started.
    pub(crate) fn run_of(&self, session: SessionId) -> Option<String> {
        self.live
            .env
            .db()
            .query_row(
                "SELECT current_run FROM sessions WHERE session_id = ?1",
                [session.to_string()],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The texts of the session's queued prompts, in order.
    pub(crate) fn queued(&self, session: SessionId) -> Vec<String> {
        let db = self.live.env.db();
        let mut stmt = db
            .prepare(
                "SELECT text FROM prompts WHERE session_id = ?1 AND status = 'queued' \
                 ORDER BY seq",
            )
            .unwrap();
        stmt.query_map([session.to_string()], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The snapshot refs in the repository.
    fn snapshot_refs(&self) -> Vec<String> {
        git(
            &self.root,
            &["for-each-ref", "--format=%(refname)", "refs/chasm/removed/"],
        )
        .lines()
        .map(str::to_owned)
        .collect()
    }

    /// The prompts the stand-in namer was asked about.
    fn named(&self) -> String {
        fs::read_to_string(self.dir.join("named")).unwrap_or_default()
    }

    fn sessions(&self) -> i64 {
        self.live
            .env
            .db()
            .query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))
            .unwrap()
    }
}

impl Drop for Fixture {
    /// A gated hook orphaned by a failed test finishes.
    fn drop(&mut self) {
        let _ = fs::write(self.dir.join("release"), "");
    }
}

pub(crate) fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub(crate) fn failure(result: ActResult) -> WorktreeFailure {
    match result {
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(failure),
        } => failure,
        other => panic!("not a worktree failure: {other:?}"),
    }
}

pub(crate) fn created(result: &ActResult) -> (String, Option<SessionId>) {
    match result {
        ActResult::Done {
            created: Some(Created::Worktree { path, session, .. }),
            ..
        } => (path.clone(), *session),
        other => panic!("not a created worktree: {other:?}"),
    }
}

pub(crate) fn done(result: &ActResult) {
    assert!(matches!(result, ActResult::Done { .. }), "{result:?}");
}

/// The index's rows; none before its snapshot.
pub(crate) fn index_rows(app: &App, index: TopicHandle) -> Vec<Row> {
    match app.store.get(index).map(|t| &t.view) {
        Some(View::Index(rows)) => rows.values().cloned().collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn op_row(app: &App, index: TopicHandle, id: ActionId) -> Option<WorktreeOpRow> {
    index_rows(app, index).into_iter().find_map(|r| match r {
        Row::WorktreeOp(o) if o.id == id => Some(*o),
        _ => None,
    })
}

fn indexed(app: &App, index: TopicHandle, path: &str) -> bool {
    index_rows(app, index)
        .iter()
        .any(|r| matches!(r, Row::Worktree(w) if w.path == path))
}

pub(crate) fn inspect(app: &mut App, worktree: WorktreeRef) -> chasm_protocol::WorktreeInspection {
    match app.fetch(FetchReq::InspectWorktree { worktree }) {
        Ok(FetchBody::InspectWorktree { inspection }) => *inspection,
        other => panic!("{other:?}"),
    }
}

/// Started from a commit of another branch rather than from the branch.
#[test]
fn a_worktree_from_another_branchs_commit_counts_and_merges_only_its_own() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    created(&app.act(fx.create("lead", false)));
    let lead = fx.path("lead");
    fs::write(lead.join("parent"), "inherited\n").unwrap();
    git(&lead, &["add", "parent"]);
    git(&lead, &["commit", "-qm", "parent change"]);
    let commit = git(&lead, &["rev-parse", "HEAD"]);
    let mut create = fx.create("worker", false);
    let Action::CreateWorktree { base, .. } = &mut create else {
        unreachable!()
    };
    *base = Some(commit[..9].into());
    created(&app.act(create));
    let worker = fx.worktree("worker");
    let row = |app: &App| {
        index_rows(app, index).into_iter().find_map(|r| match r {
            Row::Worktree(w) if w.path == worker.path && w.diff.is_some() => Some(w),
            _ => None,
        })
    };
    let changed = |app: &mut App| -> Vec<String> {
        let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
            worktree: worker.clone(),
            scope: chasm_protocol::ChangeScope::Branch {},
            turns_of: None,
            ignore_whitespace: false,
        }) else {
            panic!("no branch changes")
        };
        changes.files.into_iter().map(|f| f.path).collect()
    };
    let history = |app: &mut App| match app.fetch(FetchReq::WorktreeHistory {
        worktree: worker.clone(),
        session: None,
    }) {
        Ok(FetchBody::WorktreeHistory { history }) => history,
        other => panic!("no history: {other:?}"),
    };
    app.wait("worker stats", |app| row(app).is_some());
    let initial = row(&app).unwrap();
    assert_eq!(initial.base.as_deref(), Some(&commit[..7]));
    assert_eq!((initial.commits, initial.diff.unwrap().files), (0, 0));
    assert!(changed(&mut app).is_empty());
    assert_eq!(history(&mut app).total, 0);

    let dir = fx.path("worker");
    fs::write(dir.join("worker"), "committed\n").unwrap();
    git(&dir, &["add", "worker"]);
    git(&dir, &["commit", "-qm", "worker change"]);
    app.wait("the worker's commit", |app| {
        row(app).is_some_and(|w| w.commits == 1 && w.diff.is_some_and(|d| d.files == 1))
    });
    assert_eq!(changed(&mut app), ["worker"]);
    let now = history(&mut app);
    assert_eq!(now.total, 1);
    let base = now.base.unwrap();
    assert_eq!((base.name.as_str(), base.new_total), (&commit[..7], 0));
    assert_eq!(base.fork.as_deref(), Some(commit.as_str()));

    let main = git(&fx.root, &["rev-parse", "main"]);
    let refused = failure(app.act(Action::MergeWorktree {
        worktree: worker.clone(),
        wait: true,
        into: None,
        rebase: None,
        no_verify: true,
        from: None,
        remove: false,
        rebase_busy: false,
    }));
    assert!(refused.message.contains(&commit[..7]), "{refused:?}");
    assert_eq!(git(&fx.root, &["rev-parse", "main"]), main);

    // Started from the branch, it is told against that branch as it moves.
    let mut create = fx.create("nested", false);
    let Action::CreateWorktree { base, .. } = &mut create else {
        unreachable!()
    };
    *base = Some("lead".into());
    created(&app.act(create));
    let nested = fx.worktree("nested");
    let row = |app: &App| {
        index_rows(app, index).into_iter().find_map(|r| match r {
            Row::Worktree(w) if w.path == nested.path && w.diff.is_some() => Some(w),
            _ => None,
        })
    };
    app.wait("nested stats", |app| row(app).is_some());
    let initial = row(&app).unwrap();
    assert_eq!(initial.base.as_deref(), Some("lead"));
    assert_eq!(initial.commits, 0);
    assert_eq!(initial.diff.unwrap().files, 0);

    let dir = fx.path("nested");
    fs::write(dir.join("worker"), "committed\n").unwrap();
    git(&dir, &["add", "worker"]);
    git(&dir, &["commit", "-qm", "worker change"]);
    fs::write(dir.join("worker"), "committed\nlocal\n").unwrap();
    fs::write(lead.join("parent"), "moved\n").unwrap();
    git(&lead, &["commit", "-qam", "lead moves on"]);
    app.wait("nested edit", |app| {
        row(app).is_some_and(|w| w.commits == 1 && w.uncommitted.is_some_and(|s| s.added == 1))
    });
    let stat = row(&app).unwrap().diff.unwrap();
    assert_eq!((stat.files, stat.added, stat.deleted), (1, 2, 0));
    let Ok(FetchBody::Changes { changes }) = app.fetch(FetchReq::Changes {
        worktree: nested.clone(),
        scope: chasm_protocol::ChangeScope::Branch {},
        turns_of: None,
        ignore_whitespace: false,
    }) else {
        panic!("no branch changes")
    };
    assert_eq!(changes.files.len(), 1);
    assert_eq!(changes.files[0].path, "worker");
}

#[test]
fn former_checkout_survives_restart_and_recreates_only_its_own_branch_and_path() {
    let mut fx = Fixture::new(30_000);
    let worktree = fx.worktree("feat-one");
    let branch = "feat/One";
    let session = {
        let mut app = App::new(&fx.live);
        let mut create = fx.create(branch, true);
        if let Action::CreateWorktree { prompt, .. } = &mut create {
            *prompt = None;
        }
        created(&app.act(create)).1.unwrap()
    };
    fx.live.kill9();
    git(&fx.root, &["worktree", "remove", "--force", &worktree.path]);
    fx.live.start();
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let former = |app: &App| {
        index_rows(app, index).into_iter().find_map(|r| match r {
            Row::Project(p) if p.id == fx.project => {
                p.former.into_iter().find(|f| f.path == worktree.path)
            }
            _ => None,
        })
    };
    app.wait("the former checkout", |app| former(app).is_some());
    let f = former(&app).unwrap();
    assert_eq!(f.sessions, [session]);
    assert_eq!(f.branch.as_deref(), Some(branch));
    assert!(!f.removed && !f.available && f.can_recreate);
    let recreate = |branch: &str| Action::RecreateWorktree {
        worktree: worktree.clone(),
        branch: branch.into(),
    };
    failure(app.act(recreate("main")));
    fs::create_dir(&worktree.path).unwrap();
    failure(app.act(recreate(branch)));
    // No explicit project reload.
    app.wait("unlisted folder", |app| {
        former(app).is_some_and(|f| f.available && !f.can_recreate)
    });
    fs::remove_dir(&worktree.path).unwrap();
    let (path, new) = created(&app.act(recreate(branch)));
    assert_eq!(path, worktree.path);
    assert!(new.is_none());
    assert_eq!(git(Path::new(&path), &["branch", "--show-current"]), branch);
    assert_eq!(fx.calls().len(), 2);
    app.wait("original session back", |app| {
        former(app).is_none()
            && app
                .summary(index, session)
                .is_some_and(|s| s.worktree.as_ref() == Some(&worktree))
    });
}

#[test]
fn a_failing_hook_keeps_the_worktree_for_retry_continue_and_dismiss() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = chasm_client::new_action_id();
    let failed = failure(app.act_as(id, fx.create("fail-a", true)));
    assert_eq!(failed.stage, WorktreeStage::Hook);
    assert_eq!(failed.exit_code, Some(3));
    assert!(failed.output.contains("hello from fail-a"), "{failed:?}");
    assert!(failed.output.contains("installing"), "{failed:?}");
    assert!(
        fx.path("fail-a").join("README").exists(),
        "the worktree stays"
    );
    assert_eq!(fx.sessions(), 1, "the session is made with the checkout");
    let row = op_row(&app, index, id).expect("the failed operation stays");
    assert_eq!(row.kind, WorktreeOpKind::Create);
    assert_eq!(row.step, 2);
    assert_eq!(row.steps.len(), 3, "{:?}", row.steps);
    assert!(
        matches!(row.state, WorktreeOpState::Failed { .. }),
        "{row:?}"
    );
    assert!(row.can_continue, "a hook may be skipped");
    let held = row.session.expect("the row names its session");
    assert_eq!(fx.queued(held), ["go"], "the first prompt waits");
    // The session waits on the user, by the run of its setup that failed.
    let stopped = |app: &mut App, what: &str, attempt: Option<ActionId>| {
        let cause = attempt.map(|attempt| format!("setup:{held}:{attempt}"));
        app.wait(what, |app| {
            let row = app.summary(index, held);
            let waits = row.and_then(|s| s.effective_attention).filter(|a| {
                matches!(
                    a.reason,
                    chasm_protocol::AttentionReason::SetupStopped { message: Some(_) }
                )
            });
            waits.map(|a| a.cause_id) == cause
        });
    };
    stopped(&mut app, "the failed setup to need the user", Some(id));
    // A prompt added meanwhile waits behind it.
    done(&app.act(Action::Send {
        session: held,
        text: "and then this".into(),
        attachments: Vec::new(),
        mode: chasm_protocol::SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    assert_eq!(
        app.act(Action::DismissWorktreeOp {
            op: id,
            attempt: id
        }),
        ActResult::Rejected {
            reason: Rejection::Unsupported {}
        },
        "a held session isn't released by forgetting its setup"
    );
    assert_eq!(
        app.act(Action::Archive {
            session: held,
            force: false
        }),
        ActResult::Rejected {
            reason: Rejection::WorktreeBusy {}
        },
        "nor by archiving it"
    );
    // Retry runs the failed hook alone; it fails again, then passes.
    let first_retry = chasm_client::new_action_id();
    let again = failure(app.act_as(
        first_retry,
        Action::RetryWorktreeOp {
            op: id,
            attempt: id,
        },
    ));
    assert_eq!(again.stage, WorktreeStage::Hook);
    assert_eq!(fx.run_of(held), None, "no run starts while setup failed");
    assert_eq!(fx.queued(held), ["go", "and then this"]);
    assert_eq!(op_row(&app, index, id).unwrap().attempt, first_retry);
    stopped(
        &mut app,
        "the failed retry to need the user",
        Some(first_retry),
    );
    // What was sent seeing the first failure doesn't act on the retry's.
    let hooks = fx.calls().len();
    let mut other = App::with_kind(&fx.live, ClientKind::Ctl);
    for stale in [
        Action::RetryWorktreeOp {
            op: id,
            attempt: id,
        },
        Action::ContinueWorktreeOp {
            op: id,
            attempt: id,
        },
        Action::DismissWorktreeOp {
            op: id,
            attempt: id,
        },
        Action::StopWorktreeOp {
            op: id,
            attempt: id,
        },
    ] {
        assert_eq!(
            other.act(stale.clone()),
            ActResult::Rejected {
                reason: Rejection::AlreadyResolved {}
            },
            "{stale:?}"
        );
    }
    assert_eq!(fx.calls().len(), hooks, "nothing ran");
    assert_eq!(op_row(&app, index, id).unwrap().attempt, first_retry);
    assert_eq!(fx.run_of(held), None);
    fs::write(fx.root.join("ok"), "").unwrap();
    let retried = app.act(Action::RetryWorktreeOp {
        op: id,
        attempt: first_retry,
    });
    let (path, session) = created(&retried);
    assert_eq!(Path::new(&path), fx.path("fail-a"));
    assert_eq!(session, Some(held), "the same session, made once");
    assert_eq!(fx.sessions(), 1);
    assert_eq!(op_row(&app, index, id), None);
    stopped(&mut app, "the setup to wait on the user no more", None);
    wait_until("the held prompt to start the agent", || {
        fx.run_of(held).is_some()
    });
    let hellos = fx
        .calls()
        .iter()
        .filter(|c| c[0].starts_with("echo"))
        .count();
    assert_eq!(hellos, 1, "the first hook ran once");
    // The original action's receipt is still its failure.
    assert_eq!(failure(app.act_as(id, fx.create("fail-a", true))), failed);
    fs::remove_file(fx.root.join("ok")).unwrap();

    // Continue skips the failed hook, and lets the prompt go.
    let id = chasm_client::new_action_id();
    failure(app.act_as(id, fx.create("fail-b", true)));
    let held = op_row(&app, index, id).unwrap().session.unwrap();
    assert_eq!(fx.run_of(held), None);
    let continued = app.act(Action::ContinueWorktreeOp {
        op: id,
        attempt: id,
    });
    assert_eq!(
        created(&continued),
        (fx.path("fail-b").to_string_lossy().into(), Some(held))
    );
    wait_until("the prompt to start the agent", || {
        fx.run_of(held).is_some()
    });

    // Dismiss forgets it and keeps the worktree.
    let id = chasm_client::new_action_id();
    failure(app.act_as(id, fx.create("fail-c", false)));
    done(&app.act(Action::DismissWorktreeOp {
        op: id,
        attempt: id,
    }));
    assert_eq!(op_row(&app, index, id), None);
    assert!(fx.path("fail-c").exists());
    assert_eq!(
        app.act(Action::RetryWorktreeOp {
            op: id,
            attempt: id
        }),
        ActResult::Rejected {
            reason: Rejection::NotFound {}
        }
    );
}

#[test]
fn removing_a_worktree_ends_its_stopped_setup_and_sends_nothing() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = chasm_client::new_action_id();
    failure(app.act_as(id, fx.create("fail-a", true)));
    let held = op_row(&app, index, id).unwrap().session.unwrap();
    assert_eq!(fx.queued(held), ["go"]);
    let shown = inspect(&mut app, fx.worktree("fail-a"));
    removed(&app.act(Action::RemoveWorktree {
        worktree: fx.worktree("fail-a"),
        token: shown.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }));
    assert!(!fx.path("fail-a").exists(), "the worktree is gone");
    assert_eq!(op_row(&app, index, id), None, "and its setup with it");
    assert_eq!(fx.queued(held), [] as [&str; 0], "the prompt is not sent");
    assert_eq!(fx.run_of(held), None, "no run started in it");
    let stashed: Vec<String> = {
        let db = fx.live.env.db();
        let mut stmt = db
            .prepare("SELECT text FROM draft_stash WHERE session_id = ?1")
            .unwrap();
        stmt.query_map([held.to_string()], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(stashed, ["go"], "it is kept as a stashed draft");
    app.wait("the session to wait on the setup no more", |app| {
        app.summary(index, held)
            .is_none_or(|s| s.effective_attention.is_none())
    });
}

#[test]
fn a_repeated_action_id_joins_the_running_operation() {
    let fx = Fixture::new(30_000);
    let action = fx.create("gate-a", true);
    let id = chasm_client::new_action_id();
    let mut first = App::new(&fx.live);
    let index = first.subscribe(Topic::Index {});
    first.client.act_with_id(id, action.clone());
    wait_until("the hook to start", || fx.dir.join("hook.pid").exists());

    // The connection's later actions don't wait for it.
    let ui = first.act(Action::SetUiState {
        ui_state: "{}".into(),
        profile: None,
    });
    done(&ui);

    let mut second = App::with_kind(&fx.live, ClientKind::Ctl);
    second.client.act_with_id(id, action.clone());
    let mut third = App::with_kind(&fx.live, ClientKind::Ctl);
    assert_eq!(
        third.act_as(id, fx.create("gate-b", true)),
        ActResult::Rejected {
            reason: Rejection::PayloadMismatch {}
        }
    );
    assert_eq!(
        third.act_as(
            id,
            Action::SetUiState {
                ui_state: "{}".into(),
                profile: None,
            }
        ),
        ActResult::Rejected {
            reason: Rejection::PayloadMismatch {}
        }
    );
    assert_eq!(
        third.act(Action::RetryWorktreeOp {
            op: id,
            attempt: id
        }),
        ActResult::Rejected {
            reason: Rejection::WorktreeBusy {}
        }
    );

    fs::write(fx.dir.join("release"), "").unwrap();
    let result = first.ack(id);
    assert_eq!(second.ack(id), result);
    let (path, session) = created(&result);
    let session = session.expect("a session was asked for");
    assert!(indexed(&first, index, &path), "the worktree is indexed");
    let summary = first
        .summary(index, session)
        .expect("the session is indexed");
    assert_eq!(summary.project, Some(fx.project.clone()));
    assert_eq!(
        summary.worktree,
        Some(WorktreeRef {
            project: fx.project.clone(),
            path,
        })
    );
    assert_eq!(op_row(&first, index, id), None, "a finished operation goes");
    // Its first prompt makes its harness the project's last, as a send's
    // would.
    let last: Option<String> = fx
        .live
        .env
        .db()
        .query_row(
            "SELECT last_harness FROM projects WHERE project_id = ?1",
            [&fx.project.0],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(last.as_deref(), Some("claude"));
    assert_eq!(third.act_as(id, action), result);
    assert_eq!(fx.calls().len(), 2);
}

/// Waits for a hook to write its pid to `path`. The shell creates the file
/// before it writes the pid, so the file can exist and still be empty.
pub(crate) fn wait_for_pid(what: &str, path: &Path) -> i32 {
    let mut pid = None;
    wait_until(what, || {
        pid = fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        pid.is_some()
    });
    pid.unwrap()
}

/// Whether `pid` names a live process.
pub(crate) fn alive(pid: i32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .unwrap()
        .success()
}

#[test]
fn a_restart_mid_hook_stops_the_hook_and_interrupts_the_operation() {
    let mut fx = Fixture::new(30_000);
    let action = fx.create("gate-r", true);
    // Made an hour ago: by the restart, past the receipts retention kept.
    let made = chasm_client::new_action_id().0.timestamp_ms() - 3_600_000;
    let id = ActionId(ulid::Ulid::from_parts(made, 1));
    let pid = {
        let app = App::new(&fx.live);
        app.client.act_with_id(id, action.clone());
        wait_for_pid("the hook to start", &fx.dir.join("hook.pid"))
    };
    assert!(alive(pid));
    fx.live.kill9();
    fx.live
        .env
        .db()
        .execute(
            "UPDATE daemon SET receipts_pruned_before = ?1",
            [made as i64 + 1],
        )
        .unwrap();
    fx.live.start();

    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let interrupted = failure(app.act_as(id, action.clone()));
    assert_eq!(interrupted.stage, WorktreeStage::Interrupted);
    assert!(interrupted.message.contains("step 3"), "{interrupted:?}");
    wait_until("the orphaned hook to stop", || !alive(pid));
    app.wait("the interrupted row", |app| {
        op_row(app, index, id).is_some_and(|r| r.state == WorktreeOpState::Interrupted {})
    });
    assert_eq!(fx.sessions(), 1, "made before the hook");
    let held = op_row(&app, index, id).unwrap().session.unwrap();
    // The restart's sweep of queued prompts leaves the held one.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fx.run_of(held), None);
    assert_eq!(fx.queued(held), ["go"]);

    // Retry runs the interrupted hook again and lets the prompt go.
    fs::write(fx.dir.join("release"), "").unwrap();
    let retried = app.act(Action::RetryWorktreeOp {
        op: id,
        attempt: id,
    });
    assert_eq!(created(&retried).1, Some(held));
    assert_eq!(fx.sessions(), 1);
    wait_until("the prompt to start the agent", || {
        fx.run_of(held).is_some()
    });
    assert_eq!(failure(app.act_as(id, action)), interrupted);
}

/// A setup whose first hook leaves a process running, `left`, and whose
/// second waits for `release`, as `gate-` does.
const LEAVING_HOOKS: &str = r#"post_create:
  - |
    FAKE_CLAUDE_DIR="$CHASM_PROJECT_ROOT/../fake" "$FAKE" </dev/null >/dev/null 2>&1 &
  - |
    echo $$ > "$CHASM_PROJECT_ROOT/../hook.pid"
    while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -e "$CHASM_PROJECT_ROOT/../release" ]; do sleep 0.05; done
"#;

#[test]
fn a_restart_stops_what_an_exited_hook_left_running() {
    let hooks = LEAVING_HOOKS.replace("$FAKE", chasm_fake::claude::fake_claude().to_str().unwrap());
    let mut fx = Fixture::with_hooks(30_000, &hooks, "", &[]);
    let fake = fx.dir.join("fake");
    fs::create_dir(&fake).unwrap();
    fs::write(fake.join("script-0"), "### hang\n").unwrap();
    let action = fx.create("leave", false);
    let id = chasm_client::new_action_id();
    {
        let app = App::new(&fx.live);
        app.client.act_with_id(id, action.clone());
        wait_for_pid("the second hook to start", &fx.dir.join("hook.pid"));
    }
    let record = fake.join("record-0");
    let mut left = None;
    wait_until("the first hook's process to start", || {
        left = fs::read_to_string(&record)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|r| r["pid"].as_i64());
        left.is_some()
    });
    let left = left.unwrap() as i32;
    fx.live.kill9();
    // Its hook has exited: only the run's token in its environment names
    // it as the operation's.
    assert!(alive(left));
    fx.live.start();

    let mut app = App::new(&fx.live);
    let interrupted = failure(app.act_as(id, action));
    assert_eq!(interrupted.stage, WorktreeStage::Interrupted);
    wait_until("the left process to stop", || !alive(left));
}

/// The snapshots "Recently removed" lists.
fn removed_list(app: &mut App, fx: &Fixture) -> Vec<String> {
    match app.fetch(FetchReq::RemovedWorktrees {
        project: fx.project.clone(),
        landed: false,
    }) {
        Ok(FetchBody::RemovedWorktrees { snapshots, .. }) => {
            snapshots.into_iter().map(|s| s.snapshot).collect()
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_restart_mid_removal_forgets_it_so_it_is_inspected_again() {
    let mut fx = Fixture::new(30_000);
    let worktree = fx.worktree("hold-r");
    let id = chasm_client::new_action_id();
    let (action, pid) = {
        let mut app = App::new(&fx.live);
        created(&app.act(fx.create("hold-r", false)));
        let shown = inspect(&mut app, worktree.clone());
        let action = Action::RemoveWorktree {
            worktree: worktree.clone(),
            token: shown.token.unwrap(),
            delete_branch: false,
            policy: RemovalPolicy::Manual {},
        };
        app.client.act_with_id(id, action.clone());
        let pid = wait_for_pid("the pre_remove hook to start", &fx.dir.join("remove.pid"));
        // The step names the hook by its first line, the row has all of it.
        let index = app.subscribe(Topic::Index {});
        app.wait("the hook's whole command", |app| {
            let hook = op_row(app, index, id).and_then(|row| row.hook);
            hook.is_some_and(|h| h.starts_with("case ") && h.trim_end().ends_with("esac"))
        });
        // Its snapshot is taken, but the worktree isn't removed yet.
        assert_eq!(fx.snapshot_refs().len(), 1);
        assert!(removed_list(&mut app, &fx).is_empty());
        (action, pid)
    };
    fx.live.kill9();
    fx.live.start();

    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let wt = fx.path("hold-r");
    app.wait("the worktree indexed", |app| {
        indexed(app, index, &wt.to_string_lossy())
    });
    let interrupted = failure(app.act_as(id, action));
    assert_eq!(interrupted.stage, WorktreeStage::Interrupted);
    wait_until("the orphaned hook to stop", || !alive(pid));
    assert_eq!(op_row(&app, index, id), None, "nothing to retry");
    assert!(wt.exists());
    // The worktree is as its snapshot holds it, so the snapshot is gone.
    assert!(fx.snapshot_refs().is_empty());
    assert!(removed_list(&mut app, &fx).is_empty());

    // Removing it again starts from a new inspection.
    fs::write(fx.dir.join("release"), "").unwrap();
    let shown = inspect(&mut app, worktree.clone());
    let removed = app.act(Action::RemoveWorktree {
        worktree,
        token: shown.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    });
    assert!(
        matches!(
            removed,
            ActResult::Done {
                created: Some(Created::Removed { .. }),
                ..
            }
        ),
        "{removed:?}"
    );
    assert!(!wt.exists());
}

#[test]
fn removal_checks_the_inspection_snapshots_and_restores() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    created(&app.act(fx.create("topic", false)));
    let wt = fx.path("topic");
    git(&wt, &["commit", "-q", "--allow-empty", "-m", "unpushed"]);
    fs::write(wt.join("README"), "edited\n").unwrap();
    fs::write(wt.join("notes.md"), "draft\n").unwrap();

    let shown = inspect(&mut app, fx.worktree("topic"));
    assert_eq!(shown.changed, ["README"]);
    assert_eq!(shown.untracked, ["notes.md"]);
    assert_eq!(
        shown.unpushed_count, 1,
        "main keeps the first commit, which no remote has either"
    );
    assert_eq!(shown.branch.as_deref(), Some("topic"));

    // A file written after the inspection stops the removal.
    fs::write(wt.join("late.txt"), "late\n").unwrap();
    let remove = |token: String| Action::RemoveWorktree {
        worktree: fx.worktree("topic"),
        token,
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
    };
    // The stale removal answers with a new inspection to confirm instead.
    let shown = match app.act(remove(shown.token.clone().unwrap())) {
        ActResult::Rejected {
            reason:
                Rejection::WorktreeChanged {
                    changes,
                    inspection: Some(inspection),
                    snapshot,
                },
        } => {
            assert_eq!(changes, ["files changed"]);
            assert_eq!(snapshot, None);
            assert_eq!(inspection.untracked, ["late.txt", "notes.md"]);
            *inspection
        }
        other => panic!("{other:?}"),
    };
    assert!(wt.join("late.txt").exists());

    let id = chasm_client::new_action_id();
    let removed = app.act_as(id, remove(shown.token.unwrap()));
    let ActResult::Done {
        created:
            Some(Created::Removed {
                snapshot,
                branch,
                config_error: None,
            }),
        ..
    } = removed
    else {
        panic!("{removed:?}");
    };
    assert!(
        snapshot.starts_with("refs/chasm/removed/topic-"),
        "{snapshot}"
    );
    assert_eq!(
        branch,
        RemovedBranch::Deleted {
            name: "topic".into()
        }
    );
    assert!(!wt.exists());
    assert!(!indexed(&app, index, &wt.to_string_lossy()));
    assert_eq!(op_row(&app, index, id), None);
    assert!(
        fx.calls()
            .iter()
            .any(|c| c[0] == "echo \"removing $CHASM_HANDLE\""),
        "{:?}",
        fx.calls()
    );

    let listed = match app.fetch(FetchReq::RemovedWorktrees {
        project: fx.project.clone(),
        landed: false,
    }) {
        Ok(FetchBody::RemovedWorktrees { snapshots, .. }) => snapshots,
        other => panic!("{other:?}"),
    };
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].snapshot, snapshot);
    assert_eq!(listed[0].branch.as_deref(), Some("topic"));
    assert!(!listed[0].landed, "not asked");

    // Asked, chasmd tells it from one that held nothing of its own.
    created(&app.act(fx.create("plain", false)));
    let shown = inspect(&mut app, fx.worktree("plain"));
    app.act(Action::RemoveWorktree {
        worktree: fx.worktree("plain"),
        token: shown.token.unwrap(),
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
    });
    match app.fetch(FetchReq::RemovedWorktrees {
        project: fx.project.clone(),
        landed: true,
    }) {
        Ok(FetchBody::RemovedWorktrees { snapshots, base }) => {
            let told: Vec<_> = (snapshots.iter())
                .map(|s| (s.branch.as_deref().unwrap(), s.landed))
                .collect();
            assert_eq!(told, [("plain", true), ("topic", false)]);
            assert_eq!(base.as_deref(), Some("main"));
        }
        other => panic!("{other:?}"),
    }

    let restored = app.act(Action::RestoreWorktree {
        project: fx.project.clone(),
        snapshot: snapshot.trim_start_matches("refs/chasm/removed/").into(),
    });
    let (path, _) = created(&restored);
    let back = Path::new(&path);
    assert_eq!(back, wt, "the branch name was free again");
    assert_eq!(fs::read_to_string(back.join("README")).unwrap(), "edited\n");
    assert_eq!(fs::read_to_string(back.join("late.txt")).unwrap(), "late\n");
    assert_eq!(git(back, &["log", "-1", "--format=%s"]), "unpushed");
}

/// The inspection leaves out the ignored paths the config calls
/// disposable, and one that appears after it still stops the removal.
#[test]
fn disposable_ignored_files_are_left_out_and_later_ones_still_noticed() {
    let fx = Fixture::new(30_000);
    fx.live
        .env
        .write_config("worktree: { cleanup: { disposable: [.check-logs] } }\n");
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("topic", false)));
    fs::write(
        fx.root.join(".git/info/exclude"),
        ".check-logs/\n.env\ndata/\n",
    )
    .unwrap();
    let wt = fx.path("topic");
    for dir in [".check-logs", "sub/.check-logs"] {
        fs::create_dir_all(wt.join(dir)).unwrap();
        fs::write(wt.join(dir).join("out"), "x\n").unwrap();
    }
    fs::write(wt.join(".env"), "KEY=1\n").unwrap();
    // chasmd applies the saved file when its watch tells of it.
    let by = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let shown = loop {
        let shown = inspect(&mut app, fx.worktree("topic"));
        if shown.ignored == [".env"] {
            break shown;
        }
        assert!(std::time::Instant::now() < by, "{:?}", shown.ignored);
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(shown.impact(true).needs_confirmation());

    let remove = |token: String| Action::RemoveWorktree {
        worktree: fx.worktree("topic"),
        token,
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
    };
    fs::create_dir(wt.join("data")).unwrap();
    fs::write(wt.join("data/app.db"), "mine\n").unwrap();
    // Only what appeared: the token has the disposable ones it was shown.
    let (changes, now) = changed(app.act(remove(shown.token.unwrap())));
    assert_eq!(changes, ["ignored data/ appeared"]);
    assert_eq!(now.ignored, [".env", "data/"]);
    assert!(wt.join("data/app.db").exists());
    removed(&app.act(remove(now.token.unwrap())));
    assert!(!wt.exists());
}

#[test]
fn a_removed_worktree_whose_branch_is_gone_restores_where_its_sessions_go_on() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let worktree = fx.worktree("topic");
    let mut create = fx.create("topic", true);
    if let Action::CreateWorktree { prompt, .. } = &mut create {
        *prompt = None;
    }
    let session = created(&app.act(create)).1.unwrap();
    let wt = fx.path("topic");
    fs::write(wt.join("notes.md"), "draft\n").unwrap();
    let shown = inspect(&mut app, worktree.clone());
    let removed = app.act(Action::RemoveWorktree {
        worktree: worktree.clone(),
        token: shown.token.unwrap(),
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
    });
    let ActResult::Done {
        created: Some(Created::Removed { snapshot, .. }),
        ..
    } = removed
    else {
        panic!("{removed:?}");
    };
    // The removal archived it; brought back, its checkout is a former one.
    assert!(matches!(
        app.act(Action::Restore { session }),
        ActResult::Done { .. }
    ));
    let former = |app: &App| {
        index_rows(app, index).into_iter().find_map(|r| match r {
            Row::Project(p) if p.id == fx.project => {
                p.former.into_iter().find(|f| f.path == worktree.path)
            }
            _ => None,
        })
    };
    app.wait("a former checkout to restore", |app| {
        former(app).is_some_and(|f| f.snapshot.is_some())
    });
    let f = former(&app).unwrap();
    assert!(!f.available && !f.can_recreate, "{f:?}");
    assert_eq!(f.snapshot.as_deref(), Some(snapshot.as_str()));

    // A follow-up queued for it waits for a checkout that isn't there.
    let send = app.act(Action::Send {
        attachments: Vec::new(),
        session,
        text: "and then this".into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    });
    assert!(matches!(send, ActResult::Done { .. }), "{send:?}");
    let id = session.to_string();
    let count = |table: &str, filter: &str| -> i64 {
        fx.live
            .env
            .db()
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE session_id = ?1 {filter}"),
                [&id],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(count("prompts", "AND status = 'queued'"), 1);

    // Archived, its prompt waits as a stashed draft and its former
    // checkout has no session left to show.
    let archived = app.act(Action::Archive {
        session,
        force: false,
    });
    assert!(matches!(archived, ActResult::Done { .. }), "{archived:?}");
    assert_eq!(count("prompts", "AND status = 'queued'"), 0);
    assert_eq!(count("draft_stash", "AND text = 'and then this'"), 1);
    app.wait("no former checkout", |app| former(app).is_none());

    // Restored, the prompt is in its stash.
    assert!(matches!(
        app.act(Action::Restore { session }),
        ActResult::Done { .. }
    ));
    assert_eq!(count("draft_stash", "AND text = 'and then this'"), 1);
    app.wait("its former checkout again", |app| {
        former(app).is_some_and(|f| f.snapshot.is_some())
    });

    // Another worktree on the branch would make the restore go elsewhere.
    git(&fx.root, &["branch", "topic"]);
    app.wait("no restore while the branch is taken", |app| {
        former(app).is_some_and(|f| f.can_recreate && f.snapshot.is_none())
    });
    git(&fx.root, &["branch", "-D", "topic"]);
    app.wait("restorable again", |app| {
        former(app).is_some_and(|f| f.snapshot.is_some())
    });

    let (path, _) = created(&app.act(Action::RestoreWorktree {
        project: fx.project.clone(),
        snapshot,
    }));
    assert_eq!(Path::new(&path), wt);
    assert_eq!(fs::read_to_string(wt.join("notes.md")).unwrap(), "draft\n");
    app.wait("the session back in its worktree", |app| {
        former(app).is_none()
            && app
                .summary(index, session)
                .is_some_and(|s| s.worktree.as_ref() == Some(&worktree))
    });
}

fn create_unnamed(fx: &Fixture, prompt: Option<&str>) -> Action {
    Action::CreateWorktree {
        start: None,
        project: fx.project.clone(),
        name: String::new(),
        base: None,
        pr: None,
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
        agent: true,
        harness: chasm_model::Harness::Claude,
        from: None,
        model: None,
        effort: None,
        issue: None,
        issue_title: None,
        mode: None,
        last_picked: false,
    }
}

#[test]
fn an_unnamed_worktree_for_an_issue_is_named_after_it() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let mut create = create_unnamed(&fx, Some("Fix https://github.com/acme/app/issues/203"));
    if let Action::CreateWorktree {
        issue, issue_title, ..
    } = &mut create
    {
        *issue = Some(203);
        *issue_title = Some("Crash: ../panes don't resize".into());
    }
    let (path, _) = created(&app.act(create));
    let branch = git(Path::new(&path), &["branch", "--show-current"]);
    assert_eq!(Path::new(&path), fx.path(&branch));
    assert_eq!(branch, "issue-203-crash-panes-don-t-resize");
    assert!(!fx.dir.join("named").exists(), "a model was asked");
}

#[test]
fn a_stop_while_naming_starts_nothing() {
    let fx = Fixture::new(30_000);
    fs::write(fx.dir.join("name-gate"), "").unwrap();
    let mut app = App::new(&fx.live);
    let id = chasm_client::new_action_id();
    app.client
        .act_with_id(id, create_unnamed(&fx, Some("Fix the login page")));
    wait_until("naming to start", || {
        fx.named().contains("Fix the login page")
    });
    let mut ctl = App::with_kind(&fx.live, ClientKind::Ctl);
    done(&ctl.act(Action::StopWorktreeOp {
        op: id,
        attempt: id,
    }));
    assert_eq!(failure(app.ack(id)).stage, WorktreeStage::Stopped);
    assert_eq!(git(&fx.root, &["branch", "--list"]), "* main");
    fs::remove_file(fx.dir.join("name-gate")).unwrap();
}

#[test]
fn an_unnamed_worktree_is_named_from_its_prompt_before_the_agent_starts() {
    let fx = Fixture::with_naming_wait(30_000, "200");
    fs::write(fx.dir.join("name-gate"), "").unwrap();
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = chasm_client::new_action_id();
    app.client
        .act_with_id(id, create_unnamed(&fx, Some("Fix the login page")));
    // Setup is done but naming isn't: the agent waits on the temporary
    // branch.
    app.wait("the naming step", |app| {
        op_row(app, index, id).is_some_and(|r| {
            r.steps.get(r.step as usize).map(String::as_str) == Some("Name the branch")
        })
    });
    let row = op_row(&app, index, id).unwrap();
    // The generator was slower than the wait: the branch is temporary.
    let temporary = row.branch.clone().unwrap();
    assert!(
        chasm_worktree::create::is_temporary(&temporary),
        "{temporary}"
    );
    let session = row.session.expect("the session exists during setup");
    assert_eq!(fx.run_of(session), None);
    let wt = Path::new(&row.path).to_path_buf();
    assert!(wt.ends_with(&temporary));
    assert_eq!(git(&wt, &["branch", "--show-current"]), temporary);

    // Stop while naming ends setup there and keeps the prompt waiting.
    let mut ctl = App::with_kind(&fx.live, ClientKind::Ctl);
    done(&ctl.act(Action::StopWorktreeOp {
        op: id,
        attempt: id,
    }));
    assert_eq!(failure(app.ack(id)).stage, WorktreeStage::Stopped);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fx.run_of(session), None);
    assert_eq!(git(&wt, &["branch", "--show-current"]), temporary);

    fs::remove_file(fx.dir.join("name-gate")).unwrap();
    let (path, made) = created(&app.act(Action::RetryWorktreeOp {
        op: id,
        attempt: id,
    }));
    assert_eq!(made, Some(session));
    assert_eq!(Path::new(&path), wt, "the directory keeps its name");
    assert_eq!(git(&wt, &["branch", "--show-current"]), "fix-login-page");
    assert!(fx.named().contains("Fix the login page"), "{}", fx.named());
    wait_until("the agent to start", || fx.run_of(session).is_some());

    // A typed name isn't asked about.
    let before = fx.named();
    created(&app.act(fx.create("typed", true)));
    assert_eq!(fx.named(), before);
    assert_eq!(
        git(&fx.path("typed"), &["branch", "--show-current"]),
        "typed"
    );
}

#[test]
fn naming_falls_back_to_the_prompt_and_needs_one() {
    let fx = Fixture::new(30_000);
    fs::write(fx.dir.join("name"), "").unwrap();
    let mut app = App::new(&fx.live);
    let (path, _) = created(&app.act(create_unnamed(&fx, Some("Add dark mode, please"))));
    // The generator failed: the directory keeps the temporary name.
    let dir = Path::new(&path).file_name().unwrap().to_str().unwrap();
    assert!(chasm_worktree::create::is_temporary(dir), "{dir}");
    assert_eq!(
        git(Path::new(&path), &["branch", "--show-current"]),
        "add-dark-mode-please"
    );
    let refused = failure(app.act(create_unnamed(&fx, None)));
    assert_eq!(refused.stage, WorktreeStage::Plan);
}

/// The first prompt of an unnamed create brings its attachments to the
/// agent, each with its file's path, which the transcript leaves out; the
/// branch is named from its text alone, or keeps its temporary
/// name with only attachments.
#[test]
fn an_unnamed_worktree_with_attachments_is_named_from_the_text_and_sends_them() {
    let png = b"\x89PNG\r\n\x1a\n-not-really";
    // The image's path is known once chasmd's home is: filled in below.
    let content = serde_json::json!([
        {"type": "text", "text": "@IMAGE@"},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png",
            "data": "iVBORw0KGgotbm90LXJlYWxseQ=="}},
        {"type": "text", "text": "Fix the login page"},
    ]);
    let line = |extra: serde_json::Value| {
        let mut v = serde_json::json!({
            "type": "user",
            "session_id": "",
            "parent_tool_use_id": null,
            "uuid": "00000000-0000-4000-8000-000000000001",
            "message": {"role": "user", "content": content},
        });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v.to_string()
    };
    // Goes on only if the first write carries the image and the text.
    let script = [
        format!(">>> {}", line(serde_json::json!({}))),
        SYSTEM.to_owned(),
        line(serde_json::json!({
            "session_id": "3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915",
            "isReplay": true,
        })),
        "### hang".to_owned(),
    ]
    .join("\n")
        + "\n";
    let fx = Fixture::with_scripts(30_000, &[&script]);
    let paths = &fx.live.env.paths;
    let blob = chasm_core::attachments::store(paths, png).unwrap();
    let source = format!(
        "[Image: source: {}]",
        chasm_core::attachments::path(paths, &blob).display()
    );
    fs::write(
        fx.live.fake.path().join("script-0"),
        script.replace("@IMAGE@", &source),
    )
    .unwrap();
    let image = chasm_model::Attachment::Image {
        blob: blob.parse().unwrap(),
        media_type: "image/png".into(),
        width: 1,
        height: 1,
        bytes: png.len() as u64,
        name: None,
        layout: None,
        callouts: None,
    };
    let with = |prompt: Option<&str>| {
        let mut action = create_unnamed(&fx, prompt);
        if let Action::CreateWorktree { attachments, .. } = &mut action {
            *attachments = vec![image.clone()];
        }
        action
    };
    let mut app = App::new(&fx.live);
    let (path, session) = created(&app.act(with(Some("Fix the login page"))));
    let session = session.expect("an agent");
    assert_eq!(
        git(Path::new(&path), &["branch", "--show-current"]),
        "fix-login-page"
    );
    assert!(fx.named().contains("Fix the login page"), "{}", fx.named());
    let id = session.to_string();
    wait_until("the prompt with its image", || {
        fx.live.timeline(&id).into_iter().any(|(_, item)| {
            matches!(&item.body, chasm_model::ItemBody::UserMessage { text, attachments, .. }
                if text == "Fix the login page" && attachments == std::slice::from_ref(&image))
        })
    });

    // Only attachments: no name to ask for, so the temporary one stays.
    let (path, session) = created(&app.act(with(None)));
    assert!(session.is_some());
    let branch = git(Path::new(&path), &["branch", "--show-current"]);
    assert!(branch.starts_with("wt-"), "{branch}");
    assert_eq!(
        fx.named().matches("<task>").count(),
        1,
        "with no text nothing is asked"
    );
}

/// Stands in for `origin`'s end of a fetch: logs each call, waits for
/// `answer` beside it, then fails while `refuse` is there.
const UPLOAD_PACK: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
echo asked >> "$dir/asked"
while [ -d "$dir" ] && [ ! -e "$dir/answer" ]; do sleep 0.02; done
[ -e "$dir/refuse" ] && { echo "fatal: no route" >&2; exit 1; }
exec git upload-pack "$@"
"#;

impl Fixture {
    /// With an `origin` that answers a fetch once told to, and has a
    /// branch `name` this repository never fetched. Its `asked` counts
    /// from here.
    pub(crate) fn with_origin(extra: &str, name: &str) -> Self {
        let fx = Self::with_config(30_000, extra);
        let origin = fx.dir.join("origin.git");
        let pack = fx.dir.join("upload-pack");
        link_script(&pack, UPLOAD_PACK);
        git(&fx.dir, &["init", "-q", "--bare", "origin.git"]);
        let url = origin.to_str().unwrap();
        fx.push_unseen(name);
        git(&fx.root, &["remote", "add", "origin", url]);
        let pack = pack.to_str().unwrap();
        git(&fx.root, &["config", "remote.origin.uploadpack", pack]);
        fx
    }

    /// Gives `origin` a branch `name` without this repository noting it.
    fn push_unseen(&self, name: &str) {
        let head = format!("HEAD:refs/heads/{name}");
        git(&self.root, &["push", "-q", "../origin.git", &head]);
        // Git notes a push to a remote's own address.
        let noted = format!("refs/remotes/origin/{name}");
        git(&self.root, &["update-ref", "-d", &noted]);
    }

    pub(crate) fn touch(&self, name: &str) {
        fs::write(self.dir.join(name), "").unwrap();
    }

    /// Sends the create of `branch` and waits until its worktree, without
    /// its files yet, has what it opens with.
    fn open(&self, app: &mut App, index: TopicHandle, branch: &str, agent: bool) -> ActionId {
        let id = chasm_client::new_action_id();
        app.client.act_with_id(id, self.create(branch, agent));
        app.wait("the worktree to be there", |app| {
            op_row(app, index, id).is_some_and(|r| r.placed && r.session.is_some() == agent)
        });
        id
    }

    fn stop(&self, app: &mut App, op: ActionId) {
        done(&app.act(Action::StopWorktreeOp { op, attempt: op }));
    }

    fn worktrees(&self) -> usize {
        let listed = git(&self.root, &["worktree", "list", "--porcelain"]);
        listed.matches("worktree ").count()
    }
}

const PANES: &str = "panes:\n  - command: <agent>\n    focus: true\n  - command: sleep 97\n    \
                     split: horizontal\n  - split: vertical\n";

#[test]
fn a_branch_opens_at_once_and_its_panes_start_as_its_setup_allows() {
    use chasm_protocol::layout::{LayoutAction, LayoutTarget, PlaceResource, Placement};
    let fx = Fixture::with_origin(PANES, "gate-topic");
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let workspace = app.subscribe(Topic::Workspace {});
    let id = fx.open(&mut app, index, "origin/gate-topic", true);
    let op = op_row(&app, index, id).unwrap();
    assert_eq!(op.branch.as_deref(), Some("gate-topic"));
    let origin = SetupStage::Fetch {
        remote: "origin".into(),
    };
    assert_eq!(op.stage, Some(origin));
    let session = op.session.unwrap();
    let worktree = fx.worktree("gate-topic");
    app.wait("its tab, laid out", |app| {
        matches!(&app.store.get(workspace).map(|t| &t.view),
            Some(View::Workspace(w)) if w.layouts.get(&worktree)
                .is_some_and(|l| l.windows.iter().any(|w| w.root.leaves().len() == 3)))
    });
    app.wait("the terminals", |app| terminals(app, index).len() == 2);
    let of = |app: &App, command: bool| {
        let mut rows = terminals(app, index).into_iter();
        rows.find(|t| t.command.is_some() == command).unwrap()
    };
    let (command, shell) = (of(&app, true), of(&app, false));
    for t in [&command, &shell] {
        assert_eq!(t.lifecycle, TerminalLifecycle::Waiting {});
        let start = Action::StartTerminal { terminal: t.id };
        let busy = ActResult::Rejected {
            reason: Rejection::WorktreeBusy {},
        };
        assert_eq!(app.act(start), busy, "it has no files to run in");
    }
    assert_eq!(fx.queued(session), ["go"]);
    assert_eq!(fx.run_of(session), None);

    // With its files there the shell starts. The command waits on.
    fx.touch("answer");
    wait_for_pid("the hook to start", &fx.dir.join("hook.pid"));
    let running = TerminalLifecycle::Running {};
    app.wait("the shell", |app| of(app, false).lifecycle == running);
    // The shell can start before the hook's stage reaches the index.
    app.wait("the hook in the index", |app| {
        op_row(app, index, id).is_some_and(|op| op.stage == Some(SetupStage::Hook {}))
    });
    assert_eq!(of(&app, true).lifecycle, TerminalLifecycle::Waiting {});
    let op = op_row(&app, index, id).unwrap();
    assert!(!op.placed);
    assert_eq!(op.stage, Some(SetupStage::Hook {}));
    let path = fx.path("gate-topic");
    assert!(path.join("README").exists());
    assert_eq!(git(&path, &["branch", "--show-current"]), "gate-topic");
    assert_eq!(fx.run_of(session), None, "the prompt waits for the setup");
    let asked = fs::read_to_string(fx.dir.join("asked")).unwrap();
    assert_eq!(asked.lines().count(), 1, "one fetch, and nothing before it");

    // Started by hand, the command is on its own.
    let start = Action::StartTerminal {
        terminal: command.id,
    };
    done(&app.act(start.clone()));
    app.wait("the command", |app| of(app, true).lifecycle == running);
    let again = ActResult::Rejected {
        reason: Rejection::AlreadyResolved {},
    };
    assert_eq!(app.act(start), again);

    // A shell opens in it while the hook runs.
    let base_rev = match app.store.get(workspace).map(|t| &t.view) {
        Some(View::Workspace(w)) => w.layouts.get(&worktree).map(|l| l.rev),
        _ => None,
    };
    done(&app.act(Action::Layout(LayoutAction::Place {
        target: LayoutTarget { worktree, base_rev },
        resource: PlaceResource::Shell { cwd: None },
        at: Placement::NewTab {
            name: None,
            activate: true,
        },
    })));
    assert_eq!(
        op_row(&app, index, id).unwrap().state,
        WorktreeOpState::Running {}
    );

    fx.touch("release");
    app.wait("the setup to end", |app| op_row(app, index, id).is_none());
    wait_until("the prompt to start the agent", || {
        fx.run_of(session).is_some()
    });
}

#[test]
fn a_command_starts_by_itself_once_setup_ends_or_is_skipped() {
    let fx = Fixture::with_origin(PANES, "gate-skip");
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = fx.open(&mut app, index, "origin/gate-skip", true);
    let skip = Action::SkipWorktreeStep {
        op: id,
        attempt: id,
    };
    let fetching = ActResult::Rejected {
        reason: Rejection::Unsupported {},
    };
    assert_eq!(app.act(skip.clone()), fetching);
    fx.touch("answer");
    let hook = wait_for_pid("the hook to start", &fx.dir.join("hook.pid"));
    app.wait("the hook's step", |app| {
        op_row(app, index, id).is_some_and(|r| r.step + 1 == r.steps.len() as u32)
    });
    done(&app.act(skip));
    app.wait("the setup to end", |app| op_row(app, index, id).is_none());
    assert!(!alive(hook));
    let running = TerminalLifecycle::Running {};
    app.wait("both terminals", |app| {
        let rows = terminals(app, index);
        rows.len() == 2 && rows.iter().all(|t| t.lifecycle == running)
    });
}

#[test]
fn stopping_before_the_files_are_there_undoes_it_and_keeps_the_prompt() {
    let fx = Fixture::with_origin(PANES, "topic");
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = fx.open(&mut app, index, "origin/topic", true);
    let session = op_row(&app, index, id).unwrap().session.unwrap();
    fx.stop(&mut app, id);
    app.wait("the operation to go", |app| {
        op_row(app, index, id).is_none() && terminals(app, index).is_empty()
    });
    assert_eq!(fx.worktrees(), 1);
    assert!(!fx.path("topic").exists());
    assert_eq!(git(&fx.root, &["branch", "--list", "topic"]), "");
    assert_eq!(git(&fx.root, &["branch", "--list", "chasm-opening-*"]), "");
    // What was asked of its agent isn't lost.
    assert!(archived(&fx, session));
    assert_eq!(fx.run_of(session), None);
    let stashed: i64 = (fx.live.env.db())
        .query_row(
            "SELECT count(*) FROM draft_stash WHERE session_id = ?1",
            [session.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stashed, 1);

    // A shell alone leaves nothing.
    let sessions = fx.sessions();
    let id = fx.open(&mut app, index, "origin/topic", false);
    fx.stop(&mut app, id);
    app.wait("the operation to go", |app| {
        op_row(app, index, id).is_none()
    });
    assert_eq!((fx.worktrees(), fx.sessions()), (1, sessions));

    // The branch opens as if never tried.
    fx.touch("answer");
    created(&app.act(fx.create("origin/topic", false)));
}

#[test]
fn a_fetch_that_fails_is_tried_again_or_put_away() {
    let fx = Fixture::with_origin("", "topic");
    fx.touch("answer");
    fx.touch("refuse");
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = chasm_client::new_action_id();
    failure(app.act_as(id, fx.create("origin/topic", true)));
    let op = op_row(&app, index, id).expect("it waits for the user");
    assert!(matches!(op.state, WorktreeOpState::Failed { .. }));
    assert!(op.placed && !op.can_continue);
    let session = op.session.unwrap();
    assert_eq!(fx.queued(session), ["go"]);
    fs::remove_file(fx.dir.join("refuse")).unwrap();
    let retry = Action::RetryWorktreeOp {
        op: id,
        attempt: op.attempt,
    };
    assert_eq!(created(&app.act(retry)).1, Some(session));
    assert!(fx.path("topic").join("README").exists());

    fx.touch("refuse");
    fx.push_unseen("other");
    let id = chasm_client::new_action_id();
    failure(app.act_as(id, fx.create("origin/other", false)));
    let attempt = op_row(&app, index, id).unwrap().attempt;
    done(&app.act(Action::DismissWorktreeOp { op: id, attempt }));
    app.wait("the operation to go", |app| {
        op_row(app, index, id).is_none()
    });
    assert_eq!(fx.worktrees(), 2);
    assert!(!fx.path("other").exists());
}

#[test]
fn a_restart_mid_fetch_keeps_the_tab_and_what_waits_in_it() {
    let mut fx = Fixture::with_origin(PANES, "topic");
    let id = {
        let mut app = App::new(&fx.live);
        let index = app.subscribe(Topic::Index {});
        let id = fx.open(&mut app, index, "origin/topic", true);
        app.wait("the terminals", |app| terminals(app, index).len() == 2);
        id
    };
    fx.live.kill9();
    fx.live.start();
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    app.wait("the interrupted row", |app| {
        op_row(app, index, id).is_some_and(|r| r.state == WorktreeOpState::Interrupted {})
    });
    let op = op_row(&app, index, id).unwrap();
    assert!(op.placed);
    let waiting = TerminalLifecycle::Waiting {};
    let rows = terminals(&app, index);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|t| t.lifecycle == waiting), "{rows:?}");
    fx.touch("answer");
    let retry = Action::RetryWorktreeOp {
        op: id,
        attempt: op.attempt,
    };
    assert_eq!(created(&app.act(retry)).1, op.session);
    let running = TerminalLifecycle::Running {};
    app.wait("both terminals", |app| {
        let rows = terminals(app, index);
        rows.len() == 2 && rows.iter().all(|t| t.lifecycle == running)
    });
}

/// `origin`'s `main`, which the local one tracks, one commit ahead of it;
/// that commit.
fn main_behind(fx: &Fixture) -> String {
    git(&fx.root, &["config", "branch.main.remote", "origin"]);
    let merge = ["config", "branch.main.merge", "refs/heads/main"];
    git(&fx.root, &merge);
    let clone = ["clone", "-q", "-b", "main", "origin.git", "other"];
    git(&fx.dir, &clone);
    let other = fx.dir.join("other");
    fs::write(other.join("newer"), "newer\n").unwrap();
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-q", "-m", "newer"]);
    git(&other, &["push", "-q"]);
    git(&other, &["rev-parse", "HEAD"])
}

#[test]
fn a_new_branch_waits_for_its_base_with_its_prompt_written() {
    let fx = Fixture::with_origin("", "main");
    let tip = main_behind(&fx);
    let was = git(&fx.root, &["rev-parse", "main"]);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let id = fx.open(&mut app, index, "fresh", true);
    let op = op_row(&app, index, id).unwrap();
    let origin = SetupStage::Fetch {
        remote: "origin".into(),
    };
    assert_eq!(op.stage, Some(origin));
    let session = op.session.unwrap();
    assert_eq!(fx.queued(session), ["go"]);
    fx.touch("answer");
    wait_until("the prompt to start the agent", || {
        fx.run_of(session).is_some()
    });
    let path = fx.path("fresh");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), tip);
    assert!(path.join("newer").exists());
    assert_eq!(git(&fx.root, &["rev-parse", "main"]), was);
}

fn terminals(app: &App, index: TopicHandle) -> Vec<TerminalRow> {
    let rows = index_rows(app, index).into_iter();
    rows.filter_map(|r| match r {
        Row::Terminal(t) => Some(t),
        _ => None,
    })
    .collect()
}

const SYSTEM: &str = r#"{"type":"system","subtype":"init","cwd":"/tmp/project","session_id":"3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915","tools":["Bash"],"model":"claude-haiku-5-5","permissionMode":"default","uuid":"0e7d9a51-3b6f-4c22-8f14-6a0b9d2c7e31"}"#;
const USER: &str = r#"{"type":"user","session_id":"","parent_tool_use_id":null,"uuid":"00000000-0000-4000-8000-000000000001","message":{"role":"user","content":"one"}}"#;
const ECHO: &str = r#"{"type":"user","message":{"role":"user","content":"one"},"session_id":"3f6c2a8e-5b1d-4e7a-9c30-8d2f61b4a915","parent_tool_use_id":null,"uuid":"00000000-0000-4000-8000-000000000001","isReplay":true}"#;

/// An agent that takes the prompt "one", starts a `sleep` in its group
/// and works on it until killed.
pub(crate) fn mid_turn() -> String {
    [
        format!(">>> {USER}"),
        SYSTEM.to_owned(),
        ECHO.to_owned(),
        "### spawn-child".to_owned(),
        "### hang".to_owned(),
    ]
    .join("\n")
        + "\n"
}

fn removed(result: &ActResult) {
    assert!(
        matches!(
            result,
            ActResult::Done {
                created: Some(Created::Removed { .. }),
                ..
            }
        ),
        "{result:?}"
    );
}

fn changed(result: ActResult) -> (Vec<String>, chasm_protocol::WorktreeInspection) {
    match result {
        ActResult::Rejected {
            reason:
                Rejection::WorktreeChanged {
                    changes,
                    inspection: Some(inspection),
                    ..
                },
        } => (changes, *inspection),
        other => panic!("not a changed worktree: {other:?}"),
    }
}

pub(crate) fn archived(fx: &Fixture, session: SessionId) -> bool {
    fx.live
        .env
        .db()
        .query_row(
            "SELECT 1 FROM dispositions WHERE session_id = ?1 AND kind = 'archived'",
            [session.to_string()],
            |_| Ok(()),
        )
        .is_ok()
}

#[test]
fn removal_archives_its_agents_closes_its_terminals_and_fences_new_starts() {
    let script = mid_turn();
    let fx = Fixture::with_scripts(30_000, &[&script]);
    let mut app = App::new(&fx.live);
    let made = app.act(Action::CreateWorktree {
        start: None,
        project: fx.project.clone(),
        name: "hold-agent".into(),
        base: None,
        pr: None,
        prompt: Some("one".into()),
        attachments: Vec::new(),
        agent: true,
        harness: chasm_model::Harness::Claude,
        from: None,
        model: None,
        effort: None,
        issue: None,
        issue_title: None,
        mode: None,
        last_picked: false,
    });
    let (path, session) = created(&made);
    let session = session.expect("an agent");
    let wt = PathBuf::from(&path);
    let worktree = fx.worktree("hold-agent");
    fs::write(wt.join("README"), "dirty\n").unwrap();
    let mut shown = inspect(&mut app, worktree.clone());
    let deadline = Instant::now() + Duration::from_secs(20);
    while !matches!(
        shown.agents.first().map(|a| a.state),
        Some(WorktreeAgentState::Working {})
    ) {
        if Instant::now() >= deadline {
            let tail = fx.live.tail(&session.to_string());
            panic!("the agent never worked: {shown:?}\n{tail:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
        shown = inspect(&mut app, worktree.clone());
    }
    assert_eq!(shown.agents.len(), 1);
    assert_eq!(shown.agents[0].session, session);
    assert!(shown.terminals.is_empty());
    assert_eq!(shown.changed, ["README"]);

    let queue = |app: &mut App, text: &str| {
        let id = chasm_client::new_action_id();
        done(&app.act_as(
            id,
            Action::Send {
                session,
                text: text.into(),
                attachments: Vec::new(),
                mode: SendMode::Queue,
                consumes_draft_rev: None,
                from: None,
                no_report: false,
            },
        ));
        id
    };
    let two = queue(&mut app, "two");
    let shown = inspect(&mut app, worktree.clone());
    assert_eq!(shown.agents[0].queued, 1);
    // Another prompt in its place is no less new.
    done(&app.act(Action::RemoveQueued {
        session,
        prompt: two,
    }));
    queue(&mut app, "three");
    let (changes, asked) = changed(app.act(Action::RemoveWorktree {
        worktree: worktree.clone(),
        token: shown.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }));
    assert_eq!(changes, ["a prompt was queued for an agent"]);
    assert_eq!(asked.agents[0].queued, 1);
    assert!(!archived(&fx, session), "nothing was stopped");
    assert!(wt.exists());
    let shown = asked;

    // A terminal opened after the inspection asks again, before anything
    // is stopped.
    let terminal = match app.act(Action::CreateShell {
        worktree: worktree.clone(),
    }) {
        ActResult::Done {
            created: Some(Created::Terminal { terminal }),
            ..
        } => terminal,
        other => panic!("{other:?}"),
    };
    let remove = |token: String| Action::RemoveWorktree {
        worktree: worktree.clone(),
        token,
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    };
    let (changes, shown) = changed(app.act(remove(shown.token.unwrap())));
    assert_eq!(changes, ["a terminal opened in it"]);
    assert!(!archived(&fx, session), "nothing was stopped");
    assert_eq!(shown.terminals.len(), 1);
    assert_eq!(shown.terminals[0].terminal, terminal);

    let id = chasm_client::new_action_id();
    app.client.act_with_id(id, remove(shown.token.unwrap()));
    let hook = wait_for_pid(
        "the pre_remove hook to hold the removal",
        &fx.dir.join("remove.pid"),
    );
    assert!(archived(&fx, session), "archived before the hooks");
    let closed: Option<i64> = fx
        .live
        .env
        .db()
        .query_row(
            "SELECT closed_at FROM terminals WHERE terminal_id = ?1",
            [terminal.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(closed.is_some(), "the terminal is closed");
    // Only the hook, and what it forks to `sleep` with, work there now.
    let left: Vec<_> = chasm_worktree::procs::working_in(&wt)
        .0
        .into_iter()
        .filter(|p| {
            p.pid != hook
                && p.name != "sleep"
                && chasm_run::sample::proc(p.pid).is_some_and(|i| i.ppid != hook)
        })
        .collect();
    assert_eq!(left, [], "the agent and the shell are gone");
    let agent_sleep: i32 = fs::read_to_string(fx.live.fake.path().join("child-0"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!alive(agent_sleep), "the agent's sleep is gone");

    // Nothing new starts there while it is removed.
    let busy = |result: ActResult| {
        assert!(
            matches!(
                result,
                ActResult::Rejected {
                    reason: Rejection::WorktreeBusy {}
                }
            ),
            "{result:?}"
        )
    };
    busy(app.act(Action::NewSession {
        parent: None,
        cwd: path.clone(),
        harness: chasm_model::Harness::Claude,
        resume: None,
        fork: false,
        ask_approvals: false,
        model: None,
        effort: None,
        mode: None,
        last_picked: false,
    }));
    busy(app.act(Action::CreateShell {
        worktree: worktree.clone(),
    }));
    busy(app.act(Action::Send {
        session,
        text: "two".into(),
        attachments: Vec::new(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    busy(app.act(Action::Restore { session }));
    // Nor does an answer that would wake its agent.
    let request = chasm_model::RequestId {
        run: chasm_model::RunSeq(1),
        provider: "p".into(),
    };
    busy(app.act(Action::Approve {
        session,
        request: request.clone(),
        mode: None,
        from: None,
        chat: None,
    }));
    busy(app.act(Action::ApproveAlways {
        session,
        request: request.clone(),
        from: None,
    }));
    busy(app.act(Action::Deny {
        session,
        request: request.clone(),
        message: None,
        from: None,
        chat: None,
    }));
    busy(app.act(Action::Answer {
        session,
        request,
        answers: Vec::new(),
        from: None,
    }));

    let checkpoints = || {
        let out = Command::new("git")
            .current_dir(&fx.root)
            .args(["for-each-ref", "--format=%(refname)"])
            .arg(format!("refs/chasm/checkpoints/{session}/"))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    assert_ne!(checkpoints(), "", "the prompt was checkpointed");
    fs::write(fx.dir.join("release"), "").unwrap();
    removed(&app.ack(id));
    let confirmed: bool = fx
        .live
        .env
        .db()
        .query_row(
            "SELECT removed FROM checkout_history WHERE project_id=?1 AND path=?2",
            [&fx.project.0, &path],
            |r| r.get(0),
        )
        .unwrap();
    assert!(confirmed);
    assert!(!wt.exists());
    // Its checkpoints went with it.
    assert_eq!(checkpoints(), "");

    // Restored from the list, with the dirty file.
    let listed = match app.fetch(FetchReq::RemovedWorktrees {
        project: fx.project.clone(),
        landed: false,
    }) {
        Ok(FetchBody::RemovedWorktrees { snapshots, .. }) => snapshots,
        other => panic!("{other:?}"),
    };
    assert_eq!(listed.len(), 1);
    let (back, _) = created(&app.act(Action::RestoreWorktree {
        project: fx.project.clone(),
        snapshot: listed[0].snapshot.clone(),
    }));
    // The kept branch takes the name, so it comes back beside it.
    assert_eq!(Path::new(&back), fx.path("hold-agent-restored"));
    assert_eq!(
        fs::read_to_string(Path::new(&back).join("README")).unwrap(),
        "dirty\n"
    );
}

#[test]
fn leftover_stopped_only_on_removal_while_terminal_process_stays() {
    use std::os::unix::process::CommandExt;

    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("outside", false)));
    let wt = fx.path("outside");

    // 1. Background leftover: detached session, no controlling terminal.
    let mut leftover = Command::new("sleep");
    leftover.arg("60").current_dir(&wt);
    // SAFETY: `setsid` is async-signal-safe.
    unsafe {
        leftover.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut leftover = leftover.spawn().unwrap();
    let leftover_pid = leftover.id() as i32;

    // 2. Process attached to a controlling terminal (a pty).
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: valid pointers for openpty.
    assert_eq!(
        unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let mut in_tty = Command::new("sleep");
    in_tty.arg("60").current_dir(&wt);
    // SAFETY: async-signal-safe calls to attach the child to the pty.
    unsafe {
        in_tty.pre_exec(move || {
            libc::close(master);
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::close(slave);
            Ok(())
        });
    }
    let mut in_tty = in_tty.spawn().unwrap();
    // SAFETY: `slave` is an open fd in the parent.
    unsafe { libc::close(slave) };
    let tty_pid = in_tty.id() as i32;

    // Wait until both processes are visible in the process table with their
    // final tpgid.
    wait_until("tty process attached", || {
        chasm_run::sample::proc(tty_pid).is_some_and(|p| p.tpgid > 0)
            && chasm_run::sample::proc(leftover_pid).is_some_and(|p| p.tpgid <= 0)
    });

    let worktree = fx.worktree("outside");
    let shown = inspect(&mut app, worktree.clone());
    // Refused removal (a new untracked file) must leave the leftover alive.
    fs::write(wt.join("new.txt"), "hi\n").unwrap();
    let (_, asked) = changed(app.act(Action::RemoveWorktree {
        worktree: worktree.clone(),
        token: shown.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }));
    assert!(wt.exists());
    assert!(alive(leftover_pid), "leftover kept when removal refused");
    assert!(alive(tty_pid), "terminal process kept when removal refused");

    // Once the removal goes ahead, the leftover is stopped and the terminal
    // process is left alone.
    removed(&app.act(Action::RemoveWorktree {
        worktree,
        token: asked.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }));
    assert!(!wt.exists());
    // Reap so it doesn't stay a zombie; `stop_trees` already waited for it.
    let _ = leftover.wait();
    assert!(!alive(leftover_pid), "background leftover was stopped");
    assert!(alive(tty_pid), "process attached to a terminal stays alive");

    let _ = in_tty.kill();
    let _ = in_tty.wait();
    // SAFETY: `master` is an open fd.
    unsafe { libc::close(master) };
}

/// A worktree with `agents` idle agents that answer prompts.
fn with_responders(name: &str, agents: usize) -> (Fixture, App, Vec<SessionId>) {
    let fx = Fixture::with_scripts(30_000, &vec!["### respond"; agents]);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create(name, false)));
    let sessions = (0..agents)
        .map(|_| {
            match app.act(Action::NewSession {
                parent: None,
                harness: chasm_model::Harness::Claude,
                cwd: fx.path(name).to_str().unwrap().to_owned(),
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
            }
        })
        .collect();
    (fx, app, sessions)
}

/// Has `session`'s agent run `sleep seconds` in a shell, by the fake's
/// `how`, and waits for its task; the sleep's pid. No other process may
/// sleep as long.
fn sleeps(fx: &Fixture, app: &mut App, session: SessionId, how: &str, seconds: u32) -> i32 {
    done(&app.act(Action::Send {
        session,
        text: format!("{how} sleep {seconds}; true"),
        attachments: Vec::new(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    }));
    let pid = std::cell::Cell::new(0);
    wait_until("the agent's sleep", || {
        pid.set(
            *pids_running(&format!("sleep {seconds}"))
                .first()
                .unwrap_or(&0),
        );
        pid.get() != 0
    });
    // The fake lists a foreground command after 3s, or once told to.
    if how == "run" {
        fs::write(fx.live.fake.path().join("task"), "").unwrap();
    }
    let command = format!("sleep {seconds}; true");
    wait_until("its task", || {
        let live = fx.live.live_state(&session.to_string());
        (live.tasks.iter()).any(|t| {
            t.description == command
                && t.status == chasm_model::TaskStatus::Running
                && t.backgrounded == (how == "background")
        })
    });
    pid.get()
}

/// The removal of `shown` as the process `asker` asks for it, having
/// inspected the worktree before any of its agents had a task.
fn asked_by(
    asker: i32,
    worktree: WorktreeRef,
    shown: chasm_protocol::WorktreeInspection,
) -> Action {
    let mut token: serde_json::Value = serde_json::from_str(&shown.token.unwrap()).unwrap();
    let start_us = chasm_run::sample::start_us(asker).unwrap();
    token["caller"] = serde_json::json!([asker, start_us]);
    for agent in token["agents"].as_array_mut().unwrap() {
        agent["tasks"] = serde_json::json!([]);
    }
    Action::RemoveWorktree {
        worktree,
        token: token.to_string(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }
}

/// Seconds to sleep that no other test, nor another run of this one, uses.
fn own_seconds(n: u32) -> u32 {
    std::process::id() * 10 + n
}

/// Claude lists a command as a task only once it has run a while, so the
/// one that asks may be listed between the inspection and the removal.
#[test]
fn the_agents_command_that_asks_is_no_new_task() {
    for (n, how) in [(1, "run"), (2, "background")] {
        let (fx, mut app, agents) = with_responders("asks", 1);
        let asker = sleeps(&fx, &mut app, agents[0], how, own_seconds(n));
        let shown = inspect(&mut app, fx.worktree("asks"));
        assert_eq!(shown.agents[0].tasks.len(), 1, "no one asks: {shown:?}");
        removed(&app.act(asked_by(asker, fx.worktree("asks"), shown)));
        assert!(!fx.path("asks").exists(), "{how}");
    }
}

#[test]
fn another_agents_command_is_a_new_task_even_in_the_foreground() {
    let (fx, mut app, agents) = with_responders("two", 2);
    let asker = sleeps(&fx, &mut app, agents[0], "background", own_seconds(3));
    sleeps(&fx, &mut app, agents[1], "run", own_seconds(4));
    let shown = inspect(&mut app, fx.worktree("two"));
    let (changes, now) = changed(app.act(asked_by(asker, fx.worktree("two"), shown)));
    assert_eq!(changes, ["an agent started a task"]);
    let tasks: Vec<_> = now.agents.iter().flat_map(|a| &a.tasks).collect();
    assert_eq!(tasks, [&format!("sleep {}; true", own_seconds(4))]);
    assert!(!archived(&fx, agents[1]), "nothing was stopped");
}

#[test]
fn what_else_the_asking_agent_runs_is_a_new_task() {
    let (fx, mut app, agents) = with_responders("more", 1);
    let asker = sleeps(&fx, &mut app, agents[0], "background", own_seconds(5));
    sleeps(&fx, &mut app, agents[0], "background", own_seconds(6));
    let shown = inspect(&mut app, fx.worktree("more"));
    let (changes, now) = changed(app.act(asked_by(asker, fx.worktree("more"), shown)));
    assert_eq!(changes, ["an agent started a task"]);
    assert_eq!(
        now.agents[0].tasks,
        [format!("sleep {}; true", own_seconds(6))]
    );
    assert!(!archived(&fx, agents[0]), "nothing was stopped");
}

/// Runs `command` in a popup of `name`'s worktree, made for it.
fn popup(fx: &Fixture, app: &mut App, name: &str, command: &str) -> TerminalId {
    created(&app.act(fx.create(name, false)));
    match app.act(Action::RunPopup {
        worktree: fx.worktree(name),
        command: command.into(),
        cwd: fx.path(name).to_str().unwrap().into(),
        env: Vec::new(),
        size: None,
    }) {
        ActResult::Done {
            created: Some(Created::Terminal { terminal }),
            ..
        } => terminal,
        other => panic!("{other:?}"),
    }
}

/// The pids of processes whose arguments are `args`, by `ps`.
fn pids_running(args: &str) -> Vec<i32> {
    let ps = Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter_map(|l| {
            let (pid, rest) = l.trim().split_once(' ')?;
            (rest.trim() == args).then(|| pid.parse().ok())?
        })
        .collect()
}

#[test]
fn a_shell_waiting_at_its_prompt_runs_nothing_but_one_running_a_command_does() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    // An interactive shell started in the terminal's own, which the
    // `; true` keeps from exec'ing it, at its prompt.
    let idle = popup(&fx, &mut app, "idle", "sh -i; true");
    let busy = popup(&fx, &mut app, "busy", "sh -c 'sleep 60; true'; true");
    let running = |app: &mut App, name: &str, terminal: TerminalId| {
        let shown = inspect(app, fx.worktree(name));
        (shown.terminals.iter())
            .find(|t| t.terminal == terminal)
            .map(|t| t.running.clone())
            .unwrap_or_else(|| panic!("{terminal} isn't shown: {shown:?}"))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let found = running(&mut app, "busy", busy);
        if found.iter().any(|r| r == "sleep") {
            assert!(found.iter().any(|r| r == "sh"), "{found:?}");
            break;
        }
        assert!(Instant::now() < deadline, "no sleep in {found:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while pids_running("sh -i").is_empty() {
        assert!(Instant::now() < deadline, "no sh -i started");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(running(&mut app, "idle", idle), Vec::<String>::new());

    // A command counts wherever it works, as its terminal's own.
    let away = popup(&fx, &mut app, "away", "cd /tmp && sleep 60; true");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !running(&mut app, "away", away).iter().any(|r| r == "sleep") {
        assert!(Instant::now() < deadline, "the sleep in /tmp isn't shown");
        std::thread::sleep(Duration::from_millis(50));
    }
    let shown = inspect(&mut app, fx.worktree("away"));
    removed(&app.act(Action::RemoveWorktree {
        worktree: fx.worktree("away"),
        token: shown.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }));
    assert!(!fx.path("away").exists());

    // One its shell `exec`ed runs in the shell's place, and holds the
    // worktree as a command does.
    let exec = popup(&fx, &mut app, "exec", "exec sleep 60");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !running(&mut app, "exec", exec).iter().any(|r| r == "sleep") {
        assert!(Instant::now() < deadline, "the exec'd sleep isn't shown");
        std::thread::sleep(Duration::from_millis(50));
    }
    let shown = inspect(&mut app, fx.worktree("exec"));
    assert!(
        (shown.holds.iter()).any(|h| matches!(h, Hold::TerminalRunning { .. })),
        "{:?}",
        shown.holds
    );
}

/// A submodule's own changes, which a snapshot can't keep, are shown and
/// stop the removal before anything in it is stopped.
#[test]
fn a_dirty_submodule_stops_the_removal_before_its_terminals_are_closed() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let lib = fx.dir.join("lib");
    fs::create_dir(&lib).unwrap();
    git(&lib, &["init", "-q", "-b", "main"]);
    fs::write(lib.join("lib.txt"), "v1\n").unwrap();
    git(&lib, &["add", "-A"]);
    git(&lib, &["commit", "-q", "-m", "lib"]);
    let file = ["-c", "protocol.file.allow=always"];
    let url = lib.to_string_lossy().into_owned();
    git(
        &fx.root,
        &[&file[..], &["submodule", "add", "-q", &url, "lib"]].concat(),
    );
    git(&fx.root, &["commit", "-q", "-m", "add lib"]);
    created(&app.act(fx.create("submod", false)));
    let wt = fx.path("submod");
    git(
        &wt,
        &[&file[..], &["submodule", "update", "-q", "--init"]].concat(),
    );
    let worktree = fx.worktree("submod");
    let terminal = match app.act(Action::CreateShell {
        worktree: worktree.clone(),
    }) {
        ActResult::Done {
            created: Some(Created::Terminal { terminal }),
            ..
        } => terminal,
        other => panic!("{other:?}"),
    };
    let clean = inspect(&mut app, worktree.clone());
    fs::write(wt.join("lib/lib.txt"), "mine\n").unwrap();
    let shown = inspect(&mut app, worktree.clone());
    assert_eq!(shown.submodules, ["lib"]);
    assert_eq!(shown.token, None);
    // A token from before the submodule changed shows it changed.
    let (changes, now) = changed(app.act(Action::RemoveWorktree {
        worktree,
        token: clean.token.unwrap(),
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    }));
    assert_eq!(
        changes,
        ["submodule lib has changes a snapshot can't keep; commit or discard them first"]
    );
    assert_eq!(now.submodules, ["lib"]);
    let closed: Option<i64> = fx
        .live
        .env
        .db()
        .query_row(
            "SELECT closed_at FROM terminals WHERE terminal_id = ?1",
            [terminal.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(closed, None, "left open");
    assert_eq!(
        fs::read_to_string(wt.join("lib/lib.txt")).unwrap(),
        "mine\n"
    );

    // A conflicted one is shown but not removed.
    {
        created(&app.act(fx.create("conflict", false)));
        let wt = fx.path("conflict");
        fs::write(wt.join("README"), "theirs\n").unwrap();
        git(&wt, &["commit", "-q", "-am", "theirs"]);
        fs::write(fx.root.join("README"), "ours\n").unwrap();
        git(&fx.root, &["commit", "-q", "-am", "ours"]);
        let before = inspect(&mut app, fx.worktree("conflict"));
        let merge = Command::new("git")
            .current_dir(&wt)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["merge", "-q", "main"])
            .output()
            .unwrap();
        assert!(!merge.status.success());
        let shown = inspect(&mut app, fx.worktree("conflict"));
        assert_eq!(shown.conflicted, ["README"]);
        assert_eq!(shown.token, None);
        // A token from before the conflict asks again, showing it.
        let (changes, now) = changed(app.act(Action::RemoveWorktree {
            worktree: fx.worktree("conflict"),
            token: before.token.unwrap(),
            delete_branch: false,
            policy: RemovalPolicy::Manual {},
        }));
        assert_eq!(changes, ["it has merge conflicts"]);
        assert_eq!(now.conflicted, ["README"]);
        assert!(wt.exists());
    }

    // Nor does a locked one lose its terminals.
    {
        created(&app.act(fx.create("locked", false)));
        let wt = fx.path("locked");
        git(
            &wt,
            &[
                "worktree",
                "lock",
                "--reason",
                "on a stick",
                wt.to_str().unwrap(),
            ],
        );
        let worktree = fx.worktree("locked");
        let terminal = match app.act(Action::CreateShell {
            worktree: worktree.clone(),
        }) {
            ActResult::Done {
                created: Some(Created::Terminal { terminal }),
                ..
            } => terminal,
            other => panic!("{other:?}"),
        };
        let shown = inspect(&mut app, worktree.clone());
        assert_eq!(shown.locked.as_deref(), Some("on a stick"));
        let failed = failure(app.act(Action::RemoveWorktree {
            worktree,
            token: shown.token.unwrap(),
            delete_branch: false,
            policy: RemovalPolicy::Manual {},
        }));
        assert_eq!(failed.stage, WorktreeStage::Check, "{failed:?}");
        assert!(failed.message.contains("locked"), "{failed:?}");
        let closed: Option<i64> = fx
            .live
            .env
            .db()
            .query_row(
                "SELECT closed_at FROM terminals WHERE terminal_id = ?1",
                [terminal.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(closed, None, "left open");
        assert!(wt.exists());
    }
}

/// A harness chasmd can't start, or a model, effort or mode the harness
/// doesn't offer, is refused before the worktree is made; one it does is
/// the session's choice for its first turn.
#[test]
fn a_worktree_takes_a_model_effort_and_mode_the_harness_offers() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let with = |name: &str, model: Option<&str>, effort: Option<&str>| {
        let mut action = fx.create(name, true);
        if let Action::CreateWorktree {
            model: m,
            effort: e,
            ..
        } = &mut action
        {
            *m = model.map(str::to_owned);
            *e = effort.map(str::to_owned);
        }
        action
    };
    // Nor is one made for a harness chasmd can't start.
    let mut action = fx.create("codex-agent", true);
    if let Action::CreateWorktree { harness, .. } = &mut action {
        *harness = chasm_model::Harness::Codex;
    }
    assert_eq!(
        app.act(action),
        ActResult::Rejected {
            reason: Rejection::HarnessUnavailable {
                harness: chasm_model::Harness::Codex,
                reason: "codex is not installed (/nonexistent/codex is not an executable)".into(),
            }
        }
    );
    assert!(!fx.path("codex-agent").exists());
    // A worktree without an agent doesn't need it.
    let mut action = fx.create("pi-plain", false);
    if let Action::CreateWorktree { harness, .. } = &mut action {
        *harness = chasm_model::Harness::Codex;
    }
    created(&app.act(action));
    assert!(fx.path("pi-plain").exists());

    // Claude's models are those it lists; until it has, a name it can't
    // take is refused.
    let failed = failure(app.act(with("bad-model", Some(" "), None)));
    assert!(failed.message.contains("isn't a model name"), "{failed:?}");
    let failed = failure(app.act(with("bad-effort", None, Some("huge"))));
    assert!(failed.message.contains("unknown effort"), "{failed:?}");
    let mut action = fx.create("bad-mode", true);
    if let Action::CreateWorktree { harness, mode, .. } = &mut action {
        *harness = chasm_model::Harness::OpenCode;
        *mode = Some(chasm_model::AgentMode::Auto);
    }
    let failed = failure(app.act(action));
    assert!(failed.message.contains("has no auto mode"), "{failed:?}");
    assert!(!fx.path("bad-mode").exists());
    assert!(!fx.path("bad-model").exists());
    assert!(!fx.path("bad-effort").exists());

    let mut action = with("chosen", Some("haiku"), Some("low"));
    if let Action::CreateWorktree { mode, .. } = &mut action {
        *mode = Some(chasm_model::AgentMode::Plan);
    }
    let made = app.act(action);
    let (_, session) = created(&made);
    let (model, effort, mode): (Option<String>, Option<String>, Option<String>) = fx
        .live
        .env
        .db()
        .query_row(
            "SELECT model, effort, mode FROM sessions WHERE session_id = ?1",
            [session.expect("an agent").to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(model.as_deref(), Some("haiku"));
    assert_eq!(effort.as_deref(), Some("low"));
    assert_eq!(mode.as_deref(), Some("plan"));
}

/// A worktree whose files a rewind or an undo is putting back isn't
/// removed under it.
#[test]
fn removal_waits_for_a_rewind_putting_files_back() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("rewound", false)));
    let wt = fx.path("rewound");
    // A rewind's file step, as one under way records it.
    fx.live
        .env
        .db()
        .execute(
            "INSERT INTO rewind_files (action_id, kind, session_id, rewind, top, target, keep, \
             started_at) VALUES ('a', 'undo', 's', 'r', ?1, 't', 'k', 0)",
            [wt.to_string_lossy()],
        )
        .unwrap();
    // Nor is a failed setup there retried or continued: its hook would
    // write between the copy of the files and their restore.
    let id = chasm_client::new_action_id();
    failure(app.act_as(id, fx.create("fail-r", true)));
    fx.live
        .env
        .db()
        .execute(
            "INSERT INTO rewind_files (action_id, kind, session_id, rewind, top, target, keep, \
             started_at) VALUES ('b', 'rewind', 's', 'r', ?1, 't', 'k', 0)",
            [fx.path("fail-r").to_string_lossy()],
        )
        .unwrap();
    let hooks = fx.calls().len();
    for action in [
        Action::RetryWorktreeOp {
            op: id,
            attempt: id,
        },
        Action::ContinueWorktreeOp {
            op: id,
            attempt: id,
        },
    ] {
        assert_eq!(
            app.act(action.clone()),
            ActResult::Rejected {
                reason: Rejection::WorktreeBusy {}
            },
            "{action:?}"
        );
    }
    assert_eq!(fx.calls().len(), hooks, "no hook ran");

    let shown = inspect(&mut app, fx.worktree("rewound"));
    let remove = |token: String| Action::RemoveWorktree {
        worktree: fx.worktree("rewound"),
        token,
        delete_branch: false,
        policy: RemovalPolicy::Manual {},
    };
    assert_eq!(
        app.act(remove(shown.token.unwrap())),
        ActResult::Rejected {
            reason: Rejection::WorktreeBusy {}
        }
    );
    assert!(wt.exists());
    fx.live
        .env
        .db()
        .execute("DELETE FROM rewind_files", [])
        .unwrap();
    let shown = inspect(&mut app, fx.worktree("rewound"));
    removed(&app.act(remove(shown.token.unwrap())));
    let again = failure(app.act(Action::RetryWorktreeOp {
        op: id,
        attempt: id,
    }));
    assert_eq!(again.stage, WorktreeStage::Hook);
}

/// Cleanup refuses a worktree a hard hold appeared in since it was
/// inspected, archiving nothing, and removes a clean one: its own removal
/// doesn't hold it.
#[test]
fn cleanup_removes_only_what_nothing_holds() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("held", false)));
    created(&app.act(fx.create("clean", false)));
    let cleanup = |worktree, token| Action::RemoveWorktree {
        worktree,
        token,
        delete_branch: false,
        policy: RemovalPolicy::Cleanup {},
    };

    let shown = inspect(&mut app, fx.worktree("held"));
    assert!(
        !shown.holds.iter().any(|h| h.is_hard()),
        "{:?}",
        shown.holds
    );
    assert!(shown.last_activity_ms.is_some());
    fs::write(fx.path("held").join("notes.txt"), "mine\n").unwrap();
    let (changes, now) = changed(app.act(cleanup(fx.worktree("held"), shown.token.unwrap())));
    assert!(
        changes.contains(&"1 untracked file".to_owned()),
        "{changes:?}"
    );
    assert!(now.holds.contains(&Hold::Changes {
        changed: 0,
        untracked: 1
    }));
    assert!(fx.path("held").exists());

    let shown = inspect(&mut app, fx.worktree("clean"));
    removed(&app.act(cleanup(fx.worktree("clean"), shown.token.unwrap())));
    assert!(!fx.path("clean").exists());
    // Its snapshot says cleanup removed it.
    let project = fx.worktree("clean").project;
    match app.fetch(FetchReq::RemovedWorktrees {
        project,
        landed: false,
    }) {
        Ok(FetchBody::RemovedWorktrees { snapshots, .. }) => {
            let clean = snapshots
                .iter()
                .find(|s| s.path.ends_with("/clean"))
                .unwrap();
            assert_eq!(clean.reason, Some(chasm_protocol::RemovalReason::Cleanup));
        }
        other => panic!("{other:?}"),
    }

    // A default branch is never deleted, even asked to.
    created(&app.act(fx.create("master", false)));
    let shown = inspect(&mut app, fx.worktree("master"));
    let result = app.act(Action::RemoveWorktree {
        worktree: fx.worktree("master"),
        token: shown.token.unwrap(),
        delete_branch: true,
        policy: RemovalPolicy::Cleanup {},
    });
    match result {
        ActResult::Done {
            created:
                Some(Created::Removed {
                    branch: RemovedBranch::NotDeleted { reason, .. },
                    ..
                }),
            ..
        } => assert_eq!(reason, "it is a default branch"),
        other => panic!("{other:?}"),
    }
    assert!(!fx.path("master").exists());
    git(&fx.root, &["rev-parse", "--verify", "refs/heads/master"]);
}

/// Cleanup lists a worktree whose upstream is gone, with what the light
/// pass found holding it, and one without a reason unchecked.
#[test]
fn cleanup_candidates_list_reasons_and_light_holds() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("gone", false)));
    created(&app.act(fx.create("other", false)));
    let gone = fx.path("gone");
    // Tracked origin/gone once; the remote branch is deleted.
    git(
        &fx.root,
        &["remote", "add", "origin", "https://example.com/x.git"],
    );
    git(&gone, &["config", "branch.gone.remote", "origin"]);
    git(&gone, &["config", "branch.gone.merge", "refs/heads/gone"]);
    fs::write(gone.join("notes.txt"), "mine\n").unwrap();

    let rows = match app.fetch(FetchReq::CleanupCandidates {
        project: Some(fx.project.clone()),
    }) {
        Ok(FetchBody::CleanupCandidates { rows, failed }) => {
            assert!(failed.is_empty(), "{failed:?}");
            rows
        }
        other => panic!("{other:?}"),
    };
    let row = |handle: &str| {
        let path = fs::canonicalize(fx.path(handle)).unwrap();
        rows.iter()
            .find(|r| Path::new(&r.worktree.path) == path)
            .unwrap_or_else(|| panic!("{handle} isn't listed: {rows:?}"))
    };
    assert!(!rows.iter().any(|r| Path::new(&r.worktree.path) == fx.root));
    let gone_row = row("gone");
    assert_eq!(gone_row.reasons, [CleanupReason::RemoteGone]);
    let holds = gone_row.holds.as_ref().expect("checked");
    assert!(holds.contains(&Hold::Changes {
        changed: 0,
        untracked: 1
    }));
    assert!(gone_row.held() && !gone_row.preselect());
    let other = row("other");
    assert!(other.reasons.is_empty() && other.holds.is_none());
}

/// Waits in `pre_merge` for `release` beside the project.
const GATED_MERGE: &str = r#"pre_merge:
  - |
    echo merging
    echo $$ > "$CHASM_PROJECT_ROOT/../merge.pid"
    while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -e "$CHASM_PROJECT_ROOT/../release" ]; do sleep 0.05; done
"#;

/// A merge holds its worktree and its base's checkout while it runs: the
/// same action sent again waits for it, and neither checkout can be
/// rebased meanwhile. Its result is kept, and the Index shows
/// the base moved when it is acknowledged.
#[test]
fn a_merge_runs_once_and_holds_both_checkouts() {
    let fx = Fixture::with_config(30_000, GATED_MERGE);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    created(&app.act(fx.create("held", false)));
    let wt = fx.path("held");
    fs::write(wt.join("new"), "new\n").unwrap();
    git(&wt, &["add", "new"]);
    git(&wt, &["commit", "-q", "-m", "new"]);
    let merge = merge_into_base(fx.worktree("held"));
    let id = chasm_client::new_action_id();
    app.client.act_with_id(id, merge.clone());
    wait_for_pid("the pre_merge hook to start", &fx.dir.join("merge.pid"));
    let active = |app: &App, index| {
        index_rows(app, index).iter().any(|row| matches!(row,
        Row::WorktreeMerge(m) if m.id == id && m.active() && m.worktree == fx.worktree("held") && m.branch == "held" && m.into == "main"))
    };
    app.wait("merge start on the existing subscription", |app| {
        active(app, index)
    });

    let mut again = App::with_kind(&fx.live, ClientKind::Ctl);
    let fresh = again.subscribe(Topic::Index {});
    again.wait("active merge in a fresh snapshot", |app| active(app, fresh));
    again.client.act_with_id(id, merge.clone());
    let mut other = App::with_kind(&fx.live, ClientKind::Ctl);
    let busy = ActResult::Rejected {
        reason: Rejection::WorktreeBusy {},
    };
    assert_eq!(other.act(rebase(fx.worktree("held"))), busy);
    let main = WorktreeRef {
        project: fx.project.clone(),
        path: fx.root.to_string_lossy().into_owned(),
    };
    assert_eq!(other.act(rebase(main.clone())), busy);

    fs::write(fx.dir.join("release"), "").unwrap();
    let result = app.ack(id);
    assert!(
        matches!(
            result,
            ActResult::Done {
                created: Some(Created::Merged { .. }),
                ..
            }
        ),
        "{result:?}"
    );
    let head = git(&wt, &["rev-parse", "HEAD"]);
    let main_row = index_rows(&app, index).into_iter().find_map(|r| match r {
        Row::Worktree(w) if w.path == main.path => Some(w),
        _ => None,
    });
    assert_eq!(main_row.and_then(|w| w.head), Some(head));
    assert_eq!(again.ack(id), result);
    assert!(!active(&app, index));
    assert!(!active(&again, fresh));
    assert_eq!(other.act_as(id, merge), result);
    let merges = fx.calls().iter().filter(|c| c[0] == "echo merging").count();
    assert_eq!(merges, 1);
}

/// Waits in `pre_merge` for `go-<branch>` beside the project, then exits
/// with what it holds.
const STEERED_MERGE: &str = r#"pre_merge:
  - |
    echo "checking $CHASM_BRANCH"
    go="$CHASM_PROJECT_ROOT/../go-$CHASM_BRANCH"
    while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -s "$go" ]; do sleep 0.05; done
    code=$(cat "$go"); rm "$go"
    echo "done with $CHASM_BRANCH"
    exit "$code"
"#;

/// The Index tells each merge's place in the queue, the hook it runs and
/// its latest line, why it failed until the next try, and that it landed,
/// past its worktree's removal.
#[test]
fn a_merge_is_told_from_its_queue_to_its_landing() {
    use chasm_protocol::{MergeFailed, MergeState, WorktreeMergeRow};
    let fx = Fixture::with_config(30_000, STEERED_MERGE);
    // For chasmd's own rebases.
    git(&fx.root, &["config", "user.name", "t"]);
    git(&fx.root, &["config", "user.email", "t@t"]);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let mut agent = None;
    for name in ["one", "two", "three"] {
        let (_, session) = created(&observer.act(fx.create(name, name == "one")));
        agent = agent.or(session);
        let wt = fx.path(name);
        fs::write(wt.join(name), "x\n").unwrap();
        git(&wt, &["add", name]);
        git(&wt, &["commit", "-q", "-m", name]);
    }
    let go = |name: &str, code: u8| {
        let (at, tmp) = (fx.dir.join(format!("go-{name}")), fx.dir.join("go.tmp"));
        fs::write(&tmp, format!("{code}\n")).unwrap();
        fs::rename(tmp, at).unwrap();
    };
    let merge = |name: &str| {
        let cli = App::with_kind(&fx.live, ClientKind::Ctl);
        let id = chasm_client::new_action_id();
        let action = Action::MergeWorktree {
            worktree: fx.worktree(name),
            wait: true,
            into: None,
            rebase: Some(true),
            no_verify: false,
            from: agent,
            remove: false,
            rebase_busy: false,
        };
        cli.client.act_with_id(id, action);
        (cli, id)
    };
    let row = |app: &App, branch: &str| -> Option<WorktreeMergeRow> {
        let mut found = index_rows(app, index).into_iter().filter_map(|r| match r {
            Row::WorktreeMerge(m) if m.branch == branch => Some(m),
            _ => None,
        });
        let row = found.next();
        assert!(found.next().is_none(), "one row for {branch}");
        row
    };
    let at = |app: &App, branch: &str, is: &dyn Fn(&WorktreeMergeRow) -> bool| {
        row(app, branch).is_some_and(|m| is(&m))
    };
    let ahead = |names: &[&str]| {
        let names: Vec<String> = names.iter().map(|n| (*n).to_owned()).collect();
        move |m: &WorktreeMergeRow| {
            m.state
                == MergeState::Queued {
                    ahead: names.clone(),
                }
        }
    };
    let checking = |m: &WorktreeMergeRow| {
        matches!(&m.state, MergeState::Running { hook: Some(h), .. }
            if h.line.as_deref() == Some(&*format!("checking {}", m.branch)))
    };

    let (mut one, one_id) = merge("one");
    observer.wait("one's hook and its line", |app| at(app, "one", &checking));
    let (mut two, two_id) = merge("two");
    observer.wait("two waits", |app| at(app, "two", &ahead(&["one"])));
    let (mut three, three_id) = merge("three");
    observer.wait("three waits", |app| {
        at(app, "three", &ahead(&["one", "two"]))
    });

    go("one", 7);
    assert_eq!(failure(one.ack(one_id)).exit_code, Some(7));
    observer.wait("one failed", |app| {
        at(app, "one", &|m| {
            matches!(&m.state, MergeState::Failed(f) if matches!(&f.why,
                MergeFailed::Hook { exit_code: Some(7), output, timed_out: false, .. }
                    if output == &["checking one", "done with one"]))
        })
    });
    observer.wait("two's turn", |app| at(app, "two", &checking));
    observer.wait("three moved up", |app| at(app, "three", &ahead(&["two"])));

    // Its next try takes the failed one's place and tells why it failed.
    let (mut one, one_id) = merge("one");
    observer.wait("one queues again", |app| {
        at(app, "one", &|m| {
            m.attempt == 2 && m.last.is_some() && ahead(&["two", "three"])(m)
        })
    });
    go("two", 0);
    assert!(matches!(two.ack(two_id), ActResult::Done { .. }));
    observer.wait("two landed, and stays while others merge", |app| {
        at(app, "two", &|m| {
            matches!(
                &m.state,
                MergeState::Landed {
                    head: Some(_),
                    commits: Some(1),
                    removed: false,
                    until_ms: None,
                }
            )
        })
    });
    observer.wait("three was rebased onto it", |app| {
        at(app, "three", &|m| {
            checking(m) && matches!(m.state, MergeState::Running { rebased: true, .. })
        })
    });
    go("three", 0);
    assert!(matches!(three.ack(three_id), ActResult::Done { .. }));
    observer.wait("one runs again", |app| at(app, "one", &checking));
    go("one", 0);
    assert!(matches!(one.ack(one_id), ActResult::Done { .. }));
    observer.wait("all landed, for a while more", |app| {
        ["one", "two", "three"].iter().all(|b| {
            at(app, b, &|m| {
                m.last.is_none()
                    && matches!(
                        m.state,
                        MergeState::Landed {
                            until_ms: Some(_),
                            ..
                        }
                    )
            })
        })
    });
}

/// A branch that already conflicts with the target is refused immediately on
/// joining a busy merge queue instead of waiting behind earlier merges, and
/// a waiting branch whose conflict appears once an earlier merge lands is
/// refused right away without waiting for merges still ahead of it.
#[test]
fn a_conflicting_merge_is_refused_on_join_and_when_the_target_moves() {
    use chasm_protocol::{MergeFailed, MergeState, WorktreeMergeRow};
    let fx = Fixture::with_config(30_000, STEERED_MERGE);
    git(&fx.root, &["config", "user.name", "t"]);
    git(&fx.root, &["config", "user.email", "t@t"]);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});

    let (_, agent) = created(&observer.act(fx.create("one", true)));
    let agent = agent.expect("an agent");
    for name in ["two", "three", "conflicted"] {
        created(&observer.act(fx.create(name, false)));
    }
    // `one` and `three` both create `shared` with different content (conflicts
    // only once `one` lands). `conflicted` edits `README` against a commit
    // already on `main`.
    commit_file(&fx.path("one"), "shared", "from-one\n");
    commit_file(&fx.path("two"), "two", "from-two\n");
    commit_file(&fx.path("three"), "shared", "from-three\n");
    commit_file(&fx.path("conflicted"), "README", "from-conflicted\n");
    commit_file(&fx.root, "README", "from-main\n");

    let go = |name: &str, code: u8| {
        let (at, tmp) = (fx.dir.join(format!("go-{name}")), fx.dir.join("go.tmp"));
        fs::write(&tmp, format!("{code}\n")).unwrap();
        fs::rename(tmp, at).unwrap();
    };
    let row = |app: &App, branch: &str| -> Option<WorktreeMergeRow> {
        index_rows(app, index).into_iter().find_map(|r| match r {
            Row::WorktreeMerge(m) if m.branch == branch => Some(m),
            _ => None,
        })
    };
    let checking = |app: &App, branch: &str| {
        row(app, branch).is_some_and(|m| {
            matches!(&m.state, MergeState::Running { hook: Some(h), .. }
                if h.line.as_deref() == Some(&*format!("checking {branch}")))
        })
    };

    // Start `one` and hold it in its hook.
    let (mut one, one_id) = cli_merge(&fx, "one", Some(agent), false);
    observer.wait("one running", |app| checking(app, "one"));

    // `conflicted` fails immediately on join while `one` is still blocked.
    let (mut conflicted, conflicted_id) = cli_merge(&fx, "conflicted", Some(agent), false);
    assert_eq!(
        conflicted.ack(conflicted_id),
        ActResult::Rejected {
            reason: Rejection::MergeConflict {
                into: "main".into(),
                conflicts: vec!["README".into()],
            }
        }
    );
    assert!(checking(&observer, "one"), "one must still be running");
    assert_eq!(git(&fx.path("conflicted"), &["status", "--porcelain"]), "");
    assert_eq!(
        git(&fx.path("conflicted"), &["symbolic-ref", "--short", "HEAD"]),
        "conflicted"
    );
    observer.wait("conflicted failure row", |app| {
        row(app, "conflicted").is_some_and(|m| {
            matches!(
                &m.state,
                MergeState::Failed(f) if matches!(&f.why, MergeFailed::Conflict { files } if files == &["README"])
            )
        })
    });

    // Queue `two` and `three` behind `one`: `three` does NOT conflict with
    // `main` yet (only with unlanded `one`), so it must wait cleanly.
    let (mut two, two_id) = cli_merge(&fx, "two", Some(agent), false);
    observer.wait("two queued", |app| {
        row(app, "two").is_some_and(|m| {
            m.state
                == MergeState::Queued {
                    ahead: vec!["one".into()],
                }
        })
    });
    let (mut three, three_id) = cli_merge(&fx, "three", Some(agent), false);
    observer.wait("three queued", |app| {
        row(app, "three").is_some_and(|m| {
            m.state
                == MergeState::Queued {
                    ahead: vec!["one".into(), "two".into()],
                }
        })
    });

    // Release `one`: it lands on `main`, `two` starts running and blocks, and
    // `three` immediately fails with conflict on `shared` while `two` still runs.
    go("one", 0);
    done(&one.ack(one_id));
    observer.wait("two running", |app| checking(app, "two"));
    assert_eq!(
        three.ack(three_id),
        ActResult::Rejected {
            reason: Rejection::MergeConflict {
                into: "main".into(),
                conflicts: vec!["shared".into()],
            }
        }
    );
    assert_eq!(git(&fx.path("three"), &["status", "--porcelain"]), "");
    assert_eq!(
        git(&fx.path("three"), &["symbolic-ref", "--short", "HEAD"]),
        "three"
    );
    observer.wait("three conflict row", |app| {
        row(app, "three").is_some_and(|m| {
            matches!(
                &m.state,
                MergeState::Failed(f) if matches!(&f.why, MergeFailed::Conflict { files } if files == &["shared"])
            )
        })
    });

    // Release `two`: it lands cleanly.
    go("two", 0);
    done(&two.ack(two_id));
}

/// Runs in `pre_merge` with a child in its own process group, until it is
/// stopped; for the branch `next` it passes at once.
const ENDLESS_MERGE: &str = r#"pre_merge:
  - |
    [ "$CHASM_BRANCH" = next ] && exit 0
    bash -c 'set -m; sleep 300 & echo $! > "$CHASM_PROJECT_ROOT/../child.pid"; wait' &
    echo $$ > "$CHASM_PROJECT_ROOT/../merge.pid"
    wait
"#;

/// Worktrees `one`, with an agent, and `next`, each a commit ahead of main.
fn two_to_merge(fx: &Fixture, app: &mut App) -> SessionId {
    // For chasmd's own rebases.
    git(&fx.root, &["config", "user.name", "t"]);
    git(&fx.root, &["config", "user.email", "t@t"]);
    let (_, agent) = created(&app.act(fx.create("one", true)));
    created(&app.act(fx.create("next", false)));
    for name in ["one", "next"] {
        let wt = fx.path(name);
        fs::write(wt.join(name), "x\n").unwrap();
        git(&wt, &["add", name]);
        git(&wt, &["commit", "-q", "-m", name]);
    }
    agent.expect("an agent")
}

/// A merge of `name` as `chasm worktree merge` asks for one, on a
/// connection of its own.
fn cli_merge(fx: &Fixture, name: &str, from: Option<SessionId>, remove: bool) -> (App, ActionId) {
    let cli = App::with_kind(&fx.live, ClientKind::Ctl);
    let id = chasm_client::new_action_id();
    let action = Action::MergeWorktree {
        worktree: fx.worktree(name),
        wait: true,
        into: None,
        rebase: Some(true),
        no_verify: false,
        from,
        remove,
        rebase_busy: false,
    };
    cli.client.act_with_id(id, action);
    (cli, id)
}

fn merge_row(app: &App, index: TopicHandle, branch: &str) -> Option<chasm_protocol::MergeState> {
    (index_rows(app, index).into_iter()).find_map(|r| match r {
        Row::WorktreeMerge(m) if m.branch == branch => Some(m.state),
        _ => None,
    })
}

/// The worktree `name` is on its branch, with nothing uncommitted and no
/// rebase under way, and has the file it committed.
fn assert_untouched(fx: &Fixture, name: &str) {
    let wt = fx.path(name);
    assert_eq!(git(&wt, &["status", "--porcelain"]), "");
    assert_eq!(git(&wt, &["symbolic-ref", "--short", "HEAD"]), name);
    let rebase = git(&wt, &["rev-parse", "--git-path", "rebase-merge"]);
    assert!(!wt.join(rebase).exists());
    assert!(wt.join(name).exists());
}

/// What `session`'s agent is to be told ahead of its next prompt.
pub(crate) fn told(fx: &Fixture, session: SessionId) -> Vec<String> {
    let db = fx.live.env.db();
    let mut stmt = db
        .prepare("SELECT told FROM stopped_jobs WHERE session_id = ?1 AND told IS NOT NULL")
        .unwrap();
    stmt.query_map([session.to_string()], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// A merge whose command goes away while its hook runs is canceled: the
/// hook stops with its children, main stays, the row clears rather than
/// tell of a failure, and the merge behind it goes. One canceled while it
/// waited never ran.
#[test]
fn a_merge_is_canceled_with_its_hook_when_its_command_goes_away() {
    let fx = Fixture::with_config(60_000, ENDLESS_MERGE);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = two_to_merge(&fx, &mut observer);
    created(&observer.act(fx.create("waited", false)));
    let main = git(&fx.root, &["rev-parse", "main"]);

    let (one, _) = cli_merge(&fx, "one", Some(agent), true);
    let hook = wait_for_pid("the hook", &fx.dir.join("merge.pid"));
    let child = wait_for_pid("the hook's child", &fx.dir.join("child.pid"));
    observer.wait("its row", |app| merge_row(app, index, "one").is_some());
    let (waited, _) = cli_merge(&fx, "waited", None, false);
    observer.wait("one waits", |app| merge_row(app, index, "waited").is_some());
    let (mut next, next_id) = cli_merge(&fx, "next", None, false);
    observer.wait("two wait", |app| merge_row(app, index, "next").is_some());
    drop(waited);
    observer.wait("the waiting one left", |app| {
        merge_row(app, index, "waited").is_none()
    });
    assert_eq!(git(&fx.root, &["rev-parse", "main"]), main);
    assert!(alive(hook) && alive(child));

    let mut failed = false;
    drop(one);
    observer.wait("its row to clear", |app| {
        let row = merge_row(app, index, "one");
        failed |= matches!(row, Some(chasm_protocol::MergeState::Failed(_)));
        row.is_none()
    });
    assert!(!failed, "a cancel is no failure");
    wait_until("the hook and its child to stop", || {
        !alive(hook) && !alive(child)
    });
    assert_untouched(&fx, "one");
    done(&next.ack(next_id));
    let landed = git(&fx.root, &["log", "--format=%s", &format!("{main}..main")]);
    assert_eq!(landed, "next");
    assert!(told(&fx, agent).is_empty());
}

/// A `pre_merge` hook is stopped with its children once it has run for
/// `worktree.hook_timeout`, and main stays.
#[test]
fn a_pre_merge_hook_is_stopped_at_the_hook_timeout() {
    let fx = Fixture::with_hooks(1_000, ENDLESS_MERGE, "", &[]);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("one", false)));
    let wt = fx.path("one");
    fs::write(wt.join("one"), "x\n").unwrap();
    git(&wt, &["add", "one"]);
    git(&wt, &["commit", "-q", "-m", "one"]);
    let main = git(&fx.root, &["rev-parse", "main"]);

    let failed = failure(app.act(merge_into_base(fx.worktree("one"))));
    assert_eq!(failed.stage, WorktreeStage::Timeout, "{failed:?}");
    let hook = wait_for_pid("the hook", &fx.dir.join("merge.pid"));
    let child = wait_for_pid("the hook's child", &fx.dir.join("child.pid"));
    wait_until("the hook and its child to stop", || {
        !alive(hook) && !alive(child)
    });
    assert_eq!(git(&fx.root, &["rev-parse", "main"]), main);
    assert_untouched(&fx, "one");
}

/// `worktree.hook_timeout` limits chasm's hooks, not the git of a merge: a
/// rebase that takes longer goes through.
#[test]
fn a_merges_rebase_may_outlast_the_hook_timeout() {
    let fx = Fixture::with_hooks(100, "", "", &[]);
    git(&fx.root, &["config", "user.name", "t"]);
    git(&fx.root, &["config", "user.email", "t@t"]);
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("one", false)));
    let wt = fx.path("one");
    fs::write(wt.join("one"), "x\n").unwrap();
    git(&wt, &["add", "one"]);
    git(&wt, &["commit", "-q", "-m", "one"]);
    git(
        &fx.root,
        &["commit", "-q", "--allow-empty", "-m", "main moved"],
    );
    let ran = fx.dir.join("pre-rebase.ran");
    link_script(
        &fx.root.join(".git/hooks/pre-rebase"),
        &format!("#!/bin/sh\nsleep 0.4\necho > '{}'\n", ran.display()),
    );

    let result = app.act(merge_into_base(fx.worktree("one")));
    assert!(
        matches!(
            result,
            ActResult::Done {
                created: Some(Created::Merged { rebased: true, .. }),
                ..
            }
        ),
        "{result:?}"
    );
    assert!(ran.exists(), "the slow rebase ran");
}

/// A merge the app asks for while another into the same branch runs waits
/// its turn. The connection's other actions go on, its worktree isn't held
/// meanwhile, and at its turn it merges what is there then, onto what the
/// first left.
#[test]
fn a_merge_the_app_asked_for_waits_its_turn() {
    let fx = Fixture::with_config(60_000, GATED_MERGE);
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    two_to_merge(&fx, &mut app);
    let first = chasm_client::new_action_id();
    app.client
        .act_with_id(first, merge_into_base(fx.worktree("one")));
    wait_for_pid("the hook", &fx.dir.join("merge.pid"));
    let queued = chasm_client::new_action_id();
    app.client
        .act_with_id(queued, merge_into_base(fx.worktree("next")));
    app.wait("it queues", |app| {
        matches!(merge_row(app, index, "next"),
            Some(chasm_protocol::MergeState::Queued { ahead }) if ahead == ["one"])
    });

    let rebased = app.act(rebase(fx.worktree("next")));
    assert!(matches!(rebased, ActResult::Done { .. }), "{rebased:?}");
    commit_file(&fx.path("next"), "late", "x\n");

    fs::write(fx.dir.join("release"), "").unwrap();
    let [first, queued] = app.acks([first, queued]);
    assert!(!was_rebased(first));
    assert!(was_rebased(queued));
    let landed = git(&fx.root, &["log", "-3", "--format=%s", "main"]);
    assert_eq!(landed, "late\nnext\none");
}

/// The app's merges, running and queued, go on without the app, which may
/// restart itself.
#[test]
fn a_queued_merge_the_app_asked_for_outlives_its_connection() {
    let fx = Fixture::with_config(60_000, GATED_MERGE);
    let mut observer = App::with_kind(&fx.live, ClientKind::Ctl);
    let index = observer.subscribe(Topic::Index {});
    two_to_merge(&fx, &mut observer);
    let app = App::new(&fx.live);
    app.client.act(merge_into_base(fx.worktree("one")));
    wait_for_pid("the hook", &fx.dir.join("merge.pid"));
    app.client.act(merge_into_base(fx.worktree("next")));
    let queued = |app: &App| {
        matches!(
            merge_row(app, index, "next"),
            Some(chasm_protocol::MergeState::Queued { .. })
        )
    };
    observer.wait("it queues", queued);
    drop(app);
    std::thread::sleep(Duration::from_millis(500));
    fs::write(fx.dir.join("release"), "").unwrap();
    wait_until("both to land", || {
        git(&fx.root, &["log", "-2", "--format=%s", "main"]) == "next\none"
    });
}

/// Writes the git hook `name`, which says it runs in `<name>.pid` beside
/// the project and waits for `<name>.go`.
fn gate_git(fx: &Fixture, name: &str) {
    let dir = fx.dir.display();
    link_script(
        &fx.root.join(".git/hooks").join(name),
        &format!(
            "#!/bin/sh\necho $$ > '{dir}/{name}.pid'\n\
             while [ -d '{dir}' ] && [ ! -e '{dir}/{name}.go' ]; do sleep 0.05; done\n"
        ),
    );
}

/// A command that goes away as main moves, or once it has, doesn't undo
/// the merge. Its agent hears of it with its next prompt, which nothing but
/// the user sends.
#[test]
fn a_merge_that_landed_without_its_command_is_told_with_the_next_prompt() {
    let fx = Fixture::with(60_000, "", &["### respond"]);
    let mut observer = App::new(&fx.live);
    let agent = two_to_merge(&fx, &mut observer);
    let received =
        || fs::read_to_string(fx.live.fake.path().join("received-0")).unwrap_or_default();
    wait_until("the agent's first turn", || {
        let live = fx.live.live_state(&agent.to_string());
        live.last_turn_end.is_some()
    });

    gate_git(&fx, "post-merge");
    let (one, _) = cli_merge(&fx, "one", Some(agent), true);
    wait_for_pid("main to move", &fx.dir.join("post-merge.pid"));
    drop(one);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(fx.dir.join("post-merge.go"), "").unwrap();
    wait_until("the note", || told(&fx, agent).len() == 1);
    let head = git(&fx.root, &["rev-parse", "--short=7", "main"]);
    assert_eq!(git(&fx.root, &["log", "-1", "--format=%s", "main"]), "one");
    let note = &told(&fx, agent)[0];
    assert!(
        note.contains(&format!("one was merged into main at {head} (1 commit)")),
        "{note}"
    );
    assert!(note.contains("the worktree wasn't removed"), "{note}");
    assert!(fx.path("one").exists());

    assert!(!received().contains("chasm-note"), "no turn starts for it");
    let sent = observer.act(Action::Send {
        attachments: Vec::new(),
        session: agent,
        text: "what happened?".into(),
        mode: SendMode::Queue,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    });
    done(&sent);
    wait_until("the next prompt", || received().contains("what happened?"));
    let received = received();
    assert_eq!(received.matches("<chasm-note>").count(), 1, "{received}");
    assert_eq!(
        received.matches("was merged into main").count(),
        1,
        "{received}"
    );
}

/// A rebase onto the worktree's base, as the app asks for one.
fn rebase(worktree: WorktreeRef) -> Action {
    Action::RebaseWorktree {
        worktree,
        onto: None,
        from: None,
        set_aside: None,
    }
}

/// A merge into the worktree's base, as the app asks for one.
fn merge_into_base(worktree: WorktreeRef) -> Action {
    Action::MergeWorktree {
        worktree,
        wait: false,
        into: None,
        rebase: Some(true),
        no_verify: false,
        from: None,
        remove: false,
        rebase_busy: false,
    }
}

/// A worktree `own` a commit ahead of main, with an agent that plays
/// `script` up to `state`.
fn busy_worktree(fx: &Fixture, app: &mut App, state: WorktreeAgentState) -> SessionId {
    git(&fx.root, &["config", "user.name", "t"]);
    git(&fx.root, &["config", "user.email", "t@t"]);
    let mut create = fx.create("own", true);
    if let Action::CreateWorktree { prompt, .. } = &mut create {
        *prompt = Some("one".into());
    }
    let (_, session) = created(&app.act(create));
    let deadline = Instant::now() + Duration::from_secs(20);
    while agent_state(fx, app) != Some(state) {
        assert!(Instant::now() < deadline, "the agent never got there");
        std::thread::sleep(Duration::from_millis(50));
    }
    commit_file(&fx.path("own"), "own", "x\n");
    session.expect("an agent")
}

fn agent_state(fx: &Fixture, app: &mut App) -> Option<WorktreeAgentState> {
    let inspection = inspect(app, fx.worktree("own"));
    inspection.agents.first().map(|a| a.state)
}

fn commit_file(dir: &Path, file: &str, text: &str) {
    fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", file]);
}

/// [`merge_into_base`] of `own`, changed by `with`.
fn merge_own(
    fx: &Fixture,
    with: impl FnOnce(&mut Option<SessionId>, &mut bool, &mut bool),
) -> Action {
    let mut action = merge_into_base(fx.worktree("own"));
    if let Action::MergeWorktree {
        from,
        remove,
        rebase_busy,
        ..
    } = &mut action
    {
        with(from, remove, rebase_busy);
    }
    action
}

/// The branch a merge refused for a busy agent has to be rebased onto, if
/// agreeing to that lets it through.
fn asks(result: ActResult, session: SessionId) -> Option<String> {
    match result {
        ActResult::Rejected {
            reason: Rejection::Busy {
                agent: Some(agent), ..
            },
        } => {
            assert_eq!(agent.session, session);
            agent.rebase_onto
        }
        other => panic!("not busy: {other:?}"),
    }
}

fn was_rebased(result: ActResult) -> bool {
    match result {
        ActResult::Done {
            created:
                Some(Created::Merged {
                    moved: true,
                    rebased,
                    ..
                }),
            ..
        } => rebased,
        other => panic!("not merged: {other:?}"),
    }
}

/// While an agent works, the user's merge goes ahead without a question if
/// it needs no rebase, and asks if it does. One that removes the worktree
/// next, or that another agent asks for, stays refused.
#[test]
fn a_worktree_merges_while_its_agent_works() {
    let script = mid_turn();
    let fx = Fixture::with_scripts(30_000, &[&script]);
    let mut app = App::new(&fx.live);
    let agent = busy_worktree(&fx, &mut app, WorktreeAgentState::Working {});
    let wt = fx.path("own");
    let head = |dir: &Path| git(dir, &["rev-parse", "HEAD"]);
    let (own, main) = (head(&wt), head(&fx.root));

    let removing = app.act(merge_own(&fx, |_, remove, busy| {
        (*remove, *busy) = (true, true)
    }));
    assert_eq!(asks(removing, agent), None);
    let other = SessionId(ulid::Ulid::generate());
    let asked = app.act(merge_own(&fx, |from, _, busy| {
        (*from, *busy) = (Some(other), true)
    }));
    assert_eq!(asks(asked, agent), None);
    assert_eq!(head(&fx.root), main);

    assert!(!was_rebased(app.act(merge_own(&fx, |_, _, _| {}))));
    assert_eq!((head(&wt), head(&fx.root)), (own.clone(), own));

    // Behind its base, it asks, and nothing moves until the user agrees.
    commit_file(&wt, "more", "x\n");
    commit_file(&fx.root, "ours", "x\n");
    let (own, main) = (head(&wt), head(&fx.root));
    let asked = app.act(merge_own(&fx, |_, _, _| {}));
    assert_eq!(asks(asked, agent).as_deref(), Some("main"));
    assert_eq!((head(&wt), head(&fx.root)), (own.clone(), main.clone()));

    // Agreeing doesn't put what isn't committed at risk.
    fs::write(wt.join("README"), "edited\n").unwrap();
    let dirty = failure(app.act(merge_own(&fx, |_, _, busy| *busy = true)));
    assert!(dirty.message.contains("uncommitted changes (README)"));
    assert_eq!(fs::read_to_string(wt.join("README")).unwrap(), "edited\n");
    assert_eq!((head(&wt), head(&fx.root)), (own, main));
    git(&wt, &["checkout", "-q", "README"]);

    assert!(was_rebased(
        app.act(merge_own(&fx, |_, _, busy| *busy = true))
    ));
    assert_eq!(head(&wt), head(&fx.root));
    assert_eq!(
        agent_state(&fx, &mut app),
        Some(WorktreeAgentState::Working {}),
        "its turn goes on"
    );
}

/// While a merge's hooks run beside a working agent, the agent's own merge
/// is refused and its prompts wait. A base that moved by then asks rather
/// than rebase, though the merge needed none when it started.
#[test]
fn a_base_that_moves_under_a_merge_beside_a_working_agent_asks() {
    let script = mid_turn();
    let fx = Fixture::with(30_000, GATED_MERGE, &[&script]);
    let mut app = App::new(&fx.live);
    let agent = busy_worktree(&fx, &mut app, WorktreeAgentState::Working {});
    let own = git(&fx.path("own"), &["rev-parse", "HEAD"]);
    let id = chasm_client::new_action_id();
    app.client.act_with_id(id, merge_own(&fx, |_, _, _| {}));
    wait_for_pid("the hook", &fx.dir.join("merge.pid"));

    let (mut cli, theirs) = cli_merge(&fx, "own", Some(agent), true);
    assert_eq!(
        cli.ack(theirs),
        ActResult::Rejected {
            reason: Rejection::WorktreeBusy {}
        }
    );
    let sent = chasm_client::new_action_id();
    let prompt = Action::Send {
        attachments: Vec::new(),
        session: agent,
        text: "and then?".into(),
        mode: SendMode::Steer,
        consumes_draft_rev: None,
        from: None,
        no_report: false,
    };
    done(&app.act_as(sent, prompt));
    let status = || -> String {
        let query = "SELECT status FROM prompts WHERE action_id = ?1";
        (fx.live.env.db())
            .query_row(query, [sent.to_string()], |r| r.get(0))
            .unwrap()
    };
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(status(), "queued");

    commit_file(&fx.root, "ours", "x\n");
    let main = git(&fx.root, &["rev-parse", "HEAD"]);
    fs::write(fx.dir.join("release"), "").unwrap();
    assert_eq!(asks(app.ack(id), agent).as_deref(), Some("main"));
    assert_eq!(git(&fx.path("own"), &["rev-parse", "HEAD"]), own);
    assert_eq!(git(&fx.root, &["rev-parse", "HEAD"]), main);
    wait_until("the prompt to go out", || status() != "queued");
}

pub(crate) fn begin_manual_removal(app: &mut App, worktree: WorktreeRef) -> ActionId {
    let token = inspect(app, worktree.clone()).token.unwrap();
    let op = chasm_client::new_action_id();
    app.client
        .act_with_id(op, remove_with_branch(worktree, token));
    op
}

fn remove_with_branch(worktree: WorktreeRef, token: String) -> Action {
    Action::RemoveWorktree {
        worktree,
        token,
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
    }
}

/// Removals in one project run at the same time: one waiting in its hook
/// holds up no other, nor does one that fails, and each branch asked to go
/// goes with its commits kept, also those that several of them share.
#[test]
fn removals_in_one_project_run_together() {
    const HOOKS: &str = r#"
pre_remove:
  - |
    case "$CHASM_HANDLE" in
      fail-*) exit 3 ;;
      hold-*)
        echo $$ > "$CHASM_PROJECT_ROOT/../remove.pid"
        while [ -d "$CHASM_PROJECT_ROOT/.." ] && [ ! -e "$CHASM_PROJECT_ROOT/../release" ]; do sleep 0.05; done ;;
    esac
"#;
    let fx = Fixture::with_hooks(30_000, HOOKS, "", &[]);
    let mut app = App::new(&fx.live);
    for name in ["fail-a", "hold-b", "base-c", "on-c", "apart"] {
        created(&app.act(fx.create(name, false)));
    }
    let commit = |name: &str, text: &str| {
        let at = fx.path(name);
        git(&at, &["commit", "-q", "--allow-empty", "-m", text]);
        git(&at, &["rev-parse", "HEAD"])
    };
    commit("base-c", "shared");
    git(&fx.path("on-c"), &["reset", "-q", "--hard", "base-c"]);
    let stacked = commit("on-c", "on top");
    let apart = commit("apart", "its own");

    // In its hook before the others start.
    let held = begin_manual_removal(&mut app, fx.worktree("hold-b"));
    wait_for_pid("the held removal's hook", &fx.dir.join("remove.pid"));
    let [failing, base, on_top, alone] = ["fail-a", "base-c", "on-c", "apart"]
        .map(|name| {
            let worktree = fx.worktree(name);
            (inspect(&mut app, worktree.clone()).token.unwrap(), worktree)
        })
        .map(|(token, worktree)| {
            let op = chasm_client::new_action_id();
            app.client
                .act_with_id(op, remove_with_branch(worktree, token));
            op
        });
    let [base, on_top, alone, failing] = app.acks([base, on_top, alone, failing]);
    for (result, name) in [(base, "base-c"), (on_top, "on-c"), (alone, "apart")] {
        match &result {
            ActResult::Done {
                created: Some(Created::Removed { branch, .. }),
                ..
            } => assert_eq!(*branch, RemovedBranch::Deleted { name: name.into() }),
            other => panic!("{name}: {other:?}"),
        }
        assert!(!fx.path(name).exists());
    }
    let failed = failure(failing);
    assert_eq!(
        (failed.stage, failed.exit_code),
        (WorktreeStage::Hook, Some(3))
    );
    assert!(fx.path("fail-a").exists());
    assert!(fx.path("hold-b").exists(), "still in its hook");
    fs::write(fx.dir.join("release"), "").unwrap();
    removed(&app.ack(held));

    assert_eq!(fx.snapshot_refs().len(), 4, "the failed one's is dropped");
    let restore = |app: &mut App, name: &str| {
        let refs = fx.snapshot_refs();
        let of = format!("refs/chasm/removed/{name}-");
        let snapshot = refs.iter().find(|r| r.starts_with(&of)).unwrap();
        created(&app.act(Action::RestoreWorktree {
            project: fx.project.clone(),
            snapshot: snapshot.clone(),
        }));
        let at = fx.path(name);
        assert_eq!(git(&at, &["branch", "--show-current"]), name);
        git(&at, &["rev-parse", "HEAD"])
    };
    assert_eq!(restore(&mut app, "on-c"), stacked);
    assert_eq!(restore(&mut app, "apart"), apart);
}

#[test]
fn remove_anyway_is_bound_to_the_failed_manual_attempt_and_runs_later_hooks() {
    let fx = Fixture::with_hooks(
        30_000,
        "pre_remove: ['echo first', 'exit 7', 'echo last']",
        "",
        &[],
    );
    let mut app = App::new(&fx.live);
    created(&app.act(fx.create("manual", false)));
    let op = begin_manual_removal(&mut app, fx.worktree("manual"));
    assert_eq!(failure(app.ack(op)).stage, WorktreeStage::Hook);
    let attempt = chasm_client::new_action_id();
    app.client
        .act_with_id(attempt, Action::RetryWorktreeOp { op, attempt: op });
    assert_eq!(failure(app.ack(attempt)).exit_code, Some(7));
    assert!(matches!(
        app.act(Action::RemoveAnyway { op, attempt: op }),
        ActResult::Rejected {
            reason: Rejection::AlreadyResolved {}
        }
    ));
    removed(&app.act(Action::RemoveAnyway { op, attempt }));
    assert!(!fx.path("manual").exists());
    assert_eq!(fx.calls().iter().filter(|c| c[0] == "exit 7").count(), 2);
    assert_eq!(
        fx.calls().iter().filter(|c| c[0] == "echo first").count(),
        2
    );
    assert!(fx.calls().iter().any(|c| c[0] == "echo last"));
}

#[test]
fn create_uses_the_starting_directory_before_side_effects() {
    let fx = Fixture::new(30_000);
    let mut app = App::new(&fx.live);
    let nested = fx.root.join("pkg");
    fs::create_dir(&nested).unwrap();
    let file = nested.join(".chasm.yaml");
    fs::write(&file,"worktree: {hooks: {post_create: ['test \"$CHASM_CONFIG_DIR\" = \"$CHASM_WORKTREE/pkg\"']}}").unwrap();
    git(&fx.root, &["add", "-A"]);
    git(&fx.root, &["commit", "-qm", "package"]);
    let mut action = fx.create("scoped", false);
    if let Action::CreateWorktree { start, .. } = &mut action {
        *start = Some(nested.display().to_string())
    }
    fs::write(&file, "worktree: {prefix: bad}").unwrap();
    let failed = failure(app.act(action.clone()));
    assert_eq!(failed.stage, WorktreeStage::Plan);
    assert!(!fx.path("scoped").exists() && fx.calls().is_empty());
    git(&fx.root, &["restore", "pkg/.chasm.yaml"]);
    created(&app.act(action));
    assert_eq!(
        fx.calls()[0][1],
        fx.path("scoped").join("pkg").display().to_string()
    );
}

const GITHUB_REMOTE: &str = "git@github.com:acme/widget.git";

/// `name`'s create, for issue `number`.
fn create_for(fx: &Fixture, name: &str, number: u64) -> Action {
    let mut create = fx.create(name, false);
    if let Action::CreateWorktree { issue, .. } = &mut create {
        *issue = Some(number);
    }
    create
}

/// The issue the index says the worktree `handle` is for.
fn issue_of(fx: &Fixture, app: &App, index: TopicHandle, handle: &str) -> Option<u64> {
    let path = fx.path(handle);
    index_rows(app, index)
        .into_iter()
        .find_map(|r| match r {
            Row::Worktree(w) if Path::new(&w.path) == path => Some(w.issue),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{handle} isn't listed"))
}

/// The worktree and issue of each stored link.
fn issue_links(fx: &Fixture) -> Vec<(PathBuf, i64)> {
    let db = fx.live.env.db();
    let mut stmt = db
        .prepare("SELECT path, number FROM github_issue_worktrees ORDER BY path")
        .unwrap();
    stmt.query_map([], |r| {
        Ok((PathBuf::from(r.get::<_, String>(0)?), r.get(1)?))
    })
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn remove(app: &mut App, worktree: WorktreeRef) -> String {
    let shown = inspect(app, worktree.clone());
    let result = app.act(Action::RemoveWorktree {
        worktree,
        token: shown.token.unwrap(),
        delete_branch: true,
        policy: RemovalPolicy::Manual {},
    });
    match result {
        ActResult::Done {
            created: Some(Created::Removed { snapshot, .. }),
            ..
        } => snapshot,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_worktree_remembers_its_issue_until_removed_and_again_when_restored() {
    let mut fx = Fixture::on_github(30_000);
    {
        let mut app = App::new(&fx.live);
        let index = app.subscribe(Topic::Index {});
        created(&app.act(create_for(&fx, "topic", 7)));
        assert_eq!(issue_of(&fx, &app, index, "topic"), Some(7));
        assert_eq!(issue_links(&fx), [(fx.path("topic"), 7)]);
    }
    fx.live.kill9();
    fx.live.start();
    let mut app = App::new(&fx.live);
    let index = app.subscribe(Topic::Index {});
    let path = fx.path("topic");
    app.wait("the worktree and its issue", |app| {
        indexed(app, index, &path.to_string_lossy())
            && issue_of(&fx, app, index, "topic") == Some(7)
    });

    let snapshot = remove(&mut app, fx.worktree("topic"));
    assert_eq!(issue_links(&fx), []);
    // Another worktree at the same path is for nothing.
    created(&app.act(fx.create("topic", false)));
    assert_eq!(issue_of(&fx, &app, index, "topic"), None);
    assert_eq!(issue_links(&fx), []);
    remove(&mut app, fx.worktree("topic"));

    // The removed one brought back is the same work.
    let (back, _) = created(&app.act(Action::RestoreWorktree {
        project: fx.project.clone(),
        snapshot,
    }));
    assert_eq!(Path::new(&back), path);
    assert_eq!(issue_of(&fx, &app, index, "topic"), Some(7));
    assert_eq!(issue_links(&fx), [(path.clone(), 7)]);

    // Removed with git, it forgets it too.
    let dir = path.to_str().unwrap();
    git(&fx.root, &["worktree", "remove", dir]);
    app.wait("the worktree gone", |app| !indexed(app, index, dir));
    wait_until("its issue forgotten", || issue_links(&fx).is_empty());
    git(&fx.root, &["worktree", "add", "-q", dir, "topic"]);
    app.wait("the new worktree", |app| indexed(app, index, dir));
    assert_eq!(issue_of(&fx, &app, index, "topic"), None);
}
