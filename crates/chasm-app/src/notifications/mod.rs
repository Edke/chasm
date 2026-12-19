//! Banners and sounds for agents that need the user or finished and for
//! programs' notifications in shells (OSC 9 and 777), the Dock's count,
//! and routing a clicked banner to its agent or shell.
//!
//! [`Notifier`] is an app global. It follows chasmd's attention edges
//! through [`SyncHub`], decides with [`policy::Policy`] against the current
//! `Index` and what the main window shows, posts through
//! [`chasm_ui::notify`] and plays sounds through [`chasm_ui::sound`].
//! Banners are off until the user turns them on from the app menu, the
//! command palette or Settings; the choice is kept per channel in its data
//! directory.
//! Sounds follow `notifications.sound` alone, with or without banners.

#[cfg(target_os = "linux")]
mod activation;
mod content;
mod policy;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use chasm_client::View;
use chasm_config::NotificationSounds;
use chasm_core::channel::ChannelPaths;
use chasm_model::{SessionId, TerminalId};
use chasm_protocol::{FetchBody, FetchReq, Key, PeekPreview, Row, Topic};
use chasm_ui::notify::{self, Content, PostOutcome, Status, Tag};
use chasm_ui::sound;
use gpui::{
    App, AppContext as _, Context, Entity, Global, PromptLevel, Subscription, Task, WindowHandle,
    WindowId, actions,
};
use policy::{Banner, Policy, SoundGate};

use crate::shell::Root;
use crate::sync::{AttentionEdge, AttentionEdges, Lease, SyncHub};
use crate::workspace::Selection;

actions!(notifications, [EnableBanners, DisableBanners]);

/// What a terminal's banner tags its terminal ID with, where an agent's
/// has its session ID.
const TERMINAL_TAG: &str = "terminal:";

/// The file whose presence turns banners on for the channel.
const ENABLED_FILE: &str = "app-banners-enabled";

/// macOS's System Settings at its Notifications pane.
const SYSTEM_NOTIFICATIONS_URL: &str =
    "x-apple.systempreferences:com.apple.Notifications-Settings.extension";

/// Whether banners show, as Settings tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Banners {
    On,
    Off,
    /// The system refuses them, whether the user turned them `on` or not.
    Denied {
        on: bool,
    },
    /// The system can't show them: no app bundle on macOS, no
    /// notification server on Linux.
    Unavailable,
}

impl Banners {
    fn of(enabled: bool, status: Option<Status>) -> Self {
        match status {
            Some(Status::Unavailable) => Self::Unavailable,
            Some(Status::Denied | Status::Authorized { alerts: false, .. }) => {
                Self::Denied { on: enabled }
            }
            _ if enabled => Self::On,
            _ => Self::Off,
        }
    }
}

pub struct Notifier {
    hub: Entity<SyncHub>,
    index: Lease,
    workspace: Lease,
    channel: String,
    enabled_file: PathBuf,
    /// The user turned banners on.
    enabled: bool,
    /// Counts the times banners were turned on, so only the latest
    /// request's answer is acted on.
    opt_ins: u64,
    policy: Policy,
    sound_gate: SoundGate,
    /// Wakes when the next burst is due.
    timer: Option<Task<()>>,
    /// The count last put on the Dock.
    badge: Option<usize>,
    /// What the Dock leaves out as seen.
    seen: policy::Badge,
    /// The banners to take back once seen.
    posted: policy::Posted,
    /// The `Index` snapshot bursts were gathered against.
    index_snapshot: u64,
    /// The shell's window, while one is open.
    shell: Option<WindowHandle<Root>>,
    /// Following what [`Self::shell`] shows and whether it's active.
    shell_watch: Vec<Subscription>,
    /// A clicked banner's agent or shell, until the views can show it.
    click: Option<Selection>,
    /// A banner was clicked before the window was there to bring forward.
    raise: Option<Option<String>>,
}

struct GlobalNotifier(Entity<Notifier>);

impl Global for GlobalNotifier {}

impl Notifier {
    /// Starts following the channel's attention and sets the app menu.
    /// Call after [`notify::init`] and [`SyncHub::init`].
    pub fn init(paths: &ChannelPaths, cx: &mut App) {
        let hub = SyncHub::global(cx);
        let enabled_file = paths.data_dir.join(ENABLED_FILE);
        let enabled = cfg!(unix) && enabled_file.exists();
        let channel = paths.channel.to_string();
        let notifier = cx.new(|cx| {
            let (index, workspace) = hub.update(cx, |hub, cx| {
                (
                    hub.acquire(Topic::Index {}, cx),
                    hub.acquire(Topic::Workspace {}, cx),
                )
            });
            cx.subscribe(&hub, |this: &mut Self, _, edges: &AttentionEdges, cx| {
                this.edges(edges, cx)
            })
            .detach();
            cx.observe(index.cell(), |this, _, cx| this.index_changed(cx))
                .detach();
            cx.observe(workspace.cell(), |this, _, cx| this.route_click(cx))
                .detach();
            // chasmd taking actions again can let a click through.
            cx.observe(&hub, |this, _, cx| this.route_click(cx))
                .detach();
            Self {
                hub: hub.clone(),
                index,
                workspace,
                channel,
                enabled_file,
                enabled,
                opt_ins: 0,
                policy: Policy::default(),
                sound_gate: SoundGate::default(),
                timer: None,
                badge: None,
                seen: policy::Badge::default(),
                posted: policy::Posted::default(),
                index_snapshot: 0,
                shell: None,
                shell_watch: Vec::new(),
                click: None,
                raise: None,
            }
        });
        cx.set_global(GlobalNotifier(notifier.clone()));
        notify::on_click(cx, Self::on_click);
        if cfg!(unix) {
            cx.on_action(|_: &EnableBanners, cx| {
                Self::global(cx).update(cx, |this, cx| this.ask_to_enable(cx))
            });
            cx.on_action(|_: &DisableBanners, cx| {
                Self::global(cx).update(cx, |this, cx| this.set_enabled(false, cx))
            });
        }
        notifier.update(cx, |this, cx| {
            this.set_menus(cx);
            this.index_changed(cx);
            if this.enabled {
                this.restore(cx);
            }
        });
    }

    fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalNotifier>().0.clone()
    }

    /// The notifier, which notifies its observers when what
    /// [`Self::banners`] tells changes.
    pub(crate) fn try_global(cx: &App) -> Option<Entity<Self>> {
        (cx.try_global::<GlobalNotifier>()).map(|global| global.0.clone())
    }

    /// Whether the user turned banners on, where they can be.
    pub(crate) fn enabled(cx: &App) -> Option<bool> {
        let notifier = Self::try_global(cx).filter(|_| cfg!(unix))?;
        Some(notifier.read(cx).enabled)
    }

    /// Whether banners show, where they can be.
    pub(crate) fn banner_state(cx: &App) -> Option<Banners> {
        Some(Banners::of(Self::enabled(cx)?, notify::status(cx)))
    }

    /// Reads the system's permission again, as it may have changed in
    /// System Settings.
    pub(crate) fn reread(cx: &mut App) {
        if let Some(notifier) = Self::try_global(cx) {
            notifier.update(cx, |this, cx| this.refresh(cx));
        }
    }

    /// Opens System Settings at Notifications, where macOS keeps whether
    /// the app may show banners.
    pub(crate) fn open_system_settings(cx: &mut App) {
        cx.open_url(SYSTEM_NOTIFICATIONS_URL);
    }

    pub(crate) fn toggle(cx: &mut App) {
        Self::global(cx).update(cx, |this, cx| {
            if this.enabled {
                this.set_enabled(false, cx);
            } else {
                this.ask_to_enable(cx);
            }
        });
    }

    /// The count last put on the Dock.
    #[cfg(test)]
    pub(crate) fn badge(cx: &App) -> Option<usize> {
        Self::global(cx).read(cx).badge
    }

    /// Gives the notifier the main window: what it shows suppresses
    /// banners, and clicks open their agent there.
    pub fn attach(window: WindowHandle<Root>, cx: &mut App) {
        let notifier = Self::global(cx);
        let raise = notifier.update(cx, |this, _| {
            this.shell = Some(window);
            std::mem::take(&mut this.raise)
        });
        if let Some(token) = raise {
            Self::raise_window(window, token, cx);
        }
        // Permission may have changed in System Settings meanwhile.
        let watch = window
            .update(cx, |root, window, cx| {
                // What the window shows, and whether it's key, changes
                // what the Dock counts.
                let shell = root.shell().clone();
                notifier.update(cx, |_, cx| {
                    vec![
                        cx.observe(&shell, |this, _, cx| this.update_badge(cx)),
                        cx.observe_window_activation(window, |this, window, cx| {
                            if window.is_window_active() {
                                this.refresh(cx);
                                this.dismiss_stale(cx);
                            }
                        }),
                    ]
                })
            })
            .unwrap_or_default();
        notifier.update(cx, |this, _| this.shell_watch = watch);
        notifier.update(cx, |this, cx| {
            this.update_badge(cx);
            this.route_click(cx);
        });
    }

    /// Lets go of the main window once it closed: what it showed is no
    /// longer seen, and a click opens a new one.
    pub fn window_closed(id: WindowId, cx: &mut App) {
        let Some(notifier) = cx.try_global::<GlobalNotifier>().map(|g| g.0.clone()) else {
            return;
        };
        notifier.update(cx, |this, cx| {
            if this.shell.is_some_and(|shell| shell.window_id() == id) {
                this.shell = None;
                this.shell_watch.clear();
                this.update_badge(cx);
            }
        });
    }

    /// Shows banners as on or off in the app menu and Settings.
    fn set_menus(&self, cx: &mut Context<Self>) {
        crate::menu_bar::set_banners(cfg!(unix).then_some(self.enabled), cx);
        cx.notify();
    }

    /// Reads the permission again, then tells Settings.
    fn refresh(&self, cx: &mut Context<Self>) {
        let read = notify::refresh(cx);
        cx.spawn(async move |this, cx| {
            read.await;
            this.update(cx, |_, cx| cx.notify()).ok();
        })
        .detach();
    }

    fn index_changed(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.hub.read(cx).snapshots(&self.index);
        let current = current_rows(&self.hub, &self.index, cx).is_some();
        // What waits was gathered against a view that's gone, even if a
        // new snapshot replaced it within one batch.
        if !current || snapshot != self.index_snapshot {
            self.index_snapshot = snapshot;
            self.policy.reset();
            self.timer = None;
        }
        self.update_badge(cx);
        self.route_click(cx);
    }

    /// Puts the count on the Dock, leaving out what the user has seen,
    /// and takes back the banners gone stale.
    fn update_badge(&mut self, cx: &mut App) {
        let visible = self.visible_agents(cx);
        let count = current_rows(&self.hub, &self.index, cx).map_or(0, |rows| {
            (self.seen).count(rows.values(), |id| visible.contains(&id))
        });
        if self.badge != Some(count) {
            self.badge = Some(count);
            notify::set_badge(cx, count);
        }
        self.dismiss_stale(cx);
    }

    /// Takes back the banners whose agent or shell the user looks at in
    /// the active window, or whose agent no longer waits on their cause.
    fn dismiss_stale(&mut self, cx: &mut App) {
        let seen = if self.window_active(cx) {
            self.visible_leaves(cx)
        } else {
            Vec::new()
        };
        let rows = current_rows(&self.hub, &self.index, cx);
        let stale = self.posted.stale(rows, |leaf| seen.contains(&leaf));
        for leaf in stale {
            let id = match leaf {
                Selection::Agent(session) => session.to_string(),
                Selection::Terminal(terminal) => format!("{TERMINAL_TAG}{terminal}"),
            };
            if let Some(tag) = Tag::new(self.channel.clone(), id) {
                eprintln!("chasm-app: banner dismissed for {leaf:?}");
                notify::dismiss(cx, &tag);
            }
        }
    }

    /// The agents and shells the window shows now.
    fn visible_leaves(&self, cx: &App) -> Vec<Selection> {
        self.shell
            .and_then(|root| root.read(cx).ok())
            .map(|root| root.shell().read(cx).visible_leaves())
            .unwrap_or_default()
    }

    /// The agents the window shows now.
    fn visible_agents(&self, cx: &App) -> Vec<SessionId> {
        (self.visible_leaves(cx).into_iter())
            .filter_map(Selection::agent)
            .collect()
    }

    /// Whether banners post now. Sounds don't depend on it.
    fn banners(&self, cx: &App) -> bool {
        self.enabled && notify::opted_in(cx)
    }

    /// Whether the window is key, as its own activation events last told
    /// [`Shell`], so what it shows is what the user looks at. Asking the
    /// platform for the active window panics on Wayland while a window is
    /// still being created, which is when a shell's first notification
    /// reaches the badge.
    fn window_active(&self, cx: &App) -> bool {
        self.shell
            .and_then(|root| root.read(cx).ok())
            .is_some_and(|root| root.shell().read(cx).window_active())
    }

    /// Plays `sound` unless one played within [`policy::SOUND_GAP`].
    fn play(&mut self, sound: &chasm_config::NotificationSound, what: &str) {
        if self.sound_gate.allow(Instant::now()) {
            eprintln!("chasm-app: sound {} for {what}", sound.name());
            sound::play(sound);
        }
    }

    fn edges(&mut self, edges: &AttentionEdges, cx: &mut Context<Self>) {
        // A program's notification is told once and says all it needs.
        for edge in &edges.0 {
            if !cfg!(target_os = "linux")
                && let AttentionEdge::Notice {
                    terminal,
                    title,
                    body,
                } = edge
            {
                self.post_notice(*terminal, title, body, cx);
            }
        }
        // Attention edges count only against a current view; one arriving
        // before the view is lost with the connection anyway.
        if current_rows(&self.hub, &self.index, cx).is_none() {
            return;
        }
        let now = Instant::now();
        for edge in &edges.0 {
            self.policy.edge(edge, now);
        }
        self.arm(cx);
    }

    fn sounds<'a>(&self, cx: &'a App) -> Option<&'a NotificationSounds> {
        workspace_sounds(self.hub.read(cx).view(&self.workspace)?)
    }

    /// Posts a program's notification from `terminal` at once, unless the
    /// window shows that terminal to the user, and plays the shell sound
    /// unless the user is looking at it. One without a title takes its
    /// terminal's.
    fn post_notice(
        &mut self,
        terminal: TerminalId,
        title: &str,
        body: &str,
        cx: &mut Context<Self>,
    ) {
        let shown = self
            .visible_leaves(cx)
            .contains(&Selection::Terminal(terminal));
        if !(shown && self.window_active(cx))
            && let Some(sound) = self.sounds(cx).and_then(|sounds| sounds.shell.clone())
        {
            self.play(&sound, &format!("terminal {terminal}"));
        }
        if !self.banners(cx) {
            return;
        }
        if shown {
            eprintln!("chasm-app: no banner for terminal {terminal}: it is shown");
            return;
        }
        let Some(tag) = Tag::new(self.channel.clone(), format!("{TERMINAL_TAG}{terminal}")) else {
            return;
        };
        let title = match title {
            "" => current_rows(&self.hub, &self.index, cx)
                .and_then(|rows| match rows.get(&Key::Terminal { id: terminal }) {
                    Some(Row::Terminal(t)) => t.title.clone().or_else(|| t.foreground.clone()),
                    _ => None,
                })
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Shell".to_owned()),
            title => title.to_owned(),
        };
        let shown = Content {
            title,
            body: body.to_owned(),
            thread: format!("{TERMINAL_TAG}{terminal}"),
            ..Content::default()
        };
        let outcome = notify::post(cx, &tag, &shown);
        eprintln!("chasm-app: banner for terminal {terminal}: {outcome:?}");
        if outcome == PostOutcome::Posted {
            self.posted.shell(terminal);
        }
        if outcome == PostOutcome::NotAuthorized {
            self.refresh(cx);
        }
    }

    /// Wakes for the next burst due.
    fn arm(&mut self, cx: &mut Context<Self>) {
        let Some(due) = self.policy.next_due() else {
            self.timer = None;
            return;
        };
        self.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(due.saturating_duration_since(Instant::now()))
                .await;
            this.update(cx, |this, cx| this.post_due(cx)).ok();
        }));
    }

    fn post_due(&mut self, cx: &mut Context<Self>) {
        let visible = self.visible_agents(cx);
        let Some(rows) = current_rows(&self.hub, &self.index, cx) else {
            self.policy.reset();
            self.timer = None;
            return;
        };
        let banners = self
            .policy
            .due(Instant::now(), rows, |id| visible.contains(&id));
        let window_active = self.window_active(cx);
        let sound = self
            .sounds(cx)
            .and_then(|sounds| policy::burst_sound(&banners, sounds, window_active))
            .cloned();
        if let Some(sound) = sound {
            self.play(&sound, &format!("{} alerts", banners.len()));
        }
        if !self.banners(cx) {
            self.arm(cx);
            return;
        }
        // The banner says what the session's peek tells: the start of its
        // reply, or the call an approval waits on.
        let this = cx.entity().downgrade();
        for banner in banners.into_iter().filter(|banner| !banner.visible) {
            let what = FetchReq::Peek {
                session: banner.session,
                tail: 0,
                preview: true,
                before: None,
            };
            self.hub.update(cx, |hub, _| {
                hub.fetch_then(what, this.clone(), move |this, _, body, cx| {
                    let preview = match body {
                        Ok(FetchBody::Peek { preview, .. }) => preview,
                        _ => None,
                    };
                    this.post_banner(&banner, preview.as_ref(), cx);
                })
            });
        }
        self.arm(cx);
    }

    /// Posts `banner` with what `preview` tells, unless its cause went or
    /// its agent came into view while the peek was fetched.
    fn post_banner(
        &mut self,
        banner: &Banner,
        preview: Option<&PeekPreview>,
        cx: &mut Context<Self>,
    ) {
        if !self.banners(cx) {
            return;
        }
        let visible = self.visible_agents(cx);
        let Some(rows) = current_rows(&self.hub, &self.index, cx) else {
            return;
        };
        let Some(Row::Session(row)) = rows.get(&Key::Session { id: banner.session }) else {
            return;
        };
        if row.disposition.is_some()
            || row.effective_attention.as_ref().map(|a| &a.cause_id) != Some(&banner.cause_id)
            || visible.contains(&banner.session)
        {
            return;
        }
        let shown = content::content(row, rows, &banner.reason, preview);
        let Some(tag) = Tag::new(self.channel.clone(), banner.session.to_string()) else {
            return;
        };
        let outcome = notify::post(cx, &tag, &shown);
        eprintln!(
            "chasm-app: banner for {} ({}): {outcome:?}",
            banner.session, banner.cause_id
        );
        if outcome == PostOutcome::Posted {
            self.posted.agent(banner.session, &banner.cause_id);
        }
        if outcome == PostOutcome::NotAuthorized {
            // Allowed in System Settings since it was last read?
            self.refresh(cx);
        }
    }

    fn raise_window(shell: WindowHandle<Root>, token: Option<String>, cx: &mut App) {
        // Activation may call back into the app.
        cx.defer(move |cx| {
            cx.activate(true);
            shell
                .update(cx, |_, window, _| {
                    #[cfg(target_os = "linux")]
                    activation::activate(window, token.as_deref());
                    #[cfg(not(target_os = "linux"))]
                    {
                        let _ = token;
                        window.activate_window();
                    }
                })
                .ok();
        });
    }

    pub(crate) fn on_click(tag: Tag, token: Option<String>, cx: &mut App) {
        Self::global(cx).update(cx, |this, cx| this.clicked(&tag, token, cx));
    }

    fn clicked(&mut self, tag: &Tag, token: Option<String>, cx: &mut Context<Self>) {
        if cfg!(target_os = "linux") && !self.enabled {
            return;
        }
        if tag.channel() != self.channel {
            eprintln!(
                "chasm-app: ignored a banner of channel {} on channel {}",
                tag.channel(),
                self.channel
            );
            return;
        }
        let target = match tag.session().strip_prefix(TERMINAL_TAG) {
            Some(terminal) => terminal.parse().ok().map(Selection::Terminal),
            None => tag.session().parse().ok().map(Selection::Agent),
        };
        let Some(target) = target else {
            return;
        };
        eprintln!("chasm-app: banner clicked for {target:?}");
        self.click = Some(target);
        if let Some(shell) = self.shell {
            Self::raise_window(shell, token, cx);
        } else {
            // The window comes up, attaches and is raised with the token.
            self.raise = Some(token);
            cx.defer(|cx| {
                cx.activate(true);
                crate::app_window::show(cx);
            });
        }
        self.route_click(cx);
    }

    /// Opens the clicked banner's agent once the window is there and chasmd
    /// takes actions with both views current.
    fn route_click(&mut self, cx: &mut Context<Self>) {
        if self.shell.is_none() || self.click.is_none() || !self.can_route(cx) {
            return;
        }
        // After the window has followed the views that just changed.
        let this = cx.entity().downgrade();
        cx.defer(move |cx| {
            let Some((shell, target)) = this
                .update(cx, |this, cx| {
                    let shell = this.shell?;
                    this.can_route(cx).then_some(())?;
                    Some((shell, this.click.take()?))
                })
                .ok()
                .flatten()
            else {
                return;
            };
            shell
                .update(cx, |root, window, cx| {
                    (root.shell().clone())
                        .update(cx, |shell, cx| shell.open_from_banner(target, window, cx))
                })
                .ok();
        });
    }

    fn can_route(&self, cx: &App) -> bool {
        let hub = self.hub.read(cx);
        let current = |lease: &Lease| hub.view(lease).is_some_and(|(_, current)| current);
        hub.state().can_act() && current(&self.index) && current(&self.workspace)
    }

    /// Explains what turning banners on does, then does it.
    fn ask_to_enable(&mut self, cx: &mut Context<Self>) {
        let Some(shell) = self.shell else {
            self.set_enabled(true, cx);
            return;
        };
        // Menu actions run inside the window's update: prompt after it.
        cx.spawn(async move |this, cx| {
            let answer = shell.update(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Info,
                    "Turn on notification banners?",
                    Some(if cfg!(target_os = "linux") {
                        "Chasm shows a banner when an agent needs you or finishes while you aren't looking at it. Your desktop controls delivery."
                    } else {
                        "Chasm shows a banner when an agent needs you or finishes, or a \
                         program in a shell sends a notification, while you aren't \
                         looking at it. macOS asks for permission the first time."
                    }),
                    &["Turn On", "Cancel"],
                    cx,
                )
            });
            if let Ok(answer) = answer
                && answer.await == Ok(0)
            {
                this.update(cx, |this, cx| this.set_enabled(true, cx)).ok();
            }
        })
        .detach();
    }

    /// Keeps the choice for the next launch: banners are on while
    /// [`Self::enabled_file`] exists.
    fn store(&self, enabled: bool) -> std::io::Result<()> {
        if enabled {
            std::fs::create_dir_all(self.enabled_file.parent().expect("a data dir"))
                .and_then(|()| std::fs::write(&self.enabled_file, b""))
        } else {
            match std::fs::remove_file(&self.enabled_file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        }
    }

    fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if let Err(e) = self.store(enabled) {
            eprintln!(
                "chasm-app: can't store the banner choice in {}: {e}",
                self.enabled_file.display()
            );
            self.say("The banner choice couldn't be saved for next time.", cx);
        }
        self.enabled = enabled;
        self.set_menus(cx);
        if enabled {
            self.opt_ins += 1;
            let attempt = self.opt_ins;
            let request = notify::opt_in(cx);
            cx.spawn(async move |this, cx| {
                let result = request.await;
                eprintln!("chasm-app: banners turned on: {result:?}");
                this.update(cx, |this, cx| {
                    // The permission read with the request.
                    cx.notify();
                    if !this.enabled || this.opt_ins != attempt {
                        return;
                    }
                    let said = match result {
                        Ok(Status::Authorized { alerts: true, .. }) => return,
                        Ok(_) if cfg!(target_os = "linux") => {
                            "Desktop notifications are unavailable."
                        }
                        Ok(Status::Unavailable) => "Banners need Chasm to run as an app bundle.",
                        Ok(_) => {
                            this.say_denied(cx);
                            return;
                        }
                        Err(_) => {
                            // Posting stays off; so do the menu and the
                            // next launch.
                            if let Err(e) = this.store(false) {
                                eprintln!(
                                    "chasm-app: can't remove {}: {e}",
                                    this.enabled_file.display()
                                );
                            }
                            this.enabled = false;
                            this.set_menus(cx);
                            if cfg!(target_os = "linux") {
                                "Couldn't enable desktop notifications."
                            } else {
                                "macOS didn't answer the request to show banners."
                            }
                        }
                    };
                    this.say(said, cx);
                })
                .ok();
            })
            .detach();
        } else {
            notify::opt_out(cx);
            if cfg!(target_os = "linux") {
                self.click = None;
                self.raise = None;
            }
            eprintln!("chasm-app: banners turned off");
        }
    }

    /// Takes up a stored choice at launch. Asking can show the permission
    /// prompt, which only follows the user's own turning banners on: if
    /// macOS doesn't know the app yet, banners wait for that again.
    fn restore(&mut self, cx: &mut Context<Self>) {
        let read = notify::refresh(cx);
        cx.spawn(async move |this, cx| {
            let status = read.await;
            this.update(cx, |this, cx| {
                cx.notify();
                if !this.enabled {
                    return;
                }
                if status == Status::NotDetermined {
                    eprintln!("chasm-app: banners wait to be turned on again");
                    this.enabled = false;
                    this.set_menus(cx);
                } else {
                    notify::opt_in(cx).detach();
                }
            })
            .ok();
        })
        .detach();
    }

    fn say(&self, text: &'static str, cx: &mut App) {
        if let Some(shell) = self.shell {
            shell
                .update(cx, |root, _, cx| {
                    (root.shell().clone()).update(cx, |shell, cx| shell.say(text, cx))
                })
                .ok();
        }
    }

    /// Says macOS refuses banners, with a way to System Settings.
    fn say_denied(&self, cx: &mut App) {
        if let Some(shell) = self.shell {
            shell
                .update(cx, |root, _, cx| {
                    (root.shell().clone()).update(cx, |shell, cx| shell.say_banners_denied(cx))
                })
                .ok();
        }
    }
}

fn workspace_sounds(view: (&View, bool)) -> Option<&NotificationSounds> {
    let (View::Workspace(view), _) = view else {
        return None;
    };
    Some(&view.config.as_ref()?.notification_sounds)
}

#[test]
fn banners_tell_what_the_system_allows_before_the_users_choice() {
    let authorized = |alerts| {
        Some(Status::Authorized {
            alerts,
            badges: true,
        })
    };
    for enabled in [false, true] {
        assert_eq!(
            Banners::of(enabled, Some(Status::Unavailable)),
            Banners::Unavailable
        );
        assert_eq!(
            Banners::of(enabled, Some(Status::Denied)),
            Banners::Denied { on: enabled }
        );
        assert_eq!(
            Banners::of(enabled, authorized(false)),
            Banners::Denied { on: enabled }
        );
    }
    // Not asked yet, or not read yet: the user's choice.
    for status in [None, Some(Status::NotDetermined), authorized(true)] {
        assert_eq!(Banners::of(true, status), Banners::On);
        assert_eq!(Banners::of(false, status), Banners::Off);
    }
}

#[test]
fn last_workspace_sounds_survive_a_reconnect() {
    let snapshot: serde_json::Value = serde_json::from_str(include_str!(
        "../../../chasm-protocol/fixtures/server/snapshot-workspace-config.json"
    ))
    .unwrap();
    let config =
        serde_json::from_value(snapshot["Snapshot"]["body"]["Workspace"]["config"].clone())
            .unwrap();
    let view = View::Workspace(chasm_client::WorkspaceView {
        config: Some(config),
        ..Default::default()
    });
    assert_eq!(
        workspace_sounds((&view, false))
            .unwrap()
            .needs_you
            .as_ref()
            .map(chasm_config::NotificationSound::name),
        Some("Glass")
    );
}

/// The `Index` rows while chasmd's view of them is current.
fn current_rows<'a>(
    hub: &Entity<SyncHub>,
    index: &Lease,
    cx: &'a App,
) -> Option<&'a HashMap<Key, Row>> {
    match hub.read(cx).view(index) {
        Some((View::Index(rows), true)) => Some(rows),
        _ => None,
    }
}
