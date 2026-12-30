//! Renders the terminal into protocol rows and computes each client's
//! frames: a full frame on attach, resync or resize, then what changed
//! since the last frame that client got.
//!
//! OSC 8 hyperlinks get wire IDs from [`LinkIds`], which lives as long as
//! the terminal: an ID names one link for as long as it is on screen and is
//! never given to another, so a row keeps its identity while its links do. A
//! message carries the URI of every link its rows use, within
//! [`MAX_LINK_BYTES`]; links past the budget are dropped from their cells.
//! The budget is spent in screen order on the whole viewport, so every
//! client sees the same links whenever it attached.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use alacritty_terminal::grid::{Dimensions, Row as GridRow};
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::{Cell as TermCell, Flags, Hyperlink as TermHyperlink};
use alacritty_terminal::vte::ansi::{self, CursorShape as TermCursorShape};
use chasm_shim_protocol::{
    Cell, Color, Cursor, CursorShape, DefaultColors, Event, Features, Frame, Hyperlink, MAX_CELLS,
    Modes, NamedColor, Rgb, Row, RowShift, Width, packed,
};
use compact_str::CompactString;

use crate::vt::Core;

/// Most rows one `GetRows` answer carries.
pub const MAX_GET_ROWS: u32 = 1000;
/// Most combining characters a cell carries; more are dropped.
const MAX_COMBINING: usize = 10;
/// Longest URI, or OSC 8 ID, a link may have; cells with a longer one
/// carry no link.
pub const MAX_URI: usize = 4096;
/// Most bytes of link table one message carries, counting each entry's URI
/// and [`LINK_ENTRY_COST`].
pub const MAX_LINK_BYTES: usize = 1 << 18;
/// What a link table entry costs on the wire besides its URI, at most.
const LINK_ENTRY_COST: usize = 16;
/// Links [`LinkIds`] remembers beyond those on screen before it forgets
/// the ones that aren't.
const KEPT_LINKS: usize = 4096;

/// Wire IDs for the terminal's hyperlinks, kept across snapshots.
#[derive(Debug, Default)]
pub struct LinkIds {
    ids: HashMap<TermHyperlink, u32>,
    last: u32,
    /// Bumped when IDs run out and numbering starts over, which ends every
    /// client's frame stream.
    epoch: u64,
}

impl LinkIds {
    fn id(&mut self, link: &TermHyperlink) -> u32 {
        if let Some(&id) = self.ids.get(link) {
            return id;
        }
        self.last += 1;
        self.ids.insert(link.clone(), self.last);
        self.last
    }

    /// Makes room for a screen's worth of new IDs.
    fn reserve(&mut self) {
        if self.last > u32::MAX - MAX_CELLS as u32 {
            self.ids.clear();
            self.last = 0;
            self.epoch += 1;
        }
    }

    /// Forgets links off screen once there are many. A forgotten link that
    /// comes back gets a new ID.
    fn forget_unused(&mut self, used: &BTreeMap<u32, String>) {
        if self.ids.len() > used.len() + KEPT_LINKS {
            self.ids.retain(|_, id| used.contains_key(id));
        }
    }
}

/// The link table of one message, filled while its rows are rendered.
struct Links<F> {
    /// Each link's ID, `None` for a dropped one, by the address of its
    /// URI: the cells of one OSC 8 span share it, so they are looked up
    /// without hashing it. The held link keeps the address unique.
    by_addr: HashMap<usize, (TermHyperlink, Option<u32>)>,
    /// Each link's ID by value, for spans that repeat a link.
    seen: HashMap<TermHyperlink, Option<u32>>,
    table: BTreeMap<u32, String>,
    bytes: usize,
    assign: F,
}

impl<F: FnMut(&TermHyperlink) -> u32> Links<F> {
    fn new(assign: F) -> Self {
        Self {
            by_addr: HashMap::new(),
            seen: HashMap::new(),
            table: BTreeMap::new(),
            bytes: 0,
            assign,
        }
    }

    fn id(&mut self, link: TermHyperlink) -> Option<u32> {
        // Program output never sets an empty URI, which has no unique
        // address.
        if link.uri().is_empty() {
            return None;
        }
        let addr = link.uri().as_ptr() as usize;
        if let Some((_, id)) = self.by_addr.get(&addr) {
            return *id;
        }
        let id = if link.uri().len() > MAX_URI || link.id().len() > MAX_URI {
            None
        } else if let Some(&id) = self.seen.get(&link) {
            id
        } else {
            let cost = link.uri().len() + LINK_ENTRY_COST;
            let id = (self.bytes + cost <= MAX_LINK_BYTES).then(|| {
                self.bytes += cost;
                let id = (self.assign)(&link);
                self.table.insert(id, link.uri().to_owned());
                id
            });
            self.seen.insert(link.clone(), id);
            id
        };
        self.by_addr.insert(addr, (link, id));
        id
    }
}

/// What a [`Snapshot`] keeps between revisions: the wire IDs of links and
/// the rendering of each viewport row, by the content stamp it gave the
/// grid row. Lives as long as the terminal.
#[derive(Debug, Default)]
pub struct Renderer {
    links: LinkIds,
    /// The last stamp given out.
    last_stamp: u64,
    /// The last row identity given out.
    last_ident: u64,
    /// The last snapshot's rows, in screen order.
    rows: Vec<Rendered>,
    /// Scratch for the next snapshot's rows.
    next: Vec<Rendered>,
    /// Renderings no longer on screen, oldest first, reused once nothing
    /// else holds them.
    spare: VecDeque<Arc<Row>>,
    finder: Finder,
}

/// One rendered row and what it was rendered from.
#[derive(Clone, Debug)]
struct Rendered {
    stamp: u64,
    row: Arc<Row>,
    /// See [`Snapshot::idents`].
    ident: u64,
    /// The grid row has a link; its IDs depend on the rest of the screen.
    linked: bool,
}

impl Renderer {
    /// Bumped when link wire IDs start over.
    pub fn link_epoch(&self) -> u64 {
        self.links.epoch
    }

    fn retire(&mut self, row: Arc<Row>, lines: usize) {
        // Two screens' worth covers rows a writer still holds while the
        // next snapshot renders.
        while self.spare.len() >= 2 * lines + 8 {
            self.spare.pop_front();
        }
        self.spare.push_back(row);
    }
}

/// Finds rows of the last snapshot by stamp.
#[derive(Debug, Default)]
struct Finder {
    /// Tried first: after a scroll, each row follows the one before it.
    guess: usize,
    /// Every row's stamp, built once a stamp isn't found, as after a
    /// return from the alternate screen, where no row would be.
    index: HashMap<u64, usize>,
    indexed: bool,
}

impl Finder {
    fn find(&mut self, rows: &[Rendered], stamp: u64) -> Option<usize> {
        let at = match rows.get(self.guess) {
            Some(r) if r.stamp == stamp => self.guess,
            _ if self.indexed => *self.index.get(&stamp)?,
            _ => match rows.iter().position(|r| r.stamp == stamp) {
                Some(at) => at,
                None => {
                    self.index.clear();
                    let stamped = rows.iter().enumerate().filter(|(_, r)| r.stamp != 0);
                    self.index.extend(stamped.map(|(i, r)| (r.stamp, i)));
                    self.indexed = true;
                    return None;
                }
            },
        };
        self.guess = at + 1;
        Some(at)
    }
}

/// The terminal as of one revision, shared by every client's writer.
#[derive(Debug)]
pub struct Snapshot {
    pub rev: u64,
    pub size: (u16, u16),
    pub cursor: Cursor,
    pub alt_screen: bool,
    pub modes: Modes,
    /// Primary history, also on the alternate screen.
    pub history_len: u64,
    pub history_start: u64,
    pub history_gen: u64,
    pub rows: Vec<Arc<Row>>,
    /// Each row's identity: rows of any two snapshots of the terminal with
    /// the same identity are equal, links included. A row keeps it while
    /// it only moves, and an edit that leaves it as it was keeps it too.
    /// Never 0.
    pub idents: Vec<u64>,
    pub palette: BTreeMap<u8, Rgb>,
    pub default_colors: DefaultColors,
    /// The URI of every link `rows` use.
    pub links: BTreeMap<u32, String>,
    pub link_epoch: u64,
    pub title: String,
}

impl Snapshot {
    /// Renders the viewport. Only rows changed since the last snapshot,
    /// and rows with links, are rendered again; a row that only moved
    /// keeps its rendering.
    pub fn of(core: &mut Core) -> Self {
        let (rev, history_start, history_gen) =
            (core.rev(), core.history_start(), core.history_gen());
        let history_len = core.history_len();
        let title = core.title().to_owned();
        let (term, renderer) = core.term_and_renderer();
        renderer.links.reserve();
        let (cols, lines) = (term.grid().columns(), term.grid().screen_lines());
        let mut prev = std::mem::take(&mut renderer.rows);
        let mut next = std::mem::take(&mut renderer.next);
        next.clear();
        let mut table = BTreeMap::new();
        {
            let Renderer {
                links: link_ids,
                last_stamp,
                last_ident,
                spare,
                finder,
                ..
            } = renderer;
            let mut links = Links::new(|l: &TermHyperlink| link_ids.id(l));
            finder.guess = 0;
            finder.indexed = false;
            for i in 0..lines {
                let line = Line(i as i32);
                let grid_row = &term.grid()[line];
                let stamp = grid_row.stamp();
                let hit = (stamp != 0)
                    .then(|| finder.find(&prev, stamp))
                    .flatten()
                    .filter(|&at| !prev[at].linked && prev[at].row.cells.len() == cols);
                if let Some(at) = hit {
                    // Taken: it stays on screen, so it isn't retired.
                    next.push(prev[at].clone());
                    prev[at].stamp = 0;
                    continue;
                }
                // A row some writer still holds leaves the pool; that
                // writer's snapshot frees it.
                let mut row = loop {
                    match spare.pop_front() {
                        Some(mut row) => {
                            if Arc::get_mut(&mut row).is_some() {
                                break row;
                            }
                        }
                        None => {
                            break Arc::new(Row {
                                wrapped: false,
                                cells: Vec::with_capacity(cols),
                            });
                        }
                    }
                };
                let linked = render_row_into(
                    grid_row,
                    cols,
                    &mut links,
                    Arc::get_mut(&mut row).expect("unshared"),
                );
                let stamp = if stamp != 0 {
                    stamp
                } else {
                    *last_stamp += 1;
                    term.grid_mut()[line].set_stamp(*last_stamp);
                    *last_stamp
                };
                // Rewritten as it was, as a full-screen program redraws:
                // the row keeps the identity, and the rendering, it had
                // there.
                let (row, ident) = match prev.get(i) {
                    Some(old) if old.row == row => {
                        let kept = old.row.clone();
                        spare.push_back(row);
                        (kept, old.ident)
                    }
                    _ => {
                        *last_ident += 1;
                        (row, *last_ident)
                    }
                };
                next.push(Rendered {
                    stamp,
                    ident,
                    row,
                    linked,
                });
            }
            std::mem::swap(&mut table, &mut links.table);
        }
        renderer.links.forget_unused(&table);
        for old in prev.drain(..) {
            if old.stamp != 0 {
                renderer.retire(old.row, lines);
            }
        }
        let rows = next.iter().map(|r| r.row.clone()).collect();
        let idents = next.iter().map(|r| r.ident).collect();
        renderer.rows = next;
        renderer.next = prev;
        let term = core.term();
        let grid = term.grid();
        let style = term.cursor_style();
        let point = grid.cursor.point;
        let cursor = Cursor {
            col: point.column.0 as u16,
            row: point.line.0.max(0) as u16,
            shape: match style.shape {
                TermCursorShape::Underline => CursorShape::Underline,
                TermCursorShape::Beam => CursorShape::Beam,
                TermCursorShape::HollowBlock => CursorShape::HollowBlock,
                TermCursorShape::Block | TermCursorShape::Hidden => CursorShape::Block,
            },
            visible: term.mode().contains(TermMode::SHOW_CURSOR)
                && style.shape != TermCursorShape::Hidden,
            blinking: style.blinking,
        };
        let colors = term.colors();
        let rgb = |c: ansi::Rgb| Rgb {
            r: c.r,
            g: c.g,
            b: c.b,
        };
        let palette = (0..=255u8)
            .filter_map(|i| colors[usize::from(i)].map(|c| (i, rgb(c))))
            .collect();
        let default_colors = DefaultColors {
            fg: colors[ansi::NamedColor::Foreground].map(rgb),
            bg: colors[ansi::NamedColor::Background].map(rgb),
            cursor: colors[ansi::NamedColor::Cursor].map(rgb),
        };
        Self {
            rev,
            size: (cols as u16, lines as u16),
            cursor,
            alt_screen: term.mode().contains(TermMode::ALT_SCREEN),
            modes: modes(*term.mode()),
            history_len,
            history_start,
            history_gen,
            rows,
            idents,
            palette,
            default_colors,
            links: table,
            link_epoch: core.link_epoch(),
            title,
        }
    }
}

fn modes(mode: TermMode) -> Modes {
    const MODES: [(TermMode, u16); 10] = [
        (TermMode::MOUSE_REPORT_CLICK, Modes::MOUSE_CLICK),
        (TermMode::MOUSE_DRAG, Modes::MOUSE_DRAG),
        (TermMode::MOUSE_MOTION, Modes::MOUSE_MOTION),
        (TermMode::SGR_MOUSE, Modes::MOUSE_SGR),
        (TermMode::UTF8_MOUSE, Modes::MOUSE_UTF8),
        (TermMode::BRACKETED_PASTE, Modes::BRACKETED_PASTE),
        (TermMode::FOCUS_IN_OUT, Modes::FOCUS_REPORTING),
        (TermMode::APP_CURSOR, Modes::APP_CURSOR),
        (TermMode::APP_KEYPAD, Modes::APP_KEYPAD),
        (TermMode::ALTERNATE_SCROLL, Modes::ALTERNATE_SCROLL),
    ];
    Modes(
        MODES
            .iter()
            .filter(|(m, _)| mode.contains(*m))
            .fold(0, |acc, (_, bit)| acc | bit),
    )
}

/// The links `rows` use, from `table`.
fn links_of<'a>(
    rows: impl Iterator<Item = &'a Row>,
    table: &BTreeMap<u32, String>,
) -> Vec<Hyperlink> {
    if table.is_empty() {
        return Vec::new();
    }
    let used: BTreeMap<u32, &String> = rows
        .flat_map(|r| &r.cells)
        .filter_map(|c| c.link)
        .filter_map(|id| Some((id, table.get(&id)?)))
        .collect();
    used.into_iter()
        .map(|(id, uri)| Hyperlink {
            id,
            uri: uri.clone(),
        })
        .collect()
}

/// What one client was last sent.
#[derive(Default)]
pub struct ClientFrames {
    /// What the connection negotiated.
    features: Features,
    /// Frames sent on the connection, the last one's `rev`.
    rev: u64,
    sent: Option<Sent>,
    /// Rows of earlier frames, kept for their storage.
    spare_rows: Vec<Row>,
    /// A frame given for reuse when nothing needed sending.
    spare_frame: Option<Box<Frame>>,
    /// Scratch: the rows a frame carries, by index.
    changed: Vec<u16>,
    /// Scratch: what the client has in each row after a shift.
    shifted: Vec<u64>,
}

struct Sent {
    stream_gen: u64,
    size: (u16, u16),
    cursor: Cursor,
    alt_screen: bool,
    modes: Modes,
    history_len: u64,
    history_start: u64,
    history_gen: u64,
    idents: Vec<u64>,
    palette: BTreeMap<u8, Rgb>,
    default_colors: DefaultColors,
    link_epoch: u64,
    title: String,
}

impl ClientFrames {
    /// Frames for a connection that negotiated `features`.
    pub fn new(features: Features) -> Self {
        Self {
            features,
            ..Self::default()
        }
    }

    /// Forgets what was sent, so the next frame is full.
    pub fn resync(&mut self) {
        self.sent = None;
    }

    /// The frame that brings this client to `snap`, or `None` if it is
    /// there already. A full frame takes its `stream_gen` from `next_gen`.
    /// The caller sends the frame or drops the connection.
    pub fn frame(&mut self, snap: &Snapshot, next_gen: impl FnOnce() -> u64) -> Option<Frame> {
        self.frame_reusing(snap, next_gen, None).map(|f| *f)
    }

    /// Like [`ClientFrames::frame`], building the frame in `reuse`, a
    /// frame sent before, so its storage serves again.
    pub fn frame_reusing(
        &mut self,
        snap: &Snapshot,
        next_gen: impl FnOnce() -> u64,
        reuse: Option<Box<Frame>>,
    ) -> Option<Box<Frame>> {
        let full = match &self.sent {
            None => true,
            Some(sent) => {
                sent.size != snap.size
                    || sent.link_epoch != snap.link_epoch
                    || (!self.features.contains(Features::PALETTE_RESETS)
                        && sent.palette.keys().any(|k| !snap.palette.contains_key(k)))
            }
        };
        let mut reuse = reuse.or_else(|| self.spare_frame.take());
        let mut rows = reuse
            .as_mut()
            .map(|f| std::mem::take(&mut f.rows))
            .unwrap_or_default();
        let packing = self.features.contains(Features::PACKED_FRAMES);
        let mut packed = reuse
            .as_mut()
            .and_then(|f| f.packed.take())
            .unwrap_or_default();
        packed.clear();
        let mut shift = None;
        self.changed.clear();
        if full {
            self.changed.extend(0..snap.rows.len() as u16);
        } else {
            let sent = self.sent.as_ref().expect("not full");
            if packing {
                shift = find_shift(&sent.idents, &snap.idents);
            }
            if let Some(found) = shift {
                self.shifted.clone_from(&sent.idents);
                found.apply(&mut self.shifted);
                for r in found.exposed() {
                    // No row has identity 0.
                    self.shifted[usize::from(r)] = 0;
                }
                self.changed.extend(differing(&snap.idents, &self.shifted));
                // Exposed rows are sent even when they were as before.
                if self.changed.len() >= differing(&snap.idents, &sent.idents).count() {
                    shift = None;
                    self.changed.clear();
                }
            }
            if shift.is_none() {
                self.changed.extend(differing(&snap.idents, &sent.idents));
            }
        }
        let changed = self
            .changed
            .iter()
            .map(|&i| (i, &*snap.rows[usize::from(i)]));
        if packing {
            fill_rows(&mut rows, &mut self.spare_rows, std::iter::empty());
            packed::pack_rows(changed, &mut packed);
        } else {
            fill_rows(&mut rows, &mut self.spare_rows, changed);
        }
        let packed = (!self.changed.is_empty() && packing).then_some(packed);
        let frame = if full {
            Frame {
                stream_gen: next_gen(),
                rev: self.rev + 1,
                full: true,
                size: snap.size,
                cursor: snap.cursor,
                alt_screen: snap.alt_screen,
                history_len: snap.history_len,
                rows,
                palette: Some(snap.palette.iter().map(|(&i, &c)| (i, c)).collect()),
                title: Some(snap.title.clone()),
                history_start: snap.history_start,
                history_gen: Some(snap.history_gen),
                modes: Some(snap.modes),
                palette_resets: Vec::new(),
                default_colors: Some(snap.default_colors),
                links: snap
                    .links
                    .iter()
                    .map(|(&id, uri)| Hyperlink {
                        id,
                        uri: uri.clone(),
                    })
                    .collect(),
                shift: None,
                packed,
            }
        } else {
            let sent = self.sent.as_ref().expect("checked above");
            let palette: Vec<(u8, Rgb)> = snap
                .palette
                .iter()
                .filter(|(i, c)| sent.palette.get(i) != Some(c))
                .map(|(&i, &c)| (i, c))
                .collect();
            let palette_resets: Vec<u8> = sent
                .palette
                .keys()
                .filter(|k| !snap.palette.contains_key(k))
                .copied()
                .collect();
            let title = (snap.title != sent.title).then(|| snap.title.clone());
            let modes = (snap.modes != sent.modes).then_some(snap.modes);
            let default_colors =
                (snap.default_colors != sent.default_colors).then_some(snap.default_colors);
            let history_gen = (snap.history_gen != sent.history_gen).then_some(snap.history_gen);
            if self.changed.is_empty()
                && palette.is_empty()
                && palette_resets.is_empty()
                && title.is_none()
                && modes.is_none()
                && default_colors.is_none()
                && history_gen.is_none()
                && snap.cursor == sent.cursor
                && snap.alt_screen == sent.alt_screen
                && snap.history_len == sent.history_len
                && snap.history_start == sent.history_start
            {
                if let Some(mut frame) = reuse {
                    frame.rows = rows;
                    frame.packed = packed;
                    self.spare_frame = Some(frame);
                }
                return None;
            }
            Frame {
                stream_gen: sent.stream_gen,
                rev: self.rev + 1,
                full: false,
                size: snap.size,
                cursor: snap.cursor,
                alt_screen: snap.alt_screen,
                history_len: snap.history_len,
                links: links_of(
                    self.changed.iter().map(|&i| &*snap.rows[usize::from(i)]),
                    &snap.links,
                ),
                rows,
                palette: (!palette.is_empty()).then_some(palette),
                title,
                history_start: snap.history_start,
                history_gen,
                modes,
                palette_resets,
                default_colors,
                shift,
                packed,
            }
        };
        self.rev = frame.rev;
        match &mut self.sent {
            Some(sent) => {
                sent.stream_gen = frame.stream_gen;
                sent.size = snap.size;
                sent.cursor = snap.cursor;
                sent.alt_screen = snap.alt_screen;
                sent.modes = snap.modes;
                sent.history_len = snap.history_len;
                sent.history_start = snap.history_start;
                sent.history_gen = snap.history_gen;
                sent.idents.clone_from(&snap.idents);
                sent.palette.clone_from(&snap.palette);
                sent.default_colors = snap.default_colors;
                sent.link_epoch = snap.link_epoch;
                sent.title.clone_from(&snap.title);
            }
            None => {
                self.sent = Some(Sent {
                    stream_gen: frame.stream_gen,
                    size: snap.size,
                    cursor: snap.cursor,
                    alt_screen: snap.alt_screen,
                    modes: snap.modes,
                    history_len: snap.history_len,
                    history_start: snap.history_start,
                    history_gen: snap.history_gen,
                    idents: snap.idents.clone(),
                    palette: snap.palette.clone(),
                    default_colors: snap.default_colors,
                    link_epoch: snap.link_epoch,
                    title: snap.title.clone(),
                });
            }
        }
        match reuse {
            Some(mut boxed) => {
                *boxed = frame;
                Some(boxed)
            }
            None => Some(Box::new(frame)),
        }
    }
}

/// The indices of rows whose identities differ.
fn differing<'a>(new: &'a [u64], old: &'a [u64]) -> impl Iterator<Item = u16> + 'a {
    (0..)
        .zip(new.iter().zip(old))
        .filter(|(_, (new, old))| new != old)
        .map(|(i, _)| i)
}

/// Changed rows `find_shift` looks up among the old ones, so a redraw
/// that keeps no row costs a few passes over the screen, not one a row. A
/// scroll's first changed row is moved, or new above a moved one, as when a
/// status line changes with the region under it.
const SHIFT_PROBES: usize = 4;

/// A shift that brings rows of `old` to where they are in `new`, found
/// from the first row that moved and the run of rows around it that moved
/// as far, if that run has more than one row out of place.
fn find_shift(old: &[u64], new: &[u64]) -> Option<RowShift> {
    let n = old.len().min(new.len());
    let (i, j) = (0..n)
        .filter(|&i| new[i] != old[i])
        .take(SHIFT_PROBES)
        .find_map(|i| Some((i, old.iter().position(|&o| o == new[i])?)))?;
    let d = j as isize - i as isize;
    let at = |k: usize| -> bool {
        let from = k as isize + d;
        from >= 0 && (from as usize) < n && new[k] == old[from as usize]
    };
    let (mut lo, mut hi) = (i, i + 1);
    while lo > 0 && at(lo - 1) {
        lo -= 1;
    }
    while hi < n && at(hi) {
        hi += 1;
    }
    // Rows already in place need no shift; moving them would cost one.
    let run = (lo..hi).filter(|&k| new[k] != old[k]).count();
    if run < 2 {
        return None;
    }
    let (top, bottom) = if d > 0 {
        (lo, hi + d as usize)
    } else {
        (lo - d.unsigned_abs(), hi)
    };
    Some(RowShift {
        top: top as u16,
        bottom: bottom as u16,
        delta: i16::try_from(d).ok()?,
    })
}

/// Fills `dst` with copies of `src`'s rows, in the storage of rows it
/// already has or of `spare` ones; rows left over go to `spare`.
fn fill_rows<'a>(
    dst: &mut Vec<(u16, Row)>,
    spare: &mut Vec<Row>,
    src: impl Iterator<Item = (u16, &'a Row)>,
) {
    let mut n = 0;
    for (i, row) in src {
        if n == dst.len() {
            let slot = spare.pop().unwrap_or(Row {
                wrapped: false,
                cells: Vec::new(),
            });
            dst.push((i, slot));
        }
        let (at, slot) = &mut dst[n];
        *at = i;
        slot.wrapped = row.wrapped;
        slot.cells.clone_from(&row.cells);
        n += 1;
    }
    spare.extend(dst.drain(n..).map(|(_, r)| r));
}

/// Answers `GetRows`: primary screen lines by absolute number, from the
/// oldest scrollback line through the viewport, with link IDs of the page's
/// own. While the alternate screen is active, the primary viewport is
/// hidden and only its scrollback is served; the alternate screen's rows
/// never are.
pub fn get_rows(core: &Core, from_abs_line: u64, count: u32) -> Event {
    let grid = core.primary_grid();
    let start = core.history_start();
    let history = core.history_len();
    let alt = core.mode().contains(TermMode::ALT_SCREEN);
    let end = start + history + if alt { 0 } else { grid.screen_lines() as u64 };
    let cols = grid.columns();
    let count = count.min(MAX_GET_ROWS).min((MAX_CELLS / cols) as u32);
    let from = from_abs_line.clamp(start, end);
    let to = from.saturating_add(u64::from(count)).min(end);
    let mut next_id = 0;
    let mut links = Links::new(|_: &TermHyperlink| {
        next_id += 1;
        next_id
    });
    let mut scratch = Vec::new();
    let rows = (from..to)
        .map(|abs| {
            core.with_primary_row(abs, &mut scratch, |cells| render_cells(cells, &mut links))
        })
        .collect();
    Event::Rows {
        from_abs_line: from,
        evicted_before: start,
        rows,
        history_gen: Some(core.history_gen()),
        links: links
            .table
            .into_iter()
            .map(|(id, uri)| Hyperlink { id, uri })
            .collect(),
    }
}

fn render_cells<F: FnMut(&TermHyperlink) -> u32>(cells: &[TermCell], links: &mut Links<F>) -> Row {
    let mut out = Row {
        wrapped: false,
        cells: Vec::with_capacity(cells.len()),
    };
    render_cells_into(cells, links, &mut out);
    out
}

#[cfg(test)]
fn render_row<F: FnMut(&TermHyperlink) -> u32>(
    row: &GridRow<TermCell>,
    cols: usize,
    links: &mut Links<F>,
) -> Row {
    render_cells(&row[..Column(cols)], links)
}

/// Renders `row` into `out`, reusing its cells' storage. Returns whether
/// the row has a link, kept or dropped.
fn render_row_into<F: FnMut(&TermHyperlink) -> u32>(
    row: &GridRow<TermCell>,
    cols: usize,
    links: &mut Links<F>,
    out: &mut Row,
) -> bool {
    render_cells_into(&row[..Column(cols)], links, out)
}

fn render_cells_into<F: FnMut(&TermHyperlink) -> u32>(
    cells: &[TermCell],
    links: &mut Links<F>,
    out: &mut Row,
) -> bool {
    out.cells.clear();
    let mut linked = false;
    let mut last: Option<&TermCell> = None;
    for cell in cells {
        // A run of equal cells, like the blanks after a line's text, renders
        // as its first. Only cells without extras, so links are still
        // looked up per cell.
        if cell.extra.is_none()
            && let Some(prev) = last
            && prev == cell
        {
            let copy = out.cells.last().expect("rendered").clone();
            out.cells.push(copy);
            continue;
        }
        linked |= cell.extra.is_some() && cell.hyperlink().is_some();
        out.cells.push(render_cell(cell, links));
        last = Some(cell);
    }
    out.wrapped = cells
        .last()
        .is_some_and(|c| c.flags.contains(Flags::WRAPLINE));
    linked
}

fn render_cell<F: FnMut(&TermHyperlink) -> u32>(cell: &TermCell, links: &mut Links<F>) -> Cell {
    let flags = cell.flags;
    // The padding before a wide character that didn't fit is not part of
    // its link; the second column of one is.
    let link = if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) || cell.extra.is_none() {
        None
    } else {
        cell.hyperlink().and_then(|l| links.id(l))
    };
    let (width, text) = if flags.contains(Flags::WIDE_CHAR_SPACER) {
        (Width::Spacer, CompactString::const_new(""))
    } else if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        (Width::Single, CompactString::const_new(" "))
    } else {
        let mut text = CompactString::from(&*cell.c.encode_utf8(&mut [0; 4]));
        if let Some(combining) = cell.zerowidth() {
            text.extend(combining.iter().take(MAX_COMBINING));
        }
        let width = if flags.contains(Flags::WIDE_CHAR) {
            Width::Wide
        } else {
            Width::Single
        };
        (width, text)
    };
    const FLAGS: [(Flags, u16); 11] = [
        (Flags::BOLD, Cell::FLAG_BOLD),
        (Flags::DIM, Cell::FLAG_DIM),
        (Flags::ITALIC, Cell::FLAG_ITALIC),
        (Flags::UNDERLINE, Cell::FLAG_UNDERLINE),
        (Flags::DOUBLE_UNDERLINE, Cell::FLAG_DOUBLE_UNDERLINE),
        (Flags::UNDERCURL, Cell::FLAG_UNDERCURL),
        (Flags::DOTTED_UNDERLINE, Cell::FLAG_DOTTED_UNDERLINE),
        (Flags::DASHED_UNDERLINE, Cell::FLAG_DASHED_UNDERLINE),
        (Flags::INVERSE, Cell::FLAG_INVERSE),
        (Flags::HIDDEN, Cell::FLAG_HIDDEN),
        (Flags::STRIKEOUT, Cell::FLAG_STRIKEOUT),
    ];
    let mut bits = if flags.is_empty() {
        0
    } else {
        FLAGS
            .iter()
            .filter(|(f, _)| flags.contains(*f))
            .fold(0, |acc, (_, bit)| acc | bit)
    };
    if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        bits |= Cell::FLAG_WRAP_PADDING;
    }
    Cell {
        text,
        width,
        fg: color(cell.fg),
        bg: color(cell.bg),
        underline: cell.underline_color().map(color),
        flags: bits,
        link,
    }
}

fn color(color: ansi::Color) -> Color {
    use ansi::NamedColor as N;
    match color {
        ansi::Color::Spec(c) => Color::Rgb(Rgb {
            r: c.r,
            g: c.g,
            b: c.b,
        }),
        ansi::Color::Indexed(i) => Color::Indexed(i),
        ansi::Color::Named(n) if (n as usize) < 16 => Color::Indexed(n as u8),
        ansi::Color::Named(n) => Color::Named(match n {
            N::Background => NamedColor::Background,
            N::Cursor => NamedColor::Cursor,
            N::BrightForeground => NamedColor::BrightForeground,
            N::DimForeground => NamedColor::DimForeground,
            N::DimBlack => NamedColor::DimBlack,
            N::DimRed => NamedColor::DimRed,
            N::DimGreen => NamedColor::DimGreen,
            N::DimYellow => NamedColor::DimYellow,
            N::DimBlue => NamedColor::DimBlue,
            N::DimMagenta => NamedColor::DimMagenta,
            N::DimCyan => NamedColor::DimCyan,
            N::DimWhite => NamedColor::DimWhite,
            _ => NamedColor::Foreground,
        }),
    }
}

#[cfg(test)]
mod tests {
    use chasm_shim_protocol::{Gated, InputEvent, Key, Mods, Screen};

    use super::*;
    use crate::encode::encode;
    use crate::vt::Output;

    /// SplitMix64, so runs replay from their seed without a dependency.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }

        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len() as u64) as usize]
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        Bytes(Vec<u8>),
        Resize(u16, u16),
    }

    fn op(rng: &mut Rng) -> Op {
        let n = |rng: &mut Rng, max| 1 + rng.below(max);
        let s = match rng.below(19) {
            0..=2 => rng
                .pick(&[
                    "hello ",
                    "wörld",
                    "世界",
                    "e\u{301}",
                    "abcdefghij",
                    "x",
                    "  ",
                ])
                .to_owned(),
            3 => rng.pick(&["\r\n", "\n", "\r", "\t", "\x08"]).to_owned(),
            4 => "\n".repeat(n(rng, 30) as usize),
            5 => format!("\x1b[{};{}H", n(rng, 30), n(rng, 90)),
            6 => rng
                .pick(&["\x1b[J", "\x1b[2J", "\x1b[K", "\x1b[1K", "\x1b[3J"])
                .to_owned(),
            7 => format!(
                "\x1b[{}{}",
                n(rng, 4),
                rng.pick(&["L", "M", "@", "P", "S", "T", "X"])
            ),
            8 => match rng.below(5) {
                0 => format!("\x1b[38;5;{}m", rng.below(256)),
                1 => format!("\x1b[48;2;{};{};{}m", rng.below(256), rng.below(256), 7),
                2 => "\x1b[4:3;58;5;9m".to_owned(),
                _ => rng
                    .pick(&["\x1b[0m", "\x1b[1;31m", "\x1b[7;2m", "\x1b[3;9m"])
                    .to_owned(),
            },
            9 => format!("\x1b[{};{}r", n(rng, 5), 5 + n(rng, 25)),
            10 => rng
                .pick(&[
                    "\x1b[r", "\x1bD", "\x1bM", "\x1bE", "\x1b7", "\x1b8", "\x1b[s", "\x1b[u",
                    "\x1bc",
                ])
                .to_owned(),
            11 => rng
                .pick(&[
                    "\x1b[?1049h",
                    "\x1b[?1049l",
                    "\x1b[?47h",
                    "\x1b[?47l",
                    "\x1b[?1047h",
                    "\x1b[?1047l",
                    "\x1b[?2026h",
                    "\x1b[?2026l",
                ])
                .to_owned(),
            12 => match rng.below(3) {
                0 => format!("\x1b[>{}u", rng.below(32)),
                1 => format!("\x1b[<{}u", n(rng, 2)),
                _ => format!("\x1b[={};{}u", rng.below(32), n(rng, 3)),
            },
            13 => match rng.below(4) {
                0 => format!(
                    "\x1b]4;{};rgb:{:02x}/22/33\x07",
                    rng.below(256),
                    rng.below(256)
                ),
                1 => format!("\x1b]104;{}\x07", rng.below(256)),
                2 => "\x1b]104\x07".to_owned(),
                _ => format!("\x1b]0;title {}\x07", rng.below(5)),
            },
            14 => rng
                .pick(&[
                    "\x1b[?25l",
                    "\x1b[?25h",
                    "\x1b[5 q",
                    "\x1b[2 q",
                    "\x1b[?1h",
                    "\x1b[?1l",
                    "\x1b[?2004h",
                    "\x1b[?7l",
                    "\x1b[?7h",
                    "\x1b[?6h",
                    "\x1b[?6l",
                ])
                .to_owned(),
            15 => rng
                .pick(&[
                    "\x1b[?1000h",
                    "\x1b[?1000l",
                    "\x1b[?1002h",
                    "\x1b[?1003h",
                    "\x1b[?1005h",
                    "\x1b[?1006h",
                    "\x1b[?1006l",
                    "\x1b[?1004h",
                    "\x1b[?1004l",
                    "\x1b[?1007l",
                    "\x1b[?1007h",
                    "\x1b[?2004l",
                    "\x1b=",
                    "\x1b>",
                ])
                .to_owned(),
            16 => match rng.below(3) {
                0 => format!(
                    "\x1b]{};#{:02x}{:02x}{:02x}\x07",
                    rng.pick(&["10", "11", "12"]),
                    rng.below(256),
                    rng.below(256),
                    rng.below(256)
                ),
                1 => "\x1b]10;#010203;#040506;#070809\x07".to_owned(),
                _ => rng
                    .pick(&["\x1b]110\x07", "\x1b]111\x07", "\x1b]112\x07"])
                    .to_owned(),
            },
            17 => rng
                .pick(&[
                    "\x1b]8;;https://a.example/1\x07",
                    "\x1b]8;;https://a.example/2\x1b\\",
                    "\x1b]8;id=x;https://a.example/1\x07",
                    "\x1b]8;id=x;https://b.example/\x07",
                    "\x1b]8;;\x07",
                    "\x1b]8;;\x07",
                ])
                .to_owned(),
            _ => return Op::Resize(2 + rng.below(90) as u16, 1 + rng.below(30) as u16),
        };
        Op::Bytes(s.into_bytes())
    }

    /// A client fed through [`ClientFrames`], like a writer thread does.
    struct Client {
        features: Features,
        frames: ClientFrames,
        screen: Option<Screen>,
        /// Every row identity seen, with its row.
        idents: HashMap<u64, Arc<Row>>,
    }

    impl Client {
        fn new(features: Features) -> Self {
            Self {
                features,
                frames: ClientFrames::new(features),
                screen: None,
                idents: HashMap::new(),
            }
        }

        fn flush(&mut self, core: &mut Core, next_gen: &mut u64) {
            let snap = Snapshot::of(core);
            check_snapshot(core, &snap);
            for (ident, row) in snap.idents.iter().zip(&snap.rows) {
                let first = self.idents.entry(*ident).or_insert_with(|| row.clone());
                assert_eq!(first, row, "identity {ident} names two rows");
            }
            let Some(frame) = self.frames.frame(&snap, || {
                *next_gen += 1;
                *next_gen
            }) else {
                return;
            };
            assert!(
                self.features.contains(Features::PACKED_FRAMES) || frame.packed.is_none(),
                "{frame:?}"
            );
            let sent = Event::Frame(Box::new(frame));
            assert!(self.features.contains(sent.required_features()), "{sent:?}");
            let mut wire = Vec::new();
            chasm_shim_protocol::write_msg(&mut wire, &sent).unwrap();
            let Some(Event::Frame(frame)) =
                chasm_shim_protocol::read_msg(&mut wire.as_slice()).unwrap()
            else {
                unreachable!()
            };
            check_frame(&frame, self.features);
            match &mut self.screen {
                Some(screen) => screen.apply(&frame).expect("frame follows the last one"),
                None => self.screen = Some(Screen::from_full(&frame).expect("first frame is full")),
            }
        }

        /// The screen without the per-connection counters.
        fn state(&self) -> Screen {
            let mut screen = self.screen.clone().expect("attached");
            screen.stream_gen = 0;
            screen.rev = 0;
            screen
        }
    }

    /// Checks an incremental snapshot against rendering every row afresh,
    /// so a stale cached row can't hide behind clients that all got it.
    fn check_snapshot(core: &mut Core, snap: &Snapshot) {
        let (term, renderer) = core.term_and_renderer();
        let link_ids = &mut renderer.links;
        let mut links = Links::new(|l: &TermHyperlink| link_ids.id(l));
        let grid = term.grid();
        let fresh: Vec<Row> = (0..grid.screen_lines())
            .map(|i| render_row(&grid[Line(i as i32)], grid.columns(), &mut links))
            .collect();
        for (i, (cached, fresh)) in snap.rows.iter().zip(&fresh).enumerate() {
            assert_eq!(**cached, *fresh, "row {i} is stale");
        }
        assert_eq!(snap.rows.len(), fresh.len());
        assert_eq!(snap.links, links.table);
        assert_eq!(snap.idents.len(), snap.rows.len());
        assert!(!snap.idents.contains(&0));
    }

    /// Checks what every frame must satisfy: it is sendable on the
    /// connection, and its link table is exactly the links its rows use.
    fn check_frame(frame: &Frame, features: Features) {
        let event = Event::Frame(Box::new(frame.clone()));
        assert!(features.contains(event.required_features()), "{frame:?}");
        let used: BTreeMap<u32, ()> = frame
            .rows
            .iter()
            .flat_map(|(_, r)| &r.cells)
            .filter_map(|c| Some((c.link?, ())))
            .collect();
        let table: Vec<u32> = frame.links.iter().map(|l| l.id).collect();
        assert_eq!(used.into_keys().collect::<Vec<_>>(), table);
    }

    /// `screen` with link IDs numbered in screen order, so screens of two
    /// terminals compare by which cells share a link and its URI. Every
    /// link the screen holds must be in use.
    fn canonical(mut screen: Screen) -> Screen {
        let mut ids = BTreeMap::new();
        let mut links = BTreeMap::new();
        for cell in screen.rows.iter_mut().flat_map(|r| &mut r.cells) {
            if let Some(id) = cell.link {
                let uri = screen.links.get(&id).expect("link resolves");
                let next = ids.len() as u32 + 1;
                let canon = *ids.entry(id).or_insert(next);
                links.insert(canon, uri.clone());
                cell.link = Some(canon);
            }
        }
        assert_eq!(links.len(), screen.links.len(), "unused links held");
        screen.links = links;
        screen
    }

    /// Asserts two screens are equal, naming what differs.
    fn assert_same(x: &Screen, y: &Screen, ctx: &str) {
        if x == y {
            return;
        }
        let mut diffs = Vec::new();
        macro_rules! field {
            ($($f:ident),*) => {$(
                if x.$f != y.$f {
                    diffs.push(format!("{}: {:?} != {:?}", stringify!($f), x.$f, y.$f));
                }
            )*};
        }
        field!(
            size,
            cursor,
            alt_screen,
            history_len,
            history_start,
            history_gen,
            modes,
            palette,
            default_colors,
            links,
            title
        );
        for (i, (r1, r2)) in x.rows.iter().zip(&y.rows).enumerate() {
            if r1 != r2 {
                let detail = if x.row_text(i) == y.row_text(i) {
                    format!("{r1:?}\n  vs {r2:?}")
                } else {
                    format!("{:?} != {:?}", x.row_text(i), y.row_text(i))
                };
                diffs.push(format!("row {i}: {detail}"));
            }
        }
        panic!("{ctx}:\n{}", diffs.join("\n"));
    }

    fn apply(core: &mut Core, op: &Op) {
        match op {
            Op::Bytes(b) => core.feed(b, &mut Vec::<Output>::new()),
            Op::Resize(c, r) => core.resize(*c, *r, &mut Vec::new()),
        }
    }

    /// Keys whose bytes depend on the cursor and kitty keyboard modes.
    fn probe(core: &Core) -> Vec<Vec<u8>> {
        let key =
            |key, mods, text: Option<&str>| InputEvent::key(key, Mods(mods), text.map(Into::into));
        [
            key(Key::Escape, 0, None),
            key(Key::Char("a".into()), 0, Some("a")),
            key(Key::Char("a".into()), Mods::CTRL, None),
            key(Key::Enter, Mods::SHIFT, None),
            key(Key::Up, 0, None),
        ]
        .iter()
        .map(|e| encode(e, core.mode()))
        .collect()
    }

    fn run(seed: u64) {
        let mut rng = Rng(seed);
        let len = 50 + rng.below(250) as usize;
        let ops: Vec<Op> = (0..len).map(|_| op(&mut rng)).collect();
        let cut = rng.below(len as u64 + 1) as usize;
        let mut next_gen = 0;
        // One client of each pair takes palette resets in deltas, the
        // other gets full frames for them.
        // Packed frames for one, both or neither.
        let (a_features, b_features) = if seed.is_multiple_of(2) {
            (Features::PALETTE_RESETS, Features::EMPTY)
        } else {
            (Features::EMPTY, Features::PALETTE_RESETS)
        };
        let packed = |on: bool| {
            if on {
                Features::PACKED_FRAMES
            } else {
                Features::EMPTY
            }
        };
        let a_features = Features(a_features.0 | packed(seed % 4 < 2).0);
        let b_features = Features(b_features.0 | packed(seed % 4 == 1 || seed % 4 == 2).0);

        // Uninterrupted: client A watches from the start, resyncing now and
        // then.
        let mut whole = Core::new(80, 24);
        let mut a = Client::new(a_features);
        a.flush(&mut whole, &mut next_gen);
        for op in &ops {
            apply(&mut whole, op);
            if rng.chance(3) {
                a.frames.resync();
            }
            if rng.chance(40) {
                a.flush(&mut whole, &mut next_gen);
            }
        }
        a.flush(&mut whole, &mut next_gen);

        // Interrupted: the same output in other chunks, with client B
        // attaching after the prefix.
        let mut split = Core::new(80, 24);
        let mut b = Client::new(b_features);
        let mut pending: Vec<u8> = Vec::new();
        let feed_split = |core: &mut Core, bytes: &mut Vec<u8>, rng: &mut Rng| {
            while !bytes.is_empty() {
                let n = (1 + rng.below(bytes.len() as u64)) as usize;
                core.feed(&bytes[..n], &mut Vec::new());
                bytes.drain(..n);
            }
        };
        for (i, op) in ops.iter().enumerate() {
            if i == cut {
                feed_split(&mut split, &mut pending, &mut rng);
                b.flush(&mut split, &mut next_gen);
            }
            match op {
                Op::Bytes(bytes) => pending.extend(bytes),
                Op::Resize(..) => {
                    feed_split(&mut split, &mut pending, &mut rng);
                    apply(&mut split, op);
                }
            }
            if i >= cut && rng.chance(30) {
                feed_split(&mut split, &mut pending, &mut rng);
                b.flush(&mut split, &mut next_gen);
            }
        }
        feed_split(&mut split, &mut pending, &mut rng);
        b.flush(&mut split, &mut next_gen);

        let mut fresh = Client::new(a_features);
        fresh.flush(&mut whole, &mut next_gen);
        let ctx = format!("seed {seed}, cut {cut} of {len}");
        assert_same(
            &a.state(),
            &fresh.state(),
            &format!("deltas drifted: {ctx}"),
        );
        let mut fresh_b = Client::new(b_features);
        fresh_b.flush(&mut split, &mut next_gen);
        assert_same(
            &b.state(),
            &fresh_b.state(),
            &format!("b's deltas drifted: {ctx}"),
        );
        assert_same(&canonical(a.state()), &canonical(b.state()), &ctx);
        assert_eq!(whole.mode(), split.mode(), "{ctx}");
        assert_eq!(probe(&whole), probe(&split), "{ctx}");
        let all = |core: &Core| get_rows(core, 0, MAX_GET_ROWS);
        assert_eq!(all(&whole), all(&split), "{ctx}");
    }

    #[test]
    fn continuation_matches_an_uninterrupted_run() {
        let seeds: Vec<u64> = match std::env::var("CHASM_PROP_SEED") {
            Ok(seed) => vec![seed.parse().expect("CHASM_PROP_SEED is a number")],
            Err(_) => (0..100).collect(),
        };
        for seed in seeds {
            run(seed);
        }
    }

    #[test]
    fn padding_before_a_wrapped_wide_grapheme_is_marked() {
        let mut core = Core::new(5, 3);
        core.feed("abcd中".as_bytes(), &mut Vec::new());
        let mut frames = ClientFrames::new(Features::EMPTY);
        let full = frames.frame(&Snapshot::of(&mut core), || 1).unwrap();
        let row = |i: u16| &full.rows.iter().find(|(n, _)| *n == i).unwrap().1;
        let pad = &row(0).cells[4];
        assert!(row(0).wrapped);
        assert_ne!(pad.flags & Cell::FLAG_WRAP_PADDING, 0);
        assert_eq!(row(1).cells[0].text, "中");
        assert_eq!(row(0).cells[3].flags & Cell::FLAG_WRAP_PADDING, 0);
    }

    #[test]
    fn resize_and_resync_send_full_frames_with_new_generations() {
        let mut core = Core::new(20, 5);
        let mut gen_ = 0;
        let mut client = Client::new(Features::EMPTY);
        client.flush(&mut core, &mut gen_);
        core.feed(b"hi", &mut Vec::new());
        let snap = Snapshot::of(&mut core);
        let delta = client.frames.frame(&snap, || unreachable!()).unwrap();
        assert!(!delta.full);
        assert_eq!(delta.rows.len(), 1);
        assert!(client.frames.frame(&snap, || unreachable!()).is_none());
        core.resize(30, 6, &mut Vec::new());
        let full = client.frames.frame(&Snapshot::of(&mut core), || 7).unwrap();
        assert!(full.full && full.stream_gen == 7 && full.size == (30, 6));
        client.frames.resync();
        let full = client.frames.frame(&Snapshot::of(&mut core), || 8).unwrap();
        assert!(full.full && full.stream_gen == 8);
    }

    /// A page's rows as text, its first line, its generation and its links.
    fn page(event: Event) -> (Vec<String>, u64, Option<u64>, Vec<Hyperlink>, Vec<Row>) {
        let Event::Rows {
            from_abs_line,
            rows,
            history_gen,
            links,
            ..
        } = event
        else {
            panic!("{event:?}");
        };
        let text = rows
            .iter()
            .map(|r| {
                let s: String = r.cells.iter().map(|c| c.text.as_str()).collect();
                s.trim_end().to_owned()
            })
            .collect();
        (text, from_abs_line, history_gen, links, rows)
    }

    /// Primary scrollback stays pageable, links and soft wraps included,
    /// while the alternate screen is live; pages never show the alternate
    /// screen or the hidden primary viewport. Resizes renumber it under a
    /// new generation; alternate-screen output, `CSI 3 J` there and leaving
    /// keep the generation.
    #[test]
    fn primary_history_is_paged_on_the_alternate_screen() {
        let feed = |core: &mut Core, b: &[u8]| core.feed(b, &mut Vec::new());
        let mut core = Core::new(10, 3);
        for n in 0..10 {
            let line = if n == 4 {
                "\x1b]8;;https://e.example/4\x07L4\x1b]8;;\x07\r\n".to_owned()
            } else {
                format!("L{n}\r\n")
            };
            feed(&mut core, line.as_bytes());
        }
        // The long line wraps; `end` and the cursor row push it into history.
        feed(&mut core, b"0123456789abc\r\nend\r\n");
        let primary: Vec<String> = (0..10)
            .map(|n| format!("L{n}"))
            .chain(["0123456789".to_owned()])
            .collect();
        feed(&mut core, b"\x1b[?1049h\x1b[HALT1\r\nALT2");

        let snap = Snapshot::of(&mut core);
        assert!(snap.alt_screen);
        assert_eq!((snap.history_start, snap.history_len), (0, 11));
        let (text, from, gen1, links, rows) = page(get_rows(&core, 0, 1000));
        assert_eq!((text, from, gen1), (primary.clone(), 0, Some(1)));
        assert!(rows[10].wrapped && !rows[9].wrapped);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].uri, "https://e.example/4");
        assert_eq!(rows[4].cells[0].link, Some(links[0].id));
        // Past the scrollback: nothing, neither `abc`/`end` nor `ALT`.
        let (text, from, ..) = page(get_rows(&core, 11, 1000));
        assert_eq!((text.len(), from), (0, 11));

        // The program keeps drawing; history is unchanged.
        feed(&mut core, b"\x1b[HALT3\x1b[3J");
        assert_eq!(page(get_rows(&core, 0, 1000)).0, primary);
        assert_eq!(core.history_gen(), 1);

        // Resizing reflows the primary history under new numbers, past every
        // old one, twice in a row.
        let mut old_end = 11 + 3;
        for (i, cols) in [(2, 5), (3, 10)] {
            core.resize(cols, 3, &mut Vec::new());
            let snap = Snapshot::of(&mut core);
            assert_eq!(snap.history_gen, i);
            assert!(
                snap.history_start >= old_end,
                "{} < {old_end}",
                snap.history_start
            );
            let (text, from, gen_, ..) = page(get_rows(&core, 0, 1000));
            assert_eq!((from, gen_), (snap.history_start, Some(i)));
            assert!(!text.iter().any(|r| r.contains("ALT")), "{text:?}");
            let long: &[&str] = if cols == 5 {
                &["01234", "56789"]
            } else {
                &["0123456789"]
            };
            let at = text.iter().position(|r| r == long[0]).expect("reflowed");
            assert_eq!(&text[at..at + long.len()], long, "{text:?}");
            old_end = snap.history_start + snap.history_len + 3;
        }

        // Leaving shows the primary viewport again, in the same generation.
        feed(&mut core, b"\x1b[?1049l");
        let snap = Snapshot::of(&mut core);
        assert!(!snap.alt_screen);
        let (text, _, gen_, ..) = page(get_rows(&core, 0, 1000));
        assert_eq!(gen_, Some(3));
        assert_eq!(text.len() as u64, snap.history_len + 3);
        assert!(text.ends_with(&["abc".into(), "end".into(), String::new()]));
    }

    /// Clearing primary history, from either screen, starts a generation;
    /// evicting its oldest lines doesn't. A reset retires the viewport's
    /// numbers too, as it wipes it.
    #[test]
    fn clears_and_resets_start_a_history_generation() {
        let feed = |core: &mut Core, b: &[u8]| core.feed(b, &mut Vec::new());
        let mut core = Core::new(10, 3);
        let lines: String = (0..crate::vt::HISTORY + 20)
            .map(|n| format!("{n}\r\n"))
            .collect();
        feed(&mut core, lines.as_bytes());
        assert!(core.history_start() > 0);
        assert_eq!(core.history_gen(), 1);
        feed(&mut core, b"\x1b[3J");
        assert_eq!(core.history_gen(), 2);
        assert_eq!(core.history_len(), 0);

        // A reset from the alternate screen clears primary history too.
        feed(&mut core, b"a\r\nb\r\nc\r\nd\r\n\x1b[?1049hALT");
        let (start, history) = (core.history_start(), core.history_len());
        assert_eq!(history, 4);
        feed(&mut core, b"\x1bcafter");
        let snap = Snapshot::of(&mut core);
        assert!(!snap.alt_screen);
        assert_eq!((snap.history_gen, snap.history_len), (3, 0));
        assert_eq!(snap.history_start, start + 4 + 3);
        assert_eq!(page(get_rows(&core, 0, 10)).0[0], "after");
        // With no history to clear as well.
        feed(&mut core, b"\x1bc");
        assert_eq!(core.history_gen(), 4);
        assert_eq!(core.history_start(), start + 4 + 3 + 3);
    }

    /// A new generation reaches a viewer even when nothing else changed,
    /// and a resize back to the size it saw is a delta that carries one.
    #[test]
    fn a_generation_change_alone_is_a_delta() {
        let mut core = Core::new(10, 3);
        core.feed(b"\x1b[?1049hALT", &mut Vec::new());
        let mut gen_ = 0;
        let mut client = Client::new(Features::EMPTY);
        client.flush(&mut core, &mut gen_);
        let mut snap = Snapshot::of(&mut core);
        assert!(client.frames.frame(&snap, || unreachable!()).is_none());
        snap.history_gen += 1;
        let frame = client.frames.frame(&snap, || unreachable!()).unwrap();
        assert!(!frame.full && frame.rows.is_empty());
        assert_eq!(frame.history_gen, Some(2));

        core.resize(20, 3, &mut Vec::new());
        core.resize(10, 3, &mut Vec::new());
        let frame = client
            .frames
            .frame(&Snapshot::of(&mut core), || unreachable!())
            .unwrap();
        assert!(!frame.full);
        assert_eq!(frame.history_gen, Some(3));
        assert!(
            client
                .frames
                .frame(&Snapshot::of(&mut core), || unreachable!())
                .is_none()
        );
    }

    /// Modes, default colors and links change without any cell text
    /// changing, then reset; a viewer on deltas and a fresh one agree at
    /// each step, URIs and defaults included.
    #[test]
    fn modes_colors_and_links_reach_viewers_without_text_changes() {
        let mut core = Core::new(20, 3);
        let mut gen_ = 0;
        core.feed(b"see docs", &mut Vec::new());
        let mut live = Client::new(Features::PALETTE_RESETS);
        live.flush(&mut core, &mut gen_);
        let check = |live: &Client, core: &mut Core, gen_: &mut u64| {
            let mut fresh = Client::new(Features::EMPTY);
            fresh.flush(core, gen_);
            assert_same(&live.state(), &fresh.state(), "live vs fresh");
            live.state()
        };

        // A mode toggle alone is a delta with no rows.
        core.feed(
            b"\x1b[?1000h\x1b[?1006h\x1b[?2004h\x1b[?1004h",
            &mut Vec::new(),
        );
        let delta = live
            .frames
            .frame(&Snapshot::of(&mut core), || unreachable!());
        let delta = delta.expect("mode change is a frame");
        assert!(!delta.full && delta.rows.is_empty());
        live.screen.as_mut().unwrap().apply(&delta).unwrap();
        let screen = check(&live, &mut core, &mut gen_);
        let want = Modes::MOUSE_CLICK
            | Modes::MOUSE_SGR
            | Modes::BRACKETED_PASTE
            | Modes::FOCUS_REPORTING
            | Modes::ALTERNATE_SCROLL;
        assert_eq!(screen.modes, Some(Modes(want)));

        // Default colors and a palette entry, then a link over the same
        // text.
        core.feed(
            b"\x1b]10;#102030\x07\x1b]11;#405060\x07\x1b]12;#708090\x07\x1b]4;3;#aabbcc\x07\
              \x1b[1;5H\x1b]8;;https://example.com/docs\x07docs\x1b]8;;\x07",
            &mut Vec::new(),
        );
        live.flush(&mut core, &mut gen_);
        let screen = check(&live, &mut core, &mut gen_);
        let rgb = |r, g, b| Some(Rgb { r, g, b });
        assert_eq!(
            screen.default_colors,
            DefaultColors {
                fg: rgb(0x10, 0x20, 0x30),
                bg: rgb(0x40, 0x50, 0x60),
                cursor: rgb(0x70, 0x80, 0x90),
            }
        );
        assert_eq!(screen.row_text(0), "see docs");
        let ids: Vec<_> = screen.rows[0].cells.iter().map(|c| c.link).collect();
        let id = ids[4].expect("linked");
        assert_eq!(
            ids[3..9],
            [None, Some(id), Some(id), Some(id), Some(id), None]
        );
        assert_eq!(screen.links[&id], "https://example.com/docs");

        // Everything back to the theme: palette resets go in a delta to a
        // viewer that negotiated them; a link removed by rewriting the
        // same text drops its URI.
        core.feed(
            b"\x1b[?1000l\x1b[?1006l\x1b[?2004l\x1b[?1004l\x1b]110\x07\x1b]111\x07\x1b]112\x07\
              \x1b]104;3\x07\x1b[1;5Hdocs",
            &mut Vec::new(),
        );
        let snap = Snapshot::of(&mut core);
        let delta = live.frames.frame(&snap, || unreachable!()).unwrap();
        assert!(!delta.full);
        assert_eq!(delta.palette_resets, [3]);
        live.screen.as_mut().unwrap().apply(&delta).unwrap();
        let screen = check(&live, &mut core, &mut gen_);
        assert_eq!(screen.modes, Some(Modes(Modes::ALTERNATE_SCROLL)));
        assert_eq!(screen.default_colors, DefaultColors::default());
        assert!(screen.palette.is_empty() && screen.links.is_empty());
        assert_eq!(screen.row_text(0), "see docs");
    }

    /// Without palette resets negotiated, a reset is a full frame.
    #[test]
    fn palette_reset_is_a_full_frame_unless_negotiated() {
        let mut core = Core::new(10, 2);
        core.feed(b"\x1b]4;1;#010203\x07", &mut Vec::new());
        let snap = Snapshot::of(&mut core);
        let mut old = ClientFrames::new(Features::EMPTY);
        let mut new = ClientFrames::new(Features::PALETTE_RESETS);
        old.frame(&snap, || 1);
        new.frame(&snap, || 2);
        core.feed(b"\x1b]104\x07", &mut Vec::new());
        let snap = Snapshot::of(&mut core);
        let full = old.frame(&snap, || 3).unwrap();
        assert!(full.full && full.palette == Some(Vec::new()));
        let delta = new.frame(&snap, || unreachable!()).unwrap();
        assert!(!delta.full && delta.palette_resets == [1]);
    }

    /// Links past the byte budget, or with too long a URI, are dropped
    /// from their cells, the same for every viewer; a link keeps its ID
    /// while it stays on screen.
    #[test]
    fn links_are_bounded_and_keep_their_ids() {
        let mut core = Core::new(400, 2);
        let uri = |i: usize| format!("https://e.com/{i:04}/{}", "x".repeat(MAX_URI - 20));
        let mut out = String::from("\x1b]8;;https://e.com/first\x07A");
        out.push_str(&format!("\x1b]8;;{}x\x07B", "y".repeat(MAX_URI)));
        for i in 0..300 {
            out.push_str(&format!("\x1b]8;;{}\x07C", uri(i)));
        }
        out.push_str("\x1b]8;;\x07");
        core.feed(out.as_bytes(), &mut Vec::new());
        let snap = Snapshot::of(&mut core);
        let cells = &snap.rows[0].cells;
        let first = cells[0].link.unwrap();
        assert_eq!(snap.links[&first], "https://e.com/first");
        assert_eq!(cells[1].link, None, "URI over MAX_URI");
        let kept = cells[2..302]
            .iter()
            .take_while(|c| c.link.is_some())
            .count();
        let first_cost = "https://e.com/first".len() + LINK_ENTRY_COST;
        assert_eq!(
            kept,
            (MAX_LINK_BYTES - first_cost) / (MAX_URI - 1 + LINK_ENTRY_COST)
        );
        assert!(cells[2 + kept..302].iter().all(|c| c.link.is_none()));
        let bytes: usize = snap.links.values().map(|u| u.len() + LINK_ENTRY_COST).sum();
        assert!(bytes <= MAX_LINK_BYTES);

        // The first link keeps its ID on the next snapshot; a link that
        // was dropped stays dropped while the budget is full.
        let mut gen_ = 0;
        let mut live = Client::new(Features::PALETTE_RESETS);
        live.flush(&mut core, &mut gen_);
        core.feed(b"\x1b[2;1Hmore", &mut Vec::new());
        let again = Snapshot::of(&mut core);
        assert_eq!(again.rows[0], snap.rows[0]);
        assert_eq!(again.links, snap.links);

        // Unlinking an admitted cell frees room for the first dropped
        // link, which reaches the live viewer as on a fresh one.
        core.feed(b"\x1b[1;3HC", &mut Vec::new());
        live.flush(&mut core, &mut gen_);
        let mut fresh = Client::new(Features::EMPTY);
        fresh.flush(&mut core, &mut gen_);
        assert_same(&live.state(), &fresh.state(), "live vs fresh");
        let cells = &live.state().rows[0].cells;
        assert_eq!(cells[2].link, None);
        let admitted = cells[2 + kept].link.expect("admitted");
        assert_eq!(live.state().links[&admitted], uri(kept));
        assert!(cells[2 + kept + 1].link.is_none());
    }

    #[test]
    fn a_screen_of_the_largest_cells_fits_one_message() {
        let mut core = Core::new(20, 5);
        let mut combined = String::from("\u{1F600}");
        combined.extend(std::iter::repeat_n('\u{E0100}', 2 * MAX_COMBINING));
        // Color components past 23 take two bytes each.
        let styled = "\x1b[1;2;3;4:3;5;7;8;9m\x1b[38;2;255;255;255m\x1b[48;2;255;255;255m\x1b[58;2;255;255;255m";
        core.feed(format!("{styled}{combined}").as_bytes(), &mut Vec::new());
        let mut links = Links::new(|_: &TermHyperlink| u32::MAX);
        let mut cell = render_cell(&core.term().grid()[Line(0)][Column(0)], &mut links);
        assert_eq!(cell.text.chars().count(), 1 + MAX_COMBINING);
        assert!(matches!(cell.underline, Some(Color::Rgb(_))));
        cell.link = Some(u32::MAX);
        // The most rows, each with its own overhead.
        let cols = MAX_CELLS / 1000;
        let row = Row {
            wrapped: true,
            cells: vec![cell; cols],
        };
        let max = Rgb {
            r: 255,
            g: 255,
            b: 255,
        };
        // A table full of the longest URIs, and one full of the shortest.
        let tables = [MAX_URI, 0].map(|len| {
            let count = MAX_LINK_BYTES / (len + LINK_ENTRY_COST);
            (0..count)
                .map(|i| Hyperlink {
                    id: u32::MAX - i as u32,
                    uri: "u".repeat(len),
                })
                .collect::<Vec<_>>()
        });
        for links in tables {
            let frame = Frame {
                stream_gen: u64::MAX,
                rev: u64::MAX,
                full: true,
                size: (cols as u16, (MAX_CELLS / cols) as u16),
                cursor: Snapshot::of(&mut core).cursor,
                alt_screen: false,
                history_len: u64::MAX,
                rows: (0..MAX_CELLS / cols)
                    .map(|i| (i as u16, row.clone()))
                    .collect(),
                palette: Some((0..=255).map(|i| (i, max)).collect()),
                title: Some("t".repeat(crate::vt::MAX_TITLE)),
                history_start: u64::MAX,
                history_gen: Some(u64::MAX),
                modes: Some(Modes(u16::MAX)),
                palette_resets: (0..=255).collect(),
                default_colors: Some(DefaultColors {
                    fg: Some(max),
                    bg: Some(max),
                    cursor: Some(max),
                }),
                links,
                shift: None,
                packed: None,
            };
            let mut packed = Vec::new();
            packed::pack_rows(frame.rows.iter().map(|(i, r)| (*i, r)), &mut packed);
            let packed = Frame {
                rows: Vec::new(),
                packed: Some(packed),
                ..frame.clone()
            };
            for frame in [frame, packed] {
                let len = chasm_shim_protocol::encode_msg(&Event::Frame(Box::new(frame)))
                    .unwrap()
                    .len();
                assert!(len < chasm_shim_protocol::MAX_FRAME_LEN as usize, "{len}");
            }
        }
    }

    #[test]
    fn a_scroll_is_a_shift_and_the_new_rows() {
        let mut core = Core::new(10, 5);
        let feed = |core: &mut Core, b: &[u8]| core.feed(b, &mut Vec::new());
        feed(&mut core, b"a\r\nb\r\nc\r\nd\r\ne");
        let mut packed = ClientFrames::new(Features::PACKED_FRAMES);
        let mut plain = ClientFrames::new(Features::EMPTY);
        let snap = Snapshot::of(&mut core);
        packed.frame(&snap, || 1).unwrap();
        plain.frame(&snap, || 2).unwrap();
        feed(&mut core, b"\r\nf\r\ng");
        let snap = Snapshot::of(&mut core);
        let frame = packed.frame(&snap, || 3).unwrap();
        assert_eq!(
            frame.shift,
            Some(RowShift {
                top: 0,
                bottom: 5,
                delta: 2
            })
        );
        let mut rows = Vec::new();
        packed::unpack_rows(frame.packed.as_deref().unwrap(), &mut rows).unwrap();
        assert_eq!(rows.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [3, 4]);
        assert!(frame.rows.is_empty());
        // Without the feature every row that moved is sent.
        let frame = plain.frame(&snap, || 4).unwrap();
        assert_eq!(frame.shift, None);
        assert_eq!(frame.rows.len(), 5);
    }

    #[test]
    fn rows_rewritten_as_they_were_are_not_sent() {
        let mut core = Core::new(10, 3);
        let feed = |core: &mut Core, b: &[u8]| core.feed(b, &mut Vec::new());
        feed(&mut core, b"one\r\ntwo\r\nsix");
        let mut client = ClientFrames::new(Features::EMPTY);
        client.frame(&Snapshot::of(&mut core), || 1).unwrap();
        // Every row redrawn, one of them differently.
        feed(&mut core, b"\x1b[H\x1b[2Kone\r\n\x1b[2Ktwo\r\n\x1b[2Kten");
        let snap = Snapshot::of(&mut core);
        let frame = client.frame(&snap, || 2).unwrap();
        assert_eq!(frame.rows.iter().map(|(i, _)| *i).collect::<Vec<_>>(), [2]);
        // Redrawn the same again: nothing to send.
        feed(&mut core, b"\x1b[H\x1b[2Kone\r\n\x1b[2Ktwo\r\n\x1b[2Kten");
        assert!(client.frame(&Snapshot::of(&mut core), || 3).is_none());
    }
}
