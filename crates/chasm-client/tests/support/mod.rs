//! An in-memory reference publisher: the truth the oracle compares client
//! stores against, published through [`OutQueue`]s the way chasmd's
//! publisher will.
//!
//! Every change updates the truth, then queues ops on every subscription
//! of every connection, leaving out rows below a timeline subscription's
//! window: those arrive with their page. A queue overflow takes a fresh
//! snapshot, as the queue's contract requires; a connection whose queue
//! failed is marked dead for the simulation to drop.
//!
//! A `LoadOlder` is answered only if its cursor is the subscription's
//! window start; any other one was sent before a reset the client hasn't
//! seen yet, which also clears its request, and is ignored. While
//! recovering, subscriptions get `Building` snapshots and no ops until
//! recovery ends with their full snapshots and `DaemonReady`.

use std::collections::{BTreeMap, HashMap};

/// Counts of what happened, so tests can't pass vacuously.
pub type Stats = BTreeMap<&'static str, u64>;
use std::time::Instant;

use chasm_client::WorkspaceView;
use chasm_model::{ActionId, Item, ItemBody, ItemId, ItemStatus, LiveState, ScopeId, SessionId};
use chasm_model::{DividerId, PaneId, WindowId};
use chasm_protocol::layout::{
    Axis, Binding, LayoutRev, Ratio, Side, WorkspaceSelection, WorktreeLayout,
};
use chasm_protocol::queue::{Limits, OutQueue, Overflow, Pushed};
use chasm_protocol::{
    ActResult, Action, ClientMsg, CommandEnd, DaemonPhase, DaemonRow, Draft, DraftRev, ItemRev,
    Key, LiveSnapshot, Op, OutboxRow, OutboxStatus, PROTOCOL, PageCursor, ProjectId, Rejection,
    ResetReason, Row, RunSeq, ServerMsg, SessionStatus, SessionSummary, SubId, TerminalId,
    TerminalKind, TerminalLifecycle, TerminalRow, TimelinePos, TimelineRow, Topic, TopicSnapshot,
    WorktreeRef,
};

/// Rows a fresh timeline snapshot shows.
pub const TAIL: u32 = 3;
/// Rows a page holds.
pub const PAGE: usize = 2;

pub fn session(n: u8) -> SessionId {
    SessionId(ulid::Ulid(0x0100 + u128::from(n)))
}

pub fn terminal(n: u8) -> TerminalId {
    TerminalId(ulid::Ulid(0x0200 + u128::from(n)))
}

/// The topics every simulated client subscribes.
pub fn topics() -> Vec<Topic> {
    vec![
        Topic::Index {},
        Topic::Live {
            session: session(0),
        },
        Topic::Timeline {
            session: session(0),
            scope: ScopeId::Main {},
            tail: TAIL,
        },
        Topic::Workspace {},
    ]
}

/// The worktree of simulated layout `n`.
pub fn worktree(n: u8) -> WorktreeRef {
    WorktreeRef {
        project: ProjectId("p".into()),
        path: format!("/tmp/w{n}"),
    }
}

/// The lowest position a timeline window with this cursor shows.
pub fn low(older: Option<PageCursor>) -> TimelinePos {
    older.map_or(TimelinePos(0), |c| c.before)
}

/// A subscription as the publisher sees it.
#[derive(Clone)]
struct Sub {
    id: SubId,
    topic: Topic,
    /// The lowest timeline position it shows.
    low: TimelinePos,
    /// Its last snapshot is `Building`.
    building: bool,
}

/// One client connection as the publisher sees it.
pub struct Conn {
    pub queue: OutQueue,
    /// By subscription ID, so iteration order is reproducible.
    subs: BTreeMap<u32, Sub>,
    pub dead: bool,
}

pub struct Publisher {
    pub epoch: u64,
    pub index: HashMap<Key, Row>,
    pub live: LiveSnapshot,
    pub timeline: BTreeMap<TimelinePos, TimelineRow>,
    pub workspace: WorkspaceView,
    /// Each `Workspace` key's latest revision, removed rows included.
    layout_revs: HashMap<Key, u64>,
    next_pos: u64,
    next_item: u64,
    receipts: HashMap<ActionId, (Action, ActResult)>,
    /// How often each action took effect: never more than once.
    pub effects: HashMap<ActionId, u32>,
    pub conns: BTreeMap<usize, Conn>,
    pub recovering: bool,
    pub stats: Stats,
}

impl Default for Publisher {
    fn default() -> Self {
        Self::new()
    }
}

impl Publisher {
    pub fn new() -> Self {
        let mut index = HashMap::new();
        let daemon = Row::Daemon(DaemonRow {
            phase: DaemonPhase::Ready {},
            harnesses: Vec::new(),
            usage: Vec::new(),
            plugin_problem: None,
            disk_full: false,
            profiles: Vec::new(),
        });
        index.insert(daemon.key(), daemon);
        Self {
            epoch: 1,
            index,
            live: LiveSnapshot {
                usage: None,
                pace: None,
                state: LiveState::default(),
                draft: Draft {
                    attachments: Vec::new(),
                    rev: DraftRev(0),
                    text: String::new(),
                },
                queued: vec![],
                edit: None,
                stash: Vec::new(),
                outbox: vec![],
                resume_blocked: None,
                wakeups: Vec::new(),
                ci_notices: Vec::new(),
                watches: Vec::new(),
                findings: Vec::new(),
                automations: Vec::new(),
                findings_older: false,
                speed: Default::default(),
                secret: None,
                mcp: Vec::new(),
                catalog: None,
            },
            timeline: BTreeMap::new(),
            workspace: WorkspaceView::default(),
            layout_revs: HashMap::new(),
            next_pos: 1,
            next_item: 0,
            receipts: HashMap::new(),
            effects: HashMap::new(),
            conns: BTreeMap::new(),
            recovering: false,
            stats: Stats::new(),
        }
    }

    fn count(&mut self, what: &'static str) {
        *self.stats.entry(what).or_default() += 1;
    }

    pub fn connect(&mut self, ix: usize, limits: Limits) {
        self.conns.insert(
            ix,
            Conn {
                queue: OutQueue::new(limits),
                subs: BTreeMap::new(),
                dead: false,
            },
        );
    }

    pub fn disconnect(&mut self, ix: usize) {
        if let Some(conn) = self.conns.remove(&ix) {
            *self.stats.entry("merged ops").or_default() += conn.queue.merged();
        }
    }

    pub fn len(&self) -> u64 {
        self.timeline.len() as u64
    }

    /// What a new or reset subscription to `topic` gets now.
    fn current(&self, id: SubId, topic: Topic) -> (TopicSnapshot, Sub) {
        let (body, low) = if self.recovering {
            (TopicSnapshot::Building {}, TimelinePos(0))
        } else {
            snapshot(self, &topic)
        };
        let building = self.recovering;
        let sub = Sub {
            id,
            topic,
            low,
            building,
        };
        (body, sub)
    }

    /// The lowest timeline position subscription `sub` of `conn` shows.
    pub fn window(&self, conn: usize, sub: SubId) -> Option<TimelinePos> {
        Some(self.conns.get(&conn)?.subs.get(&sub.0)?.low)
    }

    fn cursor(&self, before: TimelinePos) -> PageCursor {
        PageCursor {
            epoch: self.epoch,
            before,
        }
    }

    /// Answers what the client on connection `ix` sent.
    pub fn handle(&mut self, ix: usize, msg: ClientMsg, now: Instant) {
        let Some(mut conn) = self.conns.remove(&ix) else {
            return;
        };
        if self.handle_on(&mut conn, msg, now).is_err() {
            conn.dead = true;
        }
        self.conns.insert(ix, conn);
    }

    fn handle_on(&mut self, conn: &mut Conn, msg: ClientMsg, now: Instant) -> Result<(), Overflow> {
        match msg {
            ClientMsg::Hello { .. } => conn.queue.push_global(ServerMsg::Welcome {
                protocol: PROTOCOL,
                instance: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                build_id: "oracle".into(),
                build_seq: 1,
                projection_epoch: self.epoch,
                phase: if self.recovering {
                    DaemonPhase::Recovering { done: 0, total: 2 }
                } else {
                    DaemonPhase::Ready {}
                },
                store_id: String::new(),
            }),
            ClientMsg::Subscribe { sub, topic } => {
                let (body, state) = self.current(sub, topic);
                conn.subs.insert(sub.0, state);
                conn.queue.subscribe(sub, body)
            }
            ClientMsg::Unsubscribe { sub } => {
                conn.subs.remove(&sub.0);
                conn.queue.unsubscribe(sub);
                Ok(())
            }
            ClientMsg::LoadOlder { sub, cursor, .. } => {
                let Some(state) = conn.subs.get(&sub.0).cloned() else {
                    return Ok(());
                };
                if state.building {
                    return Ok(());
                }
                if cursor.epoch != self.epoch {
                    let (body, state) = self.current(sub, state.topic);
                    conn.subs.insert(sub.0, state);
                    return conn.queue.reset(sub, ResetReason::StaleCursor {}, body);
                }
                if cursor != self.cursor(state.low) {
                    self.count("stale load older ignored");
                    return Ok(());
                }
                let below: Vec<_> = self.timeline.range(..state.low).map(|(_, r)| r).collect();
                let skip = below.len().saturating_sub(PAGE);
                let rows: Vec<_> = below[skip..].iter().map(|r| (*r).clone()).collect();
                let older = (skip > 0).then(|| self.cursor(rows[0].pos));
                conn.subs.insert(
                    sub.0,
                    Sub {
                        low: low_of(older),
                        ..state
                    },
                );
                conn.queue.push_page(sub, rows, older)
            }
            ClientMsg::Act { .. } if self.recovering => {
                unreachable!("actions wait for DaemonReady")
            }
            ClientMsg::Act { action_id, action } => {
                let result = match self.receipts.get(&action_id) {
                    Some((stored, result)) if *stored == action => result.clone(),
                    Some(_) => ActResult::Rejected {
                        reason: Rejection::PayloadMismatch {},
                    },
                    None => {
                        *self.effects.entry(action_id).or_default() += 1;
                        let (result, changes) = self.execute(action_id, &action);
                        self.receipts.insert(action_id, (action, result.clone()));
                        // The action's own connection is out of the map
                        // while it is handled.
                        let mut stats = std::mem::take(&mut self.stats);
                        let own = publish_on(&mut stats, self, conn, &changes, now);
                        self.stats = stats;
                        self.publish(&changes, now);
                        own?;
                        result
                    }
                };
                conn.queue.push_global(ServerMsg::Ack { action_id, result })
            }
            ClientMsg::Fetch { .. }
            | ClientMsg::ShutdownForUpgrade { .. }
            | ClientMsg::Ctl { .. }
            | ClientMsg::Focused {}
            | ClientMsg::WatchJobs { .. }
            | ClientMsg::Showing { .. }
            | ClientMsg::StatusFocus { .. }
            | ClientMsg::MachineReply { .. }
            | ClientMsg::BrowserReply { .. } => Ok(()),
        }
    }

    /// Applies an action to the truth; returns its result and changes.
    fn execute(&mut self, id: ActionId, action: &Action) -> (ActResult, Vec<Change>) {
        match action {
            Action::SetDraft { text, base_rev, .. } => {
                if *base_rev != self.live.draft.rev {
                    let reason = Rejection::DraftConflict {
                        current: self.live.draft.clone(),
                    };
                    return (ActResult::Rejected { reason }, vec![]);
                }
                let rev = DraftRev(base_rev.0 + 1);
                self.live.draft = Draft {
                    attachments: Vec::new(),
                    rev,
                    text: text.clone(),
                };
                let done = ActResult::Done {
                    created: None,
                    draft_rev: Some(rev),
                };
                (done, vec![Change::Live])
            }
            Action::Send { text, .. } => {
                let body = ItemBody::UserMessage {
                    attachments: Vec::new(),
                    text: text.clone(),
                    action: Some(id),
                    source: None,
                    steers: None,
                };
                let changes = self.add_item(ItemId::for_action(id), ItemStatus::Complete, body);
                let done = ActResult::Done {
                    created: None,
                    draft_rev: None,
                };
                (done, changes)
            }
            _ => {
                let reason = Rejection::Unsupported {};
                (ActResult::Rejected { reason }, vec![])
            }
        }
    }

    /// Queues `changes` on every connection.
    pub fn publish(&mut self, changes: &[Change], now: Instant) {
        let mut conns = std::mem::take(&mut self.conns);
        let mut stats = std::mem::take(&mut self.stats);
        for conn in conns.values_mut() {
            if !conn.dead && publish_on(&mut stats, self, conn, changes, now).is_err() {
                conn.dead = true;
            }
        }
        self.conns = conns;
        self.stats = stats;
    }

    // Mutations of the truth. Each returns the changes to publish.

    fn add_item(&mut self, id: ItemId, status: ItemStatus, body: ItemBody) -> Vec<Change> {
        let pos = TimelinePos(self.next_pos);
        // Positions aren't dense.
        self.next_pos += 1 + self.next_item % 2;
        self.next_item += 1;
        let row = TimelineRow {
            pos,
            rev: ItemRev {
                epoch: self.epoch,
                n: 1,
            },
            item: Item {
                id,
                scope: ScopeId::Main {},
                parent: None,
                turn: None,
                status,
                at_ms: 0,
                body,
            },
            text_total: None,
        };
        self.timeline.insert(pos, row);
        vec![Change::Row(pos), Change::Len]
    }

    /// Starts a streaming text or reasoning item.
    pub fn start_text(&mut self, reasoning: bool) -> Vec<Change> {
        let id = ItemId::message_block(RunSeq(1), &format!("m{}", self.next_item), 0);
        let body = if reasoning {
            ItemBody::Reasoning {
                text: String::new(),
            }
        } else {
            ItemBody::AssistantText {
                text: String::new(),
                resume_at: None,
            }
        };
        self.add_item(id, ItemStatus::Streaming, body)
    }

    /// Adds a finished item that is never appended to.
    pub fn add_notice(&mut self) -> Vec<Change> {
        let id = ItemId::tool(RunSeq(1), &format!("t{}", self.next_item));
        let body = ItemBody::ToolCall {
            tool: chasm_model::ToolKind::Other,
            name: "Probe".into(),
            input: serde_json::json!({ "n": self.next_item }),
            result: None,
            ended_ms: None,
            live_tail: None,
        };
        self.add_item(id, ItemStatus::Complete, body)
    }

    fn streaming(&self) -> Vec<TimelinePos> {
        self.timeline
            .values()
            .filter(|r| r.item.status == ItemStatus::Streaming)
            .map(|r| r.pos)
            .collect()
    }

    /// Appends `text` to the `pick`th streaming item, if any.
    pub fn append(&mut self, pick: usize, text: &str) -> Vec<Change> {
        let streaming = self.streaming();
        if streaming.is_empty() {
            return vec![];
        }
        let pos = streaming[pick % streaming.len()];
        let row = self.timeline.get_mut(&pos).unwrap();
        let (ItemBody::AssistantText { text: current, .. } | ItemBody::Reasoning { text: current }) =
            &mut row.item.body
        else {
            unreachable!("only text streams");
        };
        let base_len = current.len() as u32;
        current.push_str(text);
        row.rev.n += 1;
        vec![Change::Append {
            pos,
            rev: row.rev,
            base_len,
            text: text.to_owned(),
        }]
    }

    /// Completes the `pick`th streaming item, if any.
    pub fn complete(&mut self, pick: usize) -> Vec<Change> {
        let streaming = self.streaming();
        if streaming.is_empty() {
            return vec![];
        }
        let pos = streaming[pick % streaming.len()];
        let row = self.timeline.get_mut(&pos).unwrap();
        row.item.status = ItemStatus::Complete;
        row.rev.n += 1;
        vec![Change::Row(pos)]
    }

    /// Changes the `pick`th item, which may be on an unloaded page.
    pub fn patch(&mut self, pick: usize) -> Vec<Change> {
        let Some(&pos) = self.timeline.keys().nth(pick % self.timeline.len().max(1)) else {
            return vec![];
        };
        let row = self.timeline.get_mut(&pos).unwrap();
        row.item.at_ms += 1;
        row.rev.n += 1;
        vec![Change::Row(pos)]
    }

    pub fn remove(&mut self, pick: usize) -> Vec<Change> {
        let Some(&pos) = self.timeline.keys().nth(pick % self.timeline.len().max(1)) else {
            return vec![];
        };
        let row = self.timeline.remove(&pos).unwrap();
        vec![Change::Removed(pos, row.item.id), Change::Len]
    }

    pub fn set_session(&mut self, n: u8, status: u8) -> Vec<Change> {
        let id = session(n);
        let status = match status % 4 {
            0 => SessionStatus::Idle {},
            1 => SessionStatus::Working {},
            2 => SessionStatus::Blocked {},
            _ => SessionStatus::Failed {
                message: "exit 1".into(),
            },
        };
        let row = Row::Session(SessionSummary {
            parent: None,
            role: Default::default(),
            run_of: None,
            harness: chasm_protocol::Harness::Claude,
            approvals: Default::default(),
            model: None,
            mode: None,
            effort: None,
            defaults: None,
            run_approvals: None,
            id,
            cwd: format!("/tmp/s{n}"),
            project: None,
            worktree: None,
            profile: String::new(),
            title: Some(format!("session {n}")),
            status,
            clock: None,
            effective_attention: None,
            disposition: None,
            stop: None,
            usage_limit: None,
            unseen: n.is_multiple_of(2),
            completed: false,
            last_turn_failed: false,
            draft_preview: None,
            queued: u32::from(n),
            armed: None,
            unprompted: false,
            background: None,
            subagents: Vec::new(),
            open_request: None,
            open_request_ids: Vec::new(),
            created_ms: 0,
            changed_ms: None,
            last_activity_ms: i64::from(n),
        });
        let key = row.key();
        self.index.insert(key.clone(), row);
        vec![Change::Index(key)]
    }

    pub fn remove_session(&mut self, n: u8) -> Vec<Change> {
        let key = Key::Session { id: session(n) };
        self.index.remove(&key);
        vec![Change::Index(key)]
    }

    /// Creates terminal `n` or changes its lifecycle and metadata.
    pub fn set_terminal(&mut self, n: u8, state: u8) -> Vec<Change> {
        let id = terminal(n);
        let key = Key::Terminal { id };
        let (run, bell_seq) = match self.index.get(&key) {
            Some(Row::Terminal(t)) => (t.run, t.bell_seq),
            _ => (RunSeq(1), 0),
        };
        let (run, lifecycle, bell_seq) = match state % 4 {
            0 => (RunSeq(run.0 + 1), TerminalLifecycle::Starting {}, 0),
            1 => (run, TerminalLifecycle::Running {}, bell_seq + 1),
            2 => (
                run,
                TerminalLifecycle::Exited {
                    status: Some(i32::from(n)),
                    signal: None,
                },
                bell_seq,
            ),
            _ => (
                run,
                TerminalLifecycle::Failed {
                    message: "spawn failed".into(),
                },
                bell_seq,
            ),
        };
        let row = Row::Terminal(TerminalRow {
            id,
            worktree: WorktreeRef {
                project: ProjectId("p".into()),
                path: format!("/tmp/w{}", n % 2),
            },
            kind: if n == 0 {
                TerminalKind::Popup
            } else {
                TerminalKind::Shell
            },
            profile: None,
            run,
            lifecycle,
            title: Some(format!("terminal {n}")),
            cwd: Some(format!("/tmp/w{}/{state}", n % 2)),
            foreground: (state % 2 == 1).then(|| "zsh".into()),
            created_ms: 0,
            last_activity_ms: i64::from(state),
            bell_seq,
            last_command: (state % 4 == 2).then_some(CommandEnd {
                seq: u64::from(state),
                status: Some(0),
            }),
            command: None,
        });
        self.index.insert(key.clone(), row);
        vec![Change::Index(key)]
    }

    /// The next revision of the `Workspace` row with key `key`.
    fn next_rev(&mut self, key: &Key) -> LayoutRev {
        let rev = self.layout_revs.entry(key.clone()).or_default();
        *rev += 1;
        LayoutRev(*rev)
    }

    /// Gives worktree `n` a layout of `shape`'s windows and splits, or,
    /// for shape 0, removes its layout.
    pub fn set_layout(&mut self, n: u8, shape: u8) -> Vec<Change> {
        let worktree = worktree(n);
        let key = Key::WorktreeLayout {
            worktree: worktree.clone(),
        };
        if shape.is_multiple_of(4) {
            self.workspace.layouts.remove(&worktree);
            return vec![Change::Workspace(key)];
        }
        let mut layout = WorktreeLayout::new(worktree.clone(), self.next_rev(&key));
        // IDs and bindings unique across worktrees.
        let id = |i: u8| ulid::Ulid(0x1000 * u128::from(n + 1) + u128::from(i));
        let bindings = |i: u8| Binding::Terminal {
            terminal: terminal(100 + 10 * n + i),
        };
        for w in 0..shape % 4 {
            layout
                .open_window(
                    WindowId(id(w)),
                    PaneId(id(10 + w)),
                    bindings(w),
                    (shape > 4).then(|| format!("tab {w}")),
                    w == 1,
                )
                .unwrap();
        }
        if !shape.is_multiple_of(2) {
            layout
                .split(
                    WindowId(id(0)),
                    PaneId(id(10)),
                    PaneId(id(20)),
                    DividerId(id(30)),
                    bindings(9),
                    Axis::LeftRight,
                    Side::After,
                )
                .unwrap();
            layout
                .set_ratio(
                    WindowId(id(0)),
                    DividerId(id(30)),
                    Ratio::clamped(i32::from(shape) * 37),
                )
                .unwrap();
        }
        self.workspace.layouts.insert(worktree, layout);
        vec![Change::Workspace(key)]
    }

    /// Selects worktree `n`, or with `None` removes the selection.
    pub fn select(&mut self, n: Option<u8>) -> Vec<Change> {
        let key = Key::WorkspaceSelection {};
        self.workspace.selection = n.map(|n| WorkspaceSelection {
            rev: self.next_rev(&key),
            worktree: Some(worktree(n)),
        });
        vec![Change::Workspace(key)]
    }

    /// Stores another UI state, which goes out as a further snapshot.
    pub fn set_ui_state(&mut self, text: String) -> Vec<Change> {
        self.workspace.ui_state = Some(text);
        vec![Change::UiState]
    }

    pub fn remove_terminal(&mut self, n: u8) -> Vec<Change> {
        let key = Key::Terminal { id: terminal(n) };
        self.index.remove(&key);
        vec![Change::Index(key)]
    }

    /// Records a write in the live outbox.
    pub fn outbox(&mut self, n: u64) -> Vec<Change> {
        self.live.outbox.push(OutboxRow {
            attachments: Vec::new(),
            intent_id: format!("dispatch:{n}"),
            kind: "prompt".into(),
            status: OutboxStatus::Written,
            created_ms: n as i64,
            text: None,
            action: None,
        });
        if self.live.outbox.len() > 3 {
            self.live.outbox.remove(0);
        }
        vec![Change::Live]
    }

    /// Rebuilds the projections, as chasmd does when it restarts with a new
    /// projection version: every row gets a revision in a new epoch. A
    /// connection welcomed in the old epoch can't take the new one's
    /// snapshots, so each is dropped. With
    /// `recover`, chasmd stays recovering until [`Self::finish_recovery`].
    pub fn bump_epoch(&mut self, recover: bool) {
        self.epoch += 1;
        for row in self.timeline.values_mut() {
            row.rev = ItemRev {
                epoch: self.epoch,
                n: 1,
            };
        }
        for ix in self.conns.keys().copied().collect::<Vec<_>>() {
            self.conns.get_mut(&ix).unwrap().dead = true;
        }
        self.recovering = recover;
    }

    /// Reports recovery progress to subscriptions still building.
    pub fn recovery_progress(&mut self) {
        for conn in self.conns.values_mut() {
            for sub in conn.subs.values().filter(|s| s.building) {
                let body = TopicSnapshot::Building {};
                if conn.queue.push_snapshot(sub.id, body).is_err() {
                    conn.dead = true;
                }
            }
        }
    }

    /// Ends recovery: building subscriptions get their full snapshots, and
    /// every connection `DaemonReady`.
    pub fn finish_recovery(&mut self) {
        if !std::mem::take(&mut self.recovering) {
            return;
        }
        let mut conns = std::mem::take(&mut self.conns);
        for conn in conns.values_mut() {
            if conn.dead {
                continue;
            }
            let mut result = Ok(());
            for sub in conn.subs.values_mut().filter(|s| s.building) {
                let (body, low) = snapshot(self, &sub.topic);
                sub.low = low;
                sub.building = false;
                result = result.and(conn.queue.push_snapshot(sub.id, body));
            }
            if result
                .and(conn.queue.push_global(ServerMsg::DaemonReady {}))
                .is_err()
            {
                conn.dead = true;
            }
        }
        self.conns = conns;
    }

    /// Resets every subscription of connection `ix`.
    pub fn reset_all(&mut self, ix: usize, reason: ResetReason) {
        let Some(mut conn) = self.conns.remove(&ix) else {
            return;
        };
        let ids: Vec<_> = conn
            .subs
            .values()
            .map(|s| (s.id, s.topic.clone()))
            .collect();
        for (id, topic) in ids {
            let (body, state) = self.current(id, topic);
            conn.subs.insert(id.0, state);
            if conn.queue.reset(id, reason.clone(), body).is_err() {
                conn.dead = true;
            }
        }
        self.conns.insert(ix, conn);
    }

    /// Stats, with the merges of connections still open.
    pub fn final_stats(&self) -> Stats {
        let mut stats = self.stats.clone();
        for conn in self.conns.values() {
            *stats.entry("merged ops").or_default() += conn.queue.merged();
        }
        stats
    }
}

/// A change to the truth, published as ops.
#[derive(Clone, Debug)]
pub enum Change {
    Index(Key),
    Live,
    /// The timeline row at this position was added or changed.
    Row(TimelinePos),
    Removed(TimelinePos, ItemId),
    Append {
        pos: TimelinePos,
        /// The item's revision after the append.
        rev: ItemRev,
        base_len: u32,
        text: String,
    },
    Len,
    /// The `Workspace` row with this key was set or removed.
    Workspace(Key),
    /// The stored UI state changed: a further `Workspace` snapshot.
    UiState,
}

fn low_of(older: Option<PageCursor>) -> TimelinePos {
    low(older)
}

fn snapshot(p: &Publisher, topic: &Topic) -> (TopicSnapshot, TimelinePos) {
    match topic {
        Topic::Index {} => (
            TopicSnapshot::Index {
                rows: p.index.values().cloned().collect(),
            },
            TimelinePos(0),
        ),
        Topic::Live { .. } => (
            TopicSnapshot::Live {
                live: Box::new(p.live.clone()),
            },
            TimelinePos(0),
        ),
        Topic::Timeline { tail, .. } => {
            let skip = p.timeline.len().saturating_sub(*tail as usize);
            let rows: Vec<_> = p.timeline.values().skip(skip).cloned().collect();
            let older = (skip > 0).then(|| p.cursor(rows[0].pos));
            let body = TopicSnapshot::Timeline {
                rows,
                len: p.len(),
                older,
            };
            (body, low(older))
        }
        Topic::Workspace {} => {
            let ws = &p.workspace;
            let mut rows: Vec<Row> = ws
                .layouts
                .values()
                .cloned()
                .map(Row::WorktreeLayout)
                .collect();
            rows.extend(ws.selection.clone().map(Row::WorkspaceSelection));
            let body = TopicSnapshot::Workspace {
                sidebar_projects: Vec::new(),
                ui_state: ws.ui_state.clone(),
                display: None,
                config: None,
                profile: None,
                rows,
            };
            (body, TimelinePos(0))
        }
        Topic::Jobs {} => unreachable!("the oracle publishes no jobs"),
        Topic::StatusBar {} => unreachable!("the oracle publishes no status bar items"),
        Topic::Devices {} => unreachable!("the oracle publishes no devices"),
        Topic::PullReview { .. } => unreachable!("the oracle publishes no reviews"),
    }
}

/// The ops `changes` mean for a subscription to `topic` showing rows from
/// `low` on.
fn ops_for(p: &Publisher, topic: &Topic, low: TimelinePos, changes: &[Change]) -> Vec<Op> {
    let mut ops = Vec::new();
    for change in changes {
        match (topic, change) {
            (Topic::Index {}, Change::Index(key)) => ops.push(match p.index.get(key) {
                Some(row) => Op::Upsert(Box::new(row.clone())),
                None => Op::Remove(key.clone()),
            }),
            (Topic::Live { .. }, Change::Live) => {
                ops.push(Op::Upsert(Box::new(Row::Live(Box::new(p.live.clone())))));
            }
            (Topic::Timeline { .. }, Change::Row(pos)) if *pos >= low => {
                if let Some(row) = p.timeline.get(pos) {
                    ops.push(Op::Upsert(Box::new(Row::Item(row.clone()))));
                }
            }
            (Topic::Timeline { .. }, Change::Removed(pos, id)) if *pos >= low => {
                ops.push(Op::Remove(Key::Item { id: id.clone() }));
            }
            (
                Topic::Timeline { .. },
                Change::Append {
                    pos,
                    rev,
                    base_len,
                    text,
                },
            ) if *pos >= low => {
                ops.push(Op::Append {
                    id: p.timeline[pos].item.id.clone(),
                    rev: *rev,
                    base_len: *base_len,
                    text: text.clone(),
                });
            }
            (Topic::Timeline { .. }, Change::Len) => ops.push(Op::Len { len: p.len() }),
            (Topic::Workspace {}, Change::Workspace(key)) => {
                let row = match key {
                    Key::WorktreeLayout { worktree } => p
                        .workspace
                        .layouts
                        .get(worktree)
                        .cloned()
                        .map(Row::WorktreeLayout),
                    _ => p.workspace.selection.clone().map(Row::WorkspaceSelection),
                };
                ops.push(match row {
                    Some(row) => Op::Upsert(Box::new(row)),
                    None => Op::Remove(key.clone()),
                });
            }
            _ => {}
        }
    }
    ops
}

fn publish_on(
    stats: &mut Stats,
    p: &Publisher,
    conn: &mut Conn,
    changes: &[Change],
    now: Instant,
) -> Result<(), Overflow> {
    for sub in conn.subs.values_mut() {
        if sub.building {
            continue;
        }
        if sub.topic == (Topic::Workspace {})
            && changes.iter().any(|c| matches!(c, Change::UiState))
        {
            conn.queue
                .push_snapshot(sub.id, snapshot(p, &sub.topic).0)?;
            *stats.entry("ui state snapshot").or_default() += 1;
            continue;
        }
        let ops = ops_for(p, &sub.topic, sub.low, changes);
        let mut fresh = None;
        let pushed = conn.queue.push_ops(sub.id, ops, now, || {
            let (body, low) = snapshot(p, &sub.topic);
            fresh = Some(low);
            body
        })?;
        if pushed == Pushed::Reset {
            sub.low = fresh.expect("a reset takes a snapshot");
            *stats.entry("overflow reset").or_default() += 1;
        }
    }
    Ok(())
}
