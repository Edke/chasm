//! What the app knows of chasmd, kept from the client's events without
//! GPUI: the connection's status, the topic views, and which of them
//! changed since the UI last looked.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use chasm_client::{
    Applied, ConnState, Desync, Event, IdentityMismatch, Incompatible, Store, TopicHandle, View,
};
use chasm_model::{ActionId, ItemId, SessionId, TerminalId};
use chasm_protocol::{
    ActResult, DaemonPhase, Disposition, FetchBody, FetchError, FetchId, Key, Op, Refusal, Row,
    ServerMsg, Topic, TopicSnapshot,
};

#[derive(Debug)]
pub struct SyncState {
    store: Store,
    conn: ConnState,
    /// chasmd finished recovering and takes actions.
    daemon_ready: bool,
    /// Some connection was welcomed, so the views hold chasmd's state.
    welcomed: bool,
    /// Why connecting fails, until a connection is welcomed.
    error: Option<String>,
    /// The connection ended or couldn't be made, and the client tries again
    /// by itself.
    lost: bool,
    /// Another connection holds the UI lock, and whether for good isn't
    /// known yet.
    locked: bool,
    /// chasmd isn't up yet and is starting.
    starting: bool,
    /// An older chasmd is being replaced.
    replacing: bool,
    /// Where chasmd stood when it last welcomed the app: see
    /// [`Self::phase`].
    welcome_phase: Option<DaemonPhase>,
    dirty: BTreeMap<TopicHandle, Option<ItemId>>,
    /// How many snapshots each topic's view took.
    snapshots: HashMap<TopicHandle, u64>,
    archive_revision: u64,
    sidebar_revision: u64,
    status_changed: bool,
    acks: Vec<(ActionId, ActResult)>,
    fetches: Vec<Fetch>,
    edges: Vec<AttentionEdge>,
    browsers: Vec<chasm_protocol::OpenBrowser>,
    browser_calls: Vec<BrowserCalled>,
    browser_ended: Vec<BrowserCallEnded>,
    machine_calls: Vec<chasm_protocol::MachineCall>,
    /// Counts the connections chasmd welcomed.
    connection: u64,
    /// The build of the chasmd that last welcomed the app: its ID and
    /// sequence.
    daemon_build: Option<(String, u64)>,
    /// Persistent random store ID reported by the daemon's `Welcome`.
    store_id: Option<String>,
    /// Active host identity mismatch holding automatic reconnects.
    identity_mismatch: Option<IdentityMismatch>,
    /// User explicitly disconnected this host; stays offline until reconnected.
    explicitly_disconnected: bool,
}

/// An attention cause arising or going, as chasmd told it, after the
/// `Index` row update it brings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttentionEdge {
    Raised {
        session: SessionId,
        cause_id: String,
    },
    Cleared {
        session: SessionId,
        cause_id: String,
    },
    /// A program in a terminal asked for a desktop notification; chasmd
    /// tells each once.
    Notice {
        terminal: TerminalId,
        title: String,
        body: String,
    },
    /// chasmd removed a worktree because its pull request merged.
    WorktreeRemoved {
        worktree: chasm_protocol::WorktreeRef,
        branch: String,
        pr: u64,
    },
    /// Something the user should know of a worktree operation that went on
    /// regardless, once each.
    WorktreeWarning {
        worktree: chasm_protocol::WorktreeRef,
        text: String,
    },
}

/// A fetch's result.
pub type Fetch = (FetchId, Result<FetchBody, FetchError>);

/// What changed since the last [`SyncState::take_changes`].
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    /// Topics whose view or currency changed, each once.
    /// An item ID means the entire batch just appended to that item.
    pub topics: BTreeMap<TopicHandle, Option<ItemId>>,
    /// The connection status changed.
    pub status: bool,
    /// Actions' results, in the order they arrived.
    pub acks: Vec<(ActionId, ActResult)>,
    /// Fetches' results, in the order they arrived.
    pub fetches: Vec<Fetch>,
    /// Attention edges of the current connection, in the order they
    /// arrived.
    pub edges: Vec<AttentionEdge>,
    pub browsers: Vec<chasm_protocol::OpenBrowser>,
    /// Agents' browser calls, in the order they arrived.
    pub browser_calls: Vec<BrowserCalled>,
    /// Those whose caller left, which may be among [`Self::browser_calls`].
    pub browser_ended: Vec<BrowserCallEnded>,
    /// Commands' calls on other machines, and the ends of some.
    pub machine_calls: Vec<chasm_protocol::MachineCall>,
}

/// An agent's call on a chat's browser, to answer under `call`.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserCalled {
    pub call: u64,
    pub request: chasm_protocol::BrowserCall,
}

/// Nobody waits for the answer to this [`BrowserCalled::call`] any more.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BrowserCallEnded(pub u64);

/// How much one pump turn may do before it lets the UI run.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub events: usize,
    pub time: Duration,
}

impl Budget {
    pub const DEFAULT: Self = Self {
        events: 256,
        time: Duration::from_millis(4),
    };
}

impl Default for SyncState {
    fn default() -> Self {
        Self {
            store: Store::new(),
            conn: ConnState::Disconnected,
            daemon_ready: false,
            welcomed: false,
            error: None,
            lost: false,
            locked: false,
            starting: false,
            replacing: false,
            welcome_phase: None,
            dirty: BTreeMap::new(),
            snapshots: HashMap::new(),
            archive_revision: 0,
            sidebar_revision: 0,
            status_changed: false,
            acks: Vec::new(),
            fetches: Vec::new(),
            edges: Vec::new(),
            browsers: Vec::new(),
            browser_calls: Vec::new(),
            browser_ended: Vec::new(),
            machine_calls: Vec::new(),
            connection: 0,
            daemon_build: None,
            store_id: None,
            identity_mismatch: None,
            explicitly_disconnected: false,
        }
    }
}

impl SyncState {
    pub fn conn(&self) -> &ConnState {
        &self.conn
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn welcomed(&self) -> bool {
        self.welcomed
    }

    /// Whether the connection was lost or failed. It stays so through the
    /// client's own attempts, until one is welcomed or refused or the user
    /// retries.
    pub fn lost(&self) -> bool {
        self.lost
    }

    /// Whether the client waits for the UI lock another connection holds.
    pub fn locked(&self) -> bool {
        self.locked
    }

    pub fn daemon_ready(&self) -> bool {
        self.daemon_ready
    }

    /// Where chasmd stands: as its `Index` row says while that is current,
    /// else as it said when it welcomed the app.
    pub fn phase(&self) -> Option<&DaemonPhase> {
        let row = (self.store.handles())
            .filter_map(|h| self.store.get(h))
            .filter(|t| t.is_current())
            .find_map(|t| match &t.view {
                View::Index(rows) => match rows.get(&Key::Daemon {}) {
                    Some(Row::Daemon(daemon)) => Some(&daemon.phase),
                    _ => None,
                },
                _ => None,
            });
        row.or(self.welcome_phase.as_ref())
    }

    /// Whether the views the whole window is drawn from, the `Index` and
    /// the `Workspace`, are current. A chat may still load.
    pub fn settled(&self) -> bool {
        let current = |topic: fn(&Topic) -> bool| {
            (self.store.handles())
                .filter_map(|h| self.store.get(h))
                .any(|t| topic(&t.topic) && t.is_current())
        };
        current(|t| matches!(t, Topic::Index {})) && current(|t| matches!(t, Topic::Workspace {}))
    }

    /// What a window with nothing to show yet waits for. `None` if what it
    /// waits for failed.
    pub fn launch_line(&self) -> Option<String> {
        if self.replacing {
            return Some("Updating chasmd…".to_owned());
        }
        let line = match &self.conn {
            ConnState::Incompatible(_) | ConnState::CrashLoop { .. } => return None,
            ConnState::Synchronizing | ConnState::Ready => self.loading_line()?,
            // Welcomed, before the state that says so.
            ConnState::Negotiating if self.welcomed => self.loading_line()?,
            _ if self.error.is_some() => return None,
            _ if self.starting => "Starting chasmd…".to_owned(),
            _ if self.welcomed => "Reconnecting to chasmd…".to_owned(),
            _ => "Connecting to chasmd…".to_owned(),
        };
        Some(line)
    }

    fn loading_line(&self) -> Option<String> {
        match self.phase() {
            Some(DaemonPhase::Failed { .. }) => None,
            Some(&DaemonPhase::Recovering { done, total }) => Some(recovering_line(done, total)),
            _ => Some("Loading workspace…".to_owned()),
        }
    }

    pub fn store_id(&self) -> Option<&str> {
        self.store_id.as_deref()
    }

    pub fn identity_mismatch(&self) -> Option<&IdentityMismatch> {
        self.identity_mismatch.as_ref()
    }

    pub fn explicitly_disconnected(&self) -> bool {
        self.explicitly_disconnected
    }

    /// Marks this host as explicitly disconnected (or cleared on reconnect).
    /// Returns whether the flag changed.
    pub fn set_explicitly_disconnected(&mut self, disconnected: bool) -> bool {
        if self.explicitly_disconnected == disconnected {
            return false;
        }
        self.explicitly_disconnected = disconnected;
        self.lost = false;
        self.locked = false;
        if disconnected {
            self.conn = ConnState::Disconnected;
            // The subscriptions end with the connection, so no view stays
            // current and cached rows read as last synced, not live.
            let _ = self.store.apply(Event::State(ConnState::Disconnected));
            self.daemon_ready = false;
            self.edges.clear();
            self.browsers.clear();
            self.browser_calls.clear();
            self.browser_ended.clear();
            self.machine_calls.clear();
            self.dirty.extend(self.store.handles().map(|h| (h, None)));
        }
        self.status_changed = true;
        true
    }

    /// Whether actions may be sent: connected, every view but jobs and devices
    /// current, and chasmd done recovering. Otherwise the UI is read-only.
    pub fn can_act(&self) -> bool {
        !self.explicitly_disconnected
            && self.identity_mismatch.is_none()
            && self.conn == ConnState::Ready
            && self.daemon_ready
            && self
                .store
                .handles()
                .all(|h| (self.store.get(h)).is_some_and(|t| t.is_current() || t.topic.is_aside()))
    }

    /// Whether chasmd takes actions now, whatever the views. Drafts are
    /// saved against their own revisions, so they need no current view.
    pub fn connected(&self) -> bool {
        !self.explicitly_disconnected
            && self.identity_mismatch.is_none()
            && self.conn == ConnState::Ready
            && self.daemon_ready
    }

    /// Whether the window is cut off from chasmd, rather than still loading
    /// a chat.
    pub fn offline(&self) -> bool {
        !(self.connected() || (self.synchronizing() && self.settled() && self.daemon_ready))
    }

    fn synchronizing(&self) -> bool {
        self.conn == ConnState::Synchronizing
    }

    /// Whether chasmd takes actions and the views `handles` are current,
    /// whatever the others: a chat that loads makes [`Self::can_act`] false
    /// until it has.
    pub fn current(&self, handles: &[TopicHandle]) -> bool {
        self.connected()
            && (handles.iter()).all(|h| self.store.get(*h).is_some_and(|t| t.is_current()))
    }

    /// Which connection chasmd last welcomed: it changes with every
    /// welcome, so a reconnect shows even where the status looks the same.
    pub fn connection(&self) -> u64 {
        self.connection
    }

    /// Whether chasmd refused this app as older than itself: a newer chasm
    /// was installed, and only starting the app again reconnects.
    pub fn superseded(&self) -> bool {
        matches!(&self.conn, ConnState::Incompatible(reason) if superseded(reason))
    }

    /// The chasmd that [refused this app as older](Self::superseded).
    pub fn newer_daemon(&self) -> Option<NewerDaemon> {
        let ConnState::Incompatible(reason) = &self.conn else {
            return None;
        };
        let (build_id, seq) = match reason {
            _ if !superseded(reason) => return None,
            Incompatible::Refused(Refusal::Protocol {
                build_id,
                build_seq,
                ..
            }) => (Some(build_id.clone()), *build_seq),
            Incompatible::Refused(Refusal::OlderBuild { build_seq }) => (None, *build_seq),
            _ => return None,
        };
        Some(NewerDaemon {
            key: format!("{seq}:{}", build_id.as_deref().unwrap_or_default()),
            build_id,
        })
    }

    /// The build ID and sequence of the chasmd that last welcomed the app.
    pub fn daemon_build(&self) -> Option<(&str, u64)> {
        (self.daemon_build.as_ref()).map(|(id, seq)| (id.as_str(), *seq))
    }

    /// The build ID of a chasmd that welcomed the app although it is a
    /// later build: one installed since the app started, as `chasm update`
    /// does, whose app only a restart runs.
    pub fn newer_installed(&self) -> Option<&str> {
        let (id, seq) = self.daemon_build.as_ref()?;
        (*seq > chasm_build::BUILD_SEQ).then_some(id.as_str())
    }

    /// Forgets the last connect failure, as when the user retries.
    pub fn clear_error(&mut self) {
        self.error = None;
        self.lost = false;
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    /// The handle's view, and whether it follows a live subscription.
    pub fn view(&self, handle: TopicHandle) -> Option<(&View, bool)> {
        let state = self.store.get(handle)?;
        Some((&state.view, state.is_current()))
    }

    /// How many snapshots the handle's view took: a new count means its
    /// view starts again from chasmd's word, with no history behind it.
    pub fn snapshots(&self, handle: TopicHandle) -> u64 {
        self.snapshots.get(&handle).copied().unwrap_or(0)
    }

    /// Changes when archived sessions, their placement or setup may have
    /// changed. A revision survives several deltas in one UI update.
    pub fn archive_revision(&self) -> u64 {
        self.archive_revision
    }

    /// Changes when any `Index` row field that [`crate::sidebar::SidebarModel`]
    /// reads may have changed. Skips daemon-only fields (such as plan usage)
    /// and terminal-only fields (such as output activity timestamps).
    pub fn sidebar_revision(&self) -> u64 {
        self.sidebar_revision
    }

    /// Raises an edge for each worktree operation `event` brings a warning
    /// its row didn't have, or more of one.
    fn warn_of_worktrees(&mut self, event: &Event) {
        let Event::Topic {
            handle,
            msg: ServerMsg::Delta { ops, .. },
        } = event
        else {
            return;
        };
        for op in ops {
            let Op::Upsert(row) = op else { continue };
            let Row::WorktreeOp(new) = &**row else {
                continue;
            };
            let Some(text) = &new.warning else { continue };
            let known = match self.view(*handle) {
                Some((View::Index(rows), _)) => matches!(
                    rows.get(&Key::WorktreeOp { id: new.id }),
                    Some(Row::WorktreeOp(old)) if old.warning == new.warning
                ),
                _ => false,
            };
            if !known {
                self.edges.push(AttentionEdge::WorktreeWarning {
                    worktree: chasm_protocol::WorktreeRef {
                        project: new.project.clone(),
                        path: new.path.clone(),
                    },
                    text: text.clone(),
                });
            }
        }
    }

    fn touches_sidebar(&self, event: &Event) -> bool {
        let Event::Topic { handle, msg } = event else {
            return false;
        };
        match msg {
            ServerMsg::Snapshot {
                body: TopicSnapshot::Index { .. },
                ..
            } => true,
            ServerMsg::Delta { ops, .. } => {
                let Some((View::Index(rows), _)) = self.view(*handle) else {
                    return false;
                };
                ops.iter().any(|op| match op {
                    Op::Upsert(row) => {
                        let old = rows.get(&row.key());
                        match row.as_ref() {
                            Row::Daemon(d) => match old {
                                Some(Row::Daemon(prev)) => {
                                    prev.phase != d.phase
                                        || prev.harnesses != d.harnesses
                                        || prev.profiles != d.profiles
                                }
                                _ => true,
                            },
                            Row::Terminal(t) => match old {
                                Some(Row::Terminal(prev)) => {
                                    prev.kind != t.kind
                                        || prev.profile != t.profile
                                        || crate::sidebar::model::ShellRow::new(prev)
                                            != crate::sidebar::model::ShellRow::new(t)
                                }
                                _ => true,
                            },
                            Row::WorktreeOp(op) => {
                                if op.kind == chasm_protocol::WorktreeOpKind::Remove
                                    && !matches!(
                                        old,
                                        Some(Row::WorktreeOp(prev))
                                            if prev.kind != chasm_protocol::WorktreeOpKind::Remove
                                    )
                                {
                                    false
                                } else {
                                    old != Some(row.as_ref())
                                }
                            }
                            Row::Project(_)
                            | Row::Worktree(_)
                            | Row::WorktreeMerge(_)
                            | Row::Session(_)
                            | Row::Automation(_) => old != Some(row.as_ref()),
                            _ => false,
                        }
                    }
                    Op::Remove(key) => rows.contains_key(key),
                    _ => true,
                })
            }
            _ => false,
        }
    }

    fn touches_archive(&self, event: &Event) -> bool {
        let Event::Topic { handle, msg } = event else {
            return false;
        };
        match msg {
            ServerMsg::Snapshot {
                body: TopicSnapshot::Index { .. },
                ..
            } => true,
            ServerMsg::Delta { ops, .. } => {
                let Some((View::Index(rows), _)) = self.view(*handle) else {
                    return false;
                };
                let archived = |s: &chasm_protocol::SessionSummary| {
                    matches!(s.disposition, Some(Disposition::Archived { .. }))
                };
                ops.iter().any(|op| match op {
                    Op::Upsert(row) => match row.as_ref() {
                        // Check both sides of a restore before replacing the old row.
                        Row::Session(s) => {
                            archived(s)
                                || matches!(
                                    rows.get(&Key::Session { id: s.id }),
                                    Some(Row::Session(old)) if archived(old)
                                )
                        }
                        Row::Daemon(_) | Row::Terminal(_) | Row::WorktreeMerge(_) => false,
                        // A diff or PR update cannot change a session's placement.
                        Row::Worktree(_) => !rows.contains_key(&row.key()),
                        _ => true,
                    },
                    _ => true,
                })
            }
            _ => false,
        }
    }

    /// Applies one event. A [`Desync`] asks for the handle to be
    /// resubscribed; its last view stays meanwhile.
    pub fn apply(&mut self, event: Event) -> Option<Desync> {
        // Ignore late transport/state events while the user has explicitly
        // disconnected this host so a stale in-flight handshake cannot flip
        // status back to connected, advance connection generation, or fire
        // attention edges.
        if self.explicitly_disconnected {
            match event {
                Event::State(_)
                | Event::Welcome { .. }
                | Event::IdentityChanged(_)
                | Event::DaemonReady
                | Event::ConnectFailed(_)
                | Event::Locked
                | Event::Attention { .. }
                | Event::OpenBrowser(_)
                | Event::BrowserCall { .. }
                | Event::BrowserCallEnded { .. }
                | Event::MachineCall(_) => return None,
                Event::Ack { .. } | Event::Fetched { .. } => {}
                _ => return None,
            }
        }
        match &event {
            Event::State(state) if *state != self.conn => {
                match state {
                    ConnState::Disconnected => {
                        let refused = matches!(
                            self.conn,
                            ConnState::Incompatible(_) | ConnState::CrashLoop { .. }
                        );
                        self.lost |= !refused && !self.locked;
                    }
                    ConnState::Incompatible(_) | ConnState::CrashLoop { .. } => {
                        self.lost = false;
                        self.locked = false;
                    }
                    _ => self.locked = false,
                }
                self.conn = state.clone();
                if matches!(state, ConnState::Disconnected | ConnState::CrashLoop { .. }) {
                    self.starting = false;
                }
                // A refusal replaces the failure; a welcome or a retry ends
                // it. Reaching the socket alone doesn't: the handshake may
                // fail again.
                if matches!(state, ConnState::Incompatible(_)) {
                    self.error = None;
                }
                if !matches!(state, ConnState::Synchronizing | ConnState::Ready) {
                    self.daemon_ready = false;
                    // Edges of a lost connection are not news on the next.
                    self.edges.clear();
                    self.browsers.clear();
                    self.browser_calls.clear();
                    self.browser_ended.clear();
                    self.machine_calls.clear();
                }
                self.status_changed = true;
                // Views turn stale or current with the connection.
                self.dirty.extend(self.store.handles().map(|h| (h, None)));
            }
            Event::Welcome {
                phase,
                build_id,
                build_seq,
                store_id,
                ..
            } => {
                self.daemon_build = Some((build_id.clone(), *build_seq));
                self.store_id = (!store_id.is_empty()).then(|| store_id.clone());
                self.identity_mismatch = None;
                self.welcomed = true;
                self.connection += 1;
                self.error = None;
                self.lost = false;
                self.locked = false;
                self.starting = false;
                self.welcome_phase = Some(phase.clone());
                self.daemon_ready = matches!(phase, DaemonPhase::Ready {});
                self.status_changed = true;
            }
            Event::IdentityChanged(mismatch) => {
                self.identity_mismatch = Some(mismatch.clone());
                self.daemon_ready = false;
                self.status_changed = true;
            }
            Event::DaemonReady => {
                self.daemon_ready = true;
                self.welcome_phase = Some(DaemonPhase::Ready {});
                self.status_changed = true;
            }
            Event::DaemonStarting => {
                self.starting = true;
                self.status_changed = true;
            }
            Event::Replacing(replacing) => {
                self.replacing = *replacing;
                self.status_changed = true;
            }
            Event::ConnectFailed(error) => {
                self.error = Some(error.clone());
                self.lost = true;
                self.status_changed = true;
            }
            Event::Locked => {
                self.locked = true;
                self.status_changed = true;
            }
            _ => {}
        }
        // The store keeps only what these don't carry.
        match event {
            Event::Ack { action_id, result } => {
                self.acks.push((action_id, result));
                return None;
            }
            Event::Fetched { req, body } => {
                self.fetches.push((req, body));
                return None;
            }
            Event::Attention {
                cause_id, session, ..
            } => {
                self.edges.push(AttentionEdge::Raised { session, cause_id });
                return None;
            }
            Event::AttentionCleared {
                cause_id, session, ..
            } => {
                self.edges
                    .push(AttentionEdge::Cleared { session, cause_id });
                return None;
            }
            Event::OpenBrowser(open) => {
                self.browsers.push(open.clone());
                return None;
            }
            Event::MachineCall(call) => {
                self.machine_calls.push(*call);
                return None;
            }
            Event::BrowserCall { call, request } => {
                self.browser_calls.push(BrowserCalled { call, request });
                return None;
            }
            Event::BrowserCallEnded { call } => {
                self.browser_ended.push(BrowserCallEnded(call));
                return None;
            }
            Event::WorktreeRemoved {
                worktree,
                branch,
                pr,
                ..
            } => {
                self.edges.push(AttentionEdge::WorktreeRemoved {
                    worktree,
                    branch,
                    pr,
                });
                return None;
            }
            Event::TerminalNotice {
                terminal,
                title,
                body,
            } => {
                self.edges.push(AttentionEdge::Notice {
                    terminal,
                    title,
                    body,
                });
                return None;
            }
            _ => {}
        }
        let append = match &event {
            Event::Topic {
                msg: ServerMsg::Delta { ops, .. },
                ..
            } => match ops.as_slice() {
                [Op::Append { id, .. }, rest @ ..]
                    if rest
                        .iter()
                        .all(|op| matches!(op, Op::Append { id: next, .. } if next == id)) =>
                {
                    Some(id.clone())
                }
                _ => None,
            },
            _ => None,
        };
        self.warn_of_worktrees(&event);
        let snapshot = is_snapshot(&event);
        let touches_archive = self.touches_archive(&event);
        let touches_sidebar = self.touches_sidebar(&event);
        match self.store.apply(event) {
            Ok(Applied::Ignored) => None,
            Ok(Applied::Changed(handle)) => {
                if touches_archive {
                    self.archive_revision += 1;
                }
                if touches_sidebar {
                    self.sidebar_revision += 1;
                }
                self.dirty
                    .entry(handle)
                    .and_modify(|previous| {
                        if *previous != append {
                            *previous = None;
                        }
                    })
                    .or_insert(append);
                if snapshot {
                    *self.snapshots.entry(handle).or_default() += 1;
                }
                None
            }
            Ok(Applied::EpochChanged) => {
                self.dirty.extend(self.store.handles().map(|h| (h, None)));
                None
            }
            Err(desync) => {
                self.dirty.insert(desync.handle, None);
                Some(desync)
            }
        }
    }

    /// Applies `first`, then events from `next` until it has none, a
    /// snapshot was applied or `budget` is spent, handing each desync to
    /// `resync`. Returns whether more events may be waiting. A snapshot
    /// ends the batch so its view is seen before what follows it.
    pub fn drain(
        &mut self,
        first: Event,
        mut next: impl FnMut() -> Option<Event>,
        budget: Budget,
        now: impl Fn() -> Instant,
        mut resync: impl FnMut(Desync),
    ) -> bool {
        let start = now();
        let mut event = first;
        let mut applied = 0;
        loop {
            let snapshot = is_snapshot(&event);
            if let Some(desync) = self.apply(event) {
                resync(desync);
            }
            applied += 1;
            if snapshot || applied >= budget.events || now().duration_since(start) >= budget.time {
                return true;
            }
            match next() {
                Some(e) => event = e,
                None => return false,
            }
        }
    }

    /// The topics and status that changed since the last call.
    pub fn take_changes(&mut self) -> Changes {
        Changes {
            topics: std::mem::take(&mut self.dirty),
            status: std::mem::take(&mut self.status_changed),
            acks: std::mem::take(&mut self.acks),
            fetches: std::mem::take(&mut self.fetches),
            edges: std::mem::take(&mut self.edges),
            browsers: std::mem::take(&mut self.browsers),
            browser_calls: std::mem::take(&mut self.browser_calls),
            browser_ended: std::mem::take(&mut self.browser_ended),
            machine_calls: std::mem::take(&mut self.machine_calls),
        }
    }
}

/// How far chasmd is recovering its sessions; `total` is 0 until it has
/// found them.
pub fn recovering_line(done: u64, total: u64) -> String {
    if total > 0 {
        format!("Recovering sessions {done}/{total}")
    } else {
        "Recovering sessions…".to_owned()
    }
}

fn is_snapshot(event: &Event) -> bool {
    matches!(
        event,
        Event::Topic {
            msg: ServerMsg::Snapshot { .. },
            ..
        }
    )
}

/// A chasmd of a later build than this app's, as its refusal names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewerDaemon {
    /// Tells its build from others'.
    pub key: String,
    /// Unless the refusal says only that it is later.
    pub build_id: Option<String>,
}

/// Whether `reason` refuses this app for a build older than chasmd's: chasmd
/// speaks only later protocols, or its build is later.
fn superseded(reason: &Incompatible) -> bool {
    match reason {
        Incompatible::Refused(Refusal::Protocol { min, build_seq, .. }) => {
            *min > chasm_protocol::PROTOCOL || *build_seq > chasm_build::BUILD_SEQ
        }
        Incompatible::Refused(Refusal::OlderBuild { .. }) => true,
        _ => false,
    }
}

/// Why chasmd refused this app, in words.
pub fn refusal_text(reason: &Incompatible) -> String {
    let ours = chasm_protocol::PROTOCOL;
    match reason {
        _ if superseded(reason) => "Chasm was updated. Restart to reconnect.".to_owned(),
        Incompatible::Refused(Refusal::Protocol { min, max, .. }) => {
            let theirs = if min == max {
                format!("version {min}")
            } else {
                format!("versions {min} to {max}")
            };
            format!(
                "chasmd is older than this app: it speaks protocol {theirs}, this app {ours}, \
                 and the app couldn't replace it. Restart chasmd with `chasm ctl restart`, \
                 then retry."
            )
        }
        Incompatible::Refused(Refusal::WrongChannel { channel }) => {
            format!("The chasmd that answered serves channel {channel}, not this app's.")
        }
        Incompatible::Refused(Refusal::UiLocked {}) => {
            "Another Chasm window is connected to this channel.".to_owned()
        }
        Incompatible::Refused(Refusal::OlderBuild { .. }) | Incompatible::Protocol(_) => {
            format!("chasmd answered in a protocol this app doesn't speak ({ours}).")
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;

    use chasm_client::Incompatible;
    use chasm_protocol::{DaemonRow, Op, Refusal, Row, ServerMsg, SubId, Topic, TopicSnapshot};

    use super::*;
    use crate::fixtures::welcome;

    fn daemon_row(phase: DaemonPhase) -> Row {
        Row::Daemon(DaemonRow {
            profiles: Vec::new(),
            phase,
            harnesses: Vec::new(),
            usage: Vec::new(),
            plugin_problem: None,
            disk_full: false,
        })
    }

    fn snapshot(handle: TopicHandle, sub: u32) -> Event {
        Event::Topic {
            handle,
            msg: ServerMsg::Snapshot {
                sub: SubId(sub),
                seq: 0,
                body: TopicSnapshot::Index {
                    rows: vec![daemon_row(DaemonPhase::Ready {})],
                },
            },
        }
    }

    fn delta(handle: TopicHandle, sub: u32, seq: u64) -> Event {
        Event::Topic {
            handle,
            msg: ServerMsg::Delta {
                sub: SubId(sub),
                seq,
                ops: vec![Op::Upsert(Box::new(daemon_row(DaemonPhase::Ready {})))],
            },
        }
    }

    /// A state tracking the Index under handle 1, subscribed as sub 1.
    fn connected() -> SyncState {
        let mut state = SyncState::default();
        state.store_mut().track(TopicHandle(1), Topic::Index {});
        for event in [
            Event::State(ConnState::Connecting),
            Event::State(ConnState::Negotiating),
            welcome(DaemonPhase::Ready {}),
            Event::State(ConnState::Synchronizing),
            Event::Resubscribed {
                handle: TopicHandle(1),
                sub: SubId(1),
            },
            snapshot(TopicHandle(1), 1),
            Event::State(ConnState::Ready),
        ] {
            assert_eq!(state.apply(event), None);
        }
        state
    }

    #[test]
    fn status_follows_the_connection() {
        let mut state = SyncState::default();
        assert!(!state.can_act());
        state.apply(Event::ConnectFailed("refused".into()));
        assert_eq!(state.error(), Some("refused"));
        assert!(state.take_changes().status);

        let mut state = connected();
        assert!(state.welcomed() && state.can_act());
        assert_eq!(state.error(), None);
        state.take_changes();

        // A lost connection leaves the view, read-only and stale.
        state.apply(Event::State(ConnState::Disconnected));
        assert!(!state.can_act());
        let (view, current) = state.view(TopicHandle(1)).unwrap();
        assert!(matches!(view, View::Index(rows) if rows.len() == 1));
        assert!(!current);
        assert_eq!(
            state.take_changes(),
            Changes {
                topics: BTreeMap::from([(TopicHandle(1), None)]),
                status: true,
                acks: Vec::new(),
                fetches: Vec::new(),
                edges: Vec::new(),
                browsers: Vec::new(),
                browser_calls: Vec::new(),
                browser_ended: Vec::new(),
                machine_calls: Vec::new(),
            }
        );
    }

    #[test]
    fn a_later_chasmd_that_welcomes_the_app_was_installed_since() {
        let welcomed = |build_seq| {
            let mut state = SyncState::default();
            state.apply(Event::Welcome {
                instance: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
                build_id: "0.4.0".into(),
                build_seq,
                projection_epoch: 1,
                phase: DaemonPhase::Ready {},
                store_id: String::new(),
            });
            state
        };
        assert_eq!(SyncState::default().newer_installed(), None);
        assert_eq!(welcomed(chasm_build::BUILD_SEQ).newer_installed(), None);
        assert_eq!(
            welcomed(chasm_build::BUILD_SEQ + 1).newer_installed(),
            Some("0.4.0")
        );
    }

    #[test]
    fn only_a_newer_chasmd_supersedes_the_app() {
        let protocol = |min, build_seq| {
            Incompatible::Refused(Refusal::Protocol {
                min,
                max: min,
                build_id: "x".into(),
                build_seq,
            })
        };
        let (ours, seq) = (chasm_protocol::PROTOCOL, chasm_build::BUILD_SEQ);
        assert!(superseded(&protocol(ours + 1, seq)));
        assert!(superseded(&protocol(ours - 1, seq + 1)));
        assert!(superseded(&Incompatible::Refused(Refusal::OlderBuild {
            build_seq: seq + 1
        })));
        // An older chasmd is the app's to replace.
        let older = protocol(ours - 1, seq.saturating_sub(1));
        assert!(!superseded(&older));
        assert!(refusal_text(&older).contains("older than this app"));
        let locked = Incompatible::Refused(Refusal::UiLocked {});
        assert!(!superseded(&locked));
        assert_eq!(
            refusal_text(&locked),
            "Another Chasm window is connected to this channel."
        );

        let mut state = connected();
        assert!(!state.superseded());
        state.apply(Event::State(ConnState::Incompatible(protocol(
            ours + 1,
            seq + 1,
        ))));
        assert!(state.superseded());
        assert_eq!(
            refusal_text(&protocol(ours + 1, seq + 1)),
            "Chasm was updated. Restart to reconnect."
        );
    }

    #[test]
    fn a_lost_server_stays_offline_through_automatic_attempts() {
        use crate::hosts::HostStatus;
        let status = |state: &SyncState| HostStatus::from_state(state);
        let connecting = Event::State(ConnState::Connecting);
        let negotiating = Event::State(ConnState::Negotiating);
        let gone = Event::State(ConnState::Disconnected);

        let mut state = SyncState::default();
        state.apply(connecting.clone());
        assert_eq!(status(&state), HostStatus::Connecting, "the first attempt");
        for _ in 0..2 {
            state.apply(Event::ConnectFailed("refused".into()));
            for event in [&gone, &connecting, &negotiating] {
                state.apply(event.clone());
                assert_eq!(status(&state), HostStatus::Unavailable);
            }
        }
        state.clear_error();
        assert_eq!(status(&state), HostStatus::Synchronizing, "a retry");

        state.apply(welcome(DaemonPhase::Ready {}));
        state.apply(Event::State(ConnState::Ready));
        assert_eq!(status(&state), HostStatus::Ready);
        // A connection that just ends has no error.
        for event in [&gone, &connecting] {
            state.apply(event.clone());
            assert_eq!(status(&state), HostStatus::Unavailable);
        }
    }

    #[test]
    fn a_view_awaiting_its_snapshot_is_read_only() {
        let mut state = connected();
        assert!(state.can_act());
        state.store_mut().track(TopicHandle(2), Topic::Workspace {});
        assert!(!state.can_act());
    }

    #[test]
    fn recovering_chasmd_is_read_only_until_ready() {
        let mut state = SyncState::default();
        state.apply(welcome(DaemonPhase::Recovering { done: 0, total: 3 }));
        state.apply(Event::State(ConnState::Ready));
        assert!(!state.can_act());
        state.apply(Event::DaemonReady);
        assert!(state.can_act());
    }

    #[test]
    fn a_failed_launch_has_no_line() {
        let mut state = SyncState::default();
        state.apply(Event::DaemonStarting);
        state.apply(Event::State(ConnState::Disconnected));
        state.apply(Event::ConnectFailed("refused".into()));
        assert_eq!(state.launch_line(), None);
        state.apply(Event::State(ConnState::Connecting));
        assert_eq!(state.launch_line(), None, "still failing");
        state.clear_error();
        assert!(state.launch_line().is_some(), "a retry waits again");
        state.apply(Event::State(ConnState::CrashLoop {
            detail: "exit 1".into(),
        }));
        assert_eq!(state.launch_line(), None);

        let mut state = SyncState::default();
        let refused = Incompatible::Refused(Refusal::UiLocked {});
        state.apply(Event::State(ConnState::Incompatible(refused)));
        assert_eq!(state.launch_line(), None);
        // An older chasmd's refusal, while it is being replaced.
        state.apply(Event::Replacing(true));
        assert_eq!(state.launch_line().unwrap(), "Updating chasmd…");
        state.apply(Event::Replacing(false));
        assert_eq!(state.launch_line(), None);
    }

    #[test]
    fn a_snapshot_ends_its_batch_and_is_counted() {
        let mut state = connected();
        assert_eq!(state.snapshots(TopicHandle(1)), 1);
        state.apply(Event::Resubscribed {
            handle: TopicHandle(1),
            sub: SubId(2),
        });
        let mut queue = VecDeque::from([delta(TopicHandle(1), 2, 1)]);
        let more = state.drain(
            snapshot(TopicHandle(1), 2),
            || queue.pop_front(),
            Budget::DEFAULT,
            Instant::now,
            |d| panic!("{d}"),
        );
        // The delta after it waits for the next batch.
        assert!(more);
        assert_eq!(queue.len(), 1);
        assert_eq!(state.snapshots(TopicHandle(1)), 2);
        assert_eq!(state.snapshots(TopicHandle(9)), 0);
    }

    #[test]
    fn fetch_results_are_kept_and_reconnects_counted() {
        let mut state = connected();
        let first = state.connection();
        let lost = Err(chasm_protocol::FetchError::Internal {
            message: "disconnected".into(),
        });
        state.apply(Event::Fetched {
            req: chasm_protocol::FetchId(7),
            body: lost.clone(),
        });
        // Lost and welcomed again within one batch.
        state.apply(Event::State(ConnState::Disconnected));
        state.apply(welcome(DaemonPhase::Ready {}));
        state.apply(Event::State(ConnState::Ready));
        assert_eq!(state.connection(), first + 1);
        assert_eq!(
            state.take_changes().fetches,
            [(chasm_protocol::FetchId(7), lost)]
        );
    }

    #[test]
    fn browser_requests_are_delivered_once_and_never_replayed_after_disconnect() {
        let mut state = connected();
        let open = chasm_protocol::OpenBrowser {
            session: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
            split: None,
            url: None,
            call: None,
        };
        state.apply(Event::OpenBrowser(open.clone()));
        assert_eq!(state.take_changes().browsers, std::slice::from_ref(&open));
        assert!(state.take_changes().browsers.is_empty());
        state.apply(Event::OpenBrowser(open));
        state.apply(Event::State(ConnState::Disconnected));
        assert!(state.take_changes().browsers.is_empty());
    }

    #[test]
    fn attention_edges_are_kept_in_order_for_their_connection() {
        let session: SessionId = "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap();
        let raised = |cause: &str| Event::Attention {
            cause_id: cause.into(),
            session,
            at_ms: 1,
            reason: None,
        };
        let mut state = connected();
        state.apply(raised("a"));
        state.apply(Event::AttentionCleared {
            cause_id: "a".into(),
            session,
            at_ms: 2,
        });
        state.apply(raised("b"));
        assert_eq!(
            state.take_changes().edges,
            [
                AttentionEdge::Raised {
                    session,
                    cause_id: "a".into()
                },
                AttentionEdge::Cleared {
                    session,
                    cause_id: "a".into()
                },
                AttentionEdge::Raised {
                    session,
                    cause_id: "b".into()
                },
            ]
        );
        // Lost before the UI looked: the edge goes with the connection.
        state.apply(raised("c"));
        state.apply(Event::State(ConnState::Disconnected));
        assert!(state.take_changes().edges.is_empty());
    }

    #[test]
    fn a_batch_stops_at_its_budget() {
        let mut state = connected();
        let mut queue: VecDeque<Event> =
            (1..=10).map(|seq| delta(TopicHandle(1), 1, seq)).collect();
        let budget = Budget {
            events: 4,
            time: Duration::from_secs(60),
        };
        let first = queue.pop_front().unwrap();
        assert!(state.drain(first, || queue.pop_front(), budget, Instant::now, |_| {}));
        assert_eq!(queue.len(), 6);

        // Time counts too: a clock that jumps ends the batch after one.
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let budget = Budget {
            events: 100,
            time: Duration::from_millis(4),
        };
        let first = queue.pop_front().unwrap();
        let more = state.drain(
            first,
            || queue.pop_front(),
            budget,
            || {
                let t = clock.get();
                clock.set(t + Duration::from_millis(5));
                t
            },
            |_| {},
        );
        assert!(more);
        assert_eq!(queue.len(), 5);
    }

    #[test]
    fn a_desync_is_handed_back_and_the_view_kept() {
        let mut state = connected();
        let mut resyncs = Vec::new();
        let mut queue = VecDeque::from([delta(TopicHandle(1), 1, 7)]);
        state.drain(
            delta(TopicHandle(1), 1, 1),
            || queue.pop_front(),
            Budget::DEFAULT,
            Instant::now,
            |d| resyncs.push(d),
        );
        assert_eq!(resyncs.len(), 1);
        assert_eq!(resyncs[0].handle, TopicHandle(1));
        let (view, current) = state.view(TopicHandle(1)).unwrap();
        assert!(matches!(view, View::Index(_)));
        assert!(!current);

        // The fresh subscription's snapshot makes it current again.
        state.apply(Event::Resubscribed {
            handle: TopicHandle(1),
            sub: SubId(2),
        });
        assert_eq!(state.apply(snapshot(TopicHandle(1), 2)), None);
        assert!(state.view(TopicHandle(1)).unwrap().1);
    }
}
