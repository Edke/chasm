//! Parsed markdown of the chat's items, cached by block so a streaming
//! message reparses only its last block, without GPUI.
//!
//! An item's text is cut into top-level chunks at blank lines where a new
//! block surely starts (see [`chunks`]); each chunk parses on its own and is
//! kept under the item, its index and a hash of its source. Text that a cut
//! could change the meaning of, such as link reference definitions or HTML
//! blocks that may span blank lines, parses whole.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::rc::Rc;

use chasm_markup_view::Part;
use chasm_model::ItemId;
use chasm_protocol::ItemRev;
use markup::fences::{Fence, OpenBlock, columns, nested};
use markup::{Block, Document};

/// Items kept before the least recently used are dropped, unless the
/// transcript shows them.
const CAPACITY: usize = 400;

#[derive(Default)]
pub struct MarkdownCache {
    items: HashMap<ItemId, Entry>,
    clock: u64,
    pins: Pins,
    /// Chunks parsed, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) parses: usize,
}

/// Only lookups during projection pin entries for the transcript.
#[derive(Default)]
struct Pins {
    generation: u64,
    projecting: bool,
    count: usize,
}

impl Pins {
    fn mark(&mut self, shown: &mut Option<u64>) {
        if self.projecting && *shown != Some(self.generation) {
            *shown = Some(self.generation);
            self.count += 1;
        }
    }
}

struct Entry {
    /// Length of the text the entry was built from, to skip hashing when it grows.
    source_len: usize,
    /// Full-text hash for non-streaming entries (or when `settled_end == 0`).
    source_hash: Option<u64>,
    /// Hash of `text[settled_end..]` while streaming with a settled prefix.
    tail_hash: u64,
    /// The item's revision the text was, to skip even hashing it.
    rev: Option<ItemRev>,
    streaming: bool,
    shown: Option<u64>,
    /// Byte offset of the end of the contiguous non-provisional settled prefix.
    settled_end: usize,
    /// Number of chunks covering `0..settled_end`.
    settled_chunks: usize,
    /// Copy of `text[..settled_end]` while streaming, dropped once settled.
    settled_text: String,
    /// Cached parts and versions for `parsed.settled`, extended incrementally.
    settled_parts: Vec<TextPart>,
    settled_vers: Vec<u64>,
    /// Blocks for incremental parsing while the item streams.
    chunks: Vec<Chunk>,
    parsed: Parsed,
    used: u64,
}

struct Chunk {
    hash: u64,
    /// Its blocks may differ once the text after it is known, or that there
    /// is none.
    provisional: bool,
    blocks: Vec<Rc<Block>>,
}

/// An item's markdown, as two sequences of shared blocks: the settled blocks,
/// and while it streams, the last block, which may still change.
#[derive(Clone, Default)]
pub struct Parsed {
    pub settled: Rc<[Rc<Block>]>,
    pub tail: Option<Rc<[Rc<Block>]>>,
    /// The parts the text shows in, in order.
    pub parts: Rc<[TextPart]>,
    /// Each part's version, which changes whenever how it draws may change
    /// its height.
    pub vers: Rc<[u64]>,
}

/// What one row of an item's text shows: a [`Part`] of block `block` of
/// the settled document, or of the tail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextPart {
    pub tail: bool,
    pub block: usize,
    pub part: Part,
}

fn append_block_parts_and_vers(
    blocks: &[Rc<Block>],
    tail: bool,
    prev_before_first: Option<&Block>,
    start_block: usize,
    out_parts: &mut Vec<TextPart>,
    out_vers: &mut Vec<u64>,
) {
    let mut prev = if start_block > 0 {
        blocks.get(start_block - 1).map(Rc::as_ref)
    } else {
        prev_before_first
    };
    for (block_ix, b) in blocks.iter().enumerate().skip(start_block) {
        let block = b.as_ref();
        for part in chasm_markup_view::parts(block) {
            let tp = TextPart {
                tail,
                block: block_ix,
                part,
            };
            out_parts.push(tp);
            out_vers.push(part_version(block, prev, part, tail));
        }
        prev = Some(block);
    }
}

fn part_version(block: &Block, prev: Option<&Block>, part: Part, tail: bool) -> u64 {
    let is_text = |b: &Block| {
        matches!(
            b,
            Block::Paragraph(_) | Block::Heading { .. } | Block::List(_)
        )
    };
    let mut h = DefaultHasher::new();
    tail.hash(&mut h);
    match (part, block) {
        (Part::Item(ix), Block::List(list)) => {
            (ix, list.tight, list.start, &list.items[ix]).hash(&mut h);
            // The gap above it.
            chasm_markup_view::follows_box(list, ix).hash(&mut h);
        }
        (Part::TableRow(ix), Block::Table(table)) => {
            let row = if ix == 0 {
                &table.header
            } else {
                &table.rows[ix - 1]
            };
            (ix, &table.alignments, table.rows.len(), row).hash(&mut h);
            if ix > 0 {
                table.header.hash(&mut h);
            }
        }
        (_, block) => block.hash(&mut h),
    }
    // The gap above it.
    if matches!(part, Part::Block | Part::Item(0) | Part::TableRow(0)) {
        prev.map(is_text).hash(&mut h);
    }
    h.finish()
}

impl Parsed {
    fn from_cached(
        settled: Rc<[Rc<Block>]>,
        tail: Option<Rc<[Rc<Block>]>>,
        settled_parts: &[TextPart],
        settled_vers: &[u64],
    ) -> Self {
        let mut parts =
            Vec::with_capacity(settled_parts.len() + tail.as_ref().map_or(0, |t| t.len()));
        let mut vers = Vec::with_capacity(parts.capacity());
        parts.extend_from_slice(settled_parts);
        vers.extend_from_slice(settled_vers);
        if let Some(tail_blocks) = &tail {
            append_block_parts_and_vers(
                tail_blocks,
                true,
                settled.last().map(Rc::as_ref),
                0,
                &mut parts,
                &mut vers,
            );
        }
        Self {
            settled,
            tail,
            parts: parts.into(),
            vers: vers.into(),
        }
    }

    fn doc(&self, tail: bool) -> &[Rc<Block>] {
        match (tail, &self.tail) {
            (true, Some(doc)) => doc,
            _ => &self.settled,
        }
    }

    /// How many characters the text draws, as the renderer counts them to
    /// fade them.
    pub fn chars(&self) -> usize {
        [Some(self.settled.as_ref()), self.tail.as_deref()]
            .into_iter()
            .flatten()
            .flat_map(chasm_markup_view::blocks_texts)
            .map(|text| text.chars().count())
            .sum()
    }

    pub fn block(&self, part: &TextPart) -> &Block {
        &self.doc(part.tail)[part.block]
    }

    /// The block before `part`'s in the whole text.
    pub fn prev(&self, part: &TextPart) -> Option<&Block> {
        match part.block.checked_sub(1) {
            Some(prev) => self.doc(part.tail).get(prev).map(Rc::as_ref),
            None if part.tail => self.settled.last().map(Rc::as_ref),
            None => None,
        }
    }

    /// Stable when the streaming block settles without changing its text.
    pub(super) fn content_version(&self, index: usize) -> Option<u64> {
        self.parts
            .get(index)
            .map(|part| part_version(self.block(part), self.prev(part), part.part, false))
    }
}

impl MarkdownCache {
    /// Defer eviction until even the last reply has renewed its pin.
    pub fn begin_projection(&mut self) {
        self.pins.generation += 1;
        self.pins.count = 0;
        self.pins.projecting = true;
    }

    pub fn end_projection(&mut self) {
        self.pins.projecting = false;
        self.evict();
    }

    /// Item `id` as last got.
    pub fn peek(&mut self, id: &ItemId) -> Option<Parsed> {
        self.clock += 1;
        let entry = self.items.get_mut(id)?;
        entry.used = self.clock;
        Some(entry.parsed.clone())
    }

    /// [`MarkdownCache::get`] for `text` at revision `rev` of the item, not
    /// looked at again while the revision stays.
    pub fn get_rev(&mut self, id: &ItemId, rev: ItemRev, text: &str, streaming: bool) -> Parsed {
        if let Some(entry) = self.items.get_mut(id)
            && entry.rev == Some(rev)
            && entry.streaming == streaming
        {
            self.clock += 1;
            entry.used = self.clock;
            self.pins.mark(&mut entry.shown);
            return entry.parsed.clone();
        }
        let parsed = self.get(id, text, streaming);
        if let Some(entry) = self.items.get_mut(id) {
            entry.rev = Some(rev);
        }
        parsed
    }

    /// `text` of item `id` parsed. While `streaming`, its last chunk is
    /// [`Parsed::tail`].
    pub fn get(&mut self, id: &ItemId, text: &str, streaming: bool) -> Parsed {
        self.clock += 1;
        if let Some(entry) = self.items.get_mut(id)
            && entry.streaming == streaming
            && entry.source_len == text.len()
        {
            let same = if entry.streaming && entry.settled_end > 0 {
                text.as_bytes().starts_with(entry.settled_text.as_bytes())
                    && hash(&text[entry.settled_end..]) == entry.tail_hash
            } else {
                entry.source_hash == Some(hash(text))
            };
            if same {
                entry.used = self.clock;
                self.pins.mark(&mut entry.shown);
                return entry.parsed.clone();
            }
        }
        let old = self.items.remove(id);
        let mut shown = old.as_ref().and_then(|e| e.shown);
        self.pins.mark(&mut shown);

        // Append-only streaming fast path: when the non-provisional settled
        // prefix is unchanged and the growing tail contains no whole-text
        // construct (link reference definition / long HTML block), only chunk
        // and hash the tail.
        let incremental = old.as_ref().and_then(|e| {
            if !e.streaming
                || e.settled_end == 0
                || text.len() < e.settled_end
                || !text.as_bytes().starts_with(e.settled_text.as_bytes())
            {
                return None;
            }
            let (tail_ranges, whole) = chunks_checked(&text[e.settled_end..], streaming);
            (!whole).then_some(tail_ranges)
        });

        let (
            mut chunks,
            settled_blocks,
            tail_blocks,
            mut settled_parts,
            mut settled_vers,
            mut settled_end,
            mut settled_chunks,
            mut settled_text,
        ) = if let Some(tail_ranges) = incremental {
            let mut old = old.unwrap();
            let base = old.settled_end;
            let prefix_chunks = old.settled_chunks;
            let old_tail_chunks: Vec<Chunk> = old.chunks.drain(prefix_chunks..).collect();
            let mut old_tail_iter = old_tail_chunks.into_iter();
            let tail_settled_len = if streaming {
                tail_ranges.len().saturating_sub(1)
            } else {
                tail_ranges.len()
            };
            let mut new_tail_chunks = Vec::with_capacity(tail_ranges.len());
            for (i, rel_range) in tail_ranges.into_iter().enumerate() {
                let growing = streaming && i == tail_settled_len;
                let source = &text[base + rel_range.start..base + rel_range.end];
                let h = hash(source);
                let chunk = match old_tail_iter.next() {
                    Some(chunk) if chunk.hash == h && (growing || !chunk.provisional) => chunk,
                    _ => {
                        #[cfg(any(test, feature = "test-support"))]
                        {
                            self.parses += 1;
                        }
                        let part = markup::github::parse_reply_part(source, growing);
                        Chunk {
                            hash: h,
                            provisional: part.provisional,
                            blocks: part.document.blocks.into_iter().map(Rc::new).collect(),
                        }
                    }
                };
                new_tail_chunks.push((rel_range, chunk));
            }
            if streaming && tail_settled_len == 0 {
                // Only the growing tail changed: reuse settled blocks, parts, and vers as-is.
                let tail_chunk = new_tail_chunks.pop().map(|(_, c)| c);
                let tail = tail_chunk.as_ref().map(|c| Rc::from(c.blocks.as_slice()));
                if let Some(c) = tail_chunk {
                    old.chunks.push(c);
                }
                (
                    old.chunks,
                    old.parsed.settled,
                    tail,
                    old.settled_parts,
                    old.settled_vers,
                    old.settled_end,
                    old.settled_chunks,
                    old.settled_text,
                )
            } else {
                // Extend settled blocks with O(1) Rc::clone per newly settled block,
                // and compute parts/vers only for those newly settled blocks.
                let old_block_count = old.parsed.settled.len();
                let mut blocks: Vec<Rc<Block>> = Vec::with_capacity(
                    old_block_count
                        + new_tail_chunks[..tail_settled_len]
                            .iter()
                            .map(|(_, c)| c.blocks.len())
                            .sum::<usize>(),
                );
                blocks.extend(old.parsed.settled.iter().cloned());
                let mut contiguous = true;
                for (rel_range, chunk) in &new_tail_chunks[..tail_settled_len] {
                    blocks.extend(chunk.blocks.iter().cloned());
                    if contiguous && !chunk.provisional {
                        old.settled_end = base + rel_range.end;
                        old.settled_chunks += 1;
                        if streaming {
                            old.settled_text
                                .push_str(&text[base + rel_range.start..base + rel_range.end]);
                        }
                    } else {
                        contiguous = false;
                    }
                }
                append_block_parts_and_vers(
                    &blocks,
                    false,
                    None,
                    old_block_count,
                    &mut old.settled_parts,
                    &mut old.settled_vers,
                );
                let tail = if streaming {
                    new_tail_chunks
                        .last()
                        .map(|(_, c)| Rc::from(c.blocks.as_slice()))
                } else {
                    None
                };
                if streaming {
                    old.chunks
                        .extend(new_tail_chunks.into_iter().map(|(_, c)| c));
                } else {
                    old.chunks.clear();
                    old.settled_text.clear();
                    old.settled_end = 0;
                    old.settled_chunks = 0;
                }
                (
                    old.chunks,
                    Rc::from(blocks),
                    tail,
                    old.settled_parts,
                    old.settled_vers,
                    old.settled_end,
                    old.settled_chunks,
                    old.settled_text,
                )
            }
        } else {
            let (ranges, _) = chunks_checked(text, streaming);
            let settled_len = if streaming {
                ranges.len().saturating_sub(1)
            } else {
                ranges.len()
            };
            let (old_chunks, old_settled, old_parts, old_vers) = match old {
                Some(e) if e.streaming => {
                    let old_settled_len = e.chunks.len() - usize::from(e.parsed.tail.is_some());
                    (
                        e.chunks,
                        Some((old_settled_len, e.parsed.settled)),
                        e.settled_parts,
                        e.settled_vers,
                    )
                }
                _ => (Vec::new(), None, Vec::new(), Vec::new()),
            };
            let mut old_chunks = old_chunks.into_iter();
            let mut chunks = Vec::with_capacity(ranges.len());
            let mut same_settled = old_settled.as_ref().is_some_and(|(n, _)| *n == settled_len);
            let mut settled_end = 0;
            let mut settled_chunks = 0;
            let mut contiguous = true;
            for (i, range) in ranges.iter().enumerate() {
                let growing = streaming && i == settled_len;
                let source = &text[range.clone()];
                let h = hash(source);
                let chunk = match old_chunks.next() {
                    Some(chunk) if chunk.hash == h && (growing || !chunk.provisional) => chunk,
                    _ => {
                        same_settled &= i >= settled_len;
                        #[cfg(any(test, feature = "test-support"))]
                        {
                            self.parses += 1;
                        }
                        let part = markup::github::parse_reply_part(source, growing);
                        Chunk {
                            hash: h,
                            provisional: part.provisional,
                            blocks: part.document.blocks.into_iter().map(Rc::new).collect(),
                        }
                    }
                };
                if streaming && i < settled_len {
                    if contiguous && !chunk.provisional {
                        settled_end = range.end;
                        settled_chunks += 1;
                    } else {
                        contiguous = false;
                    }
                }
                chunks.push(chunk);
            }
            let (settled_blocks, tail_blocks, settled_parts, settled_vers) = if streaming {
                let (settled, parts, vers) = match old_settled {
                    Some((_, doc)) if same_settled => (doc, old_parts, old_vers),
                    _ => {
                        let blocks: Rc<[Rc<Block>]> = chunks[..settled_len]
                            .iter()
                            .flat_map(|c| c.blocks.iter().cloned())
                            .collect();
                        let mut parts = Vec::new();
                        let mut vers = Vec::new();
                        append_block_parts_and_vers(&blocks, false, None, 0, &mut parts, &mut vers);
                        (blocks, parts, vers)
                    }
                };
                let tail = chunks.last().map(|c| Rc::from(c.blocks.as_slice()));
                (settled, tail, parts, vers)
            } else {
                let blocks: Rc<[Rc<Block>]> = std::mem::take(&mut chunks)
                    .into_iter()
                    .flat_map(|c| c.blocks)
                    .collect();
                let mut parts = Vec::new();
                let mut vers = Vec::new();
                append_block_parts_and_vers(&blocks, false, None, 0, &mut parts, &mut vers);
                (blocks, None, parts, vers)
            };
            let settled_text = if streaming && settled_end > 0 {
                text[..settled_end].to_owned()
            } else {
                String::new()
            };
            (
                chunks,
                settled_blocks,
                tail_blocks,
                settled_parts,
                settled_vers,
                settled_end,
                settled_chunks,
                settled_text,
            )
        };

        let parsed =
            Parsed::from_cached(settled_blocks, tail_blocks, &settled_parts, &settled_vers);
        let (source_hash, tail_hash) = if streaming && settled_end > 0 {
            (None, hash(&text[settled_end..]))
        } else {
            (Some(hash(text)), 0)
        };
        if !streaming {
            chunks.clear();
            settled_parts.clear();
            settled_vers.clear();
            settled_text.clear();
            settled_end = 0;
            settled_chunks = 0;
        }
        self.items.insert(
            id.clone(),
            Entry {
                source_len: text.len(),
                source_hash,
                tail_hash,
                rev: None,
                streaming,
                shown,
                settled_end,
                settled_chunks,
                settled_text,
                settled_parts,
                settled_vers,
                chunks,
                parsed: parsed.clone(),
                used: self.clock,
            },
        );
        if !self.pins.projecting {
            self.evict();
        }
        parsed
    }

    /// Drops the least recently used items the transcript doesn't show,
    /// down to three quarters of [`CAPACITY`] if it can.
    fn evict(&mut self) {
        // Leave room for incidental reads (e.g. find) even when the
        // projection alone fills the cache. Evict in batches.
        let target = (CAPACITY * 3 / 4).max(self.pins.count);
        if self.items.len() <= target + CAPACITY / 4 {
            return;
        }
        let shown = Some(self.pins.generation);
        let mut used: Vec<u64> = (self.items.values())
            .filter(|e| e.shown != shown)
            .map(|e| e.used)
            .collect();
        let excess = self.items.len() - target;
        used.sort_unstable();
        let cutoff = used[excess - 1];
        self.items
            .retain(|_, e| e.shown == shown || e.used > cutoff);
    }
}

/// Prompts kept before the least recently used is dropped: enough for a
/// search to go through a long transcript's prompts, folded and whole,
/// without parsing them again.
const PROMPTS: usize = 4000;

/// A prompt as Markdown, its mentions each whole in a run of plain text.
pub fn parse_prompt(text: &str) -> Document {
    markup::github::parse_prompt(&chasm_model::GithubMention::for_markdown(text))
}

/// Prompts as [`parse_prompt`] reads them, by their text,
/// so a prompt parses once however often it is drawn.
#[derive(Default)]
pub struct PromptDocs {
    docs: HashMap<u64, (Rc<Document>, u64)>,
    clock: u64,
}

impl PromptDocs {
    pub fn get(&mut self, text: &str) -> Rc<Document> {
        self.clock += 1;
        let key = hash(text);
        if let Some((doc, used)) = self.docs.get_mut(&key) {
            *used = self.clock;
            return doc.clone();
        }
        if self.docs.len() >= PROMPTS
            && let Some(oldest) = (self.docs.iter())
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| *key)
        {
            self.docs.remove(&oldest);
        }
        let doc = Rc::new(parse_prompt(text));
        self.docs.insert(key, (doc.clone(), self.clock));
        doc
    }
}

/// The text of each run of plain text in `blocks`: not code, not a link.
pub fn plain_runs<'a>(blocks: &'a [Block], out: &mut Vec<&'a str>) {
    for block in blocks {
        match block {
            Block::Paragraph(spans) | Block::Heading { spans, .. } => out.extend(
                (spans.iter())
                    .filter(|s| !s.style.code && s.link.is_none())
                    .map(|s| s.text.as_str()),
            ),
            Block::List(list) => {
                for item in &list.items {
                    plain_runs(&item.blocks, out);
                }
            }
            Block::Quote { blocks, .. } | Block::Alert { blocks, .. } => plain_runs(blocks, out),
            _ => {}
        }
    }
}

/// `blocks` with each run of plain text that `shown` has text for in that
/// text.
pub fn reword(blocks: &[Block], shown: &dyn Fn(&str) -> Option<String>) -> Vec<Block> {
    let spans = |spans: &[markup::Span]| -> Vec<markup::Span> {
        (spans.iter())
            .map(
                |s| match (s.style.code || s.link.is_some(), shown(&s.text)) {
                    (false, Some(text)) => markup::Span { text, ..s.clone() },
                    _ => s.clone(),
                },
            )
            .collect()
    };
    (blocks.iter())
        .map(|block| match block {
            Block::Paragraph(s) => Block::Paragraph(spans(s)),
            Block::Heading { level, spans: s } => Block::Heading {
                level: *level,
                spans: spans(s),
            },
            Block::List(list) => Block::List(markup::List {
                items: (list.items.iter())
                    .map(|item| markup::ListItem {
                        task: item.task,
                        blocks: reword(&item.blocks, shown),
                    })
                    .collect(),
                ..list.clone()
            }),
            Block::Quote { blocks, source } => Block::Quote {
                blocks: reword(blocks, shown),
                source: source.clone(),
            },
            other => other.clone(),
        })
        .collect()
}

fn hash(text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Cuts a reply into top-level chunks that parse alone as they do in the
/// whole text: at a blank line outside a code fence that is followed by a
/// line starting a new block. A cut never goes inside a list, an indented
/// block or a fence. Text that may hold a link reference definition, or an
/// HTML block that may hold blank lines, is one chunk. So is all from a
/// list with a markdown block in it, or with a code block that a less
/// indented line may end, as where those end depends on the list.
/// `streaming` text may go on.
#[cfg(test)]
pub fn chunks(text: &str, streaming: bool) -> Vec<Range<usize>> {
    chunks_checked(text, streaming).0
}

/// Like [`chunks`], also returning whether a whole-text construct (link
/// reference definition or long HTML block) forced the text into one chunk.
fn chunks_checked(text: &str, streaming: bool) -> (Vec<Range<usize>>, bool) {
    let whole = || (std::iter::once(0..text.len()).collect(), true);
    let mut cuts = vec![0];
    // The open block, and how far its fence is indented if maybe in a list.
    let mut fence: Option<(OpenBlock, usize)> = None;
    let mut blank_before = false;
    // The last non-blank line was in a list or indented, or continued one.
    let mut in_list = false;
    let mut cutting = true;
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let (indent, trimmed) = indented(line);
        if let Some((block, list_indent)) = &mut fence {
            if trimmed.is_empty() || indent >= *list_indent {
                if block.closes(indent, trimmed) {
                    fence = None;
                }
                blank_before = false;
                continue;
            }
            // This may end the list, and the block with it.
            fence = None;
            cutting = false;
        }
        if trimmed.is_empty() {
            blank_before = true;
            continue;
        }
        if whole_text_line(line, indent) {
            return whole();
        }
        let list_line = indent >= 4 || is_list_marker(trimmed);
        if cutting && blank_before && start > 0 && indent == 0 && !(in_list && list_line) {
            cuts.push(start);
        }
        // A line right after a list's may be a lazy continuation of it.
        in_list = list_line || (in_list && (indent > 0 || !blank_before));
        blank_before = false;
        let item = past_list_markers(trimmed);
        if in_list
            && (indent > 0 || item.len() < trimmed.len())
            && Fence::opened_by(item).is_some_and(|f| f.is_markdown())
        {
            cutting = false;
        }
        if indent < 4 {
            fence = Fence::opened_by(trimmed).map(|fence| {
                let after = text[at..].split_inclusive('\n').map(indented);
                let nests = nested(fence, after).applies(streaming);
                (
                    OpenBlock::new(fence, nests),
                    if in_list { indent } else { 0 },
                )
            });
        }
    }
    let mut ranges: Vec<Range<usize>> = cuts.windows(2).map(|w| w[0]..w[1]).collect();
    ranges.push(*cuts.last().unwrap()..text.len());
    (ranges, false)
}

/// The columns `line` is indented by, and its text after that.
fn indented(line: &str) -> (usize, &str) {
    let line = line.trim_end_matches(['\n', '\r']);
    (columns(line, 0), line.trim_start())
}

/// `line` after any list markers it starts with.
fn past_list_markers(mut line: &str) -> &str {
    while is_list_marker(line) {
        let marker = line.find([' ', '\t']).unwrap_or(line.len());
        line = line[marker..].trim_start();
    }
    line
}

/// A line outside a fence that makes the whole text one chunk.
fn whole_text_line(line: &str, indent: usize) -> bool {
    // A link reference definition, possibly inside a container or with a
    // label over several lines, can change any block before it.
    if line.contains("]:") {
        return true;
    }
    if indent > 3 {
        return false;
    }
    let t = line.trim_start();
    let lower = t.get(..8).unwrap_or(t).to_ascii_lowercase();
    // These HTML blocks end only at their closing marker.
    ["<!", "<pre", "<script", "<style", "<textare", "<?"]
        .iter()
        .any(|p| lower.starts_with(p))
}

fn is_list_marker(line: &str) -> bool {
    let bytes = line.as_bytes();
    match bytes.first() {
        Some(b'-' | b'*' | b'+') => bytes.get(1).is_none_or(|b| *b == b' ' || *b == b'\t'),
        Some(b'0'..=b'9') => {
            let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
            matches!(bytes.get(digits), Some(b'.' | b')'))
                && bytes
                    .get(digits + 1)
                    .is_none_or(|b| *b == b' ' || *b == b'\t')
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks_vec(blocks: &[Rc<Block>]) -> Vec<Block> {
        blocks.iter().map(|b| (**b).clone()).collect()
    }

    #[test]
    fn chunks_parse_like_the_whole_text() {
        let text = include_str!("../../fixtures/markdown-kitchen-sink.md");
        let mut cache = MarkdownCache::default();
        assert!(chunks(text, false).len() > 10);
        let parsed = cache.get(&ItemId::user("k"), text, false);
        assert_eq!(
            blocks_vec(&parsed.settled),
            markup::github::parse(text).blocks
        );
    }

    #[test]
    fn cut_texts_parse_like_the_whole_text() {
        let cases = [
            "- first\ncontinued\n\n- second",
            "See [x].\n\n> [x]: /url",
            "See [x].\n\n- [x]: /url",
            "See [foo\nbar].\n\n[foo\nbar]: /url",
            "Para\n\n\tcode\n\n\tmore\n\nEnd",
            "```a``` b\n\n```\nx\n\ny\n```\n\nEnd",
            "<!DOCTYPE html>\n\nText",
            "1. a\nlazy\n\n   more\n\nEnd",
        ];
        for text in cases {
            let mut cache = MarkdownCache::default();
            let parsed = cache.get(&ItemId::user("case"), text, false);
            assert_eq!(
                blocks_vec(&parsed.settled),
                markup::github::parse(text).blocks,
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_streamed_definition_resolves_earlier_links() {
        let mut cache = MarkdownCache::default();
        let id = ItemId::user("d");
        let mut text = String::from("See [x].\n\nMore");
        cache.get(&id, &text, true);
        text.push_str("\n\n[x]: /url");
        let done = cache.get(&id, &text, false);
        assert_eq!(
            blocks_vec(&done.settled),
            markup::github::parse(&text).blocks
        );
        assert!(cache.items[&id].chunks.is_empty());
        let resumed = cache.get(&id, "Revised", true);
        assert!(resumed.settled.is_empty());
        assert_eq!(
            blocks_vec(resumed.tail.as_ref().unwrap()),
            markup::github::parse("Revised").blocks
        );
    }

    #[test]
    fn streaming_reparses_only_the_last_block() {
        let mut cache = MarkdownCache::default();
        let id = ItemId::user("s");
        let mut text = String::from("# Plan\n\nFirst paragraph.\n\nSecond");
        let p = cache.get(&id, &text, true);
        assert_eq!(cache.parses, 3);
        assert_eq!(p.settled.len(), 2);
        assert!(p.tail.is_some());

        text.push_str(" grows");
        let grown = cache.get(&id, &text, true);
        assert_eq!(cache.parses, 4, "only the tail parsed again");
        assert!(
            Rc::ptr_eq(&p.settled, &grown.settled),
            "settled blocks shared"
        );

        // The same text again is free; finishing settles the tail.
        cache.get(&id, &text, true);
        assert_eq!(cache.parses, 4);
        let done = cache.get(&id, &text, false);
        assert_eq!(cache.parses, 4);
        assert!(done.tail.is_none());
        assert_eq!(
            blocks_vec(&done.settled),
            markup::github::parse(&text).blocks
        );
    }

    /// Every text of up to `len` of `lines`.
    fn texts(lines: &[&str], len: usize) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut from = 0;
        for _ in 0..len {
            let to = out.len();
            for ix in from..to {
                for line in lines {
                    out.push(format!("{}{line}\n", out[ix]));
                }
            }
            from = to;
        }
        out
    }

    fn whole(parsed: &Parsed) -> Vec<Block> {
        let tail = parsed.tail.iter().flat_map(|doc| doc.iter());
        parsed
            .settled
            .iter()
            .chain(tail)
            .map(|b| (**b).clone())
            .collect()
    }

    #[test]
    fn chunks_of_drafts_parse_like_the_whole_text() {
        let top = ["```md", "```sh", "```", "", "a"];
        let list = ["- a", "  ```md", "  ```sh", "  ```", "", "```", "b"];
        for text in texts(&top, 6).iter().chain(&texts(&list, 5)) {
            for streaming in [false, true] {
                let mut cache = MarkdownCache::default();
                let parsed = cache.get(&ItemId::user("d"), text, streaming);
                let part = markup::github::parse_reply_part(text, streaming);
                assert_eq!(whole(&parsed), part.document.blocks, "{streaming} {text}");
            }
        }
    }

    #[test]
    fn a_streamed_draft_stays_whole() {
        let text = "Intro\n\n```markdown\nHi\n\n```sh\na\n```\n\nmore\n\n~~~md\nx\n~~~\n```\n\n\
                    Then\n\n```md\n```rs\nb\n```\n```\n\n- c\n\n  ```md\n  ```sh\n  d\n  ```\n  ```\n\nEnd";
        let id = ItemId::user("d");
        let mut cache = MarkdownCache::default();
        let done = cache.get(&id, text, false);
        let mut cache = MarkdownCache::default();
        let mut settled = 0;
        for (end, _) in text.char_indices() {
            let parsed = cache.get(&id, &text[..end], true);
            let part = markup::github::parse_reply_part(&text[..end], true);
            assert_eq!(whole(&parsed), part.document.blocks, "{:?}", &text[..end]);
            // What is settled is as it will be, and stays.
            let blocks = &parsed.settled;
            assert!(blocks.len() >= settled, "{:?}", &text[..end]);
            assert_eq!(blocks[..], done.settled[..blocks.len()]);
            settled = blocks.len();
        }
        assert_eq!(settled, 4);
        assert_eq!(cache.get(&id, text, false).settled, done.settled);
    }

    #[test]
    fn a_draft_left_open_is_read_again_when_the_reply_ends() {
        let text = "```markdown\n```sh\na\n```\n\nText";
        let id = ItemId::user("o");
        let mut cache = MarkdownCache::default();
        assert_eq!(whole(&cache.get(&id, text, true)).len(), 1);
        let done = cache.get(&id, text, false);
        assert_eq!(
            blocks_vec(&done.settled),
            markup::github::parse(text).blocks
        );
        assert_eq!(done.settled.len(), 2);
    }

    #[test]
    fn streaming_cache_incremental_parity_and_perf() {
        let mut full = String::new();
        for i in 0..120 {
            full.push_str(&format!(
                "Paragraph {i} with **bold**, `inline_code()`, and a [link](https://example.com/{i}) \
                 that describes how the streaming markdown cache behaves over a long reply.\n\n"
            ));
        }
        let id = ItemId::user("bench");
        let mut cache = MarkdownCache::default();
        let mut frames = 0usize;
        let mut pos = 0;
        while pos < full.len() {
            pos = (pos + 80).min(full.len());
            while !full.is_char_boundary(pos) {
                pos += 1;
            }
            let _ = cache.get(&id, &full[..pos], true);
            frames += 1;
        }
        let done = cache.get(&id, &full, false);
        assert_eq!(
            blocks_vec(&done.settled),
            markup::github::parse(&full).blocks
        );
        assert_eq!(frames, 238);
    }
}
