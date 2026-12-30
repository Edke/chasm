//! The project's source text: where a type is declared, where it is used and
//! where a text is written. Read as text and not compiled, so what is found
//! is right about declarations and only likely about the rest.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use chasm_protocol::DevicePlace;

use crate::debug_info::{Compiled, Root};

/// A source file larger than this is generated.
pub(crate) const MAX_FILE: u64 = 2 << 20;
/// Uses told of a view.
const USES: usize = 12;

struct File {
    name: String,
    text: String,
    /// `text` with comments and what is in strings as spaces.
    code: String,
    edited: bool,
}

/// The project's files that were compiled into the app.
#[derive(Default)]
pub(crate) struct Code {
    files: Vec<File>,
    declared: HashMap<String, Option<Declared>>,
}

/// A type's declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Declared {
    pub at: DevicePlace,
    /// The line of its `body`, for a SwiftUI view.
    pub body: Option<u32>,
    /// More than one type has the name.
    pub one_of_several: bool,
}

impl Code {
    pub fn read(root: &Root, compiled: &[Compiled]) -> Self {
        let mut built: HashMap<String, (PathBuf, Option<SystemTime>)> = HashMap::new();
        for c in compiled {
            if let Some(name) = root.own(&c.source) {
                built.insert(name, (c.source.clone(), c.built));
            }
        }
        let mut files: Vec<File> = (built.into_iter())
            .filter_map(|(name, (path, built))| {
                let about = fs::metadata(&path).ok().filter(|m| m.len() <= MAX_FILE)?;
                let text = fs::read_to_string(&path).ok()?;
                let edited = built.is_some_and(|b| about.modified().is_ok_and(|at| at > b));
                Some(File::new(name, text, edited))
            })
            .collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        Self {
            files,
            declared: HashMap::new(),
        }
    }

    pub fn edited(&self, file: &str) -> bool {
        (self.files.iter()).any(|f| f.name == file && f.edited)
    }

    /// The declaration of a type named as the runtime does: `App.Row`,
    /// `App.Page.Row`, or `Row in $1234` for a private one.
    pub fn declared(&mut self, name: &str) -> Option<Declared> {
        let short = short(name);
        if let Some(known) = self.declared.get(short) {
            return known.clone();
        }
        let mut found = Vec::new();
        for file in &self.files {
            for at in words(&file.code, short) {
                if is_declaration(&file.code[..at]) {
                    found.push(Declared {
                        at: file.place(at),
                        body: body_after(&file.code, at).map(|b| file.line(b)),
                        one_of_several: false,
                    });
                }
            }
        }
        let several = found.len() > 1;
        let first = found.into_iter().next().map(|d| Declared {
            one_of_several: several,
            ..d
        });
        self.declared.insert(short.to_owned(), first.clone());
        first
    }

    /// Whether the `body` of the view `name` has the word `word`.
    pub fn body_has(&self, name: &str, word: &str) -> bool {
        self.files.iter().any(|file| {
            words(&file.code, short(name)).any(|at| {
                let body = body_after(&file.code, at).filter(|_| is_declaration(&file.code[..at]));
                let block = body.and_then(|b| block(&file.code[b..]));
                block.is_some_and(|b| words(b, word).next().is_some())
            })
        })
    }

    /// Where a view of type `name` is made.
    pub fn uses(&self, name: &str) -> Vec<DevicePlace> {
        let name = short(name);
        let mut uses = Vec::new();
        for file in &self.files {
            for at in words(&file.code, name) {
                let after = file.code[at + name.len()..].trim_start_matches(' ');
                let before = file.code[..at].trim_end();
                let made = after.starts_with(['(', '{']);
                if made && !names_a_type(&file.code[..at]) && !before.ends_with([':', '.', '>']) {
                    uses.push(file.place(at));
                }
            }
        }
        uses.truncate(USES);
        uses
    }

    /// The one place in `file` where `text` is written as a string.
    pub fn written(&self, file: &str, text: &str) -> Option<DevicePlace> {
        if text.trim().len() < 2 {
            return None;
        }
        let file = self.files.iter().find(|f| f.name == file)?;
        let quoted = format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let mut found = file.text.match_indices(&quoted);
        let (at, _) = found.next()?;
        found.next().is_none().then(|| file.place(at))
    }
}

impl File {
    fn new(name: String, text: String, edited: bool) -> Self {
        Self {
            name,
            code: without_text(&text),
            text,
            edited,
        }
    }

    fn line(&self, at: usize) -> u32 {
        self.text.as_bytes()[..at]
            .iter()
            .filter(|b| **b == b'\n')
            .count() as u32
            + 1
    }

    fn place(&self, at: usize) -> DevicePlace {
        let start = self.text[..at].rfind('\n').map_or(0, |n| n + 1);
        DevicePlace {
            file: self.name.clone(),
            line: Some(self.line(at)),
            column: Some(self.text[start..at].chars().count() as u32 + 1),
            function: None,
        }
    }
}

/// `Row` of `App.Row<Int>`, `App.Page.Row` or `App.Row in $1234`.
pub(crate) fn short(name: &str) -> &str {
    let name = name.split([' ', '<']).next().unwrap_or(name);
    name.rsplit('.').next().unwrap_or(name)
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Where `word` stands by itself.
fn words<'a>(code: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    let whole =
        |at: usize| !code[..at].ends_with(is_word) && !code[at + word.len()..].starts_with(is_word);
    (code.match_indices(word).map(|(at, _)| at)).filter(move |at| !word.is_empty() && whole(*at))
}

/// Whether what follows `before` is a type's name before its members.
fn names_a_type(before: &str) -> bool {
    let word = before.trim_end().rsplit(|c: char| !is_word(c)).next();
    is_declaration(before) || word == Some("extension")
}

/// Whether what follows `before` is the name of a new type.
fn is_declaration(before: &str) -> bool {
    let word = before
        .trim_end()
        .rsplit(|c: char| !is_word(c) && c != '@')
        .next();
    let spaced = before.ends_with(char::is_whitespace);
    spaced
        && matches!(
            word,
            Some("struct" | "class" | "enum" | "actor" | "@implementation")
        )
}

/// The first `{…}` in `code`.
fn block(code: &str) -> Option<&str> {
    let open = code.find('{')?;
    let mut depth = 0;
    for (i, c) in code[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return Some(&code[open..=open + i]);
        }
    }
    None
}

/// Where the `body` of the type declared at `at` is.
fn body_after(code: &str, at: usize) -> Option<usize> {
    let open = at + code[at..].find('{')?;
    let mut depth = 0;
    for (i, c) in code[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            'b' if depth == 1 => {
                let here = &code[open + i..];
                let before = code[..open + i].trim_end();
                if here.starts_with("body") && before.ends_with("var") {
                    return Some(open + i);
                }
            }
            _ => {}
        }
        if depth == 0 {
            return None;
        }
    }
    None
}

/// Swift or Objective-C with comments and the inside of strings as spaces,
/// each byte in its place. Code within `\( )` in a string goes too.
pub(crate) fn without_text(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let blank = |out: &mut Vec<u8>, part: &[u8]| {
        out.extend(part.iter().map(|b| if *b == b'\n' { b'\n' } else { b' ' }));
    };
    while i < bytes.len() {
        let rest = &bytes[i..];
        let end = if rest.starts_with(b"//") {
            rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len())
        } else if rest.starts_with(b"/*") {
            comment(rest)
        } else if rest.starts_with(b"\"\"\"") {
            let close = rest[3..].windows(3).position(|w| w == b"\"\"\"");
            close.map_or(rest.len(), |c| c + 6)
        } else if rest[0] == b'"' {
            string(rest)
        } else {
            out.push(rest[0]);
            i += 1;
            continue;
        };
        blank(&mut out, &rest[..end]);
        i += end;
    }
    // Only whole comments and strings were blanked, or up to the end.
    String::from_utf8(out).unwrap_or_default()
}

/// The length of a comment, which may have others in it.
fn comment(rest: &[u8]) -> usize {
    let (mut depth, mut i) = (0, 0);
    while i < rest.len() {
        if rest[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else if rest[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    rest.len()
}

/// The length of a string on one line, with code in it that may have strings
/// of its own.
fn string(rest: &[u8]) -> usize {
    let (mut i, mut depth) = (1, 0);
    while i < rest.len() {
        match rest[i] {
            b'\n' => return i,
            b'\\' if rest.get(i + 1) == Some(&b'(') => {
                depth += 1;
                i += 1;
            }
            b'\\' => i += 1,
            b'(' if depth > 0 => depth += 1,
            b')' if depth > 0 => depth -= 1,
            b'"' if depth > 0 => i += string(&rest[i..]) - 1,
            b'"' => return i + 1,
            _ => {}
        }
        i += 1;
    }
    rest.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_goes_and_places_stay() {
        for text in [
            "a /* b /* c */ d */ e \"x\\\"y\" f",
            "\"\"\"\nstruct A\n\"\"\" b",
            "\"\\(a ? \"b\" : \"c\") d\" e",
            "\"open\nnext",
            "/* never closed é",
        ] {
            let code = without_text(text);
            assert_eq!(code.len(), text.len(), "{text}");
            assert_eq!(code.matches('\n').count(), text.matches('\n').count());
        }
        assert_eq!(
            without_text("a \"\\(b(\"c\"))\" d").trim_start(),
            "a             d"
        );
    }
}
