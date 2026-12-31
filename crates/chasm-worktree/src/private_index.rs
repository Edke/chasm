//! Private-index working-tree capture helpers shared between rewind
//! checkpoints ([`crate::checkpoint`]), removal inspection
//! ([`crate::inspect`]), and file transfers ([`crate::transfer`]).
//!
//! Operations here copy the real index preserving its modification time so
//! Git's stat cache remains honest, and write trees exclusively through the
//! private copy so `HEAD`, the active branch, and the real index never change.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use chasm_catalog::Tools;

use crate::git;

/// Copies an index with its modification time. git trusts an entry whose
/// file's size and mtime match it only if the index was written after
/// that mtime; a copy written now would vouch for a file changed in the
/// same instant as the index, at the same size. Its bytes are copied, not
/// cloned as `fs::copy` does: macOS tells watchers of a cloned file that it
/// changed.
pub(crate) fn copy_keeping_mtime(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut source = fs::File::open(from)?;
    let mut target = fs::File::create(to)?;
    std::io::copy(&mut source, &mut target)?;
    target.set_modified(source.metadata()?.modified()?)
}

/// Git execution policy for private-index operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IndexPolicy {
    /// Local rewind checkpoints and removal inspection.
    Checkpoint,
    /// Untrusted transfer capture/inspection: hooks, replace objects, and
    /// ambient `GIT_*` repository/index environment variables disabled.
    Transfer,
}

impl IndexPolicy {
    fn command(self, tools: &Tools, dir: &Path) -> Command {
        match self {
            Self::Checkpoint => git::command(tools, dir),
            Self::Transfer => git::no_hooks(tools, dir),
        }
    }

    fn scratch_command(self, tools: &Tools, dir: &Path) -> Command {
        match self {
            Self::Checkpoint => git::leased(tools, dir),
            Self::Transfer => git::no_hooks(tools, dir),
        }
    }
}

/// A copy of a worktree's index, to write trees through without touching
/// the index itself.
pub(crate) struct Scratch {
    _dir: tempfile::TempDir,
    index: PathBuf,
    top: PathBuf,
    policy: IndexPolicy,
}

impl Scratch {
    /// A copy of the index of the worktree at `top` under
    /// [`IndexPolicy::Checkpoint`].
    pub(crate) fn new(tools: &Tools, top: &Path) -> Result<Self, git::Error> {
        Self::new_by(tools, top, None, IndexPolicy::Checkpoint)
    }

    /// A copy of the index of the worktree at `top` using `policy`, its git
    /// stopped at `deadline` if given.
    pub(crate) fn new_by(
        tools: &Tools,
        top: &Path,
        deadline: Option<Instant>,
        policy: IndexPolicy,
    ) -> Result<Self, git::Error> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let index = dir.path().join("index");
        let git_path = ["rev-parse", "--git-path", "index"];
        let base_cmd = policy.command(tools, top);
        let real = PathBuf::from(text(git::run_with_by(base_cmd, git_path, deadline)?));
        let real = if real.is_absolute() {
            real
        } else {
            top.join(real)
        };
        match copy_keeping_mtime(&real, &index) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot copy {}: {e}", real.display()).into()),
        }
        Ok(Self {
            _dir: dir,
            index,
            top: top.to_owned(),
            policy,
        })
    }

    /// git at the worktree's top, through the copy, under `self.policy`.
    pub(crate) fn git(&self, tools: &Tools) -> Command {
        let mut cmd = self.policy.scratch_command(tools, &self.top);
        cmd.env("GIT_INDEX_FILE", &self.index);
        cmd
    }

    /// The index as a tree, then every file git doesn't ignore as a tree,
    /// which leaves the copy holding those files.
    pub(crate) fn trees(&self, tools: &Tools) -> Result<(String, String), git::Error> {
        self.trees_by(tools, None)
    }

    /// [`Scratch::trees`], its git stopped at `deadline` if given.
    pub(crate) fn trees_by(
        &self,
        tools: &Tools,
        deadline: Option<Instant>,
    ) -> Result<(String, String), git::Error> {
        let run = |args: &[&str]| git::run_with_by(self.git(tools), args, deadline);
        let index_tree = text(run(&["write-tree"])?);
        run(&["add", "-A", "--", "."])?;
        let work_tree = text(run(&["write-tree"])?);
        Ok((index_tree, work_tree))
    }

    /// For a checkout that never finished: HEAD as the index, then the
    /// files there over HEAD as a tree, so a file never written is no
    /// change.
    pub(crate) fn trees_over_head(&self, tools: &Tools) -> Result<OverHead, git::Error> {
        git::run_with(self.git(tools), ["read-tree", "HEAD"])?;
        let index_tree = text(git::run_with(self.git(tools), ["write-tree"])?);
        git::run_with(self.git(tools), ["add", "--ignore-removal", "--", "."])?;
        let work_tree = text(git::run_with(self.git(tools), ["write-tree"])?);
        let out = git::run_with(
            self.git(tools),
            [
                "diff-index",
                "--cached",
                "--no-renames",
                "--name-status",
                "-z",
                "HEAD",
            ],
        )?;
        let fields: Vec<String> = String::from_utf8_lossy(&out)
            .split('\0')
            .map(str::to_owned)
            .collect();
        let (mut changed, mut added) = (Vec::new(), Vec::new());
        for pair in fields.chunks(2).filter(|p| p.len() == 2) {
            match pair[0].as_str() {
                "A" => added.push(pair[1].clone()),
                "" => {}
                _ => changed.push(pair[1].clone()),
            }
        }
        Ok(OverHead {
            trees: (index_tree, work_tree),
            changed,
            added,
        })
    }
}

/// A worktree's files laid over HEAD.
pub(crate) struct OverHead {
    /// HEAD's tree as the index, then the files over it.
    pub trees: (String, String),
    /// Paths that differ from HEAD.
    pub changed: Vec<String>,
    /// Paths HEAD hasn't.
    pub added: Vec<String>,
}

pub(crate) fn text(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).trim().to_owned()
}

/// Paths with merge conflicts in the worktree at `top`.
pub(crate) fn conflicted(
    tools: &Tools,
    top: &Path,
    deadline: Option<Instant>,
    policy: IndexPolicy,
) -> Result<Vec<String>, git::Error> {
    let args = ["diff", "--name-only", "--diff-filter=U", "-z"];
    let out = git::run_with_by(policy.command(tools, top), args, deadline)?;
    Ok(String::from_utf8_lossy(&out)
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

/// The paths that differ from tree `from` to tree `to`, with how: `M`
/// changed, `D` only in `from`, `A` only in `to`.
pub(crate) fn diff(
    tools: &Tools,
    top: &Path,
    from: &str,
    to: &str,
    policy: IndexPolicy,
) -> Result<Vec<(char, String)>, git::Error> {
    if from == to {
        return Ok(Vec::new());
    }
    let out = git::run_with(
        policy.command(tools, top),
        [
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-status",
            from,
            to,
        ],
    )?;
    let out = String::from_utf8_lossy(&out);
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    let mut changed = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        changed.push((status.chars().next().unwrap_or('M'), path.to_owned()));
    }
    Ok(changed)
}
