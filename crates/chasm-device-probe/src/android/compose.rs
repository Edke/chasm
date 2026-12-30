//! Compose runtime SourceInformation and the call cursor from SlotTree.
//! A call consumes a location in its parent, then opens its own context.

use super::RawComposeGroup;

pub(super) fn package_hash(package: &str) -> i32 {
    package
        .encode_utf16()
        .fold(0i32, |hash, c| {
            hash.wrapping_mul(31).wrapping_add(i32::from(c))
        })
        .wrapping_abs()
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SourceLocation<'a> {
    pub file: &'a str,
    pub package_hash: i32,
    pub function: Option<&'a str>,
    pub line: Option<u32>,
    pub offset: Option<u32>,
    pub length: Option<u32>,
}

#[derive(Default)]
struct Context<'a> {
    call: bool,
    name: Option<&'a str>,
    locations: Vec<SourceLocation<'a>>,
    repeat: Option<usize>,
    next: usize,
    file: Option<(&'a str, i32)>,
    function: Option<&'a str>,
}

fn section(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&s[1..i], &s[i + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

impl<'a> Context<'a> {
    fn parse(mut s: &'a str, parent: Option<&Self>) -> Option<Self> {
        let mut ctx = Self::default();
        if let Some(rest) = s.strip_prefix('C') {
            ctx.call = true;
            s = rest.strip_prefix('C').unwrap_or(rest);
            if s.starts_with('(') {
                let (name, rest) = section(s)?;
                ctx.name = (!name.is_empty()).then_some(name);
                s = rest;
            }
        }
        // Parameter types can contain ':' and future sections can nest.
        while matches!(s.as_bytes(), [letter, b'(', ..] if letter.is_ascii_alphabetic()) {
            s = section(&s[1..])?.1;
        }
        let (positions, file) = s.split_once(':').unwrap_or((s, ""));
        let (file, hash) = file.split_once('#').unwrap_or((file, ""));
        let inherited = parent.and_then(|p| p.file);
        ctx.file = if file.is_empty() {
            inherited
        } else {
            Some((file, i32::from_str_radix(hash, 36).unwrap_or(-1)))
        };
        ctx.function = ctx.name.or_else(|| {
            parent
                .filter(|p| p.file == ctx.file)
                .and_then(|p| p.function)
        });
        let (file, package_hash) = ctx.file.unwrap_or(("", -1));
        let mut line = None;
        for mut position in positions.split_terminator(',') {
            if let Some(rest) = position.strip_prefix('*') {
                ctx.repeat.get_or_insert(ctx.locations.len());
                position = rest;
            }
            let (number, span) = position
                .split_once('@')
                .map_or((position, None), |(n, s)| (n, Some(s)));
            if !number.is_empty() {
                line = Some(number.parse::<u32>().ok()?.checked_add(1)?);
            }
            let mut offset = None;
            let mut length = None;
            if let Some(span) = span {
                let mut pieces = span.splitn(2, 'L');
                offset = Some(pieces.next()?.parse().ok()?);
                length = pieces.next().map(str::parse).transpose().ok()?;
            }
            ctx.locations.push(SourceLocation {
                file,
                package_hash,
                function: ctx.function,
                line,
                offset,
                length,
            });
        }
        Some(ctx)
    }

    fn take(&mut self) -> Option<SourceLocation<'a>> {
        if self.next == self.locations.len() {
            self.next = self.repeat?;
        }
        let location = *self.locations.get(self.next)?;
        self.next += 1;
        Some(location)
    }
}

pub(super) struct Group<'a> {
    pub name: Option<&'a str>,
    pub site: Option<SourceLocation<'a>>,
    pub frame: Option<[i32; 4]>,
}

pub(super) fn groups(raw: &[RawComposeGroup]) -> Vec<Group<'_>> {
    let mut contexts: Vec<Context> = Vec::with_capacity(raw.len());
    let mut groups = Vec::with_capacity(raw.len());
    for group in raw {
        let parent = group.parent.and_then(|i| contexts.get_mut(i as usize));
        let ctx = Context::parse(
            group.source_info.as_deref().unwrap_or_default(),
            parent.as_deref(),
        )
        .unwrap_or_default();
        let site = if ctx.call {
            parent.and_then(Context::take)
        } else {
            None
        };
        groups.push(Group {
            name: ctx.name,
            site,
            frame: group.frame,
        });
        contexts.push(ctx);
    }
    for i in (0..raw.len()).rev() {
        if let Some(p) = raw[i].parent.map(|p| p as usize).filter(|&p| p < i)
            && raw[p].frame.is_none()
            && let Some(frame) = groups[i].frame
        {
            groups[p].frame = Some(groups[p].frame.map_or(frame, |other| union(other, frame)));
        }
    }
    groups
}

fn union([x, y, w, h]: [i32; 4], [a, b, c, d]: [i32; 4]) -> [i32; 4] {
    let left = x.min(a);
    let top = y.min(b);
    [
        left,
        top,
        x.saturating_add(w)
            .max(a.saturating_add(c))
            .saturating_sub(left),
        y.saturating_add(h)
            .max(b.saturating_add(d))
            .saturating_sub(top),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inline_loop_repeats_only_the_tail() {
        assert_eq!(
            package_hash("androidx.compose.runtime"),
            i32::from_str_radix("9igjgp", 36).unwrap()
        );
        let mut ctx = Context::parse(
            "CC(Feed)P(0:c#Foo)N(x)Z(a(b))4@1L2,*8@9L3,@12L5:Feed.kt#9igjgp",
            None,
        )
        .unwrap();
        assert!(ctx.call);
        assert_eq!(ctx.name, Some("Feed"));
        assert_eq!(ctx.take().unwrap().line, Some(5));
        for _ in 0..3 {
            let item = ctx.take().unwrap();
            assert_eq!(
                (item.line, item.offset, item.length),
                (Some(9), Some(9), Some(3))
            );
            assert_eq!(ctx.take().unwrap().line, Some(9));
        }
    }
}
