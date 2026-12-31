//! The composer foot's permission mode and reasoning effort, for a harness
//! that has them: each pill names the latest choice, even while the agent
//! still runs its turn on the one it began with, falling back on what the
//! agent reported, with a menu to choose what its next turns use. A mode
//! waiting on a running turn or an agent restart shows in its pill as
//! "Now → Next", and the menu ticks it and says when it takes over, both
//! from [`mode_shown`]. Claude takes a mode mid-turn; other agents from
//! their next turn. Only Claude cycles through Bypass.
//!
//! An effort or mode shows from the moment it is chosen: `Index` updates
//! that come before chasmd answers the choice don't take it back, and a
//! refused one gives way to the `Index`'s again with a notice saying why.
//! Once chasmd gives it to the agent, it shows until the agent reports
//! another value than it did then ([`Handed`]).
//!
//! Codex takes approvals on each new turn. Agy takes them at launch
//! and restarts when switching between asking and bypassing.

use chasm_model::{AgentMode, ApprovalMode, RunState};
use chasm_protocol::{Action, Preset, StartDefaults};
use chasm_ui::menu::MenuItem;
use chasm_ui::tip::Beside as _;
use gpui::{AnyElement, Context, Focusable, SharedString, Window, div, prelude::*};

use super::ChatView;
use super::foot::Squeeze;
use crate::icons::{Icon, icon};
use crate::pickers::effort::{self, effort_label};
use crate::pickers::mode::{self, mode_label};
use crate::pickers::{Menu, On, PillText, item, model, with_menu};
use crate::prefix::Cmd;
use crate::style;
use crate::style::Typed as _;

/// Which setting a pill or menu is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Setting {
    Mode,
    Effort,
    Speed,
    ConfirmSpeed,
}

#[derive(Clone)]
enum SpeedAction {
    Select(String),
    Confirm(String),
    Cancel,
}

struct SpeedView<'a> {
    model: &'a chasm_model::ModelOption,
    selected: &'a str,
    report: Option<&'a chasm_model::SpeedReport>,
}

impl SpeedView<'_> {
    /// Whether it says only "Standard": nothing chosen, nothing changing.
    fn standard(&self) -> bool {
        self.selected == chasm_model::STANDARD
            && self
                .report
                .is_none_or(|r| r.tier == self.selected && !r.cooldown)
    }

    fn label(&self) -> String {
        let name = |id: &str| {
            self.model
                .speeds
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.name.as_str())
        };
        let next = name(self.selected).unwrap_or("Standard");
        if let Some(report) = self.report {
            if report.tier != self.selected {
                let from = if report.tier == chasm_model::STANDARD {
                    "Standard"
                } else {
                    name(&report.tier).unwrap_or(&report.tier)
                };
                return format!("{from} → {next}");
            }
            if report.cooldown {
                return format!("{next} · cooldown");
            }
        }
        next.to_owned()
    }
}

fn price(tier: &chasm_model::SpeedTier) -> String {
    let description = tier.description.trim();
    let lower = description.to_lowercase();
    if ["cost", "price", "usage", "$", "credit"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return description.to_owned();
    }
    let warning = match tier.id.as_str() {
        "priority" => "Increased usage",
        "flex" => "Flex pricing",
        _ => "May cost more",
    };
    if description.is_empty() {
        warning.into()
    } else {
        format!("{warning} · {description}")
    }
}

/// What a pill shows of a setting: the value in force, and the one chosen
/// for the next turn while the agent hasn't taken it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SettingView<T> {
    pub now: Option<T>,
    pub next: Option<T>,
}

impl<T: PartialEq + Clone> SettingView<T> {
    /// The agent's reported value leads; a choice differing from it is
    /// still to come. With nothing reported, the choice is what the next
    /// run starts in.
    pub fn of(reported: Option<T>, chosen: Option<T>) -> Self {
        match reported {
            Some(now) => Self {
                next: chosen.filter(|c| *c != now),
                now: Some(now),
            },
            None => Self {
                now: chosen,
                next: None,
            },
        }
    }
}

fn mode_cycle(harness: chasm_model::Harness, auto_disabled: bool) -> Vec<AgentMode> {
    harness
        .modes()
        .iter()
        .copied()
        .filter(|m| match m {
            AgentMode::Auto => !auto_disabled,
            AgentMode::Bypass => harness == chasm_model::Harness::Claude,
            _ => true,
        })
        .collect()
}

const BYPASS: &str = "bypassPermissions";

/// The mode in force and the one to come of a harness that takes the
/// approvals mode at launch, from `agent`'s, the agent's own, and the
/// approvals mode `now` and the one it restarts in, `next`: skipping
/// approvals is bypassing permissions, and asking is the agent's own
/// mode, else the default. `chosen` is the mode chosen for it.
fn launched_view(
    agent: SettingView<String>,
    chosen: Option<String>,
    now: ApprovalMode,
    next: Option<ApprovalMode>,
) -> SettingView<String> {
    let own = |m: Option<String>| m.filter(|m| m != BYPASS);
    let mode = |a: ApprovalMode, own: Option<String>| match a {
        ApprovalMode::Skip => Some(BYPASS.to_owned()),
        ApprovalMode::Ask => own.or_else(|| Some(AgentMode::Default.as_str().to_owned())),
    };
    let own_next = own(agent.next);
    SettingView {
        now: mode(now, own(agent.now)),
        next: match next {
            Some(a) => mode(a, own_next.or_else(|| own(chosen))),
            None if now == ApprovalMode::Ask => own_next,
            None => None,
        },
    }
}

/// What an item of the mode menu does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ModeAction {
    /// Puts the session in the mode.
    Choose(AgentMode),
    /// Makes the mode the one new sessions of the harness start in.
    MakeDefault(AgentMode),
    /// A line that only says something.
    Nothing,
}

/// A mode as a sentence names it, shorter than its label.
fn mode_phrase(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Default => "default mode",
        AgentMode::AcceptEdits => "accept edits",
        AgentMode::Plan => "plan mode",
        AgentMode::Auto => "auto mode",
        AgentMode::Bypass => "bypass",
    }
}

/// The word beside a mode in its menu: when a pending one takes over,
/// that the mode is still in force while one is pending, or that new
/// sessions start in it.
fn mode_detail(
    mode: AgentMode,
    pending: Option<(AgentMode, Takes)>,
    in_force: Option<AgentMode>,
    default: Option<AgentMode>,
) -> Option<String> {
    let now = match pending {
        Some((p, takes)) if p == mode => Some(takes.when()),
        Some(_) if in_force == Some(mode) => Some("in force"),
        _ => None,
    };
    let default = (default == Some(mode)).then_some("default");
    match (now, default) {
        (Some(now), Some(default)) => Some(format!("{now} · {default}")),
        (now, default) => now.or(default).map(str::to_owned),
    }
}

/// The mode the menu offers to make the default: the session's, unless it
/// already is.
fn offered_default(
    checked: Option<AgentMode>,
    configured: Option<AgentMode>,
    baseline: AgentMode,
) -> Option<AgentMode> {
    checked.filter(|m| configured.unwrap_or(baseline) != *m)
}

/// When a mode chosen, and not in force yet, takes over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Takes {
    /// From the agent's next turn.
    NextTurn,
    /// Now, as the agent applies it mid-turn; until it says so.
    Switching,
    /// When this turn ends, restarting the agent.
    AfterTurn,
    /// As the agent restarts.
    Restart,
}

impl Takes {
    fn when(self) -> &'static str {
        match self {
            Self::NextTurn => "from the next turn",
            Self::Switching => "switching now",
            Self::AfterTurn => "after this turn",
            Self::Restart => "restarting",
        }
    }
}

/// What the mode pill and its menu show, both from one view.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ModeShown {
    pub text: PillText,
    /// The pill's tooltip while a mode waits to take over.
    pub tip: Option<String>,
    /// The menu's ticked mode: the one to come, else the one in force.
    pub checked: Option<AgentMode>,
    /// The mode to come, marked in the menu with when.
    pub pending: Option<(AgentMode, Takes)>,
}

/// The value a pill shows of `view`: the latest choice, even while the
/// agent still reports the one its running turn began with, else the one
/// reported, else the harness's built-in `fallback`.
fn shown(view: &SettingView<String>, fallback: Option<&str>) -> Option<String> {
    (view.next.as_deref())
        .or(view.now.as_deref())
        .or(fallback)
        .map(str::to_owned)
}

/// What the mode pill and menu show of `view`, the harness's built-in
/// default being `fallback`, a mode to come taking over as `takes` says.
pub(super) fn mode_shown(
    view: &SettingView<String>,
    fallback: Option<&str>,
    takes: Takes,
) -> ModeShown {
    let now = match (&view.now, fallback) {
        (Some(now), _) => reported_label(now),
        (None, Some(fallback)) => ModeName {
            label: format!("Default ({})", reported_label(fallback).label),
            short: mode_short(AgentMode::Default).to_owned(),
        },
        (None, None) => ModeName::of(AgentMode::Default),
    };
    let checked = (view.next.as_deref().or(view.now.as_deref()))
        .map_or(Some(AgentMode::Default), AgentMode::parse);
    let Some(next) = view.next.as_deref() else {
        return ModeShown {
            text: PillText {
                short: now.short,
                label: now.label,
                note: None,
            },
            tip: None,
            checked,
            pending: None,
        };
    };
    let to = reported_label(next);
    let (now_label, next_label) = (now.label.to_lowercase(), &to.label);
    ModeShown {
        text: PillText {
            label: format!("{} → {}", now.short, to.short),
            short: format!("→ {}", to.short),
            note: Some(takes.when().to_owned()),
        },
        tip: Some(match takes {
            Takes::Switching => format!(
                "Switching to {}; {now_label} until the agent confirms",
                next_label.to_lowercase(),
            ),
            Takes::Restart => format!("Restarting the agent in {}", next_label.to_lowercase()),
            Takes::NextTurn | Takes::AfterTurn => {
                format!("{next_label} {}; {now_label} until then", takes.when())
            }
        }),
        checked,
        pending: AgentMode::parse(next).map(|m| (m, takes)),
    }
}

/// The width of [`effort_bars`] for `count` levels and the gap after it
/// in the pill, in design px.
pub(super) fn effort_bars_width(count: usize) -> f32 {
    (4 * count).saturating_sub(2) as f32 + 5.
}

/// Rising bars, one per effort `count` levels, the first `filled` lit
/// (t3code's effort glyph), standing on the baseline of the pill's text.
fn effort_bars(count: usize, filled: usize, cx: &gpui::App) -> gpui::Div {
    effort_bars_on(count, filled, style::ty::LABEL, cx)
}

/// [`effort_bars`] standing on the baseline of text in `ty`.
fn effort_bars_on(count: usize, filled: usize, ty: style::ty::Type, cx: &gpui::App) -> gpui::Div {
    let (max, box_h) = (10., 12.);
    let lift = style::r(box_h / 2.).0 - ty.baseline(cx).0;
    let step = (max / 2. / count.saturating_sub(1).max(1) as f32)
        .round()
        .max(1.);
    div()
        .flex_none()
        .flex()
        .items_end()
        .gap(style::r(2.))
        .h(style::r(box_h))
        .pb(gpui::rems(lift))
        .children((0..count).map(|i| {
            let height = max - (count - 1 - i) as f32 * step;
            div().w(style::r(2.)).h(style::r(height)).bg(if i < filled {
                style::muted()
            } else {
                style::alpha(style::muted(), 0.4)
            })
        }))
}

/// Effort `effort` as the effort pill says it, for text in `ty`: the
/// pill's bars, where `efforts`, its model's, list it, and its name.
/// Beside a subagent's model, which runs at it.
pub(super) fn effort_mark(
    effort: &str,
    efforts: &[String],
    ty: style::ty::Type,
    cx: &gpui::App,
) -> gpui::Div {
    let level = efforts.iter().position(|e| e == effort);
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::r(5.))
        .children(level.map(|at| effort_bars_on(efforts.len(), at + 1, ty, cx)))
        .child(SharedString::from(effort_label(effort)))
}

/// A mode's name in the pill: its label, and the shorter form shown
/// where the label doesn't fit or beside another mode's.
#[derive(Debug, PartialEq, Eq)]
struct ModeName {
    label: String,
    short: String,
}

impl ModeName {
    fn of(mode: AgentMode) -> Self {
        Self {
            label: mode_label(mode).to_owned(),
            short: mode_short(mode).to_owned(),
        }
    }

    /// A name with no shorter form.
    fn whole(label: String) -> Self {
        Self {
            short: label.clone(),
            label,
        }
    }
}

/// A mode's label shortened to a word that still names it.
fn mode_short(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Default => "Default",
        AgentMode::AcceptEdits => "Accept",
        AgentMode::Plan => "Plan",
        AgentMode::Auto => "Auto",
        AgentMode::Bypass => "Bypass",
    }
}

/// A mode the agent reported, by Chasm's name for it, else the agent's
/// own: `dontAsk` is "Don't ask", and a mode Chasm doesn't know is its
/// words, `fooBar` being "Foo bar", never shortened, since its first word
/// alone may not name it.
fn reported_label(mode: &str) -> ModeName {
    if let Some(mode) = AgentMode::parse(mode) {
        return ModeName::of(mode);
    }
    // Claude Code's mode that denies any tool not allowed beforehand,
    // asking nothing. Chasm doesn't offer it: a chat would only see its
    // tools refused.
    if mode == "dontAsk" {
        return ModeName::whole("Don't ask".to_owned());
    }
    let mut label = String::new();
    for (i, c) in mode.chars().enumerate() {
        match (i, c) {
            (0, c) => label.extend(c.to_uppercase()),
            (_, '-' | '_') => label.push(' '),
            (_, c) if c.is_uppercase() => {
                label.push(' ');
                label.extend(c.to_lowercase());
            }
            (_, c) => label.push(c),
        }
    }
    ModeName::whole(label)
}

impl ChatView {
    /// What `field` of the session's start defaults is, if it has one.
    fn start_default(&self, field: fn(&StartDefaults) -> &Option<Preset>) -> Option<&Preset> {
        field(&self.facts.as_ref()?.defaults).as_ref()
    }

    /// `view`, with nothing reported or chosen, in what the harness's
    /// settings start it in.
    fn or_set(
        &self,
        mut view: SettingView<String>,
        field: fn(&StartDefaults) -> &Option<Preset>,
    ) -> SettingView<String> {
        if view.now.is_none()
            && let Some(Preset::Set { value }) = self.start_default(field)
        {
            view.now = Some(value.clone());
        }
        view
    }

    /// The harness's built-in default for `field`, while nothing is
    /// reported, chosen or set.
    fn fallback(
        &self,
        view: &SettingView<String>,
        field: fn(&StartDefaults) -> &Option<Preset>,
    ) -> Option<&str> {
        match self.start_default(field) {
            Some(Preset::Fallback { value }) if view.now.is_none() => Some(value),
            _ => None,
        }
    }

    /// The mode in force and the one to come, by the agent's names.
    fn mode_view(&self, cx: &gpui::App) -> SettingView<String> {
        let reported = self.live_ref(cx).and_then(|l| l.state.mode.clone());
        let mut view = if let Some(facts) = self
            .facts
            .as_ref()
            .filter(|f| f.harness == chasm_model::Harness::Codex)
        {
            let selected = match facts.approvals {
                ApprovalMode::Skip => AgentMode::Bypass,
                ApprovalMode::Ask => facts
                    .mode
                    .filter(|m| *m != AgentMode::Bypass && facts.harness.modes().contains(m))
                    .unwrap_or(AgentMode::Default),
            };
            SettingView::of(
                reported.filter(|_| self.run_alive(cx)),
                Some(selected.as_str().to_owned()),
            )
        } else {
            let chosen = (self.facts.as_ref())
                .and_then(|f| f.mode)
                .map(|m| m.as_str().to_owned())
                .or_else(|| Hand::shown(self.handed.mode.as_ref(), reported.as_ref()));
            let reported = reported.or_else(|| self.reported.mode());
            let view = self.or_set(SettingView::of(reported, chosen.clone()), |d| &d.mode);
            match self
                .facts
                .as_ref()
                .filter(|f| f.harness.approvals_require_restart())
            {
                Some(facts) => {
                    let (now, next) = super::composer::approvals_now(facts, self.run_alive(cx));
                    launched_view(view, chosen, now, next)
                }
                None => view,
            }
        };
        // Only show a pending transition when the change waits on a running
        // turn or an agent restart; an idle agent takes it straight away.
        if !self.in_turn(cx)
            && !self.mode_restarts(cx)
            && let Some(next) = view.next.take()
        {
            view.now = Some(next);
        }
        view
    }

    pub(super) fn app_config<'a>(
        &self,
        cx: &'a gpui::App,
    ) -> Option<&'a chasm_protocol::AppConfig> {
        match self.hub.read(cx).view(&self.workspace.lease)? {
            (chasm_client::View::Workspace(view), _) => view.config.as_ref(),
            _ => None,
        }
    }

    /// `agents.order`, the agents a new session offers, if the file sets
    /// it.
    pub(super) fn agent_order(&self, cx: &gpui::App) -> Option<Vec<chasm_model::Harness>> {
        self.app_config(cx)?.agent_order.clone()
    }

    /// `agents.default_mode` for the session's harness, if the file of the
    /// machine it starts on names one.
    fn configured_mode(&self, cx: &gpui::App) -> Option<AgentMode> {
        if self.there.asked.is_some() {
            return self.there.starts.as_ref()?.mode;
        }
        let harness = self.facts.as_ref()?.harness;
        self.app_config(cx)?.default_modes.get(&harness).copied()
    }

    /// The mode new sessions of the harness start in here:
    /// `agents.default_mode`, else the agent's own default for this
    /// project, else the baseline; `None` when the agent's default is one
    /// Chasm doesn't offer.
    fn new_session_mode(&self, cx: &gpui::App) -> Option<AgentMode> {
        let own = self.start_default(|d| &d.mode);
        mode::starts_in(self.harness(), self.configured_mode(cx), own)
    }

    /// Asks the machine the draft goes to, if that is another, what the
    /// draft starts with there, once for each place, agent and model.
    pub(super) fn follow_destination(&mut self, cx: &mut Context<Self>) {
        let asks = (self.destination(cx))
            .filter(|d| d.host != self.host_id(cx))
            .zip(self.facts.as_ref().filter(|f| f.blank))
            .map(|(dest, facts)| AskedThere {
                ready: hub_of(&dest.host, cx).is_some_and(|h| h.read(cx).state().can_act()),
                host: dest.host,
                project: dest.project,
                cwd: match dest.target {
                    crate::remote_launch::LaunchPlace::Existing { path, .. } => Some(path),
                    _ => None,
                },
                harness: facts.harness,
                model: facts.model.clone(),
            });
        if asks == self.there.asked {
            return;
        }
        let same_agent = match (&asks, &self.there.asked) {
            (Some(now), Some(before)) => {
                now.host == before.host
                    && now.project == before.project
                    && now.cwd == before.cwd
                    && now.harness == before.harness
            }
            _ => false,
        };
        if !same_agent {
            self.there.starts = None;
        }
        self.there.asked = asks;
        self.there.req = None;
        self.ask_there(false, cx);
        self.there_changed(cx);
    }

    /// Lays what [`Self::there`] says now over what the `Index` says of the
    /// session, if it lists it.
    fn there_changed(&mut self, cx: &mut Context<Self>) {
        let listed = match self.hub.read(cx).view(&self.index.lease) {
            Some((chasm_client::View::Index(rows), _)) => {
                rows.contains_key(&chasm_protocol::Key::Session { id: self.session })
            }
            _ => false,
        };
        if listed {
            self.index_changed(cx);
        }
    }

    fn ask_there(&mut self, wait: bool, cx: &mut Context<Self>) {
        let Some(asked) = self.there.asked.as_ref().filter(|a| a.ready) else {
            return;
        };
        let Some(hub) = hub_of(&asked.host, cx) else {
            return;
        };
        let what = asked.what(wait);
        let me = cx.weak_entity();
        let req = hub.update(cx, |hub, _| {
            hub.fetch_then(what, me, move |this, req, body, cx| {
                this.told_there(req, body, wait, cx);
            })
        });
        self.there.req = Some(req);
    }

    fn told_there(
        &mut self,
        req: chasm_protocol::FetchId,
        body: Result<chasm_protocol::FetchBody, chasm_protocol::FetchError>,
        waited: bool,
        cx: &mut Context<Self>,
    ) {
        if self.there.req != Some(req) {
            return;
        }
        self.there.req = None;
        let Ok(chasm_protocol::FetchBody::StartDefaults { defaults, mode }) = body else {
            return;
        };
        let lists = (self.there.asked.as_ref()).is_some_and(|a| a.harness.caps().reported_models);
        let unlisted = lists && defaults.listed_model.is_none();
        self.there.starts = Some(StartsThere {
            defaults: *defaults,
            mode,
        });
        if unlisted && !waited {
            self.ask_there(true, cx);
        }
        self.there_changed(cx);
    }

    /// Asks chasmd to make `mode` the one new sessions of the harness start
    /// in.
    fn make_default_mode(&mut self, mode: AgentMode, cx: &mut Context<Self>) {
        self.setting_menu = None;
        let Some(harness) = self.facts.as_ref().map(|f| f.harness) else {
            return;
        };
        let action = Action::SetDefaultMode { harness, mode };
        self.default_asked = Some(self.hub.update(cx, |hub, _| hub.act(action)));
        cx.notify();
    }

    /// Says why the mode couldn't be made the default, if it couldn't.
    pub(super) fn default_acked(&mut self, acked: &crate::sync::Acked, cx: &mut Context<Self>) {
        if self.default_asked != Some(acked.id) {
            return;
        }
        self.default_asked = None;
        if let chasm_protocol::ActResult::Rejected { reason } = &acked.result {
            let text = format!(
                "Couldn't make it the default mode: {}",
                crate::actions::draft::describe(reason)
            );
            let session = self.session;
            self.actions
                .update(cx, |a, cx| a.set_notice(session, text, cx));
        }
    }

    /// The line under the modes of an agent that takes the approvals mode
    /// at launch, while it runs: switching between bypassing permissions
    /// and asking restarts it.
    fn restart_notice(&self, cx: &gpui::App) -> Option<MenuItem<ModeAction>> {
        let facts = self
            .facts
            .as_ref()
            .filter(|f| f.harness.approvals_require_restart())?;
        if !self.run_alive(cx) {
            return None;
        }
        let name = facts.harness.display_name();
        let label = match self.in_turn(cx) {
            true => format!("Bypassing permissions or not restarts {name} when this turn ends"),
            false => format!("Bypassing permissions or not restarts {name}"),
        };
        Some(MenuItem::action(label, ModeAction::Nothing).enabled(false))
    }

    /// What the session header says of bypassing permissions: that the
    /// agent does, or will as its pending mode takes over.
    pub fn bypass_label(&self, cx: &gpui::App) -> Option<String> {
        let shown = self.mode_state(cx)?;
        match shown.pending {
            Some((AgentMode::Bypass, takes)) => {
                Some(format!("Bypass permissions {}", takes.when()))
            }
            _ if self.mode_view(cx).now.as_deref() == Some(BYPASS) => {
                Some("Bypass permissions".into())
            }
            _ => None,
        }
    }

    /// Whether the agent bypasses permissions, or will from its next turn.
    pub(crate) fn bypasses(&self, cx: &gpui::App) -> bool {
        let view = self.mode_view(cx);
        view.now.as_deref() == Some(BYPASS) || view.next.as_deref() == Some(BYPASS)
    }

    /// Whether the mode to come waits on a restart of the agent, which
    /// takes the approvals mode at launch.
    fn mode_restarts(&self, cx: &gpui::App) -> bool {
        (self.facts.as_ref())
            .filter(|f| f.harness.approvals_require_restart())
            .is_some_and(|f| {
                super::composer::approvals_now(f, self.run_alive(cx))
                    .1
                    .is_some()
            })
    }

    /// What the mode pill and its menu show, for a harness with modes.
    pub(super) fn mode_state(&self, cx: &gpui::App) -> Option<ModeShown> {
        let facts = self.facts.as_ref()?;
        if facts.harness.modes().is_empty() {
            return None;
        }
        let view = self.mode_view(cx);
        let in_turn = self.in_turn(cx);
        let takes = match (self.mode_restarts(cx), in_turn) {
            (true, true) => Takes::AfterTurn,
            (true, false) => Takes::Restart,
            (false, true) if facts.harness.mode_mid_turn() => Takes::Switching,
            (false, _) => Takes::NextTurn,
        };
        Some(mode_shown(&view, self.fallback(&view, |d| &d.mode), takes))
    }

    /// What the mode pill says, for a harness with modes.
    pub(super) fn mode_text(&self, cx: &gpui::App) -> Option<PillText> {
        self.mode_state(cx).map(|m| m.text)
    }

    /// The mode pill, for a harness with modes.
    pub(super) fn mode_pill(
        &self,
        enabled: bool,
        squeeze: Squeeze,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.harness_cant_start(cx) {
            return None;
        }
        let shown = self.mode_state(cx)?;
        let modes = self.facts.as_ref()?.harness.modes();
        if squeeze >= Squeeze::NoMode && !self.bypasses(cx) {
            return None;
        }
        let in_force = shown.pending.and_then(|_| {
            let view = self.mode_view(cx);
            view.now
                .as_deref()
                .map_or(Some(AgentMode::Default), AgentMode::parse)
        });
        let default = self.new_session_mode(cx);
        let harness = self.facts.as_ref()?.harness;
        // Offered against the harness-wide default, not this project's own.
        let offered = offered_default(
            shown.checked,
            self.configured_mode(cx),
            mode::baseline(harness),
        )
        // It would be set for this machine, where the draft doesn't start.
        .filter(|_| self.there.asked.is_none());
        let unavailable = self.auto_unavailable(cx);
        let make_default = offered
            .filter(|m| modes.contains(m) && !(*m == AgentMode::Auto && unavailable.is_some()))
            .map(|m| {
                let label = format!(
                    "Use {} for new {} sessions",
                    mode_phrase(m),
                    harness.display_name()
                );
                item(label, None, false, ModeAction::MakeDefault(m))
            });
        let detail = |m| mode_detail(m, shown.pending, in_force, default);
        let items = mode::items(
            harness,
            shown.checked,
            unavailable,
            detail,
            ModeAction::Choose,
        )
        .into_iter()
        .chain(self.restart_notice(cx))
        .chain(make_default)
        .collect();
        let pill = Pill {
            setting: Setting::Mode,
            glyph: None,
            label: shown.text.shown(squeeze, Squeeze::Mode).to_owned(),
            note: shown.text.note(squeeze).map(str::to_owned),
            tip: shown.tip.clone(),
            choices: items,
            choose: |this, action, cx| match action {
                ModeAction::Choose(mode) => this.set_agent_mode(mode, cx),
                ModeAction::MakeDefault(mode) => this.make_default_mode(mode, cx),
                ModeAction::Nothing => {}
            },
        };
        Some(self.setting_pill(pill, enabled, cx))
    }

    /// The listed model for the next turn, chosen, reported or default.
    pub(super) fn next_model<'a>(
        &'a self,
        cx: &'a gpui::App,
    ) -> Option<&'a chasm_model::ModelOption> {
        let facts = self.facts.as_ref()?;
        let listed = self.display_models(cx);
        let model = facts
            .model
            .as_deref()
            .or_else(|| self.live_ref(cx)?.state.model.as_deref())
            .or(facts.defaults.model.as_ref().map(Preset::value));
        model::next(facts.harness, listed, model)
    }

    /// The efforts the next turn can take, if any.
    pub(super) fn efforts(&self, cx: &gpui::App) -> Option<Vec<String>> {
        let facts = self.facts.as_ref()?;
        let listed = (self.live_ref(cx)).is_some_and(|l| !l.state.models.is_empty());
        effort::offered(facts.harness, self.next_model(cx), listed)
    }

    fn default_effort<'a>(&'a self, cx: &'a gpui::App) -> Option<&'a str> {
        self.start_default(|d| &d.effort)
            .map(Preset::value)
            .or_else(|| self.next_model(cx)?.default_effort.as_deref())
    }

    /// The effort the pill shows: the latest choice, even while the agent
    /// still reports the one its running turn began with, else the one
    /// reported, else the one the agent starts with, when known. One the
    /// next turn's model doesn't take isn't shown.
    fn effort_in_force(&self, cx: &gpui::App) -> Option<String> {
        let harness = self.facts.as_ref()?.harness;
        let model = self.next_model(cx);
        let takes = |e: &str| !model.is_some_and(|m| m.refuses_effort(harness, e));
        let reported = self.live_ref(cx).and_then(|l| l.state.effort.clone());
        let chosen = (self.facts.as_ref())
            .and_then(|f| f.effort.clone())
            .or_else(|| Hand::shown(self.handed.effort.as_ref(), reported.as_ref()));
        let reported = reported.or_else(|| self.reported.effort());
        let view = SettingView::of(reported.filter(|e| takes(e)), chosen.filter(|e| takes(e)));
        shown(&view, self.default_effort(cx).filter(|e| takes(e)))
    }

    pub(super) fn step_effort(&mut self, step: isize, window: &Window, cx: &mut Context<Self>) {
        if !self.editor.focus_handle(cx).is_focused(window) || self.completing.showing() {
            cx.propagate();
            return;
        }
        if self.mode != super::Mode::Active
            || !self.hub.read(cx).state().can_act()
            || self.launching()
            || self.harness_cant_start(cx)
        {
            return;
        }
        if let Some(efforts) = self.efforts(cx)
            && let Some(current) = self.effort_in_force(cx)
            && let Some(at) = efforts.iter().position(|e| *e == current)
            && let Some(next) = at.checked_add_signed(step).and_then(|i| efforts.get(i))
        {
            self.set_effort(next.clone(), cx);
        }
    }

    /// What the effort pill says, for a harness with efforts: the effort
    /// in force, else, unknown until the agent tells, "Default effort".
    pub(super) fn effort_text(&self, cx: &gpui::App) -> Option<PillText> {
        let effort = self.effort_in_force(cx);
        if self.efforts(cx).is_none() && effort.is_none() {
            return None;
        }
        Some(effort::text(effort.as_deref()))
    }

    /// The effort pill, for a harness with efforts.
    pub(super) fn effort_pill(
        &self,
        enabled: bool,
        squeeze: Squeeze,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if squeeze >= Squeeze::NoEffort || self.harness_cant_start(cx) {
            return None;
        }
        let text = self.effort_text(cx)?;
        let efforts = self.efforts(cx).unwrap_or_default();
        let enabled = enabled && !efforts.is_empty();
        let effort = self.effort_in_force(cx);
        // Unlit while the effort the agent starts with is unknown.
        let level = (effort.as_ref())
            .and_then(|now| efforts.iter().position(|e| e == now))
            .map_or(0, |i| i + 1);
        let count = efforts.len();
        let items = effort::items(efforts, effort.as_deref(), self.default_effort(cx), |e| e);
        let harness = self.facts.as_ref().map(|f| f.harness.display_name());
        let pill = Pill {
            setting: Setting::Effort,
            glyph: (count > 0).then(|| effort_bars(count, level, cx)),
            label: text.shown(squeeze, Squeeze::Effort).to_owned(),
            note: text.note(squeeze).map(str::to_owned),
            tip: (effort.is_none())
                .then_some(harness)
                .flatten()
                .map(|h| format!("Whatever {h} is configured to use")),
            choices: items,
            choose: Self::set_effort,
        };
        Some(self.setting_pill(pill, enabled, cx))
    }

    fn speed_view<'a>(&'a self, cx: &'a gpui::App) -> Option<SpeedView<'a>> {
        let facts = self.facts.as_ref()?;
        // Creating a worktree starts a different session. Consent from
        // this draft must never authorize the new agent.
        if self.starts_elsewhere(cx) {
            return None;
        }
        // Another harness's, while a change of harness is on its way.
        let live = self.live_ref(cx).filter(|_| !self.harness_pending());
        let id = facts
            .model
            .as_deref()
            .or(live.and_then(|l| l.state.model.as_deref()))
            .or_else(|| facts.defaults.model.as_ref().map(Preset::value));
        let model = chasm_model::ModelOption::speed_model(self.display_models(cx), id)
            .filter(|m| !m.speeds.is_empty())?;
        Some(SpeedView {
            model,
            selected: (live.and_then(|l| l.speed.tier.as_deref())).unwrap_or(chasm_model::STANDARD),
            report: live.and_then(|l| l.state.speed.as_ref()),
        })
    }

    /// What the speed pill says, and whether that is only "Standard".
    pub(super) fn speed_label(&self, cx: &gpui::App) -> Option<(String, bool)> {
        let view = self.speed_view(cx)?;
        Some((view.label(), view.standard()))
    }

    pub(super) fn speed_pill(
        &self,
        enabled: bool,
        squeeze: Squeeze,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if self.harness_cant_start(cx) {
            return None;
        }
        let view = self.speed_view(cx)?;
        if squeeze >= Squeeze::NoEffort || (squeeze >= Squeeze::Standard && view.standard()) {
            return None;
        }
        let label = view.label();
        let SpeedView {
            model,
            selected,
            report,
        } = view;
        let blocked = report.and_then(chasm_model::SpeedReport::blocked);
        let (setting, choices) = if self.setting_menu == Some(Setting::ConfirmSpeed) {
            let mut rows = vec![item("Cancel".into(), None, false, SpeedAction::Cancel)];
            if let Some(tier) = model
                .speeds
                .iter()
                .find(|t| Some(&t.id) == self.confirm_speed.as_ref())
                && blocked.is_none()
            {
                let mut confirm = item(
                    format!("Use {} for this session", tier.name),
                    None,
                    false,
                    SpeedAction::Confirm(tier.id.clone()),
                );
                confirm.subtitle = Some(price(tier).into());
                rows.push(confirm);
            }
            (Setting::ConfirmSpeed, rows)
        } else {
            let mut rows = vec![item(
                "Standard".into(),
                None,
                selected == chasm_model::STANDARD,
                SpeedAction::Select(chasm_model::STANDARD.into()),
            )];
            for tier in &model.speeds {
                let mut row = item(
                    tier.name.clone(),
                    None,
                    selected == tier.id,
                    SpeedAction::Select(tier.id.clone()),
                );
                row.enabled = blocked.is_none();
                row.subtitle = Some(
                    blocked
                        .map_or_else(
                            || price(tier),
                            |why| format!("Unavailable · {}", why.replace('_', " ")),
                        )
                        .into(),
                );
                rows.push(row);
            }
            (Setting::Speed, rows)
        };
        Some(self.setting_pill(
            Pill {
                setting,
                label,
                glyph: None,
                note: None,
                tip: None,
                choices,
                choose: Self::choose_speed,
            },
            enabled,
            cx,
        ))
    }

    fn choose_speed(&mut self, action: SpeedAction, cx: &mut Context<Self>) {
        self.setting_menu = None;
        let pending = self.confirm_speed.take();
        cx.notify();
        let (tier, confirmed) = match action {
            SpeedAction::Cancel => return,
            SpeedAction::Select(tier) => (tier, false),
            SpeedAction::Confirm(tier) if pending.as_ref() == Some(&tier) => (tier, true),
            SpeedAction::Confirm(_) => return,
        };
        if tier != chasm_model::STANDARD
            && !confirmed
            && !self
                .live_ref(cx)
                .is_some_and(|l| l.speed.confirmed.contains(&tier))
        {
            self.confirm_speed = Some(tier);
            self.setting_menu = Some(Setting::ConfirmSpeed);
            return;
        }
        let action = Action::SetSpeed {
            session: self.session,
            tier,
            confirmed,
        };
        self.hub.update(cx, |hub, _| hub.act(action));
    }

    fn setting_pill<A: Clone + 'static>(
        &self,
        pill: Pill<A>,
        enabled: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Pill {
            setting,
            glyph,
            label,
            note,
            tip: own_tip,
            choices,
            choose,
        } = pill;
        let steps = self.steps_modes();
        let steps_effort =
            setting == Setting::Effort && choices.len() > 1 && choices.iter().any(|c| c.checked);
        let (id, menu, heading, setting_tip) = match setting {
            Setting::Mode => (
                "agent-mode",
                mode::MENU,
                mode::HEADING,
                "How the agent works".to_owned(),
            ),
            Setting::Speed => (
                "agent-speed",
                speed_menu("agent-speed-menu"),
                if self.harness() == chasm_model::Harness::Claude {
                    "Speed"
                } else {
                    "Service tier"
                },
                "Speed for the next turn".to_owned(),
            ),
            Setting::ConfirmSpeed => (
                "agent-speed",
                speed_menu("confirm-agent-speed"),
                "Confirm speed",
                "Confirm speed".to_owned(),
            ),
            Setting::Effort => (
                "agent-effort",
                effort::MENU,
                effort::HEADING,
                "Reasoning effort for the next turn".to_owned(),
            ),
        };
        let pill = div()
            .id(id)
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S5)
            .h(style::height::H22)
            .px(style::space::S6)
            .rounded(style::radius::R5)
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .children(glyph)
            .child(label)
            .when(!choices.is_empty(), |p| {
                p.child(crate::icons::beside_text(
                    icon(Icon::ChevronDown, style::r(10.)).text_color(style::faint()),
                    style::ty::LABEL,
                    cx,
                ))
            })
            .when(enabled, |p| {
                p.tooltip_beside(move |_, cx| {
                    let mut tip = own_tip.clone().unwrap_or_else(|| setting_tip.clone());
                    if steps_effort {
                        for (command, label) in
                            [("increase-effort", "higher"), ("decrease-effort", "lower")]
                        {
                            if let Some(key) = crate::keymap::composer_shortcut(command, cx) {
                                tip.push_str(&format!(" · {key} {label}"));
                            }
                        }
                    }
                    if setting == Setting::Mode
                        && steps
                        && let Some(key) = crate::keymap::composer_shortcut("cycle-mode", cx)
                    {
                        tip.push_str(&format!(" · {key} cycles modes"));
                    }
                    let cmd = match setting {
                        Setting::Mode => Cmd::ChooseMode,
                        Setting::Effort => Cmd::ChooseEffort,
                        Setting::Speed | Setting::ConfirmSpeed => {
                            return crate::tooltip::text(tip, cx);
                        }
                    };
                    crate::tooltip::command(tip, cmd, cx)
                })
            });
        let picker = with_menu(
            pill,
            menu,
            enabled,
            self.setting_menu == Some(setting),
            || {
                std::iter::once(MenuItem::heading(heading))
                    .chain(choices)
                    .collect()
            },
            move |this: &mut Self, on, cx| match on {
                On::Toggle => {
                    this.setting_menu = match this.setting_menu {
                        Some(open) if open == setting => None,
                        _ => Some(setting),
                    };
                    cx.notify();
                }
                On::Dismiss => {
                    this.setting_menu = None;
                    this.confirm_speed = None;
                    cx.notify();
                }
                On::Choose(value) => choose(this, value, cx),
            },
            cx,
        );
        let note = note.map(|note| {
            div()
                .flex_none()
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child(note)
        });
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::space::S6)
            .child(picker)
            .children(note)
            .into_any_element()
    }

    fn auto_unavailable<'a>(&self, cx: &'a gpui::App) -> Option<&'a str> {
        if self.facts.as_ref()?.defaults.auto_disabled {
            return Some("Disabled by Claude settings");
        }
        let state = &self.live_ref(cx)?.state;
        let model = self.facts.as_ref()?.model.as_ref().or(state.model.as_ref());
        if state
            .auto_unsupported
            .iter()
            .any(|m| m == model.map_or("default", String::as_str))
        {
            return Some("Unavailable for this model");
        }
        state.auto_unavailable.as_ref().map(|r| r.reason.as_str())
    }

    /// Whether `cycle-mode` steps through the harness's modes: it has two to
    /// step between.
    fn steps_modes(&self) -> bool {
        self.facts
            .as_ref()
            .is_some_and(|f| mode_cycle(f.harness, false).len() >= 2)
    }

    /// Steps to the harness's next mode after the one the next turn uses,
    /// if it has modes; whether it does.
    pub(super) fn cycle_mode(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(facts) = &self.facts else {
            return false;
        };
        let cycle = mode_cycle(facts.harness, self.auto_unavailable(cx).is_some());
        if cycle.len() < 2 {
            return false;
        }
        if self.mode != super::Mode::Active
            || !self.hub.read(cx).state().can_act()
            || self.launching()
        {
            return true;
        }
        let view = self.mode_view(cx);
        let current =
            (view.next.or(view.now)).map_or(Some(AgentMode::Default), |m| AgentMode::parse(&m));
        // From a mode Chasm doesn't offer, or one out of the cycle, the
        // first is next.
        let at = current
            .and_then(|c| cycle.iter().position(|m| *m == c))
            .unwrap_or(cycle.len() - 1);
        let next = cycle[(at + 1) % cycle.len()];
        if Some(next) != current {
            self.set_agent_mode(next, cx);
        }
        true
    }

    /// Asks chasmd to put the agent in `mode` from its next turn.
    fn set_agent_mode(&mut self, mode: AgentMode, cx: &mut Context<Self>) {
        let running = self.run_alive(cx);
        let action = Action::SetMode {
            session: self.session,
            mode,
        };
        self.send_choice(Choice::Mode { mode, running }, action, cx);
    }

    /// Gives the agent the `effort` the user picked.
    pub(super) fn set_effort(&mut self, effort: String, cx: &mut Context<Self>) {
        self.choose_effort(effort, true, cx);
    }

    /// Asks chasmd to give the agent `effort` from its next turn, and new
    /// chats start with it if the user `picked` it.
    pub(super) fn choose_effort(&mut self, effort: String, picked: bool, cx: &mut Context<Self>) {
        let action = Action::SetEffort {
            session: self.session,
            effort: effort.clone(),
            picked,
        };
        self.send_choice(Choice::Effort(effort), action, cx);
    }

    /// Sends `action` for `choice`, which the pills show, and step on
    /// from, until chasmd answers it: an `Index` update from before chasmd
    /// took it doesn't take it back.
    pub(super) fn send_choice(&mut self, choice: Choice, action: Action, cx: &mut Context<Self>) {
        self.setting_menu = None;
        if let Some(facts) = &mut self.facts {
            choice.apply(facts);
        }
        let id = self.hub.update(cx, |hub, _| hub.act(action));
        self.unanswered.push((id, choice));
        cx.notify();
    }

    /// Whether a harness chosen for the session waits on chasmd, so its
    /// `Live` may still be the previous harness's.
    pub(super) fn harness_pending(&self) -> bool {
        (self.unanswered.iter()).any(|(_, c)| matches!(c, Choice::Harness { .. }))
    }

    /// `facts`, as the `Index` says them, with the choices chasmd hasn't
    /// answered over them.
    pub(super) fn unanswered_over(&self, facts: &mut super::facts::Facts) {
        for (_, choice) in &self.unanswered {
            choice.apply(facts);
        }
    }

    /// Notes the effort and mode the `Index` stops naming as the chat's
    /// facts become `next`: chasmd gave them to the agent, which reports
    /// them in `Live` only once it has taken them.
    pub(super) fn hand_over(&mut self, next: Option<&super::facts::Facts>, cx: &gpui::App) {
        let before = self.facts.as_ref();
        // Another harness's choices mean nothing to it, and a session that
        // never ran was given none.
        if before.map(|f| f.harness) != next.map(|f| f.harness) || next.is_some_and(|f| f.blank) {
            self.handed = Handed::default();
            return;
        }
        let live = self.live_ref(cx).map(|l| &l.state);
        let mode = |f: &super::facts::Facts| f.mode.map(|m| m.as_str().to_owned());
        self.handed.effort = handed(
            before.and_then(|f| f.effort.clone()),
            next.map(|f| f.effort.clone()),
            live.and_then(|l| l.effort.clone()),
            self.handed.effort.take(),
        );
        self.handed.mode = handed(
            before.and_then(mode),
            next.map(mode),
            live.and_then(|l| l.mode.clone()),
            self.handed.mode.take(),
        );
    }

    /// Lets go of a choice chasmd answered, showing what the `Index` says
    /// from then on, and says why it was refused, if it was.
    pub(super) fn choice_acked(&mut self, acked: &crate::sync::Acked, cx: &mut Context<Self>) {
        let Some(at) = self.unanswered.iter().position(|(id, _)| *id == acked.id) else {
            return;
        };
        let (_, choice) = self.unanswered.remove(at);
        // The agent's own commands are back.
        if matches!(choice, Choice::Harness { .. }) && !self.harness_pending() {
            self.commands_changed(cx);
        }
        if let chasm_protocol::ActResult::Rejected { reason } = &acked.result {
            let what = match choice {
                Choice::Harness { .. } => "the agent",
                Choice::Model(_) => "the model",
                Choice::Effort(_) => "the effort",
                Choice::Mode { .. } => "the mode",
            };
            let text = format!(
                "Couldn't change {what}: {}",
                crate::actions::draft::describe(reason)
            );
            let text = self.choice_refused(text);
            let session = self.session;
            self.actions
                .update(cx, |a, cx| a.set_notice(session, text, cx));
        }
        self.index_changed(cx);
        self.send_held(self.unanswered.is_empty(), cx);
    }
}

fn hub_of(
    host: &crate::hosts::HostId,
    cx: &gpui::App,
) -> Option<gpui::Entity<crate::sync::SyncHub>> {
    let reg = crate::hosts::HostRegistry::try_global(cx)?.read(cx);
    Some(reg.entry(host)?.hub().clone())
}

/// What a draft that goes to another machine starts with where nothing is
/// chosen: that machine's settings, not this one's.
#[derive(Default)]
pub(super) struct There {
    /// What was last asked of the machine it goes to; `None` for a draft
    /// that stays.
    asked: Option<AskedThere>,
    req: Option<chasm_protocol::FetchId>,
    /// `None` until the machine answers.
    starts: Option<StartsThere>,
}

#[derive(Clone, PartialEq)]
struct AskedThere {
    host: crate::hosts::HostId,
    project: chasm_protocol::ProjectId,
    /// The worktree it goes to, if it is there already.
    cwd: Option<String>,
    harness: chasm_model::Harness,
    model: Option<String>,
    /// Whether the machine could be asked.
    ready: bool,
}

impl AskedThere {
    fn what(&self, wait: bool) -> chasm_protocol::FetchReq {
        chasm_protocol::FetchReq::StartDefaults {
            project: self.project.clone(),
            cwd: self.cwd.clone(),
            harness: self.harness,
            model: self.model.clone(),
            wait,
        }
    }
}

struct StartsThere {
    defaults: StartDefaults,
    /// Its `agents.default_mode`.
    mode: Option<AgentMode>,
}

impl There {
    /// Makes `facts` say what the draft starts with there.
    pub(super) fn over(&self, facts: &mut super::facts::Facts) {
        let Some(asked) = self.asked.as_ref().filter(|a| a.harness == facts.harness) else {
            return;
        };
        let Some(starts) = &self.starts else {
            facts.defaults = StartDefaults::default();
            return;
        };
        facts.defaults = starts.defaults.clone();
        // One chosen for another model says nothing of this one's.
        if asked.model != facts.model {
            facts.defaults.listed_model = None;
            facts.defaults.effort = None;
        }
        // As chasmd there takes its default mode.
        let asks = facts.approvals == ApprovalMode::Ask;
        if let (None, Some(mode)) = (facts.mode, starts.mode)
            && !(asks && matches!(mode, AgentMode::Auto | AgentMode::Bypass))
        {
            Choice::Mode {
                mode,
                running: false,
            }
            .apply(facts);
        }
    }
}

/// The effort and mode the agent last reported, and the runs that did. A new
/// run says its own only some time after it starts, Claude's effort not
/// before its first turn, and until then the last run's show rather than the
/// defaults. An effort goes with its model.
#[derive(Default)]
pub(super) struct Reported {
    model: Option<String>,
    effort: Option<(chasm_model::RunSeq, String)>,
    mode: Option<(chasm_model::RunSeq, String)>,
}

impl Reported {
    /// Notes what the agent reports in `live`.
    pub(super) fn note(&mut self, live: &chasm_model::LiveState) {
        let run = match &live.run {
            RunState::NotStarted {} => return *self = Self::default(),
            RunState::Running { run } | RunState::Ended { run, .. } => *run,
        };
        if self.model != live.model {
            self.model.clone_from(&live.model);
            self.effort = None;
        }
        for (held, now) in [
            (&mut self.effort, &live.effort),
            (&mut self.mode, &live.mode),
        ] {
            match now {
                Some(now) => *held = Some((run, now.clone())),
                // Taken back by the run that reported it, it is gone.
                None => drop(held.take_if(|(by, _)| *by == run)),
            }
        }
    }

    fn effort(&self) -> Option<String> {
        self.effort.as_ref().map(|(_, effort)| effort.clone())
    }

    fn mode(&self) -> Option<String> {
        self.mode.as_ref().map(|(_, mode)| mode.clone())
    }
}

/// The effort and mode chasmd gave the agent that it hasn't reported yet.
///
/// The `Index` names a choice until chasmd gives it to the agent's run,
/// and the agent's `Live` state names it once the agent has taken it; in
/// between, which can be several frames, the pill would show the value
/// the agent reported before.
#[derive(Default)]
pub(super) struct Handed {
    effort: Option<Hand>,
    mode: Option<Hand>,
}

/// A choice given to the agent, and what the agent reported then.
struct Hand {
    value: String,
    reported: Option<String>,
}

impl Hand {
    /// The value given, while the agent still reports what it did then.
    fn shown(hand: Option<&Self>, reported: Option<&String>) -> Option<String> {
        hand.filter(|h| h.reported.as_ref() == reported)
            .map(|h| h.value.clone())
    }
}

/// What a setting's [`Hand`] becomes when the `Index` named `before` and
/// now names `next` (`None` with no session row), the agent reporting
/// `reported`: a choice it stopped naming is held while the agent
/// reports something else; a new choice lets go of the one held.
fn handed(
    before: Option<String>,
    next: Option<Option<String>>,
    reported: Option<String>,
    held: Option<Hand>,
) -> Option<Hand> {
    match (before, next?) {
        (_, Some(_)) => None,
        (Some(value), None) => {
            (reported.as_ref() != Some(&value)).then_some(Hand { value, reported })
        }
        (None, None) => held,
    }
}

/// The harness a never-run session starts, or an effort or mode chosen
/// for the agent's next turns.
#[derive(Clone, Debug)]
pub(super) enum Choice {
    /// `defaults`: what the harness starts with, as last known; `mode`:
    /// the one `agents.default_mode` starts it in, if any.
    Harness {
        harness: chasm_model::Harness,
        defaults: StartDefaults,
        mode: Option<AgentMode>,
    },
    Model(String),
    Effort(String),
    /// `running`: whether the agent ran when it was chosen.
    Mode {
        mode: AgentMode,
        running: bool,
    },
}

impl Choice {
    /// Makes `facts` say what they will once chasmd takes the choice.
    fn apply(&self, facts: &mut super::facts::Facts) {
        match self {
            // chasmd drops another harness's choices, and puts it in its
            // default mode, on the model and effort last picked for it.
            Self::Harness {
                harness,
                defaults,
                mode,
            } => {
                if facts.harness == *harness {
                    return;
                }
                facts.harness = *harness;
                // The user's last picks for it, which chasmd chooses.
                let picked = defaults.picked.clone().unwrap_or_default();
                facts.model = picked.model;
                facts.mode = None;
                facts.effort = picked.effort;
                facts.approvals = ApprovalMode::Skip;
                facts.run_approvals = None;
                facts.defaults = defaults.clone();
                if let Some(mode) = mode {
                    Self::Mode {
                        mode: *mode,
                        running: false,
                    }
                    .apply(facts);
                }
            }
            Self::Model(model) => facts.model = Some(model.clone()),
            Self::Effort(effort) => facts.effort = Some(effort.clone()),
            Self::Mode { mode, running } => {
                facts.mode = Some(*mode);
                if facts.caps().approvals_mode {
                    let next = match mode {
                        AgentMode::Bypass => ApprovalMode::Skip,
                        _ => ApprovalMode::Ask,
                    };
                    // A running agent keeps the one it launched with until
                    // chasmd restarts it.
                    if *running && facts.harness.approvals_require_restart() {
                        let ran = facts.run_approvals.unwrap_or(facts.approvals);
                        facts.run_approvals = (ran != next).then_some(ran);
                    }
                    facts.approvals = next;
                }
            }
        }
    }
}

/// The menu of the speeds, or of the question whether to take one.
fn speed_menu(id: &'static str) -> Menu {
    Menu {
        id,
        filter: None,
        described: None,
        below: false,
    }
}

/// A setting's pill: its value, the one to come, and the choices.
struct Pill<A> {
    setting: Setting,
    /// Drawn before the label.
    glyph: Option<gpui::Div>,
    label: String,
    /// What the next turn takes, as the note after the pill says it.
    note: Option<String>,
    /// The tooltip, in place of the setting's own.
    tip: Option<String>,
    choices: Vec<MenuItem<A>>,
    choose: fn(&mut ChatView, A, &mut Context<ChatView>),
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{asked, facts, live, session};
    use super::*;
    use chasm_model::Harness;
    use gpui::{TestAppContext, VisualTestContext};

    fn effort_actions(cx: &mut VisualTestContext) -> Vec<String> {
        cx.update(|_, cx| {
            crate::sync::SyncHub::global(cx)
                .read(cx)
                .acted()
                .iter()
                .filter_map(|(_, action)| match action {
                    Action::SetEffort {
                        session: id,
                        effort,
                        ..
                    } => {
                        assert_eq!(*id, session(1));
                        Some(effort.clone())
                    }
                    _ => None,
                })
                .collect()
        })
    }

    #[gpui::test]
    fn speed_requires_confirmation_even_when_the_provider_reports_fast(cx: &mut TestAppContext) {
        let mut snapshot = live(1, "");
        snapshot.state.speed = Some(chasm_model::SpeedReport {
            tier: "priority".into(),
            ..Default::default()
        });
        snapshot.state.models.push(chasm_model::ModelOption {
            description: None,
            resolved: None,
            id: "custom".into(),
            name: "Custom".into(),
            provider: None,
            default: true,
            efforts: vec![],
            default_effort: None,
            speeds: vec![chasm_model::SpeedTier {
                id: "priority".into(),
                name: "Fast".into(),
                description: "2x speed".into(),
            }],
        });
        let (chat, mut cx) = asked(cx, snapshot);
        let cx = &mut cx;
        chat.update(cx, |chat, cx| {
            let mut session = facts(Harness::Codex, "/".into());
            session.model = Some("unknown".into());
            chat.facts = Some(session.clone());
            assert!(chat.speed_label(cx).is_none());
            session.model = Some("custom".into());
            chat.facts = Some(session);
            assert_eq!(
                chat.speed_label(cx),
                Some(("Fast → Standard".into(), false))
            );
            chat.choose_speed(SpeedAction::Select("priority".into()), cx);
            assert_eq!(chat.setting_menu, Some(Setting::ConfirmSpeed));
            chat.choose_speed(SpeedAction::Cancel, cx);
            assert!(chat.setting_menu.is_none());
            chat.choose_speed(SpeedAction::Select("priority".into()), cx);
            chat.choose_speed(SpeedAction::Confirm("priority".into()), cx);
            let actions = chat.hub.read(cx).acted();
            let mut sent = actions
                .iter()
                .filter(|(_, a)| matches!(a, Action::SetSpeed { .. }));
            assert!(matches!(
                sent.next(),
                Some((_, Action::SetSpeed { confirmed: true, tier, .. })) if tier == "priority"
            ));
            assert!(sent.next().is_none());
        });
    }

    #[gpui::test]
    fn effort_keys_step_from_the_model_default_and_keep_the_selection(cx: &mut TestAppContext) {
        let mut snapshot = live(1, "keep this draft");
        snapshot.state.models.push(chasm_model::ModelOption {
            description: None,
            resolved: None,
            id: "custom".into(),
            name: "Custom".into(),
            provider: None,
            default: true,
            efforts: ["off", "some", "more", "most"].map(String::from).into(),
            default_effort: Some("some".into()),
            speeds: Vec::new(),
        });
        let (chat, mut cx) = asked(cx, snapshot);
        let cx = &mut cx;
        chat.update(cx, |chat, cx| {
            chat.facts = Some(facts(Harness::Codex, "/".into()));
            chat.editor.update(cx, |e, cx| e.select_range(5..9, cx));
            cx.notify();
        });
        cx.run_until_parked_with_frame();
        cx.simulate_keystrokes("alt-up alt-up alt-up");
        assert_eq!(effort_actions(cx), ["more", "most"]);
        cx.simulate_keystrokes("alt-down alt-down alt-down alt-down");
        assert_eq!(effort_actions(cx), ["more", "most", "more", "some", "off"]);
        cx.update(|window, cx| {
            let chat = chat.read(cx);
            assert_eq!(chat.effort_text(cx).unwrap().label, "Off effort");
            assert_eq!(chat.setting_menu, None);
            let editor = chat.editor.read(cx);
            assert!(editor.focus_handle(cx).is_focused(window));
            assert_eq!(editor.text(), "keep this draft");
            assert_eq!(editor.selected_range(), 5..9);
            window.focus(&chat.selection.focus_handle(cx), cx);
        });
        cx.run_until_parked_with_frame();
        cx.simulate_keystrokes("alt-up");
        assert_eq!(effort_actions(cx).len(), 5);
    }

    /// Session 1's `Index` row, a Claude agent in `/` on `effort`.
    pub(in crate::chat) fn indexed(effort: &str, title: &str) -> chasm_protocol::SessionSummary {
        chasm_protocol::SessionSummary {
            parent: None,
            role: Default::default(),
            run_of: None,
            profile: String::new(),
            harness: Harness::Claude,
            approvals: Default::default(),
            model: None,
            mode: None,
            effort: Some(effort.into()),
            defaults: None,
            run_approvals: None,
            id: session(1),
            cwd: "/".into(),
            project: None,
            worktree: None,
            title: Some(title.into()),
            status: chasm_protocol::SessionStatus::Idle {},
            clock: None,
            effective_attention: None,
            disposition: None,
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
            last_activity_ms: 0,
        }
    }

    /// chasmd's batch of `row` at `Index` delta `seq`, then the results
    /// `acks`.
    fn serve_index(
        cx: &mut VisualTestContext,
        seq: u64,
        row: chasm_protocol::SessionSummary,
        acks: Vec<(chasm_model::ActionId, chasm_protocol::ActResult)>,
    ) {
        serve_rows(cx, seq, vec![chasm_protocol::Row::Session(row)], acks);
    }

    /// chasmd's batch of `rows` at `Index` delta `seq`, then the results
    /// `acks`.
    fn serve_rows(
        cx: &mut VisualTestContext,
        seq: u64,
        rows: Vec<chasm_protocol::Row>,
        acks: Vec<(chasm_model::ActionId, chasm_protocol::ActResult)>,
    ) {
        use chasm_client::Event;
        use chasm_protocol::{Op, ServerMsg, SubId, Topic};
        let hub = cx.update(|_, cx| crate::sync::SyncHub::global(cx));
        let handle = hub.read_with(cx, |hub, _| hub.handle(&Topic::Index {}).unwrap());
        let mut events = vec![Event::Topic {
            handle,
            msg: ServerMsg::Delta {
                sub: SubId(99),
                seq,
                ops: rows.into_iter().map(|r| Op::Upsert(Box::new(r))).collect(),
            },
        }];
        events
            .extend((acks.into_iter()).map(|(action_id, result)| Event::Ack { action_id, result }));
        hub.update(cx, |hub, cx| hub.apply_events(events, cx));
        cx.run_until_parked_with_frame();
    }

    #[gpui::test]
    fn shift_tab_steps_through_agents_before_chasmd_answers(cx: &mut TestAppContext) {
        use chasm_protocol::{
            ActResult, Availability, DaemonPhase, DaemonRow, HarnessRow, Row, SessionStatus,
        };
        let (chat, mut cx) = asked(cx, live(1, ""));
        let cx = &mut cx;
        let blank = |harness: Harness| {
            let mut row = indexed("high", "a");
            row.harness = harness;
            row.status = SessionStatus::New {};
            // Each harness starts with what its own settings say.
            row.defaults = Some(StartDefaults {
                effort: Some(Preset::Fallback {
                    value: harness.as_str().into(),
                }),
                ..StartDefaults::default()
            });
            Row::Session(row)
        };
        let daemon = Row::Daemon(DaemonRow {
            phase: DaemonPhase::Ready {},
            harnesses: [Harness::Claude, Harness::Agy, Harness::Codex]
                .map(|harness| HarnessRow {
                    harness,
                    availability: Availability::Ready {},
                    sign_in: String::new(),
                })
                .to_vec(),
            usage: Vec::new(),
            plugin_problem: None,
            disk_full: false,
            profiles: Vec::new(),
        });
        serve_rows(cx, 1, vec![daemon, blank(Harness::Claude)], Vec::new());
        let shown = |cx: &mut VisualTestContext| {
            chat.read_with(cx, |chat, _| {
                let facts = chat.facts.as_ref().unwrap();
                (
                    facts.harness,
                    facts.effort.clone(),
                    facts.defaults.effort.clone(),
                )
            })
        };
        assert_eq!(shown(cx).0, Harness::Claude);
        let sent = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let hub = crate::sync::SyncHub::global(cx).read(cx);
                (hub.acted().iter())
                    .filter_map(|(id, a)| match a {
                        Action::SetHarness { harness, .. } => Some((*id, *harness)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        };

        // Each press steps on from the one before, shown at once.
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(shown(cx), (Harness::Agy, None, None));
        cx.simulate_keystrokes("shift-tab shift-tab");
        let fallback = |h: Harness| {
            Some(Preset::Fallback {
                value: h.as_str().into(),
            })
        };
        // Claude's defaults are known from before; Codex's aren't yet.
        assert_eq!(
            shown(cx),
            (Harness::Claude, None, fallback(Harness::Claude))
        );
        let sent = sent(cx);
        let harnesses: Vec<_> = sent.iter().map(|(_, h)| *h).collect();
        assert_eq!(harnesses, [Harness::Agy, Harness::Codex, Harness::Claude]);

        // Updates from before chasmd took the last leave it shown.
        serve_rows(cx, 2, vec![blank(Harness::Claude)], Vec::new());
        assert_eq!(shown(cx).0, Harness::Claude);
        let done = || ActResult::Done {
            created: None,
            draft_rev: None,
        };
        serve_rows(cx, 3, vec![blank(Harness::Agy)], vec![(sent[0].0, done())]);
        assert_eq!(shown(cx).0, Harness::Claude);
        serve_rows(
            cx,
            4,
            vec![blank(Harness::Codex)],
            vec![(sent[1].0, done())],
        );
        assert_eq!(
            shown(cx),
            (Harness::Claude, None, fallback(Harness::Claude))
        );
        serve_rows(
            cx,
            5,
            vec![blank(Harness::Claude)],
            vec![(sent[2].0, done())],
        );
        assert_eq!(shown(cx).0, Harness::Claude);
        assert!(chat.read_with(cx, |chat, _| chat.unanswered.is_empty()));
        // Codex's defaults, seen on the way, show from the next press on.
        cx.simulate_keystrokes("shift-tab shift-tab");
        assert_eq!(shown(cx), (Harness::Codex, None, fallback(Harness::Codex)));
    }

    #[gpui::test]
    fn shift_tab_never_cycles_mode_after_session_starts(cx: &mut TestAppContext) {
        let (chat, mut cx) = asked(cx, live(1, ""));
        let cx = &mut cx;
        serve_index(cx, 1, indexed("high", "a"), Vec::new());

        cx.simulate_keystrokes("shift-tab");
        chat.read_with(cx, |chat, cx| {
            assert_eq!(chat.mode_text(cx).unwrap().label, "Default mode");
        });
        let mode_actions = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                crate::sync::SyncHub::global(cx)
                    .read(cx)
                    .acted()
                    .iter()
                    .filter_map(|(_, a)| match a {
                        Action::SetMode { mode, .. } => Some(*mode),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert!(mode_actions(cx).is_empty());

        // `cycle-mode` still steps modes when invoked directly.
        cx.dispatch_action(super::super::composer::CycleMode);
        cx.run_until_parked_with_frame();
        assert_eq!(mode_actions(cx), [AgentMode::AcceptEdits]);
    }

    #[gpui::test]
    fn a_chosen_effort_shows_until_chasmd_answers_it(cx: &mut TestAppContext) {
        let (chat, mut cx) = asked(cx, live(1, ""));
        let cx = &mut cx;
        let label = |cx: &mut VisualTestContext| {
            chat.read_with(cx, |chat, cx| chat.effort_text(cx).unwrap().label)
        };
        let last_action = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let hub = crate::sync::SyncHub::global(cx).read(cx);
                hub.acted().last().unwrap().0
            })
        };
        let done = chasm_protocol::ActResult::Done {
            created: None,
            draft_rev: None,
        };
        serve_index(cx, 1, indexed("high", "a"), Vec::new());
        assert_eq!(label(cx), "High effort");

        chat.update(cx, |chat, cx| chat.set_effort("xhigh".into(), cx));
        cx.run_until_parked_with_frame();
        let chosen = last_action(cx);
        assert_eq!(label(cx), "Extra-high effort");
        // An update from before chasmd took the choice leaves it shown.
        serve_index(cx, 2, indexed("high", "b"), Vec::new());
        assert_eq!(label(cx), "Extra-high effort");
        serve_index(cx, 3, indexed("xhigh", "b"), vec![(chosen, done)]);
        assert_eq!(label(cx), "Extra-high effort");
        assert!(chat.read_with(cx, |chat, _| chat.unanswered.is_empty()));

        // A refused choice gives way to the Index's, and says why.
        chat.update(cx, |chat, cx| chat.set_effort("max".into(), cx));
        cx.run_until_parked_with_frame();
        let refused = last_action(cx);
        serve_index(cx, 4, indexed("xhigh", "c"), Vec::new());
        assert_eq!(label(cx), "Max effort");
        let rejected = chasm_protocol::ActResult::Rejected {
            reason: chasm_protocol::Rejection::Unsupported {},
        };
        serve_index(cx, 5, indexed("xhigh", "c"), vec![(refused, rejected)]);
        assert_eq!(label(cx), "Extra-high effort");
        let notice = cx.update(|_, cx| {
            crate::actions::Actions::global(cx)
                .read(cx)
                .notice(session(1))
                .map(str::to_owned)
        });
        assert!(notice.unwrap().starts_with("Couldn't change the effort"));
    }

    /// A resumed agent says its effort and mode some time after it starts:
    /// until then the last ones show, not the defaults.
    #[test]
    fn what_the_agent_reported_shows_until_its_next_run_tells() {
        use chasm_model::{LiveState, RunSeq};
        let state = |run, model: &str, effort: Option<&str>| LiveState {
            run: RunState::Running { run: RunSeq(run) },
            model: Some(model.to_owned()),
            effort: effort.map(str::to_owned),
            ..LiveState::default()
        };
        let mut reported = Reported::default();
        let mut shown = |state: LiveState| {
            reported.note(&state);
            reported.effort()
        };
        let high = Some("high".to_owned());
        assert_eq!(shown(state(1, "a", Some("high"))), high);
        assert_eq!(shown(state(2, "a", None)), high);
        // The mode may come before the effort.
        let mode = Some("plan".to_owned());
        assert_eq!(
            shown(LiveState {
                mode,
                ..state(2, "a", None)
            }),
            high
        );
        // Another model may take none.
        assert_eq!(shown(state(2, "b", None)), None);
        assert_eq!(shown(state(3, "b", Some("low"))), Some("low".to_owned()));
        // Taken back by the run that reported it.
        assert_eq!(shown(state(3, "b", None)), None);
    }

    #[test]
    fn a_harness_launched_to_skip_approvals_bypasses_permissions() {
        let s = |m: &str| Some(m.to_owned());
        let agent = |now: Option<String>, next: Option<String>| SettingView { now, next };
        let view = |now: Option<String>, next: Option<String>| SettingView { now, next };
        use ApprovalMode::{Ask, Skip};
        // Skipping, its own mode doesn't show; asking, it does.
        assert_eq!(
            launched_view(agent(s("plan"), None), None, Skip, None),
            view(s(BYPASS), None)
        );
        assert_eq!(
            launched_view(agent(s("plan"), None), None, Ask, None),
            view(s("plan"), None)
        );
        assert_eq!(
            launched_view(agent(None, None), None, Ask, None),
            view(s("default"), None)
        );
        // Restarting to ask, in the mode chosen; to skip, bypassing.
        assert_eq!(
            launched_view(agent(s("default"), None), s("plan"), Skip, Some(Ask)),
            view(s(BYPASS), s("plan"))
        );
        assert_eq!(
            launched_view(agent(s("default"), None), s(BYPASS), Skip, Some(Ask)),
            view(s(BYPASS), s("default"))
        );
        assert_eq!(
            launched_view(agent(s("plan"), s(BYPASS)), s(BYPASS), Ask, Some(Skip)),
            view(s("plan"), s(BYPASS))
        );
        // Asking, a change of its own mode is still to come.
        assert_eq!(
            launched_view(agent(s("default"), s("plan")), s("plan"), Ask, None),
            view(s("default"), s("plan"))
        );
    }

    fn running_turn() -> chasm_model::TurnState {
        chasm_model::TurnState::Running {
            turn: chasm_model::TurnId {
                run: chasm_model::RunSeq(1),
                n: 1,
            },
            cause: chasm_model::TurnCause::Prompt {
                action: None,
                message: None,
            },
            since_ms: 0,
            work: chasm_model::WorkClock::start(0),
        }
    }

    #[gpui::test]
    fn codex_approval_changes_take_effect_next_turn_without_a_restart(cx: &mut TestAppContext) {
        let mut snapshot = live(1, "");
        snapshot.state.run = chasm_model::RunState::Running {
            run: chasm_model::RunSeq(1),
        };
        snapshot.state.turn = running_turn();
        snapshot.state.mode = Some(BYPASS.into());
        let (chat, mut cx) = asked(cx, snapshot);
        let cx = &mut cx;
        chat.update(cx, |chat, cx| {
            chat.facts = Some(facts(Harness::Codex, "/".into()));
            chat.set_agent_mode(AgentMode::Default, cx);
            assert!(chat.restart_notice(cx).is_none());
            assert_eq!(
                chat.mode_state(cx).unwrap().pending,
                Some((AgentMode::Default, Takes::NextTurn))
            );
            assert!(chat.bypasses(cx));
            chat.set_agent_mode(AgentMode::Bypass, cx);
            assert_eq!(chat.mode_state(cx).unwrap().pending, None);
        });
    }

    #[gpui::test]
    fn idle_mode_change_shows_straight_away_while_restarting_shows_transition(
        cx: &mut TestAppContext,
    ) {
        let mut snapshot = live(1, "");
        snapshot.state.run = chasm_model::RunState::Running {
            run: chasm_model::RunSeq(1),
        };
        snapshot.state.mode = Some(BYPASS.into());
        let (chat, mut cx) = asked(cx, snapshot);
        chat.update(&mut cx, |chat, cx| {
            // Idle Claude takes a mode change immediately: no transition text.
            chat.facts = Some(facts(Harness::Claude, "/".into()));
            chat.set_agent_mode(AgentMode::Default, cx);
            let shown = chat.mode_state(cx).unwrap();
            assert_eq!(shown.text.label, "Default mode");
            assert_eq!(shown.text.note, None);
            assert_eq!(shown.pending, None);
            assert_eq!(chat.bypass_label(cx), None);
            assert!(!chat.bypasses(cx));

            // Idle Agy switching between bypass and asking restarts: transition shows.
            chat.unanswered.clear();
            chat.facts = Some(facts(Harness::Agy, "/".into()));
            chat.set_agent_mode(AgentMode::Default, cx);
            let shown = chat.mode_state(cx).unwrap();
            assert_eq!(shown.text.label, "Bypass → Default");
            assert_eq!(shown.text.note.as_deref(), Some("restarting"));
            assert_eq!(shown.pending, Some((AgentMode::Default, Takes::Restart)));
        });
    }

    #[gpui::test]
    fn mid_turn_mode_change_shows_transition(cx: &mut TestAppContext) {
        let mut snapshot = live(1, "");
        snapshot.state.run = chasm_model::RunState::Running {
            run: chasm_model::RunSeq(1),
        };
        snapshot.state.turn = running_turn();
        snapshot.state.mode = Some(BYPASS.into());
        let (chat, mut cx) = asked(cx, snapshot);
        chat.update(&mut cx, |chat, cx| {
            chat.facts = Some(facts(Harness::Claude, "/".into()));
            chat.set_agent_mode(AgentMode::Default, cx);
            let shown = chat.mode_state(cx).unwrap();
            assert_eq!(shown.text.label, "Bypass → Default");
            assert_eq!(shown.text.note.as_deref(), Some("switching now"));
            assert_eq!(shown.pending, Some((AgentMode::Default, Takes::Switching)));
        });
    }

    #[test]
    fn only_claude_cycles_through_bypass() {
        use AgentMode::*;
        assert_eq!(
            mode_cycle(Harness::Claude, false),
            [Default, AcceptEdits, Plan, Auto, Bypass]
        );
        assert_eq!(
            mode_cycle(Harness::Claude, true),
            [Default, AcceptEdits, Plan, Bypass]
        );
        assert_eq!(
            mode_cycle(Harness::Agy, false),
            [Default, AcceptEdits, Plan]
        );
        assert_eq!(
            mode_cycle(Harness::Codex, false),
            [Default, AcceptEdits, Auto]
        );
    }
}
