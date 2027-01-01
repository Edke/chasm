//! Creating a worktree: a [`CreatePlan`] resolved from the request and
//! the config before anything changes, then its steps run one at a time,
//! so a caller can record each and run a failed one again.
//!
//! The steps are: for a pull request, a remote's branch, or a new branch
//! whose base tracks a remote's, fetching that; the git worktree (on a new
//! branch from a base, on an existing branch, on a pull request's head, or
//! restored from a snapshot), the config's files, each `post_create` hook,
//! then, for a worktree created without a branch name, naming its branch. A
//! failed step leaves what the earlier ones made. Running the worktree step
//! again finds the worktree it made.
//!
//! A new branch starts from the remote's copy of its base if the local base
//! is only behind it, which isn't moved, and else from the local one
//! ([`CreatePlan::start`]).
//!
//! A worktree created without a branch name takes the name the caller
//! generated for it ([`crate::naming`]), made free with a `-2`, `-3`…
//! suffix, for both its branch and its directory. Without one it gets a
//! temporary name, `wt-xxxx`, which is also its directory's name for
//! good; the caller then renames the branch in the last step
//! ([`CreatePlan::rename_branch`]), before anything it starts there can
//! push it.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chasm_catalog::upstream::{self, Tracked};
use chasm_catalog::{Project, Tools};
use serde::{Deserialize, Serialize};

use crate::config::{self, Config, Files};
#[cfg(unix)]
use crate::copy::remove_any;
use crate::copy::{Copier, CopyError};
use crate::fetch;
use crate::git;
use crate::hooks::{self, StepCtx, StepError};
use crate::panes::PaneLayout;
use crate::repo_config::{self, RepoConfig};

/// How long [`CreatePlan::refresh_index`] may keep a worktree waiting.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(5);

/// What to create.
#[derive(Clone, Debug)]
pub struct CreateRequest<'a> {
    /// The branch: checked out if it exists, else created from `base`.
    /// `<remote>/<branch>` makes the local `<branch>` tracking the
    /// remote's.
    /// `None` makes a new branch named `generated`, else a temporary one,
    /// named later.
    pub branch: Option<&'a str>,
    /// A name generated for the new branch when `branch` is `None`: the
    /// first of it, `it-2`, `it-3`… that no branch, worktree or directory
    /// has. A temporary branch stands in when it is slugged to nothing or
    /// all are taken.
    pub generated: Option<&'a str>,
    /// The base of a new branch, a local branch or any revision such as
    /// `origin/main`; the config's `base_branch`, else the current branch
    /// of `start`, by default.
    pub base: Option<&'a str>,
    /// Where the project config is looked up from, a directory of the
    /// project; its main worktree's root by default.
    pub start: Option<&'a Path>,
}

/// Where the new worktree's contents come from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    /// A new branch from `base`, as named, which was at `commit` when
    /// planned. With `remote`, what `base` tracks or is, that is fetched
    /// first, and where it starts is told then ([`CreatePlan::start`]).
    NewBranch {
        base: String,
        commit: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<Tracked>,
    },
    /// The existing local branch.
    Existing,
    /// A new branch tracking `head_ref` of `remote`, at the commit it has
    /// once fetched.
    RemoteBranch { remote: String, head_ref: String },
    /// An existing local branch at a recorded path. No setup steps.
    Recreate,
    /// A new branch at a snapshot's HEAD, with its index and working files
    /// ([`crate::snapshot`]). With `kept`, the local branch, still at that
    /// HEAD.
    Snapshot {
        reference: String,
        head: String,
        index_tree: String,
        work_tree: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        kept: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
    /// A new branch created strictly at an imported transfer tip
    /// (`refs/chasm/incoming/<transfer_id>` or `returns/<transfer_id>`).
    /// Never reuses or resets an existing branch.
    Transfer {
        transfer_id: String,
        ref_name: String,
        tip: String,
        #[serde(default)]
        is_wip: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_head: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work_tree: Option<String>,
    },
    /// Pull request `number`'s head branch, fetched from `remote` (added
    /// with `url` if it has one), the local branch tracking it and pushing
    /// to it through `push_remote`; based on `base_ref` of `base_remote`
    /// ([`crate::pr`]).
    PullRequest {
        number: u64,
        remote: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        push_remote: Option<String>,
        head_ref: String,
        base_remote: String,
        base_ref: String,
        /// The local branch is the pull request's already; it is
        /// fast-forwarded to the head, and refused if the two diverged.
        existing: bool,
    },
}

/// One step of a plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    /// A pull request's head and base branches, fetched, its remote
    /// added first if it has none.
    Fetch {
        number: u64,
    },
    /// A remote's branch, `<remote>/<branch>`, fetched: the one checked
    /// out, or a new branch's base.
    FetchBranch {
        name: String,
    },
    /// The worktree with its files, in the one [`CreatePlan::place`] made
    /// if it did.
    Worktree,
    /// A snapshot's working files and index, written into the new
    /// worktree; run again on a retry, so a restore cut short completes.
    Restore,
    Files,
    Hook {
        index: usize,
        command: String,
    },
    /// Renames a temporary branch to the name the caller found for it;
    /// run by the caller with [`CreatePlan::rename_branch`].
    Name,
}

impl Step {
    /// A short label for showing the step.
    pub fn label(&self) -> String {
        match self {
            Step::Fetch { number } => format!("Fetch #{number}"),
            Step::FetchBranch { name } => format!("Fetch {name}"),
            Step::Worktree => "Check out files".into(),
            Step::Restore => "Restore files".into(),
            Step::Files => "Copy and link files".into(),
            Step::Name => "Name the branch".into(),
            Step::Hook { command, .. } => {
                let first = command.lines().find(|l| !l.trim().is_empty());
                let first = first.unwrap_or_default().trim();
                let more = command.trim().lines().count() > 1;
                format!("{first}{}", if more { " …" } else { "" })
            }
        }
    }
}

/// Everything a creation does, resolved before it starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePlan {
    pub main_root: PathBuf,
    pub git_dir: PathBuf,
    pub branch: String,
    /// The worktree's directory name.
    pub handle: String,
    /// The new worktree.
    pub path: PathBuf,
    /// The config's directory in the new worktree; see
    /// [`CreatePlan::working_dir`].
    pub working_dir: PathBuf,
    pub source: Source,
    /// Where `files` are taken from.
    pub config_dir: PathBuf,
    /// The config directory relative to its worktree's root.
    pub rel_dir: PathBuf,
    pub files: Files,
    pub hook_shell: Vec<String>,
    pub steps: Vec<Step>,
    /// The tab a new session in it opens with, from the config's `panes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panes: Option<PaneLayout>,
    /// Inherited local parent branch for remote-job workers; stored under
    /// `branch.<branch>.chasm-parent-branch` so merges fail closed if it
    /// vanishes instead of falling back to `main`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_branch: Option<String>,
}

/// The config `start` sees in `project`.
pub fn config(tools: &Tools, project: &Project, start: &Path) -> Result<Config, String> {
    let worktree_root = PathBuf::from(git::text(tools, start, ["rev-parse", "--show-toplevel"])?);
    let worktree_root = chasm_core::os::canonicalize(&worktree_root).unwrap_or(worktree_root);
    let start = chasm_core::os::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    Ok(config::resolve(&start, &worktree_root, &project.root, &tools.worktree)?.config())
}

/// A missing directory with an unchanged, canonical parent.
pub fn vacant(path: &Path) -> bool {
    path.is_absolute()
        && path
            .parent()
            .is_some_and(|p| chasm_core::os::canonicalize(p).is_ok_and(|real| real == p))
        && path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

fn check_recreation(tools: &Tools, root: &Path, path: &Path, branch: &str) -> Result<(), String> {
    if !vacant(path) {
        return Err(format!("{} is no longer free", path.display()));
    }
    git::run(tools, root, ["check-ref-format", "--branch", branch])?;
    if !git::branch_exists(tools, root, branch)? {
        return Err(format!("local branch {branch} is gone"));
    }
    Ok(())
}

pub fn recreate(
    tools: &Tools,
    project: &Project,
    path: &Path,
    branch: &str,
) -> Result<CreatePlan, String> {
    check_recreation(tools, &project.root, path, branch)?;
    let trees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    if trees
        .iter()
        .any(|w| w.path == path || w.branch_name() == Some(branch))
    {
        return Err("the path or branch is already in use".into());
    }
    let handle = path
        .file_name()
        .ok_or("missing directory name")?
        .to_string_lossy()
        .into_owned();
    Ok(CreatePlan {
        main_root: project.root.clone(),
        git_dir: project.git_dir.clone(),
        branch: branch.to_owned(),
        handle,
        path: path.to_owned(),
        working_dir: path.to_owned(),
        source: Source::Recreate,
        config_dir: project.root.clone(),
        rel_dir: PathBuf::new(),
        files: Files::default(),
        hook_shell: vec![],
        steps: vec![Step::Worktree],
        panes: None,
        parent_branch: None,
    })
}

/// Verifies that the parent worktree at `start` is on an existing local
/// branch with no uncommitted changes or in-progress git operation, returning
/// that branch name so a remote coordinator's worker can branch from it.
pub fn parent_branch(tools: &Tools, root: &Path, start: &Path) -> Result<String, String> {
    let branch = git::maybe(tools, start, ["symbolic-ref", "--quiet", "--short", "HEAD"])?
        .ok_or_else(|| {
            "parent worktree has a detached HEAD; check out a branch or pass --base".to_owned()
        })?;
    if !git::branch_exists(tools, root, &branch)? {
        return Err(format!("parent branch {branch} no longer exists"));
    }
    crate::land::check_clean(
        tools,
        start,
        Some(&branch),
        &format!("parent branch {branch}"),
        "commit them before sharing with workers",
    )?;
    Ok(branch)
}

/// Resolves `request` in `project` without changing anything.
pub fn plan(
    tools: &Tools,
    project: &Project,
    request: &CreateRequest<'_>,
) -> Result<CreatePlan, String> {
    let root = &project.root;
    let start = request.start.unwrap_or(root);
    plan_with_config(tools, project, request, config(tools, project, start)?)
}

/// Build from the settings resolved before naming the branch.
pub fn plan_with_config(
    tools: &Tools,
    project: &Project,
    request: &CreateRequest<'_>,
    config: Config,
) -> Result<CreatePlan, String> {
    plan_with_config_and_parent(tools, project, request, config, None)
}

/// Like [`plan_with_config`], but when creating a new branch with no explicit
/// `request.base`, prefers `inherited_parent` (the coordinator's checked-out
/// local branch) ahead of configured `base_branch` (including `auto`) and
/// records it strictly under `branch.<branch>.chasm-parent-branch`.
pub fn plan_with_config_and_parent(
    tools: &Tools,
    project: &Project,
    request: &CreateRequest<'_>,
    config: Config,
    inherited_parent: Option<&str>,
) -> Result<CreatePlan, String> {
    plan_with_parent_resolver(tools, project, request, config, || {
        Ok(inherited_parent.map(str::to_owned))
    })
}

/// Like [`plan_with_config`], calling `resolve_parent` lazily only when
/// creating a new branch with no explicit `request.base`. Existing-branch
/// checkouts never invoke `resolve_parent`.
pub fn plan_with_parent_resolver<F>(
    tools: &Tools,
    project: &Project,
    request: &CreateRequest<'_>,
    config: Config,
    resolve_parent: F,
) -> Result<CreatePlan, String>
where
    F: FnOnce() -> Result<Option<String>, String>,
{
    let root = &project.root;
    let start = request.start.unwrap_or(root);
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    let unnamed = request.branch.is_none_or(|b| b.trim().is_empty());
    let mut temporary = false;
    let owned;
    let branch = if unnamed {
        let generated = match request.generated {
            Some(wanted) => free_branch(tools, root, &config, &worktrees, wanted)?,
            None => None,
        };
        owned = match generated {
            Some(name) => name,
            None => {
                temporary = true;
                temporary_branch(tools, root, &config, &worktrees)?
            }
        };
        owned.as_str()
    } else {
        request.branch.unwrap_or_default().trim()
    };
    git::run(tools, root, ["check-ref-format", "--branch", branch])
        .map_err(|_| format!("{branch:?} isn't a valid branch name"))?;
    let mut parent_branch = None;
    let local = !unnamed && git::branch_exists(tools, root, branch)?;
    let fetched = match unnamed || local {
        true => None,
        false => remote_branch(tools, root, branch)?,
    };
    let named = branch;
    let mut base_fetched = None;
    let branch = fetched.as_ref().map_or(branch, |f| f.head_ref.as_str());
    let source = if let Some(RemoteBranch { remote, head_ref }) = &fetched {
        if request.base.is_some() {
            return Err(format!(
                "{named} is checked out as it is on {remote}, so it takes no base"
            ));
        }
        if let Some(w) = worktrees.iter().find(|w| w.branch_name() == Some(branch)) {
            return Err(format!(
                "branch {branch} is already checked out at {}",
                w.path.display()
            ));
        }
        if git::branch_exists(tools, root, branch)? {
            return Err(format!(
                "a local branch {branch} exists already; name it without {remote}/ to check it out"
            ));
        }
        Source::RemoteBranch {
            remote: remote.clone(),
            head_ref: head_ref.clone(),
        }
    } else if local {
        if let Some(w) = worktrees.iter().find(|w| w.branch_name() == Some(branch)) {
            return Err(format!(
                "branch {branch} is already checked out at {}",
                w.path.display()
            ));
        }
        if request.base.is_some() {
            return Err(format!(
                "branch {branch} exists already, so it has no new base"
            ));
        }
        Source::Existing
    } else {
        let base = match request.base {
            Some(base) => base.to_owned(),
            None => match resolve_parent()? {
                Some(parent) => {
                    parent_branch = Some(parent.clone());
                    parent
                }
                None => default_base(tools, start, &config)?,
            },
        };
        let commit = git::commit(tools, root, &base)?
            .ok_or_else(|| format!("base {base:?} names no commit"))?;
        let remote = base_remote(tools, root, &base)?;
        base_fetched = remote.as_ref().map(Tracked::name);
        Source::NewBranch {
            base,
            commit,
            remote,
        }
    };
    let handle = config.handle(branch);
    if handle.is_empty() {
        return Err(format!("{branch:?} gives an empty worktree name"));
    }
    let path = resolved(
        &config
            .worktree_base(root, &tools.env)
            .map_err(|e| e.to_string())?,
    )
    .join(&handle);
    check_free(&path, &worktrees)?;
    let mut plan = build(project, branch, handle, path, source, &config, true);
    plan.parent_branch = parent_branch;
    if temporary {
        plan.steps.push(Step::Name);
    }
    if let Some(name) = fetched.map(|_| named.to_owned()).or(base_fetched) {
        plan.steps.insert(0, Step::FetchBranch { name });
    }
    Ok(plan)
}

/// How long a fetch may wait for others in the repository at most.
const MAX_WAIT: Duration = Duration::from_secs(600);
/// How long git may take to tell how two branches here relate.
const COMPARE: Duration = Duration::from_secs(60);

/// The remote's branch a new branch from `base` is fetched from first: what
/// local branch `base` tracks, or `base` itself, as `origin/main`.
fn base_remote(tools: &Tools, root: &Path, base: &str) -> Result<Option<Tracked>, String> {
    if git::branch_exists(tools, root, base)? {
        let by = Instant::now() + COMPARE;
        return Ok(upstream::upstream(tools, root, base, by)?.map(|u| u.of));
    }
    for remote in git::text(tools, root, ["remote"])?.lines() {
        if let Some(branch) = base.strip_prefix(remote).and_then(|b| b.strip_prefix('/'))
            && branch != "HEAD"
            && tracked(tools, root, remote, branch)?
        {
            return Ok(Some(Tracked {
                remote: remote.to_owned(),
                branch: branch.to_owned(),
                reference: format!("refs/remotes/{remote}/{branch}"),
            }));
        }
    }
    Ok(None)
}

/// How long asking a remote for a branch may take.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(30);

/// A remote's branch.
struct RemoteBranch {
    remote: String,
    head_ref: String,
}

/// The branch `name` names as `<remote>/<branch>`: one fetched before,
/// else one the remote says it has. `None` if it starts with no remote's
/// name, or that remote has no such branch or doesn't answer: a remote may
/// be called what the user also prefixes branches with. Only `origin/` is
/// never taken for such a prefix: whether origin has the branch is left
/// for the fetch to find.
fn remote_branch(tools: &Tools, root: &Path, name: &str) -> Result<Option<RemoteBranch>, String> {
    for remote in git::text(tools, root, ["remote"])?.lines() {
        let Some(head_ref) = name.strip_prefix(remote).and_then(|n| n.strip_prefix('/')) else {
            continue;
        };
        // `<remote>/HEAD` points at a branch rather than being one.
        let found = if head_ref == "HEAD" {
            Err("origin/HEAD isn't a branch; name the one it points to".to_owned())
        } else if remote == "origin" || tracked(tools, root, remote, head_ref)? {
            Ok(true)
        } else {
            has_branch(tools, root, remote, head_ref)
        };
        match found {
            Ok(true) => {
                return Ok(Some(RemoteBranch {
                    remote: remote.to_owned(),
                    head_ref: head_ref.to_owned(),
                }));
            }
            Err(e) if remote == "origin" => return Err(e),
            Ok(false) | Err(_) => {}
        }
    }
    Ok(None)
}

/// Whether `branch` of `remote` was fetched before.
fn tracked(tools: &Tools, root: &Path, remote: &str, branch: &str) -> Result<bool, String> {
    Ok(git::commit(tools, root, &format!("refs/remotes/{remote}/{branch}"))?.is_some())
}

/// Asks `remote` whether it has `branch`.
fn has_branch(tools: &Tools, root: &Path, remote: &str, branch: &str) -> Result<bool, String> {
    let full = format!("refs/heads/{branch}");
    let deadline = Instant::now() + REMOTE_TIMEOUT;
    let listed = git::ls_remote(tools, root, remote, &full, deadline)?;
    Ok(listed.contains(&full))
}

/// Whether the repository at `root` has the local branch `name`.
pub fn is_branch(tools: &Tools, root: &Path, name: &str) -> bool {
    git::branch_exists(tools, root, name).unwrap_or(false)
}

/// What `branch` may have been meant as where it names a new branch: a
/// remote's branch of that name, or one of the remote it starts with.
/// `None` if it names a branch there is, or is like no remote's.
pub fn new_branch_note(tools: &Tools, root: &Path, branch: &str) -> Result<Option<String>, String> {
    if git::branch_exists(tools, root, branch)? {
        return Ok(None);
    }
    let fetched = |name: &str| git::commit(tools, root, &format!("refs/remotes/{name}"));
    if fetched(branch)?.is_some() {
        return Ok(None);
    }
    for remote in git::text(tools, root, ["remote"])?.lines() {
        let name = format!("{remote}/{branch}");
        if fetched(&name)?.is_some() {
            return Ok(Some(format!(
                "{branch} is a new branch without {name}'s commits; use {name} to check that out"
            )));
        }
        // `origin/` never names a new branch.
        if remote != "origin"
            && let Some(rest) = branch.strip_prefix(&format!("{remote}/"))
        {
            return Ok(Some(format!(
                "{branch} is a new branch: {remote} has no branch {rest}, or didn't answer"
            )));
        }
    }
    Ok(None)
}

/// Plans a brand-new linked worktree for an imported transfer snapshot.
/// Strictly refuses to reuse, attach to, or reset an existing branch or
/// non-empty directory. Resolves trusted setup files and `post_create` hooks
/// against the confirmed destination `project.root`.
#[allow(clippy::too_many_arguments)]
pub fn plan_transfer(
    tools: &Tools,
    project: &Project,
    branch: &str,
    transfer_id: &str,
    ref_name: &str,
    tip: &str,
    is_wip: bool,
    result_head: Option<String>,
    work_tree: Option<String>,
    hooks: bool,
) -> Result<CreatePlan, String> {
    let root = &project.root;
    let branch = branch.trim();
    git::run(tools, root, ["check-ref-format", "--branch", branch])
        .map_err(|_| format!("{branch:?} isn't a valid branch name"))?;
    if git::branch_exists(tools, root, branch)? {
        return Err(format!(
            "branch {branch} already exists; choose a unique branch name"
        ));
    }
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    let cfg = config(tools, project, root)?;
    let handle = cfg.handle(branch);
    if handle.is_empty() {
        return Err(format!("{branch:?} gives an empty worktree name"));
    }
    let path = resolved(
        &cfg.worktree_base(root, &tools.env)
            .map_err(|e| e.to_string())?,
    )
    .join(&handle);
    check_free(&path, &worktrees)?;
    let source = Source::Transfer {
        transfer_id: transfer_id.to_owned(),
        ref_name: ref_name.to_owned(),
        tip: tip.to_owned(),
        is_wip,
        result_head,
        work_tree,
    };
    Ok(build(project, branch, handle, path, source, &cfg, hooks))
}

/// The prefix of a temporary branch's name.
pub const TEMPORARY_PREFIX: &str = "wt-";
/// The length of a temporary branch name's random suffix.
const TEMPORARY_SUFFIX: usize = 4;

/// Whether `branch` has the form of a temporary branch's name, `wt-`
/// and four lowercase letters or digits.
pub fn is_temporary(branch: &str) -> bool {
    branch.strip_prefix(TEMPORARY_PREFIX).is_some_and(|suffix| {
        suffix.len() == TEMPORARY_SUFFIX
            && suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

/// The first of `wanted` slugged, then `wanted-2`, `wanted-3`… that git
/// takes as a new branch and no worktree or directory has: as a branch
/// name, as a worktree's branch, or as the directory its handle gives.
/// `None` if `wanted` slugs to nothing, has a temporary name's form, or
/// every variant is taken.
fn free_branch(
    tools: &Tools,
    root: &Path,
    config: &Config,
    worktrees: &[chasm_catalog::Worktree],
    wanted: &str,
) -> Result<Option<String>, String> {
    let wanted = config::slugify(wanted);
    if wanted.is_empty() || is_temporary(&wanted) {
        return Ok(None);
    }
    let base = resolved(
        &config
            .worktree_base(root, &tools.env)
            .map_err(|e| e.to_string())?,
    );
    for n in 1..=50 {
        let name = match n {
            1 => wanted.clone(),
            n => format!("{wanted}-{n}"),
        };
        let handle = config.handle(&name);
        let taken = handle.is_empty()
            || git::run(tools, root, ["check-ref-format", "--branch", &name]).is_err()
            || git::branch_exists(tools, root, &name)?
            // A branch below it, `name/…`, refuses it as a ref.
            || !git::text(
                tools,
                root,
                [
                    "for-each-ref",
                    "--count=1",
                    "--format=%(refname)",
                    &format!("refs/heads/{name}/"),
                ],
            )?
            .is_empty()
            || worktrees.iter().any(|w| w.branch_name() == Some(name.as_str()))
            || check_free(&base.join(&handle), worktrees).is_err();
        if !taken {
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// A new `wt-xxxx` branch name no branch, worktree or directory has.
fn temporary_branch(
    tools: &Tools,
    root: &Path,
    config: &Config,
    worktrees: &[chasm_catalog::Worktree],
) -> Result<String, String> {
    use std::hash::{BuildHasher, Hasher};
    let base = resolved(
        &config
            .worktree_base(root, &tools.env)
            .map_err(|e| e.to_string())?,
    );
    for _ in 0..32 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        let n = hasher.finish();
        let suffix: String = (0..TEMPORARY_SUFFIX)
            .map(|i| {
                let d = (n >> (i * 8)) % 36;
                char::from_digit(d as u32, 36).expect("below 36")
            })
            .collect();
        let name = format!("{TEMPORARY_PREFIX}{suffix}");
        if !git::branch_exists(tools, root, &name)?
            && check_free(&base.join(config.handle(&name)), worktrees).is_ok()
        {
            return Ok(name);
        }
    }
    Err("no free temporary branch name".into())
}

/// A plan for `source` at `path`, with the config's files, and its
/// `post_create` hooks when `hooks`.
pub(crate) fn build(
    project: &Project,
    branch: &str,
    handle: String,
    path: PathBuf,
    source: Source,
    config: &Config,
    hooks: bool,
) -> CreatePlan {
    let mut steps = vec![Step::Worktree];
    if matches!(
        source,
        Source::Snapshot { .. }
            | Source::Transfer {
                is_wip: true,
                result_head: Some(_),
                work_tree: Some(_),
                ..
            }
    ) {
        steps.push(Step::Restore);
    }
    if !config.files.copy.is_empty()
        || !config.files.symlink.is_empty()
        || claude_local(project, config)
    {
        steps.push(Step::Files);
    }
    if hooks {
        steps.extend(
            config
                .post_create
                .iter()
                .enumerate()
                .map(|(index, command)| Step::Hook {
                    index,
                    command: command.clone(),
                }),
        );
    }
    CreatePlan {
        main_root: project.root.clone(),
        git_dir: project.git_dir.clone(),
        branch: branch.to_owned(),
        handle,
        // Joining an empty `rel_dir` would add a trailing `/`.
        working_dir: if config.rel_dir.as_os_str().is_empty() {
            path.clone()
        } else {
            path.join(&config.rel_dir)
        },
        path,
        source,
        config_dir: config.config_dir.clone(),
        rel_dir: config.rel_dir.clone(),
        files: config.files.clone(),
        hook_shell: config.hook_shell.clone(),
        steps,
        panes: crate::panes::native(&config.panes),
        parent_branch: None,
    }
}

/// Whether the config's directory in the main checkout has a
/// `CLAUDE.local.md` to link.
fn claude_local(project: &Project, config: &Config) -> bool {
    (project.root.join(&config.rel_dir))
        .join("CLAUDE.local.md")
        .exists()
}

/// Refuses a path that is a worktree already or a non-empty directory.
/// workmux deletes a leftover directory there; chasm leaves it to the user.
pub(crate) fn check_free(path: &Path, worktrees: &[chasm_catalog::Worktree]) -> Result<(), String> {
    if worktrees.iter().any(|w| w.path == path) {
        return Err(format!("{} is a worktree already", path.display()));
    }
    match fs::read_dir(path).map(|mut entries| entries.next().is_some()) {
        Ok(true) => Err(format!(
            "{} exists and isn't empty; remove it or pick another name",
            path.display()
        )),
        Ok(false) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// What a new branch of `project` starts from when no base is given, if
/// that can be told.
pub fn base(tools: &Tools, project: &Project) -> Option<String> {
    let config = config(tools, project, &project.root).ok()?;
    default_base(tools, &project.root, &config).ok()
}

/// Whether the repository `root` is in has a local branch `name`.
pub fn branch_exists(tools: &Tools, root: &Path, name: &str) -> Result<bool, String> {
    git::branch_exists(tools, root, name).map_err(|e| e.to_string())
}

/// The base of a new branch when none is given: the config's
/// `base_branch` (`auto` being the main branch), else the branch checked
/// out in `start`.
fn default_base(tools: &Tools, start: &Path, config: &Config) -> Result<String, String> {
    match config.base_branch.as_deref() {
        Some("auto") => main_branch(tools, start, config),
        Some(base) => Ok(base.to_owned()),
        None => git::maybe(tools, start, ["symbolic-ref", "--quiet", "--short", "HEAD"])?
            .ok_or_else(|| "HEAD is detached; give a base".to_owned()),
    }
}

/// The configured main branch, else `origin`'s HEAD, else `main` or
/// `master`, whichever exists.
pub fn main_branch(tools: &Tools, dir: &Path, config: &Config) -> Result<String, String> {
    main_branch_by(tools, dir, config, None)
}

pub(crate) fn main_branch_by(
    tools: &Tools,
    dir: &Path,
    config: &Config,
    deadline: Option<std::time::Instant>,
) -> Result<String, String> {
    if let Some(main) = &config.main_branch {
        return Ok(main.clone());
    }
    if let Some(head) = git::maybe_by(
        tools,
        dir,
        [
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        deadline,
    )? && let Some(name) = head.strip_prefix("origin/")
    {
        return Ok(name.to_owned());
    }
    for name in ["main", "master"] {
        if git::branch_exists_by(tools, dir, name, deadline)? {
            return Ok(name.to_owned());
        }
    }
    Err("no main branch found; set main_branch".into())
}

/// Starts the name of the unborn branch that stands in for one there is
/// already, in a worktree without its files yet.
const PLACED_PREFIX: &str = "chasm-opening-";

/// Whether `worktree` has no commit checked out: [`CreatePlan::place`]
/// made it, and it doesn't have its files yet.
fn unborn(worktree: &chasm_catalog::Worktree) -> bool {
    (worktree.head.as_deref()).is_some_and(|head| head.bytes().all(|b| b == b'0'))
}

impl CreatePlan {
    /// Has a new branch start from the local base as it is, without
    /// fetching: for one that takes changes made on it.
    pub fn keep_local_base(&mut self) {
        if let Source::NewBranch { remote, .. } = &mut self.source
            && remote.take().is_some()
        {
            (self.steps).retain(|step| !matches!(step, Step::FetchBranch { .. }));
        }
    }

    /// Where files go, hooks run and an agent starts: the config's
    /// directory in the new worktree, else its root when it has no such
    /// directory or the branch's symlinks lead it outside the worktree.
    pub fn working_dir(&self) -> &Path {
        let inside = |dir: &Path| {
            matches!(
                (chasm_core::os::canonicalize(dir), chasm_core::os::canonicalize(&self.path)),
                (Ok(dir), Ok(root)) if dir.starts_with(&root)
            )
        };
        if self.working_dir.is_dir() && inside(&self.working_dir) {
            &self.working_dir
        } else {
            &self.path
        }
    }

    /// Runs step `index`. One that went on although something was amiss
    /// returns what the user should know of it.
    pub fn run(&self, index: usize, ctx: &mut StepCtx<'_>) -> Result<Option<String>, StepError> {
        match &self.steps[index] {
            Step::Fetch { .. } => self.fetch(ctx),
            Step::FetchBranch { .. } => return self.fetch_branch(ctx),
            Step::Worktree => self.worktree(ctx),
            Step::Restore => self.restore(ctx).map_err(StepError::failed),
            Step::Files => return self.files(ctx),
            Step::Hook { command, .. } => {
                let vars = [
                    ("CHASM_HANDLE", OsString::from(&self.handle)),
                    ("CHASM_WORKTREE", self.path.clone().into_os_string()),
                    (
                        "CHASM_PROJECT_ROOT",
                        self.main_root.clone().into_os_string(),
                    ),
                    (
                        "CHASM_CONFIG_DIR",
                        self.working_dir().as_os_str().to_owned(),
                    ),
                ];
                hooks::run(&self.hook_shell, command, self.working_dir(), &vars, ctx)
            }
            Step::Name => Err(StepError::failed(
                "naming the branch takes a name; use rename_branch",
            )),
        }
        .map(|()| None)
    }

    /// The last step of a worktree made on a temporary branch: renames
    /// the branch to `wanted`, or `wanted-2` and so on if that is taken,
    /// and returns the new name. Leaves it, returning `None` with why, if
    /// the worktree no longer has the branch checked out or it was pushed
    /// (it has an upstream or a remote branch of its name).
    pub fn rename_branch(
        &self,
        tools: &Tools,
        wanted: &str,
    ) -> Result<Result<String, String>, String> {
        let old = &self.branch;
        let head = git::maybe(
            tools,
            &self.path,
            ["symbolic-ref", "--quiet", "--short", "HEAD"],
        )?;
        if head.as_deref() != Some(old.as_str()) {
            return Ok(Err(format!(
                "kept {}: the worktree has {} checked out",
                old,
                head.as_deref().unwrap_or("a detached HEAD")
            )));
        }
        let upstream = git::maybe(
            tools,
            &self.main_root,
            ["config", "--get", &format!("branch.{old}.remote")],
        )?;
        let remote = git::text(
            tools,
            &self.main_root,
            [
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/remotes/*/{old}"),
            ],
        )?;
        if upstream.is_some() || !remote.is_empty() {
            return Ok(Err(format!("kept {old}: it was pushed")));
        }
        let wanted = crate::config::slugify(wanted);
        if wanted.is_empty() {
            return Ok(Err(format!("kept {old}: no name")));
        }
        let mut refused = String::new();
        for n in 1..=50 {
            let name = match n {
                1 => wanted.clone(),
                n => format!("{wanted}-{n}"),
            };
            if git::branch_exists(tools, &self.main_root, &name)?
                || git::run(
                    tools,
                    &self.main_root,
                    ["check-ref-format", "--branch", &name],
                )
                .is_err()
            {
                continue;
            }
            // Moves the branch's config, its recorded base included, with
            // it. A name git refuses, as one a branch's path is under or
            // one taken meanwhile, gives way to the next.
            let config = RepoConfig::lock(tools, &self.main_root)?;
            let rename =
                |from: &str, to: &str| git::run(tools, &self.main_root, ["branch", "-m", from, to]);
            match rename(old, &name) {
                Ok(_) => return Ok(Ok(name)),
                // The branch has its new name by then, its config the old.
                Err(e) if repo_config::locked(&e) => {
                    let sections = [old, &name].map(|b| format!("branch.{b}"));
                    let Err(e) = config.rename_section(&sections[0], &sections[1]) else {
                        return Ok(Ok(name));
                    };
                    // Without its base it would merge into the main branch.
                    if let Err(back) = rename(&name, old)
                        && !repo_config::locked(&back)
                    {
                        return Err(format!("{e}; renaming {name} back to {old}: {back}"));
                    }
                    return Ok(Err(format!("kept {old}: {e}")));
                }
                Err(e) => refused = e.into(),
            }
        }
        Ok(Err(format!(
            "kept {old}: {wanted} and its variants are taken{}",
            if refused.is_empty() {
                String::new()
            } else {
                format!(" ({})", refused.trim())
            }
        )))
    }

    /// Registers the worktree with nothing in it yet, so that it is listed,
    /// and sessions and terminals can be made in it, while its branch is
    /// fetched and its files are written. Its branch is unborn until the
    /// [`Step::Worktree`] that fills it. Whether it is there, empty: git
    /// before 2.42 can't, and the step makes it whole then.
    pub fn place(&self, tools: &Tools) -> Result<bool, String> {
        match self.registered(tools)? {
            Some(w) if unborn(&w) => return Ok(true),
            Some(_) => return Ok(false),
            None => {}
        }
        if matches!(self.source, Source::Recreate) {
            check_recreation(tools, &self.main_root, &self.path, &self.branch)?;
        }
        self.make_room()?;
        // A branch there is can't be unborn: another name stands in.
        let stand_in;
        let branch = if self.makes_branch() {
            self.branch.as_str()
        } else {
            stand_in = format!("{PLACED_PREFIX}{}", self.handle);
            stand_in.as_str()
        };
        // Where worktrees have relative paths, the first one says so in the
        // config.
        let added = RepoConfig::lock(tools, &self.main_root)?.retry(|| {
            git::run_leased(
                tools,
                &self.main_root,
                [
                    "worktree".as_ref(),
                    "add".as_ref(),
                    "--orphan".as_ref(),
                    "-b".as_ref(),
                    branch.as_ref(),
                    self.path.as_os_str(),
                ],
            )
        });
        Ok(added.is_ok())
    }

    /// Removes a worktree [`Self::place`] made that never got its files,
    /// or not all of them, and the branch if it was made just before.
    pub fn unplace(&self, tools: &Tools) -> Result<(), String> {
        let Some(w) = self.registered(tools)? else {
            // Only an empty directory is left, if anything.
            let _ = fs::remove_dir(&self.path);
            return Ok(());
        };
        let path = self.path.as_os_str();
        git::run_leased(
            tools,
            &self.main_root,
            [
                "worktree".as_ref(),
                "remove".as_ref(),
                "--force".as_ref(),
                "--force".as_ref(),
                path,
            ],
        )?;
        if self.makes_branch()
            && !unborn(&w)
            && w.branch_name() == Some(self.branch.as_str())
            && let Some(head) = &w.head
            && self.as_made(tools, head)?
        {
            delete_branch(tools, &self.main_root, &self.branch)?;
        }
        Ok(())
    }

    /// The worktree at the plan's path, as git lists it.
    fn registered(&self, tools: &Tools) -> Result<Option<chasm_catalog::Worktree>, String> {
        let project = Project {
            git_dir: self.git_dir.clone(),
            root: self.main_root.clone(),
        };
        let worktrees =
            chasm_catalog::list_worktrees(tools, &project).map_err(|e| e.to_string())?;
        Ok(worktrees.into_iter().find(|w| w.path == self.path))
    }

    /// Checks that nothing is at the path, and makes the directory above.
    fn make_room(&self) -> Result<(), String> {
        check_free(&self.path, &[])?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        Ok(())
    }

    /// Whether the plan makes its branch, rather than finding it there.
    fn makes_branch(&self) -> bool {
        !matches!(
            self.source,
            Source::Existing
                | Source::Recreate
                | Source::Snapshot { kept: true, .. }
                | Source::PullRequest { existing: true, .. }
        )
    }

    /// Whether the branch the plan made, at commit `head`, has nothing of
    /// its own. A base may have moved on since.
    fn as_made(&self, tools: &Tools, head: &str) -> Result<bool, String> {
        let root = &self.main_root;
        if let Source::NewBranch {
            base,
            remote: Some(remote),
            ..
        } = &self.source
        {
            let by = Instant::now() + COMPARE;
            return Ok([format!("refs/heads/{base}"), remote.reference.clone()]
                .iter()
                .any(|r| crate::merge::is_ancestor(tools, root, head, r, by) == Some(true)));
        }
        let Some(start) = self.new_commit(tools)? else {
            return Ok(false);
        };
        Ok(git::commit(tools, root, &start)?.as_deref() == Some(head))
    }

    /// Where a new branch from `base`, planned at `commit`, starts now: the
    /// commit and what has it. That is the remote's copy of the base if it
    /// has every commit of the local one, which may have gained some since
    /// it was planned.
    fn start(
        &self,
        tools: &Tools,
        base: &str,
        commit: &str,
        remote: &Tracked,
    ) -> Result<(String, String), String> {
        let root = &self.main_root;
        let local = git::commit(tools, root, &format!("refs/heads/{base}"))?;
        let local = local.unwrap_or_else(|| commit.to_owned());
        let Some(theirs) = git::commit(tools, root, &remote.reference)? else {
            return Ok((local, base.to_owned()));
        };
        let by = Instant::now() + COMPARE;
        // A base that is the remote's own copy is never ahead of it.
        let is_remote = base == remote.name() && !git::branch_exists(tools, root, base)?;
        match theirs != local
            && (is_remote
                || crate::merge::is_ancestor(tools, root, &local, &theirs, by)
                    .ok_or("git couldn't tell how the base and its remote branch relate")?)
        {
            true => Ok((theirs, remote.name())),
            false => Ok((local, base.to_owned())),
        }
    }

    /// What a branch the plan makes starts at; `None` where the branch is
    /// there already.
    fn new_commit(&self, tools: &Tools) -> Result<Option<String>, String> {
        Ok(match &self.source {
            Source::NewBranch {
                base,
                commit,
                remote: Some(remote),
            } => Some(self.start(tools, base, commit, remote)?.0),
            Source::NewBranch { commit, .. } => Some(commit.clone()),
            Source::Snapshot {
                head, kept: false, ..
            } => Some(head.clone()),
            Source::Transfer {
                tip,
                is_wip,
                result_head,
                ..
            } => Some(if *is_wip && let Some(head) = result_head.as_deref() {
                head.to_owned()
            } else {
                tip.clone()
            }),
            Source::RemoteBranch { remote, head_ref }
            | Source::PullRequest {
                remote,
                head_ref,
                existing: false,
                ..
            } => Some(format!("refs/remotes/{remote}/{head_ref}")),
            Source::Existing
            | Source::Recreate
            | Source::Snapshot { .. }
            | Source::PullRequest { .. } => None,
        })
    }

    /// Writes the files of the worktree [`Self::place`] made, making it
    /// first where that couldn't, or finds the one an earlier run of this
    /// step completed.
    fn worktree(&self, ctx: &mut StepCtx<'_>) -> Result<(), StepError> {
        let tools = ctx.tools;
        let root = &self.main_root;
        let there = self.registered(tools)?;
        if let Some(w) = &there {
            if matches!(self.source, Source::Recreate) && (w.prunable.is_some() || !w.path.is_dir())
            {
                return Err(StepError::failed(format!(
                    "{} is registered but unavailable",
                    self.path.display()
                )));
            }
            if !unborn(w) {
                if w.branch_name() == Some(self.branch.as_str()) {
                    (ctx.on_line)("the worktree exists already");
                    return Ok(self.configure(tools)?);
                }
                return Err(StepError::failed(format!(
                    "{} is another worktree",
                    self.path.display()
                )));
            }
        } else {
            if matches!(self.source, Source::Recreate) {
                check_recreation(tools, root, &self.path, &self.branch)?;
            }
            self.make_room()?;
        }
        if let Source::Transfer {
            transfer_id,
            tip,
            is_wip,
            result_head,
            ..
        } = &self.source
        {
            let start_commit = if *is_wip && let Some(head) = result_head.as_deref() {
                head
            } else {
                tip.as_str()
            };
            (ctx.on_line)(&format!(
                "creating transfer worktree {transfer_id} on branch {}",
                self.branch
            ));
            let path = self.path.as_os_str();
            git::run_with(
                git::leased_no_hooks(tools, root),
                [
                    "worktree".as_ref(),
                    "add".as_ref(),
                    "--no-track".as_ref(),
                    "-b".as_ref(),
                    self.branch.as_ref(),
                    path,
                    start_commit.as_ref(),
                ],
            )
            .map_err(String::from)?;
            return Ok(self.configure(tools)?);
        }
        let mut behind = None;
        let mut commit = None;
        let from = match &self.source {
            Source::NewBranch {
                base,
                commit: planned,
                remote: Some(remote),
            } => {
                let (start, name) = self.start(tools, base, planned, remote)?;
                commit = Some(start);
                Some(name)
            }
            Source::NewBranch { base, .. } => Some(base.clone()),
            Source::Snapshot { reference, .. } => Some(reference.clone()),
            Source::RemoteBranch { remote, head_ref } => Some(format!("{remote}/{head_ref}")),
            Source::Transfer { .. } => unreachable!(),
            Source::PullRequest {
                remote,
                head_ref,
                existing,
                ..
            } => {
                let name = format!("{remote}/{head_ref}");
                if *existing {
                    behind = self.behind(tools, &name)?;
                }
                (!existing).then_some(name)
            }
            Source::Existing | Source::Recreate => None,
        };
        (ctx.on_line)(&match &from {
            Some(from) => format!("checking out {} from {from}", self.branch),
            None => format!("checking out {}", self.branch),
        });
        if commit.is_none() {
            commit = self.new_commit(tools)?;
        }
        let placed = there.is_some();
        let mut cmd = git::leased(tools, if placed { &self.path } else { root });
        if placed {
            // The one git was stopped with.
            self.unlock_index(tools)?;
            // One cut short left some of the files.
            cmd.args(["checkout", "--force", "--no-recurse-submodules"]);
            // No remote's branch or file of the name is meant.
            cmd.args(["--progress", "--no-guess"]);
        } else {
            cmd.args(["worktree", "add"]);
        }
        match (&commit, placed) {
            (Some(commit), true) => cmd.args(["--no-track", "-b", &self.branch, commit, "--"]),
            (Some(commit), false) => (cmd.args(["--no-track", "-b", &self.branch]))
                .arg(&self.path)
                .arg(commit),
            (None, true) => cmd.args([&self.branch, "--"]),
            (None, false) => cmd.arg(&self.path).arg(&self.branch),
        };
        let makes_branch = !placed
            && commit.is_some()
            && !git::branch_exists(tools, root, &self.branch).unwrap_or(true);
        // As long as it takes: a hook's limit isn't a checkout's.
        let ran = hooks::watch_git(cmd, "git checkout", Duration::MAX, ctx);
        if ran.is_err() && makes_branch {
            self.drop_branch(tools);
        }
        ran?;
        if let Some((name, behind)) = behind {
            let tracking = format!("refs/remotes/{name}");
            if behind {
                git::run_leased(tools, &self.path, ["merge", "--ff-only", &tracking])
                    .map_err(String::from)?;
                (ctx.on_line)(&format!("up to date with {name}"));
            } else {
                (ctx.on_line)(&format!("kept {}: it is ahead of {name}", self.branch));
            }
        }
        Ok(self.configure(tools)?)
    }

    /// Deletes the branch a failed `git worktree add` made, which it does
    /// before the worktree's directory: it would be in the way of another
    /// try, and be left if there is none. One a worktree or a commit of its
    /// own has stays.
    fn drop_branch(&self, tools: &Tools) {
        let root = &self.main_root;
        let unused = matches!(self.registered(tools), Ok(None));
        let at = git::commit(tools, root, &format!("refs/heads/{}", self.branch));
        if unused && matches!(at, Ok(Some(at)) if self.as_made(tools, &at) == Ok(true)) {
            // The step's own error is the one to show.
            let _ = delete_branch(tools, root, &self.branch);
        }
    }

    /// Removes the index lock a git stopped while it filled the worktree
    /// left: nothing else writes there before it has its files.
    fn unlock_index(&self, tools: &Tools) -> Result<(), String> {
        let dir = git::text(tools, &self.path, ["rev-parse", "--absolute-git-dir"])?;
        match fs::remove_file(Path::new(&dir).join("index.lock")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                Err(format!("cannot remove a leftover index.lock: {e}"))
            }
            _ => Ok(()),
        }
    }

    /// Fills the new worktree's index in, once every step is done and
    /// before anyone works in it: git compares whole seconds, so it reads
    /// each file written in the second its index was, on every status and
    /// diff, until the index is written in a later one. In the same second
    /// that would change nothing. The worktree is as good without it, so
    /// it fails quietly, as where another git has the index.
    pub fn refresh_index(&self, tools: &Tools) {
        let Ok(index) = git::text(
            tools,
            &self.path,
            ["rev-parse", "--path-format=absolute", "--git-path", "index"],
        ) else {
            return;
        };
        let second = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let written = fs::metadata(index).and_then(|m| m.modified());
        if written.is_ok_and(|at| second(at) < second(SystemTime::now())) {
            let _ = git::run_with_by(
                git::leased(tools, &self.path),
                ["update-index", "-q", "--refresh"],
                Some(Instant::now() + REFRESH_TIMEOUT),
            );
        }
    }

    /// `name`, the pull request's branch of its remote, and whether the
    /// local branch, there already, is behind it. As gh does, it is brought
    /// up to date where that loses nothing.
    fn behind(&self, tools: &Tools, name: &str) -> Result<Option<(String, bool)>, String> {
        let local = format!("refs/heads/{}", self.branch);
        let tracking = format!("refs/remotes/{name}");
        let ancestor = |a: &str, b: &str| {
            git::maybe(
                tools,
                &self.main_root,
                ["merge-base", "--is-ancestor", a, b],
            )
            .map(|found| found.is_some())
        };
        let behind = ancestor(&local, &tracking)?;
        if !behind && !ancestor(&tracking, &local)? {
            return Err(format!(
                "{} and {name} have diverged: bring {0} up to date, or remove it, and try again",
                self.branch
            ));
        }
        Ok(Some((name.to_owned(), behind)))
    }

    /// The branch's config once it is checked out: a new branch's base, a
    /// remote's branch's upstream (its base is the main branch, as for any
    /// branch that records none),
    /// and a pull request's upstream, push remote and, under a name other
    /// than its head branch's, where a plain push goes.
    fn configure(&self, tools: &Tools) -> Result<(), String> {
        if let Some(path) = config::metadata(&self.path) {
            config::checked(&self.path, &self.rel_dir)?;
            let common = git::text(
                tools,
                &self.path,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?;
            if chasm_core::os::canonicalize(common.trim()).map_err(|e| e.to_string())?
                != self.git_dir
            {
                return Err("worktree repository changed".into());
            }
            if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
                return Err(format!("{}: expected a regular scope file", path.display()));
            }
            fs::write(
                &path,
                serde_json::to_vec(&self.rel_dir).map_err(|e| e.to_string())?,
            )
            .map_err(|e| format!("{}: {e}", path.display()))?;
        }
        match &self.source {
            Source::NewBranch { base, .. } => {
                self.record_base(tools, base)?;
                if let Some(parent) = &self.parent_branch {
                    let key = format!("branch.{}.chasm-parent-branch", self.branch);
                    RepoConfig::lock(tools, &self.main_root)?.set(&key, parent)?;
                }
                Ok(())
            }
            Source::RemoteBranch { remote, head_ref } => {
                let b = &self.branch;
                let config = RepoConfig::lock(tools, &self.main_root)?;
                config.set(&format!("branch.{b}.remote"), remote)?;
                config.set(
                    &format!("branch.{b}.merge"),
                    &format!("refs/heads/{head_ref}"),
                )?;
                Ok(())
            }
            Source::PullRequest {
                remote,
                push_remote,
                head_ref,
                base_remote,
                base_ref,
                ..
            } => {
                let b = &self.branch;
                let mut config = vec![
                    (format!("branch.{b}.remote"), remote.clone()),
                    (
                        format!("branch.{b}.merge"),
                        format!("refs/heads/{head_ref}"),
                    ),
                ];
                // Over any remote.pushDefault.
                if let Some(push_remote) = push_remote {
                    config.push((format!("branch.{b}.pushRemote"), push_remote.clone()));
                }
                // A plain push goes to the head branch whatever it is
                // called here: to its upstream, on this branch alone.
                if push_remote.is_some() && b != head_ref {
                    let file = self.git_dir.join(PUSH_UPSTREAM);
                    if fs::read(&file).ok().as_deref() != Some(PUSH_UPSTREAM_CONFIG.as_bytes()) {
                        fs::write(&file, PUSH_UPSTREAM_CONFIG)
                            .map_err(|e| format!("{}: {e}", file.display()))?;
                    }
                    config.push((push_upstream_key(b), PUSH_UPSTREAM.to_owned()));
                }
                let shared = RepoConfig::lock(tools, &self.main_root)?;
                for (key, value) in config {
                    shared.set(&key, &value)?;
                }
                drop(shared);
                self.record_base(tools, &format!("{base_remote}/{base_ref}"))
            }
            Source::Snapshot {
                kept: false,
                base: Some(base),
                ..
            } => self.record_base(tools, base),
            Source::Existing
            | Source::Recreate
            | Source::Snapshot { .. }
            | Source::Transfer { .. } => Ok(()),
        }
    }

    /// Adds a pull request's remote if it has none, then fetches its head
    /// and base branches into their remote-tracking refs.
    fn fetch(&self, ctx: &mut StepCtx<'_>) -> Result<(), StepError> {
        let Source::PullRequest {
            remote,
            url,
            head_ref,
            base_remote,
            base_ref,
            ..
        } = &self.source
        else {
            return Err(StepError::failed("only a pull request is fetched"));
        };
        let tools = ctx.tools;
        let root = &self.main_root;
        if let Some(url) = url {
            let key = format!("remote.{remote}.url");
            // Another checkout of the same fork may be adding it.
            let config = RepoConfig::lock(tools, root).map_err(StepError::failed)?;
            let have = git::maybe(tools, root, ["config", "--local", "--get", &key]);
            match have.map_err(StepError::failed)? {
                None => {
                    (ctx.on_line)(&format!("git remote add {remote} {url}"));
                    // What `git remote add` writes, its URL last: a remote
                    // with one is whole, wherever this is cut short.
                    config
                        .set(
                            &format!("remote.{remote}.fetch"),
                            &format!("+refs/heads/*:refs/remotes/{remote}/*"),
                        )
                        .and_then(|()| config.set(&key, url))
                        .map_err(StepError::failed)?;
                }
                Some(have) if have == *url => {}
                Some(_) => {
                    return Err(StepError::failed(format!("remote {remote} isn't {url}")));
                }
            }
        }
        let mut fetches = vec![(remote, vec![head_ref.as_str()])];
        if base_remote == remote {
            if base_ref != head_ref {
                fetches[0].1.push(base_ref);
            }
        } else {
            fetches.push((base_remote, vec![base_ref]));
        }
        for (remote, branches) in fetches {
            self.fetch_from(remote, &branches, ctx)?;
        }
        Ok(())
    }

    /// Fetches the remote's branch the worktree is for. The copy fetched
    /// before stands in, with a warning, where that fails: offline, say.
    fn fetch_branch(&self, ctx: &mut StepCtx<'_>) -> Result<Option<String>, StepError> {
        if let Source::NewBranch {
            base,
            remote: Some(remote),
            ..
        } = &self.source
        {
            return self.fetch_base(base, remote, ctx);
        }
        let Source::RemoteBranch { remote, head_ref } = &self.source else {
            return Err(StepError::failed("only a remote's branch is fetched"));
        };
        let Err(e) = self.fetch_from(remote, &[head_ref], ctx) else {
            return Ok(None);
        };
        let have = tracked(ctx.tools, &self.main_root, remote, head_ref);
        if e.kind == hooks::FailKind::Stopped || !have.map_err(StepError::failed)? {
            return Err(e);
        }
        Ok(Some(format!(
            "may be out of date: couldn't fetch {remote}/{head_ref}"
        )))
    }

    /// Fetches the remote's copy of a new branch's base. Where that fails
    /// the newest copy here stands in, with a warning. Says too if the local
    /// base, which the branch then starts from, and the remote's each have
    /// commits the other lacks.
    fn fetch_base(
        &self,
        base: &str,
        remote: &Tracked,
        ctx: &mut StepCtx<'_>,
    ) -> Result<Option<String>, StepError> {
        let name = remote.name();
        let root = &self.main_root;
        let mut notes = Vec::new();
        match fetch::refresh(&self.git_dir, root, remote, fetch::FOR_CREATE, ctx) {
            Ok(()) => {}
            Err(e) if e.kind == hooks::FailKind::Stopped => return Err(e),
            // Gone there, it has nothing newer.
            Err(e) if e.kind == hooks::FailKind::Missing => {
                (ctx.on_line)(&format!(
                    "{} has no branch {}",
                    remote.remote, remote.branch
                ));
            }
            Err(e) => {
                (ctx.on_line)(&e.message);
                notes.push(format!("may be out of date: couldn't fetch {name}"));
            }
        }
        let by = Instant::now() + COMPARE;
        if let Some(now) = upstream::upstream(ctx.tools, root, base, by)?
            && now.of == *remote
            && now.ahead > 0
            && now.behind > 0
        {
            let s = if now.behind == 1 { "" } else { "s" };
            notes.push(format!(
                "started from {base}, which lacks {} commit{s} of {name}",
                now.behind
            ));
        }
        Ok((!notes.is_empty()).then(|| notes.join("; ")))
    }

    /// Fetches `branches` of `remote` into their remote-tracking refs.
    fn fetch_from(
        &self,
        remote: &str,
        branches: &[&str],
        ctx: &mut StepCtx<'_>,
    ) -> Result<(), StepError> {
        let refspecs = branches
            .iter()
            .map(|b| format!("+refs/heads/{b}:refs/remotes/{remote}/{b}"));
        let label = format!("git fetch {remote} {}", branches.join(" "));
        let by = Instant::now() + ctx.timeout.min(MAX_WAIT);
        let _turn = fetch::turn(&self.git_dir, by, ctx.stop)?;
        (ctx.on_line)(&label);
        let mut cmd = git::command(ctx.tools, &self.main_root);
        // A remote asking for credentials fails rather than waits.
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .args(["fetch", "--progress", "--no-tags", remote])
            .args(refspecs);
        let timeout = ctx.timeout;
        hooks::watch_git(cmd, &label, timeout, ctx).map_err(|mut e| {
            if e.kind == hooks::FailKind::Missing {
                // Git names the first it doesn't find.
                let missing = (branches.iter())
                    .find(|b| e.message.ends_with(&format!("refs/heads/{b}")))
                    .unwrap_or(&branches[0]);
                e.message = format!("{remote} has no branch {missing}");
            }
            e
        })
    }

    /// Records the branch's base, for diffs and merges.
    fn record_base(&self, tools: &Tools, base: &str) -> Result<(), String> {
        set_base(tools, &self.main_root, &self.branch, base)
    }

    /// Writes the snapshot's working files, untracked ones too, then its
    /// index alone, which leaves those untracked again.
    fn restore(&self, ctx: &mut StepCtx<'_>) -> Result<(), String> {
        match &self.source {
            Source::Snapshot {
                index_tree,
                work_tree,
                ..
            } => {
                git::run_leased(
                    ctx.tools,
                    &self.path,
                    ["read-tree", "--reset", "-u", work_tree],
                )?;
                git::run_leased(ctx.tools, &self.path, ["read-tree", index_tree])?;
                (ctx.on_line)("restored the working files and index");
                Ok(())
            }
            Source::Transfer {
                is_wip: true,
                result_head: Some(result_head),
                work_tree: Some(work_tree),
                ..
            } => {
                git::run_with(
                    git::leased_no_hooks(ctx.tools, &self.path),
                    ["read-tree", "--reset", "-u", work_tree],
                )?;
                git::run_with(
                    git::leased_no_hooks(ctx.tools, &self.path),
                    ["read-tree", "--reset", result_head],
                )?;
                let _ = git::run_with(
                    git::leased_no_hooks(ctx.tools, &self.path),
                    ["update-index", "-q", "--refresh"],
                );
                (ctx.on_line)("materialized dirty transfer files over result HEAD");
                Ok(())
            }
            _ => Err("only a snapshot or dirty transfer return is restored".into()),
        }
    }

    /// Copies and links the config's files into the new worktree, as
    /// workmux does: each glob's matches, from the config's directory to
    /// the same place under the worktree's [`CreatePlan::working_dir`].
    /// Links are to the main checkout's files, whichever worktree the config
    /// is from.
    /// A restore fills in only missing paths git ignores, which the
    /// snapshot couldn't have, file by file in a copied directory: the
    /// rest are as the snapshot left them, deleted ones included. Returns
    /// what the user should know of what was copied.
    fn files(&self, ctx: &mut StepCtx<'_>) -> Result<Option<String>, StepError> {
        let restoring = matches!(self.source, Source::Snapshot { .. });
        #[cfg(unix)]
        let kept = |source: &Path, dest: &Path| -> Result<bool, String> {
            if !restoring {
                return Ok(false);
            }
            if dest.symlink_metadata().is_ok() {
                return Ok(true);
            }
            Ok(!self.ignored(ctx.tools, dest, source.is_dir())?)
        };
        let src_root = &self.config_dir;
        let link_root = self.link_root();
        let dest_root = self.working_dir();
        let fence = chasm_core::os::canonicalize(&self.path).map_err(|e| e.to_string())?;
        let mut copier = Copier::new(&self.path, &self.git_dir, ctx.stop);
        for pattern in copied(&self.files) {
            for source in matches(src_root, pattern)? {
                let rel = source.strip_prefix(src_root).map_err(|e| e.to_string())?;
                let dest = dest_root.join(rel);
                prepare(&dest, &fence)?;
                // A directory followed to one holding the worktree would
                // copy into itself without end.
                if let (Ok(real), Some(parent)) =
                    (chasm_core::os::canonicalize(&source), dest.parent())
                    && real.is_dir()
                    && chasm_core::os::canonicalize(parent).is_ok_and(|p| p.starts_with(&real))
                {
                    return Err(format!("{} holds the new worktree", rel.display()).into());
                }
                if restoring {
                    self.fill(ctx, &mut copier, &source, &dest, rel, &fence, true)?;
                    continue;
                }
                copy(ctx, &mut copier, &source, &dest, rel, true)?;
            }
        }
        #[cfg(unix)]
        for pattern in linked(&self.files) {
            for source in matches(&link_root, pattern)? {
                let rel = source.strip_prefix(&link_root).map_err(|e| e.to_string())?;
                let dest = dest_root.join(rel);
                prepare(&dest, &fence)?;
                if kept(&source, &dest)? {
                    (ctx.on_line)(&format!("kept {} as restored", rel.display()));
                    continue;
                }
                remove_any(&dest).map_err(|e| format!("cannot replace {}: {e}", dest.display()))?;
                link(&source, &dest)?;
                (ctx.on_line)(&format!("linked {}", rel.display()));
            }
        }
        // workmux links an ignored CLAUDE.local.md unless one is there.
        let claude = link_root.join("CLAUDE.local.md");
        let dest = dest_root.join("CLAUDE.local.md");
        if claude.exists()
            && dest.symlink_metadata().is_err()
            && git::maybe(
                ctx.tools,
                &link_root,
                ["check-ignore", "-q", "CLAUDE.local.md"],
            )
            .map_err(String::from)?
            .is_some()
        {
            prepare(&dest, &fence)?;
            link(&claude, &dest)?;
            #[cfg(unix)]
            (ctx.on_line)("linked CLAUDE.local.md");
            #[cfg(windows)]
            (ctx.on_line)("copied CLAUDE.local.md");
        }
        Ok((!copier.changed.is_empty()).then(|| {
            format!(
                "{} changed while being copied, so the copy may be incomplete",
                copier.changed.join(", ")
            )
        }))
    }
}

impl CreatePlan {
    /// The config's directory in the main checkout, which links point into:
    /// the worktree the config was read from may be removed before this one.
    /// A path that is itself a link there is linked to, not resolved, so the
    /// user can point it elsewhere.
    fn link_root(&self) -> PathBuf {
        // `rel_dir` can name a scope the config wasn't read from.
        match self.working_dir.strip_prefix(&self.path) {
            // Joining an empty path would add a trailing `/`.
            Ok(rel) if !rel.as_os_str().is_empty() => self.main_root.join(rel),
            _ => self.main_root.clone(),
        }
    }

    /// Whether git ignores `path` in the new worktree, as a directory if
    /// `dir`: a missing path is otherwise taken as a file, which a rule
    /// like `build/` doesn't match.
    fn ignored(&self, tools: &Tools, path: &Path, dir: bool) -> Result<bool, String> {
        let mut path = path.as_os_str().to_owned();
        if dir {
            path.push("/");
        }
        let out = git::maybe(
            tools,
            &self.path,
            ["check-ignore".as_ref(), "-q".as_ref(), path.as_os_str()],
        )?;
        Ok(out.is_some())
    }

    /// The paths at or under `path` that the new worktree's index or HEAD
    /// has, relative to its top.
    fn tracked(&self, tools: &Tools, path: &Path) -> Result<Vec<String>, String> {
        let out = git::run(
            tools,
            &self.path,
            [
                "ls-files".as_ref(),
                "-z".as_ref(),
                "--with-tree=HEAD".as_ref(),
                "--".as_ref(),
                path.as_os_str(),
            ],
        )?;
        Ok(String::from_utf8_lossy(&out)
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Copies, for a restore, what of `source` is missing at `dest`, git
    /// ignores there, and neither the snapshot's index nor HEAD has. A
    /// directory that exists there, or that holds a path git keeps, is
    /// filled in entry by entry: the snapshot may have put some of its
    /// files back, deleted others, and left out the ignored ones. What
    /// the snapshot holds, or deleted, stays as it is; a submodule is
    /// left alone.
    #[allow(clippy::too_many_arguments)]
    fn fill(
        &self,
        ctx: &mut StepCtx<'_>,
        copier: &mut Copier<'_>,
        source: &Path,
        dest: &Path,
        rel: &Path,
        fence: &Path,
        follow: bool,
    ) -> Result<(), StepError> {
        let source_meta = match follow {
            true => source.metadata(),
            false => source.symlink_metadata(),
        }
        .map_err(|e| format!("cannot read {}: {e}", source.display()))?;
        // A symlink there is kept, never followed.
        let existing = dest.symlink_metadata().ok();
        let dir = source_meta.is_dir();
        let into_existing = dir && existing.as_ref().is_some_and(|m| m.is_dir());
        // Whether to copy it whole, or to fill in a directory.
        let (copy_it, into) = match &existing {
            Some(_) if into_existing => {
                // git refuses to look inside a submodule, which is listed
                // as an entry of its own.
                let at = resolved(dest);
                let rel_top = at.strip_prefix(fence).unwrap_or(&at);
                let tracked = self.tracked(ctx.tools, dest)?;
                (false, !tracked.iter().any(|p| Path::new(p) == rel_top))
            }
            Some(_) => (false, false),
            None if !self.ignored(ctx.tools, dest, dir)? => (false, dir),
            None if self.tracked(ctx.tools, dest)?.is_empty() => (true, false),
            None => (false, dir),
        };
        if into {
            let mut names: Vec<OsString> = fs::read_dir(source)
                .and_then(|entries| entries.map(|e| e.map(|e| e.file_name())).collect())
                .map_err(|e| format!("cannot read {}: {e}", source.display()))?;
            names.sort();
            for name in names {
                let (source, dest, rel) = (source.join(&name), dest.join(&name), rel.join(&name));
                self.fill(ctx, copier, &source, &dest, &rel, fence, false)?;
            }
            return Ok(());
        }
        if existing.is_some() {
            // Said of a configured entry, not of each file in one.
            if follow {
                (ctx.on_line)(&format!("kept {} as restored", rel.display()));
            }
            return Ok(());
        }
        if !copy_it {
            return Ok(());
        }
        prepare(dest, fence)?;
        copy(ctx, copier, source, dest, rel, follow)
    }
}

/// The patterns whose matches the files step copies.
fn copied(files: &Files) -> impl Iterator<Item = &String> {
    // Windows copies what is linked elsewhere.
    let links = files.symlink.iter().filter(|_| cfg!(windows));
    files.copy.iter().chain(links)
}

/// The patterns whose matches the files step links.
fn linked(files: &Files) -> impl Iterator<Item = &String> {
    files.symlink.iter().filter(|_| cfg!(unix))
}

/// Copies and symlinks `files` from `main_root` (scoped to `rel_dir`) into
/// the fresh worktree at `worktree_path`.
pub(crate) fn apply_files(
    worktree_path: &Path,
    main_root: &Path,
    git_dir: &Path,
    rel_dir: &Path,
    files: &Files,
    ctx: &mut StepCtx<'_>,
) -> Result<(), StepError> {
    let src_root = match rel_dir.as_os_str().is_empty() {
        true => main_root.to_owned(),
        false => main_root.join(rel_dir),
    };
    let dest_root = match rel_dir.as_os_str().is_empty() {
        true => worktree_path.to_owned(),
        false => worktree_path.join(rel_dir),
    };
    let fence = chasm_core::os::canonicalize(worktree_path).map_err(|e| e.to_string())?;
    let mut copier = Copier::new(worktree_path, git_dir, ctx.stop);
    for pattern in copied(files) {
        for source in matches(&src_root, pattern)? {
            let rel = source.strip_prefix(&src_root).map_err(|e| e.to_string())?;
            let dest = dest_root.join(rel);
            prepare(&dest, &fence)?;
            if let (Ok(real), Some(parent)) = (chasm_core::os::canonicalize(&source), dest.parent())
                && real.is_dir()
                && chasm_core::os::canonicalize(parent).is_ok_and(|p| p.starts_with(&real))
            {
                return Err(format!("{} holds the new worktree", rel.display()).into());
            }
            copy(ctx, &mut copier, &source, &dest, rel, true)?;
        }
    }
    #[cfg(unix)]
    for pattern in linked(files) {
        for source in matches(&src_root, pattern)? {
            let rel = source.strip_prefix(&src_root).map_err(|e| e.to_string())?;
            let dest = dest_root.join(rel);
            prepare(&dest, &fence)?;
            remove_any(&dest).map_err(|e| format!("cannot replace {}: {e}", dest.display()))?;
            link(&source, &dest)?;
        }
    }
    Ok(())
}

/// How long [`missing_env`] may look through the main checkout.
const ENV_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a file of this name holds a checkout's own environment, as
/// `.env`, `.env.local` and `.envrc` do.
fn is_env(name: &str) -> bool {
    name.strip_prefix(".env")
        .is_some_and(|rest| rest.is_empty() || rest == "rc" || rest.starts_with(['.', '-', '_']))
}

/// The ignored `.env` files of the main checkout that a new worktree of
/// `project` starts without, relative to its root, those nearest the root
/// first. Only their names are read. Files in a directory git ignores as a
/// whole, such as `node_modules`, aren't looked for. None where the
/// config has a `post_create` hook: it may bring them, which can't be told.
pub fn missing_env(tools: &Tools, project: &Project) -> Result<Vec<String>, String> {
    let root = &project.root;
    let config = config(tools, project, root)?;
    if !config.post_create.is_empty() {
        return Ok(Vec::new());
    }
    let listed = git::run_with_by(
        git::command(tools, root),
        [
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
        Some(Instant::now() + ENV_TIMEOUT),
    )?;
    let listed = String::from_utf8_lossy(&listed);
    // A directory ends in `/`, as a Python environment called `.env` does.
    let mut found: Vec<&str> = (listed.split('\0'))
        .filter(|path| is_env(path.rsplit('/').next().unwrap_or_default()))
        .collect();
    if found.is_empty() {
        return Ok(Vec::new());
    }
    // Both are the project's root here, as the config was looked up from it.
    let link_root = root.join(&config.rel_dir);
    let copied = copied(&config.files).map(|pattern| (&config.config_dir, pattern));
    let linked = linked(&config.files).map(|pattern| (&link_root, pattern));
    let mut brought = Vec::new();
    for (from, pattern) in copied.chain(linked) {
        for source in matches(from, pattern)? {
            brought.push(source.strip_prefix(from).unwrap_or(&source).to_owned());
        }
    }
    found.retain(|path| !brought.iter().any(|b| Path::new(path).starts_with(b)));
    found.sort_by_key(|path| (path.matches('/').count(), *path));
    Ok(found.into_iter().map(str::to_owned).collect())
}

/// `path` with the part that exists resolved as git lists worktrees,
/// symlinks and all, and the rest appended.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut existing = path;
    while existing.symlink_metadata().is_err() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
    let mut out = chasm_core::os::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    out.extend(rest.iter().rev());
    out
}

/// The paths `pattern` matches under `root`, none of them outside it,
/// leaving out the repository's `.git`, which would replace the new
/// worktree's.
fn matches(root: &Path, pattern: &str) -> Result<Vec<PathBuf>, String> {
    let full = format!(
        "{}/{}",
        glob::Pattern::escape(&root.to_string_lossy()),
        pattern.trim_end_matches('/')
    );
    let mut found = Vec::new();
    for entry in glob::glob(&full).map_err(|e| format!("bad pattern {pattern:?}: {e}"))? {
        let path = entry.map_err(|e| e.to_string())?;
        let rel = path
            .strip_prefix(root)
            .map_err(|_| format!("{pattern:?} matches {} outside the project", path.display()))?;
        if rel.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("{pattern:?} reaches outside the project"));
        }
        if rel.components().next() == Some(Component::Normal(".git".as_ref())) {
            continue;
        }
        found.push(path);
    }
    Ok(found)
}

/// Checks that `dest`'s parent is inside `fence`, so a symlink already in
/// the worktree can't send a write elsewhere, then creates it.
fn prepare(dest: &Path, fence: &Path) -> Result<(), String> {
    let parent = dest.parent().ok_or("no parent")?;
    // The part that exists, with its symlinks resolved; what is missing is
    // created as plain directories under it.
    let existing = parent
        .ancestors()
        .find(|a| a.symlink_metadata().is_ok())
        .ok_or("no parent")?;
    let real = chasm_core::os::canonicalize(existing).map_err(|e| e.to_string())?;
    if !real.starts_with(fence) {
        return Err(format!("{} leads outside the worktree", parent.display()));
    }
    fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))
}

/// Copies `source`, `rel` in the config's directory, to `dest`, telling of
/// it.
fn copy(
    ctx: &mut StepCtx<'_>,
    copier: &mut Copier<'_>,
    source: &Path,
    dest: &Path,
    rel: &Path,
    follow: bool,
) -> Result<(), StepError> {
    if source.is_dir() {
        (ctx.on_line)(&format!("copying {}", rel.display()));
    }
    match copier.copy(source, dest, rel, follow) {
        Ok(()) => {
            (ctx.on_line)(&format!("copied {}", rel.display()));
            Ok(())
        }
        Err(CopyError::Stopped) => {
            ctx.check_stop()?;
            Err(StepError::failed("stopped"))
        }
        Err(CopyError::Io(e)) => Err(StepError::failed(format!(
            "cannot copy {}: {e}",
            source.display()
        ))),
    }
}

/// Links `dest` to `source` by a relative path.
fn link(source: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(unix)]
    let result = {
        let parent = dest.parent().ok_or("no parent")?;
        std::os::unix::fs::symlink(relative(source, parent), dest)
    };
    #[cfg(windows)]
    let result = fs::copy(source, dest).map(drop);
    result.map_err(|e| format!("cannot link {}: {e}", dest.display()))
}

/// `to` relative to the directory `from`, both absolute.
#[cfg(unix)]
fn relative(to: &Path, from: &Path) -> PathBuf {
    let to: Vec<_> = to.components().collect();
    let from: Vec<_> = from.components().collect();
    let common = to.iter().zip(&from).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for c in &to[common..] {
        out.push(c);
    }
    out
}

/// The config included while a branch that pushes to an upstream of another
/// name is checked out, in the repository's git directory. git refuses a
/// plain push of one by default, and `push.default=current` would make a
/// branch of the local name on the remote.
pub(crate) const PUSH_UPSTREAM: &str = "chasm-push-upstream.config";
const PUSH_UPSTREAM_CONFIG: &str = "[push]\n\tdefault = upstream\n";

/// The key that includes [`PUSH_UPSTREAM`] while `branch` is checked out.
pub(crate) fn push_upstream_key(branch: &str) -> String {
    format!("includeIf.onbranch:{branch}.path")
}

/// The name, under `branch.<branch>.`, of the branch's recorded base.
pub(crate) const BASE_KEY: &str = "chasm-base";
/// The name workmux records a branch's base under, as did Chasm up to 0.1.9.
/// Read for a branch without [`BASE_KEY`], and never written.
pub(crate) const WORKMUX_BASE_KEY: &str = "workmux-base";

/// Records `base` as the base of `branch`, in the repository at `root`,
/// clearing any strict parent-branch override.
pub fn set_base(tools: &Tools, root: &Path, branch: &str, base: &str) -> Result<(), String> {
    let config = RepoConfig::lock(tools, root)?;
    config.set(&format!("branch.{branch}.{BASE_KEY}"), base)?;
    // One left would still be merged into.
    config.unset(&format!("branch.{branch}.chasm-parent-branch"), None)?;
    Ok(())
}

/// Deletes `branch`, whatever it has, and its config.
fn delete_branch(tools: &Tools, root: &Path, branch: &str) -> Result<(), git::Error> {
    let config = RepoConfig::lock(tools, root)?;
    git::run(tools, root, ["branch", "-D", branch])?;
    // git only warns where it couldn't change the config.
    forget_branch(&config, branch)
}

/// Removes the config of `branch`, which is deleted, the record of its base
/// among it: another branch of the name would take it for its own.
pub(crate) fn forget_branch(config: &RepoConfig<'_>, branch: &str) -> Result<(), git::Error> {
    config.remove_section(&format!("branch.{branch}"))?;
    config.unset(
        &push_upstream_key(branch),
        Some(&format!("^{}$", PUSH_UPSTREAM.replace('.', "\\."))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The project a repository with these files is, and what of them a new
    /// worktree would lack under `defaults`.
    fn lacks(files: &[(&str, &str)], defaults: chasm_config::worktree::Defaults) -> Vec<String> {
        use crate::testing::{repo, tools, write};
        let tmp = repo(&[
            (".gitignore", ".env*\n!.env.example\n/node_modules/\n"),
            (".env.example", ""),
            ("apps/web/index.js", ""),
        ]);
        for (path, text) in files {
            write(tmp.path(), path, text);
        }
        let root = chasm_core::os::canonicalize(tmp.path()).unwrap();
        let project = Project {
            git_dir: root.join(".git"),
            root,
        };
        let tools = Tools {
            worktree: defaults,
            ..tools()
        };
        missing_env(&tools, &project).unwrap()
    }

    #[test]
    fn a_new_worktree_lacks_the_ignored_env_files_nothing_brings() {
        let none = chasm_config::worktree::Defaults::default;
        let envs = [
            ("apps/web/.env.local", ""),
            (".env.local", ""),
            (".env", ""),
            // Neither one's own.
            ("node_modules/a/.env", ""),
            (".envs", ""),
        ];
        let with = |config: &'static str| [&envs[..], &[(".chasm.yaml", config)]].concat();
        let all = [".env", ".env.local", "apps/web/.env.local"];
        assert_eq!(lacks(&envs, none()), all);
        assert!(lacks(&[], none()).is_empty());
        // A Python environment, not a file of variables.
        assert!(lacks(&[(".env/bin/python", "")], none()).is_empty());

        // The project's own config, by name, by glob and by directory.
        let copies = "worktree: {files: {copy: [.env, .env.local]}}";
        assert_eq!(lacks(&with(copies), none()), ["apps/web/.env.local"]);
        let globs = "worktree: {files: {copy: ['.env*'], symlink: ['apps/*/.env*']}}";
        assert!(lacks(&with(globs), none()).is_empty());
        let dir = "worktree: {files: {symlink: [apps/web/]}}";
        assert_eq!(lacks(&with(dir), none()), [".env", ".env.local"]);
        // One that names a file there isn't brings nothing.
        let other = "worktree: {files: {copy: [.env.production]}}";
        assert_eq!(lacks(&with(other), none()), all);

        // The defaults count until the project sets its own list.
        let defaults = || chasm_config::worktree::Defaults {
            copy: vec!["**/.env*".into()],
            ..none()
        };
        assert!(lacks(&envs, defaults()).is_empty());
        assert_eq!(lacks(&with(copies), defaults()), ["apps/web/.env.local"]);
        assert!(lacks(&with("worktree: {rebase: false}"), defaults()).is_empty());
        // A hook may bring them.
        let hook = "worktree: {hooks: {post_create: [scripts/setup]}}";
        assert!(lacks(&with(hook), none()).is_empty());
    }
}
