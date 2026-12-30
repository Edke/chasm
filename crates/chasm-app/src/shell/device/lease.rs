//! What a worktree has of a device, from all chasmd publishes of them, in
//! the words the pane, its button and the sidebar say it with.

use chasm_protocol::{
    DEVICE_UNUSED_MINS, DeviceAsk, DeviceBaseState, DeviceControl, DeviceFeature, DeviceLink,
    DevicePhase, DevicePlatform, DevicePlatformStatus, DeviceProblem, DeviceRow, DeviceRun,
    DeviceStep, DeviceSystem, DeviceWait, DevicesSnapshot, ProjectId, WorktreeRef,
};
use gpui::SharedString;

use super::link::Target;
use super::replace::Replaced;
use crate::fmt::capitalised;
use crate::style;

/// What the worktree has of a device, whether or not one runs yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Lease {
    /// None runs that can be shown.
    Held(Card),
    /// It starts. Its screen can be watched, and not used yet.
    Early(Target, Card),
    Running(Target),
}

impl Lease {
    /// The run whose screen is shown.
    pub fn target(&self) -> Option<&Target> {
        match self {
            Lease::Held(_) => None,
            Lease::Early(target, _) | Lease::Running(target) => Some(target),
        }
    }

    /// What it is at, until it runs.
    pub fn card(&self) -> Option<&Card> {
        match self {
            Lease::Held(card) | Lease::Early(_, card) => Some(card),
            Lease::Running(_) => None,
        }
    }
}

/// What is said in place of a device's screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Card {
    pub tone: Tone,
    pub message: SharedString,
    /// What it means, or what to do about it.
    pub hint: Option<SharedString>,
    /// What a tool said of it, for whoever points at the message.
    pub detail: Option<SharedString>,
    /// What is said instead of the message once it takes unusually long.
    pub late: Option<SharedString>,
    pub clock: Option<Clock>,
    pub offers: Vec<Offer>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Tone {
    #[default]
    Idle,
    /// It goes on once something else is done.
    Waiting,
    /// It starts.
    Busy,
    /// It is shut down.
    Closing,
    /// It runs, unseen.
    Runs,
    Trouble,
}

/// A time a card counts from or to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Clock {
    Since(i64),
    Until(i64),
}

impl Clock {
    /// Seconds that pass before a count of them is worth reading.
    pub const WORTH: i64 = 10;
    /// Seconds after which a start takes unusually long.
    pub const LATE: i64 = 30;

    /// The time, once it is worth telling.
    pub fn says(self, now_ms: i64) -> Option<String> {
        let secs = |ms: i64| crate::fmt::duration(ms.max(0) / 1000);
        match self {
            Clock::Since(at) if now_ms - at < Self::WORTH * 1000 => None,
            Clock::Since(at) => Some(secs(now_ms - at)),
            Clock::Until(at) if at <= now_ms => Some("Trying again now".to_owned()),
            Clock::Until(at) => Some(format!("Trying again in {}", secs(at - now_ms + 999))),
        }
    }

    /// Whether what began takes unusually long.
    pub fn is_late(self, now_ms: i64) -> bool {
        matches!(self, Clock::Since(at) if now_ms - at >= Self::LATE * 1000)
    }
}

/// A button of a card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Offer {
    Open,
    /// The same, where nothing could be opened.
    Retry,
    /// Lists the kinds of devices to open.
    Choose,
    /// Leaves the queue, or calls the start off.
    Cancel,
    Close,
    /// Closes the device and opens it again, where nothing else has it shown.
    Reopen,
    /// Closes the device of another worktree, which makes room for this one.
    CloseOther {
        worktree: WorktreeRef,
        /// What that is called, where there are several to choose from.
        name: Option<SharedString>,
    },
    /// Has a new device take the place of the worktree's.
    StartOver {
        /// It has a simulator, and what is on that is lost.
        loses: bool,
    },
}

impl Offer {
    pub fn label(&self) -> SharedString {
        let label = match self {
            Offer::CloseOther {
                name: Some(name), ..
            } => return format!("Close the one for {name}").into(),
            Offer::Open => "Open device",
            Offer::Retry => "Try again",
            Offer::Choose => "Choose model…",
            Offer::Cancel => "Cancel",
            Offer::Close => "Close device",
            Offer::Reopen => "Close and open again",
            Offer::CloseOther { name: None, .. } => "Close that device",
            Offer::StartOver { loses: true } => "Delete and start over",
            Offer::StartOver { loses: false } => "Start over",
        };
        label.into()
    }

    pub fn id(&self) -> SharedString {
        let id = match self {
            Offer::CloseOther {
                worktree,
                name: Some(_),
            } => return format!("device-close-{}", worktree.path).into(),
            Offer::Open => "device-open",
            Offer::Retry => "device-try-again",
            Offer::Choose => "device-choose",
            Offer::Cancel => "device-cancel",
            Offer::Close => "device-close",
            Offer::Reopen => "device-reopen",
            Offer::CloseOther { name: None, .. } => "device-close-other",
            Offer::StartOver { .. } => "device-start-over",
        };
        id.into()
    }
}

impl Card {
    fn new(tone: Tone, message: impl Into<SharedString>) -> Self {
        Self {
            tone,
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn busy(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Busy, message)
    }

    /// A device of `kind` starts. To the user that is one thing, whatever
    /// chasmd is at; `late` says what holds it up once it takes long.
    pub fn starting(kind: &str, late: impl Into<SharedString>) -> Self {
        Self {
            late: Some(late.into()),
            ..Self::busy(match kind {
                "" => "Starting a device".to_owned(),
                kind => format!("Starting {kind}"),
            })
        }
    }

    /// Whether it goes on by itself to a device that can be used, or to none:
    /// the way in and out, of which the line under the device tells.
    pub fn moves(&self) -> bool {
        matches!(self.tone, Tone::Waiting | Tone::Busy | Tone::Closing)
    }

    pub fn waiting(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Waiting, message)
    }

    pub fn trouble(message: impl Into<SharedString>) -> Self {
        Self::new(Tone::Trouble, message)
    }

    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into()).filter(|h: &SharedString| !h.is_empty());
        self
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> Self {
        self.detail = Some(detail.into()).filter(|d: &SharedString| !d.is_empty());
        self
    }

    fn clock(mut self, clock: Clock) -> Self {
        self.clock = Some(clock);
        self
    }

    pub fn offers(mut self, offers: impl Into<Vec<Offer>>) -> Self {
        self.offers = offers.into();
        self
    }

    /// chasmd's words for `problem`. They are the command line's too, which
    /// quotes commands.
    fn problem(problem: &DeviceProblem) -> Self {
        Self::trouble(capitalised(&problem.message))
            .hint(plain(&problem.hint))
            .detail(problem.detail.clone())
    }
}

/// `hint` as a sentence, without the command line's quotes.
pub(super) fn plain(hint: &str) -> String {
    let hint = hint.replace('`', "");
    match hint.ends_with(|c: char| c.is_alphanumeric()) {
        true => format!("{hint}."),
        false => hint,
    }
}

/// What the pane tells of a device besides its [`Lease`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Told {
    /// Its platform, once a row exists for the worktree.
    pub platform: Option<DevicePlatform>,
    /// Its model and system, known before it runs.
    pub kind: Option<(SharedString, SharedString)>,
    /// The model it would have if one were opened, where there is no choice.
    pub likely: Option<SharedString>,
    /// The agent that waits for control the user has.
    pub ask: Option<DeviceAsk>,
    /// What doesn't work on it, to save memory.
    pub off: Vec<DeviceFeature>,
    /// What isn't as it was left, though it runs.
    pub news: Option<News>,
}

/// Something about a run that its user has to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct News {
    /// The run it is about.
    pub run: String,
    pub message: SharedString,
    pub why: SharedString,
    /// What to do about it.
    pub next: Option<SharedString>,
}

impl News {
    fn of(row: &DeviceRow) -> Option<Self> {
        let run = row.run.as_ref()?;
        let problem = (row.problem.as_ref()).filter(|_| row.phase == DevicePhase::Ready {})?;
        let hint = plain(&problem.hint);
        let (why, next) = match hint.split_once(". ") {
            Some((why, next)) => (format!("{why}."), Some(next.to_owned().into())),
            None => (hint, None),
        };
        Some(Self {
            run: run.id.clone(),
            message: capitalised(&problem.message).into(),
            why: why.into(),
            next,
        })
    }
}

impl Told {
    pub fn of(all: &DevicesSnapshot, worktree: &WorktreeRef, asked: &Asked) -> Self {
        let row = row_of(all, worktree);
        let kind = row.map(|r| (r.model.clone(), r.system.clone()));
        let kind = kind.or(asked.kind.clone().filter(|_| asked.opening));
        let platform = row
            .map(|r| r.platform)
            .or_else(|| asked.platform.filter(|_| asked.opening))
            .or_else(|| project_platform(all, &worktree.project));
        let likely = {
            let mut matching = all
                .bases
                .iter()
                .filter(|b| platform.is_none_or(|p| b.platform == p));
            match (matching.next(), matching.next()) {
                (Some(only), None) => Some(only.model.clone().into()),
                _ => None,
            }
        };
        Self {
            platform: row.map(|r| r.platform),
            kind: kind.map(|(model, system)| (model.into(), system.into())),
            likely,
            ask: row.and_then(|r| r.run.as_ref()?.ask.clone()),
            off: row.map(|r| r.off.clone()).unwrap_or_default(),
            news: row.and_then(News::of),
        }
    }
}

pub(super) fn platform_name(platform: DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "iOS",
        DevicePlatform::Android => "Android",
    }
}

/// The platforms detected for `project`, if chasmd reported them.
pub(super) fn project_platforms<'a>(
    all: &'a DevicesSnapshot,
    project: &ProjectId,
) -> &'a [DevicePlatform] {
    all.project_platforms
        .iter()
        .find(|p| p.project == *project)
        .map_or(&[], |p| p.platforms.as_slice())
}

/// The sole platform detected for `project`, when only one applies.
pub(super) fn project_platform(
    all: &DevicesSnapshot,
    project: &ProjectId,
) -> Option<DevicePlatform> {
    match project_platforms(all, project) {
        [only] => Some(*only),
        _ => None,
    }
}

/// Availability for `platform`, falling back to legacy top-level iOS fields
/// when `all.platforms` is empty.
pub(super) fn platform_status(
    all: &DevicesSnapshot,
    platform: DevicePlatform,
) -> Option<DevicePlatformStatus> {
    if !all.platforms.is_empty() {
        return all
            .platforms
            .iter()
            .find(|s| s.platform == platform)
            .cloned();
    }
    (platform == DevicePlatform::Ios).then(|| DevicePlatformStatus {
        platform: DevicePlatform::Ios,
        root: all.device_set.clone(),
        looked: all.looked,
        problem: all.problem.clone(),
        outage: all.outage.clone(),
    })
}

/// A problem that prevents opening a device for `row` (if present) or for any
/// platform (when no row exists yet). If another platform is available, a
/// single platform's problem doesn't block opening a device.
pub(super) fn blocking_problem(
    all: &DevicesSnapshot,
    row: Option<&DeviceRow>,
) -> Option<DeviceProblem> {
    if let Some(row) = row {
        return platform_status(all, row.platform).and_then(|s| s.problem);
    }
    if all.platforms.is_empty() {
        return all.problem.clone();
    }
    if all.platforms.iter().any(|s| s.problem.is_none()) {
        return None;
    }
    let problems: Vec<_> = (all.platforms.iter())
        .filter_map(|s| Some((s.platform, s.problem.as_ref()?)))
        .collect();
    match problems.as_slice() {
        [] => None,
        [(_, only)] => Some((*only).clone()),
        several => {
            let message = several
                .iter()
                .map(|(platform, p)| {
                    format!("{}: {}", platform_name(*platform), capitalised(&p.message))
                })
                .collect::<Vec<_>>()
                .join(". ");
            let hint = several
                .iter()
                .filter(|(_, p)| !p.hint.is_empty())
                .map(|(platform, p)| format!("{}: {}", platform_name(*platform), plain(&p.hint)))
                .collect::<Vec<_>>()
                .join(" ");
            Some(DeviceProblem {
                message,
                hint,
                ..DeviceProblem::default()
            })
        }
    }
}

/// What the app has asked for that chasmd's word doesn't show yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Asked {
    /// An open is on its way.
    pub opening: bool,
    /// chasmd has agreed to that.
    pub answered: bool,
    /// The user called it off, and chasmd's word doesn't show that yet.
    pub called_off: bool,
    /// The model and system asked for, where that is known.
    pub kind: Option<(String, String)>,
    /// The platform asked for, where that is known.
    pub platform: Option<DevicePlatform>,
    /// That kind is to be prepared first.
    pub prepares: bool,
    /// Why the last one was refused.
    pub refused: Option<DeviceProblem>,
}

pub(super) fn row_of<'a>(
    all: &'a DevicesSnapshot,
    worktree: &WorktreeRef,
) -> Option<&'a DeviceRow> {
    all.devices
        .iter()
        .find(|d| d.worktree.path == worktree.path)
}

/// Whether the device takes a place or waits for one.
pub(super) fn is_active(row: &DeviceRow) -> bool {
    row.phase != DevicePhase::Off {}
}

/// Whether the device is on its way, and can be called off.
pub(super) fn is_coming(row: &DeviceRow) -> bool {
    matches!(
        row.phase,
        DevicePhase::Queued { .. } | DevicePhase::Starting { .. }
    ) && !is_checked_again(row)
}

/// Whether chasmd checks a device that is in use already, as it does with
/// those that an earlier chasmd started. One that starts is locked.
fn is_checked_again(row: &DeviceRow) -> bool {
    let open = |run: &DeviceRun| run.link == DeviceLink::Connected {} && !run.locked;
    matches!(row.phase, DevicePhase::Starting { .. }) && row.run.as_ref().is_some_and(open)
}

/// What `worktree` has, where `name` names other worktrees.
pub(super) fn of(
    all: &DevicesSnapshot,
    worktree: &WorktreeRef,
    asked: &Asked,
    name: &dyn Fn(&WorktreeRef) -> String,
) -> Lease {
    let row = row_of(all, worktree);
    let active = row.filter(|r| is_active(r));
    let Some(row) = active else {
        return Lease::Held(closed(all, row, asked));
    };
    let kind = &row.model;
    if asked.called_off && is_coming(row) {
        return Lease::Held(closing(kind));
    }
    Lease::Held(match &row.phase {
        DevicePhase::Off {} => closed(all, Some(row), asked),
        // It waits for its own base, as it would were that a step of it.
        DevicePhase::Queued { .. } if own_base_since(all, row).is_some() => preparing(kind)
            .clock(Clock::Since(own_base_since(all, row).unwrap_or_default()))
            .offers([Offer::Cancel]),
        DevicePhase::Queued { position, wait } => {
            queued(all, row, *position, *wait, name).offers_last(Offer::Cancel)
        }
        // What iOS says of itself meanwhile is for whoever makes iOS.
        DevicePhase::Starting { step, since_ms, .. } => {
            let card = match step {
                DeviceStep::Base {} => preparing(kind),
                DeviceStep::Clone {} => Card::starting(kind, format!("Still making {kind}")),
                DeviceStep::Boot {} => Card::starting(
                    kind,
                    match row.platform {
                        DevicePlatform::Ios => "iOS is still starting",
                        DevicePlatform::Android => "Android is still starting",
                    },
                ),
                DeviceStep::Check {} => Card::starting(kind, "Still checking its apps"),
                DeviceStep::Connect {} => Card::starting(kind, NO_SCREEN),
            };
            let card = card.clock(Clock::Since(*since_ms)).offers([Offer::Cancel]);
            match &row.run {
                Some(run) if is_checked_again(row) => return Lease::Running(target(row, run)),
                Some(run) if run.locked => return Lease::Early(target(row, run), card),
                _ => card,
            }
        }
        DevicePhase::Ready {} => match &row.run {
            Some(run) => match &run.link {
                DeviceLink::Unavailable { why } => {
                    Card::new(Tone::Runs, format!("{kind} is running, but can't be shown"))
                        .hint(
                            "Its apps and their data stay. Agents can still install and launch \
                             apps on it.",
                        )
                        .detail(capitalised(why))
                        .offers([Offer::Reopen])
                }
                DeviceLink::Connecting {} | DeviceLink::Connected {} => {
                    return Lease::Running(target(row, run));
                }
            },
            None => Card::starting(kind, NO_SCREEN).offers([Offer::Cancel]),
        },
        DevicePhase::Stopping {} if row.lost => {
            Card::new(Tone::Closing, format!("{kind} stopped. Finding out why…"))
        }
        DevicePhase::Stopping {} => closing(kind),
    })
}

/// What holds up a device that runs and shows nothing.
pub(super) const NO_SCREEN: &str = "Still waiting for its screen";

fn target(row: &DeviceRow, run: &DeviceRun) -> Target {
    Target {
        device_id: row.id.clone(),
        run_id: run.id.clone(),
    }
}

fn closing(kind: &str) -> Card {
    Card::new(
        Tone::Closing,
        match kind {
            "" => "Closing the device".to_owned(),
            kind => format!("Closing {kind}"),
        },
    )
}

fn preparing(kind: &str) -> Card {
    Card::busy(format!("Preparing {kind}")).hint(
        "The first device of a kind takes a minute or more to prepare, sometimes several. \
         After that they open in seconds.",
    )
}

/// Since when the base of `row` is being prepared, if it is.
fn own_base_since(all: &DevicesSnapshot, row: &DeviceRow) -> Option<i64> {
    let base = (all.bases.iter()).find(|b| Some(&b.id) == row.base.as_ref())?;
    match base.state {
        DeviceBaseState::Preparing { since_ms } => Some(since_ms),
        _ => None,
    }
}

const KEPT: &str = "Its apps and their data stay for next time.";

impl Card {
    fn offers_last(mut self, offer: Offer) -> Self {
        self.offers.push(offer);
        self
    }
}

/// The card of a worktree whose device is off, or that has none.
fn closed(all: &DevicesSnapshot, row: Option<&DeviceRow>, asked: &Asked) -> Card {
    if asked.opening {
        let kind = (row.map(|r| &r.model)).or(asked.kind.as_ref().map(|(model, _)| model));
        let kind = kind.map_or("", String::as_str);
        if asked.called_off {
            return closing(kind);
        }
        return match asked.prepares && row.is_none() {
            true => preparing(kind),
            false => Card::starting(kind, "Still waiting for Chasm"),
        }
        .offers([Offer::Cancel]);
    }
    if let Some(problem) = blocking_problem(all, row) {
        return Card::problem(&problem).offers([Offer::Retry]);
    }
    let open = [Offer::Open];
    let refused = asked.refused.as_ref();
    if let Some(problem) = refused.or(row.and_then(|r| r.problem.as_ref())) {
        let card = Card::problem(problem);
        return match row.filter(|_| problem.start_over) {
            None => card.offers(open),
            // Without a simulator nothing is lost, and nothing opens again.
            Some(row) if row.udid.is_none() => card.offers([Offer::StartOver { loses: false }]),
            Some(_) => {
                let first = match problem.hint.is_empty() {
                    true => "Open it again.".to_owned(),
                    false => plain(&problem.hint),
                };
                card.hint(format!(
                    "{first} If that doesn't help, start over with a new device. This one is \
                     deleted then, with its apps and data."
                ))
                .offers([Offer::Open, Offer::StartOver { loses: true }])
            }
        };
    }
    match row {
        Some(row) if row.unused => Card::new(
            Tone::Idle,
            format!("{} closed after {}", row.model, unused_for()),
        )
        .hint("Its apps and their data are still there.")
        .offers(open),
        Some(row) => Card::new(Tone::Idle, format!("{} is closed", row.model))
            .hint(KEPT)
            .offers(open),
        None => Card::new(Tone::Idle, "No device yet")
            .hint(format!(
                "Run your app on an iOS Simulator or Android Emulator that only this worktree uses. It takes {} of memory while it runs.",
                size(all.pool.new_bytes).as_deref().unwrap_or("gigabytes")
            ))
            .offers([Offer::Open, Offer::Choose]),
    }
}

/// After what a device that nobody looks at closes.
pub(super) fn unused_for() -> String {
    format!("{DEVICE_UNUSED_MINS} minutes without use")
}

/// The memory a device is expected to take.
fn size(bytes: Option<u64>) -> Option<String> {
    Some(format!("about {:.1} GB", crate::fmt::gib(bytes?)))
}

fn queued(
    all: &DevicesSnapshot,
    row: &DeviceRow,
    position: u32,
    wait: DeviceWait,
    name: &dyn Fn(&WorktreeRef) -> String,
) -> Card {
    let pool = &all.pool;
    let outage = platform_status(all, row.platform)
        .and_then(|s| s.outage)
        .filter(|o| !o.over);
    let card = match wait {
        DeviceWait::Outage { retry_ms } => match row.platform {
            DevicePlatform::Ios => Card::waiting("All simulators stopped")
                .clock(Clock::Until(retry_ms))
                .hint(
                    "The Mac's simulator service failed. The device starts again by itself, with \
                     its apps.",
                ),
            DevicePlatform::Android => Card::waiting("All emulators stopped")
                .clock(Clock::Until(retry_ms))
                .hint(
                    "The Android emulator service failed. The device starts again by itself, with \
                     its apps.",
                ),
        },
        DeviceWait::Slot {} if outage.is_some() => {
            Card::waiting("Waiting for another device to start").hint(match row.platform {
                DevicePlatform::Ios => {
                    "All simulators stopped. They are started again one at a time."
                }
                DevicePlatform::Android => {
                    "All emulators stopped. They are started again one at a time."
                }
            })
        }
        // chasmd gives this reason too while the next is about to start.
        DeviceWait::Slot {}
            if position == 1
                && pool.booted < pool.limit
                && pool.booted + pool.elsewhere < pool.total =>
        {
            Card::starting(&row.model, "Still about to start")
        }
        DeviceWait::Slot {} => slot(all, &row.worktree, name),
        DeviceWait::Elsewhere {} => {
            let own = Others::of(all, &row.worktree, name);
            let too = own.makes_room();
            Card::waiting("Waiting for a device outside Chasm").hint(match pool.elsewhere {
                1 => format!(
                    "Chasm keeps to {} running devices on the Mac, and one of them isn't its own. Shut that one down to go on.{too}",
                    pool.total
                ),
                n => format!(
                    "Chasm keeps to {} running devices on the Mac, and {n} that aren't its own are running. Shut one of those down to go on.{too}",
                    pool.total
                ),
            })
            .offers(own.offers())
        }
        DeviceWait::Memory {} => {
            let takes = size(pool.next_bytes).map(|size| format!(", and a device takes {size}"));
            let own = Others::of(all, &row.worktree, name);
            Card::waiting("Waiting for free memory")
                .hint(format!(
                    "The Mac is short of memory{}. It starts once other apps give some back.{}",
                    takes.unwrap_or_default(),
                    own.makes_room()
                ))
                .offers(own.offers())
        }
    };
    match position {
        0 | 1 => card,
        n => {
            let ahead = match n - 1 {
                1 => "One other is ahead in the queue.".to_owned(),
                n => format!("{n} others are ahead in the queue."),
            };
            let hint = card.hint.clone().unwrap_or_default();
            card.hint(format!("{hint} {ahead}").trim().to_owned())
        }
    }
}

/// The devices of other worktrees that take a place.
struct Others<'a> {
    rows: Vec<&'a DeviceRow>,
    name: &'a dyn Fn(&WorktreeRef) -> String,
}

impl<'a> Others<'a> {
    fn of(
        all: &'a DevicesSnapshot,
        worktree: &WorktreeRef,
        name: &'a dyn Fn(&WorktreeRef) -> String,
    ) -> Self {
        let rows = (all.devices.iter())
            .filter(|d| d.worktree.path != worktree.path)
            .filter(|d| !matches!(d.phase, DevicePhase::Off {} | DevicePhase::Queued { .. }))
            .collect();
        Self { rows, name }
    }

    /// Those that can be closed, and aren't closing already.
    fn open(&self) -> Vec<&'a DeviceRow> {
        let closing = |d: &&&DeviceRow| matches!(d.phase, DevicePhase::Stopping {});
        (self.rows.iter())
            .filter(|d| !closing(d))
            .copied()
            .collect()
    }

    /// A button for each. They have names only where that tells them apart.
    fn offers(&self) -> Vec<Offer> {
        let several = self.rows.len() > 1;
        (self.open().iter())
            .map(|d| Offer::CloseOther {
                worktree: d.worktree.clone(),
                name: several.then(|| (self.name)(&d.worktree).into()),
            })
            .collect()
    }

    /// How a hint goes on that tells of another way.
    fn makes_room(&self) -> String {
        match self.open().as_slice() {
            [] => String::new(),
            [one] => format!(
                " Closing the device for {}{} makes room too.",
                (self.name)(&one.worktree),
                match is_agents(one) {
                    true => ", which an agent is using,",
                    false => "",
                }
            ),
            _ => " Closing one of Chasm's makes room too.".to_owned(),
        }
    }
}

/// Whether an agent has control of the device.
pub(super) fn is_agents(row: &DeviceRow) -> bool {
    let control = row.run.as_ref().and_then(|run| run.control.as_ref());
    matches!(control, Some(DeviceControl::Agent { .. }))
}

/// `names` in a sentence.
fn listed(names: &[String]) -> String {
    match names {
        [first @ .., last] if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        _ => names.concat(),
    }
}

/// The card of one that waits for another of Chasm's.
fn slot(
    all: &DevicesSnapshot,
    worktree: &WorktreeRef,
    name: &dyn Fn(&WorktreeRef) -> String,
) -> Card {
    let card = Card::waiting("Waiting for another device to close");
    let others = Others::of(all, worktree, name);
    let rule = match all.pool.limit {
        1 => "Chasm runs one device at a time".to_owned(),
        n => format!("Chasm runs {n} devices at a time"),
    };
    let names =
        |rows: &[&DeviceRow]| -> Vec<String> { rows.iter().map(|d| name(&d.worktree)).collect() };
    let closing = |d: &&&DeviceRow| matches!(d.phase, DevicePhase::Stopping {});
    if let Some(one) = others.rows.iter().find(closing) {
        return card
            .hint(format!(
                "The one for {} is shutting down.",
                name(&one.worktree)
            ))
            .offers(others.offers());
    }
    let card = match others.rows.as_slice() {
        [] => {
            let preparing = |b: &&chasm_protocol::DeviceBaseRow| {
                matches!(b.state, DeviceBaseState::Preparing { .. })
            };
            match all.bases.iter().find(preparing) {
                Some(base) => Card::waiting(format!("Waiting while {} is prepared", base.model))
                    .hint("That is done once for each kind, and takes a minute or more."),
                // What takes the place is on nobody's list any more: it was
                // deleted, mostly for this one.
                None => Card::waiting("Waiting for the old device to close")
                    .hint("It is shutting down, which takes a few seconds."),
            }
        }
        [one] => {
            let by = match is_agents(one) {
                true => " An agent is using it.",
                false => "",
            };
            let whose = name(&one.worktree);
            card.hint(format!("{rule}, and the one for {whose} is running.{by}"))
        }
        several => {
            let used: Vec<_> = (several.iter().copied()).filter(|d| is_agents(d)).collect();
            let by = match used.as_slice() {
                [] => String::new(),
                used if used.len() == several.len() => " Agents are using them.".to_owned(),
                used => format!(" An agent is using the one for {}.", listed(&names(used))),
            };
            card.hint(format!(
                "{rule}, and those for {} are.{by}",
                listed(&names(several))
            ))
        }
    };
    card.offers(others.offers())
}

/// How a worktree's device is, for the mark on what stands for it while its
/// pane isn't open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mark {
    /// It waits or starts.
    Coming,
    Runs,
    /// An agent has it.
    Agent,
    /// An agent asks the user for it.
    Asked,
}

impl Mark {
    pub fn color(self) -> gpui::Rgba {
        match self {
            Mark::Coming | Mark::Asked => style::wait(),
            Mark::Runs => style::run(),
            Mark::Agent => style::accent(),
        }
    }
}

/// The mark of an active device and what it says.
pub(super) fn mark(row: &DeviceRow) -> Option<(Mark, SharedString)> {
    let kind = &row.model;
    let (mark, says) = match row.phase {
        DevicePhase::Off {} | DevicePhase::Stopping {} => return None,
        DevicePhase::Queued { .. } => (Mark::Coming, format!("{kind} waits to start")),
        DevicePhase::Starting { .. } if !is_checked_again(row) => {
            (Mark::Coming, format!("{kind} is starting"))
        }
        _ if row.run.as_ref().is_some_and(|run| run.ask.is_some()) => {
            (Mark::Asked, format!("An agent asks for {kind}"))
        }
        _ if is_agents(row) => (Mark::Agent, format!("An agent is using {kind}")),
        _ => (Mark::Runs, format!("{kind} is running")),
    };
    Some((mark, says.into()))
}

/// A kind of device to open, as the picker lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Kind {
    pub platform: DevicePlatform,
    pub model: String,
    pub system: String,
    /// The base it is made from, once one was asked for.
    pub base: Option<String>,
    /// What tells it from the others.
    pub note: String,
    /// It opens in seconds, with nothing to prepare first.
    pub ready: bool,
    /// The worktree's device, where it is of another kind and must go first.
    pub replaces: Option<Replaced>,
}

/// The newest iPhone that is no Pro or the like.
fn plain_iphone(system: &DeviceSystem) -> Option<&String> {
    if system.platform != DevicePlatform::Ios {
        return None;
    }
    let number = |m: &&String| m.strip_prefix("iPhone ")?.parse::<u32>().ok();
    let plain = system.models.iter().filter(|m| number(m).is_some());
    plain.max_by_key(number)
}

/// The kinds to choose from: the worktree's own, those Chasm has prepared,
/// the newest plain iPhone (or the project's preferred platform first), then
/// the rest from the newest system down.
pub(super) fn kinds(all: &DevicesSnapshot, worktree: Option<&WorktreeRef>) -> Vec<Kind> {
    let own = worktree.and_then(|w| row_of(all, w));
    let preferred = worktree.and_then(|w| project_platform(all, &w.project));
    // Its device is of one kind for good, and switching platforms always replaces
    // an existing row even before a simulator or AVD was cloned.
    let made = own.filter(|d| d.udid.is_some());
    let replaces = |target: DevicePlatform, is_own: bool| {
        let d = own.filter(|d| !is_own && (d.udid.is_some() || d.platform != target))?;
        Some(Replaced {
            id: d.id.clone(),
            model: d.model.clone(),
            system: d.system.clone(),
            in_use: matches!(mark(d), Some((Mark::Agent, _))),
        })
    };
    let mut kinds: Vec<Kind> = (all.bases.iter())
        .map(|b| {
            let is_own = own.is_some_and(|d| d.base.as_deref() == Some(&b.id));
            let mut note = match (&b.state, is_own) {
                (_, true) => "This worktree's".to_owned(),
                (DeviceBaseState::Ready { .. }, _) => "Opens in seconds".to_owned(),
                (DeviceBaseState::Preparing { .. }, _) => "Being prepared".to_owned(),
                _ => String::new(),
            };
            if !b.apps.is_empty() {
                let app = |a: &String| {
                    let name = crate::paths::basename(a);
                    name.trim_end_matches(".app")
                        .trim_end_matches(".apk")
                        .to_owned()
                };
                let apps: Vec<_> = b.apps.iter().map(app).collect();
                note = match note.as_str() {
                    "" => format!("With {}", apps.join(", ")),
                    note => format!("With {} · {note}", apps.join(", ")),
                };
            }
            Kind {
                platform: b.platform,
                model: b.model.clone(),
                system: b.system.clone(),
                base: Some(b.id.clone()),
                note,
                ready: is_own && made.is_some() || matches!(b.state, DeviceBaseState::Ready { .. }),
                replaces: replaces(b.platform, is_own),
            }
        })
        .collect();
    kinds.sort_by_key(|k| {
        (
            k.replaces.is_some() || k.note != "This worktree's",
            preferred.is_some_and(|p| k.platform != p),
        )
    });
    let bases = all.bases.iter().filter(|b| b.apps.is_empty());
    let known: Vec<_> = bases.map(|b| (b.platform, &b.model, &b.system)).collect();
    let mut others: Vec<Kind> = (all.installed.iter().rev())
        .flat_map(|s| s.models.iter().map(move |m| (s.platform, m, &s.system)))
        .filter(|kind| !known.contains(kind))
        .map(|(platform, model, system)| Kind {
            platform,
            model: model.clone(),
            system: system.clone(),
            base: None,
            note: String::new(),
            ready: false,
            replaces: replaces(platform, false),
        })
        .collect();
    let newest_ios = (all.installed.iter().rev())
        .find(|s| s.platform == DevicePlatform::Ios)
        .and_then(|s| Some((plain_iphone(s)?, &s.system)));
    let platform_order = |platform: DevicePlatform| match (preferred, platform) {
        (Some(p), got) if got == p => 0u8,
        (_, DevicePlatform::Ios) => 1,
        (_, DevicePlatform::Android) => 2,
    };
    others.sort_by_key(|k| {
        let is_newest_ios =
            k.platform == DevicePlatform::Ios && Some((&k.model, &k.system)) == newest_ios;
        (platform_order(k.platform), !is_newest_ios)
    });
    kinds.extend(others);
    kinds
}
