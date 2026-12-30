//! Tests for batched merge trains (`worktree.batch_merge: true`): stacking
//! and verifying waiting branches in a scratch worktree, board progress,
//! bisection, clash attribution, non-code failures, hook-moved HEAD fallback,
//! live-change re-verification, eligibility boundaries, and chasmd restart.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use chasm_client::TopicHandle;
use chasm_client::ctl::{Request as Ctl, Response};
use chasm_model::{ActionId, SessionId};
use chasm_protocol::{
    ActResult, Action, ClientKind, Created, MergeState, ProjectId, Rejection, Row, Topic,
    WorktreeMergeRow, WorktreeRef,
};
use support::app::App;
use support::live::{Live, link_script};
use support::wait_until;

use crate::support;
use crate::worktrees::index_rows;

struct TrainFixture {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    root: PathBuf,
    live: Live,
    project: ProjectId,
}

impl TrainFixture {
    fn new(pre_merge_script: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let dir = fs::canonicalize(tmp.path()).unwrap();
        let root = dir.join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "t"]);
        git(&root, &["config", "user.email", "t@t"]);

        let hook = dir.join("pre-merge.sh");
        link_script(&hook, pre_merge_script);
        fs::write(
            root.join(".chasm.yaml"),
            format!(
                "worktree:\n  batch_merge: true\n  hooks:\n    pre_merge:\n      - '{}'\n",
                hook.display()
            ),
        )
        .unwrap();
        fs::write(root.join("README"), "init\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);

        let live = Live::with_config(
            &[],
            &[
                (chasm_codex::launch::BIN_ENV, "/nonexistent/codex"),
                (chasm_daemon::publish::pr::GH_BIN_ENV, "/nonexistent/gh"),
            ],
            "terminal: { shell: /bin/sh }\nworktree: { hook_timeout: 30s }\n",
        );
        let project = match live.ctl(Ctl::ProjectAdd {
            path: root.clone(),
            name: None,
        }) {
            Response::ProjectAdded { project_id, .. } => ProjectId(project_id),
            other => panic!("add project failed: {other:?}"),
        };
        Self {
            _tmp: tmp,
            dir,
            root,
            live,
            project,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join("repo__worktrees").join(name)
    }

    fn worktree(&self, name: &str) -> WorktreeRef {
        WorktreeRef {
            project: self.project.clone(),
            path: self.path(name).to_string_lossy().into_owned(),
        }
    }

    fn create(&self, app: &mut App, name: &str, with_agent: bool) -> Option<SessionId> {
        let res = app.act(Action::CreateWorktree {
            start: None,
            project: self.project.clone(),
            name: name.into(),
            base: Some("main".into()),
            pr: None,
            prompt: None,
            attachments: Vec::new(),
            agent: with_agent,
            harness: chasm_model::Harness::Claude,
            from: None,
            model: None,
            effort: None,
            issue: None,
            issue_title: None,
            mode: None,
            last_picked: false,
        });
        match res {
            ActResult::Done {
                created: Some(Created::Worktree { session, .. }),
                ..
            } => session,
            other => panic!("create {name} failed: {other:?}"),
        }
    }

    fn cli_merge(
        &self,
        name: &str,
        from: Option<SessionId>,
        rebase: Option<bool>,
        no_verify: bool,
    ) -> (App, ActionId) {
        let cli = App::with_kind(&self.live, ClientKind::Ctl);
        let id = chasm_client::new_action_id();
        cli.client.act_with_id(
            id,
            Action::MergeWorktree {
                worktree: self.worktree(name),
                wait: true,
                into: None,
                rebase,
                no_verify,
                from,
                remove: false,
                rebase_busy: false,
            },
        );
        (cli, id)
    }

    fn hook_calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("hook.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn commit_file(dir: &Path, file: &str, content: &str, msg: &str) {
    fs::write(dir.join(file), content).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", msg]);
}

fn merge_row(app: &App, index: TopicHandle, branch: &str) -> Option<WorktreeMergeRow> {
    index_rows(app, index).into_iter().find_map(|r| match r {
        Row::WorktreeMerge(m) if m.branch == branch => Some(m),
        _ => None,
    })
}

fn touch(path: &Path) {
    fs::write(path, "1\n").unwrap();
}

/// With `batch_merge: true`, branches waiting behind an active merge are
/// stacked and verified once in a hidden scratch worktree, shown as running
/// together on the board, and landed in queue order with synced worktrees.
#[test]
fn batch_merge_checks_and_lands_waiting_branches_together() {
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
echo "branches=${CHASM_MERGE_BRANCHES:-$CHASM_BRANCH} cwd=$CHASM_WORKTREE" >> "$dir/hook.log"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  echo "holding lead"
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
fi
if [ -n "${CHASM_MERGE_BRANCHES:-}" ]; then
  echo "checking train: $CHASM_MERGE_BRANCHES"
  touch "$dir/train.started"
  while [ -d "$dir" ] && [ ! -e "$dir/train.go" ]; do sleep 0.05; done
fi
"#;
    let fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", true);
    for name in ["b1", "b2", "b3"] {
        fx.create(&mut observer, name, false);
    }
    for name in ["lead", "b1", "b2", "b3"] {
        commit_file(&fx.path(name), name, name, name);
    }

    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead hook started", || fx.dir.join("lead.started").exists());

    // Queue b1, b2, b3 while lead holds the target.
    let (b1, b1_id) = fx.cli_merge("b1", agent, Some(true), false);
    observer.wait("b1 queued", |app| {
        matches!(
            merge_row(app, index, "b1").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (b2, b2_id) = fx.cli_merge("b2", agent, Some(true), false);
    observer.wait("b2 queued", |app| {
        matches!(
            merge_row(app, index, "b2").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (b3, b3_id) = fx.cli_merge("b3", agent, Some(true), false);
    observer.wait("b3 queued", |app| {
        matches!(
            merge_row(app, index, "b3").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });

    // Release lead: b1, b2, b3 form a single train.
    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    wait_until("train hook started", || {
        fx.dir.join("train.started").exists()
    });

    // All three members show Running together on the board with the live hook.
    observer.wait("all three running together", |app| {
        ["b1", "b2", "b3"].iter().all(|b| {
            merge_row(app, index, b).is_some_and(|m| {
                matches!(
                    &m.state,
                    MergeState::Running { hook: Some(h), .. }
                        if h.line.as_deref() == Some("checking train: b1 b2 b3")
                )
            })
        })
    });

    // Scratch worktree is hidden from catalog worktree listings while active.
    let listed = chasm_catalog::list_worktrees(
        &chasm_catalog::Tools::inherit(),
        &chasm_catalog::Project {
            root: fx.root.clone(),
            git_dir: fx.root.join(".git"),
        },
    )
    .unwrap();
    assert!(
        !listed
            .iter()
            .any(|w| w.path.to_string_lossy().contains("merge-train")),
        "scratch worktree must be hidden: {listed:?}"
    );

    touch(&fx.dir.join("train.go"));
    for (name, mut cli, id) in [("b1", b1, b1_id), ("b2", b2, b2_id), ("b3", b3, b3_id)] {
        match cli.ack(id) {
            ActResult::Done {
                created:
                    Some(Created::Merged {
                        branch,
                        into,
                        moved: true,
                        commits: Some(1),
                        rebased: true,
                    }),
                ..
            } => {
                assert_eq!(branch, name);
                assert_eq!(into, "main");
            }
            other => panic!("{name} did not merge cleanly: {other:?}"),
        }
        // Member's worktree is synced to its landed commit, an ancestor of main.
        let wt_head = git(&fx.path(name), &["rev-parse", "HEAD"]);
        let ok = Command::new("git")
            .current_dir(&fx.root)
            .args(["merge-base", "--is-ancestor", &wt_head, "main"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "{name}'s HEAD {wt_head} must be an ancestor of main");
        assert_eq!(
            git(&fx.path(name), &["symbolic-ref", "--short", "HEAD"]),
            name
        );
        assert_eq!(git(&fx.path(name), &["status", "--porcelain"]), "");
    }

    // Queue order preserved: lead, b1, b2, b3.
    assert_eq!(
        git(&fx.root, &["log", "-4", "--format=%s", "main"]),
        "b3\nb2\nb1\nlead"
    );
    // Hook ran once for lead and once for the entire [b1, b2, b3] train!
    let calls = fx.hook_calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[1].starts_with("branches=b1 b2 b3 "), "{calls:?}");
    assert!(calls[1].contains(".repo-merge-train-main"), "{calls:?}");
    // Scratch worktree cleaned up after train ends.
    assert!(!fx.dir.join(".repo-merge-train-main").exists());
}

/// When a middle branch fails checks in a 4-branch train, bisection finds
/// only that branch, gives it its own check output, and lands the other 3.
#[test]
fn batch_merge_bisects_failing_middle_branch_and_lands_the_rest() {
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
  exit 0
fi
if [ -f FAIL_ME ]; then
  echo "broken: FAIL_ME found" >&2
  exit 1
fi
"#;
    let fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", true);
    for name in ["b1", "b2", "b3", "b4"] {
        fx.create(&mut observer, name, false);
    }
    commit_file(&fx.path("lead"), "lead", "ok", "lead");
    commit_file(&fx.path("b1"), "b1", "ok", "b1");
    commit_file(&fx.path("b2"), "FAIL_ME", "bad", "b2");
    commit_file(&fx.path("b3"), "b3", "ok", "b3");
    commit_file(&fx.path("b4"), "b4", "ok", "b4");

    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead started", || fx.dir.join("lead.started").exists());

    let queue = |observer: &mut App, name: &str| {
        let res = fx.cli_merge(name, agent, Some(true), false);
        observer.wait("queued", |app| {
            matches!(
                merge_row(app, index, name).map(|m| m.state),
                Some(MergeState::Queued { .. })
            )
        });
        res
    };
    let (mut b1, b1_id) = queue(&mut observer, "b1");
    let (mut b2, b2_id) = queue(&mut observer, "b2");
    let (mut b3, b3_id) = queue(&mut observer, "b3");
    let (mut b4, b4_id) = queue(&mut observer, "b4");

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    assert!(matches!(b1.ack(b1_id), ActResult::Done { .. }));
    match b2.ack(b2_id) {
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(f),
        } => {
            assert!(f.output.contains("broken: FAIL_ME found"), "{f:?}");
        }
        other => panic!("b2 should fail with check output: {other:?}"),
    }
    assert!(matches!(b3.ack(b3_id), ActResult::Done { .. }));
    assert!(matches!(b4.ack(b4_id), ActResult::Done { .. }));

    assert_eq!(
        git(&fx.root, &["log", "-4", "--format=%s", "main"]),
        "b4\nb3\nb1\nlead"
    );
    // Only b2 has a Failed row on the board; b1, b3, b4 are Landed.
    observer.wait("only b2 failed on board", |app| {
        matches!(
            merge_row(app, index, "b2").map(|m| m.state),
            Some(MergeState::Failed(_))
        ) && ["b1", "b3", "b4"].iter().all(|b| {
            matches!(
                merge_row(app, index, b).map(|m| m.state),
                Some(MergeState::Landed { .. })
            )
        })
    });
}

/// If two branches each pass on their own and fail only together, the earlier
/// branch lands and the later branch is told which branch it clashes with.
#[test]
fn batch_merge_reports_which_branch_an_incompatible_pair_clashes_with() {
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
  exit 0
fi
if [ -f flag_a ] && [ -f flag_c ]; then
  echo "clash: flag_a conflicts semantically with flag_c" >&2
  exit 1
fi
"#;
    let fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", true);
    for name in ["alpha", "mid", "gamma"] {
        fx.create(&mut observer, name, false);
    }
    commit_file(&fx.path("lead"), "lead", "ok", "lead");
    commit_file(&fx.path("alpha"), "flag_a", "a", "alpha");
    commit_file(&fx.path("mid"), "mid", "m", "mid");
    commit_file(&fx.path("gamma"), "flag_c", "c", "gamma");

    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead started", || fx.dir.join("lead.started").exists());

    let queue = |observer: &mut App, name: &str| {
        let res = fx.cli_merge(name, agent, Some(true), false);
        observer.wait("queued", |app| {
            matches!(
                merge_row(app, index, name).map(|m| m.state),
                Some(MergeState::Queued { .. })
            )
        });
        res
    };
    let (mut alpha, alpha_id) = queue(&mut observer, "alpha");
    let (mut mid, mid_id) = queue(&mut observer, "mid");
    let (mut gamma, gamma_id) = queue(&mut observer, "gamma");

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    assert!(matches!(alpha.ack(alpha_id), ActResult::Done { .. }));
    assert!(matches!(mid.ack(mid_id), ActResult::Done { .. }));
    match gamma.ack(gamma_id) {
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(f),
        } => {
            assert!(
                f.message.contains("combined with alpha"),
                "must name alpha as the clashing branch: {}",
                f.message
            );
            assert!(
                f.output
                    .contains("clash: flag_a conflicts semantically with flag_c"),
                "{f:?}"
            );
        }
        other => panic!("gamma should fail naming alpha: {other:?}"),
    }
    assert_eq!(
        git(&fx.root, &["log", "-3", "--format=%s", "main"]),
        "mid\nalpha\nlead"
    );
}

/// A non-code failure (worker unreachable / exit 125 / NOT CHECKED) does not
/// bisect and puts no code-failure blame row on the board for any branch.
#[test]
fn batch_merge_non_code_failure_blames_nobody() {
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
echo "call:${CHASM_MERGE_BRANCHES:-$CHASM_BRANCH}" >> "$dir/hook.log"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
  exit 0
fi
echo "route-check: NOT CHECKED: cachy is unreachable" >&2
exit 125
"#;
    let fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", true);
    for name in ["b1", "b2"] {
        fx.create(&mut observer, name, false);
    }
    for name in ["lead", "b1", "b2"] {
        commit_file(&fx.path(name), name, name, name);
    }

    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead started", || fx.dir.join("lead.started").exists());

    let (mut b1, b1_id) = fx.cli_merge("b1", agent, Some(true), false);
    observer.wait("b1 queued", |app| {
        matches!(
            merge_row(app, index, "b1").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (mut b2, b2_id) = fx.cli_merge("b2", agent, Some(true), false);
    observer.wait("b2 queued", |app| {
        matches!(
            merge_row(app, index, "b2").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    assert!(matches!(
        b1.ack(b1_id),
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(_)
        }
    ));
    assert!(matches!(
        b2.ack(b2_id),
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(_)
        }
    ));

    // Only 2 hook invocations total (lead + 1 batch attempt; zero bisection).
    assert_eq!(fx.hook_calls(), ["call:lead", "call:b1 b2"]);
    // Neither b1 nor b2 landed, and neither has a Failed blame row on the board.
    assert_eq!(git(&fx.root, &["log", "-1", "--format=%s", "main"]), "lead");
    observer.wait("no blame rows on board", |app| {
        merge_row(app, index, "b1").is_none() && merge_row(app, index, "b2").is_none()
    });
}

/// If a `pre_merge` hook commits (moves `HEAD`), the train falls back to
/// merging one branch at a time without losing work or looping.
#[test]
fn batch_merge_falls_back_to_serial_when_hook_moves_head() {
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
echo "call:${CHASM_MERGE_BRANCHES:-$CHASM_BRANCH}" >> "$dir/hook.log"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
  exit 0
fi
stamp="gen-$CHASM_BRANCH"
if [ ! -f "$stamp" ]; then
  echo generated > "$stamp"
  git add "$stamp"
  git -c user.name=t -c user.email=t@t commit -qm "hook-$CHASM_BRANCH"
fi
"#;
    let fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", false);
    for name in ["b1", "b2"] {
        fx.create(&mut observer, name, false);
    }
    for name in ["lead", "b1", "b2"] {
        commit_file(&fx.path(name), name, name, name);
    }

    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead started", || fx.dir.join("lead.started").exists());

    let (mut b1, b1_id) = fx.cli_merge("b1", agent, Some(true), false);
    observer.wait("b1 queued", |app| {
        matches!(
            merge_row(app, index, "b1").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (mut b2, b2_id) = fx.cli_merge("b2", agent, Some(true), false);
    observer.wait("b2 queued", |app| {
        matches!(
            merge_row(app, index, "b2").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    assert!(matches!(b1.ack(b1_id), ActResult::Done { .. }));
    assert!(matches!(b2.ack(b2_id), ActResult::Done { .. }));

    // Batch tried once, saw MovedHead, then fell back to serial b1 then b2.
    assert_eq!(
        fx.hook_calls(),
        ["call:lead", "call:b1 b2", "call:b1", "call:b2"]
    );
    assert_eq!(
        git(&fx.root, &["log", "-5", "--format=%s", "main"]),
        "hook-b2\nb2\nhook-b1\nb1\nlead"
    );
}

/// What lands is strictly what was checked: if target moves, a member gets
/// new commits, becomes dirty, is canceled, or conflicts within the stack,
/// the unchecked stack is never landed.
#[test]
fn batch_merge_never_lands_unchecked_work_under_concurrent_changes() {
    // Part 1: target moves externally + member gets new commits + member gets dirty.
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
n=$(wc -l < "$dir/hook.log" 2>/dev/null || echo 0)
echo "run:$n:${CHASM_MERGE_BRANCHES:-$CHASM_BRANCH}" >> "$dir/hook.log"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
  exit 0
fi
if [ "$n" -eq 1 ]; then
  # During the first train run of [clean, updated, dirty]:
  # 1) Advance main externally
  # 2) Add a new commit to `updated`
  # 3) Dirty a tracked file in `dirty`
  echo ext > "$CHASM_PROJECT_ROOT/ext"
  git -C "$CHASM_PROJECT_ROOT" add ext
  git -C "$CHASM_PROJECT_ROOT" -c user.name=t -c user.email=t@t commit -qm external
  wt_root="$(dirname "$CHASM_PROJECT_ROOT")/repo__worktrees"
  echo extra > "$wt_root/updated/extra"
  git -C "$wt_root/updated" add extra
  git -C "$wt_root/updated" -c user.name=t -c user.email=t@t commit -qm extra-commit
  echo dirty >> "$wt_root/dirty/dirty"
fi
"#;
    let fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", true);
    for name in ["clean", "updated", "dirty", "stacka", "stackconflict"] {
        fx.create(&mut observer, name, false);
    }
    commit_file(&fx.path("lead"), "lead", "1", "lead");
    commit_file(&fx.path("clean"), "clean", "1", "clean");
    commit_file(&fx.path("updated"), "updated", "1", "updated");
    commit_file(&fx.path("dirty"), "dirty", "1", "dirty");
    commit_file(&fx.path("stacka"), "shared", "from-a\n", "stacka");
    commit_file(
        &fx.path("stackconflict"),
        "shared",
        "from-conflict\n",
        "stackconflict",
    );

    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead started", || fx.dir.join("lead.started").exists());

    let queue = |observer: &mut App, name: &str| {
        let res = fx.cli_merge(name, agent, Some(true), false);
        observer.wait("queued", |app| {
            matches!(
                merge_row(app, index, name).map(|m| m.state),
                Some(MergeState::Queued { .. })
            )
        });
        res
    };
    let (mut clean, clean_id) = queue(&mut observer, "clean");
    let (mut updated, updated_id) = queue(&mut observer, "updated");
    let (mut dirty, dirty_id) = queue(&mut observer, "dirty");
    let (mut stacka, stacka_id) = queue(&mut observer, "stacka");
    let (mut stackconflict, stackconflict_id) = queue(&mut observer, "stackconflict");

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    assert!(matches!(clean.ack(clean_id), ActResult::Done { .. }));
    assert!(matches!(stacka.ack(stacka_id), ActResult::Done { .. }));
    // `dirty` rejected with uncommitted changes.
    match dirty.ack(dirty_id) {
        ActResult::Rejected {
            reason: Rejection::WorktreeFailed(f),
        } => assert!(f.message.contains("uncommitted changes"), "{f:?}"),
        other => panic!("dirty must be rejected: {other:?}"),
    }
    // `updated` was requeued and then checked & landed WITH `extra-commit`!
    assert!(matches!(updated.ack(updated_id), ActResult::Done { .. }));
    // `stackconflict` was deferred until `stacka` landed, then rejected with MergeConflict!
    assert_eq!(
        stackconflict.ack(stackconflict_id),
        ActResult::Rejected {
            reason: Rejection::MergeConflict {
                into: "main".into(),
                conflicts: vec!["shared".into()],
            }
        }
    );

    let log = git(&fx.root, &["log", "--format=%s", "main"]);
    assert!(log.contains("external"), "{log}");
    assert!(log.contains("clean"), "{log}");
    assert!(log.contains("extra-commit"), "{log}");
    assert!(log.contains("stacka"), "{log}");
    assert!(!log.contains("dirty"), "{log}");
    assert!(!log.contains("stackconflict"), "{log}");
}

/// Canceling a follower mid-train stops the running check, drops only the
/// canceled branch, and lands the remaining branch; restarting chasmd
/// halfway leaves every branch untouched and prunes the scratch worktree.
#[test]
fn batch_merge_handles_follower_cancel_eligibility_and_chasmd_restart() {
    let script = r#"#!/bin/sh
set -eu
dir="$(dirname "$CHASM_PROJECT_ROOT")"
echo "call:${CHASM_MERGE_BRANCHES:-$CHASM_BRANCH}" >> "$dir/hook.log"
if [ "$CHASM_BRANCH" = lead ] && [ -z "${CHASM_MERGE_BRANCHES:-}" ]; then
  touch "$dir/lead.started"
  while [ -d "$dir" ] && [ ! -e "$dir/lead.go" ]; do sleep 0.05; done
  exit 0
fi
if [ "${CHASM_MERGE_BRANCHES:-}" = "keep cancelme" ]; then
  touch "$dir/cancel_train.started"
  sleep 300
fi
if [ "${CHASM_MERGE_BRANCHES:-}" = "r1 r2" ]; then
  touch "$dir/restart_train.started"
  sleep 300
fi
"#;
    let mut fx = TrainFixture::new(script);
    let mut observer = App::new(&fx.live);
    let index = observer.subscribe(Topic::Index {});
    let agent = fx.create(&mut observer, "lead", true);
    for name in ["keep", "cancelme", "noverify", "r1", "r2"] {
        fx.create(&mut observer, name, false);
    }
    for name in ["lead", "keep", "cancelme", "noverify", "r1", "r2"] {
        commit_file(&fx.path(name), name, name, name);
    }

    // 1. Follower cancel + `--no-verify` stays out of the batch.
    let (mut lead, lead_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead started", || fx.dir.join("lead.started").exists());

    let (mut keep, keep_id) = fx.cli_merge("keep", agent, Some(true), false);
    observer.wait("keep queued", |app| {
        matches!(
            merge_row(app, index, "keep").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (cancelme, _) = fx.cli_merge("cancelme", agent, Some(true), false);
    observer.wait("cancelme queued", |app| {
        matches!(
            merge_row(app, index, "cancelme").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (mut noverify, noverify_id) = fx.cli_merge("noverify", agent, Some(true), true);
    observer.wait("noverify queued", |app| {
        matches!(
            merge_row(app, index, "noverify").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead.ack(lead_id), ActResult::Done { .. }));
    wait_until("cancel_train started", || {
        fx.dir.join("cancel_train.started").exists()
    });
    // Drop `cancelme` mid-hook: hook stops immediately, `keep` and `noverify` land.
    drop(cancelme);
    assert!(matches!(keep.ack(keep_id), ActResult::Done { .. }));
    assert!(matches!(noverify.ack(noverify_id), ActResult::Done { .. }));

    let log = git(&fx.root, &["log", "-3", "--format=%s", "main"]);
    assert_eq!(log, "noverify\nkeep\nlead");
    // `cancelme` was untouched.
    assert_eq!(git(&fx.path("cancelme"), &["status", "--porcelain"]), "");

    // 2. Restart chasmd halfway through a train [r1, r2]: member branches
    //    stay at their pre-train commits and reconcile removes the scratch worktree.
    let main_before = git(&fx.root, &["rev-parse", "main"]);
    let r1_before = git(&fx.path("r1"), &["rev-parse", "HEAD"]);
    let r2_before = git(&fx.path("r2"), &["rev-parse", "HEAD"]);

    let _ = fs::remove_file(fx.dir.join("lead.started"));
    let _ = fs::remove_file(fx.dir.join("lead.go"));
    commit_file(&fx.path("lead"), "lead_again", "2", "lead_again");
    let (mut lead2, lead2_id) = fx.cli_merge("lead", agent, Some(true), false);
    wait_until("lead2 started", || fx.dir.join("lead.started").exists());

    let (_r1, _) = fx.cli_merge("r1", agent, Some(true), false);
    observer.wait("r1 queued", |app| {
        matches!(
            merge_row(app, index, "r1").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });
    let (_r2, _) = fx.cli_merge("r2", agent, Some(true), false);
    observer.wait("r2 queued", |app| {
        matches!(
            merge_row(app, index, "r2").map(|m| m.state),
            Some(MergeState::Queued { .. })
        )
    });

    touch(&fx.dir.join("lead.go"));
    assert!(matches!(lead2.ack(lead2_id), ActResult::Done { .. }));
    let main_after_lead2 = git(&fx.root, &["rev-parse", "main"]);
    assert_ne!(main_after_lead2, main_before);
    wait_until("restart_train started", || {
        fx.dir.join("restart_train.started").exists()
    });
    assert!(
        fx.dir.join(".repo-merge-train-main").exists(),
        "scratch worktree exists mid-train"
    );

    // Kill chasmd hard mid-train and restart it!
    fx.live.kill9();
    assert_eq!(git(&fx.root, &["rev-parse", "main"]), main_after_lead2);
    assert_eq!(git(&fx.path("r1"), &["rev-parse", "HEAD"]), r1_before);
    assert_eq!(git(&fx.path("r2"), &["rev-parse", "HEAD"]), r2_before);

    fx.live.start();
    // Reconcile cleans up the stale merge-train scratch worktree on startup!
    let deadline = Instant::now() + Duration::from_secs(10);
    while fx.dir.join(".repo-merge-train-main").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !fx.dir.join(".repo-merge-train-main").exists(),
        "stale scratch worktree must be pruned on chasmd restart"
    );
    assert_eq!(git(&fx.path("r1"), &["rev-parse", "HEAD"]), r1_before);
    assert_eq!(git(&fx.path("r2"), &["rev-parse", "HEAD"]), r2_before);
    assert_eq!(git(&fx.path("r1"), &["status", "--porcelain"]), "");
    assert_eq!(git(&fx.path("r2"), &["status", "--porcelain"]), "");
}
