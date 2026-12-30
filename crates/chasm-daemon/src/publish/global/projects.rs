use super::*;

/// Path-based index of worktrees for O(depth) `worktree_of` lookups.
#[derive(Default)]
pub(super) struct WorktreeIndex {
    git: HashMap<PathBuf, (ProjectId, String)>,
    folder: HashMap<PathBuf, (ProjectId, String)>,
    home: HashMap<(PathBuf, String), (ProjectId, String)>,
    by_project: HashMap<ProjectId, (ProjectKind, Option<String>, Vec<PathBuf>)>,
}

impl WorktreeIndex {
    pub(super) fn set_project(
        &mut self,
        id: ProjectId,
        kind: ProjectKind,
        profile: Option<String>,
        paths: Vec<String>,
    ) {
        if let Some((old_kind, old_profile, old_paths)) = self.by_project.remove(&id) {
            for p in old_paths {
                match old_kind {
                    ProjectKind::Git => {
                        if self.git.get(&p).is_some_and(|(pid, _)| *pid == id) {
                            self.git.remove(&p);
                        }
                    }
                    ProjectKind::Folder => {
                        if self.folder.get(&p).is_some_and(|(pid, _)| *pid == id) {
                            self.folder.remove(&p);
                        }
                    }
                    ProjectKind::Home => {
                        if let Some(ref prof) = old_profile {
                            let key = (p, prof.clone());
                            if self.home.get(&key).is_some_and(|(pid, _)| *pid == id) {
                                self.home.remove(&key);
                            }
                        }
                    }
                }
            }
        }
        let mut stored = Vec::with_capacity(paths.len());
        for path in paths {
            let pb = PathBuf::from(&path);
            match kind {
                ProjectKind::Git => {
                    self.git.insert(pb.clone(), (id.clone(), path));
                }
                ProjectKind::Folder => {
                    self.folder.insert(pb.clone(), (id.clone(), path));
                }
                ProjectKind::Home => {
                    if let Some(ref prof) = profile {
                        self.home
                            .insert((pb.clone(), prof.clone()), (id.clone(), path));
                    }
                }
            }
            stored.push(pb);
        }
        self.by_project.insert(id, (kind, profile, stored));
    }

    pub(super) fn owner(&self, cwd: &Path, profile: &str) -> Option<WorktreeRef> {
        let exact = self
            .git
            .get(cwd)
            .or_else(|| self.folder.get(cwd))
            .or_else(|| self.home.get(&(cwd.to_path_buf(), profile.to_owned())));
        if let Some((project, path)) = exact {
            return Some(WorktreeRef {
                project: project.clone(),
                path: path.clone(),
            });
        }
        for ancestor in cwd.ancestors().skip(1) {
            if let Some((project, path)) = self.git.get(ancestor) {
                return Some(WorktreeRef {
                    project: project.clone(),
                    path: path.clone(),
                });
            }
        }
        None
    }
}

impl Actor {
    pub(super) fn project(&mut self, mut row: ProjectRow, worktrees: Vec<WorktreeRow>) {
        // The catalog read it before a move, rename or change of icon it may
        // not see; those stored now are the ones to publish. On a
        // transient reread failure, preserve what is already published so a
        // stale catalog snapshot cannot clobber a newer move or rename.
        match self.setup.db.query_row(
            "SELECT profile_id, renamed, icon FROM projects WHERE project_id = ?1",
            [&row.id.0],
            |r| Ok((r.get(0)?, r.get(1)?, super::db::icon(r, 2)?)),
        ) {
            Ok((profile, renamed, icon)) => {
                row.profile = profile;
                row.renamed = renamed;
                row.icon = icon;
            }
            Err(e) => {
                eprintln!("chasmd: cannot read project {}'s profile: {e}", row.id.0);
                if let Some(existing) = self.index.projects.get(&row.id) {
                    row.profile.clone_from(&existing.profile);
                    row.renamed.clone_from(&existing.renamed);
                    row.icon.clone_from(&existing.icon);
                }
            }
        }
        self.set_github(&mut row);
        if let Some(shared) = self.setup.shared.upgrade()
            && row.kind.is_git()
        {
            let listed: Vec<_> = (worktrees.iter())
                .map(|w| (w.path.clone(), w.branch.clone()))
                .collect();
            if let Err(e) = crate::ci::listed(&shared, &row.id, &listed) {
                eprintln!("chasmd: CI worktrees: {e}")
            }
            crate::merge_removal::listed(&shared, &row.id, listed);
        }
        let old_row = self.index.projects.get(&row.id).cloned();
        // Read after the row, on a thread of their own.
        if let Some(old) = &old_row {
            row.images.clone_from(&old.images);
            row.images_unread = old.images_unread && row.kind.is_git();
        }
        let old_paths: BTreeSet<String> = (self.index.worktrees.keys())
            .filter(|(p, _)| *p == row.id)
            .map(|(_, path)| path.clone())
            .collect();
        let mut ops = Vec::new();
        if old_row.as_ref() != Some(&row) {
            self.index.projects.insert(row.id.clone(), row.clone());
            ops.push(Op::Upsert(Box::new(Row::Project(row.clone()))));
        }
        let fresh: BTreeMap<_, _> = worktrees
            .into_iter()
            .map(|w| ((w.project.clone(), w.path.clone()), w))
            .collect();
        let gone: Vec<_> = self
            .index
            .worktrees
            .keys()
            .filter(|(p, _)| *p == row.id)
            .filter(|k| !fresh.contains_key(*k))
            .cloned()
            .collect();
        for key in gone {
            self.index.worktrees.remove(&key);
            self.stat_heads.remove(&key);
            self.changed_elsewhere(&key.1);
            ops.push(Op::Remove(Key::Worktree {
                project: key.0,
                path: key.1,
            }));
        }
        let issues = self.read_issues(&row.id);
        for (key, mut worktree) in fresh {
            let old = self.index.worktrees.get(&key);
            worktree.issue = match &issues {
                Some(issues) => issues.get(&key.1).copied(),
                None => old.and_then(|w| w.issue),
            };
            // Nor pull requests: the last stands while the branch does.
            if let Some(old) = old
                && old.branch == worktree.branch
            {
                worktree.pr.clone_from(&old.pr);
            }
            // Nor bases, read with the diffs, while the branch stands.
            if let Some(old) = old
                && old.branch == worktree.branch
                && worktree.base.is_none()
            {
                worktree.base.clone_from(&old.base);
            }
            if let Some(old) = old {
                keep_stats(old, &mut worktree);
            }
            worktree.upstream = self.upstream_of(&worktree);
            if old != Some(&worktree) {
                self.index.worktrees.insert(key, worktree.clone());
                ops.push(Op::Upsert(Box::new(Row::Worktree(worktree))));
            }
        }
        // Sessions in its worktrees now belong to it, in the same delta.
        // Which project holds a session changes only in a worktree that
        // came or went, or in any of them if what its worktrees hold, or
        // whose Home it is, changed: a row read since may have said so.
        let new_paths: BTreeSet<String> = (self.index.worktrees.keys())
            .filter(|(p, _)| *p == row.id)
            .map(|(_, path)| path.clone())
            .collect();
        self.worktree_index.set_project(
            row.id.clone(),
            row.kind,
            row.profile.clone(),
            new_paths.iter().cloned().collect(),
        );
        let old = self
            .listed
            .insert(row.id.clone(), (row.kind, row.profile.clone()));
        let moved: Vec<&String> = match &old {
            Some((kind, profile)) if *kind == row.kind && *profile == row.profile => {
                old_paths.symmetric_difference(&new_paths).collect()
            }
            _ => old_paths.union(&new_paths).collect(),
        };
        let kinds = [Some(row.kind), old.map(|(kind, _)| kind)];
        let ids = self.held(kinds.into_iter().flatten(), moved);
        ops.extend(ids.into_iter().filter_map(|id| self.summarize(id)));
        self.push(ops);
    }

    /// The sessions a worktree at one of `paths` of a project of one of
    /// `kinds` holds.
    pub(super) fn held<'a>(
        &self,
        kinds: impl Iterator<Item = ProjectKind> + Clone,
        paths: impl IntoIterator<Item = &'a String>,
    ) -> BTreeSet<SessionId> {
        let paths: Vec<&Path> = paths.into_iter().map(Path::new).collect();
        (self.sessions.iter())
            .filter(|(_, e)| {
                (kinds.clone())
                    .any(|kind| (paths.iter()).any(|p| crate::folder::holds(kind, p, &e.real_cwd)))
            })
            .map(|(id, _)| *id)
            .collect()
    }

    /// The sessions that haven't run, whose model and settings shown are
    /// their harness's and profile's defaults.
    pub(super) fn new_sessions(&self) -> Vec<SessionId> {
        (self.sessions.iter())
            .filter(|(_, e)| e.facts.status == (SessionStatus::New {}))
            .map(|(id, _)| *id)
            .collect()
    }

    /// Rebuilds the rows of the sessions that haven't run: their defaults
    /// may have changed.
    pub(super) fn republish_new_sessions(&mut self) {
        let ops = (self.new_sessions().into_iter())
            .filter_map(|id| self.summarize(id))
            .collect();
        self.push(ops);
    }

    /// Stores project `row` read again; with the ops of the sessions now
    /// held by another project if what its worktrees hold, or whose Home
    /// it is, changed. None if it is unchanged or unknown.
    pub(super) fn reread_project(&mut self, mut row: ProjectRow) -> Option<Vec<Op>> {
        self.set_github(&mut row);
        let known = self.index.projects.get_mut(&row.id)?;
        row.former.clone_from(&known.former);
        row.images.clone_from(&known.images);
        row.worktrees_unread = known.worktrees_unread;
        row.images_unread = known.images_unread;
        if *known == row {
            return None;
        }
        let old = std::mem::replace(known, row.clone());
        let mut ops = vec![Op::Upsert(Box::new(Row::Project(row.clone())))];
        if old.kind != row.kind || old.profile != row.profile {
            self.listed
                .insert(row.id.clone(), (row.kind, row.profile.clone()));
            let paths: Vec<String> = (self.index.worktrees.keys())
                .filter(|(p, _)| *p == row.id)
                .map(|(_, path)| path.clone())
                .collect();
            self.worktree_index.set_project(
                row.id.clone(),
                row.kind,
                row.profile.clone(),
                paths.clone(),
            );
            let ids = self.held([old.kind, row.kind].into_iter(), &paths);
            ops.extend(ids.into_iter().filter_map(|id| self.summarize(id)));
        }
        Some(ops)
    }

    /// [`GlobalMsg::Unreadable`]: what is listed of the project stands, and
    /// nothing more is to come.
    pub(super) fn unreadable(&mut self, id: &ProjectId) {
        if let Some(row) = self.index.projects.get_mut(id)
            && (row.worktrees_unread || row.images_unread)
        {
            row.worktrees_unread = false;
            row.images_unread = false;
            let op = Op::Upsert(Box::new(Row::Project(row.clone())));
            self.push(vec![op]);
        }
    }

    pub(super) fn images(&mut self, project: &ProjectId, images: Option<Vec<ProjectImage>>) {
        if let Some(row) = self.index.projects.get_mut(project)
            && (row.images_unread || images.as_ref().is_some_and(|i| row.images != *i))
        {
            row.images_unread = false;
            if let Some(images) = images {
                row.images = images;
            }
            let op = Op::Upsert(Box::new(Row::Project(row.clone())));
            self.push(vec![op]);
        }
    }

    /// The issue number of each of `id`'s worktrees, by path, for those
    /// made for an issue of the repository the project is of now. None if it
    /// can't be read, to keep what is published.
    fn read_issues(&self, id: &ProjectId) -> Option<HashMap<String, u64>> {
        let links = crate::github_inbox::issue_links(&self.setup.db, id)
            .inspect_err(|e| eprintln!("chasmd: cannot read project {}'s issues: {e}", id.0))
            .ok()?;
        let repo = super::super::inbox::repo_url(&self.setup.github, id);
        let current = links
            .into_iter()
            .filter(|(_, issue)| Some(&issue.repo) == repo.as_ref())
            .map(|(path, issue)| (path, issue.number));
        Some(current.collect())
    }

    /// [`GlobalMsg::IssueLinks`].
    pub(super) fn issue_links(&mut self, id: &ProjectId) {
        let Some(issues) = self.read_issues(id) else {
            return;
        };
        let mut ops = Vec::new();
        for ((project, path), worktree) in &mut self.index.worktrees {
            let issue = issues.get(path).copied();
            if project == id && worktree.issue != issue {
                worktree.issue = issue;
                ops.push(Op::Upsert(Box::new(Row::Worktree(worktree.clone()))));
            }
        }
        self.push(ops);
    }

    /// Sets what `row` says of its repository on GitHub. A failed read
    /// keeps what is published.
    pub(super) fn set_github(&self, row: &mut ProjectRow) {
        let config = self.setup.settings.config();
        match crate::github_inbox::view(&self.setup.db, &self.setup.github, &config, &row.id) {
            Ok(view) => row.github = view.map(|(github, _)| github),
            Err(e) => {
                eprintln!("chasmd: cannot read project {}'s inbox: {e}", row.id.0);
                row.github = (self.index.projects.get(&row.id)).and_then(|p| p.github.clone());
            }
        }
    }

    fn upstream_of(&self, worktree: &WorktreeRow) -> Option<chasm_protocol::UpstreamRow> {
        let (state, branch) = (&self.setup.upstream, worktree.branch.as_deref());
        (worktree.main)
            .then(|| super::super::upstream::of(state, &worktree.project, branch))
            .flatten()
    }

    /// [`GlobalMsg::Upstream`].
    pub(super) fn upstream(&mut self, id: &ProjectId) {
        let main = (self.index.worktrees.iter())
            .find(|((project, _), w)| project == id && w.main)
            .map(|(key, w)| (key.clone(), self.upstream_of(w)));
        if let Some((key, upstream)) = main
            && let Some(w) = self.index.worktrees.get_mut(&key)
            && w.upstream != upstream
        {
            w.upstream = upstream;
            let op = Op::Upsert(Box::new(Row::Worktree(w.clone())));
            self.push(vec![op]);
        }
    }

    /// [`GlobalMsg::Github`].
    pub(super) fn github(&mut self, id: &ProjectId) {
        self.see_worktree_prs(id);
        // The repository may be another one.
        self.issue_links(id);
        match super::db::project_by_id(&self.setup.db, id) {
            Ok(Some(row)) => {
                if let Some(ops) = self.reread_project(row) {
                    self.push(ops);
                }
            }
            Ok(None) => {}
            Err(e) => eprintln!("chasmd: cannot read project {}: {e}", id.0),
        }
    }

    /// Marks seen the pull requests of its repository that `id`'s worktrees
    /// have checked out: they are never new, nor again once the worktree is
    /// gone.
    fn see_worktree_prs(&self, id: &ProjectId) {
        let state = (self.setup.github.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(repo) = state.get(id).map(|k| k.repo.clone()) else {
            return;
        };
        drop(state);
        let checked_out = (self.index.worktrees.iter())
            .filter(|((project, _), _)| project == id)
            .filter_map(|(_, w)| w.pr.as_ref())
            // By its URL: its base doesn't say the host.
            .filter(|pr| {
                pr.url
                    .eq_ignore_ascii_case(&format!("{}/pull/{}", repo.url(), pr.number))
            });
        for pr in checked_out {
            if let Err(e) = crate::github_inbox::see(&self.setup.db, id, pr.number, true) {
                eprintln!("chasmd: cannot mark a checked out pull request seen: {e}");
            }
        }
    }

    pub(super) fn diffs(&mut self, project: ProjectId, diffs: Vec<WorktreeDiffs>) {
        let (mut ops, mut emptied) = (Vec::new(), Vec::new());
        for new in diffs {
            let key = (project.clone(), new.path);
            let Some(worktree) = self.index.worktrees.get_mut(&key) else {
                continue;
            };
            let changed = worktree.diff != new.diff
                || worktree.uncommitted != new.uncommitted
                || worktree.commits != new.commits
                || worktree.committed_ms != new.committed_ms
                || worktree.base != new.base;
            // A commit made and merged since the last read leaves the same
            // stats.
            let moved = new.head.is_some_and(|head| {
                let last = self.stat_heads.insert(key, head.clone());
                last.is_none_or(|last| last != head)
            });
            // What it had before isn't asked: that is forgotten when
            // another commit or branch is checked out there.
            let edits = new.uncommitted.is_some_and(|d| d != DiffStat::default());
            if (changed || moved) && new.commits == 0 && !edits {
                emptied.push(worktree.path.clone());
            }
            if changed {
                worktree.diff = new.diff;
                worktree.uncommitted = new.uncommitted;
                worktree.commits = new.commits;
                worktree.committed_ms = new.committed_ms;
                worktree.base = new.base;
                ops.push(Op::Upsert(Box::new(Row::Worktree(worktree.clone()))));
            }
        }
        for path in &emptied {
            self.changed_elsewhere(path);
        }
        self.push(ops);
    }

    pub(super) fn prs(
        &mut self,
        project: ProjectId,
        prs: Vec<(String, Option<String>, Option<PullRequest>)>,
    ) {
        let (mut ops, mut merged) = (Vec::new(), Vec::new());
        let shared = self.setup.shared.upgrade();
        for (path, branch, pr) in prs {
            if let Some(worktree) = self.index.worktrees.get_mut(&(project.clone(), path))
                && worktree.branch == branch
            {
                if let (Some(shared), Some(branch), Some(pr), false) =
                    (&shared, &branch, &pr, worktree.main)
                {
                    crate::merge_removal::observed(shared, &project, &worktree.path, branch, pr);
                }
                let mut pr = pr;
                if let Some(p) = &mut pr {
                    p.watch = crate::ci::watcher(&self.setup.db, &p.url);
                }
                if worktree.pr != pr {
                    let is_merged = |pr: &Option<PullRequest>| {
                        pr.as_ref()
                            .is_some_and(|pr| pr.state == chasm_protocol::PrState::Merged)
                    };
                    if is_merged(&pr) && !is_merged(&worktree.pr) {
                        merged.push(worktree.path.clone());
                    }
                    worktree.pr = pr;
                    ops.push(Op::Upsert(Box::new(Row::Worktree(worktree.clone()))));
                }
            }
        }
        for path in &merged {
            self.changed_elsewhere(path);
        }
        self.push(ops);
        self.github(&project);
    }

    /// Has a run's worktree at `path` looked at: what is published of it
    /// says that what it left may be merged or gone.
    fn changed_elsewhere(&self, path: &str) {
        if let Some(shared) = self.setup.shared.upgrade() {
            crate::automation::tree::elsewhere(&shared, Path::new(path));
        }
    }

    /// Has merge removal see the open pull requests of `worktree.remove_on_merge`'s
    /// projects again, as after it changed.
    pub(super) fn rearm(&mut self) {
        let Some(shared) = self.setup.shared.upgrade() else {
            return;
        };
        for w in self.index.worktrees.values() {
            if let (Some(branch), Some(pr), false) = (&w.branch, &w.pr, w.main) {
                crate::merge_removal::observed(&shared, &w.project, &w.path, branch, pr);
            }
        }
    }

    /// The worktree that holds `cwd`: the longest worktree path it is in,
    /// a folder project's only if `cwd` is its folder. Of each profile's
    /// Home, that of `profile`.
    pub(super) fn worktree_of(&self, cwd: &Path, profile: &str) -> Option<WorktreeRef> {
        self.worktree_index.owner(cwd, profile)
    }
}

/// A reload reads no diff stats: `fresh` keeps `old`'s until the catalog
/// reads the next, which follows every reload. They stand while the
/// worktree holds the same branch, even when its HEAD or base moved, so
/// the line shows the last numbers rather than none while they're read.
fn keep_stats(old: &WorktreeRow, fresh: &mut WorktreeRow) {
    if fresh.diff.is_none() && old.branch == fresh.branch && old.prunable == fresh.prunable {
        fresh.diff = old.diff;
        fresh.uncommitted = old.uncommitted;
        fresh.commits = old.commits;
        fresh.committed_ms = old.committed_ms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(branch: &str, head: &str) -> WorktreeRow {
        WorktreeRow {
            project: ProjectId("p".into()),
            path: "/p/w".into(),
            branch: Some(branch.into()),
            head: Some(head.into()),
            main: false,
            base: Some("main".into()),
            locked: false,
            prunable: false,
            diff: None,
            uncommitted: None,
            commits: 0,
            committed_ms: None,
            created_ms: None,
            pr: None,
            issue: None,
            upstream: None,
        }
    }

    fn stat(added: u64) -> Option<DiffStat> {
        Some(DiffStat {
            files: 1,
            added,
            deleted: 0,
        })
    }

    #[test]
    fn worktree_index_matches_nested_git_folder_and_home() {
        let mut idx = WorktreeIndex::default();
        idx.set_project(
            ProjectId("git-outer".into()),
            ProjectKind::Git,
            Some("work".into()),
            vec!["/repo".into()],
        );
        idx.set_project(
            ProjectId("git-inner".into()),
            ProjectKind::Git,
            Some("work".into()),
            vec!["/repo/nested".into()],
        );
        idx.set_project(
            ProjectId("folder".into()),
            ProjectKind::Folder,
            Some("work".into()),
            vec!["/docs".into()],
        );
        idx.set_project(
            ProjectId("home-a".into()),
            ProjectKind::Home,
            Some("a".into()),
            vec!["/home/u".into()],
        );
        idx.set_project(
            ProjectId("home-b".into()),
            ProjectKind::Home,
            Some("b".into()),
            vec!["/home/u".into()],
        );

        let owner = |p: &str, prof: &str| idx.owner(Path::new(p), prof).map(|w| w.project.0);
        assert_eq!(
            owner("/repo/src/lib.rs", "work").as_deref(),
            Some("git-outer")
        );
        assert_eq!(
            owner("/repo/nested/a", "work").as_deref(),
            Some("git-inner")
        );
        assert_eq!(owner("/docs", "work").as_deref(), Some("folder"));
        assert_eq!(owner("/docs/sub", "work"), None);
        assert_eq!(owner("/home/u", "a").as_deref(), Some("home-a"));
        assert_eq!(owner("/home/u", "b").as_deref(), Some("home-b"));
        assert_eq!(owner("/home/u/Downloads", "a"), None);
    }

    #[test]
    fn a_reload_keeps_the_last_stats_while_the_branch_stands() {
        let mut old = row("feature", "a");
        old.diff = stat(5);
        old.uncommitted = stat(2);
        old.commits = 3;
        old.committed_ms = Some(7);

        // A commit in the worktree, or its base moving on, leaves the
        // numbers up until the next read replaces them.
        let mut moved = row("feature", "b");
        keep_stats(&old, &mut moved);
        assert_eq!((moved.diff, moved.uncommitted), (stat(5), stat(2)));
        assert_eq!((moved.commits, moved.committed_ms), (3, Some(7)));

        // Another branch's numbers say nothing of this one.
        let mut switched = row("other", "a");
        keep_stats(&old, &mut switched);
        assert_eq!((switched.diff, switched.commits), (None, 0));

        // A read stat is never overwritten.
        let mut read = row("feature", "b");
        read.diff = stat(9);
        keep_stats(&old, &mut read);
        assert_eq!(read.diff, stat(9));
    }
}
