//! The commit after the one shown, read before it is stepped to, so its
//! files and their first diffs show together and at once. It joins what the
//! panel keeps of the scopes shown before ([`Kept`]), which is only right
//! as what commits changed never moves.
//!
//! One is read at a time, and only once what is shown is read. One stepped
//! to before then is read as any other scope.

use super::*;

pub(super) struct Ahead {
    worktree: WorktreeRef,
    scope: ChangeScope,
    ignore_whitespace: bool,
    /// Its list asked for, or by path its first patches.
    asked: Vec<(FetchId, Option<String>)>,
    changes: Option<Changes>,
    patches: HashMap<String, Patch>,
}

impl ChangesView {
    /// Asks for the files of the commit a step on from the one shown leads
    /// to, unless they were asked for or are kept already.
    pub(super) fn read_ahead(&mut self, cx: &mut Context<Self>) {
        let idle = self.next.is_none() && !self.reading_files() && self.asked.is_empty();
        // From a range, the next key is as likely to grow it.
        let one = matches!(&self.scope, ChangeScope::Commits { first, last } if first == last);
        if !self.watching || !idle || self.viewing.is_some() || !one {
            return;
        }
        let read = |i: &usize| self.patches.contains_key(&self.files()[*i].path);
        if !matches!(self.listing, Listing::Ready(_))
            || !self.shown_files().iter().take(1).all(read)
        {
            return;
        }
        let (Some(worktree), Some(scope)) = (self.worktree.clone(), self.step_scope()) else {
            return;
        };
        let known = (self.kept.iter()).any(|k| k.worktree == worktree && k.scope == scope)
            || (self.ahead.as_ref()).is_some_and(|a| a.worktree == worktree && a.scope == scope);
        if !settled(&scope) || known {
            return;
        }
        let what = FetchReq::Changes {
            worktree: worktree.clone(),
            scope: scope.clone(),
            turns_of: None,
            ignore_whitespace: self.ignore_whitespace,
        };
        let id = self.ask_ahead(what, cx);
        self.ahead = Some(Ahead {
            worktree,
            scope,
            ignore_whitespace: self.ignore_whitespace,
            asked: vec![(id, None)],
            changes: None,
            patches: HashMap::new(),
        });
    }

    fn ask_ahead(&self, what: FetchReq, cx: &mut Context<Self>) -> FetchId {
        let me = cx.weak_entity();
        self.hub
            .update(cx, |hub, _| hub.fetch_to(what, me, Self::fetched))
    }

    /// Takes the answer `fetched` if it is of the commit read ahead.
    pub(super) fn ahead_fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) -> bool {
        let Some(mut ahead) = self.ahead.take() else {
            return false;
        };
        let at = (ahead.asked.iter()).position(|(id, _)| *id == fetched.req);
        let Some(at) = at else {
            self.ahead = Some(ahead);
            return false;
        };
        let (_, path) = ahead.asked.swap_remove(at);
        match (path, &fetched.body) {
            (None, Ok(FetchBody::Changes { changes })) if changes.unavailable.is_none() => {
                for index in self.first_files(&changes.files) {
                    let file = &changes.files[index];
                    let what = FetchReq::ChangedFile {
                        worktree: ahead.worktree.clone(),
                        scope: ahead.scope.clone(),
                        path: file.path.clone(),
                        old_path: file.old_path.clone(),
                        ignore_whitespace: ahead.ignore_whitespace,
                    };
                    let id = self.ask_ahead(what, cx);
                    ahead.asked.push((id, Some(file.path.clone())));
                }
                ahead.changes = Some(changes.clone());
            }
            (Some(path), Ok(FetchBody::ChangedFile { patch })) => {
                let patch = prepare(&path, patch);
                ahead.patches.insert(path, patch);
            }
            // It is read, and says why it can't be, once stepped to.
            _ => {
                ahead.asked.clear();
                ahead.changes = None;
            }
        }
        if ahead.asked.is_empty()
            && let Some(changes) = ahead.changes.take()
            && ahead.scope != *self.scope_picked()
            && ahead.scope != self.scope
        {
            self.keep(Kept {
                worktree: ahead.worktree.clone(),
                scope: ahead.scope.clone(),
                turns_of: None,
                changes,
                patches: std::mem::take(&mut ahead.patches),
                selected: None,
                reading: None,
            });
        }
        // It stays known as asked for, so it isn't again.
        self.ahead = Some(ahead);
        true
    }

    /// The files of `files` that show first, whose patches are read with
    /// the list.
    fn first_files(&self, files: &[ChangedFile]) -> Vec<usize> {
        let shown: Vec<usize> = (0..files.len())
            .filter(|i| !(self.hide_tests && review::is_test(&files[*i].path)))
            .collect();
        let paths: Vec<&str> = shown.iter().map(|i| files[*i].path.as_str()).collect();
        (tree::rows_first(&paths, &|_| false).iter())
            .filter_map(|row| match row {
                TreeRow::File { index, .. } => Some(shown[*index]),
                TreeRow::Dir { .. } => None,
            })
            .filter(|i| {
                let file = &files[*i];
                file.lines.is_some() && !(self.ignore_whitespace && file.whitespace_only)
            })
            .take(FETCHES)
            .collect()
    }
}
