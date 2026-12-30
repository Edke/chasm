//! What rebasing with uncommitted changes needs beside git's rebase:
//! merging changes set aside onto commits that moved, and going on with,
//! aborting and undoing a rebase.
//!
//! The changes are kept with [`changeset::keep`] and taken out of the files
//! with [`changeset::put`]; this says what they come to on another HEAD.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::time::Instant;

use chasm_catalog::{Tools, upstream};

use crate::changeset::{self, Change, Dirty, Entry, File, Kept, Kind, Scan, State};
use crate::{git, history};

/// The changes of `scan` that would stop a rebase or could be overwritten
/// by it, to set aside; an error for some that can't be.
pub fn to_set_aside(scan: &Scan) -> Vec<&Dirty> {
    (scan.files.iter())
        .filter(|f| !changeset::set_aside_leaves(f))
        .collect()
}

/// What putting changes back comes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Back {
    Ready {
        changes: Vec<Change>,
        /// Files that conflict, marked or as they were set aside.
        conflicts: Vec<String>,
    },
    /// These files conflict with the commits now below them.
    Conflicts(Vec<String>),
}

/// The changes `aside`, set aside at commit `from`, on HEAD `onto` with
/// nothing uncommitted. A file both have as it was comes back exactly,
/// staged or not; one the commits changed is merged and not staged, unless
/// all of its change was. With `markers`, conflicts are left in the files
/// for someone to resolve; what has no lines to mark comes back as it was
/// set aside.
pub fn put_back(
    tools: &Tools,
    top: &Path,
    aside: &Kept,
    from: &str,
    onto: &str,
    markers: bool,
) -> Result<Back, git::Error> {
    let kept: Vec<String> = aside.changes.iter().map(|c| c.path.clone()).collect();
    let work = (aside.work_tree.as_deref()).ok_or("the changes were kept without a tree")?;
    let Merged {
        tree: merged,
        conflicts,
        sides,
    } = merge(tools, top, from, onto, work)?;
    if !conflicts.is_empty() && !markers {
        return Ok(Back::Conflicts(conflicts));
    }
    let mut paths: BTreeSet<String> = kept.iter().cloned().collect();
    paths.extend(changed(tools, top, onto, &merged)?);
    let paths: Vec<String> = paths.into_iter().collect();
    let wanted: HashSet<&str> = paths.iter().map(String::as_str).collect();
    let tree = |rev: &str| changeset::entries(tools, top, rev, &wanted);
    let (old, new, theirs) = (tree(from)?, tree(onto)?, tree(work)?);
    let mut target = changeset::checked_out(tools, top, &merged, &paths)?;
    let mut clean = changeset::states(tools, top, &paths, &HashSet::new())?;
    let mut changes = Vec::new();
    for path in &paths {
        let before = clean.remove(path).ok_or("a path was listed twice")?;
        let was = aside.changes.iter().find(|c| c.path == *path);
        let after = match was {
            Some(was) if old.get(path) == new.get(path) => was.before.clone(),
            _ => {
                let mut merged = target.remove(path);
                // A conflict in a file with no lines to mark leaves the
                // commits' file in the merge: they have it already.
                if conflicts.contains(path)
                    && merged.as_ref().map(|(_, e)| e) == new.get(path)
                    && let Some(was) = was
                {
                    merged = match (&was.before.file, theirs.get(path)) {
                        (File::Absent {}, _) | (_, None) => None,
                        (file, Some(entry)) => Some((file.clone(), entry.clone())),
                    };
                } else if conflicts.contains(path)
                    && let Some((File::Regular { oid, .. }, _)) = &mut merged
                {
                    let text = git::run(tools, top, ["cat-file", "blob", oid])?;
                    *oid = changeset::hash_bytes(tools, top, &sides.named(&text))?;
                }
                let staged = was.is_some_and(|w| {
                    w.before.index.as_ref() == theirs.get(path) && w.before.index != w.after.index
                });
                let entry: Option<Entry> = match (&merged, staged && !conflicts.contains(path)) {
                    (Some((_, entry)), true) => Some(entry.clone()),
                    (None, true) => None,
                    (_, false) => new.get(path).cloned(),
                };
                State {
                    file: merged.map_or(File::Absent {}, |(file, _)| file),
                    index: entry,
                    intent: false,
                }
            }
        };
        if before != after {
            changes.push(Change {
                path: path.clone(),
                before,
                after,
            });
        }
    }
    Ok(Back::Ready { changes, conflicts })
}

/// What a merge gives: its tree, with conflicts marked in it, and the files
/// in conflict.
struct Merged {
    tree: String,
    conflicts: Vec<String>,
    sides: Sides,
}

/// The commits git merged, which are of no branch and name the sides of
/// each conflict it marked.
struct Sides {
    base: String,
    ours: String,
    theirs: String,
}

impl Sides {
    /// `text` with each side of its conflicts named by what it is.
    fn named(&self, text: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len());
        for line in text.split_inclusive(|&b| b == b'\n') {
            let name = |mark: u8, full: &str, name: &str| {
                let run = line.iter().take_while(|&&b| b == mark).count();
                let label = line.get(run..)?.strip_prefix(b" ").filter(|_| run > 0)?;
                // The base's is cut short.
                let hash = label.iter().take_while(|b| b.is_ascii_hexdigit()).count();
                let known = hash >= 4 && full.as_bytes().starts_with(&label[..hash]);
                known.then(|| [&line[..=run], name.as_bytes(), &label[hash..]].concat())
            };
            let named = name(b'<', &self.ours, "the branch")
                .or_else(|| name(b'|', &self.base, "before both"))
                .or_else(|| name(b'>', &self.theirs, "set aside"));
            match named {
                Some(named) => out.extend(named),
                None => out.extend(line),
            }
        }
        out
    }
}

/// Merges `work`, made from commit `from`, onto commit `onto`.
fn merge(
    tools: &Tools,
    top: &Path,
    from: &str,
    onto: &str,
    work: &str,
) -> Result<Merged, git::Error> {
    // Commits that share `from`'s tree alone, so that is what git merges
    // against: the real ones share another once they are rebased.
    let commit = |tree: &str, parent: Option<&str>| -> Result<String, git::Error> {
        let mut cmd = git::command(tools, top);
        for who in ["AUTHOR", "COMMITTER"] {
            cmd.env(format!("GIT_{who}_NAME"), "chasm")
                .env(format!("GIT_{who}_EMAIL"), "chasm@localhost")
                .env(format!("GIT_{who}_DATE"), "@0 +0000");
        }
        let mut args = vec!["commit-tree", tree, "-m", "chasm"];
        args.extend(parent.into_iter().flat_map(|p| ["-p", p]));
        Ok(String::from_utf8_lossy(&git::run_with(cmd, args)?)
            .trim()
            .to_owned())
    };
    let base = commit(&format!("{from}^{{tree}}"), None)?;
    let ours = commit(&format!("{onto}^{{tree}}"), Some(&base))?;
    let theirs = commit(work, Some(&base))?;
    let mut cmd = git::command(tools, top);
    cmd.args([
        "merge-tree",
        "--write-tree",
        "--name-only",
        "--no-messages",
        "-z",
        &ours,
        &theirs,
    ]);
    let out = git::output_by(&mut cmd, None)?;
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(git::Error::ended(git::failed(&cmd, &out), out.status));
    }
    let mut fields = (out.stdout.split(|&b| b == 0))
        .filter(|f| !f.is_empty())
        .map(|f| String::from_utf8_lossy(f).into_owned());
    let tree = fields.next().ok_or("git merge-tree wrote no tree")?;
    let mut conflicts: Vec<String> = fields.collect();
    conflicts.sort();
    conflicts.dedup();
    Ok(Merged {
        tree,
        conflicts,
        sides: Sides { base, ours, theirs },
    })
}

/// The paths that differ between two commits or trees.
fn changed(tools: &Tools, top: &Path, a: &str, b: &str) -> Result<Vec<String>, git::Error> {
    let args = ["diff-tree", "-r", "-z", "--no-renames", "--name-only", a, b];
    let out = git::run(tools, top, args)?;
    Ok(out
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect())
}

/// The files of `scan` still in conflict: with conflict markers in them, or
/// that git can't mark, until they are added.
pub fn unresolved(tools: &Tools, top: &Path, scan: &Scan) -> Result<Vec<String>, git::Error> {
    let conflicted: Vec<&str> = (scan.files.iter())
        .filter(|f| f.kind == Kind::Unmerged)
        .map(|f| f.path.as_str())
        .collect();
    unresolved_of(tools, top, &conflicted)
}

/// Those of the files `conflicted`, which git has unmerged, that are still
/// in conflict, as [`unresolved`] tells them.
pub fn unresolved_of(
    tools: &Tools,
    top: &Path,
    conflicted: &[&str],
) -> Result<Vec<String>, git::Error> {
    if conflicted.is_empty() {
        return Ok(Vec::new());
    }
    let out = git::run(tools, top, ["ls-files", "--unmerged", "-z"])?;
    let mut sides: HashSet<(String, u8)> = HashSet::new();
    for record in out.split(|&b| b == 0) {
        let Some(at) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        // `mode oid stage`; only a regular file has lines to mark.
        if record.starts_with(b"100") {
            let path = String::from_utf8_lossy(&record[at + 1..]).into_owned();
            sides.insert((path, record[at - 1]));
        }
    }
    let mut out = Vec::new();
    for &path in conflicted {
        let both = b"23"
            .iter()
            .all(|side| sides.contains(&(path.to_owned(), *side)));
        if !both || !marked_as_text(tools, top, path)? || !resolved(&top.join(path)) {
            out.push(path.to_owned());
        }
    }
    Ok(out)
}

/// Whether git merges `path` by lines: its attributes may name another way.
fn marked_as_text(tools: &Tools, top: &Path, path: &str) -> Result<bool, git::Error> {
    let out = git::run(tools, top, ["check-attr", "-z", "merge", "--", path])?;
    let value = out.split(|&b| b == 0).nth(2).unwrap_or_default();
    Ok(matches!(value, b"unspecified" | b"set" | b"text"))
}

/// Whether the text file at `path` has no conflict markers.
fn resolved(path: &Path) -> bool {
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(text) = std::fs::read(path) else {
        return false;
    };
    !text.contains(&0)
        && !(text.split(|&b| b == b'\n')).any(|line| {
            [&b"<<<<<<<"[..], b"|||||||", b">>>>>>>"]
                .iter()
                .any(|marker| line.starts_with(marker))
        })
}

/// Goes on with the rebase stopped at `top` with the files of `scan` as
/// they are, none of them unresolved. Untracked files and submodules at
/// other commits aren't taken in.
pub fn go_on(tools: &Tools, top: &Path, scan: &Scan) -> Result<(), git::Error> {
    let mut changed = Vec::new();
    for file in &scan.files {
        let tracked = file.head.is_some() || file.index.is_some() || file.kind == Kind::Unmerged;
        if tracked && matches!(file.kind, Kind::File | Kind::Unmerged) {
            if file.unnamed {
                return Err(format!("the name of {} isn't UTF-8", file.path).into());
            }
            changed.extend_from_slice(file.path.as_bytes());
            changed.push(0);
        }
    }
    if !changed.is_empty() {
        let args = ["update-index", "--add", "--remove", "-z", "--stdin"];
        git::unlocked(|| git::run_fed(git::leased(tools, top), args, &changed))?;
    }
    through(tools, top, None, go_on_once(tools, top, None))
}

fn go_on_once(tools: &Tools, top: &Path, by: Option<Instant>) -> Result<(), git::Error> {
    finish_pick(tools, top)?;
    let mut cmd = git::leased(tools, top);
    // Each commit keeps its message: git opens no editor for `:`.
    cmd.env("GIT_EDITOR", ":").env("GIT_SEQUENCE_EDITOR", ":");
    git::run_with_by(cmd, ["rebase", "--continue"], by).map(drop)
}

/// Makes the commit git was about to when it died. It applies a commit's
/// changes, then locks the index again to commit them, and exits at once if
/// another process has it locked. Its list has that commit as done by then,
/// so `--continue` refuses the staged changes, or leaves out a commit that
/// has none. Does nothing for a rebase stopped any other way.
fn finish_pick(tools: &Tools, top: &Path) -> Result<(), git::Error> {
    let own = git::text(tools, top, ["rev-parse", "--absolute-git-dir"])?;
    let own = Path::new(&own);
    let state = own.join("rebase-merge");
    // git names the commit it stopped at wherever it stops by itself.
    if !state.is_dir() || state.join("stopped-sha").exists() {
        return Ok(());
    }
    // These have git give the commit other dates than `git commit` would.
    if state.join("cdate_is_adate").exists() || state.join("ignore_date").exists() {
        return Ok(());
    }
    let Some(pick) = git::commit(tools, top, "CHERRY_PICK_HEAD")? else {
        return Ok(());
    };
    let done = std::fs::read(state.join("done")).unwrap_or_default();
    let done = String::from_utf8_lossy(&done);
    let mut last = done.lines().next_back().unwrap_or_default().split(' ');
    if last.next() != Some("pick") || last.next() != Some(&pick) {
        return Ok(());
    }
    let sign = std::fs::read_to_string(state.join("gpg_sign_opt")).unwrap_or_default();
    let sign = match sign.trim_end() {
        "" => "--no-gpg-sign",
        sign => sign,
    };
    // The author and date are those of CHERRY_PICK_HEAD.
    let mut cmd = git::leased(tools, top);
    cmd.env("GIT_REFLOG_ACTION", "rebase (pick)");
    cmd.args(["commit", "--quiet", "--no-verify", "--allow-empty"])
        .args(["--allow-empty-message", "--cleanup=verbatim", sign, "-F"]);
    git::run_with(cmd, [own.join("MERGE_MSG")])?;
    // Has `--continue` tell what the commit became, for its notes and hooks.
    std::fs::write(state.join("stopped-sha"), format!("{pick}\n"))
        .map_err(|e| format!("cannot write the rebase's state: {e}").into())
}

/// Takes a rebase that `ended` further where all that stopped it is another
/// process that had the index locked, as each of its commits locks it. git
/// then stops with nothing in conflict, and that commit still to be made.
/// Git is stopped at `deadline` if given.
fn through(
    tools: &Tools,
    top: &Path,
    deadline: Option<Instant>,
    mut ended: Result<(), git::Error>,
) -> Result<(), git::Error> {
    let mut at = None;
    let mut by = Instant::now() + git::index_wait();
    while let Err(e) = &ended {
        if !e.index_locked() || under_way(tools, top)?.is_none() {
            break;
        }
        let scan = changeset::scan(tools, top)?;
        if scan.files.iter().any(|f| f.kind == Kind::Unmerged) {
            break;
        }
        // The wait is for one commit: a long rebase may meet many.
        if at != scan.head {
            by = Instant::now() + git::index_wait();
            at = scan.head;
        }
        if Instant::now() >= by {
            break;
        }
        git::index_poll();
        ended = go_on_once(tools, top, deadline);
    }
    ended
}

/// Puts the branch and the files back to before the rebase stopped at
/// `top`.
pub fn abort(tools: &Tools, top: &Path) -> Result<(), git::Error> {
    git::unlocked(|| git::run_leased(tools, top, ["rebase", "--abort"])).map(drop)
}

/// Rebases what is checked out at `top` onto commit `onto`, only its
/// commits after `from` where given ([`history::replay_from`]). No other
/// branch moves with it, whatever the config says, as undoing it moves one
/// back.
pub fn start(tools: &Tools, top: &Path, onto: &str, from: Option<&str>) -> Result<(), git::Error> {
    let mut args = vec!["rebase", "--no-autostash", "--no-update-refs"];
    match from {
        Some(from) => args.extend(["--onto", onto, "--end-of-options", from]),
        None => args.extend(["--end-of-options", onto]),
    }
    let ended = git::unlocked_while(
        || git::run_leased(tools, top, &args).map(drop),
        || matches!(under_way(tools, top), Ok(None)),
    );
    through(tools, top, None, ended)
}

/// Puts the commits that the branch checked out at `top` has and commit
/// `onto`, the remote's copy of it, lacks on top of that. Merges among them
/// stay merges. Hooks and signing run as in any rebase, but git is stopped
/// at `deadline`, as one of them may wait for an answer.
pub fn put_on_top(
    tools: &Tools,
    top: &Path,
    onto: &str,
    deadline: Instant,
) -> Result<(), git::Error> {
    let args = [
        "rebase",
        "--quiet",
        "--no-autostash",
        "--no-update-refs",
        "--no-autosquash",
        "--rebase-merges=no-rebase-cousins",
        "--end-of-options",
        onto,
    ];
    let ended = git::unlocked_while(
        || {
            let mut cmd = git::leased(tools, top);
            cmd.env("GIT_EDITOR", ":")
                .env("GIT_SEQUENCE_EDITOR", ":")
                .env("GIT_TERMINAL_PROMPT", "0");
            git::run_with_by(cmd, args, Some(deadline)).map(drop)
        },
        || matches!(under_way(tools, top), Ok(None)),
    );
    through(tools, top, Some(deadline), ended)
}

/// Records that `branch`, which was at commit `before`, had its own commits
/// put on top of others, up to `after`, so that those of a branch made from
/// the old ones aren't taken for its own ([`upstream::not_own`]). Forgets
/// the earlier records once no branch needs any of them: one may lead to
/// another.
pub fn record_rewritten(
    tools: &Tools,
    top: &Path,
    branch: &str,
    before: &str,
    after: &str,
    deadline: Instant,
) -> Result<(), git::Error> {
    let reference = format!("{}{branch}/{after}", upstream::REWRITTEN);
    git::run(tools, top, ["update-ref", &reference, before])?;
    let mut old = upstream::rewritten(tools, top, branch, deadline)?;
    old.retain(|old| old.reference != reference);
    let needed = |old: &upstream::Rewritten| {
        let count = |others: &[&str]| {
            let args = ["rev-list", "--count", &old.before, "--not", &old.after];
            git::text_by(tools, top, [&args, others].concat(), Some(deadline))
        };
        // A branch deleted while git reads them would fail git.
        let branches = ["--ignore-missing", "--branches"];
        match (count(&[]), count(&branches)) {
            (Ok(all), Ok(in_none)) => all != in_none,
            // Its commits are gone, or git ran out of time.
            _ => Instant::now() >= deadline,
        }
    };
    if !old.iter().any(needed) {
        for old in &old {
            git::run(tools, top, ["update-ref", "-d", &old.reference])?;
        }
    }
    Ok(())
}

/// Refuses checking out `commit` at `top` if that would write over files
/// git ignores, which nothing keeps.
pub fn keeps_ignored(tools: &Tools, top: &Path, commit: &str) -> Result<(), git::Error> {
    let overwritten = crate::checkpoint::overwritten_ignored(tools, top, commit)?;
    match overwritten.is_empty() {
        true => Ok(()),
        false => Err(format!(
            "it would overwrite files git ignores: {}",
            overwritten.join(", ")
        )
        .into()),
    }
}

/// Moves the branch checked out at `top`, with nothing uncommitted, back to
/// `commit`. Refuses to write over files git ignores.
pub fn move_to(tools: &Tools, top: &Path, commit: &str) -> Result<(), git::Error> {
    keeps_ignored(tools, top, commit)?;
    git::unlocked(|| git::run_leased(tools, top, ["reset", "-q", "--keep", commit])).map(drop)
}

/// The rebase under way at `top`, whichever way it was started.
pub fn under_way(tools: &Tools, top: &Path) -> Result<Option<history::Rebase>, git::Error> {
    history::rebase(tools, top, None)
}

#[cfg(test)]
mod tests;
