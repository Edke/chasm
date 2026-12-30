use super::*;

/// The `Workspace` topic's state.
#[derive(Clone, Default, PartialEq)]
pub(super) struct WorkspaceState {
    /// The active profile, whose UI state and selection these are.
    pub(super) profile: String,
    pub(super) ui_state: Option<String>,
    /// The projects the sidebar lists, in order.
    pub(super) sidebar_projects: Vec<ProjectId>,
    /// The display preferences, the same for every profile.
    pub(super) display: Option<String>,
    pub(super) config: Option<AppConfig>,
    layouts: BTreeMap<(String, String), WorktreeLayout>,
    selection: Option<WorkspaceSelection>,
}

impl WorkspaceState {
    /// Reads it in one transaction, so it is one committed state, with
    /// `config` as chasmd holds it.
    pub(super) fn read(
        db: &Connection,
        profiles: &chasm_config::Config,
        config: Option<AppConfig>,
    ) -> rusqlite::Result<Self> {
        let tx = db.unchecked_transaction()?;
        let profile = crate::profile::active(&tx, profiles)?;
        let state = Self {
            ui_state: crate::layout::ui_state_of(&tx, &profile)?,
            sidebar_projects: crate::sidebar::list(&tx)?,
            display: crate::layout::display_state(&tx)?,
            config,
            layouts: crate::layout::layouts(&tx)?
                .into_iter()
                .map(|l| ((l.worktree.project.0.clone(), l.worktree.path.clone()), l))
                .collect(),
            selection: crate::layout::selection_of(&tx, &profile)?,
            profile,
        };
        tx.finish()?;
        Ok(state)
    }

    pub(super) fn snapshot(&self) -> TopicSnapshot {
        let mut rows: Vec<Row> = self
            .layouts
            .values()
            .cloned()
            .map(Row::WorktreeLayout)
            .collect();
        rows.extend(self.selection.clone().map(Row::WorkspaceSelection));
        TopicSnapshot::Workspace {
            ui_state: self.ui_state.clone(),
            display: self.display.clone(),
            config: self.config.clone().map(Box::new),
            profile: Some(self.profile.clone()),
            sidebar_projects: self.sidebar_projects.clone(),
            rows,
        }
    }

    /// The ops that turn `self` into `next`, whose profile, UI state and
    /// config are the same.
    pub(super) fn ops(&self, next: &Self) -> Vec<Op> {
        let mut ops = Vec::new();
        for (key, layout) in &self.layouts {
            if !next.layouts.contains_key(key) {
                ops.push(Op::Remove(Key::WorktreeLayout {
                    worktree: layout.worktree.clone(),
                }));
            }
        }
        for (key, layout) in &next.layouts {
            if self.layouts.get(key) != Some(layout) {
                ops.push(Op::Upsert(Box::new(Row::WorktreeLayout(layout.clone()))));
            }
        }
        if self.selection != next.selection {
            ops.push(match &next.selection {
                Some(s) => Op::Upsert(Box::new(Row::WorkspaceSelection(s.clone()))),
                None => Op::Remove(Key::WorkspaceSelection {}),
            });
        }
        ops
    }
}

impl Actor {
    /// Reads the `Workspace` topic again and publishes what changed. A
    /// failed read publishes nothing: the next one catches up.
    pub(super) fn reload_workspace(&mut self) {
        let config = Some(self.setup.settings.app());
        let next = match WorkspaceState::read(&self.setup.db, &self.setup.settings.config(), config)
        {
            Ok(next) => next,
            Err(e) => return eprintln!("chasmd: cannot read the workspace: {e}"),
        };
        if next == self.published {
            return;
        }
        // A default mode set, say.
        if self.published.config.is_some() && next.config != self.published.config {
            self.republish_new_sessions();
        }
        if next.profile != self.published.profile
            || next.ui_state != self.published.ui_state
            || next.sidebar_projects != self.published.sidebar_projects
            || next.display != self.published.display
            || next.config != self.published.config
        {
            if !self.workspace.is_empty() {
                let encoded = chasm_protocol::queue::EncodedSnapshot::encode(&next.snapshot());
                self.workspace
                    .retain(|(conn, sub)| conn.push_snapshot_encoded(*sub, encoded.clone()));
            }
        } else {
            let ops = self.published.ops(&next);
            self.workspace.retain(|(conn, sub)| {
                conn.push_ops(*sub, ops.clone(), || next.snapshot())
                    .is_some()
            });
        }
        let retarget =
            next.profile != self.published.profile || next.config != self.published.config;
        let switched = next.profile != self.published.profile;
        self.published = next;
        if retarget {
            self.point_usage_poll();
        }
        if switched {
            // Usage is the active profile's: what it shows is another
            // profile's now, or none was chosen until now.
            self.update_usage();
        }
    }
}
