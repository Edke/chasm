//! The Automations section, over the projects in either sidebar: one row
//! per automation, with how its latest runs went. And the words for that,
//! which an automation's page shares ([`crate::shell`]).

use chasm_protocol::{
    AutomationOutcome, AutomationPause, AutomationPlace, AutomationRow, AutomationRunRow, DiffStat,
    ProjectKind, ReportKind,
};

use super::attention::RunAttention;
use super::automation_acts::{Act, blocked};
use super::headings::{fold_chevron, heading_frame, heading_name, needs_text, wait_pill};
use super::lines::{bare_button, l1, line_frame, line_stack, time_label};
use super::model::{SidebarModel, WorktreeGroup};
use super::runs::failure_seen;
pub(crate) use super::runs::{Look, unmerged};
use super::*;
use crate::times::day;
pub(crate) use crate::times::{day_after, time_of_day, when, when_title};
use crate::workspace::{AutomationKey, RunKey};

/// How a run ended in a line, as the row and its page say it; `None` while
/// it goes on.
pub(crate) fn result(run: &AutomationRunRow) -> Option<String> {
    if let Some((how, why)) = failure(run) {
        return Some(format!("{how}: {why}"));
    }
    Some(match run.outcome.as_ref()? {
        AutomationOutcome::Reported { text, .. } => text.clone(),
        AutomationOutcome::Failed { message, .. } => message.clone(),
        AutomationOutcome::Stopped {} => "Stopped by you".into(),
    })
}

/// How a run failed, if it did, and why.
fn failure(run: &AutomationRunRow) -> Option<(&'static str, String)> {
    match run.outcome.as_ref()? {
        AutomationOutcome::Reported {
            kind: ReportKind::Unable,
            text,
        } => Some(("Couldn't check", text.clone())),
        AutomationOutcome::Failed { message, .. } if run.session.is_none() => {
            Some(("Couldn't start", message.clone()))
        }
        AutomationOutcome::Failed { message, .. } => Some(("Failed", why(message))),
        _ => None,
    }
}

/// `text` of `run`, which says the day unless that is today.
pub(crate) fn dated(run: &AutomationRunRow, text: String, now_ms: i64) -> String {
    match day(run.due_ms.unwrap_or(run.begun_ms), now_ms) {
        (today, true) if today == "Today" => text,
        (day, _) => format!("{day}: {text}"),
    }
}

/// Why a run failed, as the chat says it.
fn why(message: &str) -> String {
    chasm_model::error_label(message)
        .unwrap_or_else(|| message.strip_prefix("it ").unwrap_or(message).to_owned())
}

/// How `row`'s latest run failed: how often in a row for the same reason,
/// if more than once.
fn failed(row: &AutomationRow, latest: &AutomationRunRow) -> Option<String> {
    match (row.failing.as_ref().map(|f| f.times), failure(latest)) {
        (Some(times @ 2..), Some((how, why))) => Some(format!("{how} {times} times: {why}")),
        _ => result(latest),
    }
}

/// What the agent of a run that goes on waits for by itself, not for the
/// user: its usage limit, or what will wake it.
pub(crate) fn waits_for(agent: &AgentRow, now_ms: i64) -> Option<String> {
    if let Some(limit) = agent.waited_limit() {
        return Some(limit.label(now_ms));
    }
    if agent.works_on_prompt() || agent.asks_the_user() {
        return None;
    }
    let armed = (agent.armed.as_ref()).map(|armed| super::armed::words(armed, now_ms));
    armed.or_else(|| Some(format!("Running {}", agent.background.as_ref()?)))
}

/// The runs of an automation that its row has.
pub(crate) fn runs(row: &AutomationRow) -> impl Iterator<Item = &AutomationRunRow> {
    let failed = row.failing.as_ref().and_then(|f| f.run.as_ref());
    (row.latest.iter().chain(&row.waiting))
        .chain(&row.finding)
        .chain(failed)
}

/// When `row` runs, in words. On `server`, a machine other than this one,
/// they say whose time it is unless it's the same here.
pub(crate) fn schedule(row: &AutomationRow, server: Option<&str>) -> String {
    let words = row.repeat.words();
    match server.filter(|_| !row.runs_in_local_time(now_ms())) {
        Some(name) => format!("{words}, {name}'s local time"),
        None => words,
    }
}

/// The folder an automation waits for, by its project's name.
pub(crate) fn folder_gone(row: &AutomationRow, model: &SidebarModel) -> Option<String> {
    matches!(row.paused, Some(AutomationPause::FolderGone { .. })).then(|| {
        let name = project_name(row, model).unwrap_or("Its project");
        format!("{name}'s folder is gone")
    })
}

/// The name and kind of the project `row` works in.
fn project<'a>(row: &AutomationRow, model: &'a SidebarModel) -> Option<(&'a str, &'a ProjectKind)> {
    (model.projects.iter())
        .find(|p| p.id == row.project)
        .map(|p| (p.name.as_str(), &p.kind))
}

pub(crate) fn project_name<'a>(row: &AutomationRow, model: &'a SidebarModel) -> Option<&'a str> {
    Some(project(row, model)?.0)
}

/// Where in its project a run works; in a folder without Git there is only
/// one place.
pub(crate) fn place_words(row: &AutomationRow, model: &SidebarModel) -> Option<&'static str> {
    let git = project(row, model).is_some_and(|(_, kind)| *kind == ProjectKind::Git);
    match row.place {
        AutomationPlace::Worktree => Some("in a new worktree each run"),
        AutomationPlace::Checkout => git.then_some("in the main checkout"),
    }
}

/// The model, effort and permission mode of its agent.
pub(crate) fn agent_words(row: &AutomationRow) -> Vec<String> {
    let effort = (row.effort.as_deref()).map(|e| crate::pickers::effort::text(Some(e)).label);
    let mode = crate::pickers::mode::mode_label(row.mode).to_owned();
    let model = (row.model.as_deref())
        .map_or_else(|| "Default model".to_owned(), chasm_model::model_short_name);
    [model].into_iter().chain(effort).chain([mode]).collect()
}

/// The worktree at `path`, wherever it is listed.
pub(crate) fn tree<'a>(
    model: &'a SidebarModel,
    path: &str,
) -> Option<(WorktreeRef, &'a WorktreeGroup)> {
    model.projects.iter().find_map(|p| {
        let group = p.worktrees.iter().find(|w| w.path == path)?;
        let worktree = WorktreeRef {
            project: p.id.clone(),
            path: path.to_owned(),
        };
        Some((worktree, group))
    })
}

/// Whether the worktree of `run` is gone: one the user restored is there
/// though chasmd hasn't had a reply to bring it back for.
pub(crate) fn tree_gone(run: &AutomationRunRow, model: &SidebarModel) -> bool {
    run.gone && (run.worktree.as_deref()).is_none_or(|path| tree(model, path).is_none())
}

/// The lines `run` changed, while its worktree tells them.
pub(crate) fn changed(run: &AutomationRunRow, model: &SidebarModel) -> Option<DiffStat> {
    let path = run.worktree.as_deref()?;
    let (_, group) = tree(model, path)?;
    (group.diff.or(group.uncommitted)).filter(|lines| *lines != DiffStat::default())
}

/// The chat of `row`'s latest run, if that run goes on and waits for the
/// user.
pub(crate) fn held<'a>(row: &AutomationRow, model: &'a SidebarModel) -> Option<&'a AgentRow> {
    let latest = row.latest.as_ref().filter(|r| r.outcome.is_none())?;
    model.agent(latest.session?).filter(|a| a.asks_the_user())
}

/// Why nothing can be done with a machine's automations now.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Offline {
    /// "build isn't connected".
    pub why: String,
    /// It is a server, whose automations go on meanwhile unseen.
    pub server: bool,
    /// Until when its automations were as they show, if that is known.
    pub known_ms: Option<i64>,
}

impl Offline {
    /// This machine's chasmd isn't connected.
    pub(crate) fn here() -> Self {
        Self {
            why: "chasmd isn't connected".into(),
            server: false,
            known_ms: None,
        }
    }

    /// "Last known today 9:00".
    pub(crate) fn last_known(&self, now_ms: i64) -> Option<String> {
        Some(format!("Last known {}", when(self.known_ms?, now_ms)))
    }
}

/// What comes next of an automation: `lead` and `tail` around the words
/// that count.
pub(crate) struct Next {
    pub lead: &'static str,
    pub what: String,
    pub tail: String,
    /// It takes the user for it to go on.
    pub waits: bool,
}

impl Next {
    pub(crate) fn of(
        row: &AutomationRow,
        model: &SidebarModel,
        offline: Option<&Offline>,
        now_ms: i64,
    ) -> Self {
        let away = offline.is_some_and(|o| o.server);
        let next = |what: &str, tail: String, waits| Self {
            lead: "",
            what: what.to_owned(),
            tail,
            waits,
        };
        if let Some(gone) = folder_gone(row, model) {
            return next("Paused", gone, true);
        }
        // Whatever kept it from running may be over there.
        if let Some(at) = (row.next_ms).filter(|at| away && row.paused.is_none() && *at <= now_ms) {
            let due = format!("Was due {}", when(at, now_ms));
            return next(&due, "not known whether it ran".into(), false);
        }
        let until = match held(row, model) {
            Some(_) => Some("this one ends"),
            None => match unmerged(row).count() {
                0 => None,
                1 => Some("merged or removed"),
                _ => Some("all are merged or removed"),
            },
        };
        let paused = row.paused.is_some();
        // The user can't do anything there now.
        if let Some(until) = until.filter(|_| away && !paused) {
            return next(&format!("No new run until {until}"), String::new(), false);
        }
        if let Some(until) = until.filter(|_| !away) {
            let then = match paused {
                true => "paused".to_owned(),
                false => format!("no new run until {until}"),
            };
            return next("Waiting for you", then, true);
        }
        let going = row.latest.as_ref().filter(|r| r.outcome.is_none());
        if row.paused.is_none() && going.is_some_and(|r| r.overrun_ms.is_some()) {
            let then = "no new run until it ends".into();
            return next("Still running", then, false);
        }
        match row.next_ms {
            _ if row.paused.is_some() => next("Paused", "no next run".into(), false),
            None => next("No next run", String::new(), false),
            Some(at) => Self {
                lead: "Next",
                what: when(at, now_ms),
                tail: crate::chat::wakeups::until(at, now_ms),
                waits: false,
            },
        }
    }

    pub(crate) fn text(&self) -> String {
        match (self.lead, self.tail.is_empty()) {
            ("", true) => self.what.clone(),
            ("", _) => format!("{}: {}", self.what, self.tail),
            _ => format!("Next run {}", self.what),
        }
    }
}

/// What a row of the section says.
struct Row {
    id: AutomationKey,
    name: SharedString,
    glyph: (Icon, Rgba),
    time: (String, Rgba),
    /// Its second line.
    note: Option<(String, Rgba)>,
    /// Something in it the user hasn't seen.
    marked: bool,
    dim: bool,
    /// The machine it runs on, unless that is this one.
    machine: Option<SharedString>,
    /// The run it tells of left changes to merge or remove: the lines, if
    /// known.
    to_merge: Option<Option<DiffStat>>,
    /// How many of its runs did.
    unmerged: usize,
    /// Its editor holds unsaved changes, or the run's chat an unsent reply.
    draft: Option<&'static str>,
    /// The run a click opens, which all of the row tells of: one that asks,
    /// else one whose agent works on a reply or answered it, else a latest one
    /// with news the user didn't open, else one whose changes wait, else the
    /// newest that has such news, else the latest. Only a latest run that
    /// goes on or failed keeps its icon over older news.
    opens: Option<RunKey>,
    /// The run that is still going at its next due time.
    stops: Option<RunKey>,
    tip: SharedString,
    /// Why it can't be run now.
    held_back: Option<SharedString>,
    /// When its time next reads differently.
    changes_ms: i64,
}

impl Row {
    fn of(
        row: &AutomationRow,
        model: &SidebarModel,
        offline: Option<&Offline>,
        server: Option<&str>,
        shown: &[SessionId],
        now_ms: i64,
    ) -> Option<Self> {
        let id = AutomationKey::of(&row.id)?;
        let latest = row.latest.as_ref();
        // What it failed for is over, which says nothing any more.
        let back = row.folder_back();
        let look = latest.map(|run| match back {
            true => Look::Stopped,
            false => Look::of(run),
        });
        let asks = model.asking_run(id);
        let gone = folder_gone(row, model);
        // One that is done with waits for a run that goes on, and hides no
        // reason for a pause.
        let reply = (model.replying_run(row).filter(|_| asks.is_none()))
            .filter(|r| r.works() || (look != Some(Look::Going) && gone.is_none()));
        let waiting = unmerged(row).next();
        let fail_seen = failure_seen(row);
        let is_unseen = |r: &AutomationRunRow| match Look::of(r) {
            Look::Failed => !fail_seen,
            _ => !r.seen,
        };
        // One before the latest is told of as news is, seen or not.
        let news = (latest.filter(|r| !back && is_unseen(r) && Look::of(r).is_news()))
            .or(waiting.filter(|r| Some(*r) != latest))
            .or(row.finding.as_ref().filter(|_| waiting.is_none()))
            // The failure before a run that goes on, or was stopped.
            .or((row.failing.as_ref().and_then(|f| f.run.as_ref()))
                .filter(|_| !fail_seen && waiting.is_none()));
        let opens = (asks.or(reply).and_then(|a| a.run_of).map(|(_, run)| run))
            .or_else(|| RunKey::of(&news.or(latest)?.id));
        // Changes wait whichever run the row tells of.
        let to_merge = waiting.map(|run| changed(run, model));
        let waiting = waiting.filter(|run| RunKey::of(&run.id) == opens);
        let told = match look {
            Some(Look::Going) => latest,
            _ => news.or(latest),
        };
        let since = told.map_or(now_ms, |r| r.begun_ms);
        let elapsed = |ms: i64| (now_ms - ms).max(0);
        let age = match (told, row.next_ms) {
            // Of a run that is over, that no other follows says more.
            _ if row.paused.is_some() => "Paused".to_owned(),
            (Some(run), _) => ago(run.begun_ms, now_ms),
            (None, Some(next)) => crate::chat::wakeups::until(next, now_ms),
            (None, None) => String::new(),
        };
        let agent = (latest.filter(|r| r.outcome.is_none()))
            .and_then(|r| model.agent(r.session?))
            .filter(|_| asks.is_none());
        let waits = agent.and_then(|a| waits_for(a, now_ms));
        let limited = agent.is_some_and(|a| a.waited_limit().is_some());
        let away = offline.filter(|o| o.server);
        let overrun = (latest
            .filter(|_| look == Some(Look::Going) && asks.is_none() && reply.is_none()))
        .filter(|_| away.is_none())
        .filter(|r| r.overrun_ms.is_some());
        // News of another day than today says which.
        let said = |run: &AutomationRunRow| dated(run, result(run).unwrap_or_default(), now_ms);
        let faint = |text: String| (text, style::faint());
        let (mut since, mut dim) = (since, false);
        let (glyph, time, note) = match (asks, &gone, look, news) {
            (Some(asks), ..) => {
                since = asks.effective.as_ref().map_or(since, |e| e.cause_ms);
                (
                    agent_glyph(Some(asks)),
                    (ago(since, now_ms), style::wait()),
                    detail(asks).map(|text| (crate::fmt::capitalised(&text), style::wait())),
                )
            }
            _ if let Some(reply) = reply => {
                let time = clock::slot(reply, now_ms);
                (
                    match look {
                        // Failed until a run works; muted once opened.
                        Some(look @ Look::Failed) if !reply.works() => {
                            let (icon, tone) = look.glyph();
                            (icon, if fail_seen { style::muted() } else { tone })
                        }
                        _ => agent_glyph(Some(reply)),
                    },
                    time.map_or_else(|| faint(String::new()), |slot| (slot.text, slot.color)),
                    // How the run ended stays as it was.
                    detail(reply)
                        .map(|text| (text, style::muted()))
                        .or_else(|| {
                            let run = latest.filter(|r| RunKey::of(&r.id) == opens)?;
                            let color = match Look::of(run) {
                                Look::Failed if fail_seen => style::muted(),
                                look => look.text_color(),
                            };
                            Some((failed(row, run)?, color))
                        }),
                )
            }
            (_, Some(gone), ..) => (
                (Icon::Pause, style::faint()),
                faint(age),
                Some((gone.clone(), style::wait())),
            ),
            (_, _, Some(look @ Look::Going), _) => (
                match limited {
                    true => agent_glyph(agent),
                    false => look.glyph(),
                },
                (clock::run_time(elapsed(since)), style::working_text()),
                // An older finding, which a click opens.
                (news.map(&said))
                    .or_else(|| {
                        overrun?;
                        let since = match day(since, now_ms).0.as_str() {
                            "Today" => time_of_day(since),
                            _ => when(since, now_ms),
                        };
                        Some(format!("Still running since {since}"))
                    })
                    .or_else(|| waits.clone().map(|w| w.replace('\n', " · ")))
                    .map(|text| (text, style::muted())),
            ),
            (_, _, Some(look @ Look::Failed), _) => {
                let (icon, tone) = look.glyph();
                let color = if fail_seen { style::muted() } else { tone };
                (
                    (icon, color),
                    faint(age),
                    match news.filter(|r| Some(*r) != latest) {
                        Some(older) => Some((said(older), style::muted())),
                        None => (latest.and_then(|r| failed(row, r))).map(|text| (text, color)),
                    },
                )
            }
            (.., Some(run)) => {
                let look = Look::of(run);
                let (icon, tone) = look.glyph();
                let (tone, text) = match is_unseen(run) {
                    true => (tone, look.text_color()),
                    false => (style::muted(), style::muted()),
                };
                ((icon, tone), faint(age), Some((said(run), text)))
            }
            (_, _, Some(look), None) if waiting.is_some() => {
                let text = latest.and_then(result).unwrap_or_default();
                let glyph = (look.glyph().0, style::muted());
                (glyph, faint(age), Some((text, style::muted())))
            }
            _ if row.paused.is_some() => {
                dim = true;
                ((Icon::Pause, style::faint()), faint(age), None)
            }
            (_, _, Some(look), None) => {
                // Failed until a run works, also after one that was stopped.
                let look = match row.failing {
                    Some(_) if !back => Look::Failed,
                    _ => look,
                };
                let (glyph, color) = look.glyph();
                // Seen already, so nothing of it stands out.
                let color = match look {
                    Look::Finding => style::muted(),
                    Look::Failed if fail_seen => style::muted(),
                    _ => color,
                };
                ((glyph, color), faint(age), None)
            }
            (_, _, None, None) => ((Icon::Clock, style::faint()), faint(age), None),
        };
        let step = match (look, elapsed(since)) {
            (Some(Look::Going), ms) if ms < 60_000 && asks.is_none() => 1_000,
            _ => 60_000,
        };
        // The lines cut what they say; here it is whole.
        let whole = match (asks.or(reply), news.or(latest.filter(|_| !back))) {
            (Some(chat), _) => (detail(chat).map(|text| crate::fmt::capitalised(&text)))
                .or_else(|| waiting.and_then(result)),
            (None, Some(run)) if Some(run) == latest => failed(row, run).or(waits),
            (None, Some(run)) => Some(said(run)),
            (None, None) => None,
        };
        let paused_too = (row.paused.is_some() && asks.is_some()).then(|| "Paused".to_owned());
        let next = Next::of(row, model, offline, now_ms).text();
        let next = (paused_too.is_none() || gone.is_some()).then_some(next);
        let unseen = away.map(|o| match o.last_known(now_ms) {
            Some(known) => format!("{}\n{known}", o.why),
            None => o.why.clone(),
        });
        let tip = [unseen, whole, Some(schedule(row, server)), next, paused_too];
        let row = Self {
            id,
            name: row.name.clone().into(),
            glyph,
            time,
            note,
            marked: match reply {
                Some(reply) => reply.needs_attention(),
                None => news.is_some_and(is_unseen) || asks.is_some_and(|a| a.unseen),
            },
            dim,
            machine: server.map(|name| name.to_owned().into()),
            to_merge,
            unmerged: unmerged(row).count(),
            draft: (model.unlisted.iter())
                .any(|chat| {
                    chat.draft
                        && !shown.contains(&chat.id)
                        && chat.run_of == opens.map(|run| (id, run))
                })
                .then_some("Has an unsent draft"),
            opens,
            stops: overrun.and_then(|r| RunKey::of(&r.id)),
            tip: tip
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join("\n")
                .into(),
            held_back: (blocked(Act::RunNow, row, model, offline.map(|o| o.why.as_str())))
                .map(Into::into),
            changes_ms: match away {
                Some(_) => (row.next_ms.filter(|at| *at > now_ms).into_iter())
                    .chain(day_after(now_ms))
                    .min()
                    .unwrap_or(now_ms + step),
                None => (reply.and_then(|r| clock::next_change(r, now_ms)))
                    .unwrap_or(now_ms + step - elapsed(since) % step),
            },
        };
        Some(match away {
            Some(_) => row.known_from_before(),
            None => row,
        })
    }

    /// The row while its machine is away, as last known: nothing in it stands
    /// out, as the user can't do anything there, or says that something goes
    /// on.
    fn known_from_before(self) -> Self {
        let glyph = match self.glyph.0 {
            Icon::StatusRunning => Icon::StatusIdle,
            glyph => glyph,
        };
        Self {
            glyph: (glyph, style::faint()),
            time: ("Not connected".into(), style::faint()),
            note: self.note.map(|(text, _)| (text, style::faint())),
            // Only its icon, where the name of the automation needs the room.
            machine: match self.to_merge {
                Some(_) => self.machine.map(|_| SharedString::default()),
                None => self.machine,
            },
            marked: false,
            dim: true,
            stops: None,
            ..self
        }
    }

    fn page(&self) -> Selection {
        Selection::Automation {
            id: self.id,
            run: self.opens,
        }
    }

    fn element(self, selected: bool, on_event: &OnEvent) -> AnyElement {
        let id = SharedString::from(format!("automation-{}", self.id.id().0));
        let on_event = on_event.clone();
        let on_stop = on_event.clone();
        let opens = self.page();
        let target = id.clone();
        let tip = self.tip;
        let key = self.id;
        let group = SharedString::from(format!("{id}-row"));
        let run_id = SharedString::from(format!("{id}-run"));
        let run = bare_button(run_id.clone(), Icon::Play)
            .children(crate::dev_control::maybe_target(|| run_id.to_string()));
        let run = match self.held_back {
            Some(why) => run
                .opacity(0.5)
                .on_click(|_, _, cx| cx.stop_propagation())
                .tooltip_beside(move |_, cx| crate::tooltip::text(why.clone(), cx)),
            None => {
                let on_run = on_event.clone();
                run.on_click(move |_: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    on_run(SidebarEvent::Automation(key, Act::RunNow), window, cx)
                })
                .tooltip_beside(|_, cx| crate::tooltip::text(Act::RunNow.label(), cx))
            }
        };
        let on_menu = on_event.clone();
        let lines = self.to_merge.flatten();
        let note = (self.note).or_else(|| Some((lines.map(|_| String::new())?, style::muted())));
        let (merge_color, tone) = match self.dim {
            true => (style::faint(), Tone::STALE),
            false => (style::wait(), Tone::LIVE),
        };
        let draft = self.draft.map(|tip| {
            super::lines::marker(
                SharedString::from(format!("{target}-draft")),
                icon(Icon::Pencil, style::icon::I11).text_color(style::wait()),
                move || tip.into(),
            )
        });
        line_frame(id, selected)
            .relative()
            .children(crate::dev_control::maybe_target(|| target.to_string()))
            .mx_0()
            .group(group.clone())
            .child(Hover::probe(group.clone()))
            .on_mouse_down(
                MouseButton::Right,
                move |event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let menu = menu::MenuTarget::Automation(key);
                    on_menu(SidebarEvent::OpenMenu(menu, event.position), window, cx)
                },
            )
            .on_click(move |_: &ClickEvent, window, cx| {
                on_event(SidebarEvent::Select(opens), window, cx)
            })
            .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
            .child(
                l1().child(tic(crate::icons::status_icon(
                    self.glyph.0,
                    style::icon::I14,
                    self.glyph.1,
                )))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .ty(style::ty::UI)
                        .text_color(match () {
                            _ if selected || self.marked => style::strong(),
                            _ if self.dim => style::muted(),
                            _ => style::text2(),
                        })
                        .when(self.marked, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child(self.name),
                )
                .children(draft)
                .when(self.to_merge.is_some(), |d| {
                    d.child(
                        div()
                            .flex_none()
                            .ty(style::ty::CAPTION)
                            .text_color(merge_color)
                            .child(match self.unmerged {
                                0 | 1 => SharedString::from("to merge"),
                                n => format!("{n} to merge").into(),
                            }),
                    )
                })
                .children(self.machine.map(|name| {
                    div()
                        .flex_none()
                        .max_w(style::r(96.))
                        .flex()
                        .items_center()
                        .gap(style::space::S4)
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child(icon(Icon::Server, style::icon::I11).text_color(style::faint()))
                        .when(!name.is_empty(), |d| {
                            d.child(div().min_w_0().truncate().child(name))
                        })
                }))
                // Run now takes the time's place while the pointer is on the
                // row.
                .child(
                    time_label(self.time.0, self.time.1, style::ty::UI)
                        .group_hover(group.clone(), |s| s.invisible()),
                )
                .child(Hover::revealed(
                    div().absolute().right_0().top(style::r(1.)).child(run),
                    &group,
                )),
            )
            .children(note.map(|(text, color)| {
                let text = div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .ty(style::ty::CAPTION)
                    .text_color(color)
                    .child(SharedString::from(text));
                div()
                    .pl(style::r(22.))
                    .flex()
                    .items_center()
                    .gap(style::space::S6)
                    .children(lines.map(|lines| {
                        super::stats::numbers(&lines, false, style::ty::CAPTION, tone)
                    }))
                    .child(text)
                    .children(self.stops.map(|run| {
                        crate::chat::ui::small_button(
                            "automation-stop",
                            "Stop",
                            crate::chat::ui::Tone::Secondary,
                            true,
                        )
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            on_stop(SidebarEvent::StopRun(run), window, cx)
                        })
                    }))
            }))
            .into_any_element()
    }
}

/// The page a click on `row`'s line opens.
pub(crate) fn page(row: &AutomationRow, model: &SidebarModel) -> Option<Selection> {
    Row::of(row, model, None, None, &[], now_ms()).map(|row| row.page())
}

/// A machine whose automations the section lists.
pub(crate) struct Machine<'a> {
    pub model: &'a SidebarModel,
    /// What it is called, unless it is this one.
    pub name: Option<SharedString>,
    pub offline: Option<Offline>,
    /// What shows, if this machine's is in view.
    pub selected: Option<Selection>,
    /// The sessions whose chat is drawn in the main area.
    pub shown: &'a [SessionId],
    /// The automations whose editors hold unsaved changes.
    pub unsaved: Vec<AutomationKey>,
    pub on_event: OnEvent,
}

impl Machine<'_> {
    fn rows(&self, now_ms: i64) -> impl Iterator<Item = Row> + '_ {
        (self.model.automations.iter()).filter_map(move |a| {
            let row = Row::of(
                a,
                self.model,
                self.offline.as_ref(),
                self.name.as_deref(),
                self.shown,
                now_ms,
            )?;
            let unsaved = self.unsaved.contains(&row.id);
            Some(Row {
                draft: unsaved.then_some("Has unsaved changes").or(row.draft),
                ..row
            })
        })
    }
}

/// Whether `row`'s page is in view.
fn shows(machines: &[Machine], row: &Row) -> bool {
    machines
        .iter()
        .any(|m| matches!(m.selected, Some(Selection::Automation { id, .. }) if id == row.id))
}

/// The automations of all `machines` in one order, the oldest first.
fn rows<'a>(machines: &'a [Machine<'a>], now_ms: i64) -> Vec<(&'a Machine<'a>, Row)> {
    let mut rows: Vec<_> = (machines.iter())
        .flat_map(|machine| machine.rows(now_ms).map(move |row| (machine, row)))
        .collect();
    rows.sort_by_key(|(_, row)| row.id.id());
    rows
}

/// When a row next reads differently, unless the section is `folded`.
pub(crate) fn next_change(
    model: &SidebarModel,
    offline: Option<&Offline>,
    folded: bool,
    now_ms: i64,
) -> Option<i64> {
    if folded {
        return None;
    }
    (model.automations.iter())
        .filter_map(|a| Some(Row::of(a, model, offline, None, &[], now_ms)?.changes_ms))
        .min()
}

/// The automations' own icon on its tile, `size` wide.
pub(crate) fn tile(size: f32, glyph: gpui::Rems) -> Div {
    div()
        .flex_none()
        .size(style::r(size))
        .flex()
        .items_center()
        .justify_center()
        .rounded(style::radius::R5)
        .bg(style::alpha(style::accent(), 0.14))
        .child(icon(Icon::Automation, glyph).text_color(style::accent()))
}

/// The section as it was, while what came and went eases in and out.
pub(crate) struct Before<'a> {
    pub swap: &'a Swap<'a>,
    pub machines: &'a [Machine<'a>],
    pub folded: bool,
}

/// The section, the same in both sidebars, with the row of the automation
/// in view marked, whichever its run. `on_toggle` folds it.
pub(crate) fn section(
    machines: &[Machine],
    folded: bool,
    before: Option<Before>,
    now_ms: i64,
    on_toggle: &OnEvent,
) -> AnyElement {
    let rows = rows(machines, now_ms);
    let count = rows.len();
    // Of the machine whose row each is, as the count over the agents has them.
    let count_of = |rank| {
        let of = |m: &&Machine| {
            let own = |run: &RunAttention| {
                let id = AutomationKey::of(&run.automation.id);
                (rows.iter()).any(|(its, row)| std::ptr::eq(*its, *m) && Some(row.id) == id)
            };
            let runs = m.model.runs_counted();
            runs.filter(|run| run.rank == rank && own(run)).count()
        };
        machines.iter().map(|m| of(&m)).sum::<usize>()
    };
    let (needs, new) = match folded {
        true => (
            count_of(AttentionRank::NeedsYou),
            count_of(AttentionRank::FinishedUnread),
        ),
        false => (0, 0),
    };
    let on_toggle = on_toggle.clone();
    let head = heading_frame()
        .id("automations")
        .relative()
        .children(crate::dev_control::maybe_target(|| "automations"))
        .debug_selector(|| "automations".into())
        .cursor_pointer()
        .on_click(move |_: &ClickEvent, window, cx| {
            on_toggle(SidebarEvent::ToggleAutomations, window, cx)
        })
        .child(fold_chevron(!folded))
        .child(tile(18., style::icon::I12))
        .child(heading_name(
            "Automations",
            style::text2(),
            FontWeight::SEMIBOLD,
        ))
        .child(time_label(count.to_string(), style::faint(), style::ty::UI))
        .when(folded, |head| {
            head.child(div().flex_1())
                .when(needs > 0, |head| {
                    head.child(wait_pill("automations-need".into(), needs_text(needs)).ml_0())
                })
                .when(new > 0, |head| head.child(new_pill(new)))
        });
    let head = div().w_full().flex().flex_col().child(head);
    let id = |(_, row): &(&Machine, Row)| LineId::Automation(row.id);
    let is: Vec<_> = rows.iter().map(id).collect();
    let draw = |(machine, row): (&Machine, Row)| {
        let selected = shows(machines, &row);
        row.element(selected, &machine.on_event)
    };
    let body = |lines: Vec<AnyElement>| {
        let edge = Edge {
            first: true,
            last: true,
        };
        body_part(edge, 4.).child(line_stack().children(lines))
    };
    let shown = || rows.into_iter().map(draw).collect::<Vec<_>>();
    let body = match before {
        // Folded or opened just now.
        Some(before) if before.swap.eases && before.folded != folded => Some(match folded {
            true => {
                let rows = self::rows(before.machines, now_ms);
                ease::goes(body(rows.into_iter().map(draw).collect()), before.swap.done)
            }
            false => ease::comes(body(shown()), before.swap.done),
        }),
        _ if folded => None,
        Some(before) if !before.folded => {
            let was = self::rows(before.machines, now_ms);
            let ids: Vec<_> = was.iter().map(id).collect();
            let was: Vec<_> = (was.into_iter())
                .map(|row| std::cell::Cell::new(Some(row)))
                .collect();
            let leaves = |at: usize| {
                was[at]
                    .take()
                    .map_or_else(|| div().into_any_element(), draw)
            };
            Some(body(before.swap.show(&ids, &is, shown(), leaves)).into_any_element())
        }
        _ => Some(body(shown()).into_any_element()),
    };
    head.children(body).into_any_element()
}

/// How many automations have news, beside a [`wait_pill`].
fn new_pill(n: usize) -> Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .h(style::r(20.))
        .px(style::r(8.))
        .rounded(style::radius::R10)
        .bg(style::alpha(style::accent(), 0.14))
        .ty(style::ty::CAPTION)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(style::accent())
        .child(SharedString::from(format!("{n} new")))
}

#[cfg(test)]
mod tests {
    use chasm_model::{AgentMode, Harness};
    use chasm_protocol::{
        AutomationId, AutomationRunId, ProjectId, Repeat, Row as IndexRow, SessionStatus,
    };
    use chrono::{Local, TimeZone as _};

    use super::*;
    use crate::fixtures::{id, project, session};

    const DAY: i64 = 86_400_000;
    /// Noon, so that an hour before it is the same day anywhere.
    fn now() -> i64 {
        let noon = Local.with_ymd_and_hms(2026, 11, 25, 12, 0, 0).unwrap();
        noon.timestamp_millis()
    }

    fn run(n: u128, begun_ms: i64, outcome: Option<AutomationOutcome>) -> AutomationRunRow {
        AutomationRunRow {
            id: AutomationRunId(ulid::Ulid(n).to_string()),
            n: n as u32,
            due_ms: Some(begun_ms),
            begun_ms,
            late: None,
            session: Some(id(1)),
            skipped: 0,
            overrun_ms: None,
            worktree: None,
            branch: None,
            left: None,
            waits: false,
            chat_deleted: false,
            merged: false,
            gone: false,
            removed: false,
            back: false,
            ended_ms: outcome.is_some().then_some(begun_ms + 60_000),
            outcome,
            seen: false,
        }
    }

    fn reported(kind: ReportKind, text: &str) -> Option<AutomationOutcome> {
        Some(AutomationOutcome::Reported {
            kind,
            text: text.into(),
        })
    }

    fn automation(latest: Option<AutomationRunRow>) -> AutomationRow {
        AutomationRow {
            id: AutomationId(ulid::Ulid(1).to_string()),
            name: "Daily check".into(),
            project: ProjectId("p".into()),
            profile: None,
            place: Default::default(),
            repeat: Repeat::Every {
                every_ms: 3_600_000,
            },
            harness: Harness::Claude,
            mode: AgentMode::Auto,
            model: None,
            effort: None,
            created_ms: 0,
            rev: chasm_model::ActionId(ulid::Ulid(1)),
            next_ms: Some(now() + DAY),
            utc_offset_s: None,
            paused: None,
            failing: None,
            latest,
            waiting: Vec::new(),
            finding: None,
            runs_rev: 0,
            notices: Vec::new(),
        }
    }

    fn row(a: &AutomationRow, model: &SidebarModel) -> Row {
        Row::of(a, model, None, None, &[], now()).unwrap()
    }

    fn note(row: &Row) -> Option<&str> {
        row.note.as_ref().map(|(text, _)| text.as_str())
    }

    #[test]
    fn changes_wait_for_the_user_whatever_the_run_reported() {
        let mut left = run(1, now(), reported(ReportKind::Quiet, "Fixed one"));
        left.left = Some(chasm_protocol::AutomationLeft::Changes {
            files: 1,
            commits: 0,
        });
        left.waits = true;
        let model = SidebarModel::default();
        let state = |run: &AutomationRunRow| {
            let a = automation(Some(run.clone()));
            let row = row(&a, &model);
            let waits = Next::of(&a, &model, None, now()).waits;
            let needs = crate::sidebar::attention::of_automation(&a)
                .any(|e| e.rank == AttentionRank::NeedsYou);
            let flags = (row.marked, needs, row.to_merge.is_some(), waits);
            (note(&row).map(str::to_owned), flags)
        };
        let fixed = Some("Fixed one".to_owned());
        assert_eq!(state(&left), (fixed.clone(), (true, true, true, true)));
        left.seen = true;
        assert_eq!(state(&left), (fixed, (false, true, true, true)));
        left.waits = false;
        left.merged = true;
        assert_eq!(state(&left), (None, (false, false, false, false)));
    }

    fn chat(n: u8, a: &AutomationRow, run: &AutomationRunRow, status: SessionStatus) -> IndexRow {
        let mut chat = session(n, "/p", Some("p"), status);
        if let IndexRow::Session(s) = &mut chat {
            s.role = chasm_protocol::SessionRole::AutomationRun {};
            s.run_of = Some(chasm_protocol::AutomationRunRef {
                automation: a.id.clone(),
                run: run.id.clone(),
            });
        }
        chat
    }

    fn finished_unread() -> chasm_protocol::EffectiveAttention {
        chasm_protocol::EffectiveAttention {
            rank: AttentionRank::FinishedUnread,
            reason: chasm_protocol::AttentionReason::TurnCompleted {},
            cause_id: "c".into(),
            cause_ms: now(),
        }
    }

    /// A finished reply hides neither that a later run goes on or failed, nor
    /// why the automation is paused.
    #[test]
    fn a_finished_reply_hides_nothing_newer() {
        let failed = AutomationOutcome::Failed {
            code: "ended".into(),
            message: "it ended without a result".into(),
        };
        let mut older = run(5, now() - DAY, reported(ReportKind::Quiet, "Fine"));
        older.seen = true;
        let mut late = run(9, now() - 5_000, None);
        late.overrun_ms = Some(now());
        let with = |a: &AutomationRow| {
            let mut done = chat(1, a, &older, SessionStatus::Idle {});
            if let IndexRow::Session(s) = &mut done {
                s.effective_attention = Some(finished_unread());
            }
            let auto = IndexRow::Automation(Box::new(a.clone()));
            row(
                a,
                &SidebarModel::build(&[project("p", "One", "/p"), auto, done]),
            )
        };
        let going = with(&automation(Some(late.clone())));
        assert_eq!(going.glyph.0, Icon::StatusRunning);
        assert_eq!(going.stops, RunKey::of(&late.id));
        assert_eq!(going.opens, RunKey::of(&late.id));

        let mut seen = run(9, now(), Some(failed));
        seen.seen = true;
        let failed = with(&automation(Some(seen)));
        assert_eq!(failed.glyph.0, Icon::StatusFailed);
        assert_eq!((failed.opens, failed.marked), (RunKey::of(&older.id), true));

        let mut gone = automation(Some(older.clone()));
        gone.paused = Some(AutomationPause::FolderGone { path: "/p".into() });
        assert_eq!(note(&with(&gone)), Some("One's folder is gone"));

        // Once it is back, only that it is paused is left to say.
        let failed = AutomationOutcome::Failed {
            code: chasm_protocol::FOLDER_GONE.into(),
            message: "the project's folder /p is gone".into(),
        };
        let mut back = automation(Some(run(9, now(), Some(failed))));
        back.paused = Some(AutomationPause::User {});
        let shown = row(&back, &SidebarModel::default());
        assert_eq!((note(&shown), shown.marked), (None, false));
        assert_eq!(shown.glyph.0, Icon::Pause);
        assert!(!shown.tip.contains("folder"), "{}", shown.tip);
        assert_eq!(super::super::attention::of_automation(&back).count(), 0);
    }

    #[test]
    fn a_seen_failure_is_muted_and_does_not_need_you() {
        let unable = || reported(ReportKind::Unable, "cachy didn't answer");
        let model = SidebarModel::default();
        let mut r1 = run(1, now(), unable());
        let mut a = automation(Some(r1.clone()));
        a.failing = Some(chasm_protocol::AutomationFailing {
            code: "unable".into(),
            since_ms: now(),
            run: Some(r1.clone()),
            times: 1,
            seen: false,
        });

        let check = |a: &AutomationRow| {
            let shown = row(a, &model);
            let needs = crate::sidebar::attention::of_automation(a)
                .any(|e| e.rank == AttentionRank::NeedsYou);
            (shown.glyph, shown.note.clone(), shown.marked, needs)
        };

        // Unseen failure: red cross, red text, marked, needs you.
        let (glyph, note, marked, needs) = check(&a);
        assert_eq!(glyph, (Icon::StatusFailed, style::fail()));
        assert_eq!(
            note,
            Some(("Couldn't check: cachy didn't answer".into(), style::fail()))
        );
        assert_eq!((marked, needs), (true, true));

        // Opened: muted cross, muted text, unmarked, no longer needs you.
        r1.seen = true;
        a.latest = Some(r1.clone());
        a.failing.as_mut().unwrap().run = Some(r1.clone());
        a.failing.as_mut().unwrap().seen = true;
        let (glyph, note, marked, needs) = check(&a);
        assert_eq!(glyph, (Icon::StatusFailed, style::muted()));
        assert_eq!(
            note,
            Some(("Couldn't check: cachy didn't answer".into(), style::muted()))
        );
        assert_eq!((marked, needs), (false, false));

        // Further run failing the same way: still muted, keeps count, still doesn't need you.
        let r2 = run(2, now(), unable());
        a.latest = Some(r2.clone());
        a.failing.as_mut().unwrap().run = Some(r2);
        a.failing.as_mut().unwrap().times = 2;
        let (glyph, note, marked, needs) = check(&a);
        assert_eq!(glyph, (Icon::StatusFailed, style::muted()));
        assert_eq!(
            note,
            Some((
                "Couldn't check 2 times: cachy didn't answer".into(),
                style::muted()
            ))
        );
        assert_eq!((marked, needs), (false, false));

        // Failure of another kind marks it red and needs you again.
        let r3 = run(
            3,
            now(),
            Some(AutomationOutcome::Failed {
                code: "signed_out".into(),
                message: "sign in again".into(),
            }),
        );
        a.latest = Some(r3.clone());
        a.failing = Some(chasm_protocol::AutomationFailing {
            code: "signed_out".into(),
            since_ms: now(),
            run: Some(r3),
            times: 1,
            seen: false,
        });
        let (glyph, note, marked, needs) = check(&a);
        assert_eq!(glyph, (Icon::StatusFailed, style::fail()));
        assert_eq!(note, Some(("Failed: sign in again".into(), style::fail())));
        assert_eq!((marked, needs), (true, true));
    }

    #[test]
    fn draft_pen_hides_while_run_chat_is_on_screen() {
        let a = automation(Some(run(1, now(), None)));
        let id = AutomationKey::of(&a.id).unwrap();
        let run_key = RunKey::of(&a.latest.as_ref().unwrap().id).unwrap();
        let chat_id: SessionId = "01JEB6Q8Z3M4N5P6Q7R8S9T001".parse().unwrap();
        let mut model = SidebarModel::default();
        model.unlisted.push(crate::sidebar::AgentRow {
            id: chat_id,
            cwd: "/p".into(),
            title: "run".into(),
            titled: true,
            profile: String::new(),
            elsewhere: None,
            harness: chasm_protocol::Harness::Claude,
            approvals: Default::default(),
            status: chasm_protocol::SessionStatus::Idle {},
            clock: None,
            open_request: None,
            open_request_ids: Vec::new(),
            unseen: false,
            completed: false,
            last_turn_failed: false,
            needs_you: false,
            effective: None,
            usage_limit: None,
            disposition: None,
            stop: None,
            draft: true,
            queued: 0,
            underway: false,
            unprompted: false,
            setup: None,
            armed: None,
            background: None,
            project: None,
            worktree: None,
            created_ms: 0,
            changed_ms: None,
            last_activity_ms: 0,
            role: Default::default(),
            run_of: Some((id, run_key)),
            parent: None,
            model: None,
            subagents: Vec::new(),
        });
        assert!(
            Row::of(&a, &model, None, None, &[], now())
                .unwrap()
                .draft
                .is_some()
        );
        assert!(
            Row::of(&a, &model, None, None, &[chat_id], now())
                .unwrap()
                .draft
                .is_none()
        );
    }
}
