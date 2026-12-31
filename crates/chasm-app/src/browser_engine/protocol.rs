//! The framing between `Engine` and `helper.c`. Every message is a
//! little-endian `u32` length, then that many bytes: a kind byte and its
//! fields, little-endian, with text as UTF-8 to the end of the message.
//!
//! To the helper: `L` url (empty to retry or reload), `S` width height
//! (points) scale (`f64` pixels per point), `H`, `F` focused, `P` kind button
//! modifiers x y, `K` down keyval modifiers, `W` modifiers x y dx dy, `A` (a
//! frame was taken), `Z` id script, `E` id world script (world 1 for the
//! page's, 0 for chasm's), `C` script NUL script (the first
//! runs in the page's world as each document starts, the second in chasm's,
//! which tells of the text selected), `Q` script NUL script (tells of the ports the page calls:
//! the first runs in the page's world as each document starts in any frame,
//! the second in chasm's), `B` rules (WebKit content rules as JSON, in place of
//! those before; a later `L` waits for them), `G` forward (1 to go forward in
//! the page's history, 0 back), `T` dark (1 for a page that prefers dark, 0
//! light), `V` theme (1 for a page of its own light, 2 dark, 0 to end that),
//! `D` id ok text (the answer to dialog `id`: 0
//! to cancel, else OK with a prompt's text) and `J` id paths (the files
//! chosen for request `id`, each ending in a NUL; none cancels). From it: `R`
//! (ready), `S` some text, `U` url (empty for none), `I` width height
//! (points) width height (pixels) pixels, `Z` id width height (pixels)
//! changed before-length after-length before after pixels (zero width on
//! failure; `changed` 1 if the page changed during capture), `E` id ok text, `N`
//! back forward (whether the history has a page before and after), `M` sent
//! url (the rules stopped the page on its way there, `sent` 1 if with a
//! form's content), `O` url (the page asked for it in a new window), `C` port
//! (`u16`; the page called this loopback port, or for 0 is a new document),
//! `K` place (where the user selected text, as `selection.js` says it; empty
//! for nowhere),
//! `D` id
//! kind message-length message default (the page called alert, kind 0,
//! confirm, 1, or prompt, 2, with its default text, and waits for the
//! answer), `J` id multiple (the page asks for a file, or several, and waits
//! for them), `T` (no frame from here on has the theme that `V` 0 ended) and
//! `X` text (it couldn't start).
use std::io::{self, Read};

use super::{Bitmap, Capture, Frame, Freeze, Modifiers, read_exact_or_end};

/// The largest message the helper may send: a 16-megapixel frame and its
/// layout.
const MAX_MESSAGE: usize = 16_000_000 * 4 + 4 * 1024 * 1024;

pub(super) enum Command<'a> {
    Load(Option<&'a str>),
    Show(u32, u32, f64),
    Hide,
    Focus(bool),
    Pointer {
        kind: u8,
        button: u8,
        mods: u32,
        x: f64,
        y: f64,
    },
    Key {
        down: bool,
        keyval: u32,
        mods: u32,
    },
    Scroll {
        mods: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    },
    Ack,
    Freeze(u32, &'a str),
    Run {
        id: u32,
        page: bool,
        body: &'a str,
    },
    Scripts {
        in_page: &'a str,
        own: &'a str,
    },
    Watch {
        in_page: &'a str,
        own: &'a str,
    },
    Guard(&'a str),
    Go(bool),
    Dark(bool),
    /// The page's own dark or light, or none.
    Theme(Option<bool>),
    /// The answer to a dialog: `None` cancels, `Some` is OK with a
    /// prompt's text.
    Answer(u32, Option<&'a str>),
    /// The files chosen for a request; none cancels it.
    Choose(u32, &'a [&'a str]),
    /// Text placed on the helper's clipboard before a paste; empty clears it.
    Clipboard(&'a str),
    /// Searches the page for `query`, counting up to `max_count` matches.
    Find {
        query: &'a str,
        max_count: u32,
    },
    /// Moves to the next (`true`) or previous (`false`) match.
    FindStep(bool),
    /// Clears find highlights in the page.
    FindClear,
}

impl Command<'_> {
    pub fn encode(&self) -> Vec<u8> {
        let mut b = vec![0; 4];
        match *self {
            Command::Load(url) => {
                b.push(b'L');
                b.extend_from_slice(url.unwrap_or_default().as_bytes());
            }
            Command::Show(w, h, scale) => {
                b.push(b'S');
                b.extend_from_slice(&w.to_le_bytes());
                b.extend_from_slice(&h.to_le_bytes());
                b.extend_from_slice(&scale.to_le_bytes());
            }
            Command::Hide => b.push(b'H'),
            Command::Focus(focused) => b.extend_from_slice(&[b'F', focused.into()]),
            Command::Pointer {
                kind,
                button,
                mods,
                x,
                y,
            } => {
                b.extend_from_slice(&[b'P', kind, button]);
                b.extend_from_slice(&mods.to_le_bytes());
                b.extend_from_slice(&x.to_le_bytes());
                b.extend_from_slice(&y.to_le_bytes());
            }
            Command::Key { down, keyval, mods } => {
                b.extend_from_slice(&[b'K', down.into()]);
                b.extend_from_slice(&keyval.to_le_bytes());
                b.extend_from_slice(&mods.to_le_bytes());
            }
            Command::Scroll { mods, x, y, dx, dy } => {
                b.push(b'W');
                b.extend_from_slice(&mods.to_le_bytes());
                for v in [x, y, dx, dy] {
                    b.extend_from_slice(&v.to_le_bytes());
                }
            }
            Command::Ack => b.push(b'A'),
            Command::Freeze(id, script) => {
                b.push(b'Z');
                b.extend_from_slice(&id.to_le_bytes());
                b.extend_from_slice(script.as_bytes());
            }
            Command::Run { id, page, body } => {
                b.push(b'E');
                b.extend_from_slice(&id.to_le_bytes());
                b.push(page.into());
                b.extend_from_slice(body.as_bytes());
            }
            Command::Scripts { in_page, own } => {
                b.push(b'C');
                b.extend_from_slice(in_page.as_bytes());
                b.push(0);
                b.extend_from_slice(own.as_bytes());
            }
            Command::Watch { in_page, own } => {
                b.push(b'Q');
                b.extend_from_slice(in_page.as_bytes());
                b.push(0);
                b.extend_from_slice(own.as_bytes());
            }
            Command::Guard(rules) => {
                b.push(b'B');
                b.extend_from_slice(rules.as_bytes());
            }
            Command::Go(forward) => b.extend_from_slice(&[b'G', forward.into()]),
            Command::Dark(dark) => b.extend_from_slice(&[b'T', dark.into()]),
            Command::Theme(dark) => {
                b.extend_from_slice(&[b'V', dark.map_or(0, |dark| 1 + u8::from(dark))])
            }
            Command::Answer(id, text) => {
                b.push(b'D');
                b.extend_from_slice(&id.to_le_bytes());
                b.push(text.is_some().into());
                b.extend_from_slice(text.unwrap_or_default().as_bytes());
            }
            Command::Choose(id, paths) => {
                b.push(b'J');
                b.extend_from_slice(&id.to_le_bytes());
                for path in paths {
                    b.extend_from_slice(path.as_bytes());
                    b.push(0);
                }
            }
            Command::Clipboard(text) => {
                b.push(b'Y');
                b.extend_from_slice(text.as_bytes());
            }
            Command::Find { query, max_count } => {
                b.push(b'?');
                b.extend_from_slice(&max_count.to_le_bytes());
                b.extend_from_slice(query.as_bytes());
            }
            Command::FindStep(forward) => b.extend_from_slice(&[b'/', forward.into()]),
            Command::FindClear => b.push(b'\\'),
        }
        let len = (b.len() - 4) as u32;
        b[..4].copy_from_slice(&len.to_le_bytes());
        b
    }
}

pub(super) enum Message {
    Ready,
    Status(Option<String>),
    Url(Option<String>),
    Frame(Frame),
    Frozen(u32, Freeze),
    Answer(u32, Result<String, String>),
    History {
        back: bool,
        forward: bool,
    },
    Moved {
        url: String,
        sent: bool,
    },
    Open(String),
    Called(u16),
    Selected(String),
    Dialog {
        id: u32,
        kind: super::DialogKind,
        message: String,
        default: String,
    },
    Files {
        id: u32,
        multiple: bool,
    },
    /// Text the page wrote to its clipboard (copy or cut).
    Clipboard(String),
    /// Outcome of a find-in-page search.
    Found {
        matched: bool,
        total: u32,
        capped: bool,
    },
    /// The page's own theme ended before the frames after this.
    Unthemed,
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("bad {what} from the page"),
    )
}

struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn u32(&mut self) -> io::Result<u32> {
        let (head, rest) = self
            .0
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("field"))?;
        self.0 = rest;
        Ok(u32::from_le_bytes(*head))
    }

    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or_else(|| invalid("field"))?;
        self.0 = rest;
        Ok(head)
    }
}

fn text(bytes: &[u8]) -> io::Result<Option<String>> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("text"))?;
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

fn bitmap_len(width: u32, height: u32, len: usize) -> io::Result<()> {
    let size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    if width == 0 || height == 0 || size != Some(len) {
        return Err(invalid("frame"));
    }
    Ok(())
}

fn bitmap(width: u32, height: u32, pixels: &[u8]) -> io::Result<Bitmap> {
    bitmap_len(width, height, pixels.len())?;
    Ok(Bitmap {
        width,
        height,
        bgra: pixels.to_vec(),
    })
}

fn read_bytes(socket: &mut impl Read, buf: &mut [u8]) -> io::Result<()> {
    if !buf.is_empty() && !read_exact_or_end(socket, buf)? {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// The next message, or `None` once the helper has closed its end. A
/// helper that couldn't start yields an error of kind `Other` with its
/// reason.
pub(super) fn read(socket: &mut impl Read) -> io::Result<Option<Message>> {
    let mut len = [0; 4];
    if !read_exact_or_end(socket, &mut len)? {
        return Ok(None);
    }
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_MESSAGE {
        return Err(invalid("length"));
    }
    let mut kind = [0; 1];
    read_bytes(socket, &mut kind)?;
    match kind[0] {
        // Read live frame and freeze pixel payloads straight into their final
        // `Vec<u8>` instead of allocating a temporary whole-message buffer and
        // copying 10+ MB per frame.
        b'I' => {
            if len < 17 {
                return Err(invalid("field"));
            }
            let mut hdr = [0; 16];
            read_bytes(socket, &mut hdr)?;
            let mut f = Fields(&hdr);
            let (width, height) = (f.u32()?, f.u32()?);
            let (w, h) = (f.u32()?, f.u32()?);
            let pixel_len = len - 17;
            if width == 0 || height == 0 {
                return Err(invalid("frame"));
            }
            bitmap_len(w, h, pixel_len)?;
            let mut bgra = vec![0; pixel_len];
            read_bytes(socket, &mut bgra)?;
            Ok(Some(Message::Frame(Frame {
                width,
                height,
                bitmap: Bitmap {
                    width: w,
                    height: h,
                    bgra,
                },
            })))
        }
        b'Z' => {
            if len < 22 {
                return Err(invalid("field"));
            }
            let mut hdr = [0; 21];
            read_bytes(socket, &mut hdr)?;
            let mut f = Fields(&hdr);
            let (id, w, h) = (f.u32()?, f.u32()?, f.u32()?);
            let changed = f.take(1)?[0] != 0;
            let before_len = f.u32()? as usize;
            let after_len = f.u32()? as usize;
            let rest_len = len - 22;
            let meta_len = before_len
                .checked_add(after_len)
                .filter(|&n| n <= rest_len)
                .ok_or_else(|| invalid("field"))?;
            let pixel_len = rest_len - meta_len;
            let mut before_buf = vec![0; before_len];
            let mut after_buf = vec![0; after_len];
            read_bytes(socket, &mut before_buf)?;
            read_bytes(socket, &mut after_buf)?;
            let freeze = if w == 0 {
                if pixel_len > 0 {
                    let mut discard = vec![0; pixel_len];
                    read_bytes(socket, &mut discard)?;
                }
                if changed {
                    Freeze::Changed
                } else {
                    Freeze::Failed
                }
            } else {
                let before = text(&before_buf)?.ok_or_else(|| invalid("layout"))?;
                let after = text(&after_buf)?.ok_or_else(|| invalid("layout"))?;
                bitmap_len(w, h, pixel_len)?;
                let mut bgra = vec![0; pixel_len];
                read_bytes(socket, &mut bgra)?;
                let bitmap = Bitmap {
                    width: w,
                    height: h,
                    bgra,
                };
                match crate::shell::browser::capture::reconcile(&before, &after) {
                    Some(layout) => Freeze::Ready(Capture { bitmap, layout }),
                    None => Freeze::Changed,
                }
            };
            Ok(Some(Message::Frozen(id, freeze)))
        }
        other => {
            let mut body = vec![0; len];
            body[0] = other;
            read_bytes(socket, &mut body[1..])?;
            decode(&body).map(Some)
        }
    }
}

pub(super) fn decode(body: &[u8]) -> io::Result<Message> {
    let (&kind, rest) = body.split_first().ok_or_else(|| invalid("message"))?;
    let mut f = Fields(rest);
    Ok(match kind {
        b'R' => Message::Ready,
        b'S' => {
            let some = f.take(1)?[0] != 0;
            let message = text(f.0)?;
            Message::Status(if some {
                Some(message.unwrap_or_default())
            } else {
                None
            })
        }
        b'U' => Message::Url(text(f.0)?),
        b'I' => {
            let (width, height) = (f.u32()?, f.u32()?);
            let (w, h) = (f.u32()?, f.u32()?);
            if width == 0 || height == 0 {
                return Err(invalid("frame"));
            }
            Message::Frame(Frame {
                width,
                height,
                bitmap: bitmap(w, h, f.0)?,
            })
        }
        b'Z' => {
            let (id, w, h) = (f.u32()?, f.u32()?, f.u32()?);
            let changed = f.take(1)?[0] != 0;
            let (before_len, after_len) = (f.u32()?, f.u32()?);
            let before = f.take(before_len as usize)?;
            let after = f.take(after_len as usize)?;
            let freeze = if w == 0 {
                if changed {
                    Freeze::Changed
                } else {
                    Freeze::Failed
                }
            } else {
                let before = text(before)?.ok_or_else(|| invalid("layout"))?;
                let after = text(after)?.ok_or_else(|| invalid("layout"))?;
                let bitmap = bitmap(w, h, f.0)?;
                match crate::shell::browser::capture::reconcile(&before, &after) {
                    Some(layout) => Freeze::Ready(Capture { bitmap, layout }),
                    None => Freeze::Changed,
                }
            };
            Message::Frozen(id, freeze)
        }
        b'E' => {
            let id = f.u32()?;
            let ok = f.take(1)?[0] != 0;
            let text = text(f.0)?.unwrap_or_default();
            Message::Answer(id, if ok { Ok(text) } else { Err(text) })
        }
        b'N' => {
            let flags = f.take(2)?;
            Message::History {
                back: flags[0] != 0,
                forward: flags[1] != 0,
            }
        }
        b'M' => {
            let sent = f.take(1)?[0] != 0;
            Message::Moved {
                url: text(f.0)?.ok_or_else(|| invalid("url"))?,
                sent,
            }
        }
        b'O' => Message::Open(text(f.0)?.ok_or_else(|| invalid("url"))?),
        b'C' => Message::Called(u16::from_le_bytes(
            rest.try_into().map_err(|_| invalid("port"))?,
        )),
        b'K' => Message::Selected(text(f.0)?.unwrap_or_default()),
        b'Y' => Message::Clipboard(text(f.0)?.unwrap_or_default()),
        b'?' => {
            let flags = f.take(2)?;
            let total = f.u32()?;
            Message::Found {
                matched: flags[0] != 0,
                capped: flags[1] != 0,
                total,
            }
        }
        b'D' => {
            let id = f.u32()?;
            let kind = match f.take(1)?[0] {
                0 => super::DialogKind::Alert,
                1 => super::DialogKind::Confirm,
                2 => super::DialogKind::Prompt,
                _ => return Err(invalid("dialog")),
            };
            let n = f.u32()? as usize;
            let message = text(f.take(n)?)?.unwrap_or_default();
            let default = text(f.0)?.unwrap_or_default();
            Message::Dialog {
                id,
                kind,
                message,
                default,
            }
        }
        b'J' => {
            let id = f.u32()?;
            let multiple = f.take(1)?[0] != 0;
            Message::Files { id, multiple }
        }
        b'T' => Message::Unthemed,
        b'X' => {
            let reason = text(f.0)?.unwrap_or_default();
            return Err(io::Error::other(reason));
        }
        _ => return Err(invalid("message")),
    })
}

/// GDK's modifier mask: shift, control, mod1 (alt), and super with mod4.
pub(super) fn modifiers(m: Modifiers) -> u32 {
    let mut mask = 0;
    if m.shift {
        mask |= 1;
    }
    if m.control {
        mask |= 1 << 2;
    }
    if m.alt {
        mask |= 1 << 3;
    }
    if m.platform {
        mask |= (1 << 6) | (1 << 26);
    }
    mask
}

/// The X keysym for a GPUI key name, or for the one character it types.
pub(super) fn keyval(key: &str, text: Option<&str>) -> Option<u32> {
    let named = match key {
        "backspace" => 0xff08,
        "tab" => 0xff09,
        "enter" => 0xff0d,
        "escape" => 0xff1b,
        "home" => 0xff50,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" => 0xff55,
        "pagedown" => 0xff56,
        "end" => 0xff57,
        "insert" => 0xff63,
        "delete" => 0xffff,
        "space" => 0x20,
        _ => match key.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
            Some(n @ 1..=24) => 0xffbd + n,
            _ => 0,
        },
    };
    if named != 0 {
        return Some(named);
    }
    // With control held, `text` can be a control character; the key
    // itself names what was pressed.
    match text {
        Some(text) if !text.chars().all(char::is_control) => char_keyval(text),
        _ => char_keyval(key),
    }
}

/// The keysym that types `text`, when it is one printable character.
fn char_keyval(text: &str) -> Option<u32> {
    let mut chars = text.chars();
    let c = chars.next().filter(|_| chars.next().is_none())? as u32;
    Some(match c {
        0x20..=0x7e | 0xa0..=0xff => c,
        0..=0x1f | 0x7f..=0x9f => return None,
        _ => 0x0100_0000 | c,
    })
}
