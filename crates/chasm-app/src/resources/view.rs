//! How the jobs draw: the runaway chip, a worktree’s hover card, the
//! status bar's resources tooltip and the popover.

use crate::style::Pressable;
use chasm_ui::float::Floats as _;
use std::cell::Cell;
use std::rc::Rc;

use chasm_config::OutsideProcesses;
use chasm_model::{RunSeq, SessionId};
use chasm_protocol::{
    Job, JobOwner, JobRole, JobsSnapshot, RunawayKind, SessionStatus, WorktreeRef,
};
use chasm_ui::tip::Beside as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, EntityId, FontWeight, IntoElement, ParentElement,
    Pixels, Render, Rgba, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
    prelude::*,
};

use super::{Chip, cpu};
use crate::fmt::gib;
use crate::hosts::{HostId, HostRegistry};
use crate::icons::{Icon, icon, status_icon};
use crate::sidebar;
use crate::sidebar::model::{AgentRow, ProjectGroup, SidebarModel, WorktreeGroup};
use crate::style;
use crate::style::Typed as _;

/// The hover card's width.
pub const CARD_WIDTH: f32 = 380.;
/// The popover's width.
pub const POPOVER_WIDTH: f32 = 520.;

pub const CPU_NOTE: &str = "CPU is a share of one core. Expand a row to see what it includes.";

/// A runaway's chip: its gauge or memory icon and number, or the icon
/// alone (`bare`) on a folded project's heading. Callers attach the click.
pub fn chip(id: impl Into<SharedString>, chip: &Chip, bare: bool) -> Stateful<Div> {
    let color = if chip.red {
        style::fail()
    } else {
        style::hot()
    };
    let glyph = match chip.kind {
        RunawayKind::Cpu {} => Icon::Gauge,
        RunawayKind::Memory {} => Icon::Memory,
    };
    let tip = SharedString::from(chip.tip.clone());
    div()
        .id(id.into())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .gap(style::r(3.))
        .h(style::r(18.))
        .when(bare, |d| d.w(style::r(20.)))
        .when(!bare, |d| d.pl(style::r(4.)).pr(style::r(5.)))
        .rounded(style::r(9.))
        .ty(style::ty::CAPTION.mono())
        .text_color(color)
        .bg(style::alpha(color, 0.15))
        .tinted_with(style::alpha(color, 0.26), style::alpha(color, 0.36))
        .cursor_pointer()
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        .child(icon(glyph, style::icon::I11).text_color(color))
        .when(!bare, |d| d.child(SharedString::from(chip.label.clone())))
}

/// A number cell: CPU 40 px wide or memory 54, in mono, coloured when its
/// job runs away by that measure.
fn cell(text: String, width: f32, hot: Option<Rgba>) -> Div {
    div()
        .flex_none()
        .w(style::r(width))
        .flex()
        .justify_end()
        .ty(style::ty::MICRO.mono())
        .text_color(hot.unwrap_or(style::muted()))
        .when(hot.is_some(), |d| d.font_weight(FontWeight::SEMIBOLD))
        .child(SharedString::from(text))
}

/// The colour of `job`'s cell for `kind`, if it runs away by it.
fn heat(s: &JobsSnapshot, job: Option<&Job>, kind: RunawayKind) -> Option<Rgba> {
    let job = job?;
    let r = job.runaway.as_ref().filter(|r| r.kind == kind)?;
    Some(
        if super::red(s, job) && (r.kind == RunawayKind::Memory {}) {
            style::fail()
        } else {
            style::hot()
        },
    )
}

fn numbers(s: &JobsSnapshot, job: Option<&Job>, share: Option<f32>, footprint: u64) -> [Div; 2] {
    [
        cell(
            share.map_or_else(|| "—".to_owned(), cpu),
            40.,
            heat(s, job, RunawayKind::Cpu {}),
        ),
        cell(
            super::memory_text(Some(footprint)),
            54.,
            heat(s, job, RunawayKind::Memory {}),
        ),
    ]
}

fn row() -> Div {
    div()
        .flex()
        .items_center()
        .gap(style::r(7.))
        .min_h(style::r(22.))
        .ty(style::ty::LABEL)
        .text_color(style::text2())
}

fn kid() -> Div {
    row()
        .pl(style::r(21.))
        .min_h(style::r(20.))
        .text_color(style::muted())
}

/// A row's name: it takes the room left, cut short with an ellipsis.
fn name(text: impl Into<SharedString>, mono: bool) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .text_ellipsis()
        .when(mono, |d| d.ty(style::ty::MICRO.mono()))
        .child(text.into())
}

fn tag(text: impl Into<SharedString>, color: Rgba) -> Div {
    div()
        .flex_none()
        .ty(style::ty::MICRO)
        .text_color(color)
        .child(text.into())
}

fn lead(glyph: impl IntoElement) -> Div {
    div()
        .flex_none()
        .w(style::r(14.))
        .flex()
        .justify_center()
        .text_color(style::muted())
        .child(glyph)
}

type OpenPort = dyn Fn(&super::LinePort, bool, &mut Window, &mut App);
type PortHint = dyn Fn(&super::LinePort, &App) -> String;

/// What a click on a web page's port does.
#[derive(Clone)]
pub struct PortLinks {
    /// Opens its page, in the system browser if told so.
    pub open: Rc<OpenPort>,
    /// What a click does, for its tooltip.
    pub hint: Rc<PortHint>,
}

/// The ports `jobs` listen on, web pages first, in mono: a web page's in
/// the accent, opening on a click as `links` does.
fn ports<'a>(
    shared: &'a std::collections::HashSet<u16>,
    jobs: impl IntoIterator<Item = &'a Job>,
    links: Option<&PortLinks>,
) -> Option<Div> {
    let all = super::ordered(
        jobs.into_iter()
            .flat_map(|job| super::displayed_ports(job, shared))
            .collect(),
    );
    if all.is_empty() {
        return None;
    }
    let tags = all.into_iter().map(|p| {
        let web = p.is_web() && p.actionable();
        let label = div()
            .id(SharedString::from(format!(
                "res-port-{}-{}",
                p.job.0, p.listener.port
            )))
            .text_color(if web { style::accent() } else { style::muted() })
            .child(SharedString::from(format!(":{}", p.listener.port)));
        let Some(links) = links.filter(|_| web).cloned() else {
            return label;
        };
        let (port, PortLinks { open, hint }) = (p.clone(), links);
        label
            .cursor_pointer()
            .tooltip_beside(move |_, cx| {
                let tip = format!("{}\n{}", port.external_url(), hint(&port, cx));
                crate::tooltip::text(tip, cx)
            })
            .hover(|s| s.underline())
            .on_click(move |event, window, cx| {
                cx.stop_propagation();
                open(&p, event.modifiers().shift, window, cx)
            })
    });
    Some(
        div()
            .flex_none()
            .flex()
            .gap(style::r(5.))
            .ty(style::ty::MICRO.mono())
            .children(tags),
    )
}

fn note(text: impl Into<SharedString>) -> Div {
    div()
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .child(text.into())
}

/// What stops an agent's process from the table, where it can be.
pub type StopAgent = Rc<dyn Fn(SessionId, Option<RunSeq>, &mut Window, &mut App)>;

/// What stops a job, named by its process, from the table.
pub type StopJob = Rc<dyn Fn(&Job, &mut Window, &mut App)>;

/// The table's Stops, where the user can act.
#[derive(Clone)]
pub struct Stops {
    pub agent: StopAgent,
    pub job: StopJob,
}

/// What a worktree's table draws from.
pub struct Table<'a> {
    pub snapshot: &'a JobsSnapshot,
    pub project: &'a ProjectGroup,
    pub group: &'a WorktreeGroup,
    /// Whose worktree it is.
    pub host: &'a HostId,
    pub model: &'a SidebarModel,
    pub listed: OutsideProcesses,
    /// When what it shows of agents is from.
    pub as_of: crate::times::AsOf,
    /// The agent a nested row's card tells of above the table, which lists
    /// it by what it does: its title is right there.
    pub told: Option<Told>,
}

/// The agent a card tells of besides its worktree.
pub struct Told {
    pub session: SessionId,
    /// "Agent · working 4m 12s".
    pub doing: String,
}

/// How many of an owner's commands a card that tells of its agent lists,
/// before it sums the rest.
const TOLD_COMMANDS: usize = 2;

struct HoverRows<'a> {
    rows: Vec<AnyElement>,
    tracked: Vec<&'a Job>,
    /// How many agents and terminals `tracked` belong to.
    owners: usize,
    has_processes: bool,
    stopped: usize,
}

impl Table<'_> {
    fn worktree(&self) -> WorktreeRef {
        WorktreeRef {
            project: self.project.id.clone(),
            path: self.group.path.clone(),
        }
    }

    fn head(&self) -> (Div, Option<Div>) {
        let g = self.group;
        if g.folder {
            let title = format!("{} · {}", self.project.name, g.label);
            return (
                name(title, false)
                    .text_ellipsis_middle()
                    .text_color(style::text()),
                None,
            );
        }
        let diff = sidebar::stats::describe(g, style::ty::LABEL.mono());
        let top = div()
            .flex()
            .items_center()
            .gap(style::r(8.))
            .text_color(style::text())
            .child(name(g.label.clone(), true).ty(style::ty::LABEL.mono()))
            .children(g.pr.as_ref().map(|pr| {
                let of = self.host.bind(self.worktree());
                sidebar::pr_badge(format!("res-pr-{}", g.path), pr, false, of)
            }))
            .children(diff);
        let path = div()
            .mt(style::r(-6.))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis_middle()
            .ty(style::ty::MICRO.mono())
            .text_color(style::faint())
            .child(SharedString::from(crate::paths::tilde(&g.path)));
        (top, Some(path))
    }

    /// What the heading's diff stats count.
    fn changes(&self) -> Option<Div> {
        let summary = sidebar::stats::summary(self.group).filter(|_| !self.group.folder)?;
        Some(
            div()
                .mt(style::r(-4.))
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(SharedString::from(summary)),
        )
    }

    /// How a main checkout stands to its remote branch.
    fn upstream(&self) -> Option<Div> {
        let said = sidebar::upstream::summary(self.group, sidebar::now_ms())?;
        Some(
            div()
                .mt(style::r(-4.))
                .ty(style::ty::CAPTION)
                .text_color(style::muted())
                .child(SharedString::from(said)),
        )
    }

    /// What the table calls `session`'s agent, if the card tells of it.
    fn doing(&self, session: SessionId) -> Option<String> {
        (self.told.as_ref())
            .filter(|t| t.session == session)
            .map(|t| t.doing.clone())
    }

    /// Summarize the same owners as Processes, including their commands.
    fn rows(&self) -> HoverRows<'_> {
        let s = self.snapshot;
        let shared = super::shared_ports(&s.jobs);
        let here = self.worktree();
        let (strays, mut jobs): (Vec<_>, Vec<_>) =
            super::in_worktree(s, &here).partition(|j| matches!(j.owner, JobOwner::Stray {}));
        if self.group.folder {
            // chasmd assigns agent jobs by directory only for Git. A folder
            // owns its sessions' jobs, not everything running under its path.
            jobs.extend(s.jobs.iter().filter(|j| {
                j.worktree.is_none()
                    && matches!(j.owner, JobOwner::Agent { session }
                        if self.group.agents.iter().any(|a| a.id == session))
            }));
        }
        let mut rows = Vec::new();
        let has_processes = !jobs.is_empty() || !strays.is_empty();
        let mut stopped = 0;
        let mut hidden = Vec::new();
        let groups = tree::owners(&jobs);
        let owners = groups.len();
        for group in groups {
            let first = group[0];
            if tree::hidden(self.model, first) {
                hidden.extend(group);
                continue;
            }
            let glyph = match first.owner {
                JobOwner::Agent { session } => {
                    let (glyph, color) =
                        sidebar::agent_glyph_as_of(self.model.agent(session), self.as_of);
                    lead(status_icon(glyph, style::icon::I12, color))
                }
                _ => lead(icon(Icon::Terminal, style::icon::I12).text_color(style::muted())),
            };
            let (share, bytes) = tree::usage(&group);
            let doing = match first.owner {
                JobOwner::Agent { session } => self.doing(session),
                _ => None,
            };
            let label = doing.unwrap_or_else(|| tree::owner_label(self.model, &group));
            rows.push(
                row()
                    .child(glyph)
                    .child(name(label, false).flex_1())
                    .children(ports(&shared, group.iter().copied(), None))
                    .children(numbers(
                        s,
                        super::worst(group.iter().copied()),
                        share,
                        bytes,
                    ))
                    .into_any_element(),
            );
            let commands: Vec<_> = (group.into_iter())
                .filter(|j| matches!(j.role, JobRole::Command {} | JobRole::Foreground {}))
                .collect();
            // One more takes the room of the line that would count it.
            let listed = match self.told {
                Some(_) if commands.len() > TOLD_COMMANDS + 1 => TOLD_COMMANDS,
                _ => commands.len(),
            };
            let (listed, rest) = commands.split_at(listed);
            for j in listed {
                rows.push(
                    kid()
                        .child(name(j.command.clone(), true).flex_1())
                        .children(numbers(s, Some(j), j.cpu, j.footprint))
                        .into_any_element(),
                );
            }
            if !rest.is_empty() {
                let (share, bytes) = tree::usage(rest);
                rows.push(
                    kid()
                        .child(name(format!("{} more commands", rest.len()), false).flex_1())
                        .children(numbers(s, super::worst(rest.iter().copied()), share, bytes))
                        .into_any_element(),
                );
            }
        }
        if !hidden.is_empty() {
            let (share, bytes) = tree::usage(&hidden);
            rows.push(
                row()
                    .child(name("Other profiles", false).flex_1())
                    .children(numbers(s, None, share, bytes))
                    .into_any_element(),
            );
        }
        for a in self.group.agents.iter().filter(|a| a.disposition.is_none()) {
            if jobs
                .iter()
                .any(|j| j.owner == JobOwner::Agent { session: a.id })
            {
                continue;
            }
            let running = sidebar::has_process(a);
            if !running && a.status != (SessionStatus::New {}) {
                stopped += 1;
                if self.group.folder {
                    continue;
                }
            }
            let status = unsampled_status(a, self.group.folder);
            let (glyph, color) = sidebar::agent_glyph_as_of(Some(a), self.as_of);
            rows.push(
                row()
                    .child(lead(status_icon(glyph, style::icon::I12, color)))
                    .child(
                        name(
                            (self.doing(a.id))
                                .unwrap_or_else(|| sidebar::model::agent_name(Some(a))),
                            false,
                        )
                        .flex_1(),
                    )
                    .child(note(status))
                    .into_any_element(),
            );
        }
        let (listed, counted): (Vec<_>, Vec<_>) = strays
            .into_iter()
            .partition(|_| self.listed == OutsideProcesses::All);
        for j in listed {
            rows.push(
                row()
                    .child(lead(
                        icon(Icon::Process, style::icon::I12).text_color(style::muted()),
                    ))
                    .child(name(j.command.clone(), true))
                    .when(j.procs.len() > 1, |r| {
                        r.child(tag(format!("+{}", j.procs.len() - 1), style::faint()))
                    })
                    .child(tag("outside Chasm", style::faint()))
                    .child(div().flex_1())
                    .children(ports(&shared, [j], None))
                    .children(numbers(s, Some(j), j.cpu, j.footprint))
                    .into_any_element(),
            );
        }
        if !counted.is_empty() {
            let (share, bytes) = tree::usage(&counted);
            rows.push(
                row()
                    .child(lead(
                        icon(Icon::Process, style::icon::I12).text_color(style::muted()),
                    ))
                    .child(
                        name(outside_count(counted.len()), false)
                            .flex_1()
                            .text_color(style::faint()),
                    )
                    .children(numbers(
                        s,
                        super::worst(counted.iter().copied()),
                        share,
                        bytes,
                    ))
                    .into_any_element(),
            );
        }
        HoverRows {
            rows,
            tracked: jobs,
            owners,
            has_processes,
            stopped,
        }
    }

    fn render(&self) -> Option<Div> {
        let content = self.rows();
        let stopped = content.stopped;
        if content.rows.is_empty() && stopped == 0 {
            // Nowhere else is it said that the check failed.
            let failed = (self.group.upstream.as_ref()).is_some_and(|u| u.failed);
            return failed.then(|| self.heading());
        }
        let card = self.heading();
        let off = (stopped > 0).then(|| {
            if self.group.folder {
                let noun = if stopped == 1 { "session" } else { "sessions" };
                return note(format!("{stopped} stopped {noun} · Send a message to resume."))
                    .text_color(style::muted());
            }
            note(if stopped == 1 {
                "One agent is not running; it starts again when you send it a message.".to_owned()
            } else {
                format!(
                    "{stopped} agents are not running; each starts again when you send it a message."
                )
            })
        });
        if self.group.folder && !content.has_processes {
            return Some(card.children(content.rows).children(off));
        }
        Some(card.child(processes(content, true)).children(off))
    }

    /// The worktree as its card heads it: name, stats, pull request, path
    /// and what the stats count.
    fn heading(&self) -> Div {
        let (top, path) = self.head();
        div()
            .debug_selector(|| "card-heading".into())
            .flex()
            .flex_col()
            .gap(style::r(8.))
            .child(top)
            .children(path)
            .children(self.changes())
            .children(self.upstream())
    }
}

/// A part of a card under a line that sets it off from the one above.
fn part() -> Div {
    div()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(style::border())
}

/// The table of what runs in a worktree, summed at its foot if `total`.
fn processes(content: HoverRows, total: bool) -> Div {
    let (share, footprint) = tree::usage(&content.tracked);
    let th = |text: &'static str, width: f32| {
        div()
            .flex_none()
            .w(style::r(width))
            .flex()
            .justify_end()
            .child(text)
    };
    part()
        .debug_selector(|| "card-processes".into())
        .pt(style::r(6.))
        .child(
            row()
                .min_h(style::r(18.))
                .ty(style::ty::MICRO)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(style::faint())
                .child(div().flex_1().child("PROCESSES"))
                .child(th("CPU", 40.))
                .child(th("MEMORY", 54.)),
        )
        .children(content.rows)
        .when(total, |d| {
            d.child(
                row()
                    .mt(style::r(4.))
                    .pt(style::r(5.))
                    .border_t_1()
                    .border_color(style::border())
                    .text_color(style::muted())
                    .child(div().flex_1().child("Agents & terminals"))
                    .child(cell(share.map_or_else(String::new, cpu), 40., None))
                    .child(cell(super::memory_text(Some(footprint)), 54., None)),
            )
        })
}

fn job_button(job: &Job, stop: StopJob) -> Stateful<Div> {
    let tip = SharedString::from(super::stop_label(job));
    let job = job.clone();
    stop_button(format!("stop-job-{}-{}", job.pid, job.start_us), tip).on_click(
        move |_, window, cx| {
            cx.stop_propagation();
            stop(&job, window, cx)
        },
    )
}

/// Only an idle agent without commands can stop here.
fn stop_agent_button(a: &AgentRow, rt: &Job, stop: StopAgent) -> Stateful<Div> {
    let (id, run) = (a.id, rt.run);
    let tip = SharedString::from(format!(
        "Stop the agent using {}",
        super::memory_text(Some(rt.footprint))
    ));
    stop_button(format!("stop-agent-{id}"), tip).on_click(move |_: &ClickEvent, window, cx| {
        cx.stop_propagation();
        stop(id, run, window, cx)
    })
}

/// A row's Stop, which says what it stops on hover.
fn stop_button(id: String, tip: SharedString) -> Stateful<Div> {
    div()
        .id(SharedString::from(id))
        .flex_none()
        .h(style::r(18.))
        .px(style::r(6.))
        .flex()
        .items_center()
        .rounded(style::radius::R4)
        .border_1()
        .border_color(style::border())
        .ty(style::ty::MICRO)
        .text_color(style::muted())
        .cursor_pointer()
        .hover(|s| {
            s.text_color(style::fail())
                .border_color(style::alpha(style::fail(), 0.45))
                .bg(style::alpha(style::fail(), 0.12))
        })
        .active(|s| {
            s.text_color(style::fail())
                .border_color(style::alpha(style::fail(), 0.45))
                .bg(style::alpha(style::fail(), 0.22))
        })
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        .child("Stop")
}

/// A floating surface's chrome: its edge, fill and shadow.
fn shell(width: f32) -> Div {
    div()
        .w(style::r(width))
        .flex()
        .flex_col()
        .rounded(style::radius::R8)
        .border_1()
        .border_color(style::edge())
        .bg(style::panel2())
        .shadow(vec![
            chasm_ui::shadow(style::shadows::popup_ring().into(), 0., 0., 1.),
            chasm_ui::shadow(style::shadows::popup_shadow().into(), 16., 40., 0.),
        ])
        .ty(style::ty::LABEL)
}

/// The frame of a hover card or the popover.
pub fn frame(width: f32) -> Div {
    shell(width)
        .gap(style::r(10.))
        .px(style::r(12.))
        .pt(style::r(10.))
        .pb(style::r(11.))
}

mod tree;
pub use tree::{Group, TableView, sections};

/// The hover card's row for the processes outside Chasm it doesn't list.
fn outside_count(n: usize) -> String {
    match n {
        1 => "1 process outside Chasm".to_owned(),
        n => format!("{n} processes outside Chasm"),
    }
}

/// The sidebar hover card for a worktree or folder with sessions or jobs.
pub fn card(table: &Table) -> Option<Div> {
    table.render().map(|d| frame(CARD_WIDTH).child(d))
}

/// The card of a row that stands for a worktree and its one agent: the
/// worktree's heading, what the agent was `said` to and says, and what
/// runs there. A sum of one agent would repeat its line, so it goes.
pub fn nested_card(table: &Table, said: Div) -> Div {
    let content = table.rows();
    let total = content.owners > 1;
    frame(CARD_WIDTH)
        .gap(style::r(8.))
        .child(table.heading())
        .child(part().pt(style::r(8.)).child(said))
        .child(processes(content, total))
}

/// The same while the worktree merges: how the `merge` goes takes the
/// place of the worktree's heading and processes, as on its own card.
pub fn nested_merge_card(merge: Div, said: Div) -> Div {
    frame(CARD_WIDTH)
        .gap(style::r(8.))
        .child(merge)
        .child(part().pt(style::r(8.)).child(said))
}

/// The popover's line for what Chasm and its work use in all.
fn total(m: &super::MemorySummary) -> Div {
    row()
        .min_h(style::r(20.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(style::strong())
        .child(name("Chasm + agents & terminals", false).flex_1())
        .child(div().ty(style::ty::CAPTION.mono()).child(m.total.clone()))
}

fn divider() -> Div {
    div()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(style::edge())
        .pt(style::r(7.))
}

/// How much of the machine's memory is in use, and how short of it macOS
/// says it is.
struct Host {
    state: Option<&'static str>,
    /// The colour of a shortage; `None` while there is none.
    alarm: Option<Rgba>,
    /// Bytes in use, where the capacity they are of is known.
    used: Option<u64>,
    capacity: u64,
}

impl Host {
    fn of(s: &JobsSnapshot) -> Self {
        use chasm_protocol::MemoryPressure::*;
        let (state, alarm) = match s.host.pressure {
            Some(Normal {}) => (Some("normal"), None),
            Some(Elevated {}) => (Some("elevated"), Some(style::wait())),
            Some(Critical {}) => (Some("critical"), Some(style::fail())),
            None => (None, None),
        };
        let capacity = s.host.memory;
        Self {
            state,
            alarm,
            used: s.host.used.filter(|_| capacity > 0),
            capacity,
        }
    }

    /// The gigabytes in use and the gigabytes there are.
    fn in_use(&self) -> Option<(String, String)> {
        self.used.map(|n| {
            (
                format!("{:.1}", gib(n)),
                format!("{:.0}", gib(self.capacity)),
            )
        })
    }
}

/// What the machine is called where its memory shows.
pub fn machine_name(host: &HostId, cx: &App) -> SharedString {
    match HostRegistry::try_global(cx).filter(|_| !host.is_local()) {
        Some(hosts) => hosts.read(cx).host_display_name(host).to_owned().into(),
        None if cfg!(target_os = "macos") => "This Mac".into(),
        None => "System".into(),
    }
}

/// The Processes popover's line for the machine, called `machine`.
pub fn host(machine: &str, s: &JobsSnapshot) -> Div {
    let host = Host::of(s);
    let state = host.state.unwrap_or("unknown");
    row()
        .ty(style::ty::CAPTION)
        .text_color(host.alarm.unwrap_or(style::muted()))
        .child(name(format!("{machine} · Pressure {state}"), false).flex_1())
        .children(host.in_use().map(|(n, of)| format!("{n} of {of} GB")))
}

fn includes(multi: bool) -> &'static str {
    if multi {
        "All profiles, including helpers and commands."
    } else {
        "Includes helpers and commands they run."
    }
}

/// What the popover shows of the desktop app's parts.
pub enum AppParts {
    /// The system doesn't say what they are.
    Unknown,
    Folded,
    Shown(Option<super::AppBreakdown>),
}

pub fn memory_summary(
    m: super::MemorySummary,
    multi: bool,
    parts: AppParts,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Div {
    let part = |label: &str, chevron: Option<Icon>, detail: String, value: String| {
        row()
            .child(label.to_owned())
            .children(chevron.map(|glyph| {
                icon(glyph, style::icon::I11)
                    .text_color(style::muted())
                    .ml(style::r(-3.))
            }))
            .child(
                name(detail, false)
                    .flex_1()
                    .ty(style::ty::CAPTION)
                    .text_color(style::muted()),
            )
            .child(div().ty(style::ty::CAPTION.mono()).child(value))
    };
    let (chevron, shown) = match parts {
        AppParts::Unknown => (None, None),
        AppParts::Folded => (Some(Icon::ChevronRight), None),
        AppParts::Shown(b) => (Some(Icon::ChevronDown), Some(b)),
    };
    let (label, detail) = match &m.app {
        Some(app) => (
            "App & service",
            format!("Desktop {app} · Service {}", m.daemon),
        ),
        None => ("Service", String::new()),
    };
    let app = part(label, chevron, detail, m.overhead.clone());
    let app = match chevron {
        None => app.into_any_element(),
        Some(_) => app
            .id("app-memory")
            .relative()
            .children(crate::dev_control::maybe_target(|| "app-memory"))
            .mx(style::r(-6.))
            .px(style::r(6.))
            .rounded(style::radius::R4)
            .tinted()
            .cursor_pointer()
            .on_click(on_toggle)
            .into_any_element(),
    };
    divider()
        .child(total(&m))
        .child(app)
        .children(shown.map(|b| app_parts(b, cx)))
        .child(part(
            "Agents & terminals",
            None,
            format!("Agents {} · Terminals {}", m.agents, m.terminals),
            m.work,
        ))
        .child(note(includes(multi)))
}

/// A darker step of `c` for paired chart segments, mixing toward the dark
/// recessed `well` on dark themes and toward dark ink (`strong`) on light
/// themes so segments stay richer rather than washing out toward light gray.
fn darker_step(c: Rgba) -> Rgba {
    let target = if style::current().is_dark {
        style::well()
    } else {
        style::strong()
    };
    style::mix(c, 0.68, target)
}

/// The colours of the desktop app's parts in use, as listed. Parts of a
/// kind share a hue, the smaller a darker step of it: what is drawn, the
/// terminals, what chats show, and a neutral for the rest. None is a
/// status colour.
fn part_colors() -> [Rgba; 6] {
    [
        style::accent(),
        darker_step(style::accent()),
        style::syntax().ty,
        darker_step(style::merged()),
        style::merged(),
        style::faint(),
    ]
}

/// The desktop app's parts under its row: one bar of its whole footprint,
/// what it freed left as empty track beside what it uses, then each part
/// in use.
fn app_parts(b: Option<super::AppBreakdown>, cx: &App) -> Div {
    let list = div().flex().flex_col().pl(style::r(21.)).pb(style::r(4.));
    let Some(b) = b else {
        return list.child(note("Unavailable"));
    };
    let figure = |bytes: u64, color: Rgba| {
        size(
            &super::memory_text(Some(bytes)),
            style::ty::CAPTION.mono(),
            color,
            cx,
        )
    };
    let caption = || {
        div()
            .flex()
            .items_center()
            .gap(style::r(6.))
            .min_h(style::r(20.))
            .ty(style::ty::CAPTION)
            .text_color(style::muted())
    };
    let parts = b.parts().into_iter().zip(part_colors());
    let mut segments: Vec<(u64, Fill)> = (parts.clone())
        .map(|(p, color)| (p.2, color.into()))
        .collect();
    segments.push((b.freed, Fill::Empty));
    list.child(
        div()
            .flex()
            .justify_between()
            .gap(style::r(12.))
            .child(
                caption()
                    .debug_selector(|| "app-in-use".to_owned())
                    .child("In use")
                    .child(figure(b.in_use(), style::text())),
            )
            .children((b.freed > 0).then(|| {
                caption()
                    .debug_selector(|| "app-freed".to_owned())
                    .child(swatch(Fill::Empty))
                    .child("Freed, kept for reuse")
                    .child(figure(b.freed, style::muted()))
            })),
    )
    .child(
        div()
            .pt(style::r(2.))
            .pb(style::r(7.))
            .child(bar(&segments, 8.).debug_selector(|| "app-bar".to_owned())),
    )
    .children(
        parts
            .enumerate()
            .map(|(i, ((label, detail, bytes), color))| {
                row()
                    .min_h(style::r(20.))
                    .gap(style::r(8.))
                    .ty(style::ty::CAPTION)
                    .child(swatch(color))
                    .child(
                        name(label, false)
                            .flex_none()
                            .w(style::r(PART_NAME_WIDTH))
                            .text_color(style::text()),
                    )
                    .child(
                        name(detail, false)
                            .debug_selector(move || format!("app-part-holds-{i}"))
                            .flex_1()
                            .text_color(style::faint()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(style::r(52.))
                            .flex()
                            .justify_end()
                            .child(figure(bytes, style::text())),
                    )
            }),
    )
    .child(note(if b.freed > 0 {
        "Chasm uses freed memory again before asking for more. Sizes are approximate."
    } else {
        "Sizes are approximate."
    }))
}

/// The room a part's name takes, so what the parts hold lines up beside
/// the names.
const PART_NAME_WIDTH: f32 = 112.;

/// The status bar tooltip's width.
const TIP_WIDTH: f32 = 348.;
/// How many worktrees the tooltip lists before it sums the rest.
const TIP_WORKTREES: usize = 7;

/// What Chasm's memory goes to, in the order the tooltip's bar and legend
/// show it: the work Chasm runs, then Chasm itself.
#[derive(Clone, Copy)]
enum Part {
    Agents,
    Terminals,
    App,
    Daemon,
}

impl Part {
    const ALL: [Self; 4] = [Self::Agents, Self::Terminals, Self::App, Self::Daemon];

    fn label(self) -> &'static str {
        match self {
            Self::Agents => "Agents",
            Self::Terminals => "Terminals",
            Self::App => "Desktop app",
            Self::Daemon => "Background service",
        }
    }

    /// Work takes the accent and a darker step of it, and Chasm itself two
    /// neutrals, so the status colours keep their meanings and
    /// neighbouring parts stay apart for a colour-blind reader.
    fn color(self) -> Rgba {
        match self {
            Self::Agents => style::accent(),
            Self::Terminals => darker_step(style::accent()),
            Self::App => style::mix(style::text2(), 0.7, style::muted()),
            Self::Daemon => style::faint(),
        }
    }

    fn bytes(self, m: &super::Memory) -> Option<u64> {
        match self {
            Self::Agents => Some(m.agents),
            Self::Terminals => Some(m.terminals),
            Self::App => m.app,
            Self::Daemon => m.daemon,
        }
    }
}

/// How a bar draws a part, and a legend its mark.
#[derive(Clone, Copy)]
enum Fill {
    Solid(Rgba),
    /// Counted in the whole but holding nothing: the track, outlined.
    Empty,
}

impl From<Rgba> for Fill {
    fn from(color: Rgba) -> Self {
        Self::Solid(color)
    }
}

impl Fill {
    fn paint(self, d: Div) -> Div {
        match self {
            Self::Solid(color) => d.bg(color),
            Self::Empty => d.bg(style::wash()).border_1().border_color(style::edge()),
        }
    }
}

/// A bar of `parts` side by side, each as wide as its share of their sum
/// but never too thin to see, with the surface showing between them. A
/// part at zero draws nothing.
fn bar(parts: &[(u64, Fill)], height: f32) -> Div {
    let sum = parts.iter().map(|p| p.0).sum::<u64>().max(1) as f32;
    let shown: Vec<_> = parts.iter().enumerate().filter(|(_, p)| p.0 > 0).collect();
    let (first, last) = (shown.first().map(|p| p.0), shown.last().map(|p| p.0));
    let end = style::r(height / 2.);
    div()
        .flex()
        .gap(style::r(2.))
        .h(style::r(height))
        .children(shown.into_iter().map(|(i, (n, fill))| {
            fill.paint(
                div()
                    .debug_selector(move || format!("bar-part-{i}"))
                    .h_full()
                    .min_w(style::r(2.))
                    .w(gpui::relative(*n as f32 / sum))
                    .rounded(style::radius::R1)
                    .when(Some(i) == first, |d| d.rounded_l(end))
                    .when(Some(i) == last, |d| d.rounded_r(end)),
            )
        }))
}

/// The mark that names a bar's part in its legend.
fn swatch(fill: impl Into<Fill>) -> Div {
    fill.into().paint(
        div()
            .flex_none()
            .size(style::r(8.))
            .rounded(style::radius::R3),
    )
}

/// A size in mono, its unit quieter than its number.
fn size(text: &str, ty: style::ty::Type, color: Rgba, cx: &App) -> Div {
    let (n, unit) = text.rsplit_once(' ').unwrap_or((text, ""));
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::r(3.))
        .ty(ty)
        .text_color(color)
        .child(SharedString::from(n.to_owned()))
        .when(!unit.is_empty(), |d| {
            d.child(
                div()
                    .ty_beside(style::ty::MICRO.mono(), ty, cx)
                    .font_weight(FontWeight::NORMAL)
                    .text_color(style::faint())
                    .child(SharedString::from(unit.to_owned())),
            )
        })
}

/// A share of the machine's memory: "<1%", "12%".
fn share(part: u64, whole: u64) -> String {
    let pct = part as f64 * 100. / whole as f64;
    if pct < 1. {
        "<1%".to_owned()
    } else {
        format!("{}%", pct.round())
    }
}

fn counted(multi: bool) -> &'static str {
    if multi {
        "Agents and terminals count every profile and the commands they run."
    } else {
        "Agents and terminals include the commands they run."
    }
}

/// The status bar's memory tooltip: what Chasm and its work use and what
/// that goes to, the worktrees the work is in, and how full the machine
/// is. Under memory pressure the machine comes first.
pub struct StatusTip {
    pub machine: SharedString,
    pub snapshot: Rc<JobsSnapshot>,
    pub model: Rc<SidebarModel>,
    pub memory: super::Memory,
    pub shortcut: Option<String>,
    pub opened: std::time::Instant,
}

impl StatusTip {
    /// The total, the bar of its parts and their legend.
    fn usage(&self, cx: &App) -> Div {
        let m = &self.memory;
        let parts: Vec<_> = (Part::ALL.into_iter())
            .filter(|p| !(m.server && matches!(p, Part::App)))
            .map(|p| (p, p.bytes(m)))
            .collect();
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(style::strong())
                            .child("Memory"),
                    )
                    .child(
                        size(
                            &super::memory_text(m.total()),
                            style::ty::TITLE.mono(),
                            style::strong(),
                            cx,
                        )
                        // The tip's text is LABEL.
                        .ty_beside(style::ty::TITLE.mono(), style::ty::LABEL, cx)
                        .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(
                div().pt(style::r(7.)).pb(style::r(8.)).child(bar(
                    &(parts.iter())
                        .map(|(p, n)| (n.unwrap_or(0), p.color().into()))
                        .collect::<Vec<_>>(),
                    8.,
                )),
            )
            .children(parts.into_iter().map(|(p, n)| {
                row()
                    .min_h(style::r(20.))
                    .gap(style::r(8.))
                    .child(swatch(p.color()))
                    .child(name(p.label(), false).flex_1())
                    .child(size(
                        &super::memory_text(n),
                        style::ty::CAPTION.mono(),
                        style::text(),
                        cx,
                    ))
            }))
            .child(note(counted(self.model.multi())).pt(style::r(5.)))
    }

    /// Agents' and terminals' memory by worktree, largest first, then what
    /// runs in a worktree that Chasm didn't start.
    fn worktrees(&self, cx: &App) -> Option<Div> {
        let mut list = sections(&self.model, &self.snapshot, None);
        let outside = list.pop_if(|t| t.group == Group::Outside);
        if list.is_empty() && outside.is_none() {
            return None;
        }
        let mut rows: Vec<(String, u64)> = list
            .iter()
            .take(TIP_WORKTREES)
            .map(|g| (g.group.label(&self.model), g.bytes))
            .collect();
        if let Some(rest) = list.get(TIP_WORKTREES..).filter(|r| !r.is_empty()) {
            rows.push((
                format!("{} more", rest.len()),
                rest.iter().map(|g| g.bytes).sum(),
            ));
        }
        let most = rows.iter().map(|r| r.1).max().unwrap_or(0).max(1);
        let value = |bytes: u64, color: Rgba| {
            div()
                .flex_none()
                .w(style::r(50.))
                .flex()
                .justify_end()
                .child(size(
                    &super::memory_text(Some(bytes)),
                    style::ty::CAPTION.mono(),
                    color,
                    cx,
                ))
        };
        let mut d = div().flex().flex_col();
        if !rows.is_empty() {
            d = d.child(
                row()
                    .min_h(style::r(20.))
                    .ty(style::ty::CAPTION)
                    .text_color(style::muted())
                    .child(name("Agents and terminals by worktree", false).flex_1())
                    .child(value(self.memory.work(), style::muted())),
            );
        }
        d = d.children(rows.into_iter().map(|(label, bytes)| {
            row()
                .min_h(style::r(20.))
                .gap(style::r(10.))
                .child(name(label, false).flex_1())
                .child(
                    div()
                        .flex_none()
                        .w(style::r(72.))
                        .h(style::r(4.))
                        .rounded(style::radius::R3)
                        .bg(style::wash())
                        .child(
                            div()
                                .h_full()
                                .min_w(style::r(2.))
                                .w(gpui::relative(bytes as f32 / most as f32))
                                .rounded(style::radius::R3)
                                .bg(Part::Agents.color()),
                        ),
                )
                .child(value(bytes, style::text()))
        }));
        if let Some(g) = outside {
            d = d.child(
                row()
                    .min_h(style::r(20.))
                    .text_color(style::muted())
                    .child(name("Outside Chasm", false))
                    .child(note("not counted").flex_1())
                    .child(value(g.bytes, style::muted())),
            );
        }
        Some(d)
    }

    /// How full the machine is, Chasm's share of it marked, and how short
    /// of memory macOS says it is. A shortage takes the heading, and names
    /// what stopping idle agents would free.
    fn machine(&self, cx: &App) -> Div {
        let s = &self.snapshot;
        let host = Host::of(s);
        let chasm = self.memory.total();
        let heading = match (host.alarm, host.state) {
            (Some(color), Some(state)) => row()
                .gap(style::r(6.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(icon(Icon::Warn, style::icon::I12).text_color(color))
                .child(name(format!("Memory pressure {state}"), false)),
            _ => row().child(name(self.machine.clone(), false)),
        };
        let mut d = div().flex().flex_col().child(
            div()
                .flex()
                .items_center()
                .child(heading.flex_1().min_h(style::r(20.)))
                .children(host.in_use().map(|(n, of)| {
                    let quiet = |text: &'static str| {
                        div()
                            .ty_beside(style::ty::MICRO.mono(), style::ty::CAPTION.mono(), cx)
                            .text_color(style::faint())
                            .child(text)
                    };
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(style::r(4.))
                        .ty(style::ty::CAPTION.mono())
                        .text_color(style::muted())
                        .child(div().text_color(style::text()).child(n))
                        .child(quiet("of"))
                        .child(of)
                        .child(quiet("GB").ml(style::r(-1.)))
                })),
        );
        if let Some(used) = host.used {
            let used = used.min(host.capacity);
            let mine = chasm.unwrap_or(0).min(used);
            d = d.child(div().pt(style::r(5.)).pb(style::r(6.)).child(bar(
                &[
                    (mine, style::strong().into()),
                    (used - mine, host.alarm.unwrap_or(style::muted()).into()),
                    (host.capacity - used, style::wash().into()),
                ],
                4.,
            )));
        }
        let mine = chasm.filter(|_| host.used.is_some()).map(|n| {
            div()
                .flex()
                .items_center()
                .gap(style::r(6.))
                .child(swatch(style::strong()))
                .child(format!("Chasm uses {}", share(n, host.capacity)))
        });
        let aside = if host.alarm.is_some() {
            let (idle, mem) = super::idle_agents(self.model.agents(), s);
            (!idle.is_empty()).then(|| idle_text(idle.len(), mem))
        } else {
            host.state.map(|state| format!("Memory pressure {state}"))
        };
        if mine.is_some() || aside.is_some() {
            d = d.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(style::space::S8)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .children(mine)
                    .children(aside.map(|t| name(t, false))),
            );
        }
        d
    }
}

impl Render for StatusTip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut blocks = vec![self.usage(cx)];
        blocks.extend(self.worktrees(cx));
        if super::under_pressure(&self.snapshot) {
            blocks.insert(0, self.machine(cx));
        } else {
            blocks.push(self.machine(cx));
        }
        shell(TIP_WIDTH)
            .opacity(chasm_ui::fade::fade_in(self.opened, window))
            .floats()
            .children(blocks.into_iter().enumerate().map(|(i, block)| {
                div()
                    .px(style::space::S12)
                    .pt(style::space::S9)
                    .pb(style::space::S10)
                    .when(i > 0, |d| d.border_t_1().border_color(style::border()))
                    .child(block)
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::space::S8)
                    .px(style::space::S12)
                    .py(style::space::S6)
                    .rounded_b(style::radius::R7)
                    .border_t_1()
                    .border_color(style::border())
                    .bg(style::panel_low())
                    .child(note("Click to open Processes").flex_1())
                    .children(self.shortcut.as_deref().map(chasm_ui::tip::key_caps)),
            )
    }
}

fn idle_text(n: usize, mem: u64) -> String {
    let noun = if n == 1 { "agent" } else { "agents" };
    format!("{n} idle {noun} using {}", super::memory_text(Some(mem)))
}

pub fn columns() -> Div {
    let title = |label: &'static str| {
        div()
            .child(label)
            .ty(style::ty::MICRO)
            .text_color(style::muted())
    };
    row()
        .border_t_1()
        .border_color(style::edge())
        .pt(style::r(6.))
        .child(title("WORKTREE").flex_1())
        .child(title("CPU").w(style::r(40.)).flex().justify_end())
        .child(title("MEMORY").w(style::r(54.)).flex().justify_end())
}

pub fn processes_head(on_close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Div {
    div()
        .flex()
        .items_center()
        .gap(style::r(8.))
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .child(
            div()
                .ty(style::ty::LABEL)
                .text_color(style::text())
                .font_weight(FontWeight::SEMIBOLD)
                .child("Processes"),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child("updated every 2 s while open")
                .beside(style::ty::CAPTION, style::ty::LABEL),
        )
        .child(
            div()
                .id("memory-info")
                .child(icon(Icon::Info, style::icon::I13).text_color(style::muted()))
                .tooltip_beside(|_, cx| {
                    crate::tooltip::text(
                        "Memory sums tracked processes. Shared memory can overlap. \
                     Detached processes may appear outside Chasm.",
                        cx,
                    )
                }),
        )
        .child(
            div()
                .id("processes-close")
                .flex_none()
                .size(style::r(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(style::radius::R4)
                .text_color(style::muted())
                .cursor_pointer()
                .tinted_to(style::text())
                .tooltip_beside(|_, cx| crate::tooltip::keyed("Close", Some("esc"), cx))
                .on_click(on_close)
                .child(icon(Icon::X, style::icon::I11).text_color(style::muted())),
        )
}

pub fn idle_line(
    n: usize,
    mem: u64,
    can_act: bool,
    multi: bool,
    on_stop: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let noun = if n == 1 { "agent" } else { "agents" };
    let mut label = idle_text(n, mem);
    if multi {
        label.push_str(" in this profile");
    }
    row().child(name(label, false).flex_1()).child(
        crate::chat::ui::button(
            "stop-idle-agents",
            format!("Stop {n} idle {noun}"),
            crate::chat::ui::Tone::Secondary,
            can_act,
        )
        .when(can_act, |b| b.on_click(on_stop)),
    )
}

/// What an agent's row says in place of numbers when no job of the
/// worktree's sample is its own: a run that is starting has no process to
/// measure yet, and a live one may have started since the sample.
fn unsampled_status(a: &AgentRow, folder: bool) -> &'static str {
    match a.status {
        SessionStatus::Ended { starting: true, .. } => "starting",
        _ if sidebar::has_process(a) => "not measured",
        _ if folder => "new",
        _ => "not running",
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    /// A small graph in a window filling a 6K display makes the renderer hold
    /// no texture of the window's size, which would take 80 MB or more.
    #[test]
    fn a_graph_takes_no_memory_for_the_whole_window() {
        use gpui::{
            Bounds, ContentMask, DevicePixels, PaintedPath, PathBuilder, Quad, Scene, point, px,
            rgb, size,
        };
        use objc2_metal::{MTLCreateSystemDefaultDevice, MTLDevice as _};

        const MB: u64 = 1024 * 1024;
        let window = size(DevicePixels(6016), DevicePixels(3322));
        let mask = ContentMask {
            bounds: Bounds::new(point(px(0.), px(0.)), window.map(|side| px(side.0 as f32))),
        };
        let scene = |graph: bool| {
            let mut scene = Scene::default();
            scene.insert_primitive(Quad {
                bounds: mask.bounds.scale(1.),
                content_mask: mask.scale(1.),
                background: rgb(0x223344).into(),
                ..Default::default()
            });
            if graph {
                let mut line = PathBuilder::stroke(px(2.4));
                line.move_to(point(px(400.), px(3300.)));
                for i in 1..40 {
                    line.line_to(point(
                        px(400. + i as f32 * 2.),
                        px(3300. - (i * 7 % 23) as f32),
                    ));
                }
                scene.insert_primitive(PaintedPath::new(
                    line.build().unwrap(),
                    1.,
                    mask,
                    rgb(0x44aaff).into(),
                ));
            }
            scene.finish();
            scene
        };

        let mut renderer = gpui_platform::current_headless_renderer().unwrap().unwrap();
        let device = MTLCreateSystemDefaultDevice().unwrap();
        let mut held = |scene: Scene| {
            // Reading the picture back waits for the GPU, which holds what a
            // frame uses until it has drawn it.
            for _ in 0..5 {
                renderer.render_scene_to_image(&scene, window).unwrap();
            }
            device.currentAllocatedSize() as u64
        };
        let without = held(scene(false));
        let with = held(scene(true));
        assert!(
            with < without + 20 * MB,
            "{} MB with a graph, {} MB without",
            with / MB,
            without / MB
        );
    }
}
