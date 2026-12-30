//! The list of a project's branches and open pull requests. Open branch or
//! PR… opens what is picked: a worktree that has the branch, else a new
//! one, with an idle agent or, by the other key, just a shell. The form of
//! a new worktree lists the same to fill itself in.
//!
//! Branches come from chasmd in two answers: what git last fetched, at
//! once, then what the remotes have now. Pull requests are read only for a
//! project on GitHub, and nothing waits for them. What was read is kept by
//! project, so a reopened list shows it and asks the network again only
//! once it is [`STALE`].
//!
//! A name that matches nothing highlights nothing, so Enter alone never
//! makes a branch; making one is a row to move to or click.
//!
//! Move to worktree… shows it too, over a session's project; see [`moving`].
//!
//! The picker only says what was picked. The shell opens it.

use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chasm_core::fuzzy::{self, Fit};
use chasm_editor::{Editor, EditorEvent};
use chasm_model::SessionId;
use chasm_protocol::{
    CheckoutBranch, Checks, FetchBody, FetchId, FetchReq, MoveTarget, OpenPullRequest, ProjectId,
    WorktreeRef,
};
use chasm_ui::in_view::in_view;
use chasm_ui::reveal::Reveal;
use gpui::{
    App, Context, Div, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Global,
    MouseButton, MouseDownEvent, SharedString, Stateful, Subscription, Window, div, prelude::*,
};

mod moving;

pub use crate::branches::{About, Branch, Picked, Pull, TypedPull, invalid_name, typed_pull};

pub use moving::Wanted;

use crate::chooser::{
    Complete, Confirm, ConfirmOther, Dismiss, KEY_CONTEXT, Next, Previous, key_hint, list_max_h,
    query_style,
};
use crate::icons::{Icon, icon};
use crate::sidebar::{self, SidebarModel};
use crate::style;
use crate::style::{Pressable as _, Typed as _};
use crate::sync::{Fetched, SyncHub};

/// The characters of a name that is never cut short.
const SHORT_NAME: usize = 16;

/// How old an answer from the network is before a reopened list asks
/// again.
const STALE: Duration = Duration::from_secs(30);
/// The most rows drawn; typing narrows them.
const ROWS: usize = 100;
/// How tall a row is.
const ROW_HEIGHT: f32 = 34.;
/// With this many open pull requests, chasmd's list may leave some out.
const PULLS_LISTED: usize = 50;

/// What the picker is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Opening what is picked.
    Open,
    /// Filling in a new worktree's form.
    Form,
    /// Moving a session to what is picked.
    Move,
}

pub enum PickerEvent {
    /// `other`: with a shell alone rather than an agent.
    Picked {
        project: ProjectId,
        what: Picked,
        about: Option<Box<About>>,
        other: bool,
        key: Option<&'static str>,
    },
    /// Move `session` there.
    Move {
        session: SessionId,
        to: MoveTarget,
        with_changes: bool,
        key: Option<&'static str>,
    },
    Dismissed(Option<&'static str>),
}

/// What was last read of a project.
#[derive(Default)]
struct Known {
    branches: Option<Vec<CheckoutBranch>>,
    /// The remotes that didn't answer when last asked.
    unreachable: Vec<String>,
    /// When the remotes were last asked.
    asked: Option<Instant>,
    github: bool,
    /// What a new branch starts from.
    base: Option<String>,
    pulls: Option<Result<Pulls, String>>,
    pulls_asked: Option<Instant>,
}

struct Pulls {
    repo: String,
    remote: String,
    list: Vec<OpenPullRequest>,
}

impl Known {
    /// Takes the branches git has. Those the remotes named and git hasn't
    /// fetched aren't among them, so they stay.
    fn take_local(&mut self, mut now: Vec<CheckoutBranch>) {
        let unfetched = (self.branches.take().into_iter().flatten())
            .filter(|b| b.remote.is_some() && b.at_ms.is_none())
            .filter(|b| !now.iter().any(|n| n.name == b.name || n.name == b.short()));
        let mut all: Vec<_> = unfetched.collect();
        all.append(&mut now);
        self.branches = Some(all);
    }
}

trait Short {
    /// The branch's name without its remote.
    fn short(&self) -> &str;
}

impl Short for CheckoutBranch {
    fn short(&self) -> &str {
        without_remote(&self.name, self.remote.as_deref())
    }
}

fn without_remote<'a>(name: &'a str, remote: Option<&str>) -> &'a str {
    remote
        .and_then(|r| name.strip_prefix(r)?.strip_prefix('/'))
        .unwrap_or(name)
}

/// What was read of each project, across openings.
#[derive(Default)]
struct Read(HashMap<ProjectId, Known>);

impl Global for Read {}

/// A row, before it is drawn.
#[derive(Clone, Debug)]
struct Row {
    /// What tells it from the others however the list changes: the
    /// branch's name, or a pull request's URL.
    id: String,
    what: Picked,
    name: String,
    /// The part of `name` that says where the branch is, by length.
    place: usize,
    pull: Option<OpenPullRequest>,
    author: String,
    at_ms: Option<i64>,
    /// `at_ms` is its last commit's.
    commit: bool,
    /// The characters of `name` the query matched.
    hits: Vec<usize>,
}

impl Row {
    fn new_branch(name: &str) -> Self {
        Self {
            id: String::new(),
            what: Picked::New(name.to_owned()),
            name: name.to_owned(),
            place: 0,
            pull: None,
            author: String::new(),
            at_ms: None,
            commit: false,
            hits: Vec::new(),
        }
    }

    /// `None` for a new branch, and for a pull request no list told of.
    fn about(&self) -> Option<About> {
        if self.is_new() || (self.author.is_empty() && self.at_ms.is_none()) {
            return None;
        }
        Some(About {
            title: match &self.pull {
                Some(pull) => pull.title.clone(),
                None => self.name[self.place..].to_owned(),
            },
            number: self.pull.as_ref().map(|p| p.number),
            author: self.author.clone(),
            at_ms: self.at_ms,
            commit: self.commit,
        })
    }

    fn is_new(&self) -> bool {
        matches!(self.what, Picked::New(_))
    }

    /// Whether `query` is its whole name, with or without the remote.
    fn is_named(&self, query: &str) -> bool {
        self.name == query || self.name[self.place..] == *query
    }

    /// Itself with its matches marked, if each of `words` is in its name,
    /// its author's, or its pull request's title or number.
    fn matched(mut self, words: &[&str]) -> Option<Self> {
        for word in words {
            let run = |text: &str| fuzzy::find(word, text).is_some_and(|f| f.fit >= Fit::Inside);
            if let Some(found) = fuzzy::find(word, &self.name).filter(|f| f.fit > Fit::Scattered) {
                self.hits.extend(found.at);
            } else if !run(&self.author)
                && !(self.pull.as_ref()).is_some_and(|p| {
                    run(&p.title) || run(&p.author) || run(&format!("#{}", p.number))
                })
            {
                return None;
            }
        }
        Some(self)
    }
}

/// Every branch and pull request of `project`, newest first; branches not
/// fetched yet before all.
fn rows(project: &ProjectId, known: &Known, model: &SidebarModel) -> Vec<Row> {
    let group = model.projects.iter().find(|p| p.id == *project);
    let worktrees = || group.iter().flat_map(|p| &p.worktrees);
    let at = |path: &str| {
        Picked::Worktree(WorktreeRef {
            project: project.clone(),
            path: path.to_owned(),
        })
    };
    let on = |branch: &str| {
        worktrees()
            .find(|w| !w.detached && w.label == branch)
            .map(|w| at(&w.path))
    };
    let (remote, mut pulls) = match &known.pulls {
        Some(Ok(p)) => (p.remote.as_str(), p.list.iter().collect::<Vec<_>>()),
        _ => ("", Vec::new()),
    };
    // A branch is a pull request's when it is its head, not when it only
    // has the same name.
    let head_of = |b: &CheckoutBranch, p: &OpenPullRequest| match &p.local {
        Some(local) => b.remote.is_none() && *local == b.name,
        None => {
            p.fork.is_empty()
                && !p.branch.is_empty()
                && b.remote.as_deref() == Some(remote)
                && b.short() == p.branch
        }
    };
    let mut rows: Vec<Row> = Vec::new();
    for b in known.branches.iter().flatten() {
        let pull = (pulls.iter().position(|p| head_of(b, p))).map(|i| pulls.remove(i).clone());
        let worktree = (b.remote.is_none()).then(|| on(&b.name)).flatten();
        let what = worktree.unwrap_or_else(|| {
            Picked::Branch(Branch {
                name: b.name.clone(),
                remote: b.remote.clone(),
                author: b.author.clone(),
                at_ms: b.at_ms,
                pull: pull.as_ref().map(|p| p.number),
            })
        });
        rows.push(Row {
            id: b.name.clone(),
            what,
            place: b.name.len() - b.short().len(),
            name: b.name.clone(),
            // One never fetched has no commit that names its author.
            author: (pull.as_ref())
                .filter(|_| b.author.is_empty())
                .map_or_else(|| b.author.clone(), |p| p.author.clone()),
            commit: b.at_ms.is_some(),
            at_ms: b.at_ms.or(pull.as_ref().and_then(|p| p.updated_ms)),
            pull,
            hits: Vec::new(),
        });
    }
    for p in pulls {
        let worktree = (p.local.as_deref().and_then(on)).or_else(|| {
            worktrees()
                .find(|w| w.pr.as_ref().is_some_and(|pr| pr.url == p.url))
                .map(|w| at(&w.path))
        });
        let (owner, branch) = match (p.fork.as_str(), p.branch.as_str()) {
            (_, "") => ("", format!("pull/{}", p.number)),
            ("", branch) => (remote, format!("{remote}/{branch}")),
            (fork, branch) => (fork, format!("{fork}:{branch}")),
        };
        rows.push(Row {
            id: p.url.clone(),
            what: worktree.unwrap_or_else(|| {
                Picked::Pull(Pull {
                    number: p.number,
                    url: p.url.clone(),
                    title: p.title.clone(),
                })
            }),
            place: if owner.is_empty() { 0 } else { owner.len() + 1 },
            name: branch,
            author: p.author.clone(),
            at_ms: p.updated_ms,
            commit: false,
            pull: Some(p.clone()),
            hits: Vec::new(),
        });
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.at_ms.unwrap_or(i64::MAX)));
    rows
}

/// What a list under a query shows, and what to say of it.
#[derive(Default)]
struct Shown {
    rows: Vec<Row>,
    /// Those that match and aren't in `rows`.
    more: usize,
    /// Said in place of rows that match.
    none: Option<String>,
    /// What was typed, listed first though it can't be picked.
    refused: Option<moving::Refused>,
}

pub struct BranchPicker {
    hub: Entity<SyncHub>,
    mode: Mode,
    model: Rc<SidebarModel>,
    /// The git projects ⇥ goes through, and the one listed.
    projects: Vec<ProjectId>,
    at: usize,
    query: Entity<Editor>,
    shown: Shown,
    selected: Option<usize>,
    scroll: Reveal,
    focus: FocusHandle,
    /// What was asked, of which project; an answer still counts once
    /// another project is listed.
    asked: HashMap<FetchId, (ProjectId, Asked)>,
    /// Why the listed project's branches couldn't be read.
    error: Option<String>,
    /// What moves, in [`Mode::Move`].
    moving: Option<moving::Moving>,
    _edits: Subscription,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Asked {
    Local,
    Remotes,
    Pulls,
}

impl EventEmitter<PickerEvent> for BranchPicker {}

impl Focusable for BranchPicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl BranchPicker {
    /// Lists the first of `projects`, which has at least one, filtered by
    /// `query`.
    pub fn new(
        hub: Entity<SyncHub>,
        mode: Mode,
        model: Rc<SidebarModel>,
        projects: Vec<ProjectId>,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| chasm_ui::theme::editor("", |_| query_style(), cx));
        editor.update(cx, |e, cx| {
            e.set_text(query, cx);
            e.select_range(query.len()..query.len(), cx);
        });
        let edits = cx.subscribe(&editor, |this, _, event, cx| {
            if matches!(event, EditorEvent::Edited) {
                this.typed(cx);
                this.refilter(cx);
            }
        });
        window.focus(&editor.read(cx).focus_handle(cx), cx);
        let mut this = Self {
            hub,
            mode,
            model,
            projects,
            at: 0,
            query: editor,
            shown: Shown::default(),
            selected: None,
            scroll: Reveal::new(),
            focus: cx.focus_handle(),
            asked: HashMap::new(),
            error: None,
            moving: None,
            _edits: edits,
        };
        this.ask(cx);
        this.refilter(cx);
        this
    }

    fn project(&self) -> &ProjectId {
        &self.projects[self.at]
    }

    fn known<'a>(&self, cx: &'a App) -> Option<&'a Known> {
        cx.try_global::<Read>()?.0.get(self.project())
    }

    fn asking(&self, what: Asked) -> bool {
        (self.asked.values()).any(|(p, w)| p == self.project() && *w == what)
    }

    /// Asks for what the listed project has: git's branches always, the
    /// network when it was asked too long ago.
    fn ask(&mut self, cx: &mut Context<Self>) {
        let stale = |at: Option<Instant>| at.is_none_or(|at| at.elapsed() >= STALE);
        let known = self.known(cx);
        let remotes = stale(known.and_then(|k| k.asked));
        let pulls = known.is_some_and(|k| k.github && stale(k.pulls_asked));
        self.send(Asked::Local, cx);
        // A move is to a new branch or a worktree, which are all here.
        if self.mode == Mode::Move {
            return;
        }
        if remotes {
            self.send(Asked::Remotes, cx);
        }
        if pulls {
            self.send(Asked::Pulls, cx);
        }
    }

    fn send(&mut self, what: Asked, cx: &mut Context<Self>) {
        if self.asking(what) {
            return;
        }
        let project = self.project().clone();
        let request = match what {
            Asked::Local | Asked::Remotes => FetchReq::CheckoutBranches {
                project: project.clone(),
                ask_remotes: what == Asked::Remotes,
            },
            Asked::Pulls => FetchReq::PullRequests {
                project: project.clone(),
            },
        };
        let me = cx.weak_entity();
        let id = self
            .hub
            .update(cx, |hub, _| hub.fetch_to(request, me, Self::fetched));
        self.asked.insert(id, (project, what));
    }

    fn fetched(&mut self, fetched: &Fetched, cx: &mut Context<Self>) {
        let Some((project, what)) = self.asked.remove(&fetched.req) else {
            return;
        };
        let listed = project == *self.project();
        let mut wants_pulls = false;
        let known = (cx.default_global::<Read>().0)
            .entry(project.clone())
            .or_default();
        match &fetched.body {
            Ok(FetchBody::CheckoutBranches {
                github,
                base,
                branches,
                unreachable,
            }) => {
                known.github = *github;
                known.base = base.clone();
                if what == Asked::Remotes {
                    known.branches = Some(branches.clone());
                    known.unreachable = unreachable.clone();
                    known.asked = Some(Instant::now());
                } else {
                    known.take_local(branches.clone());
                }
                wants_pulls = self.mode != Mode::Move
                    && *github
                    && known.pulls_asked.is_none_or(|at| at.elapsed() >= STALE)
                    && listed;
                if listed {
                    self.error = None;
                }
            }
            Ok(FetchBody::PullRequests {
                repo,
                remote,
                pulls,
            }) => {
                known.pulls = Some(Ok(Pulls {
                    repo: repo.clone(),
                    remote: remote.clone(),
                    list: pulls.clone(),
                }));
            }
            Ok(_) => {}
            Err(e) => {
                let why = crate::sheet::fetch_error(e);
                match what {
                    // Those read before are still worth picking from.
                    Asked::Pulls if matches!(known.pulls, Some(Ok(_))) => {}
                    Asked::Pulls => known.pulls = Some(Err(why)),
                    _ if listed && known.branches.is_none() => self.error = Some(why),
                    _ => {}
                }
            }
        }
        // A refusal counts too: asking at once again gets the same.
        if what == Asked::Pulls {
            known.pulls_asked = Some(Instant::now());
        }
        // An answer from git that comes after the remotes' says less.
        if what == Asked::Remotes {
            (self.asked).retain(|_, (p, w)| *p != project || *w != Asked::Local);
        }
        if wants_pulls {
            self.send(Asked::Pulls, cx);
        }
        if listed {
            self.suggest(cx);
            self.rebuild(true, cx);
        }
    }

    fn refilter(&mut self, cx: &mut Context<Self>) {
        self.rebuild(false, cx);
    }

    /// Lists again. With `keep`, the highlighted row stays highlighted
    /// wherever it goes; else, and when none was, the best match is.
    fn rebuild(&mut self, keep: bool, cx: &mut Context<Self>) {
        let was = (self.selected.filter(|_| keep))
            .and_then(|at| self.shown.rows.get(at))
            .map(|r| (r.id.clone(), r.is_new()));
        self.shown = self.list(cx);
        let kept = was.and_then(|was| {
            (self.shown.rows.iter()).position(|r| (r.id.as_str(), r.is_new()) == (&*was.0, was.1))
        });
        // Never the row that makes a branch, which the user moves to.
        // In a move that row is what was typed for; nothing stands in for a
        // name that can't be one.
        let first = (self.shown.rows.first()).and_then(|r| {
            let lit = match self.mode {
                Mode::Move => self.shown.refused.is_none(),
                Mode::Open | Mode::Form => !r.is_new(),
            };
            lit.then_some(0)
        });
        self.selected = kept.or(first);
        if let Some(at) = self.selected {
            self.scroll.scroll_to_item(self.child_of(at, cx));
        }
        cx.notify();
    }

    fn list(&self, cx: &App) -> Shown {
        let unread = Known::default();
        let known = self.known(cx).unwrap_or(&unread);
        let query = self.query.read(cx).text().trim().to_owned();
        if let Some(moving) = &self.moving {
            return self.list_moves(moving, known, &query);
        }
        let all = rows(self.project(), known, &self.model);
        if let Some(typed) = typed_pull(&query) {
            return self.list_pull(&typed, known, all);
        }
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut rows: Vec<Row> = (all.into_iter())
            .filter_map(|row| row.matched(&words))
            .collect();
        // What was typed in full comes first; the rest stay newest first.
        let number = query.parse::<u64>().ok();
        rows.sort_by_key(|r| {
            let numbered = number.is_some() && r.pull.as_ref().map(|p| p.number) == number;
            !(r.is_named(&query) || numbered)
        });
        let named = rows.iter().any(|r| r.is_named(&query));
        let more = rows.len().saturating_sub(ROWS);
        rows.truncate(ROWS);
        let none = rows.is_empty().then(|| self.nothing(&query, known));
        if !named && !invalid_name(&query) && known.branches.is_some() {
            rows.push(Row::new_branch(&query));
        }
        Shown {
            rows,
            more,
            none,
            refused: None,
        }
    }

    /// The pull request typed, and no branch in its place.
    fn list_pull(&self, typed: &TypedPull, known: &Known, all: Vec<Row>) -> Shown {
        let number = typed.number;
        let say = |none: String| Shown {
            none: Some(none),
            ..Shown::default()
        };
        let pulls = match &known.pulls {
            Some(Ok(pulls)) => pulls,
            Some(Err(why)) => {
                return say(format!("Couldn't look for #{number}: {why}."));
            }
            None if known.branches.is_some() && !known.github => {
                return say("This project has no GitHub remote to look for it on.".into());
            }
            None => return say(format!("Looking for #{number}…")),
        };
        if let Some(repo) = &typed.repo
            && !repo.eq_ignore_ascii_case(&pulls.repo)
        {
            return say(format!(
                "That pull request is in {repo}; this project's are in {}.",
                pulls.repo
            ));
        }
        let mut rows: Vec<Row> = (all.into_iter())
            .filter(|r| {
                (r.pull.as_ref()).is_some_and(|p| {
                    p.number.to_string().starts_with(&number.to_string())
                        && (typed.repo.is_none() || p.number == number)
                })
            })
            .collect();
        rows.sort_by_key(|r| r.pull.as_ref().map(|p| p.number) != Some(number));
        let found =
            (rows.first()).is_some_and(|r| r.pull.as_ref().map(|p| p.number) == Some(number));
        if !found && pulls.list.len() >= PULLS_LISTED {
            let url = format!("#{number}");
            rows.insert(
                0,
                Row {
                    what: Picked::Pull(Pull {
                        number,
                        url: url.clone(),
                        title: String::new(),
                    }),
                    name: format!("pull/{number}"),
                    id: url,
                    ..Row::new_branch("")
                },
            );
        }
        let none = rows.is_empty().then(|| match self.asking(Asked::Pulls) {
            true => format!("Looking for #{number}…"),
            false => format!("{} has no open pull request #{number}.", pulls.repo),
        });
        Shown {
            rows,
            none,
            ..Shown::default()
        }
    }

    /// Why nothing is listed: what was searched, and what couldn't be.
    fn nothing(&self, query: &str, known: &Known) -> String {
        let Some(branches) = &known.branches else {
            return match self.error {
                Some(_) => String::new(),
                None => "Loading branches…".into(),
            };
        };
        if query.is_empty() {
            return "No branches yet.".into();
        }
        let pulls = matches!(known.pulls, Some(Ok(_)));
        let what = if pulls { "branch or PR" } else { "branch" };
        if self.asking(Asked::Remotes) {
            return format!("No {what} matches yet. Checking the remotes…");
        }
        if !known.unreachable.is_empty() {
            return format!(
                "No {what} matches. Can't reach {}, so a newer branch may be missing.",
                known.unreachable.join(", ")
            );
        }
        let mut remotes: Vec<&str> = branches
            .iter()
            .filter_map(|b| b.remote.as_deref())
            .collect();
        remotes.sort_unstable();
        remotes.dedup();
        match remotes.is_empty() {
            true => format!("No {what} matches."),
            false => format!("No {what} matches, here or on {}.", remotes.join(", ")),
        }
    }

    /// How the remotes answered, for the end of the list's heading.
    fn reach(&self, known: &Known) -> Option<String> {
        if self.asking(Asked::Remotes) {
            return Some("checking the remotes…".into());
        }
        if !known.unreachable.is_empty() {
            return Some(format!("Can't reach {}", known.unreachable.join(", ")));
        }
        let remote = known.branches.iter().flatten().any(|b| b.remote.is_some());
        let minutes = known.asked.filter(|_| remote)?.elapsed().as_secs() / 60;
        Some(match minutes {
            0 => "checked just now".into(),
            m => format!("checked {m}m ago"),
        })
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let n = self.shown.rows.len() as isize;
        if n == 0 {
            return;
        }
        let to = match self.selected {
            Some(at) => (at as isize + by).rem_euclid(n),
            None if by > 0 => 0,
            None => n - 1,
        } as usize;
        self.selected = Some(to);
        self.scroll.scroll_to_item(self.child_of(to, cx));
        cx.notify();
    }

    fn pick(
        &mut self,
        at: Option<usize>,
        other: bool,
        key: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        let Some(row) = at.and_then(|at| self.shown.rows.get(at)) else {
            return;
        };
        if self.mode == Mode::Move {
            if let Some(event) = self.move_to(row, key) {
                cx.emit(event);
            }
            return;
        }
        cx.emit(PickerEvent::Picked {
            project: self.project().clone(),
            what: row.what.clone(),
            about: row.about().map(Box::new),
            other: other && self.mode == Mode::Open,
            key,
        });
    }

    /// Lists the next project, under the same query.
    fn next_project(&mut self, cx: &mut Context<Self>) {
        if self.projects.len() < 2 {
            return;
        }
        self.at = (self.at + 1) % self.projects.len();
        self.error = None;
        self.ask(cx);
        self.refilter(cx);
    }

    /// The row `at`, without what it says.
    fn line(&self, at: usize, cx: &Context<Self>) -> Stateful<Div> {
        let selected = self.selected == Some(at);
        div()
            .id(("branch-row", at))
            .debug_selector(move || format!("branch-row-{at}"))
            .children(crate::dev_control::maybe_target(|| {
                format!("branch-row-{at}")
            }))
            .flex_none()
            .h(style::r(ROW_HEIGHT))
            .px(style::r(10.))
            .flex()
            .items_center()
            .gap(style::r(10.))
            .rounded(style::radius::R7)
            .cursor_pointer()
            .when(selected, |d| d.bg(style::sel()))
            // The pointer moves the highlight, so only one row is lit.
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.selected != Some(at) {
                    this.selected = Some(at);
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.pick(Some(at), e.modifiers.secondary(cx), None, cx);
                }),
            )
    }

    fn row(&self, at: usize, row: &Row, now_ms: i64, cx: &Context<Self>) -> Stateful<Div> {
        #[cfg(test)]
        tests::BUILT_ROWS.with(|n| n.set(n.get() + 1));
        let line = self.line(at, cx);
        let faint = |text: String| {
            div()
                .flex_none()
                .ty_beside(style::ty::CAPTION, style::ty::UI, cx)
                .text_color(style::faint())
                .child(SharedString::from(text))
        };
        if row.is_new() {
            return line
                .child(icon(Icon::Plus, style::icon::I13).text_color(style::accent()))
                .child(
                    div()
                        .flex_none()
                        .ty(style::ty::UI)
                        .text_color(style::text())
                        .child("Create new branch"),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .ty_beside(style::ty::CODE, style::ty::UI, cx)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(style::text())
                        .child(SharedString::from(row.name.clone())),
                )
                .child(div().flex_1())
                .children(
                    (self.known(cx).and_then(|k| k.base.as_ref()))
                        .map(|base| faint(format!("from {base}"))),
                );
        }
        let place: Vec<_> = (0..row.name[..row.place].chars().count())
            .map(|i| (i, style::faint()))
            .collect();
        let pull = row.pull.as_ref();
        let checks = pull.and_then(|p| p.checks).map(|checks| {
            let (glyph, color) = match checks {
                Checks::Passing => (Icon::ChecksPassing, style::run()),
                Checks::Failing => (Icon::ChecksFailing, style::fail()),
                Checks::Pending => (Icon::ChecksPending, style::wait()),
            };
            icon(glyph, style::icon::I9).flex_none().text_color(color)
        });
        let title = match (&row.what, pull) {
            (_, Some(p)) => p.title.clone(),
            _ => String::new(),
        };
        line.child(
            icon(
                if pull.is_some() || matches!(row.what, Picked::Pull(_)) {
                    Icon::Pr
                } else {
                    Icon::Branch
                },
                style::icon::I13,
            )
            .flex_none()
            .text_color(style::muted()),
        )
        .child(
            div()
                // A long name gives way to the row's other parts, to a point.
                .map(|d| match row.name.chars().count() {
                    ..=SHORT_NAME => d.flex_none(),
                    _ => d.min_w(style::r(120.)).truncate(),
                })
                .ty_beside(style::ty::CODE, style::ty::UI, cx)
                .text_color(style::text())
                .child(crate::chat::composer::marked(&row.name, &row.hits, &place)),
        )
        .children(pull.map(|p| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(style::space::S4)
                .ty_beside(style::ty::CAPTION.mono(), style::ty::UI, cx)
                .text_color(if p.draft {
                    style::draft()
                } else {
                    style::run()
                })
                .child(SharedString::from(format!("#{}", p.number)))
                .children(checks)
        }))
        .children((pull.is_some_and(|p| p.review_requested)).then(|| tag("Review", true)))
        .children((pull.is_some_and(|p| p.draft)).then(|| tag("draft", false)))
        .children(matches!(row.what, Picked::Worktree(_)).then(|| tag("open", false)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .ty_beside(style::ty::CAPTION, style::ty::UI, cx)
                .text_color(style::faint())
                .child(SharedString::from(title)),
        )
        .child(
            div()
                .flex_none()
                .max_w(style::r(150.))
                .truncate()
                .ty_beside(style::ty::CAPTION, style::ty::UI, cx)
                .text_color(style::muted())
                .child(SharedString::from(row.author.clone())),
        )
        .child(
            faint(match row.at_ms {
                Some(at) => sidebar::ago(at, now_ms),
                None => "new".into(),
            })
            .min_w(style::r(28.))
            .text_right(),
        )
    }

    /// `dialog`, taking the picker's keys and closed by a press outside it.
    fn keyed(dialog: Stateful<Div>, cx: &mut Context<Self>) -> Stateful<Div> {
        dialog
            .on_action(cx.listener(|this, _: &Next, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &Previous, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, _, cx| {
                this.pick(this.selected, false, Some("enter"), cx)
            }))
            .on_action(cx.listener(|this, _: &ConfirmOther, _, cx| {
                this.pick(this.selected, true, Some("enter"), cx)
            }))
            .on_action(
                cx.listener(|_, _: &Dismiss, _, cx| {
                    cx.emit(PickerEvent::Dismissed(Some("escape")))
                }),
            )
            .on_action(cx.listener(|this, _: &Complete, _, cx| match this.mode {
                Mode::Move => this.toggle_bring(cx),
                Mode::Open | Mode::Form => this.next_project(cx),
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Dismissed(None))),
            )
    }

    /// What Enter and ⌘Enter do to the highlighted row.
    fn actions(&self) -> Option<(&'static str, Option<&'static str>)> {
        let row = self.shown.rows.get(self.selected?)?;
        Some(match (self.mode, &row.what) {
            (Mode::Move, _) => ("move", None),
            (Mode::Form, Picked::Worktree(_)) => ("start an agent there", None),
            (Mode::Form, _) => ("use", None),
            (Mode::Open, Picked::Worktree(_)) => ("go to it", Some("new shell there")),
            (Mode::Open, Picked::New(_)) => ("create and open", Some("create, just a shell")),
            (Mode::Open, _) => ("open", Some("just a shell")),
        })
    }
}

fn tag(text: &'static str, lit: bool) -> Div {
    let color = if lit { style::accent() } else { style::muted() };
    div()
        .flex_none()
        .px(style::space::S6)
        .rounded(style::radius::R4)
        .bg(style::alpha(color, 0.14))
        .ty(style::ty::CAPTION)
        .text_color(color)
        .child(text)
}

/// A key of the footer that a click presses too.
fn hint(id: &'static str, keys: &[&'static str], what: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .children(crate::dev_control::maybe_target(|| id))
        .flex_none()
        .px(style::space::S4)
        .mx(-style::space::S4)
        .rounded(style::radius::R4)
        .cursor_pointer()
        .tinted()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(key_hint(keys, what))
}

#[cfg(test)]
impl BranchPicker {
    /// The highlighted row's name.
    pub fn highlighted(&self) -> Option<String> {
        Some(self.shown.rows.get(self.selected?)?.name.clone())
    }

    pub fn names(&self) -> Vec<&str> {
        self.shown.rows.iter().map(|r| r.name.as_str()).collect()
    }
}

impl Render for BranchPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.mode == Mode::Move {
            let dialog = self.render_move(window, cx);
            return Self::keyed(dialog, cx);
        }
        let now_ms = sidebar::now_ms();
        let unread = Known::default();
        let known = self.known(cx).unwrap_or(&unread);
        let reach = self.reach(known);
        let unreachable = !self.asking(Asked::Remotes) && !known.unreachable.is_empty();
        let no_pulls = match &known.pulls {
            Some(Err(why)) if known.github => Some(format!("Pull requests aren't listed: {why}")),
            _ => None,
        };
        let placeholder = match self.mode {
            Mode::Open => "Open branch or PR…  name, author, title, #123 or a link",
            Mode::Form | Mode::Move => "From branch or PR…  name, author, title, #123 or a link",
        };
        self.query
            .update(cx, |e, _| e.sync_placeholder(placeholder));
        let name = (self.model.projects.iter())
            .find(|p| p.id == *self.project())
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let several = self.projects.len() > 1;
        let project = div()
            .id("branch-project")
            .debug_selector(|| "branch-project".to_owned())
            .flex_none()
            .px(style::space::S6)
            .rounded(style::radius::R4)
            .bg(style::panel2())
            .ty_beside(style::ty::LABEL, style::ty::TITLE, cx)
            .text_color(style::muted())
            .child(SharedString::from(name))
            .when(several, |d| {
                d.cursor_pointer()
                    .tinted()
                    .on_click(cx.listener(|this, _, _, cx| this.next_project(cx)))
            });
        let rows: Vec<_> = (0..self.shown.rows.len())
            .map(|at| {
                let this = cx.entity();
                in_view(style::r(ROW_HEIGHT), move |_, cx| {
                    div().children(this.update(cx, |this, cx| {
                        let row = this.shown.rows.get(at)?;
                        Some(this.row(at, row, now_ms, cx))
                    }))
                })
                .into_any_element()
            })
            .collect();
        let line = |text: String| {
            div()
                .flex_none()
                .px(style::r(10.))
                .py(style::r(8.))
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child(SharedString::from(text))
        };
        // The scroll handle counts the list's children, so what isn't a
        // row goes outside it or after the rows.
        let none = (self.shown.none.clone()).filter(|t| !t.is_empty());
        let max_h = list_max_h(window);
        self.scroll.retry(window);
        let settling = self.scroll.settling();
        let actions = self.actions();
        let list =
            crate::sheet::modal_shell(
                crate::sheet::ModalShell {
                    backdrop_id: "branches-backdrop".into(),
                    panel_id: "branches".into(),
                    key_context: KEY_CONTEXT,
                    focus: &self.focus,
                    width: style::r(760.),
                    align: crate::sheet::ModalAlign::Top(0.13),
                    clip: true,
                    stop_panel_click: true,
                    in_place: false,
                },
                window,
                |panel| {
                    panel
                        .child(crate::sheet::picker_header(
                            Icon::Branch,
                            self.query.clone().into_any_element(),
                            Some(project.into_any_element()),
                        ))
                        .child(
                            div()
                                .flex_none()
                                .px(style::r(16.))
                                .pt(style::r(8.))
                                .flex()
                                .items_center()
                                .border_t_1()
                                .border_color(style::border())
                                .ty(style::ty::CAPTION)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(style::muted())
                                .child("Newest first")
                                .child(div().flex_1())
                                .children(reach.map(|text| {
                                    div()
                                        .debug_selector(|| "branch-reach".to_owned())
                                        .font_weight(FontWeight::NORMAL)
                                        .text_color(match unreachable {
                                            true => style::wait(),
                                            false => style::faint(),
                                        })
                                        .child(SharedString::from(text))
                                })),
                        )
                        .children(self.error.as_ref().map(|e| {
                            div()
                                .px(style::r(16.))
                                .py(style::r(10.))
                                .child(crate::sheet::inline_error(e))
                        }))
                        .children(none.map(|text| {
                            div()
                                .debug_selector(|| "branch-none".to_owned())
                                .flex_none()
                                .px(style::r(16.))
                                .pt(style::r(10.))
                                .pb(style::r(6.))
                                .ty(style::ty::LABEL)
                                .text_color(style::muted())
                                .child(SharedString::from(text))
                        }))
                        .child(
                            div()
                                .id("branch-list")
                                .track_scroll(&self.scroll)
                                .max_h(max_h)
                                .overflow_y_scroll()
                                .p(style::r(6.))
                                .flex()
                                .flex_col()
                                .gap(style::r(2.))
                                .children(rows)
                                .children((self.shown.more > 0).then(|| {
                                    line(format!("{} more: type to narrow them", self.shown.more))
                                }))
                                .children(no_pulls.map(|text| {
                                    line(text).debug_selector(|| "branch-no-pulls".to_owned())
                                }))
                                .child(chasm_ui::scroll_edges::scroll_edges(
                                    "branch-edges",
                                    &self.scroll,
                                )),
                        )
                        .child(
                            crate::sheet::picker_footer()
                                .children(actions.map(|(enter, _)| {
                                    hint("branch-open", &["↵"], enter).on_click(cx.listener(
                                        |this, _, _, cx| this.pick(this.selected, false, None, cx),
                                    ))
                                }))
                                .children(actions.and_then(|(_, other)| other).map(|other| {
                                    hint(
                                        "branch-shell",
                                        chasm_editor::by_platform!(&["⌘↵"], &["Ctrl+↵"]),
                                        other,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, _, cx| this.pick(this.selected, true, None, cx),
                                    ))
                                }))
                                .child(div().flex_1())
                                .when(several, |d| {
                                    d.child(
                                        hint("branch-next-project", &["⇥"], "project").on_click(
                                            cx.listener(|this, _, _, cx| this.next_project(cx)),
                                        ),
                                    )
                                })
                                .child(
                                    hint(
                                        "branch-close",
                                        &["esc"],
                                        match self.mode {
                                            Mode::Open | Mode::Move => "close",
                                            Mode::Form => "back",
                                        },
                                    )
                                    .on_click(cx.listener(
                                        |_, _, _, cx| cx.emit(PickerEvent::Dismissed(None)),
                                    )),
                                ),
                        )
                        .into_any_element()
                },
            );
        Self::keyed(list.when(settling, |d| d.opacity(0.)), cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{project, worktree};

    fn branch(name: &str, remote: Option<&str>, at_ms: Option<i64>) -> CheckoutBranch {
        CheckoutBranch {
            name: name.into(),
            remote: remote.map(str::to_owned),
            author: "Mira Kowalczyk".into(),
            at_ms,
        }
    }

    fn pull(number: u64, branch: &str, fork: &str, local: Option<&str>) -> OpenPullRequest {
        OpenPullRequest {
            number,
            url: format!("https://github.com/o/r/pull/{number}"),
            title: "Uploads stall".into(),
            author: "mira".into(),
            draft: false,
            checks: None,
            review_requested: false,
            branch: branch.into(),
            fork: fork.into(),
            local: local.map(str::to_owned),
            updated_ms: Some(0),
        }
    }

    fn known(branches: Vec<CheckoutBranch>, pulls: Vec<OpenPullRequest>) -> Known {
        Known {
            branches: Some(branches),
            github: true,
            pulls: Some(Ok(Pulls {
                repo: "o/r".into(),
                remote: "origin".into(),
                list: pulls,
            })),
            ..Known::default()
        }
    }

    fn listed(known: &Known) -> Vec<Row> {
        let index = [
            project("p", "Repo", "/repo"),
            worktree("p", "/repo", Some("main"), true),
            worktree("p", "/topic", Some("topic"), false),
        ];
        let model = SidebarModel::build(index.iter());
        rows(&ProjectId("p".into()), known, &model)
    }

    #[test]
    fn a_pull_request_joins_the_branch_that_is_its_head() {
        let known = known(
            vec![
                branch("topic", None, Some(5)),
                branch("origin/fix", Some("origin"), Some(4)),
                branch("mine/fix", Some("mine"), Some(3)),
                branch("patch", None, Some(2)),
            ],
            vec![
                pull(1, "renamed", "", Some("topic")),
                pull(2, "fix", "", None),
                // Not the local branch that only has its name.
                pull(3, "patch", "fork", None),
            ],
        );
        let found: Vec<_> = (listed(&known).into_iter())
            .map(|r| (r.name, r.pull.map(|p| p.number), r.what))
            .collect();
        let names: Vec<_> = found.iter().map(|(n, p, _)| (n.as_str(), *p)).collect();
        assert_eq!(
            names,
            [
                ("topic", Some(1)),
                ("origin/fix", Some(2)),
                ("mine/fix", None),
                ("patch", None),
                ("fork:patch", Some(3)),
            ]
        );
        assert!(matches!(&found[0].2, Picked::Worktree(w) if w.path == "/topic"));
        assert!(matches!(&found[1].2, Picked::Branch(b) if b.pull == Some(2)));
        assert!(matches!(&found[4].2, Picked::Pull(p) if p.number == 3));
    }

    thread_local! {
        pub(super) static BUILT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[gpui::test]
    fn a_long_branch_list_builds_only_visible_rows(cx: &mut gpui::TestAppContext) {
        let project = ProjectId("p".into());
        let branches: Vec<_> = (0..80)
            .map(|i| branch(&format!("feature/branch-{i:03}"), None, Some(1000 - i)))
            .collect();
        cx.update(|cx| {
            SyncHub::init_offline(cx);
            cx.default_global::<Read>()
                .0
                .insert(project.clone(), known(branches, Vec::new()));
        });
        let hub = cx.update(|cx| SyncHub::global(cx));
        let model = Rc::new(SidebarModel::default());
        BUILT_ROWS.with(|n| n.set(0));
        let (_, mut cx) = cx.add_window_view(|window, cx| {
            BranchPicker::new(hub, Mode::Open, model, vec![project], "", window, cx)
        });
        cx.run_until_parked_with_frame();
        let built = BUILT_ROWS.with(std::cell::Cell::get);
        assert!(
            built > 0 && built < 40,
            "expected only visible rows to be built out of 80, got {built}"
        );
        assert!(cx.debug_bounds("branch-row-0").is_some());
        assert!(cx.debug_bounds("branch-row-75").is_none());
    }

    #[test]
    fn a_pull_request_is_a_number_or_a_url() {
        let number = |text: &str| typed_pull(text).map(|p| p.number);
        assert_eq!(number("#123"), Some(123));
        for url in [
            "https://github.com/o/r/pull/45/",
            "https://github.com/o/r/pull/45/files",
            "https://github.com/o/r/pull/45#issuecomment-1",
            "https://github.com/o/r/pull/45?w=1",
            "https://ghe.acme.test/o/r/pull/45",
        ] {
            let typed = typed_pull(url).unwrap();
            assert_eq!(
                (typed.number, typed.repo.as_deref()),
                (45, Some("o/r")),
                "{url}"
            );
        }
        for text in [
            "https://github.com/o/r/pull/",
            "feature/pull/45",
            "https://github.com/o/r/pull/files",
            "123",
            "feature/x",
        ] {
            assert_eq!(number(text), None, "{text}");
        }
    }
}
