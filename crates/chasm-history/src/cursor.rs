//! How far a transcript was read, and whether what was read is still
//! there.
//!
//! A [`Cursor`] records the file's identity (device and inode), its size
//! and modification time when read, the offset after its last complete
//! line, hashes of the first and last bytes before that offset, and the
//! adapter's [`LineState`]. A file whose identity, size and time are the
//! same is unchanged. One that grew with the same identity and the same
//! hashed bytes was appended to, and only the new bytes are read. Anything
//! else (a new inode, a shorter file, different bytes) is a rewrite, and
//! the whole file is read again. For a harness that rewrites files in
//! place ([`Adapter::rewrites_in_place`]) every byte before the offset is
//! hashed, since an edit in the middle followed by growth keeps the first
//! and last bytes.
//!
//! A compressed file is read whole whenever it changes.

use chasm_core::os::MetadataExt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::adapters::{Adapter, LineState};
use crate::{Parsed, Source};

/// Bytes hashed at each end of what was read.
const WINDOW: u64 = 16 * 1024;
const WINDOW_USIZE: usize = WINDOW as usize;
const HASH_BUF: usize = 64 * 1024;

/// A ring buffer holding the last [`WINDOW`] bytes of a stream so its
/// SHA-256 can be computed without seeking back to re-read the file.
struct TailWindow {
    buf: Vec<u8>,
    pos: usize,
    full: bool,
}

impl TailWindow {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            full: false,
        }
    }

    fn from_slice(bytes: &[u8]) -> Self {
        let mut tw = Self::new();
        tw.push(bytes);
        tw
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if bytes.len() >= WINDOW_USIZE {
            self.buf.clear();
            self.buf
                .extend_from_slice(&bytes[bytes.len() - WINDOW_USIZE..]);
            self.pos = 0;
            self.full = true;
            return;
        }
        if !self.full {
            let space = WINDOW_USIZE - self.buf.len();
            if bytes.len() <= space {
                self.buf.extend_from_slice(bytes);
                if self.buf.len() == WINDOW_USIZE {
                    self.full = true;
                    self.pos = 0;
                }
            } else {
                self.buf.extend_from_slice(&bytes[..space]);
                let rest = &bytes[space..];
                self.buf[..rest.len()].copy_from_slice(rest);
                self.pos = rest.len();
                self.full = true;
            }
            return;
        }
        let first = bytes.len().min(WINDOW_USIZE - self.pos);
        self.buf[self.pos..self.pos + first].copy_from_slice(&bytes[..first]);
        let rest = &bytes[first..];
        if !rest.is_empty() {
            self.buf[..rest.len()].copy_from_slice(rest);
        }
        self.pos = (self.pos + bytes.len()) % WINDOW_USIZE;
    }

    fn hash(&self) -> String {
        let mut h = Sha256::new();
        if self.full {
            h.update(&self.buf[self.pos..]);
            h.update(&self.buf[..self.pos]);
        } else {
            h.update(&self.buf);
        }
        chasm_core::text::hex_lower(&h.finalize())
    }
}

/// Verified prefix state from checking `prev` before an append, so the
/// append pass can continue hashing without seeking back or re-reading.
struct Verified {
    /// Running SHA-256 of `0..prev.offset` when `prev.offset < WINDOW`.
    head: Option<Sha256>,
    /// Last `min(prev.offset, WINDOW)` bytes of `0..prev.offset`.
    tail: TailWindow,
    /// Running SHA-256 of `0..prev.offset` when `rewrites_in_place` is set.
    whole: Option<Sha256>,
}

fn read_exact_or_eof(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Verifies that `0..prev.offset` of `file` still matches `prev`. On
/// success, leaves `file` positioned at `prev.offset` and returns the
/// running hash state so an append can continue from it in one pass.
fn verify_append(
    file: &mut File,
    prev: &Cursor,
    rewrites_in_place: bool,
) -> io::Result<Option<Verified>> {
    if rewrites_in_place {
        let Some(prev_whole) = prev.whole.as_deref() else {
            return Ok(None);
        };
        file.seek(SeekFrom::Start(0))?;
        let mut buf = vec![0u8; HASH_BUF];
        let mut whole = Sha256::new();
        let mut head = Sha256::new();
        let mut tail = TailWindow::new();
        let head_end = prev.offset.min(WINDOW);
        let tail_start = prev.offset.saturating_sub(WINDOW);
        let mut pos = 0u64;
        let mut head_checked = head_end == 0;
        if head_checked && chasm_core::text::hex_lower(&head.clone().finalize()) != prev.head {
            return Ok(None);
        }
        while pos < prev.offset {
            let want = ((prev.offset - pos) as usize).min(buf.len());
            let n = file.read(&mut buf[..want])?;
            if n == 0 {
                return Ok(None);
            }
            let chunk = &buf[..n];
            whole.update(chunk);
            if pos < head_end {
                let take = n.min((head_end - pos) as usize);
                head.update(&chunk[..take]);
                if pos + take as u64 == head_end {
                    head_checked = true;
                    if chasm_core::text::hex_lower(&head.clone().finalize()) != prev.head {
                        return Ok(None);
                    }
                }
            }
            let chunk_end = pos + n as u64;
            if chunk_end > tail_start {
                let skip = tail_start.saturating_sub(pos) as usize;
                tail.push(&chunk[skip..]);
            }
            pos = chunk_end;
        }
        if !head_checked || tail.hash() != prev.tail {
            return Ok(None);
        }
        if chasm_core::text::hex_lower(&whole.clone().finalize()) != prev_whole {
            return Ok(None);
        }
        return Ok(Some(Verified {
            head: (prev.offset < WINDOW).then_some(head),
            tail,
            whole: Some(whole),
        }));
    }

    let head_len = prev.offset.min(WINDOW) as usize;
    let mut buf = vec![0u8; head_len.max(WINDOW_USIZE.min(prev.offset as usize))];
    file.seek(SeekFrom::Start(0))?;
    if read_exact_or_eof(file, &mut buf[..head_len])? != head_len {
        return Ok(None);
    }
    let mut head = Sha256::new();
    head.update(&buf[..head_len]);
    let head_hex = chasm_core::text::hex_lower(&head.clone().finalize());
    if head_hex != prev.head {
        return Ok(None);
    }
    let tail = if prev.offset <= WINDOW {
        if head_hex != prev.tail {
            return Ok(None);
        }
        TailWindow::from_slice(&buf[..head_len])
    } else {
        let tail_start = prev.offset - WINDOW;
        file.seek(SeekFrom::Start(tail_start))?;
        if read_exact_or_eof(file, &mut buf[..WINDOW_USIZE])? != WINDOW_USIZE {
            return Ok(None);
        }
        let tw = TailWindow::from_slice(&buf[..WINDOW_USIZE]);
        if tw.hash() != prev.tail {
            return Ok(None);
        }
        tw
    };
    Ok(Some(Verified {
        head: (prev.offset < WINDOW).then_some(head),
        tail,
        whole: None,
    }))
}

/// A file's identity and state, from one `stat`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
}

impl Stat {
    pub fn of(path: &Path) -> io::Result<Self> {
        let m = std::fs::metadata(path)?;
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mtime_ns: mtime_ns(&m),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i64,
    /// Bytes read, through the last complete line; a compressed file's
    /// size.
    pub offset: u64,
    /// SHA-256 of the first bytes before `offset`, up to [`WINDOW`].
    pub head: String,
    /// SHA-256 of the last bytes before `offset`, up to [`WINDOW`].
    pub tail: String,
    /// SHA-256 of every byte before `offset`, for a harness that rewrites
    /// files in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whole: Option<String>,
    #[serde(default)]
    pub state: LineState,
}

/// What reading a file again has to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
    Unchanged,
    /// Read on from the cursor's offset.
    Append,
    /// Read the whole file, replacing what it gave before.
    Replace,
}

fn hash_range(file: &mut File, start: u64, end: u64) -> io::Result<String> {
    file.seek(SeekFrom::Start(start))?;
    let mut h = Sha256::new();
    let mut take = (&mut *file).take(end - start);
    let mut buf = vec![0; 64 * 1024];
    loop {
        let n = take.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(chasm_core::text::hex_lower(&h.finalize()))
}

fn head_range(offset: u64) -> (u64, u64) {
    (0, offset.min(WINDOW))
}

fn tail_range(offset: u64) -> (u64, u64) {
    (offset.saturating_sub(WINDOW), offset)
}

/// What reading `source`, now `stat`, has to do, given the cursor it was
/// last read to.
pub fn plan(
    source: &Source,
    adapter: &dyn Adapter,
    stat: &Stat,
    prev: Option<&Cursor>,
) -> io::Result<Plan> {
    let lines = Lines {
        path: &source.path,
        compressed: source.compressed,
        rewrites_in_place: adapter.rewrites_in_place(),
    };
    plan_lines(&lines, stat, prev)
}

/// A file of lines, as [`plan_lines`] and [`read_lines`] read it.
pub struct Lines<'a> {
    pub path: &'a Path,
    /// zstd-compressed: it is read whole whenever it changes.
    pub compressed: bool,
    /// Its writer may change earlier bytes in place
    /// ([`Adapter::rewrites_in_place`]).
    pub rewrites_in_place: bool,
}

/// [`plan`] for any file of lines.
pub fn plan_lines(lines: &Lines<'_>, stat: &Stat, prev: Option<&Cursor>) -> io::Result<Plan> {
    let Some(prev) = prev else {
        return Ok(Plan::Replace);
    };
    if (prev.dev, prev.ino) != (stat.dev, stat.ino) {
        return Ok(Plan::Replace);
    }
    if (prev.size, prev.mtime_ns) == (stat.size, stat.mtime_ns) {
        return Ok(Plan::Unchanged);
    }
    if lines.compressed || stat.size < prev.offset {
        return Ok(Plan::Replace);
    }
    let mut file = File::open(lines.path)?;
    if !same_file(&file, stat)? {
        return Ok(Plan::Replace);
    }
    Ok(
        match verify_append(&mut file, prev, lines.rewrites_in_place)? {
            Some(_) => Plan::Append,
            None => Plan::Replace,
        },
    )
}

/// Plans and reads `source` on a single open file, avoiding duplicate opens
/// and streaming head/tail/whole hashes in one pass.
pub fn plan_and_read(
    source: &Source,
    adapter: &dyn Adapter,
    stat: &Stat,
    prev: Option<&Cursor>,
) -> io::Result<(Plan, Option<(Parsed, Cursor)>)> {
    let lines = Lines {
        path: &source.path,
        compressed: source.compressed,
        rewrites_in_place: adapter.rewrites_in_place(),
    };
    let mut parsed = Parsed::default();
    let (plan, cursor) = plan_and_read_lines(&lines, stat, prev, &mut |line, state| {
        adapter.line(source, line, state, &mut parsed)
    })?;
    Ok((plan, cursor.map(|c| (parsed, c))))
}

/// [`plan_and_read`] for any file of lines.
pub fn plan_and_read_lines(
    lines: &Lines<'_>,
    stat: &Stat,
    prev: Option<&Cursor>,
    line: &mut dyn FnMut(&[u8], &mut LineState),
) -> io::Result<(Plan, Option<Cursor>)> {
    if let Some(prev) = prev
        && (prev.dev, prev.ino) == (stat.dev, stat.ino)
        && (prev.size, prev.mtime_ns) == (stat.size, stat.mtime_ns)
    {
        return Ok((Plan::Unchanged, None));
    }
    let mut file = File::open(lines.path)?;
    if !same_file(&file, stat)? {
        return Err(changed());
    }
    let verified = match prev {
        Some(prev)
            if (prev.dev, prev.ino) == (stat.dev, stat.ino)
                && !lines.compressed
                && stat.size >= prev.offset =>
        {
            verify_append(&mut file, prev, lines.rewrites_in_place)?
        }
        _ => None,
    };
    let plan = if verified.is_some() {
        Plan::Append
    } else {
        Plan::Replace
    };
    let cursor = read_open(&mut file, lines, stat, plan, prev, verified, line)?;
    Ok((plan, Some(cursor)))
}

/// Reads `source` as `plan` says, up to the size `stat` gave: from the
/// cursor's offset for an append, else from the start. Returns what the
/// read lines told and the cursor after them. An unterminated last line
/// is read only if it is whole JSON; otherwise it is left for the next
/// read, when its writer has finished it. A file that is no longer the
/// one `stat` describes, or one rewritten in place while it was read, is
/// an error: its cursor would vouch for bytes that weren't read, so it is
/// read again next time.
pub fn read(
    source: &Source,
    adapter: &dyn Adapter,
    stat: &Stat,
    plan: Plan,
    prev: Option<&Cursor>,
) -> io::Result<(Parsed, Cursor)> {
    let lines = Lines {
        path: &source.path,
        compressed: source.compressed,
        rewrites_in_place: adapter.rewrites_in_place(),
    };
    let mut parsed = Parsed::default();
    let cursor = read_lines(&lines, stat, plan, prev, &mut |line, state| {
        adapter.line(source, line, state, &mut parsed)
    })?;
    Ok((parsed, cursor))
}

/// [`read`] for any file of lines: hands each line read, without its
/// newline, to `line` with the state carried from the line before.
pub fn read_lines(
    lines: &Lines<'_>,
    stat: &Stat,
    plan: Plan,
    prev: Option<&Cursor>,
    line: &mut dyn FnMut(&[u8], &mut LineState),
) -> io::Result<Cursor> {
    let mut file = File::open(lines.path)?;
    if !same_file(&file, stat)? {
        return Err(changed());
    }
    read_open(&mut file, lines, stat, plan, prev, None, line)
}

fn read_open(
    file: &mut File,
    lines: &Lines<'_>,
    stat: &Stat,
    plan: Plan,
    prev: Option<&Cursor>,
    verified: Option<Verified>,
    line: &mut dyn FnMut(&[u8], &mut LineState),
) -> io::Result<Cursor> {
    let append = plan == Plan::Append && prev.is_some();
    let mut state = match (append, prev) {
        (true, Some(p)) => p.state.clone(),
        _ => LineState::default(),
    };
    let rewrites_in_place = lines.rewrites_in_place;
    if lines.compressed {
        let mut lines = BufReader::new(zstd::Decoder::new(&mut *file)?);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if lines.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            line(trim_newline(&buf), &mut state);
        }
        return Ok(Cursor {
            dev: stat.dev,
            ino: stat.ino,
            size: stat.size,
            mtime_ns: stat.mtime_ns,
            offset: stat.size,
            head: String::new(),
            tail: String::new(),
            whole: None,
            state,
        });
    }
    let start = match (append, prev) {
        (true, Some(p)) => p.offset,
        _ => 0,
    };
    let end = stat.size.max(start);
    if verified.is_none() {
        file.seek(SeekFrom::Start(start))?;
    }
    let (mut head_hasher, mut tail_window, mut whole_hasher) = match verified {
        Some(v) => (v.head, Some(v.tail), v.whole),
        None if start == 0 => (
            Some(Sha256::new()),
            Some(TailWindow::new()),
            rewrites_in_place.then(Sha256::new),
        ),
        None => (None, None, None),
    };
    let mut reader = BufReader::with_capacity(256 * 1024, (&mut *file).take(end - start));
    let mut offset = start;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let whole =
            buf.ends_with(b"\n") || serde_json::from_slice::<serde::de::IgnoredAny>(&buf).is_ok();
        if !whole {
            break;
        }
        if let Some(h) = &mut head_hasher
            && offset < WINDOW
        {
            let take = n.min((WINDOW - offset) as usize);
            h.update(&buf[..take]);
        }
        if let Some(tw) = &mut tail_window {
            tw.push(&buf[..n]);
        }
        if let Some(w) = &mut whole_hasher {
            w.update(&buf[..n]);
        }
        line(trim_newline(&buf), &mut state);
        offset += n as u64;
    }
    drop(reader);
    let head = match (append, prev) {
        (true, Some(p)) if p.offset >= WINDOW => p.head.clone(),
        _ => match head_hasher {
            Some(h) => chasm_core::text::hex_lower(&h.finalize()),
            None => {
                let (s, e) = head_range(offset);
                hash_range(file, s, e)?
            }
        },
    };
    let tail = match tail_window {
        Some(tw) => tw.hash(),
        None => {
            let (s, e) = tail_range(offset);
            hash_range(file, s, e)?
        }
    };
    let whole = match rewrites_in_place {
        true => {
            let whole = match whole_hasher {
                Some(w) => chasm_core::text::hex_lower(&w.finalize()),
                None => hash_range(file, 0, offset)?,
            };
            let now = file.metadata()?;
            if (now.len(), mtime_ns(&now)) != (stat.size, stat.mtime_ns) {
                return Err(changed());
            }
            Some(whole)
        }
        false => None,
    };
    Ok(Cursor {
        dev: stat.dev,
        ino: stat.ino,
        size: stat.size,
        mtime_ns: stat.mtime_ns,
        offset,
        head,
        tail,
        whole,
        state,
    })
}

fn mtime_ns(m: &std::fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        m.mtime() * 1_000_000_000 + m.mtime_nsec()
    }
    #[cfg(windows)]
    {
        m.mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(m.mtime_nsec())
    }
}

/// Whether the open `file` is the one `stat` describes.
fn same_file(file: &File, stat: &Stat) -> io::Result<bool> {
    let m = file.metadata()?;
    Ok((m.dev(), m.ino()) == (stat.dev, stat.ino))
}

fn changed() -> io::Error {
    io::Error::other("the file changed while it was read")
}

fn trim_newline(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

#[cfg(test)]
mod tests;
