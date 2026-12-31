//! The pane's place in the window: beside the chats and terminals of its
//! device's worktree, where a chat's browser goes. Only one of the two
//! shows.

use std::collections::{HashMap, HashSet};

use chasm_device_protocol::{Fold, Orientation};
use chasm_model::SessionId;
use chasm_protocol::layout::Direction;
use chasm_protocol::{DeviceCommand, DevicesSnapshot, SessionStatus, WorktreeRef};
use gpui::{AnyElement, AppContext as _, Context, Div, Entity, IntoElement as _, Window, div};

use super::super::Shell;
use super::super::browser::Beside;
use super::lease::{self, Card, Lease, Told};
use super::line::Work;
use super::link::Target;
use super::{DeviceEvent, DevicePane, Opened};
use crate::chat::attachments::Pending;
use crate::sidebar::model::agent_name;
use crate::workspace::Selection;
use gpui::prelude::*;

/// The device panes of this window.
#[derive(Default)]
pub(in crate::shell) struct Devices {
    /// chasmd's word on every device, where one can be shown.
    pub(super) topic: Option<crate::sync::Lease>,
    /// The worktrees whose pane is open.
    pub(in crate::shell) opened: Opened,
    /// The panes of worktrees, each made when it is first shown. One that is
    /// hidden stays, for it to come back as it was.
    pub(super) panes: HashMap<WorktreeRef, Entity<DevicePane>>,
    pub(super) asked: HashMap<WorktreeRef, lease::Asked>,
    /// The models whose looks were read.
    pub(super) learnt: HashSet<String>,
    /// Panes that agents' use of a device opens.
    pub(super) unasked: super::unasked::Unasked,
    /// Panes whose state [`Shell::drive_device`] says, and not chasmd.
    pub(super) driven: HashSet<WorktreeRef>,
}

impl Devices {
    pub(in crate::shell) fn new(topic: Option<crate::sync::Lease>) -> Self {
        Self {
            topic,
            ..Self::default()
        }
    }
}

impl Shell {
    pub(super) fn device_pane(
        &mut self,
        worktree: WorktreeRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<DevicePane> {
        if let Some(pane) = self.devices.panes.get(&worktree) {
            return pane.clone();
        }
        let pane = cx.new(|cx| DevicePane::new(self.paths.clone(), worktree.clone(), window, cx));
        let at = worktree.clone();
        cx.subscribe_in(
            &pane,
            window,
            move |shell, _, event, window, cx| match event {
                DeviceEvent::Hide => shell.hide_device(&at, window, cx),
                DeviceEvent::Take(offer) => shell.take_offer(offer, &at, window, cx),
                DeviceEvent::Decline => shell.device_tell(&at, DeviceCommand::DeclineAsk {}, cx),
                DeviceEvent::Maximise(max) => shell.maximise_beside(Some(*max), window, cx),
                DeviceEvent::Leave => {
                    shell.unmaximise_beside(cx);
                    shell.focus_selected = true;
                    cx.notify();
                }
                DeviceEvent::Attach(chat, png, name) => {
                    shell.attach_screenshot(*chat, png.clone(), name.clone(), cx)
                }
                DeviceEvent::Done(what) => shell.toast(what.clone(), None, cx),
                DeviceEvent::Failed(why) => shell.hint(why.clone(), cx),
                DeviceEvent::Turn {
                    session,
                    wall_ms,
                    files,
                } => shell.show_device_turn(&at, session, *wall_ms, *files, window, cx),
                DeviceEvent::Send(chat, note) => shell.attach_moment(*chat, (**note).clone(), cx),
                DeviceEvent::Source(path, line) => {
                    let open = crate::chat::OpenFile {
                        worktree: at.clone(),
                        path: path.clone(),
                        line: *line,
                    };
                    shell.open_file(&open, window, cx)
                }
                // Unless something else is over the tabs by now.
                DeviceEvent::NoteSent => {
                    if shell.device_shown_for(cx).as_ref() == Some(&at) {
                        shell.unmaximise_beside(cx)
                    }
                }
            },
        )
        .detach();
        self.devices.panes.insert(worktree, pane.clone());
        pane
    }

    pub(super) fn chat_beside_device(&self) -> Option<SessionId> {
        self.chat_in_view().or_else(|| {
            let tab = self.tab.as_ref().filter(|_| self.loose.is_none())?;
            (tab.visible().iter()).find_map(|(_, binding)| Selection::from(binding).agent())
        })
    }

    /// The pane on show.
    pub(super) fn shown_device_pane(&self, cx: &gpui::App) -> Option<&Entity<DevicePane>> {
        self.devices.panes.get(&self.device_shown_for(cx)?)
    }

    /// Adds the picture `png` to the message being written in `chat`.
    fn attach_screenshot(
        &mut self,
        chat: Option<SessionId>,
        png: Vec<u8>,
        name: String,
        cx: &mut Context<Self>,
    ) {
        let Some(chat) = chat else {
            return self.hint("No chat is open to add the screenshot to.", cx);
        };
        let picture = Pending::Image {
            bytes: png,
            name: Some(name),
        };
        self.add_to_message(chat, vec![picture], cx);
    }

    /// Adds `files` to the message being written in `chat`, and says so where
    /// that can't be seen: the chat is under the device, or the user has gone
    /// to another since.
    pub(super) fn add_to_message(
        &mut self,
        chat: SessionId,
        files: Vec<Pending>,
        cx: &mut Context<Self>,
    ) {
        (self.actions).update(cx, |actions, cx| actions.import(chat, files, cx));
        if self.chat_beside_device() != Some(chat) {
            let title = self.all.agent(chat).filter(|row| row.titled);
            let to = title.map_or("the chat it is for".into(), |row| {
                format!("“{}”", row.title)
            });
            self.toast(format!("Added to your message in {to}"), None, cx);
        } else if self.beside_maximised() {
            self.toast("Added to your message in the chat", None, cx);
        }
    }

    /// The worktree whose device shows beside what is selected.
    fn device_shown_for(&self, cx: &gpui::App) -> Option<WorktreeRef> {
        if self.page_open()
            || self.shown_changes().is_some()
            || self.browser_shown_for(cx).is_some()
        {
            return None;
        }
        (self.selected_worktree())
            .filter(|w| self.devices.opened.contains(w))
            .filter(|w| self.devices.driven.contains(w) || self.devices_on(cx))
    }

    pub(in crate::shell) fn device_shown(&self, cx: &gpui::App) -> bool {
        self.device_shown_for(cx).is_some()
    }

    /// Whether the device beside the chat has the keyboard.
    pub(in crate::shell) fn device_has_keys(&self, window: &Window, cx: &gpui::App) -> bool {
        let pane = (self.device_shown_for(cx)).and_then(|w| self.devices.panes.get(&w));
        pane.is_some_and(|pane| pane.read(cx).focus.contains_focused(window, cx))
    }

    /// Gives the device beside the chat the keyboard. Whether there is one.
    pub(in crate::shell) fn focus_device(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let pane = (self.device_shown_for(cx)).and_then(|w| self.devices.panes.get(&w));
        let Some(pane) = pane else {
            return false;
        };
        let focus = pane.read(cx).focus.clone();
        window.focus(&focus, cx);
        true
    }

    /// What the control strip calls the agent of `session`: the chat it is
    /// beside, else the chat's title, or its harness while it has none.
    fn device_user(&self, session: &str) -> Option<String> {
        let id = session.parse().ok()?;
        if self.chat_in_view() == Some(id) {
            return Some("The agent".to_owned());
        }
        let row = self.all.agent(id)?;
        Some(match row.titled {
            true => format!("“{}”", row.title),
            false => format!("Untitled {} chat", row.harness.display_name()),
        })
    }

    /// Puts the pane shown away, as its × does.
    pub(in crate::shell) fn hide_shown_device(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(worktree) = self.device_shown_for(cx) {
            self.hide_device(&worktree, window, cx);
        }
    }

    /// Tells each device whether it can be seen, so that one that can't
    /// costs nothing.
    pub(in crate::shell) fn park_devices(&self, cx: &mut Context<Self>) {
        if self.devices.panes.is_empty() {
            return;
        }
        let shown = self.device_shown_for(cx).filter(|_| self.host_visible());
        for (worktree, pane) in &self.devices.panes {
            let shown = shown.as_ref() == Some(worktree);
            pane.update(cx, |pane, cx| pane.set_shown(shown, cx));
        }
    }

    /// Tells each pane what its worktree has of a device.
    fn tell_devices(&mut self, cx: &mut Context<Self>) {
        for (worktree, pane) in &self.devices.panes {
            if self.devices.driven.contains(worktree) {
                continue;
            }
            let asked = self
                .devices
                .asked
                .get(worktree)
                .cloned()
                .unwrap_or_default();
            let told = (self.devices_known(cx)).map(|all| Told::of(all, worktree, &asked));
            if let Some(lease) = self.device_lease(worktree, cx) {
                pane.update(cx, |pane, cx| {
                    pane.tell(told.unwrap_or_default(), cx);
                    pane.set_lease(lease, cx)
                });
            }
        }
    }

    pub(in crate::shell) fn device_split(
        &mut self,
        pane: AnyElement,
        toasts: Option<Div>,
        resources: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<Div>) {
        let shown = self.device_shown_for(cx);
        let device = shown.map(|worktree| self.device_pane(worktree, window, cx));
        self.tell_devices(cx);
        self.park_devices(cx);
        let Some(device) = device else {
            return (pane, toasts);
        };
        let session = device.read(cx).controlling_session().map(str::to_owned);
        let row = (session.as_deref()).and_then(|s| self.all.agent(s.parse().ok()?));
        let work = match row.map(|row| &row.status) {
            Some(SessionStatus::Working {}) if !self.hub.read(cx).as_of().lost() => Work::Turn,
            Some(SessionStatus::Blocked {}) => Work::Asks,
            _ => Work::None,
        };
        let name = session.and_then(|session| self.device_user(&session));
        let asks = (device.read(cx).told.ask.as_ref()).map(|ask| ask.session.to_string());
        let asks = asks.and_then(|session| self.device_user(&session));
        let maximised = self.beside_maximised();
        let covered = self.covers_native(resources, cx);
        let names = (device.read(cx).timeline.sessions())
            .filter_map(|s| Some((s.to_owned(), self.device_user(s)?.into())))
            .collect();
        let chat =
            (self.chat_beside_device()).map(|id| (id, agent_name(self.all.agent(id)).into()));
        let chat_working = chat
            .as_ref()
            .and_then(|(id, _)| self.all.agent(*id))
            .is_some_and(|row| row.status == SessionStatus::Working {})
            && !self.hub.read(cx).as_of().lost();
        device.update(cx, |device, cx| {
            device.timeline.set_names(names);
            device.chat = chat;
            if device.chat_working != chat_working {
                device.chat_working = chat_working;
                cx.notify();
            }
            device.agent = name.map(Into::into);
            device.following.work = work;
            device.asks = asks.map(Into::into);
            device.maximised = maximised;
            device.covered = covered;
        });
        if maximised {
            return (self.over_tabs(device, cx), toasts);
        }
        let chat = div().relative().flex().child(pane).children(toasts);
        let split = self
            .browser_layout(
                Beside::Device,
                Direction::Right,
                chat,
                div().child(device),
                cx,
            )
            .into_any_element();
        (split, None)
    }

    /// Opens the device of the selected worktree in the state `words` name,
    /// for the dev control's `device`:
    ///
    /// `says FILE`, as the `DevicesSnapshot` in it does, `booting STEP…`, `problem MESSAGE… [| HINT…]`,
    /// `run DEVICE_ID RUN_ID`, `turn portrait|landscape`, `focus`, `close`,
    /// or `state`, which changes nothing. Answers what the pane is at. Until
    /// it closes, the pane shows that and not what chasmd says.
    pub(crate) fn drive_device(
        &mut self,
        words: &[&str],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        if !super::has_devices(cx) {
            return Err("devices are shown only on macOS".into());
        }
        if !self.host.id().is_local() {
            return Err("a server's worktrees have no devices".into());
        }
        let worktree = self.selected_worktree().ok_or("no worktree is selected")?;
        let mut told = None;
        let lease = match words {
            ["close"] => {
                self.hide_shown_device(window, cx);
                return Ok(String::new());
            }
            ["state" | "focus" | "turn" | "fold" | "unfold", ..] => None,
            ["says", file] => {
                let said = std::fs::read(file).map_err(|e| e.to_string())?;
                let all: DevicesSnapshot =
                    serde_json::from_slice(&said).map_err(|e| e.to_string())?;
                told = Some(Told::of(&all, &worktree, &Default::default()));
                let name = |w: &WorktreeRef| self.worktree_name(w);
                Some(lease::of(&all, &worktree, &Default::default(), &name))
            }
            ["booting", step @ ..] => Some(Lease::Held(Card::busy(step.join(" ")))),
            ["problem", rest @ ..] => {
                let said = rest.join(" ");
                let (message, hint) = said.split_once('|').unwrap_or((&said, ""));
                let card = Card::trouble(message.trim().to_owned());
                Some(Lease::Held(card.hint(hint.trim().to_owned())))
            }
            ["run", device_id, run_id] => Some(Lease::Running(Target {
                device_id: (*device_id).to_owned(),
                run_id: (*run_id).to_owned(),
            })),
            _ => return Err("usage: device says FILE|booting STEP|problem MESSAGE [| HINT]|run DEVICE RUN|turn portrait|landscape|fold|unfold|focus|state|close".into()),
        };
        if lease.is_none() && !self.devices.panes.contains_key(&worktree) {
            return Err("no device is open".into());
        }
        let pane = self.device_pane(worktree.clone(), window, cx);
        if let Some(lease) = lease {
            if !self.device_shown(cx) {
                self.show_device(&worktree, cx);
            }
            self.devices.driven.insert(worktree);
            pane.update(cx, |pane, cx| {
                if let Some(told) = told {
                    pane.tell(told, cx);
                }
                pane.set_lease(lease, cx)
            });
        }
        match words {
            ["focus"] => {
                let focus = pane.read(cx).focus.clone();
                window.focus(&focus, cx);
            }
            ["turn", to] => {
                let to = match *to {
                    "landscape" => Orientation::LandscapeRight,
                    _ => Orientation::Portrait,
                };
                pane.update(cx, |pane, cx| pane.rotate(to, cx));
            }
            ["fold"] => pane.update(cx, |pane, cx| pane.fold(Fold::Closed, cx)),
            ["unfold"] => pane.update(cx, |pane, cx| pane.fold(Fold::Open, cx)),
            _ => {}
        }
        cx.notify();
        let pane = pane.read(cx);
        let screen = pane.placed.get().map(|p| p.screen);
        Ok(format!(
            "phase={:?} control={:?} picture={:?} screen={screen:?}",
            pane.phase(),
            pane.control(),
            pane.frames.size(),
        ))
    }
}
