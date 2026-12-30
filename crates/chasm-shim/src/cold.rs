//! Chunked packed cold scrollback for primary screen history.
//!
//! Recent scrollback stays hot in `alacritty_terminal::Grid`; older rows spill
//! here in compact packed chunks (trimming trailing default blanks, delta-coding
//! styles, and RLE-encoding repeated cells). Random access is O(1) by row index,
//! and evicting oldest rows drops whole chunks as they fall off the front.

use std::collections::VecDeque;

use alacritty_terminal::grid::Row as GridRow;
use alacritty_terminal::term::cell::{Cell as TermCell, Flags, Hyperlink as TermHyperlink};
use alacritty_terminal::vte::ansi;

/// Rows per chunk. All chunks except the front (after partial eviction) and
/// the back (still filling) hold exactly `CHUNK_ROWS` rows, giving O(1)
/// random access by index.
const CHUNK_ROWS: usize = 256;

const TAG_STYLE: u8 = 0x00;
const TAG_CHAR: u8 = 0x01;
const TAG_CLUSTER: u8 = 0x02;
const TAG_REPEAT: u8 = 0x03;

const STYLE_FLAGS: u8 = 1 << 0;
const STYLE_FG: u8 = 1 << 1;
const STYLE_BG: u8 = 1 << 2;
const STYLE_UNDERLINE: u8 = 1 << 3;
const STYLE_LINK: u8 = 1 << 4;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    flags: Flags,
    fg: ansi::Color,
    bg: ansi::Color,
    underline: Option<ansi::Color>,
    /// 1-based index into `Chunk::links`, or 0 for none.
    link: u32,
}

impl Style {
    const DEFAULT: Self = Self {
        flags: Flags::empty(),
        fg: ansi::Color::Named(ansi::NamedColor::Foreground),
        bg: ansi::Color::Named(ansi::NamedColor::Background),
        underline: None,
        link: 0,
    };
}

struct Chunk {
    data: Vec<u8>,
    ends: Vec<u32>,
    links: Vec<TermHyperlink>,
}

impl Chunk {
    fn new() -> Self {
        Self {
            data: Vec::with_capacity(8 * 1024),
            ends: Vec::with_capacity(CHUNK_ROWS),
            links: Vec::new(),
        }
    }

    fn link_id(&mut self, link: &TermHyperlink) -> u32 {
        if let Some(pos) = self.links.iter().position(|l| l == link) {
            return pos as u32 + 1;
        }
        self.links.push(link.clone());
        self.links.len() as u32
    }

    fn row_bytes(&self, local: usize) -> &[u8] {
        let start = if local == 0 {
            0
        } else {
            self.ends[local - 1] as usize
        };
        let end = self.ends[local] as usize;
        &self.data[start..end]
    }
}

pub(crate) struct ColdScrollback {
    cols: usize,
    chunks: VecDeque<Chunk>,
    /// Rows logically dropped from the front of `chunks[0]`.
    head_skip: usize,
    len: usize,
}

impl ColdScrollback {
    pub(crate) fn new(cols: usize) -> Self {
        Self {
            cols,
            chunks: VecDeque::new(),
            head_skip: 0,
            len: 0,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.head_skip = 0;
        self.len = 0;
    }

    pub(crate) fn push_grid_row(&mut self, row: &GridRow<TermCell>) {
        self.push_cells(&row[..]);
    }

    pub(crate) fn push_cells(&mut self, cells: &[TermCell]) {
        debug_assert_eq!(cells.len(), self.cols);
        let need_new = self
            .chunks
            .back()
            .is_none_or(|c| c.ends.len() >= CHUNK_ROWS);
        if need_new {
            self.chunks.push_back(Chunk::new());
        }
        let chunk = self.chunks.back_mut().expect("chunk exists");
        pack_row(cells, chunk);
        chunk
            .ends
            .push(u32::try_from(chunk.data.len()).expect("chunk byte len fits u32"));
        self.len += 1;
    }

    pub(crate) fn drop_oldest(&mut self, mut n: usize) {
        n = n.min(self.len);
        if n == 0 {
            return;
        }
        self.len -= n;
        while n > 0 {
            let front = self.chunks.front().expect("len > 0");
            let avail = front.ends.len() - self.head_skip;
            if n >= avail {
                self.chunks.pop_front();
                self.head_skip = 0;
                n -= avail;
            } else {
                self.head_skip += n;
                n = 0;
            }
        }
    }

    pub(crate) fn truncate_to_newest(&mut self, max_rows: usize) {
        if self.len > max_rows {
            self.drop_oldest(self.len - max_rows);
        }
    }

    fn locate(&self, index: usize) -> (&Chunk, usize) {
        debug_assert!(index < self.len);
        let front = &self.chunks[0];
        let first_len = front.ends.len() - self.head_skip;
        if index < first_len {
            (front, self.head_skip + index)
        } else {
            let rem = index - first_len;
            (&self.chunks[1 + rem / CHUNK_ROWS], rem % CHUNK_ROWS)
        }
    }

    /// Appends the `self.cols` unpacked `TermCell`s of row `index` into `out`.
    pub(crate) fn unpack_row_into(&self, index: usize, out: &mut Vec<TermCell>) {
        let (chunk, local) = self.locate(index);
        unpack_row(chunk.row_bytes(local), &chunk.links, self.cols, out);
    }

    /// Reflows all cold rows to `new_cols`, keeping at most `max_rows` newest rows.
    pub(crate) fn reflow(&mut self, new_cols: usize, max_rows: usize) {
        if max_rows == 0 || self.is_empty() {
            self.clear();
            self.cols = new_cols;
            return;
        }
        let mut next = ColdScrollback::new(new_cols);
        let mut logical: Vec<TermCell> = Vec::new();
        let mut row_buf: Vec<TermCell> = Vec::with_capacity(self.cols.max(new_cols));
        let default_cell = TermCell::default();

        for i in 0..self.len {
            row_buf.clear();
            self.unpack_row_into(i, &mut row_buf);
            let wrapped =
                !row_buf.is_empty() && row_buf.last().unwrap().flags.contains(Flags::WRAPLINE);
            if wrapped {
                row_buf.last_mut().unwrap().flags.remove(Flags::WRAPLINE);
                if row_buf
                    .last()
                    .is_some_and(|c| c.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER))
                {
                    row_buf.pop();
                }
                logical.append(&mut row_buf);
                if i + 1 < self.len {
                    continue;
                }
            } else {
                logical.append(&mut row_buf);
            }

            // Trim trailing default blanks from the logical line.
            while logical.last().is_some_and(|c| is_default_blank(c, c.flags)) {
                logical.pop();
            }

            if logical.is_empty() {
                row_buf.clear();
                row_buf.resize(new_cols, default_cell.clone());
                next.push_cells(&row_buf);
            } else {
                let mut pos = 0;
                while pos < logical.len() {
                    row_buf.clear();
                    let rem = logical.len() - pos;
                    if rem <= new_cols {
                        row_buf.extend_from_slice(&logical[pos..]);
                        row_buf.resize(new_cols, default_cell.clone());
                        next.push_cells(&row_buf);
                        pos = logical.len();
                    } else if new_cols >= 2
                        && logical[pos + new_cols - 1].flags.contains(Flags::WIDE_CHAR)
                    {
                        row_buf.extend_from_slice(&logical[pos..pos + new_cols - 1]);
                        let mut spacer = default_cell.clone();
                        spacer.flags = Flags::LEADING_WIDE_CHAR_SPACER | Flags::WRAPLINE;
                        row_buf.push(spacer);
                        next.push_cells(&row_buf);
                        pos += new_cols - 1;
                    } else {
                        row_buf.extend_from_slice(&logical[pos..pos + new_cols]);
                        row_buf[new_cols - 1].flags.insert(Flags::WRAPLINE);
                        next.push_cells(&row_buf);
                        pos += new_cols;
                    }
                }
            }
            logical.clear();
            if next.len() > max_rows + CHUNK_ROWS {
                next.drop_oldest(next.len() - max_rows);
            }
        }
        next.truncate_to_newest(max_rows);
        *self = next;
    }

    #[cfg(test)]
    pub(crate) fn byte_len(&self) -> usize {
        self.chunks
            .iter()
            .map(|c| c.data.len() + c.ends.len() * size_of::<u32>())
            .sum()
    }
}

fn is_default_blank(cell: &TermCell, flags: Flags) -> bool {
    cell.c == ' '
        && flags.is_empty()
        && cell.fg == ansi::Color::Named(ansi::NamedColor::Foreground)
        && cell.bg == ansi::Color::Named(ansi::NamedColor::Background)
        && cell.extra.is_none()
}

fn cell_flags(cells: &[TermCell], col: usize) -> Flags {
    let mut flags = cells[col].flags;
    if col + 1 == cells.len() {
        flags.remove(Flags::WRAPLINE);
    }
    flags
}

fn pack_row(cells: &[TermCell], chunk: &mut Chunk) {
    let wrapped = cells
        .last()
        .is_some_and(|c| c.flags.contains(Flags::WRAPLINE));
    chunk.data.push(u8::from(wrapped));

    // Trim trailing default blanks (with WRAPLINE on the last col already stored in header).
    let mut trimmed = cells.len();
    while trimmed > 0 && is_default_blank(&cells[trimmed - 1], cell_flags(cells, trimmed - 1)) {
        trimmed -= 1;
    }
    if trimmed == 0 {
        return;
    }

    let mut style = Style::DEFAULT;
    let mut prev: Option<(Style, char, Option<&[char]>)> = None;
    let mut repeats = 0u64;

    for col in 0..trimmed {
        let cell = &cells[col];
        let flags = cell_flags(cells, col);
        let (underline, link, zerowidth) = if cell.extra.is_none() {
            (None, 0, None)
        } else {
            let link = cell.hyperlink().map_or(0, |l| chunk.link_id(&l));
            let zw = cell.zerowidth().filter(|z| !z.is_empty());
            (cell.underline_color(), link, zw)
        };
        let next = Style {
            flags,
            fg: cell.fg,
            bg: cell.bg,
            underline,
            link,
        };
        let cur = (next, cell.c, zerowidth);
        if prev == Some(cur) {
            repeats += 1;
            continue;
        }
        if let Some((_, prev_c, prev_zw)) = prev {
            flush_repeat(&mut chunk.data, prev_c, prev_zw, repeats);
        }
        repeats = 0;

        if next != style {
            pack_style_delta(&mut chunk.data, style, next);
            style = next;
        }
        pack_char(&mut chunk.data, cell.c, zerowidth);
        prev = Some(cur);
    }
    if let Some((_, prev_c, prev_zw)) = prev {
        flush_repeat(&mut chunk.data, prev_c, prev_zw, repeats);
    }
}

fn flush_repeat(out: &mut Vec<u8>, c: char, zerowidth: Option<&[char]>, count: u64) {
    match count {
        0 => {}
        1 if zerowidth.is_none() && (0x20..=0x7e).contains(&(c as u32)) => out.push(c as u8),
        _ => {
            out.push(TAG_REPEAT);
            varint(out, count);
        }
    }
}

fn pack_char(out: &mut Vec<u8>, c: char, zerowidth: Option<&[char]>) {
    if zerowidth.is_none() && (0x20..=0x7e).contains(&(c as u32)) {
        out.push(c as u8);
        return;
    }
    let mut buf = [0u8; 4];
    let base = c.encode_utf8(&mut buf);
    match zerowidth {
        None => {
            out.push(TAG_CHAR);
            out.push(base.len() as u8);
            out.extend_from_slice(base.as_bytes());
        }
        Some(marks) => {
            let total: usize = base.len() + marks.iter().map(|m| m.len_utf8()).sum::<usize>();
            out.push(TAG_CLUSTER);
            varint(out, total as u64);
            out.extend_from_slice(base.as_bytes());
            for &m in marks {
                let s = m.encode_utf8(&mut buf);
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
}

fn pack_style_delta(out: &mut Vec<u8>, prev: Style, next: Style) {
    let mut mask = 0u8;
    if next.flags != prev.flags {
        mask |= STYLE_FLAGS;
    }
    if next.fg != prev.fg {
        mask |= STYLE_FG;
    }
    if next.bg != prev.bg {
        mask |= STYLE_BG;
    }
    if next.underline != prev.underline {
        mask |= STYLE_UNDERLINE;
    }
    if next.link != prev.link {
        mask |= STYLE_LINK;
    }
    out.push(TAG_STYLE);
    out.push(mask);
    if mask & STYLE_FLAGS != 0 {
        varint(out, u64::from(next.flags.bits()));
    }
    if mask & STYLE_FG != 0 {
        pack_color(out, next.fg);
    }
    if mask & STYLE_BG != 0 {
        pack_color(out, next.bg);
    }
    if mask & STYLE_UNDERLINE != 0 {
        match next.underline {
            None => out.push(0),
            Some(c) => {
                out.push(1);
                pack_color(out, c);
            }
        }
    }
    if mask & STYLE_LINK != 0 {
        varint(out, u64::from(next.link));
    }
}

fn unpack_row(bytes: &[u8], links: &[TermHyperlink], cols: usize, out: &mut Vec<TermCell>) {
    let start_len = out.len();
    out.reserve(cols);
    let wrapped = bytes[0] != 0;
    let mut r = Reader { bytes, at: 1 };
    let mut style = Style::DEFAULT;

    while !r.done() {
        let mut tag = r.byte();
        if tag == TAG_STYLE {
            let mask = r.byte();
            if mask & STYLE_FLAGS != 0 {
                style.flags = Flags::from_bits_truncate(r.varint() as u16);
            }
            if mask & STYLE_FG != 0 {
                style.fg = unpack_color(&mut r);
            }
            if mask & STYLE_BG != 0 {
                style.bg = unpack_color(&mut r);
            }
            if mask & STYLE_UNDERLINE != 0 {
                style.underline = match r.byte() {
                    0 => None,
                    _ => Some(unpack_color(&mut r)),
                };
            }
            if mask & STYLE_LINK != 0 {
                style.link = r.varint() as u32;
            }
            tag = r.byte();
        }
        match tag {
            0x20..=0x7e => {
                out.push(make_cell(char::from(tag), style, links, None));
            }
            TAG_CHAR => {
                let len = r.byte() as usize;
                let s = std::str::from_utf8(r.take(len)).expect("valid utf8");
                let c = s.chars().next().expect("non-empty char");
                out.push(make_cell(c, style, links, None));
            }
            TAG_CLUSTER => {
                let len = r.varint() as usize;
                let s = std::str::from_utf8(r.take(len)).expect("valid utf8");
                let mut chars = s.chars();
                let c = chars.next().expect("non-empty cluster");
                out.push(make_cell(c, style, links, Some(chars)));
            }
            TAG_REPEAT => {
                let count = r.varint() as usize;
                let prev = out.last().expect("repeat follows cell").clone();
                out.extend(std::iter::repeat_n(prev, count));
            }
            _ => unreachable!("invalid cold scrollback tag {tag:#x}"),
        }
    }

    let decoded = out.len() - start_len;
    if decoded < cols {
        out.resize(start_len + cols, TermCell::default());
    }
    if wrapped && cols > 0 {
        out[start_len + cols - 1].flags.insert(Flags::WRAPLINE);
    }
}

fn make_cell(
    c: char,
    style: Style,
    links: &[TermHyperlink],
    marks: Option<std::str::Chars<'_>>,
) -> TermCell {
    let mut cell = TermCell {
        c,
        fg: style.fg,
        bg: style.bg,
        flags: style.flags,
        extra: None,
    };
    if let Some(u) = style.underline {
        cell.set_underline_color(Some(u));
    }
    if style.link != 0 {
        cell.set_hyperlink(Some(links[style.link as usize - 1].clone()));
    }
    if let Some(marks) = marks {
        for m in marks {
            cell.push_zerowidth(m);
        }
    }
    cell
}

fn pack_color(out: &mut Vec<u8>, color: ansi::Color) {
    match color {
        ansi::Color::Named(n) => out.extend([0, named_to_u8(n)]),
        ansi::Color::Indexed(i) => out.extend([1, i]),
        ansi::Color::Spec(rgb) => out.extend([2, rgb.r, rgb.g, rgb.b]),
    }
}

fn unpack_color(r: &mut Reader<'_>) -> ansi::Color {
    match r.byte() {
        0 => ansi::Color::Named(u8_to_named(r.byte())),
        1 => ansi::Color::Indexed(r.byte()),
        2 => {
            let b = r.take(3);
            ansi::Color::Spec(ansi::Rgb {
                r: b[0],
                g: b[1],
                b: b[2],
            })
        }
        other => unreachable!("invalid color tag {other}"),
    }
}

fn named_to_u8(n: ansi::NamedColor) -> u8 {
    use ansi::NamedColor as N;
    match n {
        N::Black => 0,
        N::Red => 1,
        N::Green => 2,
        N::Yellow => 3,
        N::Blue => 4,
        N::Magenta => 5,
        N::Cyan => 6,
        N::White => 7,
        N::BrightBlack => 8,
        N::BrightRed => 9,
        N::BrightGreen => 10,
        N::BrightYellow => 11,
        N::BrightBlue => 12,
        N::BrightMagenta => 13,
        N::BrightCyan => 14,
        N::BrightWhite => 15,
        N::Foreground => 16,
        N::Background => 17,
        N::Cursor => 18,
        N::DimBlack => 19,
        N::DimRed => 20,
        N::DimGreen => 21,
        N::DimYellow => 22,
        N::DimBlue => 23,
        N::DimMagenta => 24,
        N::DimCyan => 25,
        N::DimWhite => 26,
        N::BrightForeground => 27,
        N::DimForeground => 28,
    }
}

fn u8_to_named(v: u8) -> ansi::NamedColor {
    use ansi::NamedColor as N;
    match v {
        0 => N::Black,
        1 => N::Red,
        2 => N::Green,
        3 => N::Yellow,
        4 => N::Blue,
        5 => N::Magenta,
        6 => N::Cyan,
        7 => N::White,
        8 => N::BrightBlack,
        9 => N::BrightRed,
        10 => N::BrightGreen,
        11 => N::BrightYellow,
        12 => N::BrightBlue,
        13 => N::BrightMagenta,
        14 => N::BrightCyan,
        15 => N::BrightWhite,
        16 => N::Foreground,
        17 => N::Background,
        18 => N::Cursor,
        19 => N::DimBlack,
        20 => N::DimRed,
        21 => N::DimGreen,
        22 => N::DimYellow,
        23 => N::DimBlue,
        24 => N::DimMagenta,
        25 => N::DimCyan,
        26 => N::DimWhite,
        27 => N::BrightForeground,
        28 => N::DimForeground,
        _ => unreachable!("invalid named color {v}"),
    }
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(v as u8 | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn done(&self) -> bool {
        self.at >= self.bytes.len()
    }

    fn byte(&mut self) -> u8 {
        let b = self.bytes[self.at];
        self.at += 1;
        b
    }

    fn take(&mut self, n: usize) -> &'a [u8] {
        let s = &self.bytes[self.at..self.at + n];
        self.at += n;
        s
    }

    fn varint(&mut self) -> u64 {
        let mut v = 0u64;
        let mut shift = 0;
        loop {
            let b = self.byte();
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_styles_wide_marks_links_and_eviction() {
        let cols = 80;
        let mut cold = ColdScrollback::new(cols);
        let link = TermHyperlink::new(Some("id-1"), "https://example.invalid/path".to_owned());

        let mut expected_rows = Vec::new();
        for i in 0..(CHUNK_ROWS * 2 + 17) {
            let mut cells = vec![TermCell::default(); cols];
            for (c_idx, ch) in format!("row-{i:04} ").chars().enumerate() {
                cells[c_idx].c = ch;
                cells[c_idx].fg = ansi::Color::Indexed((i % 256) as u8);
            }
            if i % 3 == 0 {
                cells[12].c = 'e';
                cells[12].push_zerowidth('\u{0301}');
                cells[12].set_underline_color(Some(ansi::Color::Spec(ansi::Rgb {
                    r: 10,
                    g: 20,
                    b: 30,
                })));
                cells[12].flags = Flags::BOLD | Flags::UNDERCURL;
                cells[13].c = '日';
                cells[13].flags = Flags::WIDE_CHAR;
                cells[14].c = ' ';
                cells[14].flags = Flags::WIDE_CHAR_SPACER;
                cells[15].c = 'L';
                cells[15].set_hyperlink(Some(link.clone()));
            }
            if i % 5 == 0 {
                cells[cols - 1].flags.insert(Flags::WRAPLINE);
            }
            cold.push_cells(&cells);
            expected_rows.push(cells);
        }

        // Packed storage is far smaller than raw Cell arrays (24 bytes/cell).
        let raw_bytes = expected_rows.len() * cols * size_of::<TermCell>();
        assert!(
            cold.byte_len() * 10 < raw_bytes,
            "{} vs {raw_bytes}",
            cold.byte_len()
        );

        // Drop across chunk boundaries and verify O(1) lookup remains exact.
        let drop_n = CHUNK_ROWS + 33;
        cold.drop_oldest(drop_n);
        assert_eq!(cold.len(), expected_rows.len() - drop_n);
        let mut unpacked = Vec::new();
        for (idx, want) in expected_rows[drop_n..].iter().enumerate() {
            unpacked.clear();
            cold.unpack_row_into(idx, &mut unpacked);
            assert_eq!(&unpacked, want, "mismatch at row {idx}");
        }
    }
}
