//! The PTY shim's terminal: a headless `alacritty_terminal::Term` plus what
//! the shim adds around it. No I/O, so tests drive it directly.
//!
//! - Queries (DSR, DA, kitty flags, OSC 4/10/11/12 colors, text area and
//!   cell size) are answered here: the shim is the only terminal its
//!   program has.
//! - Bell, OSC 52 clipboard stores and OSC 9/777 notifications become live
//!   [`Effect`]s; title, OSC 7 cwd and OSC 133 command ends become [`Meta`].
//!   The vendored parser hands `Term` the OSCs it doesn't handle, and
//!   `Term` passes them on as events, so output is parsed once.
//! - Primary scrollback lines get absolute numbers that never repeat,
//!   counting the lines evicted or cleared from history, so `GetRows` can say
//!   which lines are gone. A history generation changes whenever lines are
//!   renumbered or cleared rather than evicted, so pages read before it are
//!   known to be stale. The primary history stays readable, and numbered,
//!   while the alternate screen is active.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Grid};
use alacritty_terminal::index::Line;
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::{Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{self, Processor, Timeout as _};
use chasm_shim_protocol::{Effect, Meta, Rgb};

use crate::cold::ColdScrollback;
use crate::frames::Renderer;
use crate::prompt::{Mark, Place};

/// Most bytes of title kept; a longer one is cut.
pub const MAX_TITLE: usize = 4096;
/// Most bytes of clipboard text an OSC 52 write may set; a longer write
/// is dropped whole, as a cut one would paste something else.
pub const MAX_CLIPBOARD: usize = 1 << 20;
/// Most bytes kept of a notification's title, and of its body; longer
/// ones are cut.
pub const MAX_NOTIFY: usize = 4096;
/// Longest OSC 7 directory, in bytes once decoded; a longer one is
/// dropped, as a cut path names another directory.
pub const MAX_CWD: usize = 4096;
/// Most parameters vte passes for one OSC; it drops what follows the last.
const MAX_OSC_PARAMS: usize = 16;
/// Scrollback lines kept for the primary screen unless the terminal's
/// launch says otherwise.
pub const HISTORY: usize = 10_000;
/// Most scrollback lines a terminal may keep.
pub const MAX_HISTORY: usize = 1_000_000;
/// Most cells primary scrollback may hold: a terminal keeps fewer lines
/// than its limit, [`MAX_HISTORY`] included, while it is so wide that they
/// wouldn't fit. Every line of history is as wide as the terminal, so
/// without this a wide resize alone would grow memory by its width times
/// the history. [`HISTORY`] lines fit up to 400 columns.
pub const MAX_HISTORY_CELLS: usize = 4_000_000;

/// Target hot scrollback cells kept uncompressed in `alacritty_terminal::Grid`
/// (~768 KiB at 24 bytes/cell). Older primary scrollback spills to packed cold
/// chunks in batches small enough to stay within `Storage`'s spare-row cache.
const HOT_TARGET_CELLS: usize = 32_768;
const HOT_SPILL_CELLS: usize = 12_288;
/// Max bytes parsed per chunk before spilling hot scrollback, bounding peak
/// grid allocations even on multi-megabyte single `feed` calls.
const PARSE_CHUNK: usize = 16 * 1024;
/// program hasn't overridden.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub fg: Rgb,
    pub bg: Rgb,
    pub cursor: Rgb,
    /// Palette entries 0-15; `None` for xterm's.
    pub ansi: Option<[Rgb; 16]>,
}

impl Default for Theme {
    fn default() -> Self {
        let rgb = |r, g, b| Rgb { r, g, b };
        Self {
            fg: rgb(0xd4, 0xd4, 0xd4),
            bg: rgb(0x1e, 0x1e, 0x1e),
            cursor: rgb(0xd4, 0xd4, 0xd4),
            ansi: None,
        }
    }
}

/// Something feeding output produced besides a new screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Bytes for the program: answers to its queries.
    Reply(Vec<u8>),
    Effect(Effect),
    Meta(Meta),
    /// The shell marked its prompt or a command, the cursor being there.
    Mark(Mark, Place),
}

#[derive(Clone, Copy, Debug)]
struct Size {
    cols: usize,
    lines: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.lines
    }

    fn screen_lines(&self) -> usize {
        self.lines
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Collects the terminal's events while it is borrowed by the parser.
#[derive(Clone, Default)]
pub struct Events(Arc<Mutex<Vec<TermEvent>>>);

impl EventListener for Events {
    fn send_event(&self, event: TermEvent) {
        self.0.lock().unwrap().push(event);
    }
}

pub struct Core {
    term: Term<Events>,
    events: Events,
    parser: Processor<SyncTimer>,
    theme: Theme,
    title: String,
    bell_seq: u64,
    /// `(width, height)` of a cell in pixels, for `CSI 16 t`.
    cell_size: (u16, u16),
    /// Scrollback lines kept for the primary screen.
    history: usize,
    /// Packed cold primary scrollback (oldest rows).
    cold: ColdScrollback,
    /// Absolute line number of the oldest primary scrollback line.
    history_start: u64,
    /// Changes when primary lines are renumbered (resize) or cleared, but
    /// not when the oldest are evicted: `history_start` tells of those.
    history_gen: u64,
    /// The primary grid's drop and clear counts as of the last count.
    dropped: u64,
    clears: u64,
    /// Bumped by every change a client may need to see. A synchronized
    /// update holds output back in the parser, so the terminal, and the
    /// revision, stay as the update found them until it ends.
    rev: u64,
    renderer: Renderer,
    /// The start of a UTF-8 sequence the last parsed bytes ended inside.
    utf8_tail: Vec<u8>,
}

/// Times synchronized updates (mode 2026) for the parser, which buffers
/// the output of one until it ends or times out, as Alacritty does.
#[derive(Debug, Default)]
pub struct SyncTimer {
    deadline: Option<Instant>,
}

impl ansi::Timeout for SyncTimer {
    fn set_timeout(&mut self, duration: Duration) {
        self.deadline = Some(Instant::now() + duration);
    }

    fn clear_timeout(&mut self) {
        self.deadline = None;
    }

    fn pending_timeout(&self) -> bool {
        self.deadline.is_some()
    }
}

/// The scrollback lines a terminal `cols` wide keeps, for a limit of
/// `history`.
fn history_lines(history: usize, cols: usize) -> usize {
    history.min(MAX_HISTORY_CELLS / cols.max(1))
}

/// Target and high-water hot scrollback line counts in `alacritty_terminal::Grid`.
fn hot_bounds(cols: usize, limit: usize) -> (usize, usize) {
    let cols = cols.max(1);
    let target = (HOT_TARGET_CELLS / cols).clamp(32, 128).min(limit);
    let batch = (HOT_SPILL_CELLS / cols).clamp(16, 64);
    let high = (target + batch).min(limit);
    (target, high)
}

impl Core {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_history(cols, rows, HISTORY)
    }

    /// A terminal keeping `history` lines of primary scrollback.
    pub fn with_history(cols: u16, rows: u16, history: usize) -> Self {
        let size = Size {
            cols: usize::from(cols.max(2)),
            lines: usize::from(rows.max(1)),
        };
        let events = Events::default();
        let config = Config {
            scrolling_history: history_lines(history, size.cols),
            kitty_keyboard: true,
            osc52: Osc52::OnlyCopy,
            ..Config::default()
        };
        Self {
            term: Term::new(config, &size, events.clone()),
            events,
            parser: Processor::new(),
            theme: Theme::default(),
            title: String::new(),
            bell_seq: 0,
            cell_size: (0, 0),
            history,
            cold: ColdScrollback::new(size.cols),
            history_start: 0,
            history_gen: 1,
            dropped: 0,
            clears: 0,
            rev: 0,
            renderer: Renderer::default(),
            utf8_tail: Vec::new(),
        }
    }

    pub fn term(&self) -> &Term<Events> {
        &self.term
    }

    /// The terminal, with what renders it for clients.
    pub fn term_and_renderer(&mut self) -> (&mut Term<Events>, &mut Renderer) {
        (&mut self.term, &mut self.renderer)
    }

    /// Bumped when link wire IDs start over.
    pub fn link_epoch(&self) -> u64 {
        self.renderer.link_epoch()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// Scrollback lines kept for the primary screen, at most: fewer at a
    /// width where they would be over [`MAX_HISTORY_CELLS`].
    #[cfg(test)]
    pub fn history_limit(&self) -> usize {
        self.history
    }

    pub fn history_start(&self) -> u64 {
        self.history_start
    }

    /// Total primary scrollback lines (cold packed + hot grid).
    pub fn history_len(&self) -> u64 {
        self.cold.len() as u64 + self.term.primary_grid().history_size() as u64
    }

    /// Copies the cells of primary line `abs` (scrollback or viewport) into `out`.
    pub(crate) fn copy_primary_row(&self, abs: u64, out: &mut Vec<Cell>) {
        let rel = (abs - self.history_start) as usize;
        let cold_len = self.cold.len();
        if rel < cold_len {
            self.cold.unpack_row_into(rel, out);
        } else {
            let grid = self.term.primary_grid();
            let line = Line((rel - cold_len) as i32 - grid.history_size() as i32);
            out.extend_from_slice(&grid[line][..]);
        }
    }

    /// Visits the cells of primary line `abs` without copying when hot; uses
    /// `scratch` when unpacking a cold row.
    pub(crate) fn with_primary_row<R>(
        &self,
        abs: u64,
        scratch: &mut Vec<Cell>,
        f: impl FnOnce(&[Cell]) -> R,
    ) -> R {
        let rel = (abs - self.history_start) as usize;
        let cold_len = self.cold.len();
        if rel < cold_len {
            scratch.clear();
            self.cold.unpack_row_into(rel, scratch);
            f(scratch)
        } else {
            let grid = self.term.primary_grid();
            let line = Line((rel - cold_len) as i32 - grid.history_size() as i32);
            f(&grid[line][..])
        }
    }

    /// Where the cursor is on the primary screen.
    pub fn cursor(&self) -> Place {
        let grid = self.term.primary_grid();
        let point = grid.cursor.point;
        let line = self.history_len() + u64::try_from(point.line.0).unwrap_or(0);
        (self.history_start + line, point.column.0)
    }

    pub fn history_gen(&self) -> u64 {
        self.history_gen
    }

    /// The primary screen's grid, also while the alternate screen is
    /// active.
    pub fn primary_grid(&self) -> &Grid<Cell> {
        self.term.primary_grid()
    }

    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
    }

    /// Sets the cell size in pixels that size queries report; 0 when
    /// unknown. Changes nothing a client sees.
    pub fn set_cell_size(&mut self, width: u16, height: u16) {
        self.cell_size = (width, height);
    }

    /// Processes program output.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<Output>) {
        if bytes.is_empty() {
            return;
        }
        let dispatched = self.parser.dispatched();
        self.parse(bytes, out);
        self.settle(out);
        // Output a synchronized update holds back, or that only begins
        // one, changed nothing yet.
        if self.parser.dispatched() != dispatched {
            self.rev += 1;
        }
    }

    /// Parses `bytes`, holding back a UTF-8 sequence they end inside of
    /// until the rest arrives: the parser loses the character after one
    /// that is split across calls.
    fn parse(&mut self, bytes: &[u8], out: &mut Vec<Output>) {
        let joined;
        let bytes = if self.utf8_tail.is_empty() {
            bytes
        } else {
            let mut tail = std::mem::take(&mut self.utf8_tail);
            tail.extend_from_slice(bytes);
            joined = tail;
            &joined
        };
        let end = complete_utf8_len(bytes);
        self.advance_chunked(&bytes[..end], out);
        self.utf8_tail.extend_from_slice(&bytes[end..]);
    }

    /// Advances the parser in bounded slices, settling between slices so huge
    /// single feeds spill to cold scrollback instead of inflating the hot grid.
    fn advance_chunked(&mut self, mut bytes: &[u8], out: &mut Vec<Output>) {
        while bytes.len() > PARSE_CHUNK {
            let split = complete_utf8_len(&bytes[..PARSE_CHUNK]);
            let split = if split == 0 {
                // Single UTF-8 char straddling PARSE_CHUNK: take the whole char.
                bytes.len().min(PARSE_CHUNK + 3)
            } else {
                split
            };
            self.parser.advance(&mut self.term, &bytes[..split]);
            self.settle(out);
            bytes = &bytes[split..];
        }
        if !bytes.is_empty() {
            self.parser.advance(&mut self.term, bytes);
        }
    }

    /// Takes in what parsing did besides changing the screen.
    fn settle(&mut self, out: &mut Vec<Output>) {
        let base = (self.history_start, self.cold.len() as u64, self.dropped);
        self.count_history();
        self.drain_events(base, out);
    }

    /// While the program is in a synchronized update, when it times out.
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().deadline
    }

    /// Ends a synchronized update: the output it held back is processed
    /// and becomes visible.
    pub fn stop_sync(&mut self, out: &mut Vec<Output>) {
        if self.parser.sync_timeout().pending_timeout() {
            self.parser.stop_sync(&mut self.term);
            self.settle(out);
            self.rev += 1;
        }
    }

    /// Drops the primary screen's scrollback and the rows above the
    /// cursor, so the cursor's row becomes the top one, as a terminal's
    /// Clear does. A saved cursor moves up with it. A synchronized update in progress ends first. The
    /// alternate screen is left as it is: its program draws by position
    /// and would lose track of the screen.
    pub fn clear(&mut self, out: &mut Vec<Output>) {
        self.stop_sync(out);
        if self.term.mode().contains(TermMode::ALT_SCREEN) {
            return;
        }
        let grid = self.term.grid_mut();
        let above = usize::try_from(grid.cursor.point.line.0).unwrap_or(0);
        if above > 0 {
            let screen = Line(grid.screen_lines() as i32);
            grid.scroll_up(&(Line(0)..screen), above);
            grid.cursor.point.line -= above;
            // A saved cursor moves with its row, to the top if its row went.
            let saved = &mut grid.saved_cursor.point.line;
            *saved = (*saved - above).max(Line(0));
        }
        grid.clear_history();
        self.settle(out);
        self.rev += 1;
    }

    /// Resizes the terminal. Every line gets a new number: reflow changes
    /// what the old numbers referred to. A synchronized update in progress
    /// ends first: the screen it found no longer fits.
    pub fn resize(&mut self, cols: u16, rows: u16, out: &mut Vec<Output>) {
        let size = Size {
            cols: usize::from(cols.max(2)),
            lines: usize::from(rows.max(1)),
        };
        let grid = self.term.grid();
        if (grid.columns(), grid.screen_lines()) == (size.cols, size.lines) {
            return;
        }
        self.stop_sync(out);
        let old_cols = self.term.primary_grid().columns();
        let old_history = self.history_len();
        let old_screen = self.term.primary_grid().screen_lines() as u64;
        self.history_start += old_history + old_screen;
        self.history_gen += 1;
        let lines = history_lines(self.history, size.cols);
        // Before the resize, so a wider one drops the lines it has no room
        // for instead of widening them first.
        let old_hot = self.term.primary_grid().history_size();
        self.cold.truncate_to_newest(lines.saturating_sub(old_hot));
        self.term.primary_grid_mut().update_history(lines);
        self.term.resize(size);
        let primary = self.term.primary_grid();
        (self.dropped, self.clears) = (primary.history_dropped(), primary.history_clears());
        let cold_cap = lines.saturating_sub(primary.history_size());
        if size.cols != old_cols {
            self.cold.reflow(size.cols, cold_cap);
        } else {
            self.cold.truncate_to_newest(cold_cap);
        }
        self.spill_hot();
        self.rev += 1;
    }

    /// Counts the lines evicted or cleared from primary history; a clear
    /// starts a new generation. Spills excess hot history into packed cold
    /// chunks once it crosses the high-water mark.
    fn count_history(&mut self) {
        let grid = self.term.primary_grid();
        let (dropped, clears) = (grid.history_dropped(), grid.history_clears());
        let drop_delta = dropped - self.dropped;
        let clear_delta = clears - self.clears;
        let limit = history_lines(self.history, grid.columns());

        if clear_delta > 0 {
            self.history_start += self.cold.len() as u64 + drop_delta;
            self.cold.clear();
            // One generation per clear, however output was split into reads.
            self.history_gen += clear_delta;
        } else if drop_delta > 0 {
            // Grid hit `limit` and rotated out oldest lines, so all cold rows
            // are strictly older and evicted too.
            self.history_start += self.cold.len() as u64 + drop_delta;
            self.cold.clear();
        }
        (self.dropped, self.clears) = (dropped, clears);

        let total = self.cold.len() + grid.history_size();
        if total > limit {
            let evict = (total - limit).min(self.cold.len());
            self.cold.drop_oldest(evict);
            self.history_start += evict as u64;
        }

        self.spill_hot();
    }

    /// Spills oldest rows from the hot primary grid into `self.cold` once the
    /// hot window exceeds its high-water mark.
    fn spill_hot(&mut self) {
        let grid = self.term.primary_grid();
        let cols = grid.columns();
        let hist = grid.history_size();
        let limit = history_lines(self.history, cols);
        let (target, high) = hot_bounds(cols, limit);
        if hist <= high {
            return;
        }
        let mut spill = hist - target;
        // Prefer spilling on a non-wrapped line boundary when one is nearby so
        // width resizes don't split a logical line across the cold/hot seam.
        if cols > 0 {
            let mut probe = spill;
            let floor = spill.saturating_sub(32);
            while probe > floor {
                let line = Line(-(hist as i32) + (probe - 1) as i32);
                if !grid[line][alacritty_terminal::index::Column(cols - 1)]
                    .flags
                    .contains(alacritty_terminal::term::cell::Flags::WRAPLINE)
                {
                    spill = probe;
                    break;
                }
                probe -= 1;
            }
        }
        for k in 0..spill {
            let line = Line(-(hist as i32) + k as i32);
            self.cold.push_grid_row(&grid[line]);
        }
        let keep = hist - spill;
        let grid = self.term.primary_grid_mut();
        grid.update_history(keep);
        grid.update_history(limit);
        (self.dropped, self.clears) = (grid.history_dropped(), grid.history_clears());
        let total = self.cold.len() + keep;
        if total > limit {
            let evict = total - limit;
            self.cold.drop_oldest(evict);
            self.history_start += evict as u64;
        }
    }

    fn drain_events(&mut self, base: (u64, u64, u64), out: &mut Vec<Output>) {
        let events = std::mem::take(&mut *self.events.0.lock().unwrap());
        for event in events {
            match event {
                TermEvent::PtyWrite(text) => out.push(Output::Reply(text.into_bytes())),
                // The terminal answers colors the program set itself, in
                // order; a request is for one at its default.
                TermEvent::ColorRequest(index, format) => {
                    let color = self.default_color(index);
                    let color = ansi::Rgb {
                        r: color.r,
                        g: color.g,
                        b: color.b,
                    };
                    out.push(Output::Reply(format(color).into_bytes()));
                }
                TermEvent::TextAreaSizeRequest(format) => {
                    let grid = self.term.grid();
                    let size = WindowSize {
                        num_lines: grid.screen_lines() as u16,
                        num_cols: grid.columns() as u16,
                        cell_width: self.cell_size.0,
                        cell_height: self.cell_size.1,
                    };
                    out.push(Output::Reply(format(size).into_bytes()));
                }
                TermEvent::Bell => {
                    self.bell_seq += 1;
                    out.push(Output::Effect(Effect::Bell));
                    out.push(Output::Meta(Meta::Bell { seq: self.bell_seq }));
                }
                TermEvent::ClipboardStore(_, text) if text.len() <= MAX_CLIPBOARD => {
                    out.push(Output::Effect(Effect::Clipboard(text)));
                }
                TermEvent::Title(title) => self.set_title(title, out),
                TermEvent::ResetTitle => self.set_title(String::new(), out),
                TermEvent::UnhandledOsc(params, cursor) => {
                    let params: Vec<&[u8]> = params.iter().map(Vec::as_slice).collect();
                    if let [b"133", kind, ..] = params[..]
                        && let Some(mark) = Mark::of(kind)
                    {
                        let (base_start, base_cold, base_dropped) = base;
                        let drop_delta = cursor.history_dropped.saturating_sub(base_dropped);
                        let line = base_start
                            + base_cold
                            + drop_delta
                            + cursor.history_size as u64
                            + u64::try_from(cursor.point.line.0).unwrap_or(0);
                        out.push(Output::Mark(mark, (line, cursor.point.column.0)));
                    }
                    osc(&params, out);
                }
                _ => {}
            }
        }
    }

    fn set_title(&mut self, title: String, out: &mut Vec<Output>) {
        let title = cut(title, MAX_TITLE);
        if title != self.title {
            self.title.clone_from(&title);
            out.push(Output::Meta(Meta::Title(title)));
        }
    }

    /// The color answering a query for palette `index` that the program
    /// hasn't set: the theme's, or xterm's default palette.
    fn default_color(&self, index: usize) -> ansi::Rgb {
        let rgb = match index {
            0..=15 => self
                .theme
                .ansi
                .map_or_else(|| xterm_color(index as u8), |ansi| ansi[index]),
            16..=255 => xterm_color(index as u8),
            i if i == ansi::NamedColor::Background as usize => self.theme.bg,
            i if i == ansi::NamedColor::Cursor as usize => self.theme.cursor,
            _ => self.theme.fg,
        };
        ansi::Rgb {
            r: rgb.r,
            g: rgb.g,
            b: rgb.b,
        }
    }
}

/// Reads the OSCs `Term` doesn't handle: 7 (directory), 9 and 777
/// (notifications) and 133 (command ends).
fn osc(params: &[&[u8]], out: &mut Vec<Output>) {
    let text = |p: &[u8]| cut(String::from_utf8_lossy(p).into_owned(), MAX_NOTIFY);
    let rest = |from: usize| text(&params[from.min(params.len())..].join(&b';'));
    match params {
        // A path with so many `;` that vte cut it names another directory.
        [b"7", url @ ..] if params.len() < MAX_OSC_PARAMS => {
            if let Some(path) = file_url_path(&url.join(&b';')) {
                out.push(Output::Meta(Meta::Cwd(path)));
            }
        }
        // OSC 9;4 is ConEmu's progress report, not a notification.
        [b"9", body, ..] if *body != b"4" => {
            out.push(Output::Effect(Effect::Notify {
                title: String::new(),
                body: rest(1),
            }));
        }
        [b"777", b"notify", title, ..] => {
            out.push(Output::Effect(Effect::Notify {
                title: text(title),
                body: rest(3),
            }));
        }
        [b"133", kind, status @ ..] if kind.first() == Some(&b'D') => {
            let status = status
                .first()
                .and_then(|s| std::str::from_utf8(s).ok()?.parse().ok());
            out.push(Output::Meta(Meta::CommandFinished { status }));
        }
        _ => {}
    }
}

/// The length of `bytes` without the valid but unfinished UTF-8 sequence
/// it ends with, if any.
fn complete_utf8_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let Some(start) = (len.saturating_sub(3)..len)
        .rev()
        .find(|&i| bytes[i] & 0xc0 != 0x80)
    else {
        return len;
    };
    match std::str::from_utf8(&bytes[start..]) {
        Err(e) if e.valid_up_to() == 0 && e.error_len().is_none() => start,
        _ => len,
    }
}

/// xterm's default 256-color palette.
pub fn xterm_color(i: u8) -> Rgb {
    const BASE: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00),
        (0xcd, 0x00, 0x00),
        (0x00, 0xcd, 0x00),
        (0xcd, 0xcd, 0x00),
        (0x00, 0x00, 0xee),
        (0xcd, 0x00, 0xcd),
        (0x00, 0xcd, 0xcd),
        (0xe5, 0xe5, 0xe5),
        (0x7f, 0x7f, 0x7f),
        (0xff, 0x00, 0x00),
        (0x00, 0xff, 0x00),
        (0xff, 0xff, 0x00),
        (0x5c, 0x5c, 0xff),
        (0xff, 0x00, 0xff),
        (0x00, 0xff, 0xff),
        (0xff, 0xff, 0xff),
    ];
    let (r, g, b) = match i {
        0..=15 => BASE[usize::from(i)],
        16..=231 => {
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            let n = i - 16;
            (level(n / 36), level(n / 6 % 6), level(n % 6))
        }
        _ => {
            let v = 8 + (i - 232) * 10;
            (v, v, v)
        }
    };
    Rgb { r, g, b }
}

/// The path of a `file://host/path` URL naming a local directory,
/// percent-decoded: its host is empty, `localhost` or this host's name.
/// `None` for another host's path, or one that isn't UTF-8 or holds a NUL.
fn file_url_path(url: &[u8]) -> Option<String> {
    let rest = url.strip_prefix(b"file://")?;
    let slash = rest.iter().position(|&b| b == b'/')?;
    if !is_local_host(std::str::from_utf8(&rest[..slash]).ok()?) {
        return None;
    }
    let bytes = &rest[slash..];
    let mut decoded = Vec::with_capacity(bytes.len().min(MAX_CWD));
    let mut i = 0;
    while i < bytes.len() {
        if decoded.len() == MAX_CWD {
            return None;
        }
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(h), Some(l)) = (
                bytes.get(i + 1).and_then(|&b| hex(b)),
                bytes.get(i + 2).and_then(|&b| hex(b)),
            )
        {
            decoded.push((h * 16 + l) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    if decoded.contains(&0) {
        return None;
    }
    // A drive in a file URL has a leading slash that makes the decoded
    // path relative to the current drive on Windows.
    #[cfg(windows)]
    if let [b'/', drive, b':', b'/', ..] = decoded.as_slice()
        && drive.is_ascii_alphabetic()
    {
        decoded.remove(0);
    }
    String::from_utf8(decoded).ok()
}

/// `text` cut to at most `max` bytes, on a character boundary.
fn cut(mut text: String, max: usize) -> String {
    text.truncate(text.floor_char_boundary(max));
    text
}

/// Whether a `file://` URL's `host` is this host: empty, `localhost`, or
/// this host's name, whole or up to its first dot, ignoring case.
fn is_local_host(host: &str) -> bool {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Some(name) = NAME.get_or_init(host_name) else {
        return false;
    };
    let short = |n: &str| n.split('.').next().unwrap_or(n).to_owned();
    host.eq_ignore_ascii_case(name) || host.eq_ignore_ascii_case(&short(name))
}

/// This host's name, as `gethostname` reports it.
#[cfg(unix)]
fn host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into `buf`.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8(buf[..end].to_vec())
        .ok()
        .filter(|n| !n.is_empty())
}

#[cfg(windows)]
fn host_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok().filter(|n| !n.is_empty())
}

#[cfg(test)]
mod tests {
    use alacritty_terminal::index::{Column, Point};
    use chasm_shim_protocol::MAX_COLS;

    use super::*;
    use crate::frames::Snapshot;

    fn feed(core: &mut Core, bytes: &[u8]) -> Vec<Output> {
        let mut out = Vec::new();
        core.feed(bytes, &mut out);
        out
    }

    fn replies(out: &[Output]) -> String {
        out.iter()
            .filter_map(|o| match o {
                Output::Reply(b) => Some(String::from_utf8_lossy(b).into_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn answers_queries() {
        let mut core = Core::new(20, 5);
        core.set_theme(Theme {
            fg: Rgb { r: 1, g: 2, b: 3 },
            bg: Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56,
            },
            cursor: Rgb { r: 7, g: 8, b: 9 },
            ansi: None,
        });
        let out = feed(
            &mut core,
            b"ab\x1b[6n\x1b[5n\x1b[c\x1b]11;?\x07\x1b]10;?\x1b\\",
        );
        assert_eq!(
            replies(&out),
            "\x1b[1;3R\x1b[0n\x1b[?6c\x1b]11;rgb:1212/3434/5656\x07\x1b]10;rgb:0101/0202/0303\x1b\\"
        );
        // An override set by the program wins over the theme.
        let out = feed(&mut core, b"\x1b]11;#ffffff\x07\x1b]11;?\x07\x1b]12;?\x07");
        assert_eq!(
            replies(&out),
            "\x1b]11;rgb:ffff/ffff/ffff\x07\x1b]12;rgb:0707/0808/0909\x07"
        );
        let out = feed(&mut core, b"\x1b[>1u\x1b[?u\x1b[18t");
        assert_eq!(replies(&out), "\x1b[?1u\x1b[8;5;20t");
        // Pixel sizes, answered in order.
        core.set_cell_size(9, 17);
        let out = feed(&mut core, b"\x1b[16t\x1b[14t\x1b[16t");
        assert_eq!(replies(&out), "\x1b[6;17;9t\x1b[4;85;180t\x1b[6;17;9t");
        // A character split across reads doesn't take the escape after it
        // along.
        feed(&mut core, b"\xc3");
        let out = feed(&mut core, b"\xa9\x1b\xff[16t");
        assert_eq!(replies(&out), "\x1b[6;17;9t");
    }

    #[test]
    fn color_queries_answer_the_color_at_their_place_in_the_output() {
        let mut core = Core::new(20, 5);
        // Query, then set, in one read.
        let out = feed(
            &mut core,
            b"\x1b]4;1;?\x07\x1b]4;1;#010203\x07\x1b]4;1;?\x07",
        );
        assert_eq!(
            replies(&out),
            "\x1b]4;1;rgb:cdcd/0000/0000\x07\x1b]4;1;rgb:0101/0202/0303\x07"
        );
        // Query, then reset, in one read.
        let out = feed(&mut core, b"\x1b]4;1;?\x07\x1b]104;1\x07\x1b]4;1;?\x07");
        assert_eq!(
            replies(&out),
            "\x1b]4;1;rgb:0101/0202/0303\x07\x1b]4;1;rgb:cdcd/0000/0000\x07"
        );
        // Replies keep their order with other answers.
        let out = feed(
            &mut core,
            b"\x1b]11;#ffffff\x07\x1b]11;?\x07\x1b[5n\x1b]111\x07",
        );
        assert_eq!(replies(&out), "\x1b]11;rgb:ffff/ffff/ffff\x07\x1b[0n");
    }

    #[test]
    fn long_titles_are_cut() {
        let mut core = Core::new(10, 2);
        let title = "é".repeat(MAX_TITLE);
        let out = feed(&mut core, format!("\x1b]2;{title}\x07").as_bytes());
        assert_eq!(core.title().len(), MAX_TITLE);
        assert!(title.starts_with(core.title()));
        assert_eq!(out, [Output::Meta(Meta::Title(core.title().to_owned()))]);
    }

    #[test]
    fn reports_effects_and_meta() {
        let mut core = Core::new(20, 5);
        let out = feed(
            &mut core,
            b"\x07\x1b]52;c;aGk=\x07\x1b]0;hello\x07\x1b]7;file:///tmp/a%20b\x07\
              \x1b]9;done\x07\x1b]9;4;1;50\x07\x1b]777;notify;T;B;C\x07\x1b]133;D;2\x07",
        );
        assert_eq!(
            out,
            [
                Output::Effect(Effect::Bell),
                Output::Meta(Meta::Bell { seq: 1 }),
                Output::Effect(Effect::Clipboard("hi".into())),
                Output::Meta(Meta::Title("hello".into())),
                Output::Meta(Meta::Cwd("/tmp/a b".into())),
                Output::Effect(Effect::Notify {
                    title: String::new(),
                    body: "done".into()
                }),
                Output::Effect(Effect::Notify {
                    title: "T".into(),
                    body: "B;C".into()
                }),
                Output::Mark(Mark::End, (0, 0)),
                Output::Meta(Meta::CommandFinished { status: Some(2) }),
            ]
        );
    }

    /// Payloads too large for one wire event are dropped or cut, and what
    /// follows them still arrives.
    #[test]
    fn long_osc_payloads_are_bounded() {
        let mut core = Core::new(20, 5);
        let clipboard = |out: &[Output]| -> Vec<usize> {
            (out.iter())
                .filter_map(|o| match o {
                    Output::Effect(Effect::Clipboard(t)) => Some(t.len()),
                    _ => None,
                })
                .collect()
        };
        // `len` bytes of text: "YWFh" is "aaa", "YQ==" "a", "YWE=" "aa".
        let osc52 = |len: usize| {
            let tail = ["", "YQ==", "YWE="][len % 3];
            format!("\x1b]52;c;{}{tail}\x07", "YWFh".repeat(len / 3))
        };
        let out = feed(&mut core, osc52(MAX_CLIPBOARD).as_bytes());
        assert_eq!(clipboard(&out), [MAX_CLIPBOARD]);
        let over = format!("{}\x1b]52;c;aGk=\x07", osc52(MAX_CLIPBOARD + 1));
        assert_eq!(clipboard(&feed(&mut core, over.as_bytes())), [2]);

        // A directory is measured decoded: `%41` is one byte.
        let dir = |len: usize| format!("/{}", "A".repeat(len - 1));
        let osc7 = |len: usize| format!("\x1b]7;file://{}\x07", dir(len).replace('A', "%41"));
        let out = feed(&mut core, osc7(MAX_CWD).as_bytes());
        assert_eq!(out, [Output::Meta(Meta::Cwd(dir(MAX_CWD)))]);
        let out = feed(
            &mut core,
            format!("{}\x1b]7;file:///b\x07", osc7(MAX_CWD + 1)).as_bytes(),
        );
        assert_eq!(out, [Output::Meta(Meta::Cwd("/b".into()))]);
        // `;` in a path splits it into OSC parameters, of which vte keeps
        // 16: one with that many may be cut.
        let semis = |n: usize| format!("/{}", "a;".repeat(n));
        let out = feed(
            &mut core,
            format!("\x1b]7;file://{}\x07", semis(MAX_OSC_PARAMS - 3)).as_bytes(),
        );
        assert_eq!(out, [Output::Meta(Meta::Cwd(semis(MAX_OSC_PARAMS - 3)))]);
        let out = feed(
            &mut core,
            format!("\x1b]7;file://{}\x07", semis(MAX_OSC_PARAMS + 4)).as_bytes(),
        );
        assert_eq!(out, []);

        // The limit falls inside an `é`, and a field separator follows it.
        let title = format!("{}é", "a".repeat(MAX_NOTIFY - 1));
        let long = format!("{title};x");
        let cut = &long[..MAX_NOTIFY - 1];
        let out = feed(
            &mut core,
            format!("\x1b]9;{long}\x07\x1b]777;notify;{title};{long}\x07").as_bytes(),
        );
        assert_eq!(
            out,
            [
                Output::Effect(Effect::Notify {
                    title: String::new(),
                    body: cut.into()
                }),
                Output::Effect(Effect::Notify {
                    title: cut.into(),
                    body: cut.into()
                }),
            ]
        );
    }

    /// A character split across reads is printed once, and so is the one
    /// after it.
    #[test]
    fn characters_split_across_reads_are_kept() {
        let text = |core: &Core| -> String {
            let grid = core.term().grid();
            (0..grid.columns())
                .map(|c| {
                    &grid[alacritty_terminal::index::Line(0)][alacritty_terminal::index::Column(c)]
                })
                .filter(|cell| {
                    !cell
                        .flags
                        .contains(alacritty_terminal::term::cell::Flags::WIDE_CHAR_SPACER)
                })
                .map(|cell| {
                    let mut s = cell.c.to_string();
                    s.extend(cell.zerowidth().unwrap_or_default());
                    s
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        let whole = "e\u{301}e\u{301}x世界\u{1F600}y";
        let bytes = whole.as_bytes();
        for cut in 1..bytes.len() {
            let mut core = Core::new(20, 2);
            feed(&mut core, &bytes[..cut]);
            feed(&mut core, &bytes[cut..]);
            assert_eq!(text(&core), whole, "cut at {cut}");
        }
        // A sequence cut short by other bytes is still replaced, and
        // invalid bytes are replaced as they arrive.
        let mut core = Core::new(20, 2);
        feed(&mut core, b"a\xe4");
        feed(&mut core, b"b");
        assert_eq!(text(&core), "a\u{FFFD}b");
        for invalid in [&b"\xff"[..], b"\xc0", b"\xe0\x80"] {
            let mut core = Core::new(20, 2);
            feed(&mut core, invalid);
            assert!(text(&core).starts_with('\u{FFFD}'), "{invalid:?}");
        }
    }

    #[test]
    fn clear_keeps_the_cursor_row_at_the_top_and_drops_history() {
        let mut core = Core::new(10, 4);
        feed(&mut core, b"1\r\n2\r\n3\r\n4\r\n5\r\n$ ls");
        let before = core.history_gen();
        assert_eq!(core.term().grid().history_size(), 2);
        core.clear(&mut Vec::new());
        let grid = core.term().grid();
        assert_eq!(grid.history_size(), 0);
        assert_eq!(grid.cursor.point, Point::new(Line(0), Column(4)));
        let row: String = (0..4).map(|c| grid[Line(0)][Column(c)].c).collect();
        assert_eq!(row, "$ ls");
        assert_eq!(grid[Line(1)][Column(0)].c, ' ');
        assert!(core.history_gen() > before);
        // On the alternate screen, the program's drawing stays.
        feed(&mut core, b"\x1b[?1049h\r\nx");
        core.clear(&mut Vec::new());
        assert_eq!(core.term().grid()[Line(1)][Column(0)].c, 'x');
    }

    #[test]
    fn clear_moves_a_saved_cursor_with_its_row() {
        let mut core = Core::new(10, 4);
        feed(&mut core, b"1\r\n2\r\n$ \x1b7ls");
        core.clear(&mut Vec::new());
        feed(&mut core, b"\x1b8X");
        let grid = core.term().grid();
        let row: String = (0..3).map(|c| grid[Line(0)][Column(c)].c).collect();
        assert_eq!(row, "$ X");
        // One saved on a row the clear dropped restores to the top row.
        let mut core = Core::new(10, 4);
        feed(&mut core, b"\x1b7\r\n\r\n$ ");
        core.clear(&mut Vec::new());
        feed(&mut core, b"\x1b8");
        assert_eq!(
            core.term().grid().cursor.point,
            Point::new(Line(0), Column(0))
        );
    }

    #[test]
    fn synchronized_updates_hold_the_screen_and_keep_the_count() {
        let mut core = Core::new(10, 3);
        feed(&mut core, b"1\r\n2\r\n3\r\n4\r\n");
        let start = core.history_start();
        assert_eq!(core.term().grid().history_size(), 2);
        // A full redraw that clears scrollback and writes as many lines
        // back, as some programs do on every update, after output that
        // isn't part of it.
        feed(
            &mut core,
            b"5\x1b[?2026h\x1b[2J\x1b[3J\x1b[Ha\r\nb\r\nc\r\nd\r\n",
        );
        let rev = core.rev();
        assert!(core.sync_deadline().is_some());
        // The screen is as the update found it, until it ends, and so is
        // history.
        assert_eq!(texts(&Snapshot::of(&mut core)), ["3", "4", "5"]);
        assert_eq!(core.history_start(), start);
        feed(&mut core, b"e");
        assert_eq!(core.rev(), rev, "held until the update ends");
        // Queries inside it are answered once it ends, in order.
        let out = feed(&mut core, b"\x1b[6n\x1b[?2026l");
        assert_eq!(replies(&out), "\x1b[3;2R");
        assert!(core.rev() > rev);
        assert!(core.sync_deadline().is_none());
        assert_eq!(texts(&Snapshot::of(&mut core)), ["c", "d", "e"]);
        // The cleared lines' numbers are not reused: 2J scrolled the
        // screen's three lines into history, and 3J cleared all five.
        assert_eq!(core.term().grid().history_size(), 2);
        assert_eq!(core.history_start(), start + 5);
        // An update that never ends is shown once it times out. Beginning
        // it changed nothing.
        let rev = core.rev();
        feed(&mut core, b"\x1b[?2026hf");
        assert_eq!(core.rev(), rev);
        let mut out = Vec::new();
        core.stop_sync(&mut out);
        assert_eq!(core.rev(), rev + 1);
        assert_eq!(texts(&Snapshot::of(&mut core))[2], "ef");
        // Resizing to the same size changes nothing.
        let start = core.history_start();
        core.resize(10, 3, &mut out);
        assert_eq!((core.history_start(), core.rev()), (start, rev + 1));
    }

    /// Cells the primary grid's rows have room for, history included.
    fn row_capacity(core: &Core) -> usize {
        let grid = core.term().primary_grid();
        let top = -(grid.history_size() as i32);
        (top..grid.screen_lines() as i32)
            .map(|line| grid[alacritty_terminal::index::Line(line)].capacity())
            .sum()
    }

    #[test]
    fn fitting_a_new_split_keeps_the_first_diagnostic_on_screen() {
        let mut core = Core::new(80, 24);
        feed(
            &mut core,
            b"tail: cannot open logs/development.log: No such file or directory\r\n",
        );
        core.resize(32, 8, &mut Vec::new());
        assert_eq!(core.primary_grid().history_size(), 0);
        let rows = texts(&Snapshot::of(&mut core));
        assert!(rows[0].starts_with("tail: cannot open"));
        feed(&mut core, b"ready");
        assert_eq!(texts(&Snapshot::of(&mut core))[3], "ready");
    }

    #[test]
    fn fitting_a_partial_line_keeps_output_and_cursor_together() {
        let mut core = Core::new(80, 24);
        feed(&mut core, &[b'x'; 65]);
        core.resize(32, 8, &mut Vec::new());
        assert_eq!(core.primary_grid().history_size(), 0);
        feed(&mut core, b"ready");
        assert_eq!(texts(&Snapshot::of(&mut core))[2], "xready");
        core.resize(80, 24, &mut Vec::new());
        feed(&mut core, b"!");
        assert_eq!(
            texts(&Snapshot::of(&mut core))[0],
            format!("{}ready!", "x".repeat(65))
        );
    }

    #[test]
    fn small_resizes_reuse_bounded_rows_and_preserve_full_history() {
        let mut core = Core::new(154, 43);
        let text: String = (0..HISTORY + 50).map(|n| format!("{n:040}\r\n")).collect();
        feed(&mut core, text.as_bytes());
        let mut out = Vec::new();
        core.resize(155, 43, &mut out);
        let capacity = row_capacity(&core);
        assert!(capacity <= (154 + 16) * (HISTORY + 43), "{capacity}");
        for width in [154, 155, 154, 155, 154] {
            core.resize(width, 43, &mut out);
            assert_eq!(row_capacity(&core), capacity);
        }

        feed(&mut core, b"next\r\n");
        assert_eq!(core.history_len() as usize, HISTORY);
        let start = core.history_start();
        let screen = core.primary_grid().screen_lines() as u64;
        // The last two screen rows hold "next" and the cursor.
        let mut scratch = Vec::new();
        for (offset, expected) in (0..HISTORY as u64 + screen - 2)
            .rev()
            .zip(text.lines().rev())
        {
            let actual: String = core.with_primary_row(start + offset, &mut scratch, |row| {
                row.iter().take(40).map(|cell| cell.c).collect()
            });
            assert_eq!(actual, expected, "offset {offset}");
        }
    }

    /// A terminal with a full history, sized to the widest screen and back.
    fn wide_and_back(core: &mut Core) -> [usize; 3] {
        let line = |n: usize| format!("line {n}\r\n");
        let text: String = (0..HISTORY + 100).map(line).collect();
        feed(core, text.as_bytes());
        let before = row_capacity(core);
        let mut out = Vec::new();
        core.resize(MAX_COLS, 100, &mut out);
        let wide = row_capacity(core);
        core.resize(80, 24, &mut out);
        [before, wide, row_capacity(core)]
    }

    #[test]
    fn history_memory_is_bounded_when_wide_and_given_back_when_narrowed() {
        let mut core = Core::new(80, 24);
        let [before, wide, after] = wide_and_back(&mut core);
        // Hot grid stays bounded by the hot window rather than all of HISTORY.
        assert!(before <= 80 * (512 + 24) * 2, "{before}");
        // The widest screen keeps fewer lines of history, not wider ones.
        assert!(
            wide <= MAX_HISTORY_CELLS + usize::from(MAX_COLS) * 100,
            "{wide}"
        );
        assert_eq!(
            core.history_len() as usize,
            HISTORY.min(MAX_HISTORY_CELLS / usize::from(MAX_COLS))
        );
        // Narrowed, every hot row is about its width again.
        let hot = core.term().primary_grid().history_size();
        assert!(after <= 2 * 80 * (hot + 24), "{after}");
        // And new output fills the history up to its limit again.
        let text: String = (0..HISTORY).map(|n| format!("{n}\r\n")).collect();
        feed(&mut core, text.as_bytes());
        assert_eq!(core.history_len() as usize, HISTORY);
        assert_eq!(core.history_limit(), HISTORY);
    }

    #[test]
    fn back_to_back_synchronized_updates_each_show_whole() {
        // However the output is split into reads, while the second update
        // is drawn the first is what clients get, and the revision changes
        // exactly when the screen does: the shim renders a revision once.
        let stream = b"\x1b[?2026hA\x1b[?2026l\x1b[?2026hB";
        for split in 0..=stream.len() {
            let mut core = Core::new(10, 3);
            let mut shown = (core.rev(), texts(&Snapshot::of(&mut core)));
            for part in [&stream[..split], &stream[split..]] {
                feed(&mut core, part);
                let now = (core.rev(), texts(&Snapshot::of(&mut core)));
                assert_eq!(now.0 == shown.0, now.1 == shown.1, "split at {split}");
                shown = now;
            }
            assert_eq!(shown.1, ["A", "", ""], "split at {split}");
            assert!(core.sync_deadline().is_some());
        }
    }

    #[test]
    fn output_that_reaches_the_screen_takes_a_revision() {
        let mut core = Core::new(10, 3);
        let mut rev = core.rev();
        let mut fed = |core: &mut Core, bytes: &[u8]| {
            feed(core, bytes);
            std::mem::replace(&mut rev, core.rev()) != core.rev()
        };
        assert!(!fed(&mut core, b"\x1b[?2026h"), "only begins an update");
        assert!(!fed(&mut core, b"held"));
        assert!(fed(&mut core, b"\x1b[?2026l"));
        assert!(
            !fed(&mut core, "\u{4e2d}".as_bytes().split_at(1).0),
            "half a character"
        );
        assert!(fed(&mut core, "\u{4e2d}".as_bytes().split_at(1).1));
        assert!(fed(&mut core, b"\x1b[?25;2026h"), "also hides the cursor");
        assert!(fed(&mut core, b"\x1b[?2026l"));
    }

    #[test]
    fn a_resize_ends_an_update() {
        let mut core = Core::new(10, 3);
        feed(&mut core, b"x\x1b[?2026hy\x1b[5n");
        let rev = core.rev();
        let mut out = Vec::new();
        core.resize(12, 3, &mut out);
        assert!(core.sync_deadline().is_none());
        assert!(core.rev() > rev);
        assert_eq!(replies(&out), "\x1b[0n");
        assert_eq!(texts(&Snapshot::of(&mut core))[0], "xy");
    }

    /// History beyond the limit is evicted however much one read scrolls,
    /// and every evicted line is counted.
    #[test]
    fn a_configured_history_counts_evictions_in_one_read() {
        let mut core = Core::with_history(10, 3, 7);
        let text: String = (0..1000).map(|n| format!("{n}\r\n")).collect();
        feed(&mut core, text.as_bytes());
        assert_eq!(core.term().grid().history_size(), 7);
        // 1000 lines and the empty last row: 998 above the screen's two.
        assert_eq!(core.history_start(), 998 - 7);
        let none = Core::with_history(10, 3, 0);
        assert_eq!(none.history_limit(), 0);
    }

    fn texts(snap: &Snapshot) -> Vec<String> {
        snap.rows
            .iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn only_a_local_file_url_is_a_directory() {
        let host = host_name().unwrap();
        let short = host.split('.').next().unwrap().to_uppercase();
        for (url, want) in [
            ("file:///a%20b/c", Some("/a b/c")),
            #[cfg(windows)]
            ("file:///C:/Test", Some("C:/Test")),
            ("file://localhost/a", Some("/a")),
            (&format!("file://{host}/a"), Some("/a")),
            (&format!("file://{short}/a"), Some("/a")),
            ("file://elsewhere.invalid/a", None),
            ("file:///a%00b", None),
            ("file:///a%ff", None),
            ("file://", None),
            ("http:///a", None),
        ] {
            assert_eq!(file_url_path(url.as_bytes()).as_deref(), want, "{url}");
        }
        assert_eq!(file_url_path(b"file:///a\xff"), None);
    }

    #[test]
    fn cold_scrollback_pages_searches_reflows_and_evicts() {
        use chasm_shim_protocol::{Event, FindQuery};

        let mut core = Core::with_history(40, 5, 1000);
        // Feed 1200 lines so oldest 200 are evicted and ~870 live in cold storage.
        let mut text = String::new();
        for n in 0..1200usize {
            if n == 350 {
                text.push_str("abcdefghijNEEDLE_COLD_WRAP_01234567890123456789\r\n");
            } else {
                text.push_str(&format!("line-{n:04}\r\n"));
            }
        }
        feed(&mut core, text.as_bytes());
        assert_eq!(core.history_len(), 1000);
        assert!(core.cold.len() > 500);
        assert!(core.primary_grid().history_size() <= 200);

        // Paging across the cold/hot boundary returns exact rows.
        let seam = core.history_start() + core.cold.len() as u64 - 2;
        let Event::Rows { rows, .. } = crate::frames::get_rows(&core, seam, 6) else {
            unreachable!()
        };
        assert_eq!(rows.len(), 6);
        let row_texts: Vec<String> = rows
            .iter()
            .map(|r| {
                r.cells
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect();
        for pair in row_texts.windows(2) {
            let a: usize = pair[0].strip_prefix("line-").unwrap().parse().unwrap();
            let b: usize = pair[1].strip_prefix("line-").unwrap().parse().unwrap();
            assert_eq!(b, a + 1);
        }

        // Find matches wrapped text inside cold scrollback.
        let query = FindQuery {
            id: 1,
            query: "NEEDLE_COLD_WRAP_01234567890123456789".into(),
            regex: false,
            case_sensitive: true,
        };
        let found = crate::find::find(&query, |b| b.read(&core), || false).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].end_line, found.matches[0].start_line + 1);

        // Width resize reflows cold scrollback so the wrapped line unwraps at 80 cols.
        let gen_before = core.history_gen();
        core.resize(80, 5, &mut Vec::new());
        assert_eq!(core.history_gen(), gen_before + 1);
        let found = crate::find::find(&query, |b| b.read(&core), || false).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].start_line, found.matches[0].end_line);

        // Clear drops both cold and hot scrollback and advances history_start & gen.
        let start_before = core.history_start();
        let len_before = core.history_len();
        core.clear(&mut Vec::new());
        assert_eq!(core.history_len(), 0);
        assert_eq!(core.cold.len(), 0);
        assert!(core.history_start() >= start_before + len_before);
    }

    #[test]
    fn ascii_run_wrapping_and_overwriting_wide_chars() {
        use alacritty_terminal::index::Column;
        use alacritty_terminal::term::cell::Flags;

        // Multi-line ASCII wrap sets WRAPLINE on wrapped rows and preserves text.
        let mut core = Core::new(6, 4);
        feed(&mut core, b"abcdefghijklmno");
        assert_eq!(
            texts(&Snapshot::of(&mut core)),
            ["abcdef", "ghijkl", "mno", ""]
        );
        let grid = core.primary_grid();
        assert!(grid[Line(0)][Column(5)].flags.contains(Flags::WRAPLINE));
        assert!(grid[Line(1)][Column(5)].flags.contains(Flags::WRAPLINE));
        assert!(!grid[Line(2)][Column(5)].flags.contains(Flags::WRAPLINE));

        // Overwrite wide char boundaries with a bulk ASCII run:
        // Row 0: "漢字漢" (cols 0-1, 2-3, 4-5).
        // Overwrite cols 1..5 with "abcd":
        //   - col 1 was WIDE_CHAR_SPACER of col 0 -> col 0 cleared to ' ' without WIDE_CHAR
        //   - col 4 was WIDE_CHAR of col 4-5 -> col 5 loses WIDE_CHAR_SPACER
        let mut core = Core::new(6, 3);
        feed(&mut core, "漢字漢\x1b[1;2Habcd".as_bytes());
        let row0 = &core.primary_grid()[Line(0)];
        assert_eq!(row0[Column(0)].c, ' ');
        assert!(!row0[Column(0)].flags.contains(Flags::WIDE_CHAR));
        assert_eq!(row0[Column(1)].c, 'a');
        assert_eq!(row0[Column(4)].c, 'd');
        assert!(!row0[Column(5)].flags.contains(Flags::WIDE_CHAR_SPACER));

        // Overwriting col 0..2 after a wrapped wide char clears LEADING_WIDE_CHAR_SPACER
        // on the previous row's last column.
        let mut core = Core::new(5, 3);
        feed(&mut core, "abcd漢\x1b[2;1Hxy".as_bytes());
        assert!(
            !core.primary_grid()[Line(0)][Column(4)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER)
        );
        assert_eq!(texts(&Snapshot::of(&mut core))[1], "xy");
    }

    #[test]
    fn combining_marks_inline_and_overflow() {
        use alacritty_terminal::index::Column;

        assert!(std::mem::size_of::<Cell>() <= 24);

        let mut core = Core::new(10, 2);
        // 1 diacritic (interned), 2 marks (inline), 3 marks (heap overflow),
        // and another cell with the same single diacritic to verify copy-on-write.
        feed(
            &mut core,
            "e\u{0301}e\u{0301}\u{0308}a\u{0301}\u{0302}\u{0303}e\u{0301}\u{0489}".as_bytes(),
        );
        let row = &core.primary_grid()[Line(0)];
        assert_eq!(row[Column(0)].c, 'e');
        assert_eq!(row[Column(0)].zerowidth(), Some(&['\u{0301}'][..]));
        assert_eq!(row[Column(1)].c, 'e');
        assert_eq!(
            row[Column(1)].zerowidth(),
            Some(&['\u{0301}', '\u{0308}'][..])
        );
        assert_eq!(row[Column(2)].c, 'a');
        assert_eq!(
            row[Column(2)].zerowidth(),
            Some(&['\u{0301}', '\u{0302}', '\u{0303}'][..])
        );
        // Non-diacritic combining mark (U+0489) pushed onto interned U+0301.
        assert_eq!(row[Column(3)].c, 'e');
        assert_eq!(
            row[Column(3)].zerowidth(),
            Some(&['\u{0301}', '\u{0489}'][..])
        );
        // Original cell 0 must remain untouched.
        assert_eq!(row[Column(0)].zerowidth(), Some(&['\u{0301}'][..]));
    }

    #[test]
    fn wide_char_boundary_wrapping_and_overwrites() {
        use alacritty_terminal::index::Column;
        use alacritty_terminal::term::cell::Flags;

        // Wide char at last column wraps with LEADING_WIDE_CHAR_SPACER.
        let mut core = Core::new(5, 3);
        feed(&mut core, "abcd漢!".as_bytes());
        let grid = core.primary_grid();
        assert!(
            grid[Line(0)][Column(4)]
                .flags
                .contains(Flags::LEADING_WIDE_CHAR_SPACER)
        );
        assert!(grid[Line(0)][Column(4)].flags.contains(Flags::WRAPLINE));
        assert_eq!(grid[Line(1)][Column(0)].c, '漢');
        assert!(grid[Line(1)][Column(0)].flags.contains(Flags::WIDE_CHAR));
        assert!(
            grid[Line(1)][Column(1)]
                .flags
                .contains(Flags::WIDE_CHAR_SPACER)
        );
        assert_eq!(grid[Line(1)][Column(2)].c, '!');

        // Wide char written at col 1 overlapping wide chars at 0..2 and 2..4
        // clears both orphaned halves (col 0 and col 3).
        let mut core = Core::new(6, 2);
        feed(&mut core, "漢字\x1b[1;2H文".as_bytes());
        let row = &core.primary_grid()[Line(0)];
        assert_eq!(row[Column(0)].c, ' ');
        assert!(!row[Column(0)].flags.contains(Flags::WIDE_CHAR));
        assert_eq!(row[Column(1)].c, '文');
        assert!(row[Column(1)].flags.contains(Flags::WIDE_CHAR));
        assert!(row[Column(2)].flags.contains(Flags::WIDE_CHAR_SPACER));
        assert!(!row[Column(3)].flags.contains(Flags::WIDE_CHAR_SPACER));
    }

    #[test]
    fn osc_133_cursor_tracking_in_single_feed() {
        // Multiple OSC 133 marks in a single feed, across scrolling and CSI 3 J.
        let mut core = Core::with_history(20, 3, 100);
        let payload = concat!(
            "\x1b]133;A\x07$ \x1b]133;B\x07echo hi\r\n",
            "\x1b]133;C\x07hi\r\n",
            "l1\r\nl2\r\nl3\r\n",
            "\x1b]133;D;0\x07",
            "\x1b[3J",
            "\x1b]133;A\x07> "
        );
        let out = feed(&mut core, payload.as_bytes());
        let marks: Vec<(Mark, Place)> = out
            .into_iter()
            .filter_map(|o| match o {
                Output::Mark(m, p) => Some((m, p)),
                _ => None,
            })
            .collect();
        assert_eq!(
            marks,
            vec![
                (Mark::Prompt, (0, 0)),
                (Mark::Line, (0, 2)),
                (Mark::Command, (1, 0)),
                (Mark::End, (5, 0)),
                // CSI 3 J drops scrollback but preserves the current viewport line's abs number.
                (Mark::Prompt, (5, 0)),
            ]
        );
    }
}
