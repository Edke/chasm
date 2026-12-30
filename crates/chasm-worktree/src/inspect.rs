//! What removing a worktree would lose, and a [`Token`] that binds a
//! removal to what was shown.
//!
//! The working files are hashed into git objects through a copy of the
//! worktree's index, so the worktree's own index never changes: the index
//! as a tree, then every file git doesn't ignore as a second tree. Those
//! trees are the token's evidence of the files, so any write to a file
//! git would keep, even one already dirty, changes the token, and the
//! snapshot is made of the same trees. Ignored files are listed, not kept.

use std::fs;
use std::path::{Path, PathBuf};

use chasm_catalog::{Project, Tools};
use serde::{Deserialize, Serialize};

use crate::git;

/// Commits listed by name; the rest are only counted.
const LISTED_COMMITS: usize = 20;

/// A worktree as removing it would find it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspection {
    /// Canonical, as git lists it.
    pub path: PathBuf,
    pub handle: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    /// The project's main worktree, which can't be removed.
    pub main: bool,
    /// Why git has it locked, if it does.
    pub locked: Option<String>,
    /// Its checkout never finished: git stopped writing its files, so
    /// those missing are no change, and the `initializing` lock it left
    /// doesn't keep it from being removed.
    #[serde(default)]
    pub interrupted: bool,
    /// Tracked paths with staged or unstaged changes.
    pub changed: Vec<String>,
    /// Untracked paths git doesn't ignore; a directory ends in `/`.
    pub untracked: Vec<String>,
    /// Ignored paths, which a snapshot doesn't keep; a directory ends in
    /// `/`.
    pub ignored: Vec<String>,
    /// Paths with merge conflicts, which a snapshot can't keep.
    pub conflicted: Vec<String>,
    /// Populated submodules with changes or untracked files of their own,
    /// which a snapshot can't keep: it records only the commit each is at.
    #[serde(default)]
    pub submodules: Vec<String>,
    /// Git repositories inside it that nothing tracks as a submodule, which
    /// a snapshot can't keep: it records only the commit each is at, not
    /// its files.
    #[serde(default)]
    pub nested: Vec<String>,
    /// Commits on HEAD that no remote-tracking branch, tag or other local
    /// branch has, newest first, at most [`LISTED_COMMITS`]: those only
    /// its branch keeps, or on a detached HEAD those no branch keeps.
    pub unpushed: Vec<Commit>,
    pub unpushed_count: u64,
    /// How many of those the snapshots of removed worktrees keep.
    #[serde(default)]
    pub snapshotted: u64,
    pub upstream: Upstream,
    /// What to remove it by; none while it has merge conflicts or dirty
    /// submodules, which a snapshot can't keep.
    pub token: Option<Token>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    pub oid: String,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Upstream {
    /// HEAD is detached.
    Detached,
    /// The branch tracks nothing.
    None,
    /// The branch tracks `name`, which is gone.
    Gone { name: String },
    Tracking {
        name: String,
        ahead: u64,
        behind: u64,
    },
}

/// The evidence an inspection showed. A removal goes ahead only if the
/// worktree still matches it ([`Token::changes`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    /// The index, as a tree.
    pub index_tree: String,
    /// Every file git doesn't ignore, as a tree.
    pub work_tree: String,
    pub ignored: Vec<String>,
    /// How many commits on HEAD no other branch, tag or remote has.
    #[serde(default)]
    pub unpushed_count: u64,
    /// As [`Inspection::snapshotted`].
    #[serde(default)]
    pub snapshotted: u64,
}

impl Token {
    /// The token as the text a client passes back.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("a token serializes")
    }

    pub fn decode(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|e| format!("not an inspection token: {e}"))
    }

    /// What changed in `now` since `self` was shown, in words; nothing if
    /// the removal may go ahead. Ignored paths that went away are no change.
    pub fn changes(&self, now: &Token) -> Vec<String> {
        let mut changes = Vec::new();
        if self.path != now.path {
            changes.push("it is another worktree".into());
        }
        if self.branch != now.branch {
            changes.push("its branch changed".into());
        }
        if self.head != now.head {
            changes.push("HEAD moved".into());
        }
        if self.index_tree != now.index_tree {
            changes.push("the index changed".into());
        }
        if self.work_tree != now.work_tree {
            changes.push("files changed".into());
        }
        let shown: std::collections::HashSet<&String> = self.ignored.iter().collect();
        for path in &now.ignored {
            if !shown.contains(path) {
                changes.push(format!("ignored {path} appeared"));
            }
        }
        // Removed together, one worktree's branch may have had another's
        // commits: its snapshot has them now.
        if now.unpushed_count.saturating_sub(now.snapshotted) > self.unpushed_count {
            changes.push("a commit is no longer on another branch, a tag or a remote".into());
        }
        changes
    }
}

impl Inspection {
    /// Whether removing it takes off its lock: the one a checkout that
    /// never finished left.
    pub fn unlocks(&self) -> bool {
        self.interrupted && self.locked.as_deref() == Some("initializing")
    }
}

/// Inspects `path`, a worktree of `project`.
pub fn inspect(tools: &Tools, project: &Project, path: &Path) -> Result<Inspection, String> {
    let path =
        chasm_core::os::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    let worktree = worktrees
        .iter()
        .find(|w| w.path == path)
        .ok_or_else(|| format!("{} isn't a worktree of {}", path.display(), project.name()))?;
    let branch = worktree.branch_name().map(str::to_owned);
    let head = git::maybe(tools, &path, ["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let mut status = status(tools, &path, true, true)?;
    status.ignored.retain(|p| !leaves_nothing(&path, p));
    for sub in local_submodules(tools, &path)? {
        if !status.submodules.contains(&sub) {
            status.submodules.push(sub);
        }
    }
    let interrupted =
        head.is_some() && interrupted(tools, &path, worktree.locked.as_deref(), &status)?;
    let (unpushed, unpushed_count) = match &head {
        Some(_) => unpushed(tools, &path, branch.as_deref())?,
        None => (Vec::new(), 0),
    };
    let snapshotted = match unpushed_count {
        0 => 0,
        n => n - unsnapshotted_count(tools, &path, branch.as_deref())?.min(n),
    };
    let upstream = match &branch {
        Some(branch) => upstream(tools, &path, branch)?,
        None => Upstream::Detached,
    };
    let trees = match status.conflicted.is_empty() && status.submodules.is_empty() {
        true if interrupted => {
            let scratch = crate::checkpoint::Scratch::new(tools, &path)?;
            let over = scratch.trees_over_head(tools)?;
            status.changed = over.changed;
            status.untracked = over.added;
            Some(over.trees)
        }
        true => Some(crate::checkpoint::Scratch::new(tools, &path)?.trees(tools)?),
        false => None,
    };
    let nested = match &trees {
        Some((_, work_tree)) => nested_repos(tools, &path, work_tree, head.as_deref())?,
        None => Vec::new(),
    };
    let trees = trees.filter(|_| nested.is_empty());
    let token = trees.map(|(index_tree, work_tree)| Token {
        path: path.clone(),
        head: head.clone(),
        branch: branch.clone(),
        index_tree,
        work_tree,
        ignored: status.ignored.clone(),
        unpushed_count,
        snapshotted,
    });
    Ok(Inspection {
        handle: path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        main: path == project.root,
        locked: worktree.locked.clone(),
        interrupted,
        path,
        branch,
        head,
        changed: status.changed,
        untracked: status.untracked,
        ignored: status.ignored,
        conflicted: status.conflicted,
        submodules: status.submodules,
        nested,
        unpushed,
        unpushed_count,
        snapshotted,
        upstream,
        token,
    })
}

/// What cleanup's light pass reads of a worktree: its files' status and
/// commits, without hashing its files or scanning processes.
#[derive(Clone, Debug, Default)]
pub struct Light {
    pub changed: Vec<String>,
    pub untracked: Vec<String>,
    /// As [`Inspection::ignored`].
    pub ignored: Vec<String>,
    pub conflicted: Vec<String>,
    /// Submodules whose commits only this worktree has, which removing it
    /// loses without any change showing in its status.
    pub local_submodules: Vec<String>,
    /// As [`Inspection::unpushed_count`]; 0 unless counted.
    pub unpushed_count: u64,
    /// As [`Inspection::interrupted`].
    pub interrupted: bool,
}

impl Light {
    /// As [`Inspection::unlocks`], for a worktree git has locked for
    /// `locked`.
    pub fn unlocks(&self, locked: Option<&str>) -> bool {
        self.interrupted && locked == Some("initializing")
    }
}

/// [`Light`] of the worktree at `path`, whose HEAD is on `branch` and
/// which git has locked for `locked`, with its unpushed commits counted
/// only if `count_unpushed`.
pub fn light(
    tools: &Tools,
    path: &Path,
    branch: Option<&str>,
    locked: Option<&str>,
    count_unpushed: bool,
) -> Result<Light, String> {
    let mut status = status(tools, path, false, false)?;
    status.ignored.retain(|p| !leaves_nothing(path, p));
    let head = git::maybe(tools, path, ["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let interrupted = head.is_some() && interrupted(tools, path, locked, &status)?;
    if interrupted {
        let over = crate::checkpoint::Scratch::new(tools, path)?.trees_over_head(tools)?;
        status.changed = over.changed;
        status.untracked = over.added;
    }
    let unpushed_count = match count_unpushed {
        true => unpushed_count(tools, path, branch)?,
        false => 0,
    };
    Ok(Light {
        changed: status.changed,
        untracked: status.untracked,
        ignored: status.ignored,
        conflicted: status.conflicted,
        local_submodules: local_submodules(tools, path)?,
        unpushed_count,
        interrupted,
    })
}

/// A local branch as cleanup reads it, all of a repository's at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    /// When its tip was committed.
    pub committed_ms: i64,
    /// Its upstream is a remote's branch, and that is gone.
    pub upstream_gone: bool,
}

/// The local branches of the repository at `path`, by name.
pub fn branches(
    tools: &Tools,
    path: &Path,
) -> Result<std::collections::HashMap<String, Branch>, String> {
    let out = git::text(
        tools,
        path,
        [
            "for-each-ref",
            "--format=%(refname:lstrip=2)%00%(committerdate:unix)%00%(upstream:remotename)%00%(upstream:track,nobracket)",
            "refs/heads",
        ],
    )?;
    Ok(out
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let name = fields.next()?.to_owned();
            let committed: i64 = fields.next()?.parse().ok()?;
            // A local branch's upstream (remote ".") isn't a remote's.
            let remote = fields.next().unwrap_or_default();
            let track = fields.next().unwrap_or_default();
            Some((
                name,
                Branch {
                    committed_ms: committed * 1000,
                    upstream_gone: !remote.is_empty() && remote != "." && track == "gone",
                },
            ))
        })
        .collect())
}

/// When HEAD of the worktree at `path` was committed; none without a
/// commit.
pub fn head_committed_ms(tools: &Tools, path: &Path) -> Option<i64> {
    let out = git::maybe(tools, path, ["log", "-1", "--format=%ct", "HEAD"]).ok()??;
    out.parse::<i64>().ok().map(|s| s * 1000)
}

#[derive(Default)]
struct Status {
    changed: Vec<String>,
    /// How many of `changed` are only deleted, in the index or the files.
    deleted: usize,
    untracked: Vec<String>,
    ignored: Vec<String>,
    conflicted: Vec<String>,
    /// As [`Inspection::submodules`].
    submodules: Vec<String>,
}

/// The worktree's files' status; with `fsmonitor`, as the repository's
/// file system monitor, if it has one, tells it; with `submodules`, every
/// submodule's own changes and untracked files, whatever the config says
/// to ignore. An ignored directory is
/// one entry, which git lists without reading what is in it: a build or
/// dependency directory can hold hundreds of thousands of files.
fn status(tools: &Tools, path: &Path, fsmonitor: bool, submodules: bool) -> Result<Status, String> {
    let mut cmd = git::command(tools, path);
    // Reading doesn't refresh the index, whose mtime tells of activity.
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    if !fsmonitor {
        cmd.args(["-c", "core.fsmonitor=false"]);
    }
    let mut args = vec![
        "status",
        "--porcelain=v2",
        "-z",
        "--untracked-files=normal",
        "--ignored=matching",
    ];
    if submodules {
        args.push("--ignore-submodules=none");
    }
    let out = git::run_with(cmd, args)?;
    let mut status = Status::default();
    let mut records = out.split(|&b| b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let text = String::from_utf8_lossy(record);
        let field = |n: usize| {
            text.splitn(n + 1, ' ')
                .nth(n)
                .unwrap_or_default()
                .to_owned()
        };
        match record[0] {
            b'1' => {
                if matches!(text.split(' ').nth(1), Some("D." | ".D")) {
                    status.deleted += 1;
                }
                if dirty_submodule(&text) {
                    status.submodules.push(field(8));
                }
                status.changed.push(field(8));
            }
            b'2' => {
                if dirty_submodule(&text) {
                    status.submodules.push(field(9));
                }
                status.changed.push(field(9));
                // The rename's original path follows as its own record.
                records.next();
            }
            b'u' => status.conflicted.push(field(10)),
            b'?' => status.untracked.push(field(1)),
            b'!' => status.ignored.push(field(1)),
            _ => {}
        }
    }
    Ok(status)
}

/// Whether a changed-entry record of `git status --porcelain=v2` is of a
/// submodule with changes or untracked files: its `<sub>` field is
/// `S<c><m><u>`.
fn dirty_submodule(record: &str) -> bool {
    record.split(' ').nth(2).is_some_and(|sub| {
        let sub = sub.as_bytes();
        sub.len() == 4 && sub[0] == b'S' && (sub[2] == b'M' || sub[3] == b'U')
    })
}

/// The paths of `git ls-tree -r -z` or `ls-files -s -z` `out` that are
/// gitlinks (mode 160000).
pub(crate) fn gitlinks(out: &[u8]) -> Vec<String> {
    out.split(|&b| b == 0)
        .filter(|e| e.starts_with(b"160000 "))
        .filter_map(|e| {
            let at = e.iter().position(|&b| b == b'\t')?;
            Some(String::from_utf8_lossy(&e[at + 1..]).into_owned())
        })
        .collect()
}

/// Git repositories in the files of `work_tree` that HEAD doesn't track
/// as gitlinks: `git add` records only the commit each is at, so their
/// files would be lost.
fn nested_repos(
    tools: &Tools,
    path: &Path,
    work_tree: &str,
    head: Option<&str>,
) -> Result<Vec<String>, String> {
    let now = gitlinks(&git::run(
        tools,
        path,
        ["ls-tree", "-r", "-z", "--full-tree", work_tree],
    )?);
    if now.is_empty() {
        return Ok(now);
    }
    let tracked = match head {
        Some(head) => gitlinks(&git::run(
            tools,
            path,
            ["ls-tree", "-r", "-z", "--full-tree", head],
        )?),
        None => Vec::new(),
    };
    Ok(now.into_iter().filter(|p| !tracked.contains(p)).collect())
}

/// The populated submodules of the linked worktree at `path` whose own
/// repository lives only in it, or in the files of it, and holds commits
/// that the submodule's remotes and the main repository's copy of it lack:
/// removing the worktree deletes them, whether or not its status shows
/// the submodule's commit as changed.
fn local_submodules(tools: &Tools, path: &Path) -> Result<Vec<String>, String> {
    let abs = |arg: &str| -> Result<PathBuf, String> {
        Ok(PathBuf::from(git::text(
            tools,
            path,
            ["rev-parse", "--path-format=absolute", arg],
        )?))
    };
    let admin = abs("--absolute-git-dir")?;
    let common = abs("--git-common-dir")?;
    if admin == common {
        return Ok(Vec::new());
    }
    let index = git::run(tools, path, ["ls-files", "--stage", "-z"])?;
    let mut local = Vec::new();
    for sub in gitlinks(&index) {
        let dir = path.join(&sub);
        if fs::symlink_metadata(dir.join(".git")).is_err() {
            continue;
        }
        let Some(gitdir) = git::maybe(
            tools,
            &dir,
            ["rev-parse", "--path-format=absolute", "--absolute-git-dir"],
        )?
        .map(PathBuf::from) else {
            continue;
        };
        let gitdir = chasm_core::os::canonicalize(&gitdir).unwrap_or(gitdir);
        let admin = chasm_core::os::canonicalize(&admin).unwrap_or(admin.clone());
        let common = chasm_core::os::canonicalize(&common).unwrap_or(common.clone());
        if !(gitdir.starts_with(&admin) || !gitdir.starts_with(&common)) {
            continue;
        }
        // The copy the main repository keeps under the same name.
        let kept = gitdir
            .strip_prefix(admin.join("modules"))
            .ok()
            .map(|name| common.join("modules").join(name))
            .filter(|dir| dir.exists());
        let only_here = git::text(
            tools,
            &dir,
            [
                "rev-list",
                "--max-count=64",
                "HEAD",
                "--branches",
                "--not",
                "--remotes",
                "--tags",
            ],
        )?;
        let mut lost = false;
        for oid in only_here.lines() {
            let there = match &kept {
                Some(kept) => git::maybe(
                    tools,
                    kept,
                    [
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{oid}^{{commit}}"),
                    ],
                )?
                .is_some(),
                None => false,
            };
            if !there {
                lost = true;
                break;
            }
        }
        if lost {
            local.push(sub);
        }
    }
    Ok(local)
}

/// How old an index lock is before it is taken as left by a git that
/// stopped rather than one still writing.
const STALE_LOCK: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether the checkout of the worktree at `path` never finished: git
/// writes a worktree's index only once its files are written, so one
/// without an index, and no git writing it now, stopped partway. Without
/// an index nothing was staged in it, so laying its files over HEAD loses
/// nothing.
fn interrupted(
    tools: &Tools,
    path: &Path,
    locked: Option<&str>,
    status: &Status,
) -> Result<bool, String> {
    if !status.conflicted.is_empty() || (locked != Some("initializing") && status.deleted == 0) {
        return Ok(false);
    }
    let admin = PathBuf::from(git::text(tools, path, ["rev-parse", "--absolute-git-dir"])?);
    if fs::symlink_metadata(admin.join("index")).is_ok() {
        return Ok(false);
    }
    let writing = fs::metadata(admin.join("index.lock")).is_ok_and(|m| {
        m.modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_none_or(|age| age < STALE_LOCK)
    });
    Ok(!writing)
}

/// Whether the ignored `entry` of the worktree at `root` holds nothing
/// removing it loses: a symbolic link, whose target stays, an empty
/// directory tree, workmux's own directory of agent prompts, or what a
/// tool's disposable cache holds.
fn leaves_nothing(root: &Path, entry: &str) -> bool {
    let at = root.join(entry.trim_end_matches('/'));
    if fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
        return true;
    }
    if in_cache_dir(root, entry) {
        return true;
    }
    if entry.ends_with('/') && has_no_files(&at) {
        return true;
    }
    if let Some(name) = entry.strip_prefix(".workmux/")
        && name.starts_with("PROMPT-")
        && name.ends_with(".md")
        && !name.contains('/')
    {
        return fs::symlink_metadata(&at).is_ok_and(|m| m.is_file());
    }
    entry == ".workmux/"
        && fs::read_dir(&at).is_ok_and(|mut files| {
            files.all(|f| {
                f.is_ok_and(|f| {
                    let name = f.file_name().to_string_lossy().into_owned();
                    f.file_type().is_ok_and(|t| t.is_file())
                        && name.starts_with("PROMPT-")
                        && name.ends_with(".md")
                })
            })
        })
}

/// Whether `dir` holds no files at any depth (only empty directories). Any
/// unreadable directory or non-directory entry (file, symlink, etc.) counts
/// as holding something.
fn has_no_files(dir: &Path) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            let Ok(kind) = entry.file_type() else {
                return false;
            };
            if !kind.is_dir() {
                return false;
            }
            stack.push(entry.path());
        }
    }
    true
}

/// Whether the ignored `entry` is, or lies in, a directory of `root` that
/// a tool marks as its disposable cache, by the convention that it can be
/// rebuilt: it holds a `CACHEDIR.TAG`, or its own `.gitignore` ignores
/// everything with a lone `*`, as `.pytest_cache` and `.ruff_cache` do.
fn in_cache_dir(root: &Path, entry: &str) -> bool {
    let path = Path::new(entry.trim_end_matches('/'));
    // A directory entry may be the cache itself; a file's own directory
    // is its first candidate.
    let first = match entry.ends_with('/') {
        true => Some(path),
        false => path.parent(),
    };
    first
        .into_iter()
        .flat_map(Path::ancestors)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| is_cache_dir(&root.join(dir)))
}

/// The header a `CACHEDIR.TAG` starts with, by the Cache Directory
/// Tagging Specification.
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

fn is_cache_dir(dir: &Path) -> bool {
    if has_cache_tag(&dir.join("CACHEDIR.TAG")) {
        return true;
    }
    let Ok(ignore) = fs::read_to_string(dir.join(".gitignore")) else {
        return false;
    };
    let mut rules = ignore
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'));
    rules.next() == Some("*") && rules.next().is_none()
}

/// Whether `tag` is a regular file that starts with
/// [`CACHEDIR_SIGNATURE`]: any file of that name would hide real work.
fn has_cache_tag(tag: &Path) -> bool {
    use std::io::Read;
    if !fs::symlink_metadata(tag).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let mut head = Vec::with_capacity(CACHEDIR_SIGNATURE.len());
    fs::File::open(tag)
        .and_then(|f| {
            f.take(CACHEDIR_SIGNATURE.len() as u64)
                .read_to_end(&mut head)
        })
        .is_ok_and(|_| head == CACHEDIR_SIGNATURE)
}

/// The arguments after `HEAD` that leave the commits only it has, on
/// `branch`.
fn not_elsewhere(branch: Option<&str>) -> Vec<String> {
    let mut not = vec![
        // A branch deleted while git reads them, as by another removal,
        // fails git without this. It holds for what comes after it: a HEAD
        // that can't be read must fail, or its commits would count as none.
        "--ignore-missing".to_owned(),
        "--not".to_owned(),
        "--remotes".to_owned(),
        "--tags".to_owned(),
    ];
    if let Some(branch) = branch {
        // A pattern for --branches leaves out refs/heads/; a branch name
        // has no glob characters.
        not.push(format!("--exclude={branch}"));
    }
    not.push("--branches".to_owned());
    not
}

fn unpushed_count(tools: &Tools, path: &Path, branch: Option<&str>) -> Result<u64, String> {
    count(tools, path, not_elsewhere(branch))
}

/// [`unpushed_count`], without what the snapshots of removed worktrees keep.
fn unsnapshotted_count(tools: &Tools, path: &Path, branch: Option<&str>) -> Result<u64, String> {
    let mut not = not_elsewhere(branch);
    not.push(format!("--glob={}*", crate::snapshot::PREFIX));
    count(tools, path, not)
}

/// How many commits HEAD has but for those `not` leaves out.
fn count(tools: &Tools, path: &Path, not: Vec<String>) -> Result<u64, String> {
    let mut count = vec![
        "rev-list".to_owned(),
        "--count".to_owned(),
        "HEAD".to_owned(),
    ];
    count.extend(not);
    git::text(tools, path, &count)?
        .parse()
        .map_err(|e| format!("bad commit count: {e}"))
}

/// The commits on HEAD that no remote or tag has, nor a local branch
/// but `branch`, HEAD's.
fn unpushed(
    tools: &Tools,
    path: &Path,
    branch: Option<&str>,
) -> Result<(Vec<Commit>, u64), String> {
    let count = unpushed_count(tools, path, branch)?;
    if count == 0 {
        return Ok((Vec::new(), 0));
    }
    let mut log = vec![
        "log".to_owned(),
        "-z".to_owned(),
        "--format=%H%x00%s".to_owned(),
        format!("--max-count={LISTED_COMMITS}"),
        "HEAD".to_owned(),
    ];
    log.extend(not_elsewhere(branch));
    let log = git::run(tools, path, &log)?;
    let fields: Vec<String> = log
        .split(|&b| b == 0)
        .map(|f| String::from_utf8_lossy(f).trim().to_owned())
        .collect();
    let commits = fields
        .chunks(2)
        .filter(|c| c.len() == 2 && !c[0].is_empty())
        .map(|c| Commit {
            oid: c[0].clone(),
            subject: c[1].clone(),
        })
        .collect();
    Ok((commits, count))
}

fn upstream(tools: &Tools, path: &Path, branch: &str) -> Result<Upstream, String> {
    let line = git::text(
        tools,
        path,
        [
            "for-each-ref",
            "--format=%(upstream:short)%00%(upstream:track,nobracket)",
            &format!("refs/heads/{branch}"),
        ],
    )?;
    let (name, track) = line.split_once('\0').unwrap_or((&line, ""));
    if name.is_empty() {
        return Ok(Upstream::None);
    }
    if track == "gone" {
        return Ok(Upstream::Gone { name: name.into() });
    }
    let count = |word: &str| {
        track
            .split(", ")
            .find_map(|part| part.strip_prefix(word)?.trim().parse().ok())
            .unwrap_or(0)
    };
    Ok(Upstream::Tracking {
        name: name.into(),
        ahead: count("ahead "),
        behind: count("behind "),
    })
}

/// For each of `trees`, whether every entry of it is in one of `kept`, by
/// path, mode and object: what is in it would be recovered from them. A
/// tree that is one of `kept` is covered without reading either, and
/// each tree is read once.
pub(crate) fn covered(
    tools: &Tools,
    dir: &Path,
    trees: &[&str],
    kept: &[&str],
) -> Result<Vec<bool>, String> {
    let entries = |tree: &str| -> Result<std::collections::HashSet<Vec<u8>>, String> {
        let out = git::run(tools, dir, ["ls-tree", "-r", "-z", "--full-tree", tree])?;
        Ok(out
            .split(|&b| b == 0)
            .filter(|e| !e.is_empty())
            .map(<[u8]>::to_vec)
            .collect())
    };
    let mut known: Option<std::collections::HashSet<Vec<u8>>> = None;
    let mut out: Vec<bool> = Vec::with_capacity(trees.len());
    for (i, tree) in trees.iter().enumerate() {
        if kept.contains(tree) {
            out.push(true);
            continue;
        }
        if let Some(same) = trees[..i].iter().position(|t| t == tree) {
            out.push(out[same]);
            continue;
        }
        if known.is_none() {
            let mut all = std::collections::HashSet::new();
            for (j, k) in kept.iter().enumerate() {
                if !kept[..j].contains(k) {
                    all.extend(entries(k)?);
                }
            }
            known = Some(all);
        }
        out.push(entries(tree)?.is_subset(known.as_ref().expect("built above")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{commit, git, head, repo, tools};

    #[test]
    fn commits_are_counted_while_a_branch_goes_but_not_without_head() {
        let tmp = repo(&[("a", "1")]);
        let root = tmp.path();
        git(root, &["switch", "-q", "-c", "topic"]);
        write(root, "a", "2");
        commit(root, "only here");
        // Git fails on it as on a branch deleted after git listed it.
        write(
            root,
            ".git/refs/heads/going",
            &format!("{}\n", "1".repeat(40)),
        );
        let count = || unpushed(&tools(), root, Some("topic")).map(|(_, count)| count);
        assert_eq!(count(), Ok(1));

        let head = head(root);
        let (dir, file) = head.trim().split_at(2);
        fs::remove_file(root.join(".git/objects").join(dir).join(file)).unwrap();
        assert!(count().is_err());
    }

    fn write(root: &Path, file: &str, text: &str) {
        let at = root.join(file);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
    }

    #[test]
    fn a_cache_that_ignores_itself_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, ".acme-cache/.gitignore", "*\n");
        write(root, ".acme-cache/index.bin", "");
        write(root, "tools/deep/.gitignore", "# all of it\n*\n");
        write(root, "tools/deep/sub/x.bin", "");
        assert!(leaves_nothing(root, ".acme-cache/"));
        assert!(leaves_nothing(root, ".acme-cache/.gitignore"));
        assert!(leaves_nothing(root, ".acme-cache/index.bin"));
        assert!(leaves_nothing(root, "tools/deep/sub/x.bin"));
        assert!(leaves_nothing(root, "tools/deep/sub/"));
    }

    #[test]
    fn a_directory_with_a_cache_tag_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "out/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        );
        write(root, "out/a/b.o", "");
        assert!(leaves_nothing(root, "out/"));
        assert!(leaves_nothing(root, "out/a/b.o"));
    }

    #[test]
    fn a_cache_tag_without_its_signature_leaves_the_directory_counted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "work/CACHEDIR.TAG", "not a cache\n");
        write(root, "work/data.db", "");
        // Only the start counts; a truncated signature isn't one.
        write(root, "short/CACHEDIR.TAG", "Signature: 8a477f597d28d172");
        write(root, "short/data.db", "");
        assert!(!leaves_nothing(root, "work/"));
        assert!(!leaves_nothing(root, "work/data.db"));
        assert!(!leaves_nothing(root, "short/data.db"));
    }

    #[test]
    fn real_ignored_files_still_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "data/app.db", "");
        // A partial ignore file doesn't make its directory a cache.
        write(root, "notes/.gitignore", "*.tmp\n");
        write(root, "notes/todo.tmp", "");
        write(root, "mixed/.gitignore", "*\n!keep.txt\n");
        write(root, "mixed/app.db", "");
        write(root, ".env", "");
        assert!(!leaves_nothing(root, "data/app.db"));
        assert!(!leaves_nothing(root, "notes/todo.tmp"));
        assert!(!leaves_nothing(root, "mixed/app.db"));
        assert!(!leaves_nothing(root, ".env"));
        // The cache check stays inside the worktree.
        assert!(!leaves_nothing(root, "data/"));
    }

    #[test]
    fn empty_ignored_folders_leave_nothing_but_a_deep_file_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".aven")).unwrap();
        fs::create_dir_all(root.join("ios/.swiftpm/xcode")).unwrap();
        write(root, "deep/a/b/c/file.txt", "keep");
        assert!(leaves_nothing(root, ".aven/"));
        assert!(leaves_nothing(root, "ios/.swiftpm/"));
        assert!(!leaves_nothing(root, "deep/"));
    }
}
