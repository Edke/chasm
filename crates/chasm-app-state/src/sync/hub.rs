//! [`SyncHub`]: the GPUI side of the connection to chasmd.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chasm_client::{
    ChannelConnector, Client, Config, Connector, Event, Events, JobsWatch, TopicHandle, View,
};
use chasm_core::channel::ChannelPaths;
use chasm_model::ActionId;
use chasm_protocol::{
    ActResult, Action, ClientKind, FetchBody, FetchError, FetchId, FetchReq, Repo, RepoRoot,
    Suggestions, Topic, WorktreeRef,
};
use gpui::{App, AppContext as _, Context, Entity, EntityId, EventEmitter, Task, WeakEntity};

use crate::hosts::{HostId, HostRegistry};
use crate::times::{AsOf, now_ms};

use super::leases::Leases;
use super::stages::Stages;
use super::state::{AttentionEdge, Budget, SyncState};

/// Events in flight between the event thread and the foreground pump.
/// When it is full the thread waits, and so in turn does the socket.
const PUMP_CAPACITY: usize = 256;

/// How long a connection may be gone before the app shows it, so that one
/// that is back at once doesn't make every agent at work blink.
const DROP_GRACE: Duration = Duration::from_secs(2);

/// Whether what the views hold of the machine's agents is still so.
enum Link {
    /// It is, or the machine wasn't reached yet.
    Up,
    /// The connection just ended, at `lost_ms`.
    Dropped { lost_ms: i64, _grace: Task<()> },
    /// It stays away, or is back with views yet to catch up.
    Away { lost_ms: i64 },
}

/// What to do with one action's result.
type AckReply = Box<dyn FnOnce(ActResult, &mut App)>;

/// What to do with one fetch's result.
type FetchReply = Box<dyn FnOnce(Result<FetchBody, FetchError>, &mut App)>;

pub struct SyncHub {
    host: HostId,
    client: Client,
    /// The replies owed to whoever asked for an action's own result, which
    /// run once it is emitted as [`Acked`].
    ack_replies: HashMap<ActionId, AckReply>,
    /// The same for fetches, run once the result is emitted as
    /// [`Fetched`].
    fetch_replies: HashMap<FetchId, FetchReply>,
    state: SyncState,
    /// Whether the machine was reached since the app started.
    reached: bool,
    link: Link,
    leases: Leases,
    /// The cell of every live or lingering subscription.
    cells: HashMap<TopicHandle, Entity<TopicCell>>,
    releases: async_channel::Sender<Topic>,
    /// Ends the subscriptions whose linger is over.
    linger: Option<Task<()>>,
    /// Incoming event queue shared with the background pump for synchronous
    /// draining when a window opens.
    rx: Option<async_channel::Receiver<Event>>,
    _pump: Task<()>,
    _release: Task<()>,
    channel: String,
    /// The last connection announced on stderr, and whether it was
    /// announced ready.
    announced: (u64, bool),
    /// chasmd's latest list of repositories to open, so the project
    /// picker can show it at once and ask again in the background.
    repos: Option<Vec<Repo>>,
    /// The roots new projects are made in, from the same list.
    repo_roots: Vec<RepoRoot>,
    repo_suggestions: Suggestions,
    /// What each window's open resource views have chasmd sample often.
    watches: HashMap<EntityId, JobsWatch>,
    /// Every fetch asked, for tests to read.
    #[cfg(any(test, feature = "test-support"))]
    asked: Vec<(FetchId, FetchReq)>,
    /// Where each earlier page asked for reaches back to.
    #[cfg(any(test, feature = "test-support"))]
    pub older_asked: Vec<Option<chasm_protocol::TimelinePos>>,
    #[cfg(any(test, feature = "test-support"))]
    status_focus: Vec<chasm_model::status_bar::Focus>,
    /// It is [`Self::new_offline`]'s.
    #[cfg(any(test, feature = "test-support"))]
    offline: bool,
    /// Every action sent, for tests to read.
    #[cfg(any(test, feature = "test-support"))]
    acted: Vec<(ActionId, Action)>,
    /// Every answer to a browser call, in order.
    #[cfg(any(test, feature = "test-support"))]
    pub browser_replies: Vec<(u64, Result<chasm_protocol::BrowserReply, String>)>,
    /// Every answer to a call on other machines, in order.
    #[cfg(any(test, feature = "test-support"))]
    pub machine_replies: Vec<(ActionId, Result<chasm_protocol::MachineAnswer, String>)>,
    #[cfg(any(test, feature = "test-support"))]
    acked: Vec<ActionId>,
}

/// An action's result, emitted by the hub once per result.
#[derive(Clone, Debug)]
pub struct Acked {
    pub id: ActionId,
    pub result: ActResult,
}

impl EventEmitter<Acked> for SyncHub {}
impl EventEmitter<chasm_protocol::OpenBrowser> for SyncHub {}
impl EventEmitter<super::state::BrowserCalled> for SyncHub {}
impl EventEmitter<super::state::BrowserCallEnded> for SyncHub {}
impl EventEmitter<chasm_protocol::MachineCall> for SyncHub {}

/// A fetch's result, delivered once to the view that asked, by
/// [`SyncHub::fetch_to`] or [`SyncHub::fetch_then`]; never broadcast.
#[derive(Clone, Debug)]
pub struct Fetched {
    pub req: FetchId,
    pub body: Result<FetchBody, FetchError>,
}

/// The attention edges of one pump batch, in order, emitted after the
/// batch's topic changes: the `Index` view already holds the rows they
/// came with.
#[derive(Clone, Debug)]
pub struct AttentionEdges(pub Vec<AttentionEdge>);

impl EventEmitter<AttentionEdges> for SyncHub {}

/// Notified once per pump batch in which its topic's view changed or
/// turned stale or current. Observe it through a [`Lease`] and read the
/// view from the hub.
pub struct TopicCell;

/// Only a batch consisting solely of appends to one item names it.
pub struct TopicChange {
    pub appended: Option<chasm_model::ItemId>,
}

impl EventEmitter<TopicChange> for TopicCell {}

/// A hold on a topic's subscription; dropping it lets go.
pub struct Lease {
    topic: Topic,
    handle: TopicHandle,
    cell: Entity<TopicCell>,
    releases: async_channel::Sender<Topic>,
}

impl Lease {
    pub fn cell(&self) -> &Entity<TopicCell> {
        &self.cell
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Unbounded: never fails while the hub lives.
        let _ = self.releases.try_send(self.topic.clone());
    }
}

/// A local daemon connection started before GPUI finishes initializing so
/// `chasmd` startup overlaps platform setup.
pub struct PrestartedLocal {
    channel: String,
    client: Client,
    rx: async_channel::Receiver<Event>,
}

fn spawn_event_forwarder(
    events: Events,
    mut stages: Option<Stages>,
) -> async_channel::Receiver<Event> {
    let (tx, rx) = async_channel::bounded::<Event>(PUMP_CAPACITY);
    // Ends once the client stops or the pump is gone.
    std::thread::Builder::new()
        .name("chasm-sync-events".into())
        .spawn(move || {
            while let Some(event) = events.recv() {
                if let Some(stages) = &mut stages {
                    #[cfg(feature = "demo-capture")]
                    super::demo::hold_event(&event);
                    stages.note(&event);
                }
                if tx.send_blocking(event).is_err() {
                    break;
                }
            }
        })
        .expect("spawn the sync event thread");
    rx
}

impl SyncHub {
    /// Starts connecting to (and spawning, if needed) this machine's chasmd
    /// before GPUI starts, then hands off to [`Self::from_prestarted`].
    pub fn prestart_local(paths: ChannelPaths) -> PrestartedLocal {
        let channel = paths.channel.to_string();
        let stages = Stages::new(&paths.data_dir);
        let connector = ChannelConnector::new(paths, true);
        #[cfg(feature = "demo-capture")]
        let connector = super::demo::Held::new(connector);
        let config = Config {
            channel: channel.clone(),
            kind: ClientKind::App,
            build_id: chasm_build::BUILD_ID.to_owned(),
            build_seq: chasm_build::BUILD_SEQ,
        };
        let (client, events) = Client::start(config, connector);
        let rx = spawn_event_forwarder(events, Some(stages));
        PrestartedLocal {
            channel,
            client,
            rx,
        }
    }

    /// Installs a local hub from a connection started with [`Self::prestart_local`].
    pub fn from_prestarted(local: PrestartedLocal, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| {
            Self::new_with_rx(
                HostId::Local,
                local.client,
                Some(local.rx),
                local.channel,
                cx,
            )
        })
    }

    /// Starts the hub of this machine's chasmd, which the app launches with:
    /// the launch's stages are logged in the data directory.
    pub fn start_local(paths: ChannelPaths, cx: &mut App) -> Entity<Self> {
        Self::from_prestarted(Self::prestart_local(paths), cx)
    }

    /// Starts a hub for `host` using any [`Connector`]. When `paused` is
    /// true, the client starts without attempting a connection until
    /// [`Self::resume`].
    pub fn start_with_connector(
        host: HostId,
        channel: String,
        connector: impl Connector,
        paused: bool,
        cx: &mut App,
    ) -> Entity<Self> {
        Self::start(host, channel, connector, paused, None, cx)
    }

    fn start(
        host: HostId,
        channel: String,
        connector: impl Connector,
        paused: bool,
        stages: Option<Stages>,
        cx: &mut App,
    ) -> Entity<Self> {
        let config = Config {
            channel: channel.clone(),
            kind: ClientKind::App,
            build_id: chasm_build::BUILD_ID.to_owned(),
            build_seq: chasm_build::BUILD_SEQ,
        };
        let (client, events) = if paused {
            Client::start_paused(config, connector)
        } else {
            Client::start(config, connector)
        };
        cx.new(|cx| Self::new(host, client, Some((events, stages)), channel, cx))
    }

    /// A hub for `host` that never connects.
    pub fn new_offline(host: HostId, channel: String, cx: &mut App) -> Entity<Self> {
        let config = Config {
            channel: channel.clone(),
            kind: ClientKind::App,
            build_id: chasm_build::BUILD_ID.to_owned(),
            build_seq: chasm_build::BUILD_SEQ,
        };
        let connector = || Err(std::io::Error::other("offline"));
        // Dropping the events stops a started client, so that in a test no
        // background thread wakes the deterministic scheduler.
        let (client, _) = match cx.is_test() {
            true => Client::start(config, connector),
            false => Client::start_paused(config, connector),
        };
        cx.new(|cx| {
            let hub = Self::new(host, client, None, channel, cx);
            #[cfg(any(test, feature = "test-support"))]
            let hub = Self {
                offline: true,
                ..hub
            };
            hub
        })
    }

    /// A hub that never connects, installed as the local entry in
    /// [`HostRegistry`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn init_offline(cx: &mut App) -> Entity<Self> {
        let registry = HostRegistry::init_offline(cx);
        registry.read(cx).local().hub().clone()
    }

    /// The local daemon's hub. Host-bound views and callbacks must retain
    /// their captured [`crate::hosts::HostHandle`] instead of calling this.
    pub fn global(cx: &App) -> Entity<Self> {
        HostRegistry::global(cx).read(cx).local().hub().clone()
    }

    /// The local daemon's hub, where a registry is initialized.
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        let registry = HostRegistry::try_global(cx)?;
        Some(registry.read(cx).local().hub().clone())
    }

    pub fn host(&self) -> &HostId {
        &self.host
    }

    pub fn channel(&self) -> &str {
        &self.channel
    }

    pub fn set_explicitly_disconnected(&mut self, disconnected: bool, cx: &mut Context<Self>) {
        if self.state.set_explicitly_disconnected(disconnected) {
            self.follow_link(cx);
            cx.notify();
        }
    }

    /// When what the views hold of the machine's agents is from.
    pub fn as_of(&self) -> AsOf {
        match self.link {
            Link::Up | Link::Dropped { .. } => AsOf::Now,
            Link::Away { lost_ms } => AsOf::Lost(lost_ms),
        }
    }

    /// Whether the connection ended a moment ago, which the app doesn't show
    /// yet.
    pub fn just_dropped(&self) -> bool {
        matches!(self.link, Link::Dropped { .. })
    }

    /// Whether the app says that chasmd is out of reach.
    pub fn shows_offline(&self) -> bool {
        self.state.offline() && !self.just_dropped()
    }

    /// Brings [`Self::link`] up to date with the state.
    fn follow_link(&mut self, cx: &mut Context<Self>) {
        self.reached |= self.state.connected();
        let gone = self.reached && self.state.offline();
        match self.link {
            Link::Up if gone => {
                let grace = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(DROP_GRACE).await;
                    let _ = this.update(cx, |hub, cx| {
                        if let Link::Dropped { lost_ms, .. } = hub.link {
                            hub.link = Link::Away { lost_ms };
                            cx.notify();
                        }
                    });
                });
                self.link = Link::Dropped {
                    lost_ms: now_ms(),
                    _grace: grace,
                };
            }
            Link::Dropped { .. } if !gone => self.link = Link::Up,
            // Its views are from before until each has its snapshot.
            Link::Away { .. } if self.state.can_act() => self.link = Link::Up,
            _ => {}
        }
        // The user's own doing needs no grace.
        if let Link::Dropped { lost_ms, .. } = self.link
            && self.state.explicitly_disconnected()
        {
            self.link = Link::Away { lost_ms };
        }
    }

    /// A hub applying `events`; without them, it never hears from `client`.
    fn new(
        host: HostId,
        client: Client,
        events: Option<(Events, Option<Stages>)>,
        channel: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let rx = events.map(|(events, stages)| spawn_event_forwarder(events, stages));
        Self::new_with_rx(host, client, rx, channel, cx)
    }

    fn new_with_rx(
        host: HostId,
        client: Client,
        rx: Option<async_channel::Receiver<Event>>,
        channel: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let pump_rx = rx.clone();
        let pump = cx.spawn(async move |this, cx| {
            let Some(rx) = pump_rx else {
                return;
            };
            while let Ok(first) = rx.recv().await {
                let Ok(more) = this.update(cx, |hub, cx| hub.pump(first, &rx, cx)) else {
                    return;
                };
                if more {
                    // Let input and drawing in before the next batch.
                    futures_lite::future::yield_now().await;
                }
            }
        });
        let (releases, released) = async_channel::unbounded::<Topic>();
        let release = cx.spawn(async move |this, cx| {
            while let Ok(topic) = released.recv().await {
                if this.update(cx, |hub, cx| hub.release(&topic, cx)).is_err() {
                    return;
                }
            }
        });
        Self {
            host,
            client,
            ack_replies: HashMap::new(),
            fetch_replies: HashMap::new(),
            state: SyncState::default(),
            reached: false,
            link: Link::Up,
            leases: Leases::default(),
            cells: HashMap::new(),
            releases,
            linger: None,
            rx,
            _pump: pump,
            _release: release,
            channel,
            announced: (0, false),
            repos: None,
            repo_roots: Vec::new(),
            repo_suggestions: Suggestions::default(),
            watches: HashMap::new(),
            #[cfg(any(test, feature = "test-support"))]
            asked: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            older_asked: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            status_focus: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            offline: false,
            #[cfg(any(test, feature = "test-support"))]
            acted: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            browser_replies: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            machine_replies: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            acked: Vec::new(),
        }
    }

    /// Applies events already queued from chasmd without waiting for the
    /// async pump task's next turn, so a freshly opened window can draw
    /// initial snapshots on its first frame.
    pub fn drain_pending(&mut self, cx: &mut Context<Self>) {
        let Some(rx) = self.rx.clone() else {
            return;
        };
        let start = Instant::now();
        while start.elapsed() < Budget::DEFAULT.time {
            let Ok(first) = rx.try_recv() else {
                break;
            };
            if !self.pump(first, &rx, cx) {
                break;
            }
        }
    }

    /// Applies a batch of events starting with `first`. Returns whether
    /// more may be waiting.
    fn pump(
        &mut self,
        first: Event,
        rx: &async_channel::Receiver<Event>,
        cx: &mut Context<Self>,
    ) -> bool {
        let client = &self.client;
        let could_act = self.state.can_act();
        let more = self.state.drain(
            first,
            || rx.try_recv().ok(),
            Budget::DEFAULT,
            Instant::now,
            |desync| {
                eprintln!("chasm-app: {desync}; subscribing again");
                client.resync(desync.handle, desync.sub);
            },
        );
        self.announce(cx);
        self.publish_changes(could_act, cx);
        more
    }

    /// Applies `events` as a batch from chasmd.
    #[cfg(any(test, feature = "test-support"))]
    pub fn apply_events(&mut self, events: Vec<Event>, cx: &mut Context<Self>) {
        let could_act = self.state.can_act();
        for event in events {
            if let Event::Ack { action_id, .. } = &event {
                self.acked.push(*action_id);
            }
            self.state.apply(event);
        }
        self.publish_changes(could_act, cx);
    }

    /// The handle `topic`'s view is tracked under.
    #[cfg(any(test, feature = "test-support"))]
    pub fn handle(&self, topic: &Topic) -> Option<TopicHandle> {
        self.leases.handle(topic)
    }

    /// Tells the views' cells and the hub's observers what the last batch
    /// changed. `could_act`: whether actions could be sent before it.
    fn publish_changes(&mut self, could_act: bool, cx: &mut Context<Self>) {
        self.follow_link(cx);
        let changes = self.state.take_changes();
        for (handle, appended) in changes.topics {
            if let Some(cell) = self.cells.get(&handle) {
                cell.update(cx, |_, cx| {
                    cx.emit(TopicChange { appended });
                    cx.notify();
                });
            }
        }
        // Taking a topic current, or a new one, can flip it too.
        if changes.status || self.state.can_act() != could_act {
            cx.notify();
        }
        for (id, result) in changes.acks {
            let reply = self.ack_replies.remove(&id);
            cx.emit(Acked {
                id,
                result: result.clone(),
            });
            // Deferred, not called here: the reply may read the hub, which
            // this update holds. The effect queue is in order, so it runs
            // right after the subscribers of the emit before it.
            if let Some(reply) = reply {
                cx.defer(move |cx| reply(result, cx));
            }
        }
        for (req, body) in changes.fetches {
            self.fetched(req, body, cx);
        }
        if !changes.edges.is_empty() {
            cx.emit(AttentionEdges(changes.edges));
        }
        for open in changes.browsers {
            cx.emit(open);
        }
        for call in changes.browser_calls {
            cx.emit(call);
        }
        for ended in changes.browser_ended {
            cx.emit(ended);
        }
        for call in changes.machine_calls {
            cx.emit(call);
        }
    }

    /// Delivers a fetch's result to its asker, keeping the repositories
    /// of any list of them.
    fn fetched(
        &mut self,
        req: FetchId,
        body: Result<FetchBody, FetchError>,
        cx: &mut Context<Self>,
    ) {
        if let Ok(FetchBody::Repos {
            repos,
            roots,
            suggestions,
        }) = &body
        {
            self.repos = Some(repos.clone());
            self.repo_roots = roots.clone();
            self.repo_suggestions = suggestions.clone();
        }
        // Deferred like an action's reply: it may read the hub, which this
        // update holds.
        if let Some(reply) = self.fetch_replies.remove(&req) {
            cx.defer(move |cx| reply(body, cx));
        }
    }

    /// A fetch's result as if chasmd sent it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn answer(
        &mut self,
        req: FetchId,
        body: Result<FetchBody, FetchError>,
        cx: &mut Context<Self>,
    ) {
        self.fetched(req, body, cx);
    }

    /// The repositories chasmd last listed, if it has.
    pub fn repos(&self) -> Option<&[Repo]> {
        self.repos.as_deref()
    }

    /// The roots scanned and new projects are made in, as chasmd last
    /// listed them.
    pub fn repo_roots(&self) -> &[RepoRoot] {
        &self.repo_roots
    }

    /// What chasmd last suggested opening or scanning.
    pub fn repo_suggestions(&self) -> &Suggestions {
        &self.repo_suggestions
    }

    /// Tells stderr when chasmd welcomes a connection and when it is ready,
    /// so a run can be checked without looking at the window. A server's
    /// lines start with its name. Once ready, it asks for the repositories,
    /// so the project picker opens on them.
    fn announce(&mut self, cx: &App) {
        let tell = |what: &str| {
            let server = (!self.host.is_local())
                .then(|| HostRegistry::try_global(cx))
                .flatten()
                .map(|hosts| format!("{}: ", hosts.read(cx).host_display_name(&self.host)))
                .unwrap_or_default();
            eprintln!("chasm-app: {server}{what} on channel {}", self.channel);
        };
        let connection = self.state.connection();
        if connection != self.announced.0 {
            tell("welcomed by chasmd");
            self.announced = (connection, false);
        }
        if self.state.connected() && !self.announced.1 {
            tell("ready");
            self.announced.1 = true;
            self.client.fetch(FetchReq::Repos {});
        }
    }

    /// Holds `topic`, subscribing it unless a subscription is live or
    /// lingering.
    pub fn acquire(&mut self, topic: Topic, cx: &mut Context<Self>) -> Lease {
        let client = &self.client;
        let mut subscribed = false;
        let handle = self.leases.acquire(&topic, || {
            subscribed = true;
            client.subscribe(topic.clone())
        });
        if subscribed {
            let could_act = self.state.can_act();
            // Tracked before the pump runs again, so no event is missed.
            self.state.store_mut().track(handle, topic.clone());
            self.cells.insert(handle, cx.new(|_| TopicCell));
            // The items' followers, who don't hold them, look again.
            if self.state.can_act() != could_act || matches!(topic, Topic::StatusBar {}) {
                cx.notify();
            }
        }
        self.schedule_linger(cx);
        Lease {
            topic,
            handle,
            cell: self.cells[&handle].clone(),
            releases: self.releases.clone(),
        }
    }

    fn release(&mut self, topic: &Topic, cx: &mut Context<Self>) {
        if self.leases.release(topic, Instant::now()).is_some() {
            self.schedule_linger(cx);
        }
    }

    /// Arms the timer for the next subscription whose linger ends.
    fn schedule_linger(&mut self, cx: &mut Context<Self>) {
        let Some(at) = self.leases.next_expiry() else {
            self.linger = None;
            return;
        };
        self.linger = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(at.saturating_duration_since(Instant::now()))
                .await;
            let _ = this.update(cx, |hub, cx| hub.expire(Instant::now(), cx));
        }));
    }

    fn expire(&mut self, now: Instant, cx: &mut Context<Self>) {
        let could_act = self.state.can_act();
        for handle in self.leases.expire(now) {
            self.client.unsubscribe(handle);
            self.state.store_mut().untrack(handle);
            self.cells.remove(&handle);
        }
        if self.state.can_act() != could_act {
            self.follow_link(cx);
            cx.notify();
        }
        self.schedule_linger(cx);
    }

    pub fn state(&self) -> &SyncState {
        &self.state
    }

    /// How many leases hold `topic` now.
    #[cfg(any(test, feature = "test-support"))]
    pub fn holders(&self, topic: &Topic) -> usize {
        self.leases.holders(topic)
    }

    /// The `Index`'s rows, while some view holds it.
    pub fn index(&self) -> Option<&HashMap<chasm_protocol::Key, chasm_protocol::Row>> {
        let handle = self.leases.handle(&Topic::Index {})?;
        match self.state.view(handle)? {
            (View::Index(rows), _) => Some(rows),
            _ => None,
        }
    }

    /// What chasmd says of itself, while some view holds the `Index`.
    pub fn daemon(&self) -> Option<&chasm_protocol::DaemonRow> {
        match self.index()?.get(&chasm_protocol::Key::Daemon {})? {
            chasm_protocol::Row::Daemon(daemon) => Some(daemon),
            _ => None,
        }
    }

    /// The cell of a topic some view holds, for one that shows what is
    /// there without holding it: it isn't subscribed for that, and goes
    /// once its holders have let go.
    pub fn followed(&self, topic: &Topic) -> Option<Entity<TopicCell>> {
        self.cells.get(&self.leases.handle(topic)?).cloned()
    }

    /// The view of a topic some view holds; see [`Self::followed`].
    pub fn followed_view(&self, topic: &Topic) -> Option<&View> {
        let (view, _) = self.state.view(self.leases.handle(topic)?)?;
        Some(view)
    }

    /// A held topic's view, and whether it follows a live subscription.
    pub fn view(&self, lease: &Lease) -> Option<(&View, bool)> {
        self.state.view(lease.handle)
    }

    /// [`SyncState::current`] of the held topics `leases`.
    pub fn current(&self, leases: &[&Lease]) -> bool {
        let handles: Vec<_> = leases.iter().map(|l| l.handle).collect();
        self.state.current(&handles)
    }

    /// How many snapshots a held topic's view took; see
    /// [`SyncState::snapshots`].
    pub fn snapshots(&self, lease: &Lease) -> u64 {
        self.state.snapshots(lease.handle)
    }

    /// Asks for the page of a held timeline before its shown rows, unless
    /// its start is shown, it isn't current, or a page is on its way. With
    /// `until` the page reaches back to there.
    pub fn load_older(&mut self, lease: &Lease, until: Option<chasm_protocol::TimelinePos>) {
        if let Some((sub, cursor)) = self.state.store_mut().begin_load_older(lease.handle) {
            #[cfg(any(test, feature = "test-support"))]
            self.older_asked.push(until);
            self.client.load_older(lease.handle, sub, cursor, until);
        }
    }

    /// Drops the connection to chasmd and stops connecting, or starting
    /// chasmd, until [`Self::resume`], so chasmd sees the app gone and lets
    /// another take its place.
    pub fn pause(&mut self) {
        self.client.pause();
    }

    /// Connects again after [`Self::pause`].
    pub fn resume(&mut self) {
        self.client.resume();
    }

    /// Connects again now, clearing the cutoff after chasmd crashed
    /// repeatedly.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.state.clear_error();
        self.client.retry();
        cx.notify();
    }

    /// Submits an action under a fresh ID; its result is emitted as
    /// [`Acked`]. It is sent once chasmd is ready, and again on every
    /// connection until acknowledged.
    pub fn act(&mut self, action: Action) -> ActionId {
        #[cfg(any(test, feature = "test-support"))]
        let sent = action.clone();
        let id = self.client.act(action);
        #[cfg(any(test, feature = "test-support"))]
        self.acted.push((id, sent));
        id
    }

    /// Actions chasmd hasn't acknowledged, oldest first.
    pub fn pending(&self) -> Vec<(ActionId, Action)> {
        // A test's offline hub has a stopped client, which keeps none.
        #[cfg(any(test, feature = "test-support"))]
        if self.offline {
            return (self.acted.iter())
                .filter(|(id, _)| !self.acked.contains(id))
                .cloned()
                .collect();
        }
        self.client.pending()
    }

    /// Drops a pending action's reply callback and asks the client not to
    /// replay it on reconnect. Used for `Action::LaunchRemote` once the launch
    /// becomes uncertain or is canceled, so reconnects query `LaunchStatus`
    /// instead of silently replaying before a cancellation check.
    pub fn discard(&mut self, id: ActionId) -> bool {
        self.ack_replies.remove(&id);
        #[cfg(any(test, feature = "test-support"))]
        self.acked.extend([id]);
        self.client.discard(id)
    }

    /// Every action sent, in order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn acted(&self) -> &[(ActionId, Action)] {
        &self.acted
    }

    /// The topics followed whose views aren't current, for tests to serve.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stale(&mut self) -> Vec<(TopicHandle, Topic)> {
        let store = self.state.store_mut();
        let handles: Vec<_> = store.handles().collect();
        (handles.into_iter())
            .filter_map(|h| store.get(h).map(|t| (h, t)))
            .filter(|(_, t)| !t.is_current())
            .map(|(h, t)| (h, t.topic.clone()))
            .collect()
    }

    /// [`Self::act`], and `reply` is called with the result, on `view`,
    /// right after [`Acked`] is emitted for it: after the state the
    /// result belongs to is in, and after the subscribers of the emit
    /// have seen it. The reply is dropped unrun if `view` is gone by
    /// then. The result is also emitted as [`Acked`] as for any action.
    pub fn act_then<V: 'static>(
        &mut self,
        action: Action,
        view: WeakEntity<V>,
        reply: impl FnOnce(&mut V, ActionId, ActResult, &mut Context<V>) + 'static,
    ) -> ActionId {
        let id = self.act(action);
        self.on_acked(id, view, reply);
        id
    }

    /// Calls `reply` as [`Self::act_then`] does for the action `id`, one
    /// already sent. Nothing is called if its result was emitted already.
    pub fn on_acked<V: 'static>(
        &mut self,
        id: ActionId,
        view: WeakEntity<V>,
        reply: impl FnOnce(&mut V, ActionId, ActResult, &mut Context<V>) + 'static,
    ) {
        self.ack_replies.insert(
            id,
            Box::new(move |result, cx| {
                view.update(cx, |view, cx| reply(view, id, result, cx)).ok();
            }),
        );
    }

    /// [`Self::fetch`], and `reply` is called with the result, on `view`,
    /// once it arrives, after the state it belongs to is in. The reply is
    /// dropped unrun if `view` is gone by then.
    pub fn fetch_then<V: 'static>(
        &mut self,
        what: FetchReq,
        view: WeakEntity<V>,
        reply: impl FnOnce(&mut V, FetchId, Result<FetchBody, FetchError>, &mut Context<V>) + 'static,
    ) -> FetchId {
        let id = self.fetch(what);
        self.fetch_replies.insert(
            id,
            Box::new(move |body, cx| {
                view.update(cx, |view, cx| reply(view, id, body, cx)).ok();
            }),
        );
        id
    }

    /// [`Self::fetch_then`] for a view that takes the result as
    /// [`Fetched`], which carries the ID to check against the one it
    /// holds.
    pub fn fetch_to<V: 'static>(
        &mut self,
        what: FetchReq,
        view: WeakEntity<V>,
        reply: fn(&mut V, &Fetched, &mut Context<V>),
    ) -> FetchId {
        self.fetch_then(what, view, move |v, req, body, cx| {
            reply(v, &Fetched { req, body }, cx)
        })
    }

    /// Sends a one-shot read; its result goes to whoever asked, under the
    /// returned ID, an error at once while not connected and when the
    /// connection drops before it arrives. The result is dropped unless
    /// asked through [`Self::fetch_then`] or [`Self::fetch_to`].
    pub fn fetch(&mut self, what: FetchReq) -> FetchId {
        #[cfg(any(test, feature = "test-support"))]
        let asked = what.clone();
        let id = self.client.fetch(what);
        #[cfg(any(test, feature = "test-support"))]
        self.asked.push((id, asked));
        id
    }

    /// Where the user went, in order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn status_focuses(&self) -> &[chasm_model::status_bar::Focus] {
        &self.status_focus
    }

    /// Every fetch asked, in order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn asked(&self) -> &[(FetchId, FetchReq)] {
        &self.asked
    }

    /// Has chasmd sample `worktrees`, or every worktree if `all`, often
    /// while `owner`'s views show them, and the ports of Chasm's jobs if
    /// they show `ports`; what every owner asks is merged.
    pub fn watch_jobs(&mut self, owner: EntityId, watch: JobsWatch) {
        if watch.is_empty() {
            self.watches.remove(&owner);
        } else {
            self.watches.insert(owner, watch);
        }
        let mut worktrees: Vec<WorktreeRef> = (self.watches.values())
            .flat_map(|w| w.worktrees.iter().cloned())
            .collect();
        worktrees.sort_by(|a, b| (&a.project, &a.path).cmp(&(&b.project, &b.path)));
        worktrees.dedup();
        self.client.watch_jobs(JobsWatch {
            worktrees,
            all_worktrees: self.watches.values().any(|w| w.all_worktrees),
            ports: self.watches.values().any(|w| w.ports),
        });
    }

    /// Tells chasmd what the app shows: see [`chasm_client::Showing`].
    pub fn showing(&mut self, showing: chasm_client::Showing) {
        self.client.showing(showing);
    }

    /// Tells chasmd where the user is, for the status bar items that ask.
    pub fn status_focus(&mut self, focus: chasm_model::status_bar::Focus) {
        #[cfg(any(test, feature = "test-support"))]
        if self.status_focus.last() != Some(&focus) {
            self.status_focus.push(focus.clone());
        }
        self.client.status_focus(focus);
    }

    /// Answers a call on other machines.
    pub fn machine_reply(
        &mut self,
        id: ActionId,
        result: Result<chasm_protocol::MachineAnswer, String>,
    ) {
        #[cfg(any(test, feature = "test-support"))]
        self.machine_replies.push((id, result.clone()));
        self.client.machine_reply(id, result);
    }

    /// Answers an agent's browser call.
    pub fn browser_reply(
        &mut self,
        call: u64,
        result: Result<chasm_protocol::BrowserReply, String>,
    ) {
        #[cfg(any(test, feature = "test-support"))]
        self.browser_replies.push((call, result.clone()));
        self.client.browser_reply(call, result);
    }

    /// Tells chasmd a window became active, so it can refresh what it
    /// reads from elsewhere.
    pub fn focused(&mut self) {
        self.client.focused();
    }

    /// [`Self::act`] under a chosen ID.
    pub fn act_with_id(&mut self, id: ActionId, action: Action) {
        #[cfg(any(test, feature = "test-support"))]
        self.acted.push((id, action.clone()));
        self.client.act_with_id(id, action);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;

    /// What a view saw, in order.
    #[derive(Default)]
    struct Seen(Vec<String>);

    fn setup(cx: &mut TestAppContext) -> (Entity<SyncHub>, Entity<Seen>) {
        let hub = cx.update(SyncHub::init_offline);
        (hub, cx.new(|_| Seen::default()))
    }

    fn done() -> ActResult {
        ActResult::Done {
            created: None,
            draft_rev: None,
        }
    }

    fn ack(id: ActionId, cx: &mut TestAppContext, hub: &Entity<SyncHub>) {
        hub.update(cx, |hub, cx| {
            hub.apply_events(
                vec![Event::Ack {
                    action_id: id,
                    result: done(),
                }],
                cx,
            )
        });
        cx.run_until_parked_with_frame();
    }

    fn action() -> Action {
        Action::SetUiState {
            ui_state: "{}".into(),
            profile: None,
        }
    }

    /// What was known when a connection went stands until every view is
    /// current again, and a drop that heals at once never shows.
    #[gpui::test]
    fn only_a_connection_that_stays_away_holds_the_time(cx: &mut TestAppContext) {
        use chasm_client::ConnState;
        use chasm_protocol::DaemonPhase;
        let (hub, seen) = setup(cx);
        let told = seen.clone();
        let _sub = cx.update(|cx| {
            cx.observe(&hub, move |hub, cx| {
                let lost = hub.read(cx).as_of().lost();
                told.update(cx, |seen, _| seen.0.push(lost.to_string()));
            })
        });
        let apply = |events: Vec<Event>, cx: &mut TestAppContext| {
            hub.update(cx, |hub, cx| hub.apply_events(events, cx));
            cx.run_until_parked();
        };
        let up = || {
            vec![
                Event::Welcome {
                    instance: "01JEB6Q8Z3M4N5P6Q7R8S9T0VW".parse().unwrap(),
                    build_id: "x".into(),
                    build_seq: 1,
                    projection_epoch: 1,
                    phase: DaemonPhase::Ready {},
                    store_id: String::new(),
                },
                Event::State(ConnState::Ready),
            ]
        };
        let down = || vec![Event::State(ConnState::Disconnected)];
        let as_of = |cx: &mut TestAppContext| hub.read_with(cx, |hub, _| hub.as_of());
        let wait = |by: Duration, cx: &mut TestAppContext| {
            cx.advance_clock(by);
            cx.run_until_parked();
        };
        // Never reached, it has nothing to hold.
        apply(vec![Event::State(ConnState::Connecting)], cx);
        apply(down(), cx);
        wait(DROP_GRACE * 2, cx);
        assert!(!as_of(cx).lost());

        apply(up(), cx);
        apply(down(), cx);
        wait(DROP_GRACE / 2, cx);
        apply(up(), cx);
        wait(DROP_GRACE * 2, cx);
        seen.read_with(cx, |seen, _| assert!(!seen.0.contains(&"true".to_owned())));

        apply(down(), cx);
        wait(DROP_GRACE * 2, cx);
        let held = as_of(cx);
        assert!(held.lost());
        seen.read_with(cx, |seen, _| assert_eq!(seen.0.last().unwrap(), "true"));
        // Attempts change nothing, nor does a connection whose views are
        // still from before.
        apply(vec![Event::State(ConnState::Connecting)], cx);
        assert_eq!(as_of(cx), held);
        hub.update(cx, |hub, _| {
            let handle = TopicHandle(7);
            hub.state.store_mut().track(handle, Topic::Index {});
        });
        apply(up(), cx);
        assert_eq!(as_of(cx), held);
        hub.update(cx, |hub, _| hub.state.store_mut().untrack(TopicHandle(7)));
        apply(up(), cx);
        assert!(!as_of(cx).lost());

        // The user's own disconnecting shows at once.
        hub.update(cx, |hub, cx| hub.set_explicitly_disconnected(true, cx));
        assert!(as_of(cx).lost());
    }

    #[gpui::test]
    fn an_action_hears_its_own_result_only(cx: &mut TestAppContext) {
        let (hub, seen) = setup(cx);
        let (mine, other) = hub.update(cx, |hub, _| {
            let mine = hub.act_then(
                action(),
                seen.downgrade(),
                |seen: &mut Seen, id, result, _| seen.0.push(format!("{id:?} {result:?}")),
            );
            (mine, hub.act(action()))
        });
        ack(other, cx, &hub);
        seen.read_with(cx, |seen, _| assert!(seen.0.is_empty()));
        ack(mine, cx, &hub);
        seen.read_with(cx, |seen, _| {
            assert_eq!(seen.0, [format!("{mine:?} {:?}", done())])
        });
        // Once only.
        ack(mine, cx, &hub);
        seen.read_with(cx, |seen, _| assert_eq!(seen.0.len(), 1));
    }

    #[gpui::test]
    fn the_reply_runs_after_the_broadcast_and_can_read_the_hub(cx: &mut TestAppContext) {
        let (hub, seen) = setup(cx);
        let order = Rc::new(RefCell::new(Vec::new()));
        let heard = order.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&hub, move |_, _: &Acked, _| {
                heard.borrow_mut().push("broadcast")
            })
        });
        let (replies, reading) = (order.clone(), hub.clone());
        let id = hub.update(cx, |hub, _| {
            hub.act_then(action(), seen.downgrade(), move |_: &mut Seen, _, _, cx| {
                // Would panic if the reply ran inside the hub's own update.
                let _ = reading.read(cx).state();
                replies.borrow_mut().push("reply")
            })
        });
        ack(id, cx, &hub);
        assert_eq!(*order.borrow(), ["broadcast", "reply"]);
    }
}
