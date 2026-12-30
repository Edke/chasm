//! The outbound queue of one client connection: what chasmd's publisher
//! enqueues and its writer drains.
//!
//! The queue is pure: no threads, no clock (callers pass `now`), no socket.
//! It holds slots in send order. A slot is either a barrier, which is sent
//! as is, or a dirty slot holding one subscription's pending [`Op`]s, which
//! becomes one [`ServerMsg::Delta`].
//!
//! # Conflation
//!
//! New ops for a subscription merge into its *open* dirty slot: its newest
//! dirty slot, as long as no barrier of that subscription and no
//! connection-wide barrier (`Ack`, `AttentionRaised`, `FetchResult`, ...)
//! was queued after it. So order holds within a subscription, and every
//! connection-wide barrier follows all ops queued before it, which is what
//! makes an `Ack` arrive after the state it caused, on every subscription
//! that existed when the ops were queued. (A subscription started later
//! gets a snapshot behind the `Ack`.) Ops of different subscriptions may
//! overtake each other, except those of the `Index` and the `Workspace`: a
//! client joins the two, a shell's row with the layout showing it, so a
//! slot of one also closes when something of the other is queued after it.
//! A reset or a further snapshot still takes the place of its
//! subscription's first pending slot, whatever the other queued since.
//!
//! Within a slot, ops are keyed by the row they touch:
//!
//! - an `Upsert` or `Remove` replaces earlier ops on its key;
//! - an `Append` continuing the text an earlier `Upsert` of the streaming
//!   item, or an earlier `Append`, ends with (same epoch, by `base_len`)
//!   folds into it;
//! - a `Len` replaces the earlier `Len`;
//! - anything else is kept as sent, so the client still sees a publisher's
//!   inconsistent op and resubscribes.
//!
//! The client therefore sees the same final state as from the unmerged ops
//! as long as ops on different keys commute and removing an absent row is a
//! no-op, which the protocol guarantees.
//!
//! # Sequence numbers
//!
//! `seq` is assigned when a message leaves the queue, so merged and dropped
//! ops never leave a gap.
//!
//! # Bounds
//!
//! A subscription's pending dirty bytes above [`Limits::sub_bytes`] drop all
//! its slots; a `Reset { SlowConsumer }` and a fresh snapshot, taken from the
//! publisher's state at that moment, take the place of the earliest dropped
//! slot, so barriers queued since still follow the state they describe, and
//! [`OutQueue::push_ops`] returns [`Pushed::Reset`] so the publisher knows
//! the client's window is the snapshot's again. Overflowing again before
//! that snapshot is sent, or the connection's pending bytes exceeding
//! [`Limits::conn_bytes`], fails with [`Overflow`]: the connection must be
//! closed. Byte counts approximate the encoded JSON.
//! Snapshots and pages count only towards the connection's bound, so a
//! large snapshot can't reset its subscription forever.
//!
//! # Flushing
//!
//! [`OutQueue::pop`] holds back dirty slots that only append text until
//! [`Limits::append_delay`] after their first op, so streaming text goes out
//! in batches. Any barrier or structural op releases everything queued
//! before it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chasm_model::{Item, ItemBody, ItemId, ItemStatus};

use crate::msg::{ResetReason, ServerMsg};
use crate::topic::{Key, Op, PageCursor, Row, SubId, TimelineRow, TopicSnapshot};
use crate::wire;

/// Pending bytes after which a subscription is reset.
const SUB_BYTES: usize = 4 << 20;
/// Pending bytes after which the connection is closed.
const CONN_BYTES: usize = 32 << 20;
/// How long streaming text may wait to be batched.
pub const APPEND_DELAY: Duration = Duration::from_millis(16);

/// Rough size of a message's envelope around its ops or body.
const ENVELOPE: usize = 64;

/// Avoid rebuilding the key index for small deltas.
const MIN_COMPACT_OPS: usize = 64;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub sub_bytes: usize,
    pub conn_bytes: usize,
    pub append_delay: Duration,
    /// Merge ops into open slots. Off, every push is its own `Delta`: the
    /// reference behaviour conflation must match.
    pub conflate: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            sub_bytes: SUB_BYTES,
            conn_bytes: CONN_BYTES,
            append_delay: APPEND_DELAY,
            conflate: true,
        }
    }
}

/// The connection's queue overflowed, or a reset couldn't drain: close the
/// connection. The queue stays failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Overflow;

/// What [`OutQueue::push_ops`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    /// The subscription overflowed: its pending messages were replaced by
    /// a `Reset` and the snapshot the callback returned.
    Reset,
}

/// A pre-encoded [`TopicSnapshot`] ready to queue on one or more connections
/// without re-serializing JSON.
#[derive(Clone, Debug)]
pub struct EncodedSnapshot {
    joined: Option<Joined>,
    json: Arc<[u8]>,
}

impl EncodedSnapshot {
    pub fn encode(snapshot: &TopicSnapshot) -> Self {
        Self {
            joined: Joined::of(snapshot),
            json: wire::encode_snapshot_body(snapshot).expect("protocol snapshot serializes"),
        }
    }

    pub fn len(&self) -> usize {
        self.json.len()
    }

    pub fn is_empty(&self) -> bool {
        self.json.is_empty()
    }
}

/// Pre-encoded [`ServerMsg::PageAdded`] fields (`rows` and optional `older`).
#[derive(Clone, Debug)]
pub struct EncodedPage {
    json: Arc<[u8]>,
}

impl EncodedPage {
    pub fn encode(rows: &[TimelineRow], older: &Option<PageCursor>) -> Self {
        Self {
            json: wire::encode_page_fields(rows, older).expect("protocol page serializes"),
        }
    }
}

/// A pre-encoded global [`ServerMsg`] frame (header + JSON payload).
#[derive(Clone, Debug)]
pub struct EncodedGlobal {
    frame: Arc<[u8]>,
}

impl EncodedGlobal {
    /// Encodes a non-subscription [`ServerMsg`] once into a complete frame.
    ///
    /// # Panics
    ///
    /// On `Snapshot`, `Delta`, `PageAdded` and `Reset`, which go through the
    /// subscription methods.
    pub fn encode(msg: &ServerMsg) -> Self {
        assert!(
            !matches!(
                msg,
                ServerMsg::Snapshot { .. }
                    | ServerMsg::Delta { .. }
                    | ServerMsg::PageAdded { .. }
                    | ServerMsg::Reset { .. }
            ),
            "subscription messages need their subscription's methods"
        );
        Self {
            frame: wire::encode_frame(msg).expect("protocol message serializes"),
        }
    }
}

/// A popped outbound message ready to write without double JSON serialization.
#[derive(Debug)]
pub enum OutFrame {
    /// Complete pre-encoded frame (header + JSON payload).
    Framed(Arc<[u8]>),
    /// Pre-encoded `Snapshot` body awaiting its envelope + `seq`.
    Snapshot {
        sub: SubId,
        seq: u64,
        body: Arc<[u8]>,
    },
    /// Pre-encoded `PageAdded` fields awaiting its envelope + `seq`.
    PageAdded {
        sub: SubId,
        seq: u64,
        fields: Arc<[u8]>,
    },
    /// Unencoded message (`Delta` or `Reset`) to encode directly into the writer buffer.
    Msg(ServerMsg),
}

impl OutFrame {
    /// Decodes this frame into a [`ServerMsg`], matching what a client reads
    /// off the wire.
    pub fn into_msg(self) -> ServerMsg {
        match self {
            Self::Msg(msg) => msg,
            Self::Framed(frame) => wire::decode(&frame[chasm_shim_protocol::framing::HEADER_LEN..])
                .expect("encoded global frame decodes"),
            Self::Snapshot { sub, seq, body } => {
                let mut frame = Vec::new();
                wire::seal_snapshot_frame(&mut frame, sub, seq, &body)
                    .expect("snapshot frame seals");
                wire::decode(&frame[chasm_shim_protocol::framing::HEADER_LEN..])
                    .expect("encoded snapshot frame decodes")
            }
            Self::PageAdded { sub, seq, fields } => {
                let mut frame = Vec::new();
                wire::seal_page_frame(&mut frame, sub, seq, &fields).expect("page frame seals");
                wire::decode(&frame[chasm_shim_protocol::framing::HEADER_LEN..])
                    .expect("encoded page frame decodes")
            }
        }
    }
}

/// What [`OutQueue::pop_wire`] found.
#[derive(Debug)]
pub enum PopWire {
    Frame(OutFrame),
    /// Only streaming text is pending; pop again at this time.
    WaitUntil(Instant),
    Idle,
}

/// What [`OutQueue::pop`] found.
#[derive(Debug, PartialEq)]
pub enum Pop {
    Msg(ServerMsg),
    /// Only streaming text is pending; pop again at this time.
    WaitUntil(Instant),
    Idle,
}

#[derive(Debug)]
pub struct OutQueue {
    limits: Limits,
    slots: VecDeque<Slot>,
    subs: HashMap<SubId, SubState>,
    bytes: usize,
    failed: bool,
    merged: u64,
}

#[derive(Debug, Default)]
struct SubState {
    next_seq: u64,
    joined: Option<Joined>,
    dirty_bytes: usize,
    /// A reset's snapshot is queued and not yet sent.
    resetting: bool,
}

/// The topics a client joins, whose ops keep their order across the two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Joined {
    Index,
    Workspace,
}

impl Joined {
    fn of(snapshot: &TopicSnapshot) -> Option<Self> {
        match snapshot {
            TopicSnapshot::Index { .. } => Some(Self::Index),
            TopicSnapshot::Workspace { .. } => Some(Self::Workspace),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum Slot {
    Dirty(Dirty),
    Sub {
        sub: SubId,
        msg: SubMsg,
        bytes: usize,
    },
    Global {
        frame: Arc<[u8]>,
        bytes: usize,
    },
}

impl Slot {
    fn sub(&self) -> Option<SubId> {
        match self {
            Slot::Dirty(d) => Some(d.sub),
            Slot::Sub { sub, .. } => Some(*sub),
            Slot::Global { .. } => None,
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Slot::Dirty(d) => d.bytes,
            Slot::Sub { bytes, .. } | Slot::Global { bytes, .. } => *bytes,
        }
    }
}

#[derive(Debug)]
struct Dirty {
    sub: SubId,
    /// `None` where a later op replaced the entry.
    ops: Vec<Option<Entry>>,
    holes: usize,
    /// Where the live entries of each key are; `None` is `Len`'s key.
    by_key: HashMap<Option<Key>, Vec<usize>>,
    bytes: usize,
    born: Instant,
    /// Holds an op other than `Append`, so it goes out at once.
    structural: bool,
}

#[derive(Debug)]
struct Entry {
    op: Op,
    bytes: usize,
}

#[derive(Debug)]
enum SubMsg {
    Snapshot(Arc<[u8]>),
    Page(Arc<[u8]>),
    Reset(ResetReason),
}

impl OutQueue {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            slots: VecDeque::new(),
            subs: HashMap::new(),
            bytes: 0,
            failed: false,
            merged: 0,
        }
    }

    /// Ops merged into earlier ones so far.
    pub fn merged(&self) -> u64 {
        self.merged
    }

    /// Bytes pending for the whole connection.
    #[cfg(test)]
    pub fn pending_bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Registers `sub` and queues its first snapshot. The publisher calls
    /// this in the same step that registers the subscriber, so no op of the
    /// topic falls between the snapshot and the ops that follow it.
    pub fn subscribe(&mut self, sub: SubId, snapshot: TopicSnapshot) -> Result<(), Overflow> {
        self.subscribe_encoded(sub, EncodedSnapshot::encode(&snapshot))
    }

    /// Like [`Self::subscribe`], taking a pre-encoded snapshot.
    pub fn subscribe_encoded(
        &mut self,
        sub: SubId,
        snapshot: EncodedSnapshot,
    ) -> Result<(), Overflow> {
        self.check()?;
        self.remove_slots(sub);
        self.subs.insert(
            sub,
            SubState {
                joined: snapshot.joined,
                ..SubState::default()
            },
        );
        let bytes = snapshot.json.len();
        self.push_back(Slot::Sub {
            sub,
            bytes,
            msg: SubMsg::Snapshot(snapshot.json),
        })
    }

    /// Forgets `sub` and drops its pending slots.
    pub fn unsubscribe(&mut self, sub: SubId) {
        self.remove_slots(sub);
        self.subs.remove(&sub);
    }

    /// Queues ops for `sub`; ops for a subscription the queue doesn't know
    /// are dropped. `snapshot` is called only if `sub` overflows, and must
    /// return the topic's state with `ops` applied.
    ///
    /// A subscription gets ops only after a snapshot that isn't `Building`:
    /// the client can't apply them to a state it doesn't have.
    pub fn push_ops(
        &mut self,
        sub: SubId,
        ops: Vec<Op>,
        now: Instant,
        snapshot: impl FnOnce() -> TopicSnapshot,
    ) -> Result<Pushed, Overflow> {
        self.check()?;
        if ops.is_empty() || !self.subs.contains_key(&sub) {
            return Ok(Pushed::Queued);
        }
        let open = if self.limits.conflate {
            self.open_slot(sub)
        } else {
            None
        };
        let ix = match open {
            Some(ix) => ix,
            None => {
                self.slots.push_back(Slot::Dirty(Dirty {
                    sub,
                    ops: Vec::new(),
                    holes: 0,
                    by_key: HashMap::new(),
                    bytes: ENVELOPE,
                    born: now,
                    structural: false,
                }));
                self.bytes += ENVELOPE;
                self.sub_mut(sub).dirty_bytes += ENVELOPE;
                self.slots.len() - 1
            }
        };
        let Slot::Dirty(dirty) = &mut self.slots[ix] else {
            unreachable!("open slots are dirty");
        };
        let before = dirty.bytes;
        for op in ops {
            dirty.structural |= !matches!(op, Op::Append { .. });
            if self.limits.conflate {
                self.merged += u64::from(merge(dirty, op));
            } else {
                let bytes = op_len(&op);
                dirty.bytes += bytes;
                dirty.ops.push(Some(Entry { op, bytes }));
            }
        }
        let after = dirty.bytes;
        self.bytes = self.bytes + after - before;
        let sub_bytes = self.limits.sub_bytes;
        let state = self.sub_mut(sub);
        state.dirty_bytes = state.dirty_bytes + after - before;
        let mut pushed = Pushed::Queued;
        if state.dirty_bytes > sub_bytes {
            if state.resetting {
                return self.fail().map(|()| pushed);
            }
            self.replace(
                sub,
                Some(ResetReason::SlowConsumer {}),
                EncodedSnapshot::encode(&snapshot()),
            );
            pushed = Pushed::Reset;
        }
        self.check_bytes().map(|()| pushed)
    }

    /// Queues a page of older rows for `sub`.
    pub fn push_page(
        &mut self,
        sub: SubId,
        rows: Vec<TimelineRow>,
        older: Option<PageCursor>,
    ) -> Result<(), Overflow> {
        self.push_page_encoded(sub, EncodedPage::encode(&rows, &older))
    }

    /// Like [`Self::push_page`], taking pre-encoded page fields.
    pub fn push_page_encoded(&mut self, sub: SubId, page: EncodedPage) -> Result<(), Overflow> {
        self.check()?;
        if !self.subs.contains_key(&sub) {
            return Ok(());
        }
        let bytes = page.json.len() + ENVELOPE;
        self.push_back(Slot::Sub {
            sub,
            msg: SubMsg::Page(page.json),
            bytes,
        })
    }

    /// Discards `sub`'s pending messages and queues a `Reset` and `snapshot`
    /// in their place.
    pub fn reset(
        &mut self,
        sub: SubId,
        reason: ResetReason,
        snapshot: TopicSnapshot,
    ) -> Result<(), Overflow> {
        self.reset_encoded(sub, reason, EncodedSnapshot::encode(&snapshot))
    }

    /// Like [`Self::reset`], taking a pre-encoded snapshot.
    pub fn reset_encoded(
        &mut self,
        sub: SubId,
        reason: ResetReason,
        snapshot: EncodedSnapshot,
    ) -> Result<(), Overflow> {
        self.check()?;
        if !self.subs.contains_key(&sub) {
            return Ok(());
        }
        self.replace(sub, Some(reason), snapshot);
        self.check_bytes()
    }

    /// Queues a further snapshot of `sub` without a reset, such as the
    /// finished state after a `Building` one. It replaces `sub`'s pending
    /// messages, which it includes; a pending `Reset` stays.
    pub fn push_snapshot(&mut self, sub: SubId, snapshot: TopicSnapshot) -> Result<(), Overflow> {
        self.push_snapshot_encoded(sub, EncodedSnapshot::encode(&snapshot))
    }

    /// Like [`Self::push_snapshot`], taking a pre-encoded snapshot.
    pub fn push_snapshot_encoded(
        &mut self,
        sub: SubId,
        snapshot: EncodedSnapshot,
    ) -> Result<(), Overflow> {
        self.check()?;
        if !self.subs.contains_key(&sub) {
            return Ok(());
        }
        self.replace(sub, None, snapshot);
        self.check_bytes()
    }

    /// Queues a message outside any subscription, such as an `Ack`. It
    /// follows every op queued before it.
    ///
    /// # Panics
    ///
    /// On `Snapshot`, `Delta`, `PageAdded` and `Reset`, which go through the
    /// subscription methods.
    pub fn push_global(&mut self, msg: ServerMsg) -> Result<(), Overflow> {
        self.push_global_encoded(EncodedGlobal::encode(&msg))
    }

    /// Like [`Self::push_global`], taking a pre-encoded frame.
    pub fn push_global_encoded(&mut self, msg: EncodedGlobal) -> Result<(), Overflow> {
        self.check()?;
        let bytes = msg.frame.len();
        self.push_back(Slot::Global {
            frame: msg.frame,
            bytes,
        })
    }

    /// Takes the next message to send, numbering it, as a pre-encoded
    /// [`OutFrame`] where possible.
    pub fn pop_wire(&mut self, now: Instant) -> PopWire {
        let mut wait: Option<Instant> = None;
        for slot in &self.slots {
            match slot {
                Slot::Dirty(d) if !d.structural => {
                    let due = d.born + self.limits.append_delay;
                    if due <= now {
                        wait = None;
                        break;
                    }
                    wait = Some(wait.map_or(due, |w| w.min(due)));
                }
                _ => {
                    wait = None;
                    break;
                }
            }
        }
        if let Some(at) = wait {
            return PopWire::WaitUntil(at);
        }
        let Some(slot) = self.slots.pop_front() else {
            return PopWire::Idle;
        };
        self.bytes -= slot.bytes();
        let out = match slot {
            Slot::Dirty(d) => {
                let state = self.sub_mut(d.sub);
                state.dirty_bytes -= d.bytes;
                OutFrame::Msg(ServerMsg::Delta {
                    sub: d.sub,
                    seq: next_seq(state),
                    ops: d.ops.into_iter().flatten().map(|e| e.op).collect(),
                })
            }
            Slot::Sub { sub, msg, .. } => {
                let state = self.sub_mut(sub);
                match msg {
                    SubMsg::Snapshot(body) => {
                        state.resetting = false;
                        OutFrame::Snapshot {
                            sub,
                            seq: next_seq(state),
                            body,
                        }
                    }
                    SubMsg::Page(fields) => OutFrame::PageAdded {
                        sub,
                        seq: next_seq(state),
                        fields,
                    },
                    SubMsg::Reset(reason) => OutFrame::Msg(ServerMsg::Reset { sub, reason }),
                }
            }
            Slot::Global { frame, .. } => OutFrame::Framed(frame),
        };
        PopWire::Frame(out)
    }

    /// Takes the next message to send, numbering it.
    pub fn pop(&mut self, now: Instant) -> Pop {
        match self.pop_wire(now) {
            PopWire::Frame(frame) => Pop::Msg(frame.into_msg()),
            PopWire::WaitUntil(at) => Pop::WaitUntil(at),
            PopWire::Idle => Pop::Idle,
        }
    }

    fn check(&self) -> Result<(), Overflow> {
        if self.failed { Err(Overflow) } else { Ok(()) }
    }

    fn fail(&mut self) -> Result<(), Overflow> {
        self.failed = true;
        self.slots.clear();
        self.bytes = 0;
        Err(Overflow)
    }

    fn check_bytes(&mut self) -> Result<(), Overflow> {
        if self.bytes > self.limits.conn_bytes {
            return self.fail();
        }
        Ok(())
    }

    fn push_back(&mut self, slot: Slot) -> Result<(), Overflow> {
        self.bytes += slot.bytes();
        self.slots.push_back(slot);
        self.check_bytes()
    }

    fn sub_mut(&mut self, sub: SubId) -> &mut SubState {
        self.subs.entry(sub).or_default()
    }

    /// The index of `sub`'s open dirty slot, if it has one.
    fn open_slot(&self, sub: SubId) -> Option<usize> {
        let joined = |sub: &SubId| self.subs.get(sub).and_then(|s| s.joined);
        let own = joined(&sub);
        // Whether `other` is of the topic a client joins with `sub`'s.
        let ordered =
            |other: &SubId| own.is_some() && joined(other).is_some_and(|o| Some(o) != own);
        for (ix, slot) in self.slots.iter().enumerate().rev() {
            match slot {
                Slot::Dirty(d) if d.sub == sub => return Some(ix),
                Slot::Sub { sub: s, .. } if *s == sub => return None,
                Slot::Dirty(Dirty { sub: s, .. }) | Slot::Sub { sub: s, .. } if ordered(s) => {
                    return None;
                }
                Slot::Dirty(_) | Slot::Sub { .. } => {}
                Slot::Global { .. } => return None,
            }
        }
        None
    }

    /// Removes `sub`'s slots, returning where the first one was.
    fn remove_slots(&mut self, sub: SubId) -> Option<usize> {
        let mut first = None;
        let mut ix = 0;
        let mut removed = 0;
        self.slots.retain(|slot| {
            let keep = slot.sub() != Some(sub);
            if !keep {
                first.get_or_insert(ix);
                removed += slot.bytes();
            }
            ix += 1;
            keep
        });
        self.bytes -= removed;
        if let Some(state) = self.subs.get_mut(&sub) {
            state.dirty_bytes = 0;
        }
        first
    }

    /// Replaces `sub`'s pending slots with a `Reset`, if `reason` is given
    /// or one was pending, and `snapshot`, where the first of them was.
    fn replace(&mut self, sub: SubId, reason: Option<ResetReason>, snapshot: EncodedSnapshot) {
        // A pending reset must still reach the client.
        let mut pending = None;
        for slot in &self.slots {
            if let Slot::Sub {
                sub: s,
                msg: SubMsg::Reset(r),
                ..
            } = slot
                && *s == sub
            {
                pending = Some(r.clone());
            }
        }
        let reason = reason.or(pending);
        let mut at = self.remove_slots(sub).unwrap_or(self.slots.len());
        let reset = reason.is_some();
        if let Some(reason) = reason {
            let bytes = ENVELOPE;
            self.slots.insert(
                at,
                Slot::Sub {
                    sub,
                    msg: SubMsg::Reset(reason),
                    bytes,
                },
            );
            self.bytes += bytes;
            at += 1;
        }
        let bytes = snapshot.json.len();
        self.slots.insert(
            at,
            Slot::Sub {
                sub,
                msg: SubMsg::Snapshot(snapshot.json),
                bytes,
            },
        );
        self.bytes += bytes;
        if reset {
            self.sub_mut(sub).resetting = true;
        }
    }
}

fn next_seq(state: &mut SubState) -> u64 {
    let seq = state.next_seq;
    state.next_seq += 1;
    seq
}

/// The row an op touches; `None` for `Len`.
fn op_key(op: &Op) -> Option<Key> {
    match op {
        Op::Upsert(row) => Some(row.key()),
        Op::Remove(key) => Some(key.clone()),
        Op::Append { id, .. } => Some(Key::Item { id: id.clone() }),
        Op::Len { .. } => None,
    }
}

/// Adds `op` to the slot; returns whether it merged with an earlier op.
fn merge(dirty: &mut Dirty, op: Op) -> bool {
    let key = op_key(&op);
    let live = dirty.by_key.entry(key).or_default();
    let mut merged = false;
    match &op {
        Op::Upsert(_) | Op::Remove(_) | Op::Len { .. } => {
            for ix in live.drain(..) {
                if let Some(entry) = dirty.ops[ix].take() {
                    dirty.bytes -= entry.bytes;
                    dirty.holes += 1;
                    merged = true;
                }
            }
        }
        Op::Append {
            id,
            rev,
            base_len,
            text,
        } => {
            if let Some(&ix) = live.last()
                && let Some(entry) = &mut dirty.ops[ix]
                && fold_append(&mut entry.op, id, *rev, *base_len, text)
            {
                // The text joins a string already in the encoding.
                let added = text.len();
                entry.bytes += added;
                dirty.bytes += added;
                return true;
            }
        }
    }
    live.push(dirty.ops.len());
    let bytes = op_len(&op);
    dirty.bytes += bytes;
    dirty.ops.push(Some(Entry { op, bytes }));
    if dirty.ops.len() >= MIN_COMPACT_OPS && dirty.holes * 2 >= dirty.ops.len() {
        compact(dirty);
    }
    merged
}

/// Keep survivors in send order and index every entry, including
/// incompatible appends on the same key.
fn compact(dirty: &mut Dirty) {
    dirty.ops.retain(Option::is_some);
    dirty.holes = 0;
    // One replacement can discard many appends. Leave room for another
    // round of replacements without reallocating on each compaction.
    let target = MIN_COMPACT_OPS.max(dirty.ops.len() * 2);
    if dirty.ops.capacity() > target * 2 {
        dirty.ops.shrink_to(target);
    }
    dirty.by_key.clear();
    for (ix, entry) in dirty.ops.iter().flatten().enumerate() {
        dirty.by_key.entry(op_key(&entry.op)).or_default().push(ix);
    }
}

/// Folds an append into `into` if `into` ends where the append starts.
fn fold_append(
    into: &mut Op,
    id: &ItemId,
    rev: crate::topic::ItemRev,
    base_len: u32,
    text: &str,
) -> bool {
    match into {
        Op::Upsert(row) => {
            let Row::Item(item) = &mut **row else {
                return false;
            };
            let (ItemBody::AssistantText { text: current, .. }
            | ItemBody::Reasoning { text: current }) = &mut item.item.body
            else {
                return false;
            };
            if &item.item.id != id
                || item.item.status != ItemStatus::Streaming
                || item.rev.epoch != rev.epoch
                || current.len() != base_len as usize
            {
                return false;
            }
            current.push_str(text);
            item.rev = rev;
            true
        }
        Op::Append {
            id: prev_id,
            rev: prev_rev,
            base_len: prev_base,
            text: prev_text,
        } => {
            if prev_id != id
                || prev_rev.epoch != rev.epoch
                || *prev_base as usize + prev_text.len() != base_len as usize
            {
                return false;
            }
            prev_text.push_str(text);
            *prev_rev = rev;
            true
        }
        _ => false,
    }
}

/// Cheap structural byte estimate for conflated [`Op`]s, avoiding JSON
/// serialization while holding the connection queue mutex.
fn op_len(op: &Op) -> usize {
    match op {
        Op::Len { .. } => 24,
        Op::Remove(key) => 48 + estimate_key_bytes(key),
        Op::Append { text, .. } => 96 + text.len(),
        Op::Upsert(row) => 64 + estimate_row_bytes(row),
    }
}

fn estimate_key_bytes(key: &Key) -> usize {
    match key {
        Key::Worktree { path, .. } => 64 + path.len(),
        Key::WorktreeLayout { worktree } => 64 + worktree.path.len(),
        Key::StatusItem { file } => 32 + file.len(),
        _ => 48,
    }
}

fn estimate_row_bytes(row: &Row) -> usize {
    match row {
        Row::Item(tr) => 128 + estimate_item_bytes(&tr.item),
        Row::Session(s) => 512 + s.cwd.len() + s.title.as_deref().map_or(0, str::len),
        Row::Project(p) => 256 + p.name.len() + p.root.len(),
        Row::Worktree(w) => 256 + w.path.len(),
        Row::WorktreeLayout(l) => 256 + l.worktree.path.len() + l.windows.len() * 256,
        Row::WorktreeOp(o) => 256 + o.log.iter().map(String::len).sum::<usize>(),
        Row::StatusItem(s) => 256 + s.file.len() + s.path.len(),
        _ => 256,
    }
}

fn estimate_item_bytes(item: &Item) -> usize {
    match &item.body {
        ItemBody::UserMessage { text, .. } => text.len(),
        ItemBody::AssistantText { text, .. } => text.len(),
        ItemBody::Reasoning { text } => text.len(),
        ItemBody::Plan { markdown } => markdown.len(),
        ItemBody::ToolCall {
            name,
            input,
            result,
            live_tail,
            ..
        } => {
            name.len()
                + estimate_json_value(input)
                + result.as_ref().map_or(0, |r| {
                    r.preview.len() + r.patch.len() * 256 + r.images.len() * 256
                })
                + live_tail.as_deref().map_or(0, str::len)
        }
        ItemBody::Subagent {
            description,
            prompt,
            result,
            ..
        } => description.len() + prompt.len() + result.as_ref().map_or(0, |r| r.preview.len()),
        ItemBody::SubagentReport { title, text, .. } => {
            title.len() + text.as_deref().map_or(0, str::len)
        }
        ItemBody::Raw { preview, .. } => preview.len(),
        _ => 128,
    }
}

fn estimate_json_value(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::Null | serde_json::Value::Bool(_) => 5,
        serde_json::Value::Number(_) => 12,
        serde_json::Value::String(s) => s.len() + 2,
        serde_json::Value::Array(arr) => {
            2 + arr
                .iter()
                .map(|x| estimate_json_value(x) + 1)
                .sum::<usize>()
        }
        serde_json::Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, x)| k.len() + 4 + estimate_json_value(x))
                .sum::<usize>()
        }
    }
}

#[cfg(test)]
mod tests {
    use chasm_model::{Item, ItemStatus, ScopeId};

    use super::*;
    use crate::action::ActResult;
    use crate::index::{DaemonPhase, DaemonRow};
    use crate::topic::{ItemRev, TimelinePos};

    const S: SubId = SubId(1);
    const T: SubId = SubId(2);

    fn rev(n: u64) -> ItemRev {
        ItemRev { epoch: 1, n }
    }

    fn text_row(id: &str, pos: u64, n: u64, text: &str) -> Row {
        Row::Item(TimelineRow {
            pos: TimelinePos(pos),
            rev: rev(n),
            item: Item {
                id: ItemId::user(id),
                scope: ScopeId::Main {},
                parent: None,
                turn: None,
                status: ItemStatus::Streaming,
                at_ms: 0,
                body: ItemBody::AssistantText {
                    text: text.into(),
                    resume_at: None,
                },
            },
            text_total: None,
        })
    }

    fn append(id: &str, n: u64, base_len: u32, text: &str) -> Op {
        Op::Append {
            id: ItemId::user(id),
            rev: rev(n),
            base_len,
            text: text.into(),
        }
    }

    fn upsert(row: Row) -> Op {
        Op::Upsert(Box::new(row))
    }

    fn daemon(ready: bool) -> Row {
        Row::Daemon(DaemonRow {
            phase: if ready {
                DaemonPhase::Ready {}
            } else {
                DaemonPhase::ShuttingDown {}
            },
            harnesses: Vec::new(),
            usage: Vec::new(),
            plugin_problem: None,
            disk_full: false,
            profiles: Vec::new(),
        })
    }

    fn empty() -> TopicSnapshot {
        TopicSnapshot::Index { rows: vec![] }
    }

    fn ack() -> ServerMsg {
        ServerMsg::Ack {
            action_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            result: ActResult::Done {
                created: None,
                draft_rev: None,
            },
        }
    }

    fn queue(limits: Limits) -> (OutQueue, Instant) {
        let mut q = OutQueue::new(limits);
        q.subscribe(S, empty()).unwrap();
        q.subscribe(T, empty()).unwrap();
        (q, Instant::now())
    }

    fn drain(q: &mut OutQueue, now: Instant) -> Vec<ServerMsg> {
        let mut out = Vec::new();
        while let Pop::Msg(msg) = q.pop(now + Duration::from_secs(1)) {
            out.push(msg);
        }
        out
    }

    fn deltas(msgs: &[ServerMsg]) -> Vec<(SubId, u64, Vec<Op>)> {
        msgs.iter()
            .filter_map(|m| match m {
                ServerMsg::Delta { sub, seq, ops } => Some((*sub, *seq, ops.clone())),
                _ => None,
            })
            .collect()
    }

    fn pending_delta(q: &OutQueue) -> &Dirty {
        assert_eq!(q.slots.len(), 1);
        let Slot::Dirty(dirty) = &q.slots[0] else {
            panic!("expected a pending delta");
        };
        dirty
    }

    #[test]
    fn repeated_replacements_bound_storage_before_pop() {
        let (mut q, now) = queue(Limits::default());
        drain(&mut q, now);
        for len in 10_000..20_000 {
            q.push_ops(S, vec![Op::Len { len }], now, || unreachable!())
                .unwrap();
        }

        let dirty = pending_delta(&q);
        assert!(dirty.ops.len() < MIN_COMPACT_OPS);
        assert!(dirty.ops.capacity() <= MIN_COMPACT_OPS);
        let last = Op::Len { len: 19_999 };
        assert_eq!(q.merged(), 9_999);
        assert_eq!(q.pending_bytes(), ENVELOPE + op_len(&last));
        assert_eq!(q.subs[&S].dirty_bytes, q.pending_bytes());
        assert_eq!(deltas(&drain(&mut q, now)), vec![(S, 1, vec![last])]);
        assert_eq!(q.pending_bytes(), 0);
        assert_eq!(q.subs[&S].dirty_bytes, 0);
    }

    #[test]
    fn compaction_preserves_order_and_indexes_all_surviving_appends() {
        let (mut q, now) = queue(Limits::default());
        drain(&mut q, now);
        let none = || unreachable!();
        let mut ops = vec![
            Op::Len { len: 1 },
            append("a", 1, 0, "x"),
            append("b", 1, 0, "y"),
            upsert(text_row("c", 3, 1, "z")),
            // Both gaps must remain visible unless a later op replaces the key.
            append("a", 2, 5, "a"),
            append("b", 2, 5, "b"),
        ];
        ops.extend((2..=500).map(|len| Op::Len { len }));
        q.push_ops(S, ops, now, none).unwrap();
        let remove = Op::Remove(Key::Item {
            id: ItemId::user("b"),
        });
        q.push_ops(S, vec![append("a", 3, 6, "!"), remove.clone()], now, none)
            .unwrap();
        let expected = vec![
            append("a", 1, 0, "x"),
            upsert(text_row("c", 3, 1, "z")),
            append("a", 3, 5, "a!"),
            Op::Len { len: 500 },
            remove,
        ];
        assert_eq!(
            q.pending_bytes(),
            ENVELOPE + expected.iter().map(op_len).sum::<usize>()
        );
        assert_eq!(q.merged(), 501);
        q.push_global(ack()).unwrap();
        let next = vec![Op::Len { len: 501 }];
        q.push_ops(S, next.clone(), now, none).unwrap();
        assert_eq!(
            drain(&mut q, now),
            vec![
                ServerMsg::Delta {
                    sub: S,
                    seq: 1,
                    ops: expected
                },
                ack(),
                ServerMsg::Delta {
                    sub: S,
                    seq: 2,
                    ops: next
                },
            ]
        );
        assert_eq!(q.pending_bytes(), 0);
    }

    /// A client joins the Index and the Workspace, so ops of one never
    /// overtake the other's, such as a new shell's row the layout showing
    /// it, though an earlier op of the same topic is still pending.
    #[test]
    fn index_and_workspace_ops_keep_their_order() {
        let workspace = TopicSnapshot::Workspace {
            ui_state: None,
            display: None,
            config: None,
            profile: None,
            sidebar_projects: Vec::new(),
            rows: Vec::new(),
        };
        for (index, other) in [(S, T), (T, S)] {
            let mut q = OutQueue::new(Limits::default());
            q.subscribe(index, empty()).unwrap();
            q.subscribe(other, workspace.clone()).unwrap();
            let now = Instant::now();
            drain(&mut q, now);
            let removed = || Op::Remove(Key::WorkspaceSelection {});
            for (sub, op) in [
                (index, upsert(daemon(false))),
                (other, removed()),
                (index, upsert(daemon(true))),
                (index, upsert(daemon(false))),
                (other, removed()),
            ] {
                q.push_ops(sub, vec![op], now, || unreachable!()).unwrap();
            }
            let order: Vec<_> = deltas(&drain(&mut q, now))
                .into_iter()
                .map(|(sub, _, ops)| (sub, ops))
                .collect();
            assert_eq!(
                order,
                [
                    (index, vec![upsert(daemon(false))]),
                    (other, vec![removed()]),
                    // Those with nothing of the other between them merge.
                    (index, vec![upsert(daemon(false))]),
                    (other, vec![removed()]),
                ]
            );
        }
    }

    #[test]
    fn appends_wait_for_the_delay_unless_something_structural_follows() {
        let (mut q, now) = queue(Limits::default());
        let none = || unreachable!();
        drain(&mut q, now);
        q.push_ops(S, vec![append("a", 2, 0, "x")], now, none)
            .unwrap();
        assert_eq!(q.pop(now), Pop::WaitUntil(now + APPEND_DELAY));
        assert!(matches!(q.pop(now + APPEND_DELAY), Pop::Msg(_)));
        q.push_ops(S, vec![append("a", 3, 1, "y")], now, none)
            .unwrap();
        q.push_ops(T, vec![upsert(daemon(true))], now, none)
            .unwrap();
        assert!(matches!(
            q.pop(now),
            Pop::Msg(ServerMsg::Delta { sub: S, .. })
        ));
        assert!(matches!(
            q.pop(now),
            Pop::Msg(ServerMsg::Delta { sub: T, .. })
        ));
        assert_eq!(q.pop(now), Pop::Idle);
    }

    #[test]
    fn overflow_resets_in_place_with_contiguous_seq() {
        let limits = Limits {
            sub_bytes: 2000,
            ..Limits::default()
        };
        let (mut q, now) = queue(limits);
        drain(&mut q, now);
        let none = || unreachable!();
        q.push_ops(S, vec![upsert(text_row("a", 1, 1, ""))], now, none)
            .unwrap();
        q.push_global(ack()).unwrap();
        q.push_ops(S, vec![append("a", 2, 0, &"x".repeat(1500))], now, none)
            .unwrap();
        let mut called = false;
        let pushed = q
            .push_ops(
                S,
                vec![append("a", 3, 1500, &"y".repeat(1500))],
                now,
                || {
                    called = true;
                    TopicSnapshot::Index {
                        rows: vec![daemon(true)],
                    }
                },
            )
            .unwrap();
        assert!(called);
        assert_eq!(pushed, Pushed::Reset);
        let s = drain(&mut q, now);
        // The reset takes the first dropped slot's place, before the ack.
        assert!(matches!(
            s[0],
            ServerMsg::Reset {
                reason: ResetReason::SlowConsumer {},
                ..
            }
        ));
        assert!(matches!(s[1], ServerMsg::Snapshot { sub: S, seq: 1, .. }));
        assert!(matches!(s[2], ServerMsg::Ack { .. }));
        assert_eq!(s.len(), 3);
        assert_eq!(q.pending_bytes(), 0);
    }

    #[test]
    fn a_further_snapshot_keeps_a_pending_reset() {
        let (mut q, now) = queue(Limits::default());
        drain(&mut q, now);
        q.reset(S, ResetReason::SlowConsumer {}, empty()).unwrap();
        q.push_snapshot(S, empty()).unwrap();
        let msgs = drain(&mut q, now);
        assert!(matches!(msgs[0], ServerMsg::Reset { sub: S, .. }));
        assert!(matches!(
            msgs[1],
            ServerMsg::Snapshot { sub: S, seq: 1, .. }
        ));
        assert_eq!(msgs.len(), 2);
    }

    #[test]
    fn overflow_while_resetting_fails_the_connection() {
        let limits = Limits {
            sub_bytes: 1000,
            ..Limits::default()
        };
        let (mut q, now) = queue(limits);
        let snap = || empty();
        let big = append("a", 2, 0, &"x".repeat(1200));
        q.push_ops(S, vec![big.clone()], now, snap).unwrap();
        assert_eq!(q.push_ops(S, vec![big], now, snap), Err(Overflow));
        assert_eq!(q.push_global(ack()), Err(Overflow));
    }

    #[test]
    fn overflow_behind_a_plain_snapshot_resets() {
        let limits = Limits {
            sub_bytes: 1000,
            ..Limits::default()
        };
        let (mut q, now) = queue(limits);
        q.push_snapshot(S, empty()).unwrap();
        let big = append("a", 2, 0, &"x".repeat(1200));
        assert_eq!(q.push_ops(S, vec![big], now, empty), Ok(Pushed::Reset));
    }

    #[test]
    fn connection_bound_fails_the_connection() {
        let limits = Limits {
            conn_bytes: 3000,
            ..Limits::default()
        };
        let (mut q, now) = queue(limits);
        let none = || unreachable!();
        q.push_ops(S, vec![append("a", 2, 0, &"x".repeat(1400))], now, none)
            .unwrap();
        let r = q.push_ops(T, vec![append("a", 2, 0, &"x".repeat(1400))], now, none);
        assert_eq!(r, Err(Overflow));
        assert_eq!(q.pop(now), Pop::Idle);
    }

    #[test]
    fn unsubscribe_and_unknown_subs_drop_ops() {
        let (mut q, now) = queue(Limits::default());
        drain(&mut q, now);
        q.push_ops(S, vec![upsert(daemon(true))], now, || unreachable!())
            .unwrap();
        q.unsubscribe(S);
        q.push_ops(S, vec![upsert(daemon(true))], now, || unreachable!())
            .unwrap();
        q.push_page(SubId(9), vec![], None).unwrap();
        assert_eq!(q.pop(now), Pop::Idle);
        assert_eq!(q.pending_bytes(), 0);
    }

    #[test]
    fn pre_encoded_frames_match_wire_encode_exactly() {
        let mut q = OutQueue::new(Limits::default());
        let now = Instant::now();
        let snap = TopicSnapshot::Index {
            rows: vec![daemon(true)],
        };
        q.subscribe(S, snap.clone()).unwrap();
        let rows = vec![match text_row("a", 1, 1, "hello") {
            Row::Item(tr) => tr,
            _ => unreachable!(),
        }];
        let cursor = PageCursor {
            epoch: 7,
            before: TimelinePos(1),
        };
        q.push_page(S, rows.clone(), Some(cursor)).unwrap();
        q.push_page(S, rows.clone(), None).unwrap();
        let global = ack();
        q.push_global(global.clone()).unwrap();

        let expected = [
            ServerMsg::Snapshot {
                sub: S,
                seq: 0,
                body: snap,
            },
            ServerMsg::PageAdded {
                sub: S,
                seq: 1,
                rows: rows.clone(),
                older: Some(cursor),
            },
            ServerMsg::PageAdded {
                sub: S,
                seq: 2,
                rows,
                older: None,
            },
            global,
        ];
        for want in expected {
            let PopWire::Frame(out_frame) = q.pop_wire(now) else {
                panic!("expected frame");
            };
            let mut got_bytes = Vec::new();
            let mut scratch = Vec::new();
            wire::write_out_frame(&mut got_bytes, &mut scratch, &out_frame).unwrap();
            let want_bytes = wire::encode(&want).unwrap();
            assert_eq!(got_bytes, want_bytes);
        }
        assert!(matches!(q.pop_wire(now), PopWire::Idle));
    }
}
