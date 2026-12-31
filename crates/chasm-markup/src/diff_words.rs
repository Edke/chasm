//! Which words changed between the lines a diff removed and those it added
//! in their place, and which of those lines go beside each other.
//!
//! A block's lines are paired in order, so that the pairs have the most in
//! common in total, and a line with no other line enough like it is left
//! alone. The work for a block is bounded by [`WORK`], whatever its lines
//! are, so it can be done as the block is first drawn.

use std::collections::HashMap;
use std::ops::Range;

/// The least two lines have in common to be marked, as a share of what is
/// in both.
const ALIKE: f32 = 0.6;

/// Steps spent on a block at most: tokens compared and lines weighed
/// against each other. What is left when they are spent isn't marked.
const WORK: usize = 200_000;

/// Tokens that differ between two lines at most, past which they are taken
/// for different.
const EDITS: usize = 256;

/// What a row with one side empty costs, in the letters two lines must have
/// in common to be worth it. A bracket or a short word alike by chance
/// doesn't push the lines around it apart.
const BLANK: f32 = 3.;

/// The parts of a line that changed, as byte ranges in order.
pub type Marks = Vec<Range<usize>>;

/// Whether a marked range in a diff block is on a removed or an added line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkKind {
    Removed,
    Added,
}

/// A word, a run of blanks or a single other character.
struct Token {
    /// The same for the same text anywhere in the block.
    id: u32,
    end: usize,
    /// How much it counts for two lines being alike.
    weight: u32,
}

struct Line<'a> {
    text: &'a str,
    tokens: Vec<Token>,
    weight: u32,
    /// Its tokens' ids and weights by id, repeats summed.
    bag: Vec<(u32, u32)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Word,
    Blank,
    Other,
}

fn kind(c: char) -> Kind {
    match c {
        c if c.is_alphanumeric() || c == '_' => Kind::Word,
        c if c.is_whitespace() => Kind::Blank,
        _ => Kind::Other,
    }
}

impl<'a> Line<'a> {
    fn new(text: &'a str, ids: &mut HashMap<&'a str, u32>) -> Self {
        let mut tokens: Vec<Token> = Vec::new();
        let mut chars = text.char_indices().peekable();
        while let Some((start, c)) = chars.next() {
            let of = kind(c);
            let mut count = 1;
            if of != Kind::Other {
                while chars.next_if(|(_, c)| kind(*c) == of).is_some() {
                    count += 1;
                }
            }
            let end = chars.peek().map_or(text.len(), |(at, _)| *at);
            let next = ids.len() as u32;
            tokens.push(Token {
                id: *ids.entry(&text[start..end]).or_insert(next),
                end,
                // Brackets and commas are in most lines of code, so words
                // tell more.
                weight: match of {
                    Kind::Word => count + 1,
                    Kind::Blank => 0,
                    Kind::Other => 1,
                },
            });
        }
        let mut bag: Vec<(u32, u32)> = (tokens.iter())
            .filter(|t| t.weight > 0)
            .map(|t| (t.id, t.weight))
            .collect();
        bag.sort_unstable();
        bag.dedup_by(|b, a| {
            a.0 == b.0 && {
                a.1 += b.1;
                true
            }
        });
        Self {
            text,
            weight: tokens.iter().map(|t| t.weight).sum(),
            tokens,
            bag,
        }
    }

    fn start(&self, token: usize) -> usize {
        token.checked_sub(1).map_or(0, |t| self.tokens[t].end)
    }
}

/// The share of both lines that `common` in each is.
fn share(a: &Line, b: &Line, common: u32) -> f32 {
    match a.weight + b.weight {
        0 => 0.,
        both => 2. * common as f32 / both as f32,
    }
}

/// The most two lines can have in common: the tokens in both, in any order.
fn most_alike(a: &Line, b: &Line) -> f32 {
    let (mut i, mut j, mut common) = (0, 0, 0);
    while let (Some(x), Some(y)) = (a.bag.get(i), b.bag.get(j)) {
        match x.0.cmp(&y.0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                common += x.1.min(y.1);
                (i, j) = (i + 1, j + 1);
            }
        }
    }
    share(a, b, common)
}

/// Two lines compared: how alike they are and the tokens not in the other.
struct Compared {
    alike: f32,
    changed: [Vec<bool>; 2],
}

/// Compares `a` and `b` by the fewest tokens to take out and put in
/// (Myers), or `None` if they are too different or `work` is spent.
fn compare(a: &Line, b: &Line, work: &mut usize) -> Option<Compared> {
    let same = |i: usize, j: usize| a.tokens[i].id == b.tokens[j].id;
    let (n, m) = (a.tokens.len(), b.tokens.len());
    let mut spend = |steps: usize| {
        *work = work.saturating_sub(steps);
        *work > 0
    };
    // How far in `a` each diagonal got, by the edits made: diagonal `k` is
    // at `(k + d) / 2` of round `d`.
    let mut rounds: Vec<Vec<usize>> = Vec::new();
    'search: for d in 0..=(n + m).min(EDITS) {
        let mut round = Vec::with_capacity(d + 1);
        for at in 0..=d {
            // A diagonal is `added` tokens put in and `at` taken out.
            let added = d - at;
            let last = rounds.last();
            let taken = (at > 0).then(|| last.map_or(0, |l| l[at - 1] + 1));
            let put = (added > 0).then(|| last.map_or(0, |l| l[at]));
            let mut x = taken.into_iter().chain(put).max().unwrap_or(0);
            let from = x;
            while let Some(y) = (x + added).checked_sub(at)
                && x < n
                && y < m
                && same(x, y)
            {
                x += 1;
            }
            if !spend(1 + x - from) {
                return None;
            }
            round.push(x);
            if x >= n && x + added >= m + at {
                rounds.push(round);
                break 'search;
            }
        }
        rounds.push(round);
        if d == EDITS {
            return None;
        }
    }
    let mut changed = [vec![true; n], vec![true; m]];
    let mut common = 0;
    let mut at = rounds.last()?.len() - 1;
    let mut x = n;
    for d in (0..rounds.len()).rev() {
        let added = d - at;
        let taken = (at > 0).then(|| rounds[d - 1][at - 1] + 1);
        let put = (added > 0).then(|| rounds[d - 1][at]);
        let from = taken.into_iter().chain(put).max().unwrap_or(0);
        while x > from {
            x -= 1;
            changed[0][x] = false;
            changed[1][x + added - at] = false;
            common += a.tokens[x].weight;
        }
        if taken == Some(from) && taken >= put {
            at -= 1;
            x = from - 1;
        }
    }
    Some(Compared {
        alike: share(a, b, common),
        changed,
    })
}

/// The changed tokens of `line` as ranges, those with only blanks between
/// them as one. Its indentation is no change to mark.
fn ranges(line: &Line, changed: &[bool]) -> Marks {
    let mut out: Marks = Vec::new();
    let mut blank = false;
    for (i, token) in line.tokens.iter().enumerate() {
        let start = line.start(i);
        if changed[i] {
            match out.last_mut() {
                Some(last) if last.end == start || blank => last.end = token.end,
                _ => out.push(start..token.end),
            }
            blank = true;
        } else {
            blank &= token.weight == 0;
        }
    }
    // The blanks around words aren't marked with them.
    for range in &mut out {
        let words = &line.text[range.clone()];
        if !words.trim().is_empty() {
            range.end -= words.len() - words.trim_end().len();
            range.start += words.len() - words.trim_start().len();
        }
    }
    out.retain(|r| r.start > 0 || !line.text[r.clone()].trim().is_empty());
    out
}

/// A removed line and the added one it goes with.
struct Match {
    old: usize,
    new: usize,
    marks: [Marks; 2],
    /// How much they have in common, about in letters.
    common: f32,
}

/// Lines beside each other, by their index among the removed and the added:
/// either may be missing.
pub type Beside = (Option<usize>, Option<usize>);

/// Lines `old` replaced by `new`: the changed words of each line, and the
/// lines side by side.
pub fn changed(old: &[&str], new: &[&str]) -> ([Vec<Marks>; 2], Vec<Beside>) {
    let mut out = [vec![Marks::new(); old.len()], vec![Marks::new(); new.len()]];
    let matches = paired(old, new);
    let rows = beside(&matches, old.len(), new.len());
    for Match {
        old, new, marks, ..
    } in matches
    {
        let [a, b] = marks;
        out[0][old] = a;
        out[1][new] = b;
    }
    (out, rows)
}

/// Changed word ranges across a unified diff block, in ascending byte order.
///
/// Each contiguous run of `-` lines followed by a contiguous run of `+` lines
/// is compared with [`changed`]. File headers (`--- ` / `+++ ` pairs), `@@`
/// hunk headers, context lines and other non-diff lines end any open run and
/// are left unmarked.
pub fn block_marks(text: &str) -> Vec<(Range<usize>, MarkKind)> {
    struct DiffLine<'a> {
        /// Byte offset in `text` of the first byte after `-` or `+`.
        content_start: usize,
        content: &'a str,
    }

    let lines: Vec<(usize, &str)> = {
        let mut out = Vec::new();
        let mut offset = 0;
        for line in text.split('\n') {
            let trimmed = line.strip_suffix('\r').unwrap_or(line);
            out.push((offset, trimmed));
            offset += line.len() + 1;
        }
        out
    };

    let mut out = Vec::new();
    let mut removed: Vec<DiffLine<'_>> = Vec::new();
    let mut added: Vec<DiffLine<'_>> = Vec::new();

    let flush = |removed: &mut Vec<DiffLine<'_>>,
                 added: &mut Vec<DiffLine<'_>>,
                 out: &mut Vec<(Range<usize>, MarkKind)>| {
        if !removed.is_empty() && !added.is_empty() {
            let old: Vec<&str> = removed.iter().map(|l| l.content).collect();
            let new: Vec<&str> = added.iter().map(|l| l.content).collect();
            let ([old_marks, new_marks], _) = changed(&old, &new);
            for (line, marks) in removed.iter().zip(old_marks) {
                for r in marks {
                    out.push((
                        line.content_start + r.start..line.content_start + r.end,
                        MarkKind::Removed,
                    ));
                }
            }
            for (line, marks) in added.iter().zip(new_marks) {
                for r in marks {
                    out.push((
                        line.content_start + r.start..line.content_start + r.end,
                        MarkKind::Added,
                    ));
                }
            }
        }
        removed.clear();
        added.clear();
    };

    let is_from_header = |s: &str| s.starts_with("--- ") || s.starts_with("---\t");
    let is_to_header = |s: &str| s.starts_with("+++ ") || s.starts_with("+++\t");

    let mut i = 0;
    while i < lines.len() {
        let (start, line) = lines[i];
        if is_from_header(line) && lines.get(i + 1).is_some_and(|(_, next)| is_to_header(next)) {
            flush(&mut removed, &mut added, &mut out);
            i += 2;
            continue;
        }
        if let Some(content) = line.strip_prefix('-') {
            if !added.is_empty() {
                flush(&mut removed, &mut added, &mut out);
            }
            removed.push(DiffLine {
                content_start: start + 1,
                content,
            });
        } else if let Some(content) = line.strip_prefix('+') {
            if !removed.is_empty() {
                added.push(DiffLine {
                    content_start: start + 1,
                    content,
                });
            }
        } else {
            flush(&mut removed, &mut added, &mut out);
        }
        i += 1;
    }
    flush(&mut removed, &mut added, &mut out);
    out
}

/// `old` lines beside `new` ones: those of `matches` in one row, where that
/// is worth the blanks it takes, and the lines between them beside each
/// other from the top, so that what one side has more of is in one piece.
fn beside(matches: &[Match], old: usize, new: usize) -> Vec<Beside> {
    // How far down the added side is moved against the removed one: each
    // step of it is a blank.
    let shift = |m: &Match| m.new as f32 - m.old as f32;
    let end = new as f32 - old as f32;
    // The best that can be had up to each match with it in a row, and the
    // one in a row before it.
    let mut best: Vec<(f32, Option<usize>)> = Vec::with_capacity(matches.len());
    for (k, m) in matches.iter().enumerate() {
        let mut most = (-BLANK * shift(m).abs(), None);
        for (before, (so_far, _)) in best.iter().enumerate() {
            let worth = so_far - BLANK * (shift(m) - shift(&matches[before])).abs();
            if worth > most.0 {
                most = (worth, Some(before));
            }
        }
        best.push((most.0 + matches[k].common, most.1));
    }
    let mut most = (-BLANK * end.abs(), None);
    for (k, (so_far, _)) in best.iter().enumerate() {
        let worth = so_far - BLANK * (end - shift(&matches[k])).abs();
        if worth > most.0 {
            most = (worth, Some(k));
        }
    }
    let mut kept = Vec::new();
    let mut at = most.1;
    while let Some(k) = at {
        kept.push((matches[k].old, matches[k].new));
        at = best[k].1;
    }
    let mut out = Vec::with_capacity(old.max(new));
    let (mut i, mut j) = (0, 0);
    let mut between = |a: usize, b: usize, then: Option<Beside>| {
        out.extend((0..(a - i).max(b - j)).map(|k| {
            let at = |from: usize, to: usize| (from + k < to).then_some(from + k);
            (at(i, a), at(j, b))
        }));
        out.extend(then);
        (i, j) = (a + 1, b + 1);
    };
    for (a, b) in kept.into_iter().rev() {
        between(a, b, Some((Some(a), Some(b))));
    }
    between(old, new, None);
    out
}

/// The lines of `old` and `new` that go together, in order.
fn paired(old: &[&str], new: &[&str]) -> Vec<Match> {
    let bytes: usize = old.iter().chain(new).map(|l| l.len()).sum();
    let cells = old.len() * new.len();
    if cells == 0 || bytes > WORK || cells > WORK / 20 {
        return Vec::new();
    }
    let mut ids = HashMap::new();
    let old: Vec<Line> = old.iter().map(|l| Line::new(l, &mut ids)).collect();
    let new: Vec<Line> = new.iter().map(|l| Line::new(l, &mut ids)).collect();
    let mut work = WORK;
    let mut compared: Vec<Option<Compared>> = Vec::with_capacity(cells);
    for a in &old {
        for b in &new {
            work = work.saturating_sub(1 + (a.bag.len() + b.bag.len()) / 4);
            compared.push(
                (work > 0 && most_alike(a, b) >= ALIKE)
                    .then(|| compare(a, b, &mut work))
                    .flatten()
                    .filter(|c| c.alike >= ALIKE),
            );
        }
    }
    // The most in common from each pair of lines on.
    let wide = new.len() + 1;
    let mut best = vec![0f32; (old.len() + 1) * wide];
    let alike = |i: usize, j: usize| compared[i * new.len() + j].as_ref().map(|c| c.alike);
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            let skip = best[(i + 1) * wide + j].max(best[i * wide + j + 1]);
            let both = alike(i, j).map_or(0., |s| s + best[(i + 1) * wide + j + 1]);
            best[i * wide + j] = skip.max(both);
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() && j < new.len() {
        let here = best[i * wide + j];
        if let Some(c) = &compared[i * new.len() + j]
            && c.alike + best[(i + 1) * wide + j + 1] >= here
        {
            out.push(Match {
                old: i,
                new: j,
                marks: [
                    ranges(&old[i], &c.changed[0]),
                    ranges(&new[j], &c.changed[1]),
                ],
                common: c.alike * (old[i].weight + new[j].weight) as f32 / 2.,
            });
            (i, j) = (i + 1, j + 1);
        } else if best[(i + 1) * wide + j] >= here {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `old` replaced by `new`, each line's changed words in brackets.
    fn marked(old: &[&str], new: &[&str]) -> [Vec<String>; 2] {
        let show = |lines: &[&str], marks: &[Marks]| {
            (lines.iter().zip(marks))
                .map(|(line, marks)| {
                    let mut line = line.to_string();
                    for range in marks.iter().rev() {
                        line.insert(range.end, ']');
                        line.insert(range.start, '[');
                    }
                    line
                })
                .collect()
        };
        let ([a, b], _) = changed(old, new);
        [show(old, &a), show(new, &b)]
    }

    #[track_caller]
    fn one(old: &str, new: &str) {
        let plain = |s: &str| s.replace(['[', ']'], "");
        assert_eq!(
            marked(&[&plain(old)], &[&plain(new)]),
            [vec![old.to_owned()], vec![new.to_owned()]]
        );
    }

    /// Annotates `text` with `[-...]` for removed marks and `[+...]` for added marks.
    fn annotate(text: &str) -> String {
        let marks = block_marks(text);
        let mut out = text.to_owned();
        for (range, kind) in marks.iter().rev() {
            let prefix = match kind {
                MarkKind::Removed => "[-",
                MarkKind::Added => "[+",
            };
            out.insert(range.end, ']');
            out.insert_str(range.start, prefix);
        }
        out
    }

    #[test]
    fn whole_words_are_marked() {
        one("unwrap_or([30])", "unwrap_or([60])");
        one("let [first] = next(a);", "let [last] = next(a);");
        one("fn go(a: u32) {", "fn go(a: u32[, b: u32]) {");
        one("the [größte] ünit of it", "the [kleinste] ünit of it");
        one("a word [waiting] here", "a word [next in] here");
        // Words changed next to each other are one mark.
        one(
            "a reader waits [for the] lock",
            "a reader waits [on no] lock",
        );
    }

    #[test]
    fn a_word_in_a_very_long_line_is_marked_and_too_much_is_left_alone() {
        let long: Vec<String> = (0..10_000).map(|i| format!("w{i}")).collect();
        let old = long.join(" ");
        let new = old.replace("w5000 ", "other ");
        let ([a, b], _) = changed(&[&old], &[&new]);
        assert_eq!(&old[a[0][0].clone()], "w5000");
        assert_eq!(&new[b[0][0].clone()], "other");

        let many: Vec<&str> = long.iter().map(String::as_str).collect();
        assert!(paired(&many, &many).is_empty());
        let (_, rows) = changed(&many, &many);
        assert!((rows.iter().enumerate()).all(|(k, row)| *row == (Some(k), Some(k))));
    }

    /// `old` beside `new`, a row a line.
    fn rows(old: &[&str], new: &[&str]) -> Vec<String> {
        let (_, rows) = changed(old, new);
        // Each line is in one row, in order.
        assert!(rows.iter().filter_map(|r| r.0).eq(0..old.len()));
        assert!(rows.iter().filter_map(|r| r.1).eq(0..new.len()));
        (rows.iter())
            .map(|(a, b)| {
                let text =
                    |at: &Option<usize>, of: &[&str]| at.map_or("-".into(), |k| of[k].to_string());
                format!("{} | {}", text(a, old), text(b, new))
            })
            .collect()
    }

    #[test]
    fn lines_alike_are_beside_each_other_and_blanks_between_them_in_one_piece() {
        assert_eq!(
            rows(
                &["first(one);", "removed();", "last_of_them(1);"],
                &["first(two);", "a", "b", "c", "last_of_them(2);", "d"],
            ),
            [
                "first(one); | first(two);",
                "removed(); | a",
                "- | b",
                "- | c",
                "last_of_them(1); | last_of_them(2);",
                "- | d",
            ]
        );
    }

    #[test]
    fn block_marks_paragraphs_headers_multilines_and_rewrites() {
        // Bold markers removed from a paragraph.
        let bold = "-Chasm runs the coding agent CLIs you already have installed (**Claude Code**, **Codex**).\n\
                    +Chasm runs the coding agent CLIs you already have installed (Claude Code, Codex).";
        assert_eq!(
            annotate(bold),
            "-Chasm runs the coding agent CLIs you already have installed ([-**]Claude Code[-**], [-**]Codex[-**]).\n\
             +Chasm runs the coding agent CLIs you already have installed (Claude Code, Codex)."
        );

        // Nearly rewritten paragraph marks nothing.
        let rewrite = "-The old architecture synced state over a polling loop every five seconds.\n\
                       +Events now stream directly over Unix sockets whenever a worker finishes.";
        assert!(block_marks(rewrite).is_empty());

        // File headers and @@ lines are skipped; multi-line runs pair in order.
        let patch = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,4 +1,5 @@
 context line
-let first = 1;
-let second = old_name();
+let first = 2;
+let extra = true;
+let second = new_name();
 end";
        assert_eq!(
            annotate(patch),
            "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -1,4 +1,5 @@
 context line
-let first = [-1];
-let second = [-old_name]();
+let first = [+2];
+let extra = true;
+let second = [+new_name]();
 end"
        );
    }
}
