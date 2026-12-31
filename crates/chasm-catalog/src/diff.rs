//! Local diff stats of worktrees: changes against a base commit.
//!
//! The base of the main checkout is its HEAD. The base of a linked worktree
//! is its merge base with its target branch, falling back to the main
//! checkout's HEAD when no target is known. Commits that only the remote's
//! copy of the target has aren't the worktree's either ([`crate::upstream`]).
//! A branch started from a commit is counted from that ([`Target::Commit`]).
//! Untracked files that
//! aren't ignored are added as intent-to-add to a private copy of the
//! worktree's index, and one `git diff <base>` compares that commit with the
//! worktree. Commits since the base, staged and unstaged edits, and
//! untracked files count together, and an edit that undoes an earlier one
//! cancels it. Untracked nested repositories don't count.
//!
//! A worktree has two stats: the branch's, from the base, and the
//! uncommitted one, from its own HEAD, counted through the same private
//! index (workmux's split: the branch stat includes the uncommitted work). A worktree whose
//! index is empty or missing, never checked out, has no stat: every file
//! of its HEAD would count as deleted.

use crate::git_path;
use chasm_core::os::MetadataExt;
use chasm_core::text::is_hex_oid;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::proc::Run;
use crate::{Catalog, Tools, Worktree, upstream};

/// Larger diffs have no stat rather than a partial one.
const STDOUT_CAP: usize = 16 * 1024 * 1024;
/// Larger indexes are not copied; their worktrees have no stat.
const INDEX_CAP: u64 = 256 * 1024 * 1024;
/// Worktrees whose diff stats are read at once.
const DIFF_WORKERS: usize = 4;

/// Changes of a worktree against its base, untracked files included.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffStat {
    /// Changed paths; a rename counts once.
    pub files: u64,
    /// Added lines; binary files add none.
    pub added: u64,
    /// Deleted lines; binary files delete none.
    pub deleted: u64,
}

/// A worktree's two diff stats, and how far its HEAD is past the base.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorktreeStat {
    /// Everything since the base, uncommitted work and untracked files
    /// included.
    pub branch: DiffStat,
    /// Staged and unstaged edits and untracked files, against HEAD.
    pub uncommitted: DiffStat,
    /// Commits from the base to HEAD.
    pub commits: u64,
}

/// What the changes of a worktree's branch are counted from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The local branch it merges into.
    Branch(String),
    /// The commit it started from, which is no branch and not part of the
    /// main branch. Once a rebase took the branch off that commit, its
    /// changes start where it left either of the two last.
    Commit {
        /// None once the repository no longer has it.
        oid: Option<String>,
        /// Its short hash.
        name: String,
        /// The main branch.
        main: String,
        /// What else has commits that aren't the branch's own
        /// ([`upstream::not_own`]).
        theirs: Vec<String>,
    },
}

impl Target {
    /// What it is called: the branch, or the commit's short hash.
    pub fn name(&self) -> &str {
        match self {
            Self::Branch(name) | Self::Commit { name, .. } => name,
        }
    }

    /// The branch [`upstream::not_own`] tells more commits of that aren't
    /// the worktree's own.
    pub fn branch(&self) -> &str {
        match self {
            Self::Branch(name) | Self::Commit { main: name, .. } => name,
        }
    }

    /// The revisions whose commits aren't the worktree's own, but for
    /// what [`upstream::not_own`] tells of a [`Self::Branch`].
    pub fn revisions(&self) -> Vec<String> {
        let branch = format!("refs/heads/{}", self.branch());
        match self {
            Self::Commit { oid, theirs, .. } => (oid.iter().cloned())
                .chain([branch])
                .chain(theirs.clone())
                .collect(),
            Self::Branch(_) => vec![branch],
        }
    }

    /// The one of `shared` that changes start from: the latest commits HEAD
    /// shares with [`Self::revisions`], as `git merge-base --all` prints
    /// them. The commit the branch started from comes first, as merging
    /// the main branch makes that one's latest commit shared too.
    pub fn start<'a>(&self, shared: &'a str) -> Option<&'a str> {
        let started = match self {
            Self::Commit { oid, .. } => oid.as_deref(),
            Self::Branch(_) => None,
        };
        (shared.lines().find(|oid| Some(*oid) == started)).or_else(|| shared.lines().next())
    }
}

/// The part of a stat fixed by the checkout HEAD and target. Reuse only
/// within one catalog load and while the repository's refs and config
/// remain unchanged.
#[derive(Clone, Debug)]
pub struct DiffBasis {
    head: String,
    target: Option<Target>,
    base: String,
    commits: u64,
    /// When HEAD was committed, in Unix milliseconds; `None` when git
    /// couldn't tell.
    committed_ms: Option<i64>,
}

impl DiffBasis {
    /// The commit checked out.
    pub fn head(&self) -> &str {
        &self.head
    }

    /// When the checkout's HEAD commit was made (its committer date), in
    /// Unix milliseconds.
    pub fn committed_ms(&self) -> Option<i64> {
        self.committed_ms
    }
}

/// One checkout's catalog index, resolved target and reusable stat inputs.
pub struct DiffRequest {
    pub index: usize,
    pub target: Option<Target>,
    pub previous: Option<DiffBasis>,
}

/// Whether to retry a stat, wait for a checkout, or reload the catalog.
#[derive(Debug)]
pub enum DiffRead {
    Ready(WorktreeStat, DiffBasis),
    Unavailable,
    WrongCheckout,
    HeadChanged { oid: Vec<u8>, branch: String },
    Failed,
}

impl Catalog {
    /// The diff stats of each worktree, aligned with `worktrees`. A worktree
    /// gets `None` when it is bare, prunable, or unborn, when its base can't
    /// be found, when git fails, or when its `timeout` runs out, after which
    /// its git processes are killed.
    ///
    /// Four worktrees at most are read at once; each one's
    /// `timeout` starts when its reading does.
    /// `targets` gives each worktree's target by catalog index.
    pub fn diff_stats(
        &self,
        tools: &Tools,
        timeout: Duration,
        targets: &[Option<Target>],
    ) -> Vec<Option<WorktreeStat>> {
        let all: Vec<_> = (0..self.worktrees.len())
            .map(|index| DiffRequest {
                index,
                target: targets.get(index).cloned().flatten(),
                previous: None,
            })
            .collect();
        self.diff_stats_for(tools, timeout, &all)
            .into_iter()
            .map(|result| match result {
                DiffRead::Ready(stat, _) => Some(stat),
                _ => None,
            })
            .collect()
    }

    /// Like [`Self::diff_stats`], in the order of the requested catalog
    /// indices. A previous successful read can supply its [`DiffBasis`].
    pub fn diff_stats_for(
        &self,
        tools: &Tools,
        timeout: Duration,
        selected: &[DiffRequest],
    ) -> Vec<DiffRead> {
        let next = AtomicUsize::new(0);
        let stats: Vec<_> = selected.iter().map(|_| OnceLock::new()).collect();
        let theirs = Theirs::default();
        let workers = selected.len().min(DIFF_WORKERS);
        let work = || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(request) = selected.get(i) else {
                    return;
                };
                let stat = Instant::now()
                    .checked_add(timeout)
                    .and_then(|deadline| diff_stat(tools, self, request, &theirs, deadline).ok());
                let _ = stats[i].set(stat);
            }
        };
        // This thread is one of the workers.
        std::thread::scope(|scope| {
            for _ in 1..workers {
                scope.spawn(work);
            }
            work();
        });
        stats
            .into_iter()
            .map(|stat| stat.into_inner().flatten().unwrap_or(DiffRead::Failed))
            .collect()
    }
}

fn checkout_fields<'a>(output: &'a [u8], git_dir: &Path) -> Option<&'a [u8]> {
    let fields = output.strip_prefix(b"\n")?;
    #[cfg(windows)]
    {
        let end = fields.iter().position(|&b| b == b'\n')?;
        // Windows Path compares separators and drive letters component-wise.
        (Path::new(&git_path(&fields[..end])) == git_dir).then_some(&fields[end + 1..])
    }
    #[cfg(unix)]
    fields
        .strip_prefix(git_dir.as_os_str().as_encoded_bytes())?
        .strip_prefix(b"\n")
}

fn diff_stat(
    tools: &Tools,
    catalog: &Catalog,
    request: &DiffRequest,
    theirs: &Theirs,
    deadline: Instant,
) -> Result<DiffRead, String> {
    let worktree = catalog
        .worktrees
        .get(request.index)
        .ok_or("unknown checkout")?;
    let git_dir = &catalog.project.git_dir;
    if worktree.bare || worktree.prunable.is_some() {
        return Ok(DiffRead::Unavailable);
    }
    let identity = || {
        worktree
            .path
            .join(".git")
            .metadata()
            .map(|m| (m.dev(), m.ino()))
            .map_err(|e| e.to_string())
    };
    let Ok(before) = identity() else {
        return Ok(DiffRead::WrongCheckout);
    };
    // Ask for HEAD alongside the index. The ref can move between the
    // catalog listing and the first watch, without a HEAD log event.
    let output = git(
        tools,
        &worktree.path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-prefix",
            "--git-common-dir",
            "--git-path",
            "index",
            "--revs-only",
            "HEAD",
            "--symbolic-full-name",
            "HEAD",
        ],
        &[],
        deadline,
    )?;
    // A locked worktree can remain listed after another repository takes
    // its place. Require a checkout root and the catalog's common directory
    // before interpreting HEAD, even when both repositories share a commit.
    let Some(output) = checkout_fields(&output, git_dir) else {
        return Ok(DiffRead::WrongCheckout);
    };
    let mut fields = trim_newline(output).rsplitn(3, |&b| b == b'\n');
    let branch = fields.next().map(String::from_utf8_lossy);
    let oid = fields.next();
    let changed = || DiffRead::HeadChanged {
        oid: oid.unwrap_or_default().to_vec(),
        branch: branch.as_deref().unwrap_or_default().to_owned(),
    };
    let Some(head) = commit(worktree) else {
        return Ok(
            if !oid.is_some_and(|s| is_hex_oid(&String::from_utf8_lossy(s))) {
                DiffRead::Unavailable
            } else {
                changed()
            },
        );
    };
    if oid != Some(head.as_bytes())
        || branch.as_deref() != Some(worktree.branch.as_deref().unwrap_or("HEAD"))
    {
        return Ok(changed());
    }
    let index = fields.next().ok_or("missing index path")?;
    let previous = request
        .previous
        .as_ref()
        .filter(|b| b.head == head && b.target == request.target);
    let (base, without) = match previous {
        Some(basis) => (basis.base.clone(), Vec::new()),
        None => {
            let target = request.target.as_ref();
            let start = catalog.diff_start(tools, request.index, target, theirs, deadline)?;
            (start.base, start.without)
        }
    };
    let live = Live::from_index(tools, &worktree.path, &[], deadline, index)?;
    // A checkout that never finished, or was made with `--no-checkout`,
    // lacks every file of its HEAD; that is no change the branch made. An
    // empty index is a checkout's only when HEAD has files.
    if live.unpopulated
        && !git(tools, &worktree.path, &["ls-tree", "HEAD"], &[], deadline)?.is_empty()
    {
        return Ok(DiffRead::Unavailable);
    }
    let env = live.env();
    let numstat = |from: &str| {
        let out = git(
            tools,
            &worktree.path,
            &[
                "-c",
                "core.splitIndex=false",
                "diff",
                "--numstat",
                "-z",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-relative",
                "--find-renames",
                "--ignore-submodules=dirty",
                from,
                "--",
            ],
            &env,
            deadline,
        )?;
        parse_numstat(&out)
    };
    let branch = numstat(&base)?;
    let committed_ms = match previous {
        Some(basis) => basis.committed_ms,
        None => committed_ms(tools, &worktree.path, head, deadline),
    };
    let (uncommitted, commits) = if base == head {
        (branch, 0)
    } else if let Some(basis) = previous {
        (numstat(head)?, basis.commits)
    } else {
        let mut args = vec!["rev-list", "--count", head, "--not", &base];
        args.extend(without.iter().map(String::as_str));
        let count = git(tools, &worktree.path, &args, &[], deadline)?;
        let commits = String::from_utf8_lossy(trim_newline(&count))
            .parse()
            .map_err(|_| "rev-list printed no count".to_owned())?;
        (numstat(head)?, commits)
    };
    // Each Git process resolves the checkout path independently.
    if identity().ok() != Some(before) {
        return Ok(DiffRead::WrongCheckout);
    }
    Ok(DiffRead::Ready(
        WorktreeStat {
            branch,
            uncommitted,
            commits,
        },
        DiffBasis {
            head: head.to_owned(),
            target: request.target.clone(),
            base,
            commits,
            committed_ms,
        },
    ))
}

/// When `commit` was made, its committer date, in Unix milliseconds.
fn committed_ms(tools: &Tools, dir: &Path, commit: &str, deadline: Instant) -> Option<i64> {
    let out = git(
        tools,
        dir,
        &["show", "-s", "--format=%ct", commit, "--"],
        &[],
        deadline,
    )
    .ok()?;
    let secs: i64 = String::from_utf8_lossy(trim_newline(&out)).parse().ok()?;
    secs.checked_mul(1000)
}

/// What has commits that branches lack and that aren't a worktree's own
/// ([`upstream::not_own`]), read once for all worktrees with the same
/// target.
#[derive(Default)]
pub(crate) struct Theirs(Mutex<HashMap<String, Vec<String>>>);

impl Theirs {
    fn of(
        &self,
        tools: &Tools,
        dir: &Path,
        branch: &str,
        deadline: Instant,
    ) -> Result<Vec<String>, String> {
        let mut known = self.0.lock().unwrap();
        if let Some(found) = known.get(branch) {
            return Ok(found.clone());
        }
        let found = upstream::not_own(tools, dir, branch, deadline)?;
        known.insert(branch.to_owned(), found.clone());
        Ok(found)
    }
}

/// Where a worktree's branch changes start.
struct Start {
    base: String,
    /// What else has commits that aren't the branch's own.
    without: Vec<String>,
}

impl From<String> for Start {
    fn from(base: String) -> Self {
        Self {
            base,
            without: Vec::new(),
        }
    }
}

impl Catalog {
    /// The commit the worktree's branch changes are counted from.
    pub(crate) fn diff_base(
        &self,
        tools: &Tools,
        at: usize,
        target: Option<&Target>,
        deadline: Instant,
    ) -> Result<String, String> {
        self.diff_start(tools, at, target, &Theirs::default(), deadline)
            .map(|start| start.base)
    }

    fn diff_start(
        &self,
        tools: &Tools,
        at: usize,
        target: Option<&Target>,
        theirs: &Theirs,
        deadline: Instant,
    ) -> Result<Start, String> {
        let worktree = &self.worktrees[at];
        if worktree.bare || worktree.prunable.is_some() {
            return Err("no checkout".into());
        }
        let head = commit(worktree).ok_or("unborn HEAD")?;
        if at == 0 {
            return Ok(head.to_owned().into());
        }
        // A target branch need not be checked out anywhere. Keep the
        // fast path for branches at the main checkout's HEAD.
        let main = &self.worktrees[0];
        let from_commit = matches!(target, Some(Target::Commit { .. }));
        let mut others = match target {
            Some(target) if from_commit || main.branch_name() != Some(target.name()) => {
                target.revisions()
            }
            _ => vec![commit(main).ok_or("unborn main HEAD")?.to_owned()],
        };
        if others[0] == head {
            return Ok(head.to_owned().into());
        }
        let theirs = match target.map(Target::branch).or(main.branch_name()) {
            // Among the target's revisions already.
            _ if from_commit => Vec::new(),
            Some(name) => theirs.of(tools, &self.project.root, name, deadline)?,
            None => Vec::new(),
        };
        // The base alone tells the branch's commits from one other's.
        let several = from_commit || !theirs.is_empty();
        others.extend(theirs);
        // The latest commit HEAD shares with any of them.
        let mut args = vec!["merge-base", "--all", head];
        args.extend(others.iter().map(String::as_str));
        let out = git(tools, &worktree.path, &args, &[], deadline)?;
        let shared = String::from_utf8_lossy(trim_newline(&out));
        let base = match target {
            Some(target) => target.start(&shared),
            None => shared.lines().next(),
        };
        let base = base.unwrap_or_default().to_owned();
        if !is_hex_oid(&base) {
            return Err(format!("merge-base printed {shared:?}"));
        }
        Ok(Start {
            base,
            without: if several { others } else { Vec::new() },
        })
    }
}

/// A private copy of a worktree's index with its untracked files that
/// aren't ignored added as intent-to-add, so a `git diff` through it
/// compares a commit or tree with every file of the worktree. Given
/// `pathspecs`, only untracked files they match are added.
pub(crate) struct Live {
    scratch: tempfile::TempDir,
    index: std::path::PathBuf,
    /// The worktree's own index had no entries, or there was none: so
    /// for a HEAD with files, the worktree isn't checked out.
    pub(crate) unpopulated: bool,
}

impl Live {
    pub(crate) fn new(
        tools: &Tools,
        dir: &Path,
        pathspecs: &[&str],
        deadline: Instant,
    ) -> Result<Self, String> {
        let index = git(
            tools,
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            &[],
            deadline,
        )?;
        Self::from_index(tools, dir, pathspecs, deadline, trim_newline(&index))
    }

    fn from_index(
        tools: &Tools,
        dir: &Path,
        pathspecs: &[&str],
        deadline: Instant,
        index: &[u8],
    ) -> Result<Self, String> {
        let scratch = tempfile::Builder::new()
            .prefix("chasm-diff-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let mut live = Self {
            index: scratch.path().join("index"),
            scratch,
            unpopulated: false,
        };
        copy_index(Path::new(&git_path(index)), &live.index)?;
        live.unpopulated = index_entries(&live.index) == Some(0);
        // `git diff` and `git add` take the index lock, `git diff` to refresh
        // stat-only changes even with optional locks off. On a private copy, a
        // killed git can't leave the worktree's index locked. A full index, so
        // writes go nowhere beside the copy.
        let env = live.env();
        let mut args = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
        args.extend(pathspecs);
        let untracked = git(tools, dir, &args, &env, deadline)?;
        // A nested repository is listed as a directory; adding it would make a
        // gitlink that `git diff` can't hash without a commit.
        let files: Vec<&[u8]> = untracked
            .split(|&b| b == 0)
            .filter(|path| !path.is_empty() && !path.ends_with(b"/"))
            .collect();
        if !files.is_empty() {
            let list = live.scratch.path().join("untracked");
            let mut bytes = files.join(&0u8);
            bytes.push(0);
            std::fs::write(&list, bytes).map_err(|e| e.to_string())?;
            let from_file = format!("--pathspec-from-file={}", list.display());
            git(
                tools,
                dir,
                &[
                    "--literal-pathspecs",
                    "-c",
                    "core.splitIndex=false",
                    "add",
                    "--intent-to-add",
                    "--pathspec-file-nul",
                    &from_file,
                ],
                &env,
                deadline,
            )?;
        }
        Ok(live)
    }

    /// What git runs with to use the copy.
    pub(crate) fn env(&self) -> [(&'static str, &OsStr); 1] {
        [("GIT_INDEX_FILE", self.index.as_os_str())]
    }
}

/// HEAD's commit id, or `None` when unborn or unknown.
pub(crate) fn commit(worktree: &Worktree) -> Option<&str> {
    worktree
        .head
        .as_deref()
        .filter(|head| is_hex_oid(head) && head.bytes().any(|b| b != b'0'))
}

/// Copies the index with its modification time, which git compares with
/// file times to tell whether a file changed within the index's own
/// timestamp granularity. Its bytes are copied, not cloned as `std::fs::copy`
/// does: macOS tells watchers of a cloned file that it changed, so reading a
/// worktree's changes would count as one.
fn copy_index(from: &Path, to: &Path) -> Result<(), String> {
    let copy = || -> std::io::Result<Result<(), String>> {
        // git replaces the index by renaming, so the open file's time is
        // its contents' time.
        // A repository with nothing added yet has no index.
        let mut source = match std::fs::File::open(from) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Ok(())),
            source => source?,
        };
        let meta = source.metadata()?;
        if meta.len() > INDEX_CAP {
            return Ok(Err("the index is too large to copy".into()));
        }
        let mut target = std::fs::File::create_new(to)?;
        std::io::copy(&mut source, &mut target)?;
        target.set_modified(meta.modified()?)?;
        Ok(Ok(()))
    };
    copy().map_err(|e| format!("copy {}: {e}", from.display()))?
}

/// How many entries the index at `path` has: 0 when there is no index,
/// `None` when it can't be read.
fn index_entries(path: &Path) -> Option<u32> {
    use std::io::Read;
    let mut header = [0u8; 12];
    match std::fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(0),
        Err(_) => return None,
        Ok(mut file) => file.read_exact(&mut header).ok()?,
    }
    (&header[..4] == b"DIRC").then(|| u32::from_be_bytes(header[8..12].try_into().unwrap()))
}

pub(crate) fn trim_newline(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

/// Runs git in `dir` until `deadline` and returns all of its stdout.
pub(crate) fn git(
    tools: &Tools,
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    git_capped(tools, dir, args, env, deadline, STDOUT_CAP)?
        .ok_or_else(|| format!("git {} output is incomplete", args.join(" ")))
}

/// Runs git in `dir` until `deadline` and returns all of its stdout, or
/// `None` once that passes `cap` bytes, when git is stopped.
pub(crate) fn git_capped(
    tools: &Tools,
    dir: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    deadline: Instant,
    cap: usize,
) -> Result<Option<Vec<u8>>, String> {
    let timeout = deadline.saturating_duration_since(Instant::now());
    if timeout.is_zero() {
        return Err("out of time".into());
    }
    let mut cmd = tools.command(&tools.git);
    cmd.arg("--no-pager")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("LC_ALL", "C")
        .envs(env.iter().copied());
    let mut run = Run::spawn(&mut cmd, cap).map_err(|e| e.to_string())?;
    run.stop_at_cap();
    let status = run.wait(timeout).map_err(|e| e.to_string())?;
    if run.stdout_truncated {
        return Ok(None);
    }
    let Some(status) = status else {
        return Err(format!("git {} timed out", args.join(" ")));
    };
    if !status.success() {
        return Err(format!(
            "git {} failed ({status}): {}",
            args.join(" "),
            run.log().text
        ));
    }
    if !run.stdout_eof {
        return Err(format!("git {} output is incomplete", args.join(" ")));
    }
    Ok(Some(std::mem::take(&mut run.stdout)))
}

/// Sums `git diff --numstat -z`: records of `added\tdeleted\tpath\0`, or
/// `added\tdeleted\t\0old\0new\0` for a rename or copy. Binary files have
/// `-` counts.
pub(crate) fn parse_numstat(bytes: &[u8]) -> Result<DiffStat, String> {
    let mut stat = DiffStat::default();
    if bytes.is_empty() {
        return Ok(stat);
    }
    let body = bytes
        .strip_suffix(b"\0")
        .ok_or("numstat output is not NUL-terminated")?;
    let mut fields = body.split(|&b| b == 0);
    while let Some(record) = fields.next() {
        let mut columns = record.splitn(3, |&b| b == b'\t');
        let (Some(added), Some(deleted), Some(path)) =
            (columns.next(), columns.next(), columns.next())
        else {
            return Err(format!(
                "malformed numstat record {:?}",
                String::from_utf8_lossy(record)
            ));
        };
        if path.is_empty() && (fields.next().is_none() || fields.next().is_none()) {
            return Err("numstat output ends inside a rename".into());
        }
        let count = |field: &[u8]| -> Result<u64, String> {
            if field == b"-" {
                return Ok(0);
            }
            std::str::from_utf8(field)
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| format!("bad numstat count {:?}", String::from_utf8_lossy(field)))
        };
        stat.files += 1;
        stat.added = stat.added.saturating_add(count(added)?);
        stat.deleted = stat.deleted.saturating_add(count(deleted)?);
    }
    Ok(stat)
}
