//! Opening, closing and choosing the device of a worktree, and telling of
//! it where its pane isn't.
//!
//! Hiding the pane leaves the device running until nobody has used it for a
//! while. One that an agent has started
//! or uses opens its pane once ([`super::unasked`]). chasmd says what each device is at
//! ([`Topic::Devices`](chasm_protocol::Topic::Devices)); this window keeps
//! only which panes are open and what it has asked for.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chasm_client::View;
use chasm_model::SessionId;
use chasm_protocol::{
    ActResult, Action, Created, DeviceBaseState, DeviceCall, DeviceCommand, DeviceControl,
    DevicePlatform, DeviceProblem, DevicesSnapshot, Rejection, SessionStatus, WorktreeRef,
};
use gpui::{App, ClickEvent, Context, Div, SharedString, Stateful, Window, div, prelude::*};

use super::super::PendingSheet;
use super::super::Shell;
use super::super::commands::CHASMD_AWAY;
use super::super::split::pane_button;
use super::super::toasts::ToastAction;
use super::lease::{self, Kind, Lease, Mark, Offer};
use super::make;
use super::replace::Replaced;
pub use crate::chat::device_call::has_devices;
use crate::icons::Icon;
use crate::palette::List;
use crate::prefix::Cmd;
use crate::style;
use crate::workspace;

impl Shell {
    /// All chasmd says of its devices, while they are turned on.
    pub(super) fn devices_known<'a>(&self, cx: &'a App) -> Option<&'a DevicesSnapshot> {
        let topic = self.devices.topic.as_ref()?;
        match self.hub.read(cx).view(topic) {
            Some((View::Devices(all), _)) if all.enabled => Some(all),
            _ => None,
        }
    }

    /// chasmd says something else of its devices.
    pub(in crate::shell) fn devices_changed(&mut self, cx: &mut Context<Self>) {
        self.learn_kinds(cx);
        // A refusal says nothing of a device that starts after all.
        if let Some(all) = self.devices_known(cx).cloned() {
            let devices = &mut self.devices;
            devices.unasked.note(&all, &devices.opened);
            let starts = |w: &WorktreeRef| lease::row_of(&all, w).is_some_and(lease::is_active);
            let started: Vec<_> = (self.devices.asked.keys())
                .filter(|w| starts(w))
                .cloned()
                .collect();
            for worktree in started {
                self.devices.asked.entry(worktree).or_default().refused = None;
            }
            for (worktree, asked) in &mut self.devices.asked {
                // chasmd's word is of after its answer.
                asked.opening &= !asked.answered;
                let comes = lease::row_of(&all, worktree).is_some_and(lease::is_coming);
                asked.called_off &= asked.opening || comes;
            }
        }
        self.refresh_palette(cx);
        cx.notify();
    }

    /// Has what the known kinds look like read before one is opened.
    fn learn_kinds(&mut self, cx: &mut Context<Self>) {
        let Some(all) = self.devices_known(cx) else {
            return;
        };
        let models =
            (all.devices.iter().map(|d| &d.model)).chain(all.bases.iter().map(|b| &b.model));
        let models: HashSet<String> = models.cloned().collect();
        let new: Vec<_> = models.difference(&self.devices.learnt).cloned().collect();
        if !new.is_empty() {
            self.devices.learnt = models;
            (cx.background_executor()
                .spawn(async move { make::learn(new) }))
            .detach();
        }
    }

    pub(in crate::shell) fn devices_on(&self, cx: &App) -> bool {
        self.devices_known(cx).is_some()
    }

    /// Why no device can be opened or shown for what is selected.
    pub(in crate::shell) fn device_blocked(&self, cx: &App) -> Option<&'static str> {
        if !has_devices(cx) {
            Some("Devices are available on macOS.")
        } else if !self.host.id().is_local() {
            Some("Devices are of the machine Chasm runs on. A server's worktrees have none.")
        } else if !self.devices_on(cx) {
            Some(
                "Devices are off. Turn them on in Settings, or set devices.enabled: true in config.yaml.",
            )
        } else if self.selected_worktree().is_none() {
            Some("Select a worktree to open its device.")
        } else {
            None
        }
    }

    /// Why there is no device to close.
    pub(in crate::shell) fn device_close_blocked(&self, cx: &App) -> Option<&'static str> {
        self.device_blocked(cx).or_else(|| {
            let worktree = self.selected_worktree()?;
            (!self.device_active(&worktree, cx)).then_some("This worktree has no device running.")
        })
    }

    /// Why there is nothing to inspect on the device.
    pub(in crate::shell) fn device_inspect_blocked(&self, cx: &App) -> Option<&'static str> {
        self.device_blocked(cx)
            .or_else(|| match self.shown_device_pane(cx) {
                Some(pane) => pane.read(cx).inspect_blocked(),
                None => Some("Show the device to inspect its screen."),
            })
    }

    /// Lets the user point at something on the device beside the chat, or
    /// goes back to using it.
    pub(in crate::shell) fn inspect_device(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(why) = self.device_inspect_blocked(cx) {
            return self.hint(why, cx);
        }
        if let Some(pane) = self.shown_device_pane(cx).cloned() {
            pane.update(cx, |pane, cx| pane.toggle_inspecting(window, cx));
        }
    }

    /// Whether the shown device beside the chat can fold.
    pub(in crate::shell) fn device_can_fold(&self, cx: &App) -> bool {
        self.shown_device_pane(cx)
            .is_some_and(|pane| pane.read(cx).can_fold())
    }

    /// Whether the shown folding device is unfolded (open).
    pub(in crate::shell) fn device_unfolded(&self, cx: &App) -> bool {
        self.shown_device_pane(cx).is_some_and(|pane| {
            pane.read(cx).fold_state() == Some(chasm_device_protocol::Fold::Open)
        })
    }

    /// Why the shown device can't be folded or unfolded now.
    pub(in crate::shell) fn device_fold_blocked(&self, cx: &App) -> Option<SharedString> {
        if let Some(why) = self.device_blocked(cx) {
            return Some(why.into());
        }
        match self.shown_device_pane(cx) {
            Some(pane) => pane.read(cx).fold_blocked(),
            None => Some("Show the device to fold or unfold it.".into()),
        }
    }

    /// Folds or unfolds the folding device beside the chat.
    pub(in crate::shell) fn fold_device(&mut self, cx: &mut Context<Self>) {
        if let Some(why) = self.device_fold_blocked(cx) {
            return self.hint(why, cx);
        }
        if let Some(pane) = self.shown_device_pane(cx).cloned() {
            pane.update(cx, |pane, cx| pane.toggle_fold(cx));
        }
    }

    fn device_active(&self, worktree: &WorktreeRef, cx: &App) -> bool {
        let row = (self.devices_known(cx)).and_then(|all| lease::row_of(all, worktree));
        row.is_some_and(lease::is_active)
    }

    /// Shows the selected worktree's device or hides it. One that is off is
    /// started; without any to go by the user chooses a kind.
    pub(in crate::shell) fn toggle_device(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected_worktree() else {
            return;
        };
        if self.device_shown(cx) {
            return self.hide_device(&worktree, window, cx);
        }
        if self.device_active(&worktree, cx) {
            self.show_device(&worktree, cx);
        } else {
            self.start_device(&worktree, window, cx);
        }
    }

    /// Opens the worktree's own device, else one of the kind used last, else
    /// asks which.
    fn start_device(
        &mut self,
        worktree: &WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(all) = self.devices_known(cx) else {
            return;
        };
        let row = lease::row_of(all, worktree);
        if row.is_none() && all.bases.is_empty() {
            return self.open_palette(Some(List::Devices), window, cx);
        }
        let platform = match row {
            Some(_) => None,
            None => lease::project_platform(all, &worktree.project),
        };
        self.ask_for_device(
            worktree.clone(),
            DeviceCommand::Open {
                base: None,
                platform,
            },
            cx,
        );
    }

    /// Opens a device of the kind chosen for the selected worktree.
    pub(in crate::shell) fn open_kind(&mut self, kind: &Kind, cx: &mut Context<Self>) {
        let Some(worktree) = self.selected_worktree() else {
            return;
        };
        if let Some(old) = &kind.replaces {
            let mut old = old.clone();
            // An agent keeps control for a while after it is done.
            old.in_use &= self.device_agent_works(&worktree, cx);
            self.pending_sheet = Some(PendingSheet::ReplaceDevice {
                worktree,
                old,
                new: kind.clone(),
            });
            return cx.notify();
        }
        self.open_new(worktree, kind, cx);
    }

    /// Whether a turn runs of the agent in control of the worktree's device.
    fn device_agent_works(&self, worktree: &WorktreeRef, cx: &App) -> bool {
        let row = (self.devices_known(cx)).and_then(|all| lease::row_of(all, worktree));
        let control = row.and_then(|row| row.run.as_ref()?.control.as_ref());
        let Some(DeviceControl::Agent { session }) = control else {
            return false;
        };
        let agent = (session.parse().ok()).and_then(|id| self.model.agent(id));
        agent.is_some_and(|agent| {
            matches!(
                agent.status,
                SessionStatus::Working {} | SessionStatus::Blocked {}
            )
        })
    }

    fn open_new(&mut self, worktree: WorktreeRef, kind: &Kind, cx: &mut Context<Self>) {
        let command = match &kind.base {
            Some(base) => DeviceCommand::Open {
                platform: Some(kind.platform),
                base: Some(base.clone()),
            },
            None => DeviceCommand::AddBase {
                platform: Some(kind.platform),
                model: Some(kind.model.clone()),
                system: Some(kind.system.clone()),
                apps: Vec::new(),
            },
        };
        self.ask_for_device(worktree, command, cx);
    }

    /// Shows the pane and asks chasmd for the device, first for its base if
    /// that is new.
    fn ask_for_device(
        &mut self,
        worktree: WorktreeRef,
        command: DeviceCommand,
        cx: &mut Context<Self>,
    ) {
        if !self.hub.read(cx).state().can_act() {
            return self.hint(CHASMD_AWAY, cx);
        }
        self.show_device(&worktree, cx);
        // Whoever asks for a device wants to see it, and not what was.
        if let Some(pane) = self.devices.panes.get(&worktree) {
            pane.update(cx, |pane, cx| {
                if pane.looking_back() {
                    pane.go_live(cx)
                }
            });
        }
        let kind = self.kind_of(&command, cx);
        let asked_platform = match &command {
            DeviceCommand::AddBase { platform, .. } | DeviceCommand::Open { platform, .. } => {
                *platform
            }
            _ => None,
        };
        let asked = self.devices.asked.entry(worktree.clone()).or_default();
        (asked.opening, asked.answered, asked.called_off) = (true, false, false);
        asked.platform = asked_platform;
        // A base that was just added isn't known yet, and is what it was
        // added as.
        if let Some((kind, prepares)) = kind {
            (asked.kind, asked.prepares) = (Some(kind), prepares);
        } else {
            (asked.kind, asked.prepares) = (None, false);
        }
        asked.refused = None;
        let add_platform = match &command {
            DeviceCommand::AddBase { platform, .. } => *platform,
            _ => None,
        };
        let adds = matches!(command, DeviceCommand::AddBase { .. });
        self.device_act(&worktree.clone(), command, cx, move |this, result, cx| {
            let off = (this.devices.asked.get(&worktree)).is_some_and(|asked| asked.called_off);
            let refused = match result {
                // The base is made all the same, for the next time.
                _ if off && adds => None,
                ActResult::Done {
                    created: Some(Created::Device(done)),
                    ..
                } if adds => {
                    let open = DeviceCommand::Open {
                        platform: add_platform,
                        base: Some(done.id),
                    };
                    return this.ask_for_device(worktree, open, cx);
                }
                ActResult::Done { .. } => None,
                ActResult::Rejected { reason } => Some(refusal(reason)),
            };
            let went = refused.is_none();
            let starts = this.device_active(&worktree, cx);
            let asked = this.devices.asked.entry(worktree.clone()).or_default();
            asked.refused = refused;
            asked.answered = true;
            // It stays on its way until chasmd's next word shows it there.
            let made = went && !(off && adds);
            asked.opening = made && !starts;
            asked.called_off = made && off;
            if asked.opening {
                this.stop_expecting(worktree.clone(), cx);
            }
            if made && off {
                this.shut_device(&worktree, cx);
            }
            cx.notify();
        });
    }

    /// Gives up on a device chasmd agreed to open and then says nothing of,
    /// which may have failed before it was heard of.
    fn stop_expecting(&mut self, worktree: WorktreeRef, cx: &mut Context<Self>) {
        const HEARD: Duration = Duration::from_secs(2);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HEARD).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(asked) = this.devices.asked.get_mut(&worktree) {
                    if asked.opening && asked.answered {
                        (asked.opening, asked.called_off) = (false, false);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Calls off a device that is on its way, whether chasmd has it yet or
    /// not.
    fn call_off(&mut self, worktree: &WorktreeRef, cx: &mut Context<Self>) {
        if !self.device_active(worktree, cx)
            && let Some(asked) = self.devices.asked.get_mut(worktree)
            && asked.opening
            && !asked.answered
        {
            // It is closed once it is known to be there.
            asked.called_off = true;
            return cx.notify();
        }
        self.shut_device(worktree, cx);
    }

    /// The model and system `command` opens or adds, and whether it is to be
    /// prepared first, as far as that is known.
    fn kind_of(&self, command: &DeviceCommand, cx: &App) -> Option<((String, String), bool)> {
        let bases = &self.devices_known(cx)?.bases;
        let base = match command {
            DeviceCommand::AddBase {
                model: Some(model),
                system: Some(system),
                ..
            } => return Some(((model.clone(), system.clone()), true)),
            DeviceCommand::Open { base: Some(id), .. } => bases.iter().find(|b| b.id == *id)?,
            // chasmd chooses, where there is a choice.
            DeviceCommand::Open {
                base: None,
                platform,
            } => {
                let mut matching = bases
                    .iter()
                    .filter(|b| platform.is_none_or(|p| b.platform == p));
                match (matching.next(), matching.next()) {
                    (Some(only), None) => only,
                    _ => return None,
                }
            }
            _ => return None,
        };
        let ready = matches!(base.state, DeviceBaseState::Ready { .. });
        Some(((base.model.clone(), base.system.clone()), !ready))
    }

    /// Deletes the worktree's device and opens another of its kind. The old
    /// one goes only once it is known that the other can be made.
    fn start_over(&mut self, worktree: &WorktreeRef, cx: &mut Context<Self>) {
        if !self.hub.read(cx).state().can_act() {
            return self.hint(CHASMD_AWAY, cx);
        }
        let Some(all) = self.devices_known(cx) else {
            return;
        };
        let Some(row) = lease::row_of(all, worktree) else {
            return;
        };
        let known = all.bases.iter().find(|b| Some(&b.id) == row.base.as_ref());
        let base = known.map(|b| b.id.clone());
        let (platform, model, system) = (row.platform, row.model.clone(), row.system.clone());
        self.replace_with(worktree, platform, base, model, system, cx);
    }

    /// Has a device of the kind `new` take the place of `old`, as the user
    /// agreed.
    pub(in crate::shell) fn replace_kind(
        &mut self,
        worktree: &WorktreeRef,
        old: &Replaced,
        new: &Kind,
        cx: &mut Context<Self>,
    ) {
        if !self.hub.read(cx).state().can_act() {
            return self.hint(CHASMD_AWAY, cx);
        }
        let row = (self.devices_known(cx)).and_then(|all| lease::row_of(all, worktree));
        // Only the device the user was told of is deleted. chasmd refuses the
        // new one if there is another by now.
        if row.is_none_or(|row| row.id != old.id) {
            return self.open_new(worktree.clone(), new, cx);
        }
        self.show_device(worktree, cx);
        let (model, system) = (new.model.clone(), new.system.clone());
        self.replace_with(worktree, new.platform, new.base.clone(), model, system, cx);
    }

    /// Deletes the worktree's device and opens one from `base`, which is made
    /// first if there is none.
    fn replace_with(
        &mut self,
        worktree: &WorktreeRef,
        platform: DevicePlatform,
        base: Option<String>,
        model: String,
        system: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(base) = base {
            return self.replace_device(worktree, platform, base, cx);
        }
        let add = DeviceCommand::AddBase {
            platform: Some(platform),
            model: Some(model),
            system: Some(system),
            apps: Vec::new(),
        };
        let at = worktree.clone();
        self.device_do(worktree, add, cx, move |this, base, cx| {
            this.replace_device(&at, platform, base, cx)
        });
    }

    fn replace_device(
        &mut self,
        worktree: &WorktreeRef,
        platform: DevicePlatform,
        base: String,
        cx: &mut Context<Self>,
    ) {
        let at = worktree.clone();
        let delete = DeviceCommand::Close { delete: true };
        self.device_do(worktree, delete, cx, move |this, _, cx| {
            this.ask_for_device(
                at,
                DeviceCommand::Open {
                    base: Some(base),
                    platform: Some(platform),
                },
                cx,
            )
        });
    }

    /// Shuts the worktree's device down, or gives up its place in the
    /// queue. What is on it stays.
    pub(in crate::shell) fn shut_device(&mut self, worktree: &WorktreeRef, cx: &mut Context<Self>) {
        if !self.hub.read(cx).state().can_act() {
            return self.hint(CHASMD_AWAY, cx);
        }
        let close = DeviceCommand::Close { delete: false };
        let row = self
            .devices_known(cx)
            .and_then(|all| lease::row_of(all, worktree));
        if !row.is_some_and(lease::is_coming) {
            return self.device_tell(worktree, close, cx);
        }
        // Whatever chasmd is at has to end first, which can take seconds.
        self.devices
            .asked
            .entry(worktree.clone())
            .or_default()
            .called_off = true;
        cx.notify();
        let at = worktree.clone();
        self.device_act(worktree, close, cx, move |this, result, cx| {
            if let ActResult::Rejected { reason } = result {
                this.devices.asked.entry(at).or_default().called_off = false;
                this.tell_refusal(reason, cx);
            }
        });
    }

    /// Closes the worktree's device and opens the same one again.
    fn reopen_device(&mut self, worktree: &WorktreeRef, cx: &mut Context<Self>) {
        if !self.hub.read(cx).state().can_act() {
            return self.hint(CHASMD_AWAY, cx);
        }
        let at = worktree.clone();
        let close = DeviceCommand::Close { delete: false };
        self.device_do(worktree, close, cx, move |this, _, cx| {
            this.ask_for_device(
                at,
                DeviceCommand::Open {
                    base: None,
                    platform: None,
                },
                cx,
            )
        });
    }

    /// Does what needs no more than a word if it fails.
    pub(super) fn device_tell(
        &mut self,
        worktree: &WorktreeRef,
        command: DeviceCommand,
        cx: &mut Context<Self>,
    ) {
        self.device_do(worktree, command, cx, |_, _, _| {});
    }

    /// The same, and goes on with the ID of what it was done to.
    fn device_do(
        &mut self,
        worktree: &WorktreeRef,
        command: DeviceCommand,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, String, &mut Context<Self>) + 'static,
    ) {
        self.device_act(worktree, command, cx, |this, result, cx| match result {
            ActResult::Done {
                created: Some(Created::Device(done)),
                ..
            } => then(this, done.id, cx),
            ActResult::Done { .. } => {}
            ActResult::Rejected { reason } => this.tell_refusal(reason, cx),
        });
    }

    fn tell_refusal(&mut self, reason: Rejection, cx: &mut Context<Self>) {
        let DeviceProblem { message, hint, .. } = refusal(reason);
        let message = crate::fmt::capitalised(&message);
        self.hint(format!("{message}. {hint}").trim().to_owned(), cx);
    }

    fn device_act(
        &mut self,
        worktree: &WorktreeRef,
        command: DeviceCommand,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, ActResult, &mut Context<Self>) + 'static,
    ) {
        let call = DeviceCall {
            worktree: Some(worktree.clone()),
            from: None,
            command,
        };
        self.act_then(Action::Device(call), cx, |this, _, result, cx| {
            then(this, result, cx)
        });
    }

    /// Shows the worktree's pane beside its chats, where the keyboard stays.
    pub(super) fn show_device(&mut self, worktree: &WorktreeRef, cx: &mut Context<Self>) {
        self.unmaximise_beside(cx);
        self.close_changes(cx);
        // The browser would show in its place.
        if let Some(owner) = self.browser_shown_for(cx) {
            self.collapse_browser(owner, cx);
        }
        self.set_device_open(worktree, true, cx);
    }

    /// Hides the pane. The device stays as it is for a while, which is said,
    /// since it takes the memory it took.
    pub(super) fn hide_device(
        &mut self,
        worktree: &WorktreeRef,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let had_keys = self.device_has_keys(window, cx);
        if self.device_shown(cx) {
            self.unmaximise_beside(cx);
        }
        self.set_device_open(worktree, false, cx);
        self.focus_selected |= had_keys;
        let still = (self.devices_known(cx))
            .and_then(|all| lease::mark(lease::row_of(all, worktree)?))
            .map(|(mark, says)| match mark {
                Mark::Runs => format!(
                    "{}. It closes after {}",
                    says.replace(" is running", " is still running"),
                    lease::unused_for()
                ),
                Mark::Coming | Mark::Agent | Mark::Asked => says.to_string(),
            });
        if let Some(still) = still {
            let close = ToastAction::CloseDevice(worktree.clone());
            self.toast(still, Some(close), cx);
        }
    }

    pub(super) fn set_device_open(
        &mut self,
        worktree: &WorktreeRef,
        open: bool,
        cx: &mut Context<Self>,
    ) {
        self.settle_device(worktree, cx);
        if !open {
            self.devices.driven.remove(worktree);
        }
        if self.devices.opened.set(worktree, open) {
            self.ui_dirty = true;
            self.save_ui_state(cx);
        }
        cx.notify();
    }

    /// Forgets the panes of worktrees that are gone, whose devices chasmd
    /// deletes.
    pub(in crate::shell) fn forget_gone_devices(&mut self) {
        let here = |w: &WorktreeRef| !workspace::gone(&self.all, w);
        self.devices.panes.retain(|w, _| here(w));
        self.devices.asked.retain(|w, _| here(w));
        self.ui_dirty |= self.devices.opened.retain(here);
    }

    /// Does what a button of the worktree's pane offers.
    pub(super) fn take_offer(
        &mut self,
        offer: &Offer,
        worktree: &WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match offer {
            Offer::Open | Offer::Retry => self.start_device(worktree, window, cx),
            Offer::Choose => self.open_palette(Some(List::Devices), window, cx),
            Offer::Cancel => {
                self.focus_selected |= self.device_has_keys(window, cx);
                self.call_off(worktree, cx)
            }
            Offer::Close => {
                self.focus_selected |= self.device_has_keys(window, cx);
                self.shut_device(worktree, cx)
            }
            Offer::Reopen => self.reopen_device(worktree, cx),
            Offer::CloseOther { worktree, .. } => self.shut_device(worktree, cx),
            Offer::StartOver { .. } => self.start_over(worktree, cx),
        }
    }

    /// What the worktree has of a device, by chasmd's latest word.
    pub(super) fn device_lease(&self, worktree: &WorktreeRef, cx: &App) -> Option<Lease> {
        let all = self.devices_known(cx)?;
        let asked = self.devices.asked.get(worktree).cloned();
        let name = |w: &WorktreeRef| self.worktree_name(w);
        Some(lease::of(all, worktree, &asked.unwrap_or_default(), &name))
    }

    pub(super) fn worktree_name(&self, worktree: &WorktreeRef) -> String {
        match self.all.worktree(worktree) {
            Some((_, group)) => group.label.clone(),
            None => crate::paths::basename(&worktree.path).to_owned(),
        }
    }

    /// The devices that run or are about to, by worktree.
    pub(in crate::shell) fn device_marks(
        &self,
        cx: &App,
    ) -> HashMap<WorktreeRef, (Mark, SharedString)> {
        (self.devices_known(cx).into_iter())
            .flat_map(|all| &all.devices)
            .filter_map(|row| Some((row.worktree.clone(), lease::mark(row)?)))
            .collect()
    }

    /// The kinds of devices to choose from for the selected worktree, and
    /// what to say without any.
    pub(in crate::shell) fn device_kinds(&self, cx: &App) -> (Vec<Kind>, SharedString) {
        let Some(all) = self.devices_known(cx) else {
            return (Vec::new(), "Devices are off.".into());
        };
        let looking = if !all.platforms.is_empty() {
            all.platforms.iter().any(|s| !s.looked)
        } else {
            !all.looked
        };
        let none = match lease::blocking_problem(all, None) {
            Some(problem) => {
                let message = crate::fmt::capitalised(&problem.message);
                let hint = lease::plain(&problem.hint);
                if hint.is_empty() {
                    format!("{message}.").into()
                } else {
                    format!("{message}. {hint}").into()
                }
            }
            None if !looking => {
                "No iOS Simulator or Android Emulator is installed. Install an iOS Simulator in \
                 Xcode (Settings → Components) or an Android system image in Android Studio."
                    .into()
            }
            None => "Looking for devices…".into(),
        };
        (lease::kinds(all, self.selected_worktree().as_ref()), none)
    }

    /// The button in the header of the chat `id` that shows and hides the
    /// device of its worktree, with a dot while it runs unseen. It is there
    /// in projects that are for devices, and wherever a worktree has a device.
    pub(in crate::shell) fn device_button(
        &self,
        id: SessionId,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let all = self.devices_known(cx)?;
        let worktree = self.selected_worktree()?;
        let row = lease::row_of(all, &worktree);
        let shown = self.device_shown(cx);
        let is_device_project = all.projects.contains(&worktree.project)
            || !lease::project_platforms(all, &worktree.project).is_empty();
        if row.is_none() && !shown && !is_device_project {
            return None;
        }
        let mark = row.and_then(lease::mark);
        let label: SharedString = match &mark {
            _ if shown => "Hide the device".into(),
            Some((_, says)) => format!("{says}. Show it").into(),
            None => "Open a device beside the chat".into(),
        };
        let name = SharedString::from(format!("device-{id}"));
        let dot = mark.filter(|_| !shown).map(|(mark, _)| {
            div()
                .debug_selector(|| "device-dot".into())
                .absolute()
                .top(style::r(3.))
                .right(style::r(3.))
                .size(style::r(6.))
                .rounded_full()
                .bg(mark.color())
        });
        Some(
            pane_button(name.clone(), Icon::Device, label, Cmd::ToggleDevice, true)
                .relative()
                .children(crate::dev_control::maybe_target(|| name))
                // Lit while its pane shows, as a pressed toggle.
                .when(shown, |button| button.bg(style::sel()))
                .children(dot)
                .on_click(
                    cx.listener(|shell, _: &ClickEvent, window, cx| {
                        shell.toggle_device(window, cx)
                    }),
                ),
        )
    }
}

fn refusal(reason: Rejection) -> DeviceProblem {
    match reason {
        Rejection::Device(problem) => problem,
        other => DeviceProblem {
            message: crate::actions::draft::describe(&other),
            ..DeviceProblem::default()
        },
    }
}
