//! The worktrees chasm makes for itself, such as for an automation's run:
//! made from the main branch at a path no other had, told apart by a mark,
//! looked at for work that is in no main branch, and brought back at the
//! same path.

use std::path::{Path, PathBuf};

use chasm_catalog::upstream::Tracked;
use chasm_catalog::{Project, Tools};

use crate::create::{self, CreatePlan, CreateRequest, Source};
use crate::snapshot::Snapshot;
use crate::{config, git};

/// How many names [`plan`] tries.
const MOST_NAMES: u32 = 1000;

/// A plan for a new worktree from the main branch on a new branch: `wanted`,
/// or `wanted-2`, `wanted-3`…, the first that no branch here or on a remote
/// has, whose directory is free and not `used`. With the project's hooks,
/// and no panes.
pub fn plan(
    tools: &Tools,
    project: &Project,
    wanted: &str,
    used: impl Fn(&Path) -> bool,
) -> Result<CreatePlan, String> {
    let root = &project.root;
    let config = create::config(tools, project, root)?;
    let main = create::main_branch(tools, root, &config)?;
    let base = match git::branch_exists(tools, root, &main)? {
        true => main,
        false => format!("origin/{main}"),
    };
    let base_dir = create::resolved(
        &config
            .worktree_base(root, &tools.env)
            .map_err(|e| e.to_string())?,
    );
    // No path below one that can't be read is ever free.
    if let Err(e) = std::fs::read_dir(&base_dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("cannot read {}: {e}", base_dir.display()));
    }
    let refs = git::text(
        tools,
        root,
        [
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let local: Vec<&str> = (refs.lines())
        .filter_map(|r| r.strip_prefix("refs/heads/"))
        .collect();
    // A branch `a` leaves no room for `a/b`.
    let in_the_way = |name: &str| {
        (name.match_indices('/')).any(|(at, _)| local.iter().any(|b| *b == &name[..at]))
    };
    let wanted = match in_the_way(wanted) {
        true => wanted.replace('/', "-"),
        false => wanted.to_owned(),
    };
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    for n in 1..=MOST_NAMES {
        let name = match n {
            1 => wanted.clone(),
            n => format!("{wanted}-{n}"),
        };
        let path = base_dir.join(config.handle(&name));
        let below = format!("{name}/");
        let taken = local.iter().any(|b| *b == name || b.starts_with(&below))
            || (refs.lines())
                .filter_map(|r| r.strip_prefix("refs/remotes/"))
                .any(|r| {
                    r.strip_suffix(&name)
                        .is_some_and(|remote| remote.ends_with('/'))
                })
            || used(&path)
            || create::check_free(&path, &worktrees).is_err();
        if taken {
            continue;
        }
        let request = CreateRequest {
            branch: Some(&name),
            generated: None,
            base: Some(&base),
            start: None,
        };
        let mut plan = create::plan_with_config(tools, project, &request, config)?;
        plan.panes = None;
        // Main is as new as the remote's, whether or not it tracks that.
        if let Source::NewBranch { remote, .. } = &mut plan.source
            && remote.is_none()
            && let Some(of) = mains(tools, project)?.remote
        {
            let name = of.name();
            plan.steps.insert(0, create::Step::FetchBranch { name });
            *remote = Some(of);
        }
        return Ok(plan);
    }
    Err(format!(
        "no name like {wanted} is free in {}",
        base_dir.display()
    ))
}

/// The file that names what a worktree was made for, in git's directory of
/// it, so that it goes with the worktree.
fn mark_file(path: &Path) -> Option<PathBuf> {
    config::metadata(path).map(|scope| scope.with_file_name("chasm-owner"))
}

/// Whether a worktree is at `path`, as far as its files tell.
pub fn is_worktree(path: &Path) -> bool {
    config::metadata(path).is_some()
}

/// Marks the worktree at `path` as made for `owner`.
pub fn mark(path: &Path, owner: &str) -> Result<(), String> {
    let file = mark_file(path).ok_or_else(|| format!("{} is no worktree", path.display()))?;
    std::fs::write(&file, owner).map_err(|e| format!("{}: {e}", file.display()))
}

/// Whom the worktree at `path` was made for, if it is marked.
pub fn marked(path: &Path) -> Option<String> {
    std::fs::read_to_string(mark_file(path)?).ok()
}

/// Whether nothing is at `path`, or an empty directory.
pub fn vacant(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => {
            (path.symlink_metadata()).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        }
    }
}

/// The commit and branch checked out at `path`.
pub fn at(tools: &Tools, path: &Path) -> Result<(String, Option<String>), String> {
    let head = git::commit(tools, path, "HEAD")?.ok_or("it has no commit")?;
    let branch = git::maybe(tools, path, ["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    Ok((head, branch))
}

/// The commit local branch `branch` is at, if it is there.
pub fn tip(tools: &Tools, root: &Path, branch: &str) -> Result<Option<String>, String> {
    Ok(git::commit(tools, root, &format!("refs/heads/{branch}"))?)
}

/// The local branches the worktree at `path` made commits on, by its own
/// record of where it was, each with the commit it is at, unless it went on
/// elsewhere since.
pub fn worked_on(tools: &Tools, path: &Path) -> Result<Vec<(String, String)>, String> {
    let was = git::text(tools, path, ["reflog", "--format=%H %gs", "HEAD"])?;
    let made: Vec<&str> = (was.lines())
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, how)| !how.starts_with("checkout:") && !how.is_empty())
        .map(|(commit, _)| commit)
        .collect();
    let format = "--format=%(objectname) %(refname:lstrip=2)";
    let branches = git::text(tools, path, ["for-each-ref", format, "refs/heads"])?;
    Ok((branches.lines())
        .filter_map(|line| line.split_once(' '))
        .filter(|(tip, _)| made.contains(tip))
        .map(|(tip, branch)| (tip.to_owned(), branch.to_owned()))
        .collect())
}

/// The commits made at `path`, by its own record of where it was, whether or
/// not a branch still has them.
pub fn made(tools: &Tools, path: &Path) -> Result<Vec<String>, String> {
    const HOW: [&str; 5] = ["commit", "cherry-pick", "revert", "am:", "rebase ("];
    // Where a rebase begins and ends are commits that were there before.
    const NOT: [&str; 2] = ["rebase (start)", "rebase (finish)"];
    let was = git::text(tools, path, ["reflog", "--format=%H %gs", "HEAD"])?;
    let starts = |how: &str, any: &[&str]| any.iter().any(|by| how.starts_with(by));
    Ok((was.lines())
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, how)| starts(how, &HOW) && !starts(how, &NOT))
        .map(|(commit, _)| commit.to_owned())
        .collect())
}

/// Where merged work of a project is: its main branch, here and on remotes.
pub struct Mains {
    /// Full names of refs that are there.
    refs: Vec<String>,
    /// The remote's main branch, to fetch.
    pub remote: Option<Tracked>,
}

/// The main branches of `project`; an error if it has none.
pub fn mains(tools: &Tools, project: &Project) -> Result<Mains, String> {
    let root = &project.root;
    let config = create::config(tools, project, root)?;
    let main = create::main_branch(tools, root, &config)?;
    let by = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let tracked = chasm_catalog::upstream::upstream(tools, root, &main, by)?.map(|up| up.of);
    let origin = Tracked {
        remote: "origin".into(),
        branch: main.clone(),
        reference: format!("refs/remotes/origin/{main}"),
    };
    let mut refs = Vec::new();
    let known = [Some(&origin), tracked.as_ref()];
    let wanted = (known.into_iter().flatten()).map(|of| of.reference.clone());
    for name in std::iter::once(format!("refs/heads/{main}")).chain(wanted) {
        if !refs.contains(&name) && git::commit(tools, root, &name)?.is_some() {
            refs.push(name);
        }
    }
    if refs.is_empty() {
        return Err(format!("the main branch {main} is gone"));
    }
    // It may never have been fetched.
    let remotes = git::text(tools, root, ["remote"])?;
    let there = remotes.lines().any(|name| name == origin.remote);
    let remote = tracked.or_else(|| there.then_some(origin));
    Ok(Mains { refs, remote })
}

impl Mains {
    /// How many commits of `tips` are in no main branch.
    pub fn lack(&self, tools: &Tools, root: &Path, tips: &[&str]) -> Result<u32, String> {
        let mut args = vec!["rev-list", "--count"];
        args.extend(tips);
        args.push("--not");
        args.extend(self.refs.iter().map(String::as_str));
        let count = git::text(tools, root, args)?;
        count
            .trim()
            .parse()
            .map_err(|_| format!("git counted {count:?} commits"))
    }
}

/// Removes what a start that was cut off left at `path`: a worktree marked
/// for `owner`, or without a mark on `branch`, made for it, whatever is in
/// it, and `branch` if it has nothing of its own. Anything else stays.
pub fn scrap(
    tools: &Tools,
    project: &Project,
    path: &Path,
    branch: &str,
    owner: &str,
) -> Result<(), String> {
    let root = &project.root;
    let listed = || chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string());
    let there = listed()?.into_iter().find(|w| w.path == path);
    let own = |w: &chasm_catalog::Worktree| match marked(path) {
        Some(mark) => mark == owner,
        None => w.branch_name() == Some(branch),
    };
    match there {
        Some(w) if own(&w) => unlist(tools, root, path)?,
        Some(_) => return Ok(()),
        // Only one left empty.
        None => drop(std::fs::remove_dir(path)),
    }
    let Some(tip) = tip(tools, root, branch)? else {
        return Ok(());
    };
    match mains(tools, project)?.lack(tools, root, &[&tip])? {
        0 => drop_branch(tools, project, branch),
        _ => Ok(()),
    }
}

/// Deletes local branch `branch`, if it is there and checked out nowhere.
pub fn drop_branch(tools: &Tools, project: &Project, branch: &str) -> Result<(), String> {
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    if tip(tools, &project.root, branch)?.is_some()
        && !worktrees.iter().any(|w| w.branch_name() == Some(branch))
    {
        git::run(tools, &project.root, ["branch", "-D", branch])?;
    }
    Ok(())
}

/// What is at the path of a worktree made for someone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum There {
    /// That worktree.
    Own,
    Nothing,
    SomethingElse,
}

/// Whether the worktree made for `owner` is still at `path`: the one marked
/// for it, or one without a mark that is where it was last seen, on `branch`
/// or, without one, at commit `head`.
pub fn there(
    tools: &Tools,
    project: &Project,
    path: &Path,
    owner: &str,
    (branch, head): (Option<&str>, Option<&str>),
) -> Result<There, String> {
    let worktrees = chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string())?;
    if vacant(path) {
        return Ok(There::Nothing);
    }
    let Some(w) = worktrees.iter().find(|w| w.path == path) else {
        return Ok(There::SomethingElse);
    };
    // Git goes on listing one whose directory was replaced.
    if mark_file(path).is_none() {
        return Ok(There::SomethingElse);
    }
    let own = match marked(path) {
        Some(mark) => mark == owner,
        None if branch.is_some() => w.branch_name() == branch,
        None => w.branch_name().is_none() && w.head.as_deref() == head,
    };
    Ok(if own {
        There::Own
    } else {
        There::SomethingElse
    })
}

/// Removes the worktree at `path`, whatever is in it, or git's record of one
/// that is gone.
fn unlist(tools: &Tools, root: &Path, path: &Path) -> Result<(), String> {
    git::run_leased(
        tools,
        root,
        [
            "worktree".as_ref(),
            "remove".as_ref(),
            "--force".as_ref(),
            "--force".as_ref(),
            path.as_os_str(),
        ],
    )?;
    Ok(())
}

/// What is known of a worktree to bring back.
pub struct Gone<'a> {
    pub path: &'a Path,
    /// The branch it was made on, which one without a branch comes back on.
    pub made: &'a str,
    /// The branch it was on; `None` on a detached HEAD.
    pub branch: Option<&'a str>,
    /// The commit it was at.
    pub head: Option<&'a str>,
    /// The snapshot its removal took.
    pub snapshot: Option<&'a Snapshot>,
}

/// A plan that puts `gone` back at its path, without hooks or panes. On its
/// branch if that was kept, with the snapshot's changes if it hasn't moved
/// since; else on a new branch of that name from the snapshot, or at the
/// commit. Forgets git's record of it first if only its directory went.
pub fn plan_return(
    tools: &Tools,
    project: &Project,
    gone: &Gone<'_>,
) -> Result<CreatePlan, String> {
    let (root, path) = (&project.root, gone.path);
    let listed = || chasm_catalog::list_worktrees(tools, project).map_err(|e| e.to_string());
    let mut worktrees = listed()?;
    if worktrees.iter().any(|w| w.path == path) && vacant(path) {
        unlist(tools, root, path)?;
        worktrees = listed()?;
    }
    if !vacant(path) || create::check_free(path, &worktrees).is_err() {
        return Err(format!("something else is at {} now", path.display()));
    }
    let handle = (path.file_name())
        .ok_or("its path names no directory")?
        .to_string_lossy()
        .into_owned();
    let config = match gone.snapshot {
        Some(snapshot) => config::scoped(root, &snapshot.scope, &tools.worktree)?.config(),
        None => create::config(tools, project, root)?,
    };
    let from = |snapshot: &Snapshot, head: &str, kept| -> Result<Source, String> {
        let base = match kept {
            true => None,
            false => crate::snapshot::existing_base(tools, root, snapshot.base.as_deref())?,
        };
        Ok(Source::Snapshot {
            reference: snapshot.reference.clone(),
            head: head.to_owned(),
            index_tree: snapshot.index_tree.clone(),
            work_tree: snapshot.work_tree.clone(),
            kept,
            base,
        })
    };
    let snapped = (gone.snapshot).and_then(|s| Some((s, s.head.as_deref()?)));
    let kept = match gone.branch {
        Some(branch) => tip(tools, root, branch)?,
        None => None,
    };
    let mut branch = gone.branch.unwrap_or(gone.made).to_owned();
    let source = if let Some(tip) = kept {
        if let Some(w) = worktrees.iter().find(|w| w.branch_name() == Some(&branch)) {
            return Err(format!(
                "its branch {branch} is checked out at {}",
                w.path.display()
            ));
        }
        match snapped {
            Some((snapshot, head)) if head == tip => from(snapshot, head, true)?,
            _ => Source::Existing,
        }
    } else {
        // One without a branch gets a name that none has.
        let mut n = 1;
        while git::branch_exists(tools, root, &branch)? {
            n += 1;
            branch = format!("{handle}-{n}");
        }
        match (snapped, gone.head) {
            (Some((snapshot, head)), _) => from(snapshot, head, false)?,
            (None, Some(head)) if git::commit(tools, root, head)?.is_some() => Source::NewBranch {
                base: create::main_branch(tools, root, &config)?,
                commit: head.to_owned(),
                remote: None,
            },
            (None, _) => {
                return Err(
                    "its branch, its commit and chasm's snapshot of it are all gone".into(),
                );
            }
        }
    };
    let mut plan = create::build(
        project,
        &branch,
        handle,
        path.to_owned(),
        source,
        &config,
        false,
    );
    if let Some(snapshot) = gone.snapshot {
        plan.rel_dir = snapshot.scope.clone();
    }
    plan.panes = None;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{commit, git, repo, tools, write};

    struct Repo {
        _tmp: tempfile::TempDir,
        project: Project,
        trees: PathBuf,
    }

    impl Repo {
        fn new() -> Self {
            let tmp = repo(&[("a", "1")]);
            let root = chasm_core::os::canonicalize(tmp.path()).unwrap();
            let trees = root.join(".git/trees");
            let git_dir = root.join(".git");
            Repo {
                _tmp: tmp,
                project: Project { git_dir, root },
                trees,
            }
        }

        fn git(&self, args: &[&str]) -> String {
            git(&self.project.root, args).trim().to_owned()
        }

        fn add(&self, name: &str, branch: &str) -> PathBuf {
            let path = self.trees.join(name);
            let at = path.to_str().unwrap();
            self.git(&["worktree", "add", "-q", "-b", branch, at, "main"]);
            path
        }

        fn scrap(&self, path: &Path, branch: &str) {
            scrap(&tools(), &self.project, path, branch, "me").unwrap();
        }

        fn has(&self, branch: &str) -> bool {
            tip(&tools(), &self.project.root, branch).unwrap().is_some()
        }
    }

    #[test]
    fn a_name_is_free_here_and_on_remotes() {
        let r = Repo::new();
        let named = |wanted: &str| {
            let plan = plan(&tools(), &r.project, wanted, |_| false).unwrap();
            assert!(plan.panes.is_none());
            plan.branch
        };
        assert_eq!(named("auto/x/dec-1"), "auto/x/dec-1");
        r.git(&["branch", "auto/x/dec-1"]);
        r.git(&["update-ref", "refs/remotes/origin/auto/x/dec-1-2", "main"]);
        assert_eq!(named("auto/x/dec-1"), "auto/x/dec-1-3");
        // Git keeps no branch below another.
        r.git(&["branch", "auto/y"]);
        assert_eq!(named("auto/y/dec-1"), "auto-y-dec-1");
        assert_eq!(named("auto/x"), "auto/x-2");
        // Nor does it take a path that was another's.
        let first = plan(&tools(), &r.project, "z", |_| false).unwrap().path;
        let next = plan(&tools(), &r.project, "z", |p| p == first).unwrap();
        assert_eq!(next.branch, "z-2");
        // Where no directory can be, no name is free.
        write(&r.project.root, "file", "x");
        let mut tools = tools();
        tools.worktree.directory = Some("file/trees".into());
        let plan = plan(&tools, &r.project, "z", |_| false);
        assert!(plan.unwrap_err().contains("file/trees"));
    }

    #[test]
    fn only_what_was_made_for_the_owner_is_scrapped() {
        let r = Repo::new();
        let mine = r.add("mine", "mine");
        write(&mine, "new", "x");
        r.scrap(&mine, "mine");
        assert!(!mine.exists() && !r.has("mine"));

        let other = r.add("other", "other");
        mark(&other, "you").unwrap();
        r.scrap(&other, "other");
        assert!(other.exists() && r.has("other"));

        let worked = r.add("worked", "worked");
        write(&worked, "new", "x");
        commit(&worked, "work");
        r.scrap(&worked, "worked");
        assert!(!worked.exists() && r.has("worked"));

        let files = r.trees.join("files");
        write(&files, "a", "x");
        r.scrap(&files, "none");
        assert!(files.join("a").exists());
    }

    #[test]
    fn another_worktree_at_the_path_is_something_else() {
        let r = Repo::new();
        let there = |path: &Path, branch: &str| {
            there(&tools(), &r.project, path, "me", (Some(branch), None)).unwrap()
        };
        let path = r.add("t", "t");
        assert_eq!(there(&path, "t"), There::Own);
        assert_eq!(there(&path, "u"), There::SomethingElse);
        mark(&path, "me").unwrap();
        // Its agent may have switched branches.
        assert_eq!(there(&path, "u"), There::Own);
        mark(&path, "you").unwrap();
        assert_eq!(there(&path, "t"), There::SomethingElse);
        std::fs::remove_dir_all(&path).unwrap();
        assert_eq!(there(&path, "t"), There::Nothing);
        write(&path, "a", "x");
        assert_eq!(there(&path, "t"), There::SomethingElse);
    }
}
