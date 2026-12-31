//! Where the user was in each project, for the project switcher: the
//! worktree in view and what its pane showed, or the agent or shell shown
//! outside every tab, and when the user was last there. Kept under the
//! `visits` key of the `Workspace` topic's `ui_state` blob, beside whatever
//! else is in it, so each profile has its own.
//!
//! chasmd keeps each worktree's tabs, splits, active tab and selected pane,
//! so the worktree and what it showed are enough to come back to.

use std::collections::BTreeMap;

use chasm_client::WorkspaceView;
use chasm_protocol::layout::Binding;
use chasm_protocol::{ProjectId, WorktreeRef};
use serde_json::{Map, Value};

use crate::sidebar::SidebarModel;
use crate::workspace::{self, Selection};

const KEY: &str = "visits";

/// The most projects remembered; the longest unvisited go first.
const MAX: usize = 64;

/// Where the user was in a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Visit {
    /// When the user was last there.
    pub at_ms: i64,
    /// The worktree in view; `None` for an agent or shell shown outside
    /// every tab.
    pub worktree: Option<String>,
    /// What was shown: the selected pane's agent or terminal, or the one
    /// outside every tab; `None` for a worktree with no tabs.
    pub shows: Option<Selection>,
}

/// Every project's [`Visit`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Visits(BTreeMap<ProjectId, Visit>);

impl Visits {
    /// Reads them from a blob; one without them, or that doesn't parse,
    /// has none.
    pub fn parse(blob: Option<&str>) -> Self {
        let Some(Value::Object(map)) = blob
            .and_then(|b| serde_json::from_str::<Value>(b).ok())
            .and_then(|mut v| v.get_mut(KEY).map(Value::take))
        else {
            return Self::default();
        };
        let visits = map.into_iter().filter_map(|(project, v)| {
            let at_ms = v.get("at")?.as_i64()?;
            let worktree = v.get("worktree").and_then(Value::as_str).map(str::to_owned);
            let shows = (v.get("shows").cloned())
                .and_then(|b| serde_json::from_value::<Binding>(b).ok())
                .map(|b| Selection::from(&b));
            Some((
                ProjectId(project),
                Visit {
                    at_ms,
                    worktree,
                    shows,
                },
            ))
        });
        Self(visits.collect())
    }

    /// `blob` with these in it and the rest kept; `None` if `blob` isn't
    /// a JSON object, which it would lose.
    pub fn patch(&self, blob: Option<&str>) -> Option<String> {
        let mut root = match blob {
            None => Map::new(),
            Some(b) => match serde_json::from_str::<Value>(b).ok()? {
                Value::Object(root) => root,
                _ => return None,
            },
        };
        if self.0.is_empty() {
            root.remove(KEY);
            return Some(Value::Object(root).to_string());
        }
        let visits: Map<String, Value> = (self.0.iter())
            .map(|(project, visit)| {
                let mut v = Map::new();
                v.insert("at".into(), visit.at_ms.into());
                if let Some(w) = &visit.worktree {
                    v.insert("worktree".into(), w.clone().into());
                }
                if let Some(binding) = visit.shows.and_then(Selection::binding) {
                    let binding = serde_json::to_value(binding).unwrap_or(Value::Null);
                    v.insert("shows".into(), binding);
                }
                (project.0.clone(), Value::Object(v))
            })
            .collect();
        root.insert(KEY.into(), Value::Object(visits));
        Some(Value::Object(root).to_string())
    }

    pub fn get(&self, project: &ProjectId) -> Option<&Visit> {
        self.0.get(project)
    }

    /// Whether the user has visited any project other than `home`.
    pub fn any_but(&self, home: Option<&ProjectId>) -> bool {
        self.0.keys().any(|p| Some(p) != home)
    }

    /// Notes that `project` shows `worktree` and `shows` at `now_ms`, having
    /// come from `from`, which was last there then. Whether anything
    /// changed: a project shown as it was keeps its time.
    pub fn record(
        &mut self,
        from: Option<&ProjectId>,
        project: &ProjectId,
        worktree: Option<String>,
        shows: Option<Selection>,
        now_ms: i64,
    ) -> bool {
        let left = from.filter(|p| *p != project);
        if let Some(left) = left.and_then(|p| self.0.get_mut(p)) {
            left.at_ms = now_ms;
        }
        let same =
            (self.0.get(project)).is_some_and(|v| v.worktree == worktree && v.shows == shows);
        if same && left.is_none() {
            return false;
        }
        self.0.insert(
            project.clone(),
            Visit {
                at_ms: now_ms,
                worktree,
                shows,
            },
        );
        while self.0.len() > MAX {
            let oldest = (self.0.iter())
                .min_by_key(|(_, v)| v.at_ms)
                .map(|(p, _)| p.clone());
            match oldest {
                Some(p) => self.0.remove(&p),
                None => break,
            };
        }
        true
    }
}

/// Where switching to a project goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resume {
    /// The agent or shell, in the pane that shows it, else in a new tab
    /// of its worktree, else by itself.
    Show(Selection),
    /// The worktree as chasmd keeps it: its active tab, or its empty state.
    Worktree(WorktreeRef),
}

/// A project row resumes the last live selection across its worktrees.
/// A branch row stays in that branch. No destination means a fresh composer.
pub fn open(
    worktree: &WorktreeRef,
    visit: Option<&Visit>,
    model: &SidebarModel,
    view: Option<&WorkspaceView>,
) -> Option<Resume> {
    let (_, group) = model.worktree(worktree)?;
    if group.main
        && let Some(Resume::Show(selection)) = resume(
            &worktree.project,
            visit.filter(|v| v.shows.is_some()),
            model,
            view,
        )
    {
        return Some(Resume::Show(selection));
    }
    view?
        .layouts
        .get(worktree)
        .filter(|layout| !layout.windows.is_empty())
        .map(|_| Resume::Worktree(worktree.clone()))
}

/// Where switching to `project` goes: where the user was, if it is still
/// there; else the project's most recent agent or shell; else its main
/// worktree. Nothing new is started.
pub fn resume(
    project: &ProjectId,
    visit: Option<&Visit>,
    model: &SidebarModel,
    view: Option<&WorkspaceView>,
) -> Option<Resume> {
    let group = model.projects.iter().find(|p| p.id == *project)?;
    let worktree = |path: &str| WorktreeRef {
        project: project.clone(),
        path: path.to_owned(),
    };
    // An agent or shell this profile lists, of the project or in a pane
    // of one of its worktrees; a side chat only in a pane.
    let alive = |s: Selection| {
        let placed = view.and_then(|v| workspace::find(v, s)).is_some_and(|p| {
            p.worktree.project == *project && !workspace::gone(model, &p.worktree)
        });
        let of_project = match s {
            Selection::Agent(id) => match model.agent(id) {
                // Belongs to no project's list: alive while a pane shows it.
                Some(a) if !a.role.is_ordinary() => return placed && !a.archived(),
                Some(a) if !a.archived() => a.project.as_ref() == Some(project),
                _ => return false,
            },
            Selection::Terminal(id) => match model.shell(id) {
                Some(t) => t.worktree.project == *project,
                None => return false,
            },
            Selection::Automation { .. } => return false,
        };
        placed || of_project
    };
    if let Some(visit) = visit {
        match (visit.shows, &visit.worktree) {
            (Some(s), _) if alive(s) => return Some(Resume::Show(s)),
            // A worktree left with no tabs, if it still has none.
            (None, Some(path)) => {
                let w = worktree(path);
                let empty = view
                    .and_then(|v| v.layouts.get(&w))
                    .is_none_or(|l| l.windows.is_empty());
                if !workspace::gone(model, &w) && empty {
                    return Some(Resume::Worktree(w));
                }
            }
            _ => {}
        }
    }
    // Archived agents aren't the project's; snoozed ones are set aside. A
    // shell counts from its start: the model leaves out its output's
    // time, which would redraw the sidebar on every line.
    let agents = (group.worktrees.iter())
        .flat_map(|w| &w.agents)
        .chain(&group.loose)
        .filter(|a| !a.snoozed())
        .map(|a| (a.last_activity_ms.max(a.created_ms), Selection::Agent(a.id)));
    let shells = (group.worktrees.iter())
        .flat_map(|w| &w.shells)
        .chain(&group.loose_shells)
        .map(|s| (s.created_ms, Selection::Terminal(s.id)));
    if let Some((_, s)) = agents.chain(shells).max_by_key(|(at, _)| *at) {
        return Some(Resume::Show(s));
    }
    let main = (group.worktrees.iter().find(|w| w.main)).or(group.worktrees.first())?;
    Some(Resume::Worktree(worktree(&main.path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(id: &str) -> ProjectId {
        ProjectId(id.to_owned())
    }

    fn agent(n: u16) -> Selection {
        Selection::Agent(format!("01ARZ3NDEKTSV4RRFFQ69G{n:04}").parse().unwrap())
    }

    #[test]
    fn round_trips_through_the_blob_keeping_its_other_keys() {
        let mut visits = Visits::default();
        visits.record(None, &p("a"), Some("/a".into()), Some(agent(1)), 10);
        visits.record(Some(&p("a")), &p("b"), Some("/b".into()), None, 20);
        visits.record(Some(&p("b")), &p("c"), None, Some(agent(2)), 30);
        let blob = visits
            .patch(Some(r#"{"v":3,"focus":{"folded":[]}}"#))
            .unwrap();
        let root: Value = serde_json::from_str(&blob).unwrap();
        assert_eq!(root["v"], 3);
        assert!(root["focus"].is_object());
        assert_eq!(Visits::parse(Some(&blob)), visits);
        assert_eq!(Visits::parse(Some("not json")), Visits::default());
        assert_eq!(visits.patch(Some("[]")), None);
    }

    mod resume {

        use chasm_model::{PaneId, RunSeq, SessionId, TerminalId};
        use chasm_protocol::layout::{LayoutRev, Node, Window, WorktreeLayout};
        use chasm_protocol::{
            Disposition, ProjectRow, Row, SessionStatus, SessionSummary, TerminalKind,
            TerminalLifecycle, TerminalRow, WorktreeRow,
        };

        use super::super::*;

        const ARCHIVED: Option<Disposition> = Some(Disposition::Archived { since_ms: 1 });

        fn ulid<T: std::str::FromStr>(n: u16) -> T
        where
            T::Err: std::fmt::Debug,
        {
            format!("01JEB6Q8Z3M4N5P6Q7R8S9T{n:03}").parse().unwrap()
        }

        fn sid(n: u16) -> SessionId {
            ulid(n)
        }

        fn tid(n: u16) -> TerminalId {
            ulid(500 + n)
        }

        fn p() -> ProjectId {
            ProjectId("p".into())
        }

        fn wt(path: &str) -> WorktreeRef {
            WorktreeRef {
                project: p(),
                path: path.into(),
            }
        }

        fn worktree(path: &str, main: bool) -> Row {
            Row::Worktree(WorktreeRow {
                project: p(),
                path: path.into(),
                branch: Some(path.trim_start_matches('/').into()),
                head: None,
                main,
                base: None,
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
            })
        }

        /// Agent `n`, active at `active_ms`, working in `cwd`.
        fn session(n: u16, cwd: &str, active_ms: i64, disposition: Option<Disposition>) -> Row {
            Row::Session(SessionSummary {
                parent: None,
                role: Default::default(),
                run_of: None,
                profile: String::new(),
                harness: chasm_protocol::Harness::Claude,
                approvals: Default::default(),
                model: None,
                mode: None,
                effort: None,
                defaults: None,
                run_approvals: None,
                id: sid(n),
                cwd: cwd.into(),
                project: Some(p()),
                worktree: None,
                title: Some(format!("agent {n}")),
                status: SessionStatus::Idle {},
                clock: None,
                effective_attention: None,
                disposition,
                usage_limit: None,
                unseen: false,
                completed: false,
                last_turn_failed: false,
                draft_preview: None,
                queued: 0,
                armed: None,
                unprompted: false,
                background: None,
                subagents: Vec::new(),
                open_request: None,
                open_request_ids: Vec::new(),
                stop: None,
                created_ms: 0,
                changed_ms: None,
                last_activity_ms: active_ms,
            })
        }

        /// Side chat `n` of agent 1, working in `/b`.
        fn side_chat(n: u16) -> Row {
            let Row::Session(mut s) = session(n, "/b", 99, None) else {
                unreachable!()
            };
            s.role = chasm_protocol::SessionRole::SideChat { of: sid(1) };
            Row::Session(s)
        }

        fn terminal(n: u16, path: &str, created_ms: i64) -> Row {
            Row::Terminal(TerminalRow {
                id: tid(n),
                worktree: wt(path),
                kind: TerminalKind::Shell,
                profile: None,
                run: RunSeq(1),
                lifecycle: TerminalLifecycle::Running {},
                title: None,
                cwd: None,
                foreground: None,
                created_ms,
                last_activity_ms: created_ms,
                bell_seq: 0,
                last_command: None,
                command: None,
            })
        }

        /// /a, the main worktree, and /b, with `more`.
        fn model(more: Vec<Row>) -> SidebarModel {
            let mut rows = vec![
                Row::Project(ProjectRow {
                    former: Vec::new(),
                    worktrees_unread: false,
                    muted: false,
                    env_hint_hidden: false,
                    images_unread: false,
                    profile: None,
                    id: p(),
                    name: "acme".into(),
                    renamed: None,
                    root: "/a".into(),
                    common_git_dir: Some("/a/.git".into()),
                    kind: Default::default(),
                    last_harness: None,
                    icon: None,
                    images: Vec::new(),
                    github: None,
                }),
                worktree("/a", true),
                worktree("/b", false),
            ];
            rows.extend(more);
            SidebarModel::build_placed(&rows)
        }

        /// /b with one tab showing terminal 1.
        fn view() -> WorkspaceView {
            let pane: PaneId = ulid(300);
            let mut layout = WorktreeLayout::new(wt("/b"), LayoutRev(1));
            layout.windows = vec![Window {
                id: ulid(200),
                name: None,
                root: Node::leaf(pane, Binding::Terminal { terminal: tid(1) }),
                selected: pane,
                zoomed: false,
            }];
            layout.active = Some(ulid(200));
            WorkspaceView {
                sidebar_projects: Vec::new(),
                profile: None,
                ui_state: None,
                display: None,
                config: None,
                layouts: [(wt("/b"), layout)].into_iter().collect(),
                selection: None,
            }
        }

        fn snoozed() -> Option<Disposition> {
            Some(Disposition::Snoozed {
                until: chasm_protocol::SnoozeUntil::UntilNeeded {},
                since_ms: 1,
            })
        }

        fn visit(worktree: Option<&str>, shows: Option<Selection>) -> Visit {
            Visit {
                at_ms: 1,
                worktree: worktree.map(Into::into),
                shows,
            }
        }

        #[test]
        fn opening_a_project_resumes_a_tab_but_a_branch_stays_put() {
            let at = visit(Some("/b"), Some(Selection::Terminal(tid(1))));
            let active = model(vec![session(1, "/a", 50, None), terminal(1, "/b", 10)]);
            let view = view();
            assert_eq!(
                open(&wt("/a"), Some(&at), &active, Some(&view)),
                Some(Resume::Show(Selection::Terminal(tid(1))))
            );
            assert_eq!(
                open(&wt("/b"), None, &active, Some(&view)),
                Some(Resume::Worktree(wt("/b")))
            );
            assert_eq!(open(&wt("/b"), None, &active, None), None);
            assert_eq!(open(&wt("/a"), None, &model(vec![]), None), None);
            assert_eq!(open(&wt("/new"), None, &model(vec![]), None), None);
        }

        #[test]
        fn falls_back_to_the_most_recent_agent_or_shell_then_the_main_worktree() {
            let view = view();
            let model = model(vec![
                session(1, "/a", 50, ARCHIVED),
                session(2, "/a", 90, None),
                session(3, "/b", 40, None),
                session(4, "/b", 99, snoozed()),
                terminal(1, "/b", 10),
            ]);
            let recent = Some(Resume::Show(Selection::Agent(sid(2))));
            // A pane still showing one the profile doesn't list.
            let hidden = visit(Some("/b"), Some(Selection::Terminal(tid(1))));
            let without = self::model(vec![session(2, "/a", 90, None)]);
            assert_eq!(resume(&p(), Some(&hidden), &without, Some(&view)), recent);
            // Archived, or gone altogether.
            let archived = visit(Some("/a"), Some(Selection::Agent(sid(1))));
            assert_eq!(resume(&p(), Some(&archived), &model, Some(&view)), recent);
            let gone = visit(Some("/a"), Some(Selection::Agent(sid(9))));
            assert_eq!(resume(&p(), Some(&gone), &model, Some(&view)), recent);
            // A worktree left empty that has a tab now, or is removed.
            let tabbed = visit(Some("/b"), None);
            assert_eq!(resume(&p(), Some(&tabbed), &model, Some(&view)), recent);
            let removed = visit(Some("/c"), None);
            assert_eq!(resume(&p(), Some(&removed), &model, Some(&view)), recent);
            assert_eq!(resume(&p(), None, &model, Some(&view)), recent);
            // A shell started since every agent was active.
            let model = self::model(vec![session(2, "/a", 5, None), terminal(1, "/b", 10)]);
            assert_eq!(
                resume(&p(), None, &model, Some(&view)),
                Some(Resume::Show(Selection::Terminal(tid(1))))
            );
            // Nothing at all: the main worktree's empty state.
            let model = self::model(vec![]);
            assert_eq!(
                resume(&p(), Some(&gone), &model, None),
                Some(Resume::Worktree(wt("/a")))
            );
            assert_eq!(resume(&ProjectId("q".into()), None, &model, None), None);
        }

        #[test]
        fn a_side_chat_is_alive_only_while_a_pane_shows_it() {
            let model = model(vec![
                session(1, "/b", 50, None),
                session(2, "/a", 90, None),
                side_chat(5),
            ]);
            let chat = Selection::Agent(sid(5));
            let visit = visit(Some("/b"), Some(chat));
            // Still placed beside its parent.
            let mut placed = view();
            let layout = placed.layouts.get_mut(&wt("/b")).unwrap();
            layout.windows[0].root = Node::leaf(ulid(301), Binding::Agent { session: sid(5) });
            layout.windows[0].selected = ulid(301);
            assert_eq!(
                resume(&p(), Some(&visit), &model, Some(&placed)),
                Some(Resume::Show(chat))
            );
            // Closed while away: back to the project's most recent agent.
            assert_eq!(
                resume(&p(), Some(&visit), &model, Some(&view())),
                Some(Resume::Show(Selection::Agent(sid(2))))
            );
        }
    }
}
