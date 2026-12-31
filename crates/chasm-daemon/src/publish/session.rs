//! A session actor's subscriptions: its `Live` and `Timeline` topics, its
//! fetches, and the facts it reports to the index.
//!
//! The actor calls in from its own thread with the items it holds, so a
//! snapshot and the registration of its subscription happen in one turn,
//! between two changes: nothing is missed or sent twice.
//!
//! # Positions and revisions
//!
//! A row's [`TimelinePos`] is its item's [`ItemSeq`]: fixed for good, and
//! new items take the next one. An actor numbers revisions from its start
//! time, in microseconds: an item it hasn't changed has that base, and each
//! change takes the next value. So within a projection epoch
//! ([`cache::epoch`]) an item's revision only grows, across actors too, and
//! one revision is one content.
//!
//! # Windows
//!
//! A timeline subscription shows its scope's rows from its window start,
//! the `older` cursor of its latest snapshot or page, up. Changes to rows
//! below it aren't sent; `Len` counts the whole scope.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chasm_model::reducer::{ItemChange, ItemSeq};
use chasm_model::{
    Item, ItemBody, ItemId, LiveState, RequestId, ScopeId, SessionId, SpoolFile, SpoolPos,
};
use chasm_protocol::wire::json_len;
use chasm_protocol::{
    CommandCatalog, FetchBody, FetchError, FetchId, ItemRev, Key, LiveSnapshot, Op, OutboxRow,
    OutboxStatus, PageCursor, ResetReason, Row, ServerMsg, SubId, TimelinePos, TimelineRow, Topic,
    TopicSnapshot,
};
use rusqlite::Connection;

use super::SessionFacts;
use super::out::{Conn, ConnId};
use crate::cache;
use crate::command::{self, Control};
use crate::harness::HarnessDriver;
use crate::images::Images;
use crate::source::RunSource;

/// Minimum spacing for reports that only advance the activity time.
pub(crate) const ACTIVITY_INTERVAL: Duration = Duration::from_secs(1);

/// Bytes of items a snapshot carries at most; the rest are on older pages.
const SNAPSHOT_BYTES: usize = 1 << 20;
/// Bytes of items one page carries at most.
const PAGE_BYTES: usize = 1 << 20;
/// Bytes of items a page asked to reach back to a position carries at most.
const REACH_BYTES: usize = 4 << 20;
/// Rows of one page, unless `CHASM_PAGE_ROWS` sets another.
const PAGE_ROWS: usize = 200;
/// Rows of a snapshot or peek at most, whatever the tail asked.
const MAX_TAIL: u32 = 2000;
/// Bytes of one `ItemContent` chunk at most.
const CHUNK_BYTES: u32 = 1 << 20;
/// Bytes of one item's text a published row carries at most; the rest of a
/// longer text is read by `ItemContent`.
const ROW_TEXT_BYTES: usize = 256 << 10;
/// Bytes a row's encoding takes beside its item, counted against a window's
/// budget: the position, revision and the envelope around them.
const ROW_ENVELOPE: usize = 256;
/// Limits on unfinished tool outputs. The most recently used output can
/// exceed the byte limit on its own.
const OUTPUTS: usize = 4;
const OUTPUT_BYTES: usize = 16 << 20;

fn page_rows() -> usize {
    std::env::var("CHASM_PAGE_ROWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(PAGE_ROWS)
}

/// What a session actor holds of its items: the cache, items final since
/// the last commit, items that may still change, and the scopes the
/// agent's own files give beside the projection.
pub struct Items<'a> {
    pub cache: &'a Connection,
    pub session: &'a str,
    /// Items not committed yet, any seq; a later entry replaces an earlier
    /// one of the same seq.
    pub newer: Vec<(ItemSeq, &'a Item)>,
    /// Reads the scopes the projection doesn't hold ([`Observed`]).
    pub observed: Option<&'a dyn Observed>,
}

/// Scopes whose items the agent's own files give, read beside the
/// projection and never in it, as an agy subagent's transcript
/// ([`crate::harness::Observer::scope`]). Such a scope holds no projected
/// item. Its items are whole, in order, each at its index as its
/// [`TimelinePos`], and published by [`SessionPub::observed`].
pub trait Observed {
    /// Scope `scope`'s items, if it is one of these.
    fn scope(&self, scope: &ScopeId) -> Option<&[Item]>;

    /// Item `id` of one of these scopes.
    fn item(&self, id: &ItemId) -> Option<&Item>;
}

impl Items<'_> {
    fn cache(&self) -> &Connection {
        self.cache
    }

    fn newer(&self, id: &ItemId) -> Option<(ItemSeq, &Item)> {
        self.newer
            .iter()
            .rev()
            .find(|(_, item)| item.id == *id)
            .map(|(seq, item)| (*seq, *item))
    }

    fn observed(&self, scope: &ScopeId) -> Option<&[Item]> {
        self.observed?.scope(scope)
    }

    pub(crate) fn item(&self, id: &ItemId) -> Result<Option<Cow<'_, Item>>, String> {
        if let Some((_, item)) = self.newer(id) {
            return Ok(Some(Cow::Borrowed(item)));
        }
        if let Some(item) = self.observed.and_then(|o| o.item(id)) {
            return Ok(Some(Cow::Borrowed(item)));
        }
        let cached = cache::item(self.cache(), self.session, id.as_str())?;
        Ok(cached.map(|(_, item)| Cow::Owned(item)))
    }

    /// The newest `limit` items of `scope` before `before`, oldest first, as
    /// published (see [`clip`]), at most `max_bytes` of their encoded rows
    /// (but at least one), and whether older ones exist.
    fn window(
        &self,
        scope: &ScopeId,
        before: Option<ItemSeq>,
        limit: usize,
        max_bytes: usize,
    ) -> Result<(Vec<Clipped>, bool), String> {
        self.window_to(scope, before, limit, None, max_bytes)
    }

    /// [`Self::window`], which goes on past `limit` back to `until`, within
    /// `max_bytes`.
    fn window_to(
        &self,
        scope: &ScopeId,
        before: Option<ItemSeq>,
        limit: usize,
        until: Option<ItemSeq>,
        max_bytes: usize,
    ) -> Result<(Vec<Clipped>, bool), String> {
        if let Some(observed) = self.observed(scope) {
            return Ok(observed_window(observed, before, limit, max_bytes));
        }
        let mut rows = Vec::new();
        let mut newer = BTreeMap::new();
        for &(seq, item) in &self.newer {
            if item.scope == *scope && before.is_none_or(|b| seq < b) {
                newer.insert(seq, item);
            }
        }
        let more = cache::scope_items(
            self.cache(),
            self.session,
            scope,
            before,
            |mut committed| {
                let mut remaining = max_bytes;
                let mut cached = committed.next_row()?;
                loop {
                    let cached_seq = cached.as_ref().map(|row| row.seq);
                    let newer_seq = newer.last_key_value().map(|(&seq, _)| seq);
                    let Some(seq) = cached_seq.max(newer_seq) else {
                        return Ok(false);
                    };
                    // At either limit the position alone proves there's another page.
                    let full = rows.len() >= limit && until.is_none_or(|u| seq < u);
                    if full || (!rows.is_empty() && remaining < ROW_ENVELOPE) {
                        return Ok(true);
                    }
                    // On a tie take the newer item and advance both sources.
                    let item = match newer.remove(&seq) {
                        Some(item) => item.clone(),
                        None => cached.as_ref().unwrap().decode()?,
                    };
                    let (item, text_total) = clip(item);
                    let bytes = ROW_ENVELOPE + json_len(&item).unwrap_or(0);
                    if bytes > remaining && !rows.is_empty() {
                        return Ok(true);
                    }
                    remaining = remaining.saturating_sub(bytes);
                    rows.push((seq, item, text_total));
                    if cached_seq == Some(seq) {
                        cached = committed.next_row()?;
                    }
                }
            },
        )?;
        rows.reverse();
        Ok((rows, more))
    }
}

/// A published item and its seq, and the length of its whole text if that
/// is cut short.
type Clipped = (ItemSeq, Item, Option<u64>);

/// [`Items::window`] of an [`Observed`] scope's `items`.
fn observed_window(
    items: &[Item],
    before: Option<ItemSeq>,
    limit: usize,
    max_bytes: usize,
) -> (Vec<Clipped>, bool) {
    let end = before.map_or(items.len(), |b| (b.0 as usize).min(items.len()));
    let mut rows = Vec::new();
    let mut remaining = max_bytes;
    for (ix, item) in items[..end].iter().enumerate().rev() {
        if rows.len() == limit || (!rows.is_empty() && remaining < ROW_ENVELOPE) {
            rows.reverse();
            return (rows, true);
        }
        let (item, text_total) = clip(item.clone());
        let bytes = ROW_ENVELOPE + json_len(&item).unwrap_or(0);
        if bytes > remaining && !rows.is_empty() {
            rows.reverse();
            return (rows, true);
        }
        remaining = remaining.saturating_sub(bytes);
        rows.push((ItemSeq(ix as u64), item, text_total));
    }
    rows.reverse();
    (rows, false)
}

/// Bytes of a tool call's input string or a subagent's prompt a published
/// row carries at most. Nothing reads the rest from the row, so this only
/// keeps a row under the frame cap.
const ROW_FIELD_BYTES: usize = 64 << 10;
/// Bytes of a result's patch a published row carries at most; a larger one
/// is left out.
const ROW_PATCH_BYTES: usize = 256 << 10;

/// `s` cut to at most `max` bytes, at a character boundary.
fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        s.truncate(s.floor_char_boundary(max));
        // Queued rows count only their preview against the byte budget.
        s.shrink_to_fit();
    }
}

fn cut_strings(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => cut(s, ROW_FIELD_BYTES),
        serde_json::Value::Array(values) => values.iter_mut().for_each(cut_strings),
        serde_json::Value::Object(map) => map.values_mut().for_each(cut_strings),
        _ => {}
    }
}

fn bound_result(result: &mut Option<chasm_model::ToolResult>) {
    if let Some(result) = result {
        let patch: usize = (result.patch.iter())
            .flat_map(|hunk| &hunk.lines)
            .map(|line| line.len() + 1)
            .sum();
        if patch > ROW_PATCH_BYTES {
            result.patch = Vec::new();
        }
    }
}

/// `item` as published. A text over [`ROW_TEXT_BYTES`] is cut to a
/// preview, and its whole length returned. Of a tool call or subagent,
/// whose whole content nothing reads from the row, long input strings are
/// cut and an oversized patch is left out, as a last resort that keeps the
/// row inside a frame.
pub(super) fn clip(mut item: Item) -> (Item, Option<u64>) {
    match &mut item.body {
        ItemBody::TurnDiff { files } => {
            // Drop whole sections so the card can fall back to the calls
            // for any file that didn't fit.
            let mut remaining = ROW_PATCH_BYTES;
            files.retain(|path, diff| {
                let Some(left) = remaining.checked_sub(path.len() + diff.len()) else {
                    return false;
                };
                remaining = left;
                true
            });
            return (item, None);
        }
        ItemBody::ToolCall { input, result, .. } => {
            cut_strings(input);
            bound_result(result);
            return (item, None);
        }
        ItemBody::Subagent {
            description,
            prompt,
            agent,
            result,
            ..
        } => {
            cut(description, ROW_FIELD_BYTES);
            cut(prompt, ROW_FIELD_BYTES);
            for told in [&mut agent.launch_ack, &mut agent.output_file]
                .into_iter()
                .flatten()
            {
                cut(told, ROW_FIELD_BYTES);
            }
            agent.stats.cut_files(ROW_FIELD_BYTES);
            bound_result(result);
            return (item, None);
        }
        // Its text is cut below, as any item's.
        ItemBody::SubagentReport {
            title,
            stats,
            output_file,
            ..
        } => {
            cut(title, ROW_FIELD_BYTES);
            if let Some(file) = output_file {
                cut(file, ROW_FIELD_BYTES);
            }
            stats.cut_files(ROW_FIELD_BYTES);
        }
        _ => {}
    }
    let Some(text) = text_mut(&mut item.body) else {
        return (item, None);
    };
    let total = text.len();
    if total <= ROW_TEXT_BYTES {
        return (item, None);
    }
    cut(text, ROW_TEXT_BYTES);
    (item, Some(total as u64))
}

/// The text of an item that carries one the content fetch can read.
fn text_mut(body: &mut ItemBody) -> Option<&mut String> {
    match body {
        ItemBody::AssistantText { text, .. }
        | ItemBody::Reasoning { text }
        | ItemBody::UserMessage { text, .. }
        | ItemBody::SkillInstructions { text } => Some(text),
        ItemBody::Plan { markdown } => Some(markdown),
        ItemBody::SubagentReport { text, .. } => text.as_mut(),
        _ => None,
    }
}

/// [`clip`] for a reader with no fetch: a cut text ends in a line that says
/// how much is left out.
pub(super) fn clip_marked(item: Item) -> Item {
    let (mut item, total) = clip(item);
    if let (Some(total), Some(text)) = (total, text_mut(&mut item.body)) {
        let left = total - text.len() as u64;
        let suffix = format!("\n[{left} more bytes of this text not shown]");
        text.reserve_exact(suffix.len());
        text.push_str(&suffix);
    }
    item
}

/// Items per scope, by [`cache::scope_key`], and the seq the next new item
/// takes.
struct Counts {
    scopes: HashMap<String, u64>,
    next: ItemSeq,
}

enum SubKind {
    Live,
    Timeline {
        scope: ScopeId,
        /// The window start: rows below it aren't shown.
        older: Option<PageCursor>,
    },
}

struct Sub {
    conn: Arc<Conn>,
    sub: SubId,
    kind: SubKind,
}

impl Sub {
    fn low(&self) -> ItemSeq {
        match &self.kind {
            SubKind::Timeline { older: Some(c), .. } => ItemSeq(c.before.0),
            _ => ItemSeq(0),
        }
    }
}

/// Fetches routed to a session actor: secret interactions owned by the actor
/// itself, and read-only session queries owned by [`SessionPub`].
pub(crate) enum SessionFetch {
    Secret(chasm_protocol::secret::Request),
    Read(SessionRead),
}

/// Read-only session fetches answered directly by [`SessionPub`].
pub(crate) enum SessionRead {
    Peek {
        tail: u32,
        preview: bool,
        before: Option<TimelinePos>,
    },
    ItemContent {
        item: ItemId,
        offset: u64,
        max: u32,
    },
    ToolImage {
        item: ItemId,
        index: u32,
    },
    SessionPrompts {
        before: TimelinePos,
    },
    FindMessage(super::find_message::Wanted),
    FindSending {
        prompt: chasm_model::ActionId,
    },
    RequestOutcome {
        request: RequestId,
        whole: bool,
    },
}

pub struct SessionPub {
    session: SessionId,
    epoch: u64,
    subs: Vec<Sub>,
    /// The revision of items this actor hasn't changed.
    base: u64,
    rev: u64,
    revs: HashMap<ItemId, u64>,
    /// Kept up to date from the first subscription on.
    counts: Option<Counts>,
    /// The session is being projected again: no change is published, and
    /// each timeline subscription is reset after, showing this many rows.
    paused: Option<Vec<u32>>,
    /// The live snapshot last published, and the outbox rows and durable
    /// state last read, which it and the facts go by.
    live: Option<LiveSnapshot>,
    outbox: Option<Vec<OutboxRow>>,
    control: Option<Control>,
    /// The outbox or durable state changed since they were read: the next
    /// use reads them again, keeping the last read if that fails.
    control_stale: bool,
    /// They were read since the live snapshot was last built.
    control_unpublished: bool,
    /// The scheduler holds the session's queued prompts ([`Control::held`]).
    pub(crate) held: bool,
    /// The turn whose report the actor offered ([`Control::finish_due`]).
    pub(crate) finish_due: Option<chasm_model::TurnId>,
    /// When the session last changed state
    /// ([`Projector::changed_ms`](crate::projector::Projector::changed_ms)).
    pub(crate) state_ms: Option<i64>,
    facts: Option<SessionFacts>,
    last_facts_at: Option<Instant>,
    facts_due: Option<Instant>,
    /// What the live snapshot carries as its `catalog`.
    catalog: Option<CommandCatalog>,
    /// What the session used, as last counted ([`crate::spent`]).
    pub(crate) usage: Option<chasm_protocol::ChatUsage>,
    /// How its agent worked, as last measured ([`crate::pace`]).
    pub(crate) pace: Option<chasm_protocol::ChatPace>,
    pub(crate) secret: Option<chasm_protocol::secret::Pending>,
    pub(crate) mcp: Option<(chasm_model::RunSeq, Vec<chasm_protocol::McpServer>)>,
    outputs: Outputs,
    images: Images,
    /// Each [`Observed`] scope as last published.
    observed_sent: HashMap<ScopeId, Vec<Item>>,
}

/// Where a session's whole tool outputs are read: its runs' stdout, by its
/// harness's driver.
pub(crate) struct Spool<'a> {
    pub source: &'a RunSource,
    pub driver: &'a dyn HarnessDriver,
}

/// Tool outputs kept between chunks, least recently used first. The last
/// chunk releases the output. A later read can decode the same line again.
#[derive(Default)]
struct Outputs(VecDeque<((SpoolPos, String), String)>);

impl Outputs {
    /// A chunk of tool call `id` at `pos`, reading the output on a miss.
    fn chunk<E>(
        &mut self,
        pos: &SpoolPos,
        id: &str,
        offset: u64,
        max: u32,
        read: impl FnOnce() -> Result<String, E>,
    ) -> Result<FetchBody, E> {
        let at = self.0.iter().position(|((p, i), _)| p == pos && i == id);
        let entry = match at {
            Some(at) => self.0.remove(at).expect("present"),
            None => ((pos.clone(), id.to_owned()), read()?),
        };
        let body = chunk(&entry.1, offset, max);
        // A completed read must not displace another output still in use.
        if let FetchBody::ItemContent {
            text,
            offset: start,
            total,
        } = &body
            && start + text.len() as u64 == *total
        {
            return Ok(body);
        }
        self.0.push_back(entry);
        let mut bytes: usize = self.0.iter().map(|(_, text)| text.len()).sum();
        while self.0.len() > 1 && (self.0.len() > OUTPUTS || bytes > OUTPUT_BYTES) {
            let (_, text) = self.0.pop_front().expect("present");
            bytes -= text.len();
        }
        Ok(body)
    }
}

impl SessionPub {
    pub(crate) fn new(session: SessionId, epoch: u64, images: Images) -> Self {
        let base = chasm_core::clock::system_us();
        Self {
            session,
            epoch,
            subs: Vec::new(),
            base,
            rev: base,
            revs: HashMap::new(),
            counts: None,
            paused: None,
            live: None,
            outbox: None,
            control: None,
            control_stale: true,
            control_unpublished: false,
            held: false,
            finish_due: None,
            state_ms: None,
            facts: None,
            last_facts_at: None,
            facts_due: None,
            catalog: None,
            usage: None,
            pace: None,
            secret: None,
            mcp: None,
            outputs: Outputs::default(),
            images,
            observed_sent: HashMap::new(),
        }
    }

    /// Whether any subscription is open. Drops those of closed
    /// connections first.
    pub fn subscribed(&mut self) -> bool {
        self.subs.retain(|s| !s.conn.is_closed());
        !self.subs.is_empty()
    }

    fn rev(&self, id: &ItemId) -> ItemRev {
        ItemRev {
            epoch: self.epoch,
            n: self.revs.get(id).copied().unwrap_or(self.base),
        }
    }

    fn row(&self, (seq, mut item, text_total): Clipped) -> TimelineRow {
        self.images.settle(&self.session.to_string(), &mut item);
        TimelineRow {
            pos: TimelinePos(seq.0),
            rev: self.rev(&item.id),
            item,
            text_total,
        }
    }

    fn cursor(&self, before: ItemSeq) -> PageCursor {
        PageCursor {
            epoch: self.epoch,
            before: TimelinePos(before.0),
        }
    }

    fn counts(&mut self, items: &Items) -> Result<&Counts, String> {
        if self.counts.is_none() {
            // One read snapshot, so a commit landing meanwhile is counted
            // exactly once, from the cache or from `newer`.
            let snapshot = items
                .cache()
                .unchecked_transaction()
                .map_err(|e| e.to_string())?;
            let (mut scopes, max) =
                cache::counts(&snapshot, items.session).map_err(|e| e.to_string())?;
            let mut next = max.map_or(ItemSeq(0), |s| ItemSeq(s.0 + 1));
            let mut seen = std::collections::HashSet::new();
            for (seq, item) in &items.newer {
                if *seq >= next {
                    next = ItemSeq(seq.0 + 1);
                }
                if seen.insert(*seq)
                    && cache::item(&snapshot, items.session, item.id.as_str())?.is_none()
                {
                    *scopes.entry(cache::scope_key(&item.scope)).or_default() += 1;
                }
            }
            self.counts = Some(Counts { scopes, next });
        }
        Ok(self.counts.as_ref().unwrap())
    }

    fn timeline_snapshot(
        &mut self,
        items: &Items,
        scope: &ScopeId,
        tail: u32,
    ) -> Result<TopicSnapshot, String> {
        let (len, next) = {
            let counts = self.counts(items)?;
            let len = counts.scopes.get(&cache::scope_key(scope)).copied();
            (len.unwrap_or(0), counts.next)
        };
        let (len, next) = match items.observed(scope) {
            Some(observed) => {
                (self.observed_sent)
                    .entry(scope.clone())
                    .or_insert_with(|| observed.to_vec());
                (observed.len() as u64, ItemSeq(observed.len() as u64))
            }
            None => (len, next),
        };
        let (rows, more) = items.window(scope, None, tail as usize, SNAPSHOT_BYTES)?;
        let older = more.then(|| self.cursor(rows.first().map_or(next, |(seq, ..)| *seq)));
        Ok(TopicSnapshot::Timeline {
            rows: rows.into_iter().map(|clipped| self.row(clipped)).collect(),
            len,
            older,
        })
    }

    /// Reads the outbox and the durable state if they changed, in one
    /// read: a prompt the scheduler moves to the outbox is in exactly one
    /// of them. A failed read keeps the last one, to be read again next
    /// time. Whether there is a read to go by.
    fn read_control(&mut self, db: &Connection) -> bool {
        if self.control_stale || self.control.is_none() {
            let session = self.session.to_string();
            let read = (|| {
                let tx = db.unchecked_transaction()?;
                let rows = outbox_rows(&tx, &session)?;
                let control = command::control(&tx, &session)?;
                tx.commit()?;
                Ok::<_, rusqlite::Error>((rows, control))
            })();
            match read {
                Ok((rows, control)) => {
                    self.outbox = Some(rows);
                    self.control = Some(control);
                    self.control_stale = false;
                    self.control_unpublished = true;
                }
                Err(e) => eprintln!("chasmd: session {session}: cannot read its state: {e}"),
            }
        }
        self.control.is_some()
    }

    fn servers(&self, live: &LiveState) -> &[chasm_protocol::McpServer] {
        match (&self.mcp, &live.run) {
            (Some((seq, servers)), chasm_model::RunState::Running { run }) if seq == run => servers,
            _ => &[],
        }
    }

    /// The live snapshot, from the durable state last read, if any was.
    fn live_snapshot(&mut self, live: &LiveState) -> Option<LiveSnapshot> {
        self.control_unpublished = false;
        let control = self.control.as_ref()?;
        let wakeups = crate::schedule::started(&control.wakeups, live);
        Some(LiveSnapshot {
            state: live.clone(),
            usage: self.usage.clone(),
            pace: self.pace.clone(),
            draft: control.draft(),
            queued: control.queued.clone(),
            edit: control.edit.clone(),
            stash: control.stash.clone(),
            outbox: self.outbox.clone()?,
            resume_blocked: control.resume_blocked.clone(),
            wakeups,
            ci_notices: control.ci_notices.clone(),
            watches: control.watches.clone(),
            automations: control.automations.clone(),
            findings: control.findings.clone(),
            findings_older: control.findings_older,
            speed: control.speed.clone(),
            secret: self.secret.clone(),
            mcp: self.servers(live).to_vec(),
            catalog: self.catalog.clone(),
        })
    }

    /// Registers a subscription and queues its snapshot.
    pub fn subscribe(
        &mut self,
        conn: Arc<Conn>,
        sub: SubId,
        topic: Topic,
        items: &Items,
        live: &LiveState,
        db: &Connection,
    ) {
        match topic {
            Topic::Live { .. } => {
                // Subscriptions already open get the state first, so the
                // new one doesn't become their baseline.
                self.live_changed(live, db);
                let snapshot = match self.live.clone() {
                    Some(snapshot) => snapshot,
                    None => match self
                        .read_control(db)
                        .then(|| self.live_snapshot(live))
                        .flatten()
                    {
                        Some(snapshot) => snapshot,
                        // Said why above. It subscribes again.
                        None => {
                            conn.close();
                            return;
                        }
                    },
                };
                self.live = Some(snapshot.clone());
                if conn.subscribe(
                    sub,
                    TopicSnapshot::Live {
                        live: Box::new(snapshot),
                    },
                ) {
                    self.subs.push(Sub {
                        conn,
                        sub,
                        kind: SubKind::Live,
                    });
                }
            }
            Topic::Timeline { scope, tail, .. } => {
                let snapshot = match self.timeline_snapshot(items, &scope, tail.min(MAX_TAIL)) {
                    Ok(snapshot) => snapshot,
                    Err(e) => {
                        eprintln!("chasmd: session {}: {e}", self.session);
                        conn.close();
                        return;
                    }
                };
                let TopicSnapshot::Timeline { older, .. } = &snapshot else {
                    unreachable!()
                };
                let older = *older;
                if conn.subscribe(sub, snapshot) {
                    self.subs.push(Sub {
                        conn,
                        sub,
                        kind: SubKind::Timeline { scope, older },
                    });
                }
            }
            Topic::Index {}
            | Topic::Workspace {}
            | Topic::Jobs {}
            | Topic::StatusBar {}
            | Topic::Devices {}
            | Topic::PullReview { .. } => {
                unreachable!("global topics")
            }
        }
    }

    /// Forgets a subscription; its connection has already dropped it.
    /// Forgets a subscription, and drops it from its connection's queue,
    /// as the snapshot of a subscription asked for and dropped in one go
    /// is queued after the connection dropped it.
    pub fn unsubscribe(&mut self, conn: ConnId, sub: SubId) {
        self.subs.retain(|s| {
            let gone = s.conn.id == conn && s.sub == sub;
            if gone {
                s.conn.unsubscribe(sub);
            }
            !gone
        });
    }

    /// Forgets every subscription of a closed connection.
    pub fn closed(&mut self, conn: ConnId) {
        self.subs.retain(|s| s.conn.id != conn);
    }

    /// Answers a `LoadOlder`: the page before `cursor` if it is the
    /// subscription's window start, a reset if it is of another epoch, and
    /// nothing otherwise. With `until` the page reaches back to there.
    pub fn load_older(
        &mut self,
        conn: ConnId,
        sub: SubId,
        cursor: PageCursor,
        until: Option<TimelinePos>,
        items: &Items,
    ) {
        let Some(ix) = self
            .subs
            .iter()
            .position(|s| s.conn.id == conn && s.sub == sub)
        else {
            return;
        };
        let SubKind::Timeline { scope, older } = &self.subs[ix].kind else {
            return;
        };
        let scope = scope.clone();
        if cursor.epoch != self.epoch {
            self.reset(ix, ResetReason::StaleCursor {}, items);
            return;
        }
        if *older != Some(cursor) {
            return;
        }
        let before = ItemSeq(cursor.before.0);
        let until = until.map(|pos| ItemSeq(pos.0));
        let bytes = until.map_or(PAGE_BYTES, |_| REACH_BYTES);
        let page = items.window_to(&scope, Some(before), page_rows(), until, bytes);
        let (rows, more) = match page {
            Ok(page) => page,
            Err(e) => {
                eprintln!("chasmd: session {}: {e}", self.session);
                self.subs[ix].conn.close();
                return;
            }
        };
        let older = more.then(|| self.cursor(rows.first().map_or(before, |(seq, ..)| *seq)));
        let rows = rows.into_iter().map(|clipped| self.row(clipped)).collect();
        let s = &mut self.subs[ix];
        if s.conn.push_page(sub, rows, older) {
            s.kind = SubKind::Timeline { scope, older };
        }
    }

    fn reset(&mut self, ix: usize, reason: ResetReason, items: &Items) {
        let tail = self.tail_of(ix);
        self.reset_to(ix, reason, items, tail);
    }

    /// Resets subscription `ix` to a snapshot of its scope's last `tail`
    /// rows.
    fn reset_to(&mut self, ix: usize, reason: ResetReason, items: &Items, tail: u32) {
        let SubKind::Timeline { scope, .. } = &self.subs[ix].kind else {
            return;
        };
        let scope = scope.clone();
        match self.timeline_snapshot(items, &scope, tail) {
            Ok(snapshot) => {
                let TopicSnapshot::Timeline { older, .. } = &snapshot else {
                    unreachable!()
                };
                let older = *older;
                let s = &mut self.subs[ix];
                s.conn.reset(s.sub, reason, snapshot);
                s.kind = SubKind::Timeline { scope, older };
            }
            Err(e) => {
                eprintln!("chasmd: session {}: {e}", self.session);
                self.subs[ix].conn.close();
            }
        }
    }

    /// How many rows a fresh snapshot of subscription `ix` shows: every row
    /// it shows now, up to [`MAX_TAIL`] and the snapshot's bytes, so a reset
    /// takes loaded pages away only past those.
    fn tail_of(&self, ix: usize) -> u32 {
        let low = self.subs[ix].low();
        let next = self.counts.as_ref().map_or(ItemSeq(0), |c| c.next);
        (next.0.saturating_sub(low.0)).clamp(1, u64::from(MAX_TAIL)) as u32
    }

    /// Publishes no item change until [`SessionPub::reprojected`]: the
    /// session's timeline is being projected again from nothing.
    pub fn pause(&mut self) {
        self.subs.retain(|s| !s.conn.is_closed());
        self.paused = Some((0..self.subs.len()).map(|ix| self.tail_of(ix)).collect());
        self.counts = None;
        self.revs.clear();
    }

    /// Resets each timeline subscription to the timeline projected again.
    /// Its items take revisions above any given before.
    pub fn reprojected(&mut self, items: &Items) {
        let Some(tails) = self.paused.take() else {
            return;
        };
        let now = chasm_core::clock::system_us();
        self.base = now.max(self.rev + 1);
        self.rev = self.base;
        if let Err(e) = self.counts(items) {
            eprintln!("chasmd: session {}: {e}", self.session);
            self.close_timelines();
            return;
        }
        for (ix, tail) in tails.into_iter().enumerate() {
            self.reset_to(ix, ResetReason::Rewound {}, items, tail);
        }
        self.subs.retain(|s| !s.conn.is_closed());
    }

    /// Closes the connections of timeline subscriptions, which can't be
    /// brought up to date: they connect again.
    pub fn close_timelines(&mut self) {
        self.paused = None;
        for s in &self.subs {
            if matches!(s.kind, SubKind::Timeline { .. }) {
                s.conn.close();
            }
        }
        self.subs.retain(|s| !s.conn.is_closed());
    }

    /// Whether a subscription follows a timeline: only then does
    /// [`SessionPub::changes`] need the items.
    pub fn follows_timeline(&mut self) -> bool {
        if self.paused.is_some() {
            return false;
        }
        self.subs.retain(|s| !s.conn.is_closed());
        self.subs
            .iter()
            .any(|s| matches!(s.kind, SubKind::Timeline { .. }))
    }

    /// Takes a batch of item changes no subscription follows: their
    /// revisions and the counts, for a later subscription.
    pub fn unfollowed(&mut self, changes: &[ItemChange]) {
        if self.paused.is_some() {
            return;
        }
        self.note(changes);
    }

    /// Publishes a batch of item changes, which `items` already holds
    /// with the whole batch applied. Each subscription gets the batch in
    /// one push, so a reset the queue chooses shows the state after it.
    pub fn changes(&mut self, changes: &[ItemChange], items: &Items) {
        let (revs, grown) = self.note(changes);
        if self.counts.is_none() {
            return;
        }
        for ix in 0..self.subs.len() {
            let s = &self.subs[ix];
            let SubKind::Timeline { scope, .. } = &s.kind else {
                continue;
            };
            let low = s.low();
            let mut ops = Vec::new();
            for (change, rev) in changes.iter().zip(&revs) {
                match change {
                    ItemChange::Upsert { seq, item } if item.scope == *scope && *seq >= low => {
                        let (mut item, text_total) = clip(item.clone());
                        self.images.settle(items.session, &mut item);
                        ops.push(Op::Upsert(Box::new(Row::Item(TimelineRow {
                            pos: TimelinePos(seq.0),
                            rev: *rev,
                            item,
                            text_total,
                        }))));
                    }
                    ItemChange::Append {
                        id,
                        scope: item_scope,
                        base_len,
                        text,
                    } if item_scope == scope
                        && items.newer(id).is_some_and(|(seq, _)| seq >= low) =>
                    {
                        if base_len + text.len() <= ROW_TEXT_BYTES {
                            ops.push(Op::Append {
                                id: id.clone(),
                                rev: *rev,
                                base_len: *base_len as u32,
                                text: text.clone(),
                            });
                        } else if *base_len <= ROW_TEXT_BYTES {
                            // The text just outgrew its preview: the row
                            // is sent again, cut. Later appends aren't.
                            let (seq, item) = items.newer(id).expect("checked above");
                            let (item, text_total) = clip(item.clone());
                            ops.push(Op::Upsert(Box::new(Row::Item(TimelineRow {
                                pos: TimelinePos(seq.0),
                                rev: *rev,
                                item,
                                text_total,
                            }))));
                        }
                    }
                    _ => {}
                }
            }
            if grown.contains(&scope) {
                let len = self.counts.as_ref().unwrap().scopes[&cache::scope_key(scope)];
                ops.push(Op::Len { len });
            }
            if !ops.is_empty() {
                self.push(ix, ops, items);
            }
        }
        self.subs.retain(|s| !s.conn.is_closed());
    }

    /// Publishes what changed of each [`Observed`] scope a subscription
    /// follows since it was last published: its new and changed items, the
    /// ones it no longer has, and its length.
    pub fn observed(&mut self, items: &Items) {
        if self.paused.is_some() {
            return;
        }
        self.subs.retain(|s| !s.conn.is_closed());
        // Those shown before too, so a change while none follows one still
        // takes a new revision.
        let mut scopes: Vec<ScopeId> = self.observed_sent.keys().cloned().collect();
        for s in &self.subs {
            if let SubKind::Timeline { scope, .. } = &s.kind
                && items.observed(scope).is_some()
                && !scopes.contains(scope)
            {
                scopes.push(scope.clone());
            }
        }
        for scope in scopes {
            let Some(now) = items.observed(&scope) else {
                self.observed_sent.remove(&scope);
                continue;
            };
            let before = self.observed_sent.remove(&scope).unwrap_or_default();
            let changed: Vec<usize> = (0..now.len())
                .filter(|&ix| before.get(ix) != Some(&now[ix]))
                .collect();
            let gone: Vec<ItemId> = (before.iter().skip(now.len()))
                .map(|i| i.id.clone())
                .collect();
            let resized = now.len() != before.len();
            self.observed_sent.insert(scope.clone(), now.to_vec());
            if changed.is_empty() && !resized {
                continue;
            }
            let revs: Vec<(usize, ItemRev)> = (changed.iter())
                .map(|&ix| {
                    self.rev += 1;
                    self.revs.insert(now[ix].id.clone(), self.rev);
                    let rev = ItemRev {
                        epoch: self.epoch,
                        n: self.rev,
                    };
                    (ix, rev)
                })
                .collect();
            for ix in 0..self.subs.len() {
                let s = &self.subs[ix];
                if !matches!(&s.kind, SubKind::Timeline { scope: shown, .. } if *shown == scope) {
                    continue;
                }
                let low = s.low().0 as usize;
                let mut ops: Vec<Op> = (revs.iter())
                    .filter(|(at, _)| *at >= low)
                    .map(|&(at, rev)| {
                        let (mut item, text_total) = clip(now[at].clone());
                        self.images.settle(items.session, &mut item);
                        Op::Upsert(Box::new(Row::Item(TimelineRow {
                            pos: TimelinePos(at as u64),
                            rev,
                            item,
                            text_total,
                        })))
                    })
                    .collect();
                ops.extend((gone.iter()).map(|id| Op::Remove(Key::Item { id: id.clone() })));
                if resized {
                    ops.push(Op::Len {
                        len: now.len() as u64,
                    });
                }
                if !ops.is_empty() {
                    self.push(ix, ops, items);
                }
            }
        }
        self.subs.retain(|s| !s.conn.is_closed());
    }

    /// Gives each change a revision and counts the items it adds; returns
    /// the revisions, in order, and the scopes that grew.
    fn note<'c>(&mut self, changes: &'c [ItemChange]) -> (Vec<ItemRev>, Vec<&'c ScopeId>) {
        let mut revs = Vec::with_capacity(changes.len());
        let mut grown = Vec::new();
        for change in changes {
            self.rev += 1;
            let id = match change {
                ItemChange::Upsert { item, .. } => &item.id,
                ItemChange::Append { id, .. } => id,
            };
            self.revs.insert(id.clone(), self.rev);
            revs.push(ItemRev {
                epoch: self.epoch,
                n: self.rev,
            });
            if let (ItemChange::Upsert { seq, item }, Some(counts)) = (change, &mut self.counts)
                && *seq >= counts.next
            {
                counts.next = ItemSeq(seq.0 + 1);
                *counts
                    .scopes
                    .entry(cache::scope_key(&item.scope))
                    .or_default() += 1;
                grown.push(&item.scope);
            }
        }
        (revs, grown)
    }

    /// Queues `ops` for subscription `ix`. A reset the queue chose takes
    /// its snapshot from now, after every change so far.
    fn push(&mut self, ix: usize, ops: Vec<Op>, items: &Items) {
        let SubKind::Timeline { scope, .. } = &self.subs[ix].kind else {
            return;
        };
        let scope = scope.clone();
        let tail = self.tail_of(ix);
        let conn = self.subs[ix].conn.clone();
        let sub = self.subs[ix].sub;
        let mut built = None;
        let mut failed = false;
        let pushed = conn.push_ops(sub, ops, || {
            match self.timeline_snapshot(items, &scope, tail) {
                Ok(snapshot) => {
                    if let TopicSnapshot::Timeline { older, .. } = &snapshot {
                        built = Some(*older);
                    }
                    snapshot
                }
                Err(e) => {
                    eprintln!("chasmd: session {}: {e}", self.session);
                    // Closed below: the queue is locked while this runs.
                    failed = true;
                    TopicSnapshot::Timeline {
                        rows: Vec::new(),
                        len: 0,
                        older: None,
                    }
                }
            }
        });
        if failed {
            conn.close();
        } else if pushed.is_some()
            && let Some(older) = built
        {
            self.subs[ix].kind = SubKind::Timeline { scope, older };
        }
    }

    /// Whether the app has a `Live` subscription open, which shows the
    /// commands a prompt can name.
    pub fn app_watches_live(&self) -> bool {
        (self.subs.iter()).any(|s| matches!(s.kind, SubKind::Live) && s.conn.is_app())
    }

    /// Sets the commands chasmd lists for the session, published by the
    /// next [`Self::live_changed`].
    pub fn set_catalog(&mut self, catalog: Option<CommandCatalog>) {
        self.catalog = catalog;
    }

    /// The outbox or the durable state changed: re-read them on next
    /// [`Self::live_changed`] or [`Self::facts`].
    pub fn control_changed(&mut self) {
        self.control_stale = true;
    }

    /// Publishes the live snapshot to `Live` subscriptions if it changed.
    pub fn live_changed(&mut self, live: &LiveState, db: &Connection) {
        // The outbox and durable state stay read: the index facts use them.
        if !self.subs.iter().any(|s| matches!(s.kind, SubKind::Live)) {
            self.live = None;
            return;
        }
        if !self.read_control(db) {
            return;
        }
        // Built from the same read, so only the rest can differ.
        if !self.control_unpublished
            && self.live.as_ref().is_some_and(|l| {
                l.secret == self.secret
                    && l.state == *live
                    && l.usage == self.usage
                    && l.pace == self.pace
                    && l.catalog == self.catalog
                    && l.mcp == self.servers(live)
            })
        {
            return;
        }
        let Some(snapshot) = self.live_snapshot(live) else {
            return;
        };
        if self.live.as_ref() == Some(&snapshot) {
            return;
        }
        self.live = Some(snapshot.clone());
        self.subs.retain(|s| !s.conn.is_closed());
        for s in &self.subs {
            if matches!(s.kind, SubKind::Live) {
                let snapshot = snapshot.clone();
                s.conn.push_ops(
                    s.sub,
                    vec![Op::Upsert(Box::new(Row::Live(Box::new(snapshot.clone()))))],
                    || TopicSnapshot::Live {
                        live: Box::new(snapshot),
                    },
                );
            }
        }
    }

    /// The facts to report to the index, if they changed since the last
    /// report. None until the durable state can be read: without it they
    /// would say the session has no draft or queue.
    pub fn facts(
        &mut self,
        live: &LiveState,
        at_ms: i64,
        db: &Connection,
        now: Instant,
    ) -> Option<SessionFacts> {
        let have_control = self.read_control(db);
        self.facts_due = self.control_stale.then(|| {
            self.facts_due
                .filter(|&due| due > now)
                .unwrap_or(now + ACTIVITY_INTERVAL)
        });
        if !have_control {
            return None;
        }
        let control = self.control.as_mut()?;
        control.held = self.held;
        control.finish_due = self.finish_due;
        let control = &*control;
        // A stop committed just before the run ended may not have reached
        // the durable state read before; its end must draw no attention.
        let stopped = match live.run {
            chasm_model::RunState::Ended { run, .. } if !control.stopped.contains(&run) => {
                crate::stop::draws_no_attention(db, &self.session.to_string(), run)
                    .inspect_err(|e| eprintln!("chasmd: session {}: {e}", self.session))
                    .unwrap_or(false)
            }
            _ => false,
        };
        let mut facts = SessionFacts::from_live(&self.session, live, at_ms).with_control_stopped(
            &self.session,
            live,
            control,
            stopped,
        );
        facts.state_ms = self.state_ms;
        if let Some(pending) = &self.secret {
            let reason = chasm_protocol::AttentionReason::Secret {};
            facts.status = chasm_protocol::SessionStatus::Blocked {};
            facts.causes.insert(
                live.open_requests.len().min(facts.causes.len()),
                super::Cause {
                    attention: chasm_protocol::EffectiveAttention {
                        rank: reason.rank(),
                        reason,
                        cause_id: format!("secret:{}:{}", self.session, pending.id),
                        cause_ms: pending.deadline_ms
                            - chasm_protocol::secret::WAIT_SECS as i64 * 1000,
                    },
                    until_ms: Some(pending.deadline_ms),
                    after_limit: false,
                },
            );
        }
        if let Some(previous) = &self.facts {
            facts.last_activity_ms = facts.last_activity_ms.max(previous.last_activity_ms);
            facts.state_ms = facts.state_ms.max(previous.state_ms);
            if previous.same_state(&facts) {
                if facts.last_activity_ms == previous.last_activity_ms {
                    return None;
                }
                if let Some(due) = self.last_facts_at.map(|at| at + ACTIVITY_INTERVAL)
                    && now < due
                {
                    self.facts_due = Some(self.facts_due.map_or(due, |retry| retry.min(due)));
                    return None;
                }
            }
        }
        self.facts = Some(facts.clone());
        self.last_facts_at = Some(now);
        Some(facts)
    }

    /// When to flush buffered activity or retry a failed control read.
    pub fn facts_due(&self) -> Option<Instant> {
        self.facts_due
    }

    /// Whether the index has the facts of the durable state as last read,
    /// and that read is current: [`Self::facts`] reported them now or
    /// before.
    pub fn reported(&self) -> bool {
        !self.control_stale && self.facts.is_some()
    }

    /// Answers a fetch.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fetch(
        &mut self,
        conn: &Conn,
        req: FetchId,
        what: SessionRead,
        items: &Items,
        live: Option<&LiveState>,
        spool: Spool,
        db: &Connection,
    ) {
        let body = match what {
            SessionRead::Peek { tail, before, .. } => self
                .peek(items, live, tail, before)
                .map_err(|message| FetchError::Internal { message }),
            SessionRead::ItemContent { item, offset, max } => {
                item_content(&mut self.outputs, items, spool, &item, offset, max)
            }
            SessionRead::ToolImage { item, index } => match items.item(&item) {
                Ok(Some(item)) => {
                    let (session, index) = (items.session, index as usize);
                    (self.images)
                        .path(spool.source, spool.driver, session, &item, index)
                        .map(|path| FetchBody::ToolImage { path })
                        .ok_or(FetchError::NotFound {})
                }
                Ok(None) => Err(FetchError::NotFound {}),
                Err(message) => Err(FetchError::Internal { message }),
            },
            SessionRead::SessionPrompts { before } => super::prompts::before(items, before)
                .map(|prompts| FetchBody::SessionPrompts { prompts })
                .map_err(|message| FetchError::Internal { message }),
            SessionRead::FindMessage(wanted) => match super::find_message::find(items, &wanted) {
                Ok(Some((item, pos))) => Ok(FetchBody::FindMessage { item, pos }),
                Ok(None) => Err(FetchError::NotFound {}),
                Err(message) => Err(FetchError::Internal { message }),
            },
            SessionRead::FindSending { prompt } => super::find_sending::read(items, db, prompt),
            SessionRead::RequestOutcome { request, whole } => {
                super::outcome::read(items, db, &request, whole)
            }
        };
        conn.push_global(ServerMsg::FetchResult { req, body });
    }
}

impl SessionPub {
    /// The last `tail` main-scope rows, those before `before` if given,
    /// and with `live` the preview.
    fn peek(
        &self,
        items: &Items,
        live: Option<&LiveState>,
        tail: u32,
        before: Option<TimelinePos>,
    ) -> Result<FetchBody, String> {
        let rows = if tail == 0 {
            Vec::new()
        } else {
            let limit = tail.min(MAX_TAIL) as usize;
            let before = before.map(|b| ItemSeq(b.0));
            let (rows, _) = items.window(&ScopeId::Main {}, before, limit, SNAPSHOT_BYTES)?;
            rows.into_iter().map(|clipped| self.row(clipped)).collect()
        };
        Ok(FetchBody::Peek {
            rows,
            preview: live
                .map(|live| super::peek::preview(items, live))
                .transpose()?,
        })
    }
}

/// A chunk of an item's full content: a tool's whole output, read from the
/// line that carried it if the item holds only a preview, or the item's
/// text.
fn item_content(
    outputs: &mut Outputs,
    items: &Items,
    spool: Spool,
    id: &ItemId,
    offset: u64,
    max: u32,
) -> Result<FetchBody, FetchError> {
    let internal = |message: String| FetchError::Internal { message };
    let Some(item) = items.item(id).map_err(internal)? else {
        return Err(FetchError::NotFound {});
    };
    let max = max.min(CHUNK_BYTES);
    let text = match &item.body {
        ItemBody::ToolCall {
            result: Some(result),
            ..
        }
        | ItemBody::Subagent {
            result: Some(result),
            ..
        } => match &result.full {
            Some(pos) if pos.file == SpoolFile::Out => {
                let tool_use_id = id.tool_use_id().unwrap_or_default();
                return outputs.chunk(pos, tool_use_id, offset, max, || {
                    let mut line = Vec::new();
                    (spool.source)
                        .read_out(
                            items.session,
                            pos.run,
                            pos.offset,
                            Some(pos.offset + pos.len),
                            &mut |_, chunk| {
                                line.extend_from_slice(chunk);
                                Ok(())
                            },
                        )
                        .map_err(|e| internal(e.to_string()))?;
                    Ok((spool.driver)
                        .tool_output(&line, tool_use_id)
                        .unwrap_or_else(|| result.preview.clone()))
                });
            }
            _ => &result.preview,
        },
        ItemBody::AssistantText { text, .. }
        | ItemBody::Reasoning { text }
        | ItemBody::UserMessage { text, .. }
        | ItemBody::SkillInstructions { text } => text,
        ItemBody::Plan { markdown } => markdown,
        ItemBody::SubagentReport {
            text: Some(text), ..
        } => text,
        _ => return Err(FetchError::NotFound {}),
    };
    Ok(chunk(text, offset, max))
}

/// Up to `max` bytes of `text` from `offset`, moved back to a character
/// boundary. A character longer than `max` is returned whole, so a reader
/// continuing after each chunk reaches the end.
fn chunk(text: &str, offset: u64, max: u32) -> FetchBody {
    let total = text.len() as u64;
    let mut start = (offset.min(total)) as usize;
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = start.saturating_add(max as usize).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    if end == start && start < text.len() {
        end = start + 1;
        while !text.is_char_boundary(end) {
            end += 1;
        }
    }
    FetchBody::ItemContent {
        text: text[start..end].to_owned(),
        offset: start as u64,
        total,
    }
}

/// The session's outbox rows still on their way or needing the user,
/// oldest first. Written rows stay in the database only: the transcript
/// shows what they became, and a session's history of them would grow
/// without bound.
fn outbox_rows(db: &Connection, session: &str) -> rusqlite::Result<Vec<OutboxRow>> {
    // A prompt's payload, which may hold its images, is read only for a
    // row no prompt names.
    let mut stmt = db.prepare_cached(
        "SELECT o.intent_id, o.kind, o.status, o.created_at, \
         CASE WHEN p.intent_id IS NULL THEN o.payload END, o.action_id, p.text, p.attachments \
         FROM outbox o LEFT JOIN prompts p ON p.intent_id = o.intent_id \
         WHERE o.session_id = ?1 AND o.retired_by IS NULL AND o.status <> 'written' \
         AND o.intent_id NOT GLOB 'compact:*:idle' \
         ORDER BY o.seq",
    )?;
    stmt.query_map([session], |r| {
        let status: String = r.get(2)?;
        let kind: String = r.get(1)?;
        let payload: Option<Vec<u8>> = r.get(4)?;
        let action: Option<String> = r.get(5)?;
        let prompt: Option<String> = r.get(6)?;
        let attachments: Option<String> = r.get(7)?;
        Ok(OutboxRow {
            intent_id: r.get(0)?,
            status: match status.as_str() {
                "pending" => OutboxStatus::Pending,
                "written" => OutboxStatus::Written,
                "uncertain" => OutboxStatus::Uncertain,
                "failed" => OutboxStatus::Failed,
                _ => OutboxStatus::Unsent,
            },
            created_ms: r.get(3)?,
            text: prompt.or_else(|| prompt_text(&kind, payload.as_deref()?)),
            attachments: attachments
                .map(|a| crate::attach::from_json(&a))
                .unwrap_or_default(),
            action: action.and_then(|a| a.parse().ok()),
            kind,
        })
    })?
    .collect()
}

/// A user message's text, from the stream-json line written for it, for
/// a row no prompt names.
fn prompt_text(kind: &str, payload: &[u8]) -> Option<String> {
    if kind == "approve" {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(payload.trim_ascii_end()).ok()?;
    if json["type"] != "user" {
        return None;
    }
    Some(chasm_claude::content_text(&json["message"]["content"]))
}

impl Drop for SessionPub {
    /// An actor that panics leaves its subscriptions without updates:
    /// closing their connections has the clients subscribe again.
    fn drop(&mut self) {
        if std::thread::panicking() {
            for s in &self.subs {
                s.conn.close();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publish::peek::tests::{SESSION, cache as cached, said};
    use std::path::Path;

    const MAIN: ScopeId = ScopeId::Main {};

    fn row_cost(item: &Item) -> usize {
        ROW_ENVELOPE + serde_json::to_vec(item).unwrap().len()
    }

    #[test]
    fn window_pages_merge_pending_rows_by_seq_before_the_cursor() {
        let agent = ScopeId::Agent {
            task: chasm_model::TaskId("other".into()),
        };
        let first = said(0, MAIN, "first");
        let other = said(1, agent, "elsewhere");
        let middle = said(2, MAIN, "middle");
        let stale = said(3, MAIN, "stale");
        let (_tmp, cache) = cached(vec![
            first.clone(),
            other.clone(),
            middle.clone(),
            stale.clone(),
        ]);
        let last = said(4, MAIN, "last");
        let fresh = said(3, MAIN, "fresh");
        let items = Items {
            cache: &cache,
            session: SESSION,
            observed: None,
            newer: vec![
                (ItemSeq(3), &stale),
                (ItemSeq(4), &last),
                (ItemSeq(1), &other),
                (ItemSeq(3), &fresh),
            ],
        };
        let page = |before| items.window(&MAIN, before, 2, PAGE_BYTES).unwrap();
        let (rows, more) = page(None);
        assert!(more);
        assert_eq!(
            rows,
            vec![
                (ItemSeq(3), fresh.clone(), None),
                (ItemSeq(4), last.clone(), None)
            ]
        );
        assert_eq!(
            page(Some(rows[0].0)),
            (
                vec![(ItemSeq(0), first, None), (ItemSeq(2), middle, None)],
                false
            )
        );
        assert_eq!(page(Some(ItemSeq(0))), (vec![], false));
        assert_eq!(
            items.window(&MAIN, None, 0, PAGE_BYTES).unwrap(),
            (vec![], true)
        );
    }

    #[test]
    fn window_charges_clipped_json_and_always_admits_the_newest_row() {
        let prefix = "x".repeat(ROW_TEXT_BYTES - 1);
        let large = said(1, MAIN, &format!("{prefix}é"));
        let preview = said(1, MAIN, &prefix);
        let small = said(0, MAIN, "a\n\"b");
        let (_tmp, cache) = cached(vec![small.clone(), large]);
        let items = Items {
            cache: &cache,
            session: SESSION,
            newer: vec![],
            observed: None,
        };
        let exact = row_cost(&preview) + row_cost(&small);
        let newest = (ItemSeq(1), preview, Some((ROW_TEXT_BYTES + 1) as u64));
        for budget in [0, exact - 1] {
            assert_eq!(
                items.window(&MAIN, None, 2, budget).unwrap(),
                (vec![newest.clone()], true)
            );
        }
        assert_eq!(
            items.window(&MAIN, None, 2, exact).unwrap(),
            (vec![(ItemSeq(0), small, None), newest], false)
        );
    }

    fn text(body: FetchBody) -> (String, u64) {
        match body {
            FetchBody::ItemContent { text, offset, .. } => (text, offset),
            other => panic!("{other:?}"),
        }
    }

    fn reply(id: &str, text: String, status: chasm_model::ItemStatus) -> Item {
        Item {
            id: ItemId::user(id),
            scope: ScopeId::Main {},
            parent: None,
            turn: None,
            status,
            at_ms: 0,
            body: ItemBody::AssistantText {
                text,
                resume_at: None,
            },
        }
    }

    /// A reply far over the frame cap is published as a preview that
    /// carries its length, and the snapshot encodes into one frame.
    #[cfg(unix)]
    #[test]
    fn an_oversized_reply_is_published_as_a_preview() {
        use chasm_core::ipc::IpcStream;
        use std::io::BufReader;
        use std::time::Duration;

        use chasm_protocol::queue::Limits;
        use chasm_protocol::wire;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(cache::CACHE_FILE);
        let _cache = cache::open(&path, "1").unwrap();
        let reader = cache::open_reader(&path).unwrap();
        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        let session: SessionId = "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap();
        let whole = "é".repeat(10 << 20);
        let big = reply("big", whole.clone(), chasm_model::ItemStatus::Complete);
        let items = Items {
            cache: &reader,
            session: "01M91M5TCT9HJRT52DHQ2HS1QE",
            newer: vec![(ItemSeq(0), &big)],
            observed: None,
        };
        let (stream, peer) = IpcStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut peer = BufReader::new(peer);
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let writer = conn.clone();
        std::thread::spawn(move || writer.run_writer());

        let mut publish = SessionPub::new(session, 1, Images::new(Path::new("/nonexistent")));
        let topic = Topic::Timeline {
            session,
            scope: ScopeId::Main {},
            tail: 10,
        };
        publish.subscribe(
            conn.clone(),
            SubId(0),
            topic,
            &items,
            &LiveState::default(),
            &db,
        );
        let Some(ServerMsg::Snapshot {
            body: TopicSnapshot::Timeline { rows, .. },
            ..
        }) = wire::read::<ServerMsg>(&mut peer).unwrap()
        else {
            panic!("no timeline snapshot")
        };
        let [row] = rows.as_slice() else {
            panic!("{} rows", rows.len())
        };
        assert_eq!(row.text_total, Some(whole.len() as u64));
        let ItemBody::AssistantText { text, .. } = &row.item.body else {
            panic!("{:?}", row.item.body)
        };
        assert!(text.len() <= ROW_TEXT_BYTES && whole.starts_with(text.as_str()));

        // The frame the writer sends fits the cap.
        let msg = ServerMsg::Snapshot {
            sub: SubId(0),
            seq: 0,
            body: TopicSnapshot::Timeline {
                rows,
                len: 1,
                older: None,
            },
        };
        assert!(serde_json::to_vec(&msg).unwrap().len() < (1 << 20));
    }

    /// Streaming text is appended until it outgrows its preview; the row
    /// is then sent again, cut, and later appends aren't sent.
    #[cfg(unix)]
    #[test]
    fn a_reply_streaming_past_its_preview_is_sent_cut_once() {
        use chasm_core::ipc::IpcStream;
        use std::io::BufReader;
        use std::time::Duration;

        use chasm_model::ItemStatus;
        use chasm_protocol::queue::Limits;
        use chasm_protocol::wire;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(cache::CACHE_FILE);
        let _cache = cache::open(&path, "1").unwrap();
        let reader = cache::open_reader(&path).unwrap();
        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        let session: SessionId = "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap();
        let start = reply("r", "a".repeat(ROW_TEXT_BYTES - 10), ItemStatus::Streaming);
        let first = Items {
            cache: &reader,
            session: "01M91M5TCT9HJRT52DHQ2HS1QE",
            newer: vec![(ItemSeq(0), &start)],
            observed: None,
        };
        let (stream, peer) = IpcStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut peer = BufReader::new(peer);
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let writer = conn.clone();
        std::thread::spawn(move || writer.run_writer());
        let mut publish = SessionPub::new(session, 1, Images::new(Path::new("/nonexistent")));
        let topic = Topic::Timeline {
            session,
            scope: ScopeId::Main {},
            tail: 10,
        };
        publish.subscribe(conn, SubId(0), topic, &first, &LiveState::default(), &db);
        let Some(ServerMsg::Snapshot { .. }) = wire::read::<ServerMsg>(&mut peer).unwrap() else {
            panic!("no snapshot")
        };

        let mut len = ROW_TEXT_BYTES - 10;
        let mut text = "a".repeat(len);
        let mut step = |publish: &mut SessionPub, add: &str| {
            let append = ItemChange::Append {
                id: start.id.clone(),
                scope: ScopeId::Main {},
                base_len: len,
                text: add.to_owned(),
            };
            len += add.len();
            text.push_str(add);
            let now = reply("r", text.clone(), ItemStatus::Streaming);
            let items = Items {
                cache: &reader,
                session: "01M91M5TCT9HJRT52DHQ2HS1QE",
                newer: vec![(ItemSeq(0), &now)],
                observed: None,
            };
            publish.changes(&[append], &items);
        };
        let ops = |peer: &mut BufReader<IpcStream>| match wire::read::<ServerMsg>(peer).unwrap() {
            Some(ServerMsg::Delta { ops, .. }) => ops,
            other => panic!("{other:?}"),
        };
        // Within the preview: appended.
        step(&mut publish, "bbb");
        assert!(matches!(ops(&mut peer).as_slice(), [Op::Append { .. }]));
        // Past it: the row, cut.
        step(&mut publish, &"c".repeat(100));
        let got = ops(&mut peer);
        let [Op::Upsert(row)] = got.as_slice() else {
            panic!("{got:?}")
        };
        let Row::Item(row) = row.as_ref() else {
            panic!("{row:?}")
        };
        assert_eq!(row.text_total, Some(ROW_TEXT_BYTES as u64 + 93));
        // Later: nothing for the text, so the next delta is the marker's.
        step(&mut publish, "dddd");
        step(&mut publish, "eeee");
        let marker = reply("marker", "m".into(), ItemStatus::Complete);
        let after = Items {
            cache: &reader,
            session: "01M91M5TCT9HJRT52DHQ2HS1QE",
            newer: vec![(ItemSeq(1), &marker)],
            observed: None,
        };
        publish.changes(
            &[ItemChange::Upsert {
                seq: ItemSeq(1),
                item: marker.clone(),
            }],
            &after,
        );
        let got = ops(&mut peer);
        assert!(
            matches!(got.as_slice(), [Op::Upsert(r), Op::Len { .. }]
                if matches!(r.as_ref(), Row::Item(r) if r.item.id == marker.id)),
            "{got:?}"
        );
    }

    /// A tool call's long input strings and huge patch are cut, so its
    /// row stays small.
    #[test]
    fn a_tool_call_row_is_bounded() {
        let mut item = reply("t", String::new(), chasm_model::ItemStatus::Complete);
        item.body = ItemBody::ToolCall {
            tool: chasm_model::ToolKind::Other,
            name: "Write".into(),
            input: serde_json::json!({ "content": "é".repeat(1 << 20), "path": "a" }),
            live_tail: None,
            result: Some(chasm_model::ToolResult {
                outcome: chasm_model::ToolOutcome::Success,
                preview: String::new(),
                full: None,
                exit_code: None,
                patch: vec![chasm_model::Hunk {
                    old_start: 1,
                    new_start: 1,
                    lines: vec!["+x".repeat(1 << 20)],
                }],
                images: Vec::new(),
            }),
            ended_ms: None,
        };
        let (item, total) = clip(item);
        assert_eq!(total, None);
        assert!(serde_json::to_vec(&item).unwrap().len() < 128 << 10);
        let ItemBody::ToolCall {
            input,
            result: Some(result),
            ..
        } = item.body
        else {
            unreachable!()
        };
        let serde_json::Value::String(content) = &input["content"] else {
            unreachable!()
        };
        assert_eq!(content.len(), ROW_FIELD_BYTES);
        assert!(content.capacity() <= ROW_FIELD_BYTES);
        assert_eq!(result.patch.capacity(), 0);
    }

    #[test]
    fn a_subagent_report_is_published_with_its_text_cut_like_any() {
        use chasm_model::{FileStat, SubagentOutcome, SubagentStats, TaskId};
        let report = |text: Option<String>| {
            let mut item = reply("t", String::new(), chasm_model::ItemStatus::Complete);
            item.body = ItemBody::SubagentReport {
                task: TaskId("a1".into()),
                launch: None,
                title: "é".repeat(ROW_FIELD_BYTES),
                model: None,
                agent_type: None,
                outcome: SubagentOutcome::Finished,
                text,
                stats: SubagentStats {
                    files: (0..3)
                        .map(|n| FileStat {
                            path: format!("{n}{}", "p".repeat(ROW_FIELD_BYTES / 2)),
                            added: 1,
                            removed: 0,
                        })
                        .collect(),
                    ..SubagentStats::default()
                },
                output_file: None,
            };
            item
        };
        let whole = "é".repeat(ROW_TEXT_BYTES);
        let (item, total) = clip(report(Some(whole.clone())));
        assert_eq!(total, Some(whole.len() as u64));
        assert!(serde_json::to_vec(&item).unwrap().len() < 4 * ROW_FIELD_BYTES + ROW_TEXT_BYTES);
        let ItemBody::SubagentReport {
            title, text, stats, ..
        } = &item.body
        else {
            unreachable!()
        };
        assert_eq!(title.len(), ROW_FIELD_BYTES);
        assert_eq!(text.as_ref().unwrap().len(), ROW_TEXT_BYTES);
        // Only the files that fit, the first ones, and the rest counted.
        assert_eq!(stats.files.len(), 1);
        assert!(stats.files[0].path.starts_with('0'));
        assert_eq!(stats.file_count(), Some(3));
        assert_eq!(stats.lines(), Some((3, 0)));

        // A reader with no fetch is told what is left out.
        let ItemBody::SubagentReport {
            text: Some(marked), ..
        } = clip_marked(report(Some(whole))).body
        else {
            unreachable!()
        };
        assert!(marked.ends_with("more bytes of this text not shown]"));
        // One with a short text, or none, goes whole.
        assert_eq!(clip(report(Some("done".into()))).1, None);
        assert_eq!(clip(report(None)).1, None);
    }

    #[test]
    fn a_turn_diff_only_publishes_whole_sections() {
        let mut item = reply("t", String::new(), chasm_model::ItemStatus::Complete);
        item.body = ItemBody::TurnDiff {
            files: [
                ("a".into(), "x".repeat(ROW_PATCH_BYTES)),
                ("b".into(), "small".into()),
            ]
            .into(),
        };
        let ItemBody::TurnDiff { files } = clip(item).0.body else {
            unreachable!()
        };
        assert_eq!(files.len(), 1);
        assert_eq!(files["b"], "small");
    }

    /// A live subscription opened in the same actor turn as a state change
    /// doesn't keep the change from subscriptions already open.
    #[cfg(unix)]
    #[test]
    fn a_new_live_subscription_does_not_swallow_a_change() {
        use chasm_core::ipc::IpcStream;
        use std::io::BufReader;
        use std::time::Duration;

        use chasm_model::{RunSeq, RunState};
        use chasm_protocol::queue::Limits;
        use chasm_protocol::wire;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(cache::CACHE_FILE);
        let _cache = cache::open(&path, "1").unwrap();
        let reader = cache::open_reader(&path).unwrap();
        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        let session: SessionId = "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap();
        let items = Items {
            cache: &reader,
            session: "01M91M5TCT9HJRT52DHQ2HS1QE",
            newer: Vec::new(),
            observed: None,
        };
        let conn = |stream: IpcStream| {
            let conn = Arc::new(Conn::new(stream, Limits::default()));
            let writer = conn.clone();
            std::thread::spawn(move || writer.run_writer());
            conn
        };
        let (a, a_peer) = IpcStream::pair().unwrap();
        let (b, _b_peer) = IpcStream::pair().unwrap();
        a_peer
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut a_peer = BufReader::new(a_peer);
        let before = LiveState::default();
        let after = LiveState {
            run: RunState::Running { run: RunSeq(1) },
            ..LiveState::default()
        };
        let topic = Topic::Live { session };
        let mut publish = SessionPub::new(session, 1, Images::new(Path::new("/nonexistent")));
        publish.subscribe(conn(a), SubId(0), topic.clone(), &items, &before, &db);
        publish.subscribe(conn(b), SubId(0), topic, &items, &after, &db);
        publish.live_changed(&after, &db);

        let mut shown = None;
        while shown.as_ref() != Some(&after) {
            match wire::read::<ServerMsg>(&mut a_peer).unwrap() {
                Some(ServerMsg::Snapshot {
                    body: TopicSnapshot::Live { live },
                    ..
                }) => shown = Some(live.state),
                Some(ServerMsg::Delta { ops, .. }) => {
                    for op in ops {
                        if let Op::Upsert(row) = op
                            && let Row::Live(live) = *row
                        {
                            shown = Some(live.state);
                        }
                    }
                }
                other => panic!("the first subscription never saw the change: {other:?}"),
            }
        }
    }

    /// A subscription dropped while its subscribe waited for the actor
    /// gets nothing more.
    #[cfg(unix)]
    #[test]
    fn an_unsubscribe_behind_its_subscribe_drops_it_from_the_connection() {
        use chasm_core::ipc::IpcStream;
        use std::io::BufReader;
        use std::time::Duration;

        use chasm_protocol::queue::Limits;
        use chasm_protocol::wire;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(cache::CACHE_FILE);
        let _cache = cache::open(&path, "1").unwrap();
        let reader = cache::open_reader(&path).unwrap();
        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        let session: SessionId = "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap();
        let items = Items {
            cache: &reader,
            session: "01M91M5TCT9HJRT52DHQ2HS1QE",
            newer: Vec::new(),
            observed: None,
        };
        let (stream, peer) = IpcStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut peer = BufReader::new(peer);
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let writer = conn.clone();
        std::thread::spawn(move || writer.run_writer());

        let live = LiveState::default();
        let mut publish = SessionPub::new(session, 1, Images::new(Path::new("/nonexistent")));
        // The connection dropped the subscription before the actor got to
        // the subscribe.
        conn.unsubscribe(SubId(0));
        let topic = Topic::Live { session };
        publish.subscribe(conn.clone(), SubId(0), topic, &items, &live, &db);
        publish.unsubscribe(conn.id, SubId(0));
        let row = Row::Live(Box::new(LiveSnapshot {
            usage: None,
            pace: None,
            state: live,
            draft: chasm_protocol::Draft {
                attachments: Vec::new(),
                rev: chasm_protocol::DraftRev(0),
                text: String::new(),
            },
            queued: Vec::new(),
            edit: None,
            stash: Vec::new(),
            outbox: Vec::new(),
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
        }));
        conn.push_ops(SubId(0), vec![Op::Upsert(Box::new(row))], || unreachable!());
        let action_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        conn.push_global(ServerMsg::Ack {
            action_id,
            result: chasm_protocol::ActResult::Done {
                created: None,
                draft_rev: None,
            },
        });
        loop {
            match wire::read::<ServerMsg>(&mut peer).unwrap() {
                Some(ServerMsg::Snapshot { .. }) => continue,
                Some(ServerMsg::Ack { .. }) => break,
                other => panic!("the dropped subscription got {other:?}"),
            }
        }
    }

    /// A failed read of the durable state keeps the last one, and the
    /// next use reads it again; with none read yet, nothing is published.
    #[cfg(unix)]
    #[test]
    fn a_failed_control_read_publishes_nothing_empty() {
        use chasm_core::ipc::IpcStream;

        use chasm_protocol::queue::Limits;

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(cache::CACHE_FILE);
        let _cache = cache::open(&path, "1").unwrap();
        let reader = cache::open_reader(&path).unwrap();
        let session: SessionId = "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap();
        let items = Items {
            cache: &reader,
            session: "01M91M5TCT9HJRT52DHQ2HS1QE",
            newer: Vec::new(),
            observed: None,
        };
        let live = LiveState::default();
        let mut publish = SessionPub::new(session, 1, Images::new(Path::new("/nonexistent")));

        // Never read: no facts, and a live subscription is refused.
        let broken = Connection::open_in_memory().unwrap();
        assert!(publish.facts(&live, 0, &broken, Instant::now()).is_none());
        let (stream, _peer) = IpcStream::pair().unwrap();
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let topic = Topic::Live { session };
        publish.subscribe(conn.clone(), SubId(0), topic, &items, &live, &broken);
        assert!(conn.is_closed());
        assert!(!publish.subscribed());

        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        let set_draft = |text: &str| {
            db.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            db.execute(
                "INSERT OR REPLACE INTO drafts (session_id, rev, text, attachments) \
                 VALUES (?1, 1, ?2, '[]')",
                [&session.to_string(), text],
            )
            .unwrap();
        };
        set_draft("kept");
        let facts = publish.facts(&live, 0, &db, Instant::now()).unwrap();
        assert_eq!(facts.draft_preview.as_deref(), Some("kept"));

        // The read fails: the last one stands, and is read again next time.
        set_draft("newer");
        db.execute_batch("ALTER TABLE drafts RENAME TO drafts_away")
            .unwrap();
        publish.control_changed();
        assert!(publish.facts(&live, 0, &db, Instant::now()).is_none());
        let control = publish.control.as_ref().unwrap();
        assert_eq!(control.draft().text, "kept");
        db.execute_batch("ALTER TABLE drafts_away RENAME TO drafts")
            .unwrap();
        let facts = publish.facts(&live, 0, &db, Instant::now()).unwrap();
        assert_eq!(facts.draft_preview.as_deref(), Some("newer"));

        // A read that changes only what the live snapshot alone carries
        // still reaches its subscribers.
        let (stream, _peer) = IpcStream::pair().unwrap();
        let conn = Arc::new(Conn::new(stream, Limits::default()));
        let topic = Topic::Live { session };
        publish.subscribe(conn, SubId(1), topic, &items, &live, &db);
        let read = publish.control.as_mut().unwrap();
        read.resume_blocked = Some("blocked".into());
        publish.control_unpublished = true;
        publish.live_changed(&live, &db);
        let shown = publish.live.as_ref().unwrap();
        assert_eq!(shown.resume_blocked.as_deref(), Some("blocked"));
    }

    #[test]
    fn activity_waits_for_one_flush_and_survives_a_failed_control_read() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::open(&tmp.path().join(crate::db::DB_FILE)).unwrap();
        let broken = Connection::open_in_memory().unwrap();
        let session = "01M91M5TCT9HJRT52DHQ2HS1QE".parse().unwrap();
        let mut publish = SessionPub::new(session, 1, Images::new(Path::new("/nonexistent")));
        let live = LiveState::default();
        let start = Instant::now();
        let initial_retry = start + ACTIVITY_INTERVAL;
        assert!(publish.facts(&live, 100, &broken, start).is_none());
        assert_eq!(publish.facts_due(), Some(initial_retry));
        assert!(publish.facts(&live, 100, &broken, initial_retry).is_none());
        let ready = initial_retry + ACTIVITY_INTERVAL;
        assert_eq!(publish.facts_due(), Some(ready));
        assert_eq!(
            publish
                .facts(&live, 100, &db, ready)
                .unwrap()
                .last_activity_ms,
            100
        );
        let due = ready + ACTIVITY_INTERVAL;
        let early = ready + Duration::from_millis(100);
        assert!(publish.facts(&live, 200, &db, early).is_none());
        assert!(publish.facts(&live, 300, &db, early).is_none());
        assert_eq!(publish.facts_due(), Some(due));
        publish.control_changed();
        assert!(publish.facts(&live, 300, &broken, early).is_none());
        assert_eq!(publish.facts_due(), Some(due));
        assert_eq!(
            publish
                .facts(&live, 300, &broken, due)
                .unwrap()
                .last_activity_ms,
            300
        );
        let retry = due + ACTIVITY_INTERVAL;
        assert!(!publish.reported());
        assert_eq!(publish.facts_due(), Some(retry));
        assert!(publish.facts(&live, 300, &db, retry).is_none());
        assert!(publish.reported());
        assert!(publish.facts_due().is_none());
    }

    #[test]
    fn chunks_reach_the_end_of_text_with_wide_characters() {
        let s = "aé✓😀b";
        for max in 1..6 {
            let mut offset = 0;
            let mut out = String::new();
            while (offset as usize) < s.len() {
                let (t, at) = text(chunk(s, offset, max));
                assert_eq!(at, offset);
                assert!(!t.is_empty(), "max {max} stalls at {offset}");
                offset += t.len() as u64;
                out += &t;
            }
            assert_eq!(out, s);
        }
        // An offset inside a character starts at it.
        assert_eq!(text(chunk(s, 2, 2)), ("é".to_owned(), 1));
    }
}
