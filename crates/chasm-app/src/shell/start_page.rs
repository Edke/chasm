//! The main area with nothing open: the latest past sessions, to continue,
//! and the repositories they ran in, to start another in. Without past
//! sessions it offers to open a project ([`Shell::nothing_open`]).
//!
//! The keys work while the window's own focus has them: ↑ and ↓ move, Enter
//! picks. The first row is highlighted until the user moves.

use std::time::Duration;

use chasm_protocol::{FetchBody, FetchError, FetchReq, HistoryHit, ProjectKind, Repo};
use gpui::KeyBinding;

use super::*;
use crate::chooser::{Confirm, Next, Opens, Previous};
use crate::harness;
use crate::prefix::Cmd;
use crate::search;
use crate::sidebar::ago;
use crate::ui::{Cap, kbd};

const KEY_CONTEXT: &str = "StartPage";
/// The shell's contexts while the page shows.
pub(super) const SHELL_CONTEXT: &str = "Shell StartPage";

/// How many sessions are listed, and how many repositories.
const LISTED: usize = 3;
/// Sessions asked for: enough to pass over those that can't be continued,
/// and to tell how many there are when there are few.
const ASKED: u32 = 100;
/// How often it asks again while the history is first being read.
const REFRESH: Duration = Duration::from_secs(2);

/// What a row picks.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Pick {
    /// Continues the harness's session of that ID.
    Session(Harness, String),
    /// Starts an agent in the repository at that path.
    Repo(String),
}

/// What it was asked under: the connection and the profile shown.
type Under = (u64, Option<String>);

#[derive(Default)]
pub(super) struct StartPage {
    /// Whose answers are shown or on their way; none while something else
    /// shows, so that coming back asks again.
    under: Option<Under>,
    hits: Vec<HistoryHit>,
    /// How many sessions there are, if few enough to tell.
    total: Option<usize>,
    /// There are more than those listed.
    more: bool,
    repos: Vec<Repo>,
    /// chasmd answered once: until then nothing is said.
    answered: bool,
    /// The row the user moved to; the first without one.
    moved: Option<Pick>,
    /// Counts the answers, for the pane to draw them.
    rev: u64,
}

impl StartPage {
    /// What the pane draws of it.
    pub fn stamp(&self) -> (u64, usize) {
        (self.rev, self.selected())
    }

    fn picks(&self) -> Vec<Pick> {
        (self.hits.iter())
            .map(|h| Pick::Session(h.harness, h.native_id.clone()))
            .chain(self.repos.iter().map(|r| Pick::Repo(r.path.clone())))
            .collect()
    }

    fn selected(&self) -> usize {
        (self.moved.as_ref())
            .and_then(|moved| self.picks().iter().position(|p| p == moved))
            .unwrap_or(0)
    }
}

/// The repositories of `known` that sessions ran in, the latest first, but
/// for those of another profile than `profile`.
fn worked_in<'a>(known: impl Iterator<Item = &'a Repo>, profile: Option<&str>) -> Vec<Repo> {
    let elsewhere =
        |r: &Repo| profile.is_some_and(|shown| r.profile.as_deref().is_some_and(|p| p != shown));
    let mut repos: Vec<Repo> = known
        .filter(|r| r.kind != ProjectKind::Home && r.last.is_some() && !elsewhere(r))
        .cloned()
        .collect();
    repos.sort_by_key(|r| std::cmp::Reverse(r.last.as_ref().map(|l| l.at_ms)));
    repos.truncate(LISTED);
    repos
}

pub(super) fn bind_keys(cx: &mut App) {
    let ctx = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("down", Next, ctx),
        KeyBinding::new("ctrl-n", Next, ctx),
        KeyBinding::new("up", Previous, ctx),
        KeyBinding::new("ctrl-p", Previous, ctx),
        KeyBinding::new("enter", Confirm, ctx),
    ]);
}

impl Shell {
    /// The main area has nothing open to show.
    fn nothing_shown(&self, cx: &App) -> bool {
        !self.page_open()
            && !self.unloaded()
            && self.loose.is_none()
            && self.stage() != Some(opening::Stage::Tab)
            && self.stripped_worktree(cx).is_none()
    }

    /// Whether the user hasn't visited a project of this profile yet, Home
    /// aside.
    pub(super) fn new_here(&self) -> bool {
        let home = self.home_worktree().map(|w| w.project);
        self.host.id().is_local() && self.workspace_loaded && !self.visits.any_but(home.as_ref())
    }

    /// Whether the main area lists past sessions, whose keys work.
    pub(super) fn start_page_shown(&self, cx: &App) -> bool {
        !self.start_page.hits.is_empty() && self.nothing_shown(cx)
    }

    /// Asks chasmd what the page lists, once each time it shows. What it
    /// listed before stays until the answer comes.
    pub(super) fn want_start_page(&mut self, cx: &mut Context<Self>) {
        if !self.nothing_shown(cx) {
            self.start_page.under = None;
            return;
        }
        let state = self.hub.read(cx).state();
        if !state.connected() {
            return;
        }
        let under = (state.connection(), self.profile.clone());
        if self.start_page.under.as_ref() != Some(&under) {
            self.start_page.under = Some(under.clone());
            self.ask_start_page(under, cx);
        }
    }

    fn ask_start_page(&mut self, under: Under, cx: &mut Context<Self>) {
        let mut filter =
            crate::history::filter::Filters::default().request(&self.all, sidebar::local_now());
        filter.profile = self.profile.clone();
        let sessions = FetchReq::BrowseHistory {
            query: String::new(),
            filter,
            after: None,
            limit: ASKED,
            order: Default::default(),
        };
        let (this, asked) = (cx.weak_entity(), under.clone());
        self.hub.update(cx, |hub, _| {
            // The hub keeps the repositories for every list of them.
            hub.fetch_then(
                FetchReq::Repos {},
                this.clone(),
                move |this: &mut Self, _, _, cx| {
                    if this.start_page.under.as_ref() == Some(&asked) {
                        this.list_start_repos(cx);
                    }
                },
            );
            hub.fetch_then(sessions, this, move |this: &mut Self, _, body, cx| {
                if this.start_page.under.as_ref() == Some(&under) {
                    this.start_sessions_answered(under, body, cx);
                }
            });
        });
    }

    fn start_sessions_answered(
        &mut self,
        under: Under,
        body: Result<FetchBody, FetchError>,
        cx: &mut Context<Self>,
    ) {
        let local = self.host.id().is_local();
        let page = &mut self.start_page;
        match body {
            Ok(FetchBody::BrowseHistory {
                hits,
                next,
                indexing,
            }) => {
                page.total = next.is_none().then_some(hits.len());
                let all = hits.len();
                page.hits = (hits.into_iter())
                    .filter(|h| search::continuation(h).is_ok())
                    .filter(|h| !local || !search::missing_directory(h))
                    .take(LISTED)
                    .collect();
                page.more = next.is_some() || all > page.hits.len();
                if indexing {
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(REFRESH).await;
                        let _ = this.update(cx, |this, cx| {
                            if this.start_page.under.as_ref() == Some(&under) {
                                this.ask_start_page(under, cx);
                            }
                        });
                    })
                    .detach();
                }
            }
            // Another view's request took its place: asked again.
            Err(FetchError::Superseded {}) => {
                page.under = None;
                return cx.notify();
            }
            _ => {}
        }
        page.answered = true;
        page.rev += 1;
        cx.notify();
    }

    fn list_start_repos(&mut self, cx: &mut Context<Self>) {
        let hub = self.hub.read(cx);
        let known = (hub.repos().unwrap_or_default().iter()).chain(&hub.repo_suggestions().repos);
        let repos = worked_in(known, self.profile.as_deref());
        if self.start_page.repos != repos {
            self.start_page.repos = repos;
            self.start_page.rev += 1;
            cx.notify();
        }
    }

    /// Moves the highlight, going round at the ends.
    pub(super) fn start_page_step(&mut self, down: bool, cx: &mut Context<Self>) {
        let picks = self.start_page.picks();
        let n = picks.len();
        if n == 0 {
            return;
        }
        let to = (self.start_page.selected() + if down { 1 } else { n - 1 }) % n;
        self.start_page.moved = picks.into_iter().nth(to);
        cx.notify();
    }

    pub(super) fn start_page_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = self.start_page.selected();
        if let Some(pick) = self.start_page.picks().into_iter().nth(at) {
            self.start_page_pick(&pick, window, cx);
        }
    }

    fn start_page_pick(&mut self, pick: &Pick, window: &mut Window, cx: &mut Context<Self>) {
        match pick {
            Pick::Session(harness, native_id) => {
                let hit = (self.start_page.hits.iter())
                    .find(|h| h.harness == *harness && h.native_id == *native_id)
                    .cloned();
                if let Some(hit) = hit {
                    self.continue_hit(&hit, None, window, cx);
                }
            }
            // One is being opened already.
            Pick::Repo(_) if self.opening.is_some() || self.new_agent.is_some() => {}
            Pick::Repo(path) => {
                self.focus_selected = true;
                self.open_repo(path.clone(), Opens::Agent, cx);
            }
        }
    }

    /// The page, or the offer to open a project where there are no past
    /// sessions.
    pub(super) fn start_page(&self, cx: &mut Context<Self>) -> Div {
        let page = &self.start_page;
        if page.hits.is_empty() {
            // Said once chasmd told that there are none.
            return match page.answered || !self.hub.read(cx).state().connected() {
                true => self.nothing_open(cx),
                false => div().flex_1(),
            };
        }
        let selected = page.selected();
        let now = sidebar::now_ms();
        let sessions = (page.hits.iter().enumerate())
            .map(|(at, hit)| self.start_session(at, at == selected, hit, now, cx));
        let from = page.hits.len();
        let repos = (page.repos.iter().enumerate()).map(|(n, repo)| {
            let at = from + n;
            self.start_repo(at, at == selected, repo, now, cx)
        });
        let rest = page.more.then(|| {
            let label = match page.total {
                Some(n) => format!("All {n} in History"),
                None => "All in History".to_owned(),
            };
            quiet_row("start-all-history", div().size(style::icon::I14), label).on_click(
                cx.listener(|this, _: &ClickEvent, window, cx| this.open_history(window, cx)),
            )
        });
        let open = quiet_row(
            "start-open-project",
            icon(Icon::FolderPlus, style::icon::I14).text_color(style::muted()),
            "Open project…",
        )
        .children((self.keymap.shortcut(Cmd::OpenProject)).map(|keys| {
            // A prefix and its key are two caps; a chord is one.
            div()
                .flex()
                .gap(style::r(3.))
                .children(keys.split(' ').map(|k| kbd(k.to_owned(), Cap::Fill)))
        }))
        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.open_project(window, cx)));
        let home = self.home_worktree().map(|home| {
            quiet_row(
                "start-home-shell",
                icon(Icon::Terminal, style::icon::I14).text_color(style::muted()),
                "Open shell in Home",
            )
            .on_click(
                cx.listener(move |this, _: &ClickEvent, _, cx| this.new_shell(home.clone(), cx)),
            )
        });
        let tutorial = self.new_here().then(|| {
            quiet_row(
                "start-tutorial",
                icon(Icon::Book, style::icon::I14).text_color(style::muted()),
                "Read the tutorial",
            )
            .child(icon(Icon::ArrowUpRight, style::icon::I12).text_color(style::faint()))
            .on_click(|_: &ClickEvent, _, cx| {
                crate::dev_control::open_url(&crate::menu_bar::docs_url("/tutorial/"), cx)
            })
        });
        let content = div()
            .w_full()
            .max_w(style::r(560.))
            .px(style::r(20.))
            .py(px(titlebar::ROW_HEIGHT))
            .flex()
            .flex_col()
            .child(heading("Continue a session"))
            .children(sessions)
            .children(rest)
            .child(heading("Or start a new one in").mt(style::r(26.)))
            .children(repos)
            .child(open)
            .children(home)
            .children(tutorial);
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("start-page")
                    .debug_selector(|| "start-page".to_owned())
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .w_full()
                            .min_h_full()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .child(content),
                    ),
            )
            .child(self.title_space())
    }

    fn start_session(
        &self,
        at: usize,
        selected: bool,
        hit: &HistoryHit,
        now: i64,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let (title, _) = crate::history_hit::shown_title(hit, self.host.id(), cx);
        let title = match title.trim() {
            "" => sidebar::model::UNTITLED.to_owned(),
            t => t.lines().next().unwrap_or_default().to_owned(),
        };
        let cwd = hit.cwd.as_deref().unwrap_or_default();
        let place = match search::worktree_holding(&self.all, cwd) {
            Some((_, project, _)) => project,
            None => (std::path::Path::new(cwd).file_name())
                .map_or_else(|| cwd.to_owned(), |n| n.to_string_lossy().into_owned()),
        };
        let pick = Pick::Session(hit.harness, hit.native_id.clone());
        self.start_row(at, selected, pick, cx)
            .child(harness::mark(
                hit.harness,
                style::icon::I14,
                style::muted(),
                1.,
            ))
            .child(name(title).flex_1().text_color(match selected {
                true => style::strong(),
                false => style::text(),
            }))
            .child(
                div()
                    .flex_none()
                    .max_w(style::r(160.))
                    .overflow_hidden()
                    .child(note(place)),
            )
            .child(
                div()
                    .flex_none()
                    .min_w(style::r(28.))
                    .flex()
                    .justify_end()
                    .child(match selected {
                        true => kbd("↵", Cap::Fill).into_any_element(),
                        false => note(ago(hit.last_ms, now)).into_any_element(),
                    }),
            )
    }

    fn start_repo(
        &self,
        at: usize,
        selected: bool,
        repo: &Repo,
        now: i64,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let path = match self.host.id().is_local() {
            true => crate::paths::tilde(&repo.path),
            false => repo.path.clone(),
        };
        let last = repo.last.as_ref().map(|last| {
            let when = match ago(last.at_ms, now) {
                now if now == "now" => now,
                ago => format!("{ago} ago"),
            };
            format!("{} · {when}", harness::short_name(last.harness))
        });
        self.start_row(at, selected, Pick::Repo(repo.path.clone()), cx)
            .child(icon(Icon::Repo, style::icon::I14).text_color(style::muted()))
            .child(
                name(repo.name.clone())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(style::strong()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(style::faint())
                    .child(SharedString::from(path))
                    .beside(style::ty::CAPTION.mono(), style::ty::UI),
            )
            .map(|row| match selected {
                true => row.child(note("New chat")).child(kbd("↵", Cap::Fill)),
                false => row.children(last.map(note)),
            })
    }

    fn start_row(
        &self,
        at: usize,
        selected: bool,
        pick: Pick,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        row(SharedString::from(format!("start-row-{at}")))
            .when(selected, |r| r.bg(style::sel()))
            .when(!selected, |r| r.hover(|s| s.bg(style::hover())))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.start_page_pick(&pick, window, cx)
            }))
    }
}

fn heading(text: &'static str) -> Div {
    div()
        .px(style::r(10.))
        .pb(style::r(6.))
        .ty(style::ty::LABEL)
        .font_weight(gpui::FontWeight::MEDIUM)
        .text_color(style::muted())
        .child(text)
}

fn row(id: impl Into<SharedString>) -> gpui::Stateful<Div> {
    let id: SharedString = id.into();
    let (target, selector) = (id.clone(), id.to_string());
    div()
        .id(id)
        .children(crate::dev_control::maybe_target(|| target.to_string()))
        .debug_selector(move || selector)
        .relative()
        .flex_none()
        .w_full()
        .h(style::r(34.))
        .px(style::r(10.))
        .flex()
        .items_center()
        .gap(style::r(10.))
        .rounded(style::radius::R7)
        .cursor_pointer()
}

/// A row that the keys pass over.
fn quiet_row(
    id: &'static str,
    mark: impl IntoElement,
    label: impl Into<SharedString>,
) -> gpui::Stateful<Div> {
    row(id)
        .text_color(style::muted())
        .hover(|s| s.bg(style::hover()).text_color(style::text()))
        .child(mark)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .ty(style::ty::LABEL)
                .child(label.into()),
        )
}

fn name(text: String) -> Div {
    div()
        .min_w_0()
        .truncate()
        .ty(style::ty::UI)
        .child(SharedString::from(text))
}

fn note(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .truncate()
        .text_color(style::faint())
        .child(text.into())
        .beside(style::ty::CAPTION, style::ty::UI)
}

#[cfg(test)]
mod tests {
    use chasm_protocol::{Action, RepoUse, Suggestions};
    use gpui::TestAppContext;

    use super::super::machines_tests::mount;
    use super::*;

    fn hit(id: &str, cwd: &std::path::Path) -> HistoryHit {
        HistoryHit {
            profile: None,
            counts: None,
            harness: Harness::Claude,
            native_id: id.into(),
            title: id.into(),
            title_matches: Vec::new(),
            missing: Vec::new(),
            cwd: Some(cwd.to_string_lossy().into_owned()),
            last_ms: 1,
            snippet: None,
            session: None,
            path: String::new(),
            resume_command: String::new(),
            no_fork: None,
            archived: None,
        }
    }

    fn repo(path: &str, at_ms: i64) -> Repo {
        Repo {
            path: path.into(),
            name: path.trim_start_matches('/').into(),
            kind: ProjectKind::Git,
            project: None,
            root: None,
            last: Some(RepoUse {
                harness: Harness::Claude,
                at_ms,
            }),
            profile: None,
        }
    }

    /// The keys act on the row highlighted, passing over a session whose
    /// directory is gone, and a list that comes later moves neither.
    #[gpui::test]
    fn the_keys_continue_a_session_or_start_an_agent(cx: &mut TestAppContext) {
        let (m, mut cx) = mount(&[], cx);
        let cx = &mut cx;
        let here = HostId::Local;
        let dir = tempfile::tempdir().unwrap();
        m.connect(&here, Vec::new(), 1, cx);
        let shell = m.shell(&here, cx);
        shell.update_in(cx, |s, window, cx| {
            (s.worktree, s.tab, s.loose) = (None, None, None);
            window.focus(&s.focus, cx);
            cx.notify();
        });
        cx.run_until_parked();
        let sessions = |ids: &[&str], cx: &mut _| {
            let gone = hit("gone", std::path::Path::new("/no/such/directory"));
            let hits = (std::iter::once(gone))
                .chain(ids.iter().map(|id| hit(id, dir.path())))
                .collect();
            let body = FetchBody::BrowseHistory {
                hits,
                next: None,
                indexing: false,
            };
            let kind = |what: &FetchReq| matches!(what, FetchReq::BrowseHistory { .. });
            m.answer(&here, kind, Ok(body), cx);
        };
        let body = FetchBody::Repos {
            repos: vec![repo("/old", 1)],
            roots: Vec::new(),
            suggestions: Suggestions {
                repos: vec![repo("/new", 2)],
                roots: Vec::new(),
            },
        };
        m.answer(
            &here,
            |what| matches!(what, FetchReq::Repos {}),
            Ok(body),
            cx,
        );
        sessions(&["a", "b"], cx);
        let acted = |cx: &mut gpui::VisualTestContext| {
            m.hub(&here, cx).read_with(cx, |hub, _| {
                (hub.acted().iter())
                    .filter_map(|(_, a)| match a {
                        Action::NewSession { resume, .. } => resume.clone(),
                        Action::OpenProject { path } => Some(path.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        };
        // a, b, /new, /old: round the end, then to the newest repository.
        cx.simulate_keystrokes("up up");
        shell.update(cx, |s, cx| {
            s.start_page.hits.insert(0, hit("later", dir.path()));
            cx.notify();
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(acted(cx), ["/new"]);
        shell.update(cx, |s, _| {
            s.opening = None;
            s.start_page.moved = None;
            s.start_page.hits.remove(0);
        });
        cx.simulate_keystrokes("enter");
        assert_eq!(acted(cx), ["/new", "a"]);
    }

    #[gpui::test]
    fn tutorial_link_retires_after_a_non_home_project_visit(cx: &mut TestAppContext) {
        let remote = HostId::Remote(crate::hosts::ServerId::parse("srv-devbox").unwrap());
        let (m, mut cx) = mount(&["devbox"], cx);
        let cx = &mut cx;
        let here = HostId::Local;

        let local = m.shell(&here, cx);
        let home_id = ProjectId("p".into());
        let proj_id = ProjectId("proj".into());

        // Unloaded workspace never shows the link.
        local.read_with(cx, |s, _| assert!(!s.new_here()));

        // Loaded local workspace with no visits shows it.
        m.connect(&here, super::super::machines_tests::chats(&[]), 1, cx);
        local.update(cx, |s, _| {
            let mut model = (*s.model).clone();
            if let Some(p) = model.projects.iter_mut().find(|p| p.id == home_id) {
                p.kind = ProjectKind::Home;
            }
            s.model = std::rc::Rc::new(model);
            s.visits = crate::visits::Visits::default();
        });
        local.read_with(cx, |s, _| assert!(s.new_here()));

        // Visiting only Home keeps it.
        local.update(cx, |s, _| {
            s.visits.record(None, &home_id, None, None, 1);
        });
        local.read_with(cx, |s, _| assert!(s.new_here()));

        // Visiting a non-Home project retires it.
        local.update(cx, |s, _| {
            s.visits.record(None, &proj_id, None, None, 2);
        });
        local.read_with(cx, |s, _| assert!(!s.new_here()));

        // Remote hosts never show it even with a loaded empty workspace.
        let remote_shell = m.shell(&remote, cx);
        remote_shell.update(cx, |s, _| s.workspace_loaded = true);
        remote_shell.read_with(cx, |s, _| assert!(!s.new_here()));
    }
}
