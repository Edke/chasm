//! Snapshots of removed worktrees, kept as refs under
//! `refs/chasm/removed/<handle>-<time>` in the project's repository.
//!
//! The ref names the worktree by its directory name made ref-safe; the
//! trailers keep the name as it was.
//!
//! A snapshot is shaped like a stash: a commit of the working files git
//! doesn't ignore, whose parents are the worktree's HEAD, which keeps its
//! commits reachable, and a commit of its index. Restoring checks out a new
//! branch at that HEAD, writes the working files, then puts back the
//! index alone, so staged, unstaged and untracked files come back as they
//! were. Its trailers name the worktree, branch and time, so the refs
//! describe themselves. Ignored files aren't kept. A snapshot expires after
//! [`EXPIRY_MS`].

use std::path::{Path, PathBuf};

use chasm_catalog::{Project, Tools};
use serde::{Deserialize, Serialize};

use crate::create::{self, CreatePlan, Source};
use crate::git;
use crate::inspect::Inspection;

pub const PREFIX: &str = "refs/chasm/removed/";
const LEGACY_PREFIX: &str = "refs/gasm/removed/";
/// How long a snapshot is kept: 30 days.
pub const EXPIRY_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const FORMAT: &str = "1";

/// A snapshot as its ref and trailers describe it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub scope: PathBuf,
    /// The full ref name.
    pub reference: String,
    pub oid: String,
    pub handle: String,
    pub branch: Option<String>,
    /// The branch's recorded base, if any.
    #[serde(default)]
    pub base: Option<String>,
    pub path: PathBuf,
    pub removed_ms: i64,
    pub head: Option<String>,
    /// Why it was removed: `manual`, `cleanup` or `merged`.
    #[serde(default)]
    pub reason: Option<String>,
    /// The pull request its removal went by.
    #[serde(default)]
    pub pr: Option<String>,
    /// The issue the worktree was made for.
    #[serde(default)]
    pub issue: Option<IssueRef>,
    pub index_tree: String,
    pub work_tree: String,
}

/// Why a worktree was removed, as its snapshot tells.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// `manual`, `cleanup` or `merged`.
    pub reason: Option<String>,
    /// The pull request the removal went by.
    pub pr: Option<String>,
    /// The issue the worktree was made for.
    pub issue: Option<IssueRef>,
}

/// A GitHub issue: its number means nothing outside its repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueRef {
    /// The repository's web URL.
    pub repo: String,
    pub number: u64,
}

impl IssueRef {
    fn url(&self) -> String {
        format!("{}/issues/{}", self.repo, self.number)
    }

    fn parse(url: &str) -> Option<Self> {
        let (repo, number) = url.rsplit_once("/issues/")?;
        Some(Self {
            repo: repo.to_owned(),
            number: number.parse().ok()?,
        })
    }
}

/// Commits what `inspection` found and points a new ref at it.
pub fn take(
    tools: &Tools,
    root: &Path,
    inspection: &Inspection,
    why: &Provenance,
    now_ms: i64,
) -> Result<Snapshot, String> {
    let token =
        (inspection.token.as_ref()).ok_or_else(|| match inspection.conflicted.is_empty() {
            true => crate::remove::unkept(&inspection.submodules, &inspection.nested).join("; "),
            false => "it has merge conflicts, which a snapshot can't keep".to_owned(),
        })?;
    let commit = |tree: &str, parents: &[&str], message: &str| -> Result<String, String> {
        let mut cmd = git::command(tools, root);
        let date = format!("@{} +0000", now_ms.div_euclid(1000));
        cmd.env("GIT_AUTHOR_NAME", "chasm")
            .env("GIT_AUTHOR_EMAIL", "chasm@localhost")
            .env("GIT_COMMITTER_NAME", "chasm")
            .env("GIT_COMMITTER_EMAIL", "chasm@localhost")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
        let mut args = vec!["commit-tree".to_owned(), tree.to_owned()];
        for p in parents {
            args.push("-p".into());
            args.push((*p).to_owned());
        }
        args.push("-m".into());
        args.push(message.to_owned());
        Ok(String::from_utf8_lossy(&git::run_with(cmd, args)?)
            .trim()
            .to_owned())
    };
    let head_parent: Vec<&str> = token.head.as_deref().into_iter().collect();
    let index = commit(
        &token.index_tree,
        &head_parent,
        &format!("index of {}", inspection.handle),
    )?;
    let mut trailers = format!(
        "Chasm-Snapshot: {FORMAT}\nChasm-Handle: {}\nChasm-Path: {}\nChasm-Removed-Ms: {now_ms}\nChasm-Index-Tree: {}\n",
        inspection.handle,
        inspection.path.display(),
        token.index_tree,
    );
    if let Some(branch) = &inspection.branch {
        trailers.push_str(&format!("Chasm-Branch: {branch}\n"));
    }
    if let Some(head) = &token.head {
        trailers.push_str(&format!("Chasm-Head: {head}\n"));
    }
    // One line each: a value with a line break would end its trailer.
    // A trailer holds one line, without the separators `list` splits on.
    let clean = |v: &Option<String>| {
        (v.as_deref())
            .filter(|v| !v.is_empty() && !v.contains(['\n', '\r', '\0', '\u{1}']))
            .map(str::to_owned)
    };
    let scope = crate::config::scope(&inspection.path)?.unwrap_or_default();
    trailers.push_str(&format!(
        "Chasm-Scope: {}\n",
        serde_json::to_string(&scope).map_err(|e| e.to_string())?
    ));
    let (reason, pr) = (clean(&why.reason), clean(&why.pr));
    let base = match &inspection.branch {
        Some(branch) => clean(&recorded_base(tools, root, branch)?),
        None => None,
    };
    if let Some(base) = &base {
        trailers.push_str(&format!("Chasm-Base: {base}\n"));
    }
    if let Some(reason) = &reason {
        trailers.push_str(&format!("Chasm-Reason: {reason}\n"));
    }
    if let Some(pr) = &pr {
        trailers.push_str(&format!("Chasm-Pr: {pr}\n"));
    }
    if let Some(issue) = &why.issue {
        trailers.push_str(&format!("Chasm-Issue: {}\n", issue.url()));
    }
    let message = format!(
        "chasm: removed worktree {}\n\n{trailers}",
        inspection.handle
    );
    let mut parents = head_parent.clone();
    parents.push(&index);
    let oid = commit(&token.work_tree, &parents, &message)?;
    let stamp = utc_stamp(now_ms);
    // A transliterated handle can be longer than the directory's name;
    // the ref's file name, with the stamp and `.lock`, must fit in 255.
    let name = match crate::config::slugify(&inspection.handle) {
        slug if slug.is_empty() => "worktree".to_owned(),
        mut slug => {
            slug.truncate(200);
            slug
        }
    };
    let mut last_error = String::from("every name is taken");
    for n in 1..=20 {
        let reference = match n {
            1 => format!("{PREFIX}{name}-{stamp}"),
            n => format!("{PREFIX}{name}-{stamp}-{n}"),
        };
        if git::maybe(tools, root, ["show-ref", "--verify", "-q", &reference])?.is_some() {
            continue;
        }
        // The empty old value makes it create-only.
        if let Err(e) = git::run(tools, root, ["update-ref", &reference, &oid, ""]) {
            last_error = e.into();
            continue;
        }
        return Ok(Snapshot {
            scope,
            reference,
            oid,
            handle: inspection.handle.clone(),
            branch: inspection.branch.clone(),
            base,
            path: inspection.path.clone(),
            removed_ms: now_ms,
            head: token.head.clone(),
            reason,
            pr,
            issue: why.issue.clone(),
            index_tree: token.index_tree.clone(),
            work_tree: token.work_tree.clone(),
        });
    }
    Err(format!(
        "cannot create a snapshot ref for {}: {last_error}",
        inspection.handle
    ))
}

/// The project's snapshots, newest first. Refs under the prefix that
/// aren't chasm snapshots are left out.
pub fn list(tools: &Tools, root: &Path) -> Result<Vec<Snapshot>, String> {
    let out = git::run(
        tools,
        root,
        [
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(tree)%00%(contents)%01",
            PREFIX,
            LEGACY_PREFIX,
        ],
    )?;
    let text = String::from_utf8_lossy(&out);
    let mut found: Vec<Snapshot> = text
        .split("\u{1}\n")
        .filter_map(|record| {
            let mut fields = record.splitn(4, '\0');
            let reference = fields.next()?.trim_start().to_owned();
            let oid = fields.next()?.to_owned();
            let work_tree = fields.next()?.to_owned();
            let contents = fields.next()?;
            let namespace = if reference.starts_with(LEGACY_PREFIX) {
                "Gasm-"
            } else {
                reference.strip_prefix(PREFIX)?;
                "Chasm-"
            };
            let trailer = |key: &str| {
                contents
                    .lines()
                    .find_map(|l| {
                        l.strip_prefix(namespace)?
                            .strip_prefix(key)?
                            .strip_prefix(": ")
                    })
                    .map(str::to_owned)
            };
            if trailer("Snapshot")? != FORMAT {
                return None;
            }
            Some(Snapshot {
                scope: match trailer("Scope") {
                    Some(text) => serde_json::from_str(&text).ok()?,
                    None => PathBuf::new(),
                },
                reference,
                oid,
                handle: trailer("Handle")?,
                branch: trailer("Branch"),
                base: trailer("Base"),
                path: trailer("Path")?.into(),
                removed_ms: trailer("Removed-Ms")?.parse().ok()?,
                head: trailer("Head"),
                reason: trailer("Reason"),
                pr: trailer("Pr"),
                issue: trailer("Issue").and_then(|url| IssueRef::parse(&url)),
                index_tree: trailer("Index-Tree")?,
                work_tree,
            })
        })
        .collect();
    found.sort_by_key(|s| std::cmp::Reverse(s.removed_ms));
    Ok(found)
}

/// Deletes `snapshot`'s ref if it still names it.
pub fn delete(tools: &Tools, root: &Path, snapshot: &Snapshot) -> Result<(), String> {
    git::run(
        tools,
        root,
        ["update-ref", "-d", &snapshot.reference, &snapshot.oid],
    )
    .map(drop)
    .map_err(String::from)
}

/// Deletes the snapshots older than [`EXPIRY_MS`] at `now_ms` but those
/// `keep` keeps, each only if its ref still names the snapshot read.
/// Returns the refs deleted.
pub fn expire(
    tools: &Tools,
    root: &Path,
    now_ms: i64,
    keep: impl Fn(&Snapshot) -> bool,
) -> Result<Vec<String>, String> {
    let mut deleted = Vec::new();
    for snapshot in list(tools, root)? {
        // Only Chasm's own refs are subject to its retention policy.
        if snapshot.reference.starts_with(PREFIX)
            && now_ms - snapshot.removed_ms > EXPIRY_MS
            && !keep(&snapshot)
        {
            let gone = git::run(
                tools,
                root,
                ["update-ref", "-d", &snapshot.reference, &snapshot.oid],
            );
            match gone {
                Ok(_) => deleted.push(snapshot.reference),
                // Another expiry deleted it first.
                Err(_)
                    if git::maybe(
                        tools,
                        root,
                        ["show-ref", "--verify", "-q", &snapshot.reference],
                    )?
                    .is_none() => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(deleted)
}

/// The snapshot `reference` names, a full ref or the part after
/// [`PREFIX`].
pub fn find(tools: &Tools, root: &Path, reference: &str) -> Result<Snapshot, String> {
    let full = if reference.starts_with(PREFIX) || reference.starts_with(LEGACY_PREFIX) {
        reference.to_owned()
    } else {
        format!("{PREFIX}{reference}")
    };
    list(tools, root)?
        .into_iter()
        .find(|s| s.reference == full)
        .ok_or_else(|| format!("no snapshot {reference}"))
}

/// A plan restoring `snapshot` as a new worktree: on its branch if that
/// is free, at its former path if that is free too, else
/// `<branch>-restored[-n]` at the config's path for it; with the config's
/// files and no hooks, which could change what is restored.
pub fn restore_plan(
    tools: &Tools,
    project: &Project,
    snapshot: &Snapshot,
) -> Result<CreatePlan, String> {
    let head = snapshot
        .head
        .clone()
        .ok_or("the snapshot's worktree had no commit to restore onto")?;
    let root = &project.root;
    // A Gasm snapshot's first parent is HEAD and its second holds the
    // staged files. Check the trailers against those objects before use.
    if snapshot.reference.starts_with(LEGACY_PREFIX) {
        let oid = &snapshot.oid;
        let objects = git::run(
            tools,
            root,
            [
                "rev-parse",
                &format!("{oid}^1"),
                &format!("{oid}^2^{{tree}}"),
            ],
        )?;
        if objects != format!("{head}\n{}\n", snapshot.index_tree).as_bytes() {
            return Err("the snapshot's recorded HEAD or index doesn't match its parents".into());
        }
    }
    let config = crate::config::scoped(root, &snapshot.scope, &tools.worktree)?.config();
    let wanted = snapshot
        .branch
        .clone()
        .unwrap_or_else(|| snapshot.handle.clone());
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    let base = create::resolved(
        &config
            .worktree_base(root, &tools.env)
            .map_err(|e| e.to_string())?,
    );
    for n in 0..100 {
        let branch = match n {
            0 => wanted.clone(),
            1 => format!("{wanted}-restored"),
            n => format!("{wanted}-restored-{n}"),
        };
        if git::branch_exists(tools, root, &branch)? {
            continue;
        }
        // On its own branch it goes back where it was, if that is free.
        let (handle, path) = match n {
            0 if create::check_free(&snapshot.path, &worktrees).is_ok() => {
                (snapshot.handle.clone(), snapshot.path.clone())
            }
            _ => {
                let handle = config.handle(&branch);
                let path = base.join(&handle);
                (handle, path)
            }
        };
        if create::check_free(&path, &worktrees).is_err() {
            continue;
        }
        let recorded_base = existing_base(tools, root, snapshot.base.as_deref())?;
        let source = Source::Snapshot {
            reference: snapshot.reference.clone(),
            head: head.clone(),
            index_tree: snapshot.index_tree.clone(),
            work_tree: snapshot.work_tree.clone(),
            kept: false,
            base: recorded_base,
        };
        let mut plan = create::build(project, &branch, handle, path, source, &config, false);
        // File sources can fall back to main while the branch keeps its scope.
        plan.rel_dir = snapshot.scope.clone();
        return Ok(plan);
    }
    Err(format!("no free branch name for {wanted}"))
}

/// The recorded base of `branch` in `root`'s local git config, if any.
fn recorded_base(tools: &Tools, root: &Path, branch: &str) -> Result<Option<String>, String> {
    for key in [
        "chasm-parent-branch",
        create::BASE_KEY,
        create::WORKMUX_BASE_KEY,
    ] {
        let full = format!("branch.{branch}.{key}");
        if let Some(base) = git::maybe(tools, root, ["config", "--local", "--get", &full])? {
            return Ok(Some(base));
        }
    }
    Ok(None)
}

/// `base` if it still names a local or remote-tracking branch in `root`.
pub(crate) fn existing_base(
    tools: &Tools,
    root: &Path,
    base: Option<&str>,
) -> Result<Option<String>, String> {
    let Some(base) = base else {
        return Ok(None);
    };
    let exists = git::branch_exists(tools, root, base)?
        || (base.contains('/')
            && git::commit(tools, root, &format!("refs/remotes/{base}"))?.is_some());
    Ok(exists.then(|| base.to_owned()))
}

/// `now_ms` as `YYYYMMDDTHHMMSSZ`.
fn utc_stamp(now_ms: i64) -> String {
    let secs = now_ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}
