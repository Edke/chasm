//! Past sessions of every harness chasm knows, chasm-started or not, and the
//! full-text index over them.
//!
//! An [`Adapter`] knows one harness's files: where its transcripts are
//! ([`Adapter::discover`]), how to read one line of one into the common
//! [`Parsed`] model of titles, user prompts, assistant replies and the
//! tools the assistant called ([`Adapter::line`]), and how to continue a
//! session in a terminal ([`Adapter::resume`]). Tool output and
//! reasoning are never read into it, and a call's input only in part.
//!
//! [`index::Index`] keeps that model in SQLite with FTS5. It remembers how
//! far it read each file ([`cursor::Cursor`]), so a file that grew is read
//! from where it was left, and one rewritten is read again whole.
//! [`index::Searcher`] answers queries as the user types.
//!
//! The harnesses' files are only ever read here; [`Adapter::deleted`]
//! names what deleting a session moves to the Trash, which chasmd does.

pub mod adapters;
pub mod agy;
pub mod cursor;
pub mod index;
pub mod opencode;
mod snippet;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use adapters::{
    Adapter, Changes, Store, Stores, Watched, adapters, adapters_with, codex_rollout,
    pi_session_file,
};
pub use chasm_model::{Harness, ToolKind};

/// Who said an indexed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
    /// A tool the assistant called: its text is a [`ToolCall`] as JSON.
    /// Never searched.
    Tool,
    /// A change to the agent's context, a compaction or a reset: its text
    /// is a [`Notice`](chasm_model::Notice) as JSON. Never searched.
    Notice,
}

impl Role {
    pub fn as_i64(self) -> i64 {
        match self {
            Self::User => 0,
            Self::Assistant => 1,
            Self::Tool => 2,
            Self::Notice => 3,
        }
    }

    pub fn from_i64(n: i64) -> Self {
        match n {
            0 => Self::User,
            2 => Self::Tool,
            3 => Self::Notice,
            _ => Self::Assistant,
        }
    }
}

/// A tool call as indexed: enough of it to name what it worked on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: ToolKind,
    /// The harness's name of the tool.
    pub name: String,
    /// Its input, with the keys chasm's renderers read, cut short
    /// ([`bounded`]).
    pub input: serde_json::Value,
}

/// `v` cut to what a one-line summary of a call reads: strings to 300
/// bytes, lists to 8 entries, objects to 16 keys, three levels deep.
pub fn bounded(v: &serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    fn cut(v: &Value, depth: usize) -> Value {
        match v {
            Value::String(s) if s.len() > 300 => {
                Value::String(format!("{}…", &s[..s.floor_char_boundary(300)]))
            }
            Value::Array(_) | Value::Object(_) if depth == 0 => Value::Null,
            Value::Array(a) => Value::Array(a.iter().take(8).map(|v| cut(v, depth - 1)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .take(16)
                    .map(|(k, v)| (k.clone(), cut(v, depth - 1)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
    cut(v, 3)
}

/// Bytes of a message indexed; the rest of a longer one, a paste or an
/// attached file, isn't.
pub const MAX_TEXT: usize = 32 * 1024;

/// One user prompt or assistant reply, as plain text, a tool call or a
/// context notice.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub role: Role,
    /// When it was written, in Unix milliseconds, if the line says.
    pub at_ms: Option<i64>,
    pub text: String,
}

/// What lines of one transcript told: its session's identity and place,
/// and its messages, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The harness's own ID of the session.
    pub native_id: Option<String>,
    pub cwd: Option<String>,
    /// The session's name, the latest one given.
    pub title: Option<String>,
    pub items: Vec<Item>,
    /// The latest time any line carried, messages or not.
    pub last_ms: Option<i64>,
}

impl Parsed {
    fn saw(&mut self, at_ms: Option<i64>) {
        if let Some(at) = at_ms {
            self.last_ms = Some(self.last_ms.map_or(at, |l| l.max(at)));
        }
    }

    fn push_tool(
        &mut self,
        at_ms: Option<i64>,
        tool: ToolKind,
        name: &str,
        input: &serde_json::Value,
    ) {
        let call = ToolCall {
            tool,
            name: name.to_owned(),
            input: bounded(input),
        };
        self.saw(at_ms);
        self.items.push(Item {
            role: Role::Tool,
            at_ms,
            text: serde_json::to_string(&call).expect("a call encodes"),
        });
    }

    fn push_notice(&mut self, at_ms: Option<i64>, notice: &chasm_model::Notice) {
        self.saw(at_ms);
        self.items.push(Item {
            role: Role::Notice,
            at_ms,
            text: serde_json::to_string(notice).expect("a notice encodes"),
        });
    }

    /// Keeps `text`, of a user's browser note only the comment
    /// ([`chasm_model::browser_note::shown`]).
    fn push(&mut self, role: Role, at_ms: Option<i64>, text: &str) {
        let text = match role {
            Role::User => chasm_model::browser_note::shown(text),
            _ => text,
        };
        let mut text = text.trim();
        if text.len() > MAX_TEXT {
            let mut end = MAX_TEXT;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text = &text[..end];
        }
        if !text.is_empty() {
            self.saw(at_ms);
            self.items.push(Item {
                role,
                at_ms,
                text: text.to_owned(),
            });
        }
    }
}

/// A transcript file an adapter found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub harness: Harness,
    pub path: PathBuf,
    /// zstd-compressed: it is read whole whenever it changes.
    pub compressed: bool,
    /// The session's ID when the file's place says it, before any line is
    /// read.
    pub native_id: Option<String>,
}

/// What an indexed session is, for continuing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRef<'a> {
    pub native_id: &'a str,
    pub cwd: Option<&'a str>,
    /// The file it was indexed from.
    pub path: &'a Path,
}

/// Whether `id` can be a harness's session ID: the characters of a UUID
/// or a file name stem, starting with a letter or digit, so it passes to a
/// resume command as one argument and never as an option.
pub fn native_id_ok(id: &str) -> bool {
    id.len() <= 128
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

/// `argv` as one `sh -c` argument.
pub fn shell_command(argv: &[String]) -> String {
    argv.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// `s` as one word of a POSIX shell command line.
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@%+,".contains(&b));
    if plain {
        s.to_owned()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// `dir` with its symlinks resolved, as worktrees are listed, so a session
/// run through a link belongs where its target does. A directory that is
/// gone resolves through its deepest ancestor still there; a relative or
/// unresolvable one stays as it is.
pub fn canonical_dir(dir: &str) -> String {
    let path = Path::new(dir);
    if !path.is_absolute() {
        return dir.to_owned();
    }
    for base in path.ancestors() {
        if let Ok(real) = chasm_core::os::canonicalize(base) {
            let rest = path.strip_prefix(base).expect("an ancestor");
            let real = if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
            return match real.into_os_string().into_string() {
                Ok(s) => s,
                Err(_) => dir.to_owned(),
            };
        }
    }
    dir.to_owned()
}

/// The user's home directory.
pub use chasm_core::os::home_dir as home;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_words_are_quoted_only_when_needed() {
        let argv = ["pi", "--session", "/a b/it's.jsonl"].map(str::to_owned);
        assert_eq!(shell_command(&argv), r"pi --session '/a b/it'\''s.jsonl'");
        assert_eq!(shell_quote(""), "''");
    }
}
