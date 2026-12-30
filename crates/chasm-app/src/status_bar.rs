//! The window's bottom bar: the connection to chasmd, how many sessions
//! there are, the focused worktree's pull request and how much of the user's
//! plan the agents' providers report used. [`BarState`] is derived from
//! the shell's inputs when they change; the bar draws only when it does.

pub(crate) mod agents;
pub mod bar;

use chasm_client::ConnState;
use chasm_config::UsageMeters;
use chasm_model::config::{BarEntry, BarLayout, BarPart, BarSide};
use chasm_model::{Harness, PlanSpan, PlanUsage, PlanWindow};
use chasm_protocol::{Account, DaemonPhase, HarnessUsage, PullRequest, WorktreeRef};
use chasm_ui::float::Floats as _;
use chasm_ui::tip::Beside as _;
use gpui::{
    App, AppContext, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    Render, Rgba, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div,
    prelude::FluentBuilder as _, px, relative,
};

pub use self::bar::StatusBar;
use crate::hosts::{HostId, Hosted};
use crate::sidebar::{self, SidebarModel};
use crate::style;
use crate::style::Typed as _;
use crate::sync::state::SyncState;
pub use chasm_app_chat::status_bar::{DISK_FULL, SETTLE, pieces, preview};

/// What the bar shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BarState {
    pub conn: Conn,
    /// The window has nothing to show yet, and says itself how the
    /// connection is.
    pub launching: bool,
    /// The channel, unless it is `stable` or a demo's (`scripts/demo-app`),
    /// which stays out of its screenshots.
    pub channel: Option<String>,
    /// The sidebar's agents; unknown until the index is.
    pub agents: Option<agents::Summary>,
    pub pr: Option<PullRequest>,
    /// The worktree shown, whose pull request that is.
    pub worktree: Option<Hosted<WorktreeRef>>,
    pub meters: Vec<Meter>,
    /// How the meters are drawn.
    pub usage_meters: UsageMeters,
    /// Why agents start without Chasm's Claude plugin.
    pub plugin_problem: Option<String>,
    pub disk_full: bool,
    /// What Chasm's processes use, once sampled.
    pub resources: Option<crate::resources::StatusItem>,
    /// The Processes popover is open, so the item's tooltip doesn't show.
    pub processes_open: bool,
    /// What the updater has to say.
    pub update: Option<crate::updates::Item>,
    /// What the config lists for the bar.
    pub layout: BarLayout,
}

/// Something of Chasm's own in the bar: a part the config can list, or a
/// problem that shows whatever it lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Own {
    Part(BarPart),
    /// Agents start without Chasm's skill.
    NoSkill,
    /// The disk is full.
    DiskFull,
}

impl Own {
    const ALL: [Self; 8] = [
        Self::Part(BarPart::Connection),
        Self::Part(BarPart::Agents),
        Self::Part(BarPart::Memory),
        Self::Part(BarPart::PullRequest),
        Self::Part(BarPart::Update),
        Self::Part(BarPart::Usage),
        Self::NoSkill,
        Self::DiskFull,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Part(part) => part.as_str(),
            Self::NoSkill => "no-skill",
            Self::DiskFull => "disk-full",
        }
    }

    fn part(self) -> Option<BarPart> {
        match self {
            Self::Part(part) => Some(part),
            Self::NoSkill | Self::DiskFull => None,
        }
    }

    /// The room beside its text in the shade it gets under the pointer.
    fn inset(self) -> gpui::Rems {
        match self {
            Self::Part(BarPart::Memory) => style::space::S5,
            Self::Part(BarPart::Update) => style::space::S7,
            _ => gpui::rems(0.),
        }
    }
}

/// What `entry` is called where the user reads of it.
pub fn label(entry: &BarEntry) -> String {
    let part = match entry {
        BarEntry::Program(file) => return chasm_protocol::item_name(file).to_owned(),
        BarEntry::Part(part) => part,
    };
    match part {
        BarPart::Connection => "Connection",
        BarPart::Agents => "Agents",
        BarPart::Memory => "Memory",
        BarPart::PullRequest => "Pull request",
        BarPart::Update => "Update",
        BarPart::Usage => "Usage",
    }
    .to_owned()
}

/// What one of [`Own`] shows.
#[derive(Clone, Debug, PartialEq)]
enum Shown {
    /// With the channel to name beside it.
    Connection(Conn, Option<String>),
    Agents(agents::Summary),
    /// Whether the Processes popover is open.
    Memory(crate::resources::StatusItem, bool),
    PullRequest(Box<(PullRequest, Hosted<WorktreeRef>)>),
    NoSkill(String),
    DiskFull,
    Update(crate::updates::Item),
    Usage(Vec<Meter>, UsageMeters),
}

/// Something with a place in the bar.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    Own(Own),
    /// The user's item of this program.
    Item(String),
}

impl BarState {
    /// What `own` shows now, if anything.
    fn shown(&self, own: Own) -> Option<Shown> {
        match own {
            Own::Part(BarPart::Connection) => {
                (!self.launching).then(|| Shown::Connection(self.conn, self.channel.clone()))
            }
            Own::Part(BarPart::Agents) => self.agents.map(Shown::Agents),
            Own::Part(BarPart::Memory) => {
                (self.resources.clone()).map(|item| Shown::Memory(item, self.processes_open))
            }
            Own::Part(BarPart::PullRequest) => {
                let of = self.pr.clone().zip(self.worktree.clone());
                of.map(|of| Shown::PullRequest(Box::new(of)))
            }
            Own::Part(BarPart::Update) => self.update.clone().map(Shown::Update),
            Own::Part(BarPart::Usage) => (!self.meters.is_empty())
                .then(|| Shown::Usage(self.meters.clone(), self.usage_meters)),
            Own::NoSkill => self.plugin_problem.clone().map(Shown::NoSkill),
            Own::DiskFull => self.disk_full.then_some(Shown::DiskFull),
        }
    }

    /// What has a place at the left of the bar and at its right, each from
    /// its left. A problem has one though the config lists none for it.
    fn slots(&self) -> [Vec<Slot>; 2] {
        let connection = BarEntry::Part(BarPart::Connection);
        let unlisted = self.conn.is_trouble() && !self.layout.has(&connection);
        let of = |entry: &BarEntry| match entry {
            BarEntry::Part(part) => Slot::Own(Own::Part(*part)),
            BarEntry::Program(file) => Slot::Item(file.clone()),
        };
        let left = (unlisted.then_some(&connection).into_iter())
            .chain(self.layout.side(BarSide::Left))
            .map(of)
            .chain([Slot::Own(Own::NoSkill), Slot::Own(Own::DiskFull)]);
        let right = self.layout.side(BarSide::Right).iter().map(of);
        [left.collect(), right.collect()]
    }
}

/// A click on the resources item, at `x`: the Processes popover.
pub struct OpenProcesses {
    pub x: gpui::Pixels,
}

/// A click on the update item: the update sheet.
pub struct OpenUpdate;

/// A click on an agent's plan usage: the usage page, at its tab.
pub struct OpenUsage(pub Harness);

/// The connection to chasmd, as the bar names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Conn {
    #[default]
    Connecting,
    /// chasmd taking actions.
    Connected,
    /// Welcomed, waiting for chasmd's state.
    Syncing,
    /// Connected while chasmd recovers its sessions: `done` of `total`,
    /// which is 0 until it has found them.
    Recovering { done: u64, total: u64 },
    /// Connected, but chasmd failed and takes no actions until restarted.
    Failed,
    /// Lost after it was up; the app tries again on its own.
    Reconnecting,
    /// Refused, or never reached.
    Unavailable,
    /// Refused by a newer chasmd: restarting the app reconnects.
    Superseded,
}

impl Conn {
    /// The connection as a whole. A view still waiting for its snapshot,
    /// as a chat has that was just opened or that a new connection
    /// subscribed again, doesn't count: that is the view's to say.
    pub fn of(state: &SyncState) -> Self {
        let up = match state.conn() {
            ConnState::Ready => true,
            ConnState::Synchronizing => state.settled(),
            _ => false,
        };
        match state.conn() {
            _ if up && state.daemon_ready() => Self::Connected,
            _ if up => match state.phase() {
                Some(&DaemonPhase::Recovering { done, total }) => Self::Recovering { done, total },
                _ => Self::Recovering { done: 0, total: 0 },
            },
            ConnState::Synchronizing => Self::Syncing,
            ConnState::Incompatible(_) if state.superseded() => Self::Superseded,
            ConnState::Incompatible(_) | ConnState::CrashLoop { .. } => Self::Unavailable,
            // Welcomed, before the state that says so.
            ConnState::Negotiating if state.welcomed() => Self::Syncing,
            _ if state.welcomed() => Self::Reconnecting,
            _ if state.error().is_none() => Self::Connecting,
            _ => Self::Unavailable,
        }
    }

    /// The state in plain words, then what it means for the user, if
    /// anything: shown quieter.
    fn label(self) -> (SharedString, Option<&'static str>) {
        let (state, note) = match self {
            Self::Connecting => ("Connecting to chasmd…", None),
            Self::Connected => ("chasmd connected", None),
            Self::Syncing => ("Syncing with chasmd…", Some("Read-only")),
            Self::Recovering { done, total } => {
                let line = crate::sync::state::recovering_line(done, total);
                return (line.into(), Some("Read-only"));
            }
            Self::Failed => ("chasmd failed", Some("Restart chasmd")),
            Self::Reconnecting => ("Reconnecting to chasmd…", Some("Read-only")),
            Self::Unavailable => ("chasmd unavailable", Some("Read-only")),
            Self::Superseded => ("Update installed", Some("Restart Chasm")),
        };
        (state.into(), note)
    }

    /// Whether something is wrong, which the bar says even if it isn't to
    /// say how the connection is.
    fn is_trouble(self) -> bool {
        !matches!(self, Self::Connecting | Self::Connected | Self::Syncing)
    }

    /// Whether the app is getting there on its own: a spinner, not a dot.
    fn pending(self) -> bool {
        matches!(
            self,
            Self::Connecting | Self::Syncing | Self::Recovering { .. } | Self::Reconnecting
        )
    }

    fn tone(self) -> Rgba {
        match self {
            Self::Connected => style::run(),
            Self::Superseded => style::accent(),
            Self::Connecting => style::faint(),
            Self::Syncing | Self::Recovering { .. } | Self::Reconnecting => style::wait(),
            Self::Failed | Self::Unavailable => style::fail(),
        }
    }
}

/// One provider's plan usage: its fullest window that hasn't reset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meter {
    pub harness: Harness,
    pub used_pct: u16,
    pub tone: Pace,
    /// Every window that hasn't reset, shortest first within each group.
    pub windows: Vec<PlanWindow>,
    /// The fullest window of each span the provider reports, shortest
    /// first: one bar each.
    pub levels: Vec<Level>,
    /// Who the usage is of, where known.
    pub account: Option<Account>,
    /// When the usage was observed.
    pub at_ms: i64,
}

/// How full a provider's windows of one span are: the fullest across its
/// groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Level {
    pub span: PlanSpan,
    pub used_pct: u16,
    pub tone: Pace,
}

/// How a window's use compares with the time gone of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Pace {
    Within,
    /// More used than the share of the window gone when it was reported.
    Ahead,
    /// 90% or more used.
    Near,
}

impl Pace {
    /// The pace of `w`, as reported at `at_ms`.
    fn of(w: &PlanWindow, at_ms: i64) -> Self {
        if w.used_pct >= 90 {
            return Self::Near;
        }
        let elapsed_pct = w.resets_at_ms.map(|resets| {
            let span = w.span.duration_ms();
            let gone = (at_ms - (resets - span)).clamp(0, span);
            gone * 100 / span
        });
        match elapsed_pct {
            Some(elapsed) if i64::from(w.used_pct) > elapsed => Self::Ahead,
            _ => Self::Within,
        }
    }

    pub(crate) fn color(self) -> Rgba {
        match self {
            Self::Within => style::text2(),
            Self::Ahead => style::wait(),
            Self::Near => style::fail(),
        }
    }

    /// A level bar's fill.
    pub(crate) fn fill(self) -> Rgba {
        match self {
            Self::Within => style::muted(),
            off => off.color(),
        }
    }
}

/// What the bar is derived from.
pub struct Inputs<'a> {
    pub sync: &'a SyncState,
    /// See [`BarState::launching`].
    pub launching: bool,
    pub channel: &'a str,
    /// The index as the sidebar has it; `None` until it is loaded.
    pub model: Option<&'a SidebarModel>,
    /// Those whose sessions it counts.
    pub machines: &'a [agents::Machine],
    /// The worktree the window shows.
    pub worktree: Option<&'a WorktreeRef>,
    pub usage: &'a [HarnessUsage],
    /// Why agents start without Chasm's Claude plugin, as chasmd says.
    pub plugin_problem: Option<&'a str>,
    /// The disk is full, as chasmd says.
    pub disk_full: bool,
    pub resources: Option<crate::resources::StatusItem>,
    pub processes_open: bool,
    /// `status_bar.usage.style`.
    pub usage_meters: UsageMeters,
    pub update: Option<crate::updates::Item>,
    pub layout: &'a BarLayout,
    pub now_ms: i64,
    /// The machine shown.
    pub host: &'a HostId,
}

pub fn derive(i: &Inputs) -> BarState {
    let pr = (i.model.zip(i.worktree)).and_then(|(model, w)| model.worktree_pr(w).cloned());
    let conn = match (Conn::of(i.sync), i.model.and_then(|m| m.daemon.as_ref())) {
        (Conn::Connected | Conn::Recovering { .. }, Some(DaemonPhase::Failed { .. })) => {
            Conn::Failed
        }
        (conn, _) => conn,
    };
    BarState {
        // A newer chasmd that refused the app says the update is installed.
        update: i.update.clone().filter(|_| conn != Conn::Superseded),
        conn,
        launching: i.launching,
        channel: channel_label(i.channel),
        agents: agents::Summary::of(i.machines),
        pr,
        worktree: i.worktree.map(|w| i.host.bind(w.clone())),
        meters: meters(i.usage, i.now_ms),
        usage_meters: i.usage_meters,
        plugin_problem: i.plugin_problem.map(str::to_owned),
        disk_full: i.disk_full,
        resources: i.resources.clone(),
        processes_open: i.processes_open,
        layout: i.layout.clone(),
    }
}

/// `channel` as the bar names it: not the usual one, nor a demo's.
pub fn channel_label(channel: &str) -> Option<String> {
    (channel != "stable" && !channel.starts_with("demo-")).then(|| channel.to_owned())
}

/// Whether a window's group is Antigravity's Gemini group.
pub(crate) fn is_gemini_group(group: Option<&str>) -> bool {
    group.is_some_and(|g| g.to_ascii_lowercase().contains("gemini"))
}

/// Each provider's meter, of the windows not reset by `now_ms`.
fn meters(usage: &[HarnessUsage], now_ms: i64) -> Vec<Meter> {
    usage
        .iter()
        .filter_map(|u| {
            let windows: Vec<PlanWindow> = current_windows(u, now_ms).cloned().collect();
            let gemini_only = u.harness == Harness::Agy
                && windows.iter().any(|w| is_gemini_group(w.group.as_deref()));
            let primary: Vec<&PlanWindow> = windows
                .iter()
                .filter(|w| !gemini_only || is_gemini_group(w.group.as_deref()))
                .collect();
            // The fullest; the shorter of two as full, then the faster pace.
            let fullness = |w: &&PlanWindow| {
                (
                    w.used_pct,
                    std::cmp::Reverse(w.span),
                    Pace::of(w, u.usage.at_ms),
                )
            };
            let top = primary.iter().copied().max_by_key(fullness)?;
            let levels = [PlanSpan::FiveHours, PlanSpan::SevenDays]
                .into_iter()
                .filter_map(|span| {
                    let w = (primary.iter().copied())
                        .filter(|w| w.span == span)
                        .max_by_key(fullness)?;
                    Some(Level {
                        span,
                        used_pct: w.used_pct,
                        tone: Pace::of(w, u.usage.at_ms),
                    })
                })
                .collect();
            Some(Meter {
                harness: u.harness,
                used_pct: top.used_pct,
                tone: Pace::of(top, u.usage.at_ms),
                levels,
                windows,
                account: u.account.clone(),
                at_ms: u.usage.at_ms,
            })
        })
        .collect()
}

/// When the next window of `usage` is over after `now_ms`, which changes
/// the meters.
pub fn next_reset(usage: &[HarnessUsage], now_ms: i64) -> Option<i64> {
    (usage.iter())
        .flat_map(|u| u.usage.windows.iter().map(|w| w.ends_ms(u.usage.at_ms)))
        .filter(|&r| r > now_ms)
        .min()
}

/// One of [`Own`] in the bar.
struct PartView {
    shown: Shown,
}

impl gpui::EventEmitter<OpenProcesses> for PartView {}
impl gpui::EventEmitter<OpenUpdate> for PartView {}
impl gpui::EventEmitter<OpenUsage> for PartView {}

impl PartView {
    fn new(shown: Shown, cx: &mut Context<Self>) -> Self {
        style::observe_theme_colors(cx).detach();
        Self { shown }
    }

    fn show(&mut self, shown: Shown, cx: &mut Context<Self>) {
        if self.shown != shown {
            self.shown = shown;
            cx.notify();
        }
    }
}

impl Render for PartView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        tests::RENDERS.with(|n| n.set(n.get() + 1));
        let part = div()
            .flex_none()
            .flex()
            .items_center()
            .text_color(style::faint())
            .ty(style::ty::CAPTION)
            .whitespace_nowrap();
        match &self.shown {
            Shown::Connection(conn, channel) => {
                part.child(connection(*conn, channel.as_deref(), cx))
            }
            Shown::Agents(summary) => part.child(agents::item(*summary)),
            Shown::Memory(item, open) => part.child(resources_item(item, *open, cx)),
            Shown::PullRequest(pr) => part
                .gap(style::space::S5)
                .child("PR")
                .child(sidebar::pr_badge("status-pr", &pr.0, false, pr.1.clone())),
            Shown::NoSkill(problem) => {
                let tip = SharedString::from(format!(
                    "Agents start without Chasm's skill, so they don't know the \
                     Chasm command: {problem}"
                ));
                part.child(
                    div()
                        .id("plugin-problem")
                        .text_color(style::wait())
                        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
                        .child("No chasm skill"),
                )
            }
            Shown::DiskFull => part.child(
                div()
                    .id("disk-full")
                    .text_color(style::fail())
                    .tooltip_beside(|_, cx| crate::tooltip::text(DISK_FULL, cx))
                    .child("Disk full"),
            ),
            Shown::Update(item) => part.child(update_item(item, cx)),
            Shown::Usage(meters, bars) => {
                let meters: Vec<_> = (meters.iter())
                    .map(|m| meter_view(m, *bars, cx).into_any_element())
                    .collect();
                part.gap(style::space::S12).children(meters)
            }
        }
    }
}

/// How the app is connected to chasmd, and the channel it runs on.
fn connection(conn: Conn, channel: Option<&str>, cx: &App) -> Div {
    let (state, note) = conn.label();
    let glyph = if conn.pending() {
        crate::icons::status_icon(
            crate::icons::Icon::StatusRunning,
            style::icon::I10,
            conn.tone(),
        )
    } else {
        div()
            .size(style::r(7.))
            .rounded_full()
            .bg(conn.tone())
            .into_any_element()
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S7)
        // The dot and the spinner share a box, so the words stay put.
        .child(crate::icons::beside_text(
            div()
                .size(style::icon::I10)
                .flex()
                .items_center()
                .justify_center()
                .child(glyph),
            style::ty::CAPTION,
            cx,
        ))
        .child(
            div()
                .text_color(match conn {
                    Conn::Connected => style::muted(),
                    other => other.tone(),
                })
                .child(state),
        )
        .children(note)
        .children(channel.map(channel_tag))
}

/// The app, service and tracked work share one entry. The warning belongs
/// to the host, so only the icon changes under pressure.
fn resources_item(
    item: &crate::resources::StatusItem,
    open: bool,
    cx: &mut Context<PartView>,
) -> impl IntoElement {
    use crate::icons::Icon;
    use chasm_protocol::MemoryPressure;
    let (glyph, color) = match item.pressure {
        Some(MemoryPressure::Elevated {}) => (Icon::Warn, style::wait()),
        Some(MemoryPressure::Critical {}) => (Icon::Warn, style::fail()),
        _ => (Icon::Memory, style::muted()),
    };
    div()
        .id("resources")
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S5)
        .px(style::space::S5)
        .h(style::r(20.))
        .rounded(style::radius::R4)
        .cursor_pointer()
        .hover(|s| s.bg(style::hover()))
        .when(!open, |d| {
            let host = item.host.clone();
            d.tooltip_beside(move |_, cx| {
                let shortcut = crate::keymap::shortcut(crate::prefix::Cmd::ShowProcesses, cx);
                let latest = crate::resources::Latest::for_host(&host, cx);
                let model = latest.map(|l| l.model.clone()).unwrap_or_default();
                let snapshot = latest.and_then(|l| l.jobs.clone());
                let memory = latest.map(|l| l.memory).unwrap_or_default();
                match snapshot {
                    Some(snapshot) => cx
                        .new(|cx| crate::resources::view::StatusTip {
                            machine: crate::resources::view::machine_name(&host, cx),
                            snapshot,
                            model,
                            memory,
                            shortcut,
                            opened: std::time::Instant::now(),
                        })
                        .into(),
                    None => crate::tooltip::keyed("Not sampled yet", shortcut, cx),
                }
            })
        })
        .on_click(cx.listener(|_, e: &gpui::ClickEvent, _, cx| {
            cx.emit(OpenProcesses { x: e.position().x })
        }))
        .child(pieces::icon(glyph, style::icon::I13, color))
        .child(pieces::label(item.total.clone(), style::text2()))
}

/// The updater's item.
fn update_item(item: &crate::updates::Item, cx: &mut Context<PartView>) -> impl IntoElement {
    use crate::updates::{Glyph, Tone};
    let (color, hover_bg, hover_fg) = match item.tone {
        Tone::Accent => (
            style::accent(),
            style::mix(style::accent(), 0.14, style::panel()),
            style::accent(),
        ),
        Tone::Seen => (style::muted(), style::hover(), style::text()),
        Tone::Quiet => (style::faint(), style::hover(), style::text()),
        Tone::Wait => (
            style::wait(),
            style::mix(style::wait(), 0.12, style::panel()),
            style::wait(),
        ),
        Tone::Fail => (
            style::fail(),
            style::mix(style::fail(), 0.12, style::panel()),
            style::fail(),
        ),
    };
    let glyph = match item.glyph {
        Glyph::Update => crate::updates::sheet::item_icon(color).into_any_element(),
        Glyph::Spinner => {
            crate::icons::status_icon(crate::icons::Icon::StatusRunning, style::icon::I10, color)
        }
        Glyph::Bar(share) => {
            crate::updates::sheet::bar(34., share, style::muted()).into_any_element()
        }
    };
    let tip = item.tip.clone();
    div()
        .id("update-item")
        .relative()
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S6)
        .px(style::space::S7)
        .h(style::height::H18)
        .rounded(style::radius::R4)
        .text_color(color)
        .when(item.opens, |d| {
            d.cursor_pointer()
                .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                .on_click(cx.listener(|_, _: &gpui::ClickEvent, _, cx| cx.emit(OpenUpdate)))
        })
        .when_some(tip, |d, tip| {
            d.tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        })
        .child(glyph)
        .child(item.label.clone())
        .children(crate::dev_control::maybe_target(|| "update-item"))
}

/// The channel the app runs on, a quiet tag beside the connection state,
/// whole however long its name: windows of channels side by side tell
/// apart by it.
fn channel_tag(channel: &str) -> Stateful<Div> {
    let tip = SharedString::from(format!("Running on the {channel} channel"));
    div()
        .id("status-channel")
        .flex_none()
        .px(style::r(5.))
        .rounded(style::radius::R4)
        .bg(style::wash())
        .text_color(style::muted())
        .ty(style::ty::MICRO.mono())
        .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
        .child(SharedString::from(channel.to_owned()))
}

fn sep() -> Div {
    div()
        .flex_none()
        .w(style::border::HAIRLINE)
        .h(style::r(11.))
        .bg(style::border())
}

/// A provider's mark and a bar for each span it reports, the shorter
/// first: so a provider with one window has one bar.
fn meter_view(
    m: &Meter,
    bars: UsageMeters,
    cx: &mut Context<PartView>,
) -> impl IntoElement + use<> {
    let harness = m.harness;
    let name = crate::harness::short_name(m.harness);
    let windows = m.windows.clone();
    let account = m.account.clone();
    let at_ms = m.at_ms;
    div()
        .id(SharedString::from(format!("usage-{name}")))
        .flex_none()
        .flex()
        .items_center()
        .gap(style::space::S6)
        .cursor_pointer()
        .children(crate::dev_control::maybe_target(|| {
            format!("usage-meter-{name}")
        }))
        .on_click(cx.listener(move |_, _: &gpui::ClickEvent, _, cx| cx.emit(OpenUsage(harness))))
        // Built when shown, so each window's pace is current.
        .tooltip_beside(move |_, cx| {
            let tip = UsageTip {
                name,
                windows: windows.clone(),
                account: account.clone(),
                at_ms,
                now: crate::sidebar::local_now(),
                opened: std::time::Instant::now(),
            };
            cx.new(|_| tip).into()
        })
        .child(crate::harness::mark(
            m.harness,
            style::icon::I12,
            style::faint(),
            0.8,
        ))
        .child(match bars {
            UsageMeters::Stacked => div()
                .w(style::r(34.))
                .flex()
                .flex_col()
                .gap(style::space::S2)
                .children(
                    (m.levels.iter())
                        .map(|l| pieces::meter(share(l), l.tone.fill()).h(style::r(3.))),
                ),
            UsageMeters::Columns => {
                div()
                    .flex()
                    .gap(style::space::S2)
                    .children(m.levels.iter().map(|l| {
                        pieces::upright_meter(share(l), l.tone.fill())
                            .w(style::r(4.))
                            .h(style::r(13.))
                    }))
            }
        })
        // The figure is the window furthest off its pace, the fullest of
        // those, in the colour its bar has too: so no bar is tinted
        // without its figure. Its box holds two digits, so the meters
        // keep their places as figures change.
        .children(
            (m.levels.iter())
                .max_by_key(|l| (l.tone, l.used_pct))
                .filter(|_| bars == UsageMeters::Stacked)
                .map(|l| {
                    let number = l.used_pct.to_string();
                    pieces::percentage(number, style::ty::CAPTION, l.tone.color(), cx)
                        .min_w(style::r(pieces::PERCENT_ROOM))
                }),
        )
}

/// The share of its bar that `level` fills.
fn share(level: &Level) -> f32 {
    f32::from(level.used_pct.min(100)) / 100.
}

/// A provider's plan usage (`.utip`): who it is of, how long ago it was
/// observed once that is long, each window's use, a bar whose tick marks
/// how much of the window has passed, and how it ends at this pace.
struct UsageTip {
    name: &'static str,
    windows: Vec<PlanWindow>,
    account: Option<Account>,
    /// When the usage was observed.
    at_ms: i64,
    now: chrono::DateTime<chrono::Local>,
    opened: std::time::Instant,
}

impl Render for UsageTip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tick = || {
            div()
                .w(style::r(2.))
                .rounded(style::radius::R1)
                .bg(style::strong())
        };
        let grouped = self.windows.iter().any(|w| w.group.is_some());
        let has_ticks = self.windows.iter().any(|w| w.resets_at_ms.is_some());
        let tip = div()
            .opacity(chasm_ui::fade::fade_in(self.opened, window))
            .w(style::r(290.))
            .flex()
            .flex_col()
            .gap(style::space::S12)
            .pt(style::space::S10)
            .px(style::space::S12)
            .pb(style::r(11.))
            .rounded(style::radius::R8)
            .border_1()
            .border_color(style::edge())
            .bg(style::panel2())
            .shadow(vec![chasm_ui::shadow(style::shadow().into(), 12., 32., 0.)])
            .floats()
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S2)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .debug_selector(|| "usage-tip-head".to_owned())
                            .child(
                                div()
                                    .debug_selector(|| "usage-tip-name".to_owned())
                                    .text_color(style::strong())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.name),
                            )
                            .children(updated(self.at_ms, self.now.timestamp_millis()).map(
                                |updated| {
                                    div()
                                        .debug_selector(|| "usage-tip-age".to_owned())
                                        .ty_beside(style::ty::CAPTION, style::ty::LABEL, cx)
                                        .text_color(style::faint())
                                        .child(updated)
                                },
                            )),
                    )
                    .children(self.account.as_ref().map(account_line)),
            );
        let tip = if grouped {
            let mut groups: Vec<(Option<&str>, Vec<&PlanWindow>)> = Vec::new();
            for w in &self.windows {
                let name = w.group.as_deref();
                if let Some((_, list)) = groups.iter_mut().find(|(g, _)| *g == name) {
                    list.push(w);
                } else {
                    groups.push((name, vec![w]));
                }
            }
            tip.children(groups.into_iter().enumerate().map(|(ix, (name, list))| {
                div()
                    .flex()
                    .flex_col()
                    .gap(style::space::S10)
                    .when(ix > 0, |d| {
                        d.pt(style::space::S10)
                            .border_t_1()
                            .border_color(style::border())
                    })
                    .children(name.map(|name| {
                        div()
                            .ty(style::ty::CAPTION)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(style::text2())
                            .child(SharedString::from(name.to_owned()))
                    }))
                    .children(
                        list.into_iter()
                            .map(|w| window_row(w, self.at_ms, self.now, tick, cx)),
                    )
            }))
        } else {
            tip.children(
                self.windows
                    .iter()
                    .map(|w| window_row(w, self.at_ms, self.now, tick, cx)),
            )
        };
        tip.when(has_ticks, |d| {
            d.child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::space::S7)
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(tick().h(style::r(9.)))
                    .child("time passed in the window"),
            )
        })
        .child(
            div()
                .ty(style::ty::CAPTION)
                .text_color(style::faint())
                .child("Click to see what used it"),
        )
    }
}

/// How long before `now_ms` usage was observed, in words; `None` while it
/// is current.
fn updated(at_ms: i64, now_ms: i64) -> Option<String> {
    PlanUsage::is_old(at_ms, now_ms)
        .then(|| format!("updated {} ago", crate::sidebar::ago(at_ms, now_ms)))
}

/// Who a [`UsageTip`]'s usage is of: the email, cut in its middle to keep
/// the domain when long, then the plan.
fn account_line(account: &Account) -> Div {
    div()
        .flex()
        .gap(style::space::S6)
        .ty(style::ty::CAPTION)
        .text_color(style::text2())
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis_middle()
                .child(SharedString::from(account.email.clone())),
        )
        .children(account.plan.as_ref().map(|plan| {
            div()
                .flex_none()
                .text_color(style::faint())
                .child(SharedString::from(plan.clone()))
        }))
}

/// How a window ends if its use goes on at its pace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Projection {
    /// Its allowance is already gone.
    UsedUp,
    /// Its allowance is spent at this time, before its reset.
    RunsOut(i64),
    /// This percentage of its allowance is left at its reset.
    Left(i64),
}

impl Projection {
    /// How `w`, as reported at `at_ms`, ends; `None` without a reset time
    /// while allowance remains, or when by `now_ms` the report is too old
    /// to go by.
    fn of(w: &PlanWindow, at_ms: i64, now_ms: i64) -> Option<Self> {
        if w.used_pct >= 100 {
            return Some(Self::UsedUp);
        }
        let resets = w.resets_at_ms?;
        if PlanUsage::is_old(at_ms, now_ms) {
            return None;
        }
        let used = i64::from(w.used_pct);
        let span = w.span.duration_ms();
        let elapsed = (at_ms - (resets - span)).clamp(0, span);
        if used > elapsed * 100 / span {
            return Some(Self::RunsOut(resets - span + elapsed * 100 / used));
        }
        let at_reset = (used * span + elapsed / 2)
            .checked_div(elapsed)
            .unwrap_or(0);
        Some(Self::Left(100 - at_reset.min(100)))
    }
}

/// Where a window stands.
pub(crate) struct Standing {
    pub used: u32,
    /// How much of it has passed, in percent.
    pub gone: Option<u32>,
    pub pace: Pace,
    /// When its allowance runs out at its pace, or that it is used up.
    pub runs_out: Option<String>,
    /// The rest of the line about its end.
    pub end: Option<String>,
}

impl Standing {
    /// Of `w`, as reported at `at_ms`, at `now`.
    pub fn of(w: &PlanWindow, at_ms: i64, now: chrono::DateTime<chrono::Local>) -> Self {
        let at: fn(&chrono::DateTime<chrono::Local>) -> String = match w.span {
            PlanSpan::FiveHours => |t| t.format("%-H:%M").to_string(),
            PlanSpan::SevenDays => |t| t.format("%a %-H:%M").to_string(),
        };
        let span = w.span.duration_ms();
        let now_ms = now.timestamp_millis();
        let reset = w.resets_at_ms.map(|r| r.max(now_ms));
        let when = |ms: i64| at(&(now + chrono::Duration::milliseconds(ms - now_ms)));
        let (runs_out, end) = match (reset, Projection::of(w, at_ms, now_ms)) {
            (Some(r), Some(Projection::UsedUp)) => (
                Some("Used up".to_owned()),
                Some(format!("resets {}", when(r))),
            ),
            (None, Some(Projection::UsedUp)) => (Some("Used up".to_owned()), None),
            (None, _) => (None, None),
            (Some(r), Some(Projection::RunsOut(out))) => (
                Some(format!("Runs out ~{}", when(out))),
                Some(format!("resets {}", when(r))),
            ),
            (Some(r), Some(Projection::Left(left))) => {
                (None, Some(format!("~{left}% left at reset · {}", when(r))))
            }
            (Some(r), None) => (None, Some(format!("Resets {}", when(r)))),
        };
        Self {
            used: u32::from(w.used_pct),
            gone: reset.map(|r| ((span - (r - now_ms)).clamp(0, span) * 100 / span) as u32),
            pace: Pace::of(w, at_ms),
            runs_out,
            end,
        }
    }

    /// The line about its end.
    pub fn foot(&self) -> Option<Div> {
        let foot = div()
            .flex()
            .ty(style::ty::CAPTION)
            .text_color(style::faint())
            .whitespace_nowrap();
        match (self.runs_out.clone(), self.end.clone()) {
            (Some(out), Some(end)) => Some(
                foot.child(div().text_color(self.pace.color()).child(out))
                    .child(format!("\u{a0}· {end}")),
            ),
            (Some(out), None) => Some(foot.child(div().text_color(self.pace.color()).child(out))),
            (None, Some(end)) => Some(foot.child(end)),
            (None, None) => None,
        }
    }
}

/// `usage`'s windows not reset by `now_ms`.
pub(crate) fn current_windows(
    usage: &HarnessUsage,
    now_ms: i64,
) -> impl Iterator<Item = &PlanWindow> {
    (usage.usage.windows.iter()).filter(move |w| w.ends_ms(usage.usage.at_ms) > now_ms)
}

/// One window of a [`UsageTip`], as reported at `at_ms`, at `now`.
fn window_row(
    w: &PlanWindow,
    at_ms: i64,
    now: chrono::DateTime<chrono::Local>,
    tick: impl Fn() -> Div,
    cx: &App,
) -> Div {
    let name = match w.span {
        PlanSpan::FiveHours => "5-hour window",
        PlanSpan::SevenDays => "Weekly",
    };
    let standing = Standing::of(w, at_ms, now);
    let (used, gone) = (standing.used, standing.gone);
    let level = match standing.pace {
        Pace::Within => style::text(),
        off => off.color(),
    };
    let foot = standing.foot();
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(name)
                .child(
                    div()
                        .flex()
                        .items_center()
                        // The tip's text is LABEL.
                        .ty_beside(style::ty::UI.mono(), style::ty::LABEL, cx)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(level)
                        .child(used.to_string())
                        .child(
                            div()
                                .ty_beside(style::ty::CAPTION, style::ty::UI.mono(), cx)
                                .text_color(style::faint())
                                .font_weight(FontWeight::NORMAL)
                                .child("%"),
                        ),
                ),
        )
        .child(
            div()
                .relative()
                .h(style::r(5.))
                .my(style::space::S5)
                .rounded(style::radius::R3)
                .bg(style::wash())
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left_0()
                        .w(relative(used.min(100) as f32 / 100.))
                        .rounded(style::radius::R3)
                        .bg(if level == style::text() {
                            style::muted()
                        } else {
                            level
                        }),
                )
                .children(gone.map(|g| {
                    tick()
                        .absolute()
                        .top(style::r(-3.))
                        .h(style::r(11.))
                        .left(relative(g as f32 / 100.))
                        .ml(px(-1.))
                })),
        )
        .children(foot)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use chasm_client::{Event, Incompatible};
    use chasm_model::{PlanSpan, PlanUsage};
    use chasm_protocol::Refusal;

    use super::*;
    use crate::fixtures::welcome;

    thread_local! {
        /// How many times something of Chasm's own in a status bar rendered
        /// on this thread.
        pub static RENDERS: Cell<usize> = const { Cell::new(0) };
    }

    const HOUR: i64 = 3_600_000;

    fn window(span: PlanSpan, used_pct: u16, resets_at_ms: i64) -> PlanWindow {
        PlanWindow {
            span,
            used_pct,
            resets_at_ms: Some(resets_at_ms),
            group: None,
        }
    }

    fn claude(at_ms: i64, windows: Vec<PlanWindow>) -> HarnessUsage {
        HarnessUsage {
            harness: Harness::Claude,
            usage: PlanUsage { at_ms, windows },
            account: None,
        }
    }

    #[test]
    fn the_connection_reads_connected_only_while_the_app_can_act() {
        let mut sync = SyncState::default();
        assert_eq!(Conn::of(&sync), Conn::Connecting);
        sync.apply(Event::State(ConnState::Connecting));
        assert_eq!(Conn::of(&sync), Conn::Connecting);
        sync.apply(welcome(DaemonPhase::Ready {}));
        sync.apply(Event::State(ConnState::Ready));
        assert_eq!(Conn::of(&sync), Conn::Connected);

        sync.apply(Event::State(ConnState::Disconnected));
        assert_eq!(Conn::of(&sync), Conn::Reconnecting);
        sync.apply(Event::State(ConnState::Connecting));
        assert_eq!(Conn::of(&sync), Conn::Reconnecting);
        sync.apply(Event::State(ConnState::Synchronizing));
        assert_eq!(Conn::of(&sync), Conn::Syncing);

        sync.apply(Event::State(ConnState::Incompatible(
            Incompatible::Refused(Refusal::UiLocked {}),
        )));
        assert_eq!(Conn::of(&sync), Conn::Unavailable);
    }

    #[test]
    fn a_chat_still_syncing_leaves_the_connection_connected() {
        use chasm_client::TopicHandle;
        use chasm_protocol::{ServerMsg, SubId, Topic, TopicSnapshot};
        let mut sync = SyncState::default();
        let topics = [
            (1, Topic::Index {}),
            (2, Topic::Workspace {}),
            (3, Topic::Jobs {}),
        ];
        for (n, topic) in topics {
            sync.store_mut().track(TopicHandle(n), topic);
        }
        sync.apply(welcome(DaemonPhase::Ready {}));
        sync.apply(Event::State(ConnState::Synchronizing));
        let bodies = [
            TopicSnapshot::Index { rows: Vec::new() },
            TopicSnapshot::Workspace {
                sidebar_projects: Vec::new(),
                profile: None,
                ui_state: None,
                display: None,
                config: None,
                rows: Vec::new(),
            },
        ];
        for (n, body) in (1..).zip(bodies) {
            assert_eq!(Conn::of(&sync), Conn::Syncing);
            let (handle, sub) = (TopicHandle(n), SubId(n));
            sync.apply(Event::Resubscribed { handle, sub });
            let msg = ServerMsg::Snapshot { sub, seq: 0, body };
            sync.apply(Event::Topic { handle, msg });
        }
        assert_eq!(Conn::of(&sync), Conn::Connected);
        assert!(!sync.connected() && !sync.can_act(), "no action goes early");
    }

    #[test]
    fn a_full_disk_has_a_place_whatever_the_layout() {
        let sync = SyncState::default();
        let state = |disk_full| {
            derive(&Inputs {
                sync: &sync,
                launching: false,
                channel: "stable",
                model: None,
                machines: &[],
                worktree: None,
                usage: &[],
                plugin_problem: None,
                disk_full,
                resources: None,
                processes_open: false,
                usage_meters: Default::default(),
                update: None,
                layout: &BarLayout::default(),
                now_ms: 0,
                host: &HostId::Local,
            })
        };
        let full = state(true);
        assert_eq!(full.shown(Own::DiskFull), Some(Shown::DiskFull));
        assert!(full.slots()[0].contains(&Slot::Own(Own::DiskFull)));
        assert_eq!(state(false).shown(Own::DiskFull), None);
    }

    #[test]
    fn a_meter_shows_the_fullest_window_not_yet_reset() {
        let now = 100 * HOUR;
        // Reported an hour ago, with two of five hours gone: 62% is ahead.
        let usage = [claude(
            now - HOUR,
            vec![
                window(PlanSpan::FiveHours, 62, now + 2 * HOUR),
                window(PlanSpan::SevenDays, 18, now + 100 * HOUR),
            ],
        )];
        let shown = meters(&usage, now);
        assert_eq!(shown.len(), 1);
        assert_eq!((shown[0].used_pct, shown[0].tone), (62, Pace::Ahead));
        assert_eq!(shown[0].windows.len(), 2);

        // Once the five-hour window resets, the weekly one is left, used
        // more slowly than its time goes.
        let later = meters(&usage, now + 2 * HOUR);
        assert_eq!((later[0].used_pct, later[0].tone), (18, Pace::Within));
        assert_eq!(next_reset(&usage, now), Some(now + 2 * HOUR));
        assert_eq!(next_reset(&usage, now + 2 * HOUR), Some(now + 100 * HOUR));

        // Every window reset: no meter.
        assert!(meters(&usage, now + 100 * HOUR).is_empty());
        assert_eq!(next_reset(&usage, now + 100 * HOUR), None);
    }

    #[test]
    fn a_meter_is_near_from_90_percent_and_the_shorter_window_wins_a_tie() {
        let now = 10 * HOUR;
        let full = [claude(
            now,
            vec![window(PlanSpan::SevenDays, 90, now + HOUR)],
        )];
        let shown = meters(&full, now);
        assert_eq!(shown[0].tone, Pace::Near);
        // A provider that reports one window has one level.
        assert_eq!(
            shown[0].levels,
            [Level {
                span: PlanSpan::SevenDays,
                used_pct: 90,
                tone: Pace::Near,
            }]
        );

        // Half used, the five-hour window is ahead of its pace with one
        // hour of five gone; the weekly one, six days of seven gone, isn't.
        let tie = [claude(
            now,
            vec![
                window(PlanSpan::FiveHours, 50, now + 4 * HOUR),
                window(PlanSpan::SevenDays, 50, now + 24 * HOUR),
            ],
        )];
        assert_eq!(meters(&tie, now)[0].tone, Pace::Ahead);

        // Without a reset time the pace is unknown, so within.
        let unknown = PlanWindow {
            span: PlanSpan::FiveHours,
            used_pct: 40,
            resets_at_ms: None,
            group: None,
        };
        assert_eq!(Pace::of(&unknown, now), Pace::Within);
    }

    #[test]
    fn antigravity_meter_uses_the_gemini_group_when_present() {
        let now = 100 * HOUR;
        let grouped = |span, used_pct, resets_at_ms, group: &str| PlanWindow {
            span,
            used_pct,
            resets_at_ms: Some(resets_at_ms),
            group: Some(group.to_owned()),
        };
        let agy = |windows| HarnessUsage {
            harness: Harness::Agy,
            usage: PlanUsage {
                at_ms: now,
                windows,
            },
            account: None,
        };
        let other = vec![
            grouped(
                PlanSpan::FiveHours,
                100,
                now + 4 * HOUR,
                "Claude and GPT models",
            ),
            grouped(
                PlanSpan::SevenDays,
                50,
                now + 48 * HOUR,
                "Claude and GPT models",
            ),
        ];
        let mut both = vec![
            grouped(PlanSpan::FiveHours, 21, now + 2 * HOUR, "Gemini Models"),
            grouped(PlanSpan::SevenDays, 63, now + 48 * HOUR, "Gemini Models"),
        ];
        both.extend(other.clone());

        let shown = meters(&[agy(both)], now);
        assert_eq!(shown[0].used_pct, 63);
        assert_eq!(shown[0].tone, Pace::Within);
        assert_eq!(
            shown[0].levels,
            [
                Level {
                    span: PlanSpan::FiveHours,
                    used_pct: 21,
                    tone: Pace::Within,
                },
                Level {
                    span: PlanSpan::SevenDays,
                    used_pct: 63,
                    tone: Pace::Within,
                },
            ]
        );
        // The hover card still gets every group.
        assert_eq!(shown[0].windows.len(), 4);

        // Without a Gemini group, fall back to what there is.
        let fallback = meters(&[agy(other)], now);
        assert_eq!((fallback[0].used_pct, fallback[0].tone), (100, Pace::Near));
        assert_eq!(
            fallback[0]
                .levels
                .iter()
                .map(|l| l.used_pct)
                .collect::<Vec<_>>(),
            [100, 50]
        );
    }

    #[test]
    fn a_window_without_a_reset_time_is_over_once_its_length_has_passed() {
        let at = 100 * HOUR;
        let unused = |span| PlanWindow {
            span,
            used_pct: 0,
            resets_at_ms: None,
            group: None,
        };
        let usage = [claude(
            at,
            vec![unused(PlanSpan::FiveHours), unused(PlanSpan::SevenDays)],
        )];
        assert_eq!(meters(&usage, at + 4 * HOUR)[0].windows.len(), 2);
        assert_eq!(next_reset(&usage, at), Some(at + 5 * HOUR));
        let later = meters(&usage, at + 5 * HOUR);
        assert_eq!(later[0].windows, [unused(PlanSpan::SevenDays)]);
        assert_eq!(later[0].at_ms, at);
        assert!(meters(&usage, at + 7 * 24 * HOUR).is_empty());
    }

    #[test]
    fn a_projection_goes_by_the_time_of_the_report_and_not_from_an_old_one() {
        let at = 100 * HOUR;
        let minute = HOUR / 60;
        // 40% used one hour in: spent after two and a half.
        let ahead = window(PlanSpan::FiveHours, 40, at + 4 * HOUR);
        let out = Some(Projection::RunsOut(at + 3 * HOUR / 2));
        assert_eq!(Projection::of(&ahead, at, at), out);
        assert_eq!(Projection::of(&ahead, at, at + 10 * minute), out);
        assert_eq!(Projection::of(&ahead, at, at + 11 * minute), None);
        // 10% used one hour in: half used at its reset.
        let within = window(PlanSpan::FiveHours, 10, at + 4 * HOUR);
        assert_eq!(Projection::of(&within, at, at), Some(Projection::Left(50)));
        // Just begun and unused.
        let fresh = window(PlanSpan::FiveHours, 0, at + 5 * HOUR);
        assert_eq!(Projection::of(&fresh, at, at), Some(Projection::Left(100)));
    }
}
