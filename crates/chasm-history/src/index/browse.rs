//! Browsing the index a page at a time: every session a [`Filter`] lists,
//! most recently active first, or those that match a query, best match
//! first or by activity ([`Order`]), and a session's messages a page at a
//! time from the newest.
//!
//! A page holds the sessions after the last one of the page before in one
//! total order: the score of a query's best match first, `last_ms`, then
//! the session's row ID, all descending. Without a query, paging never
//! skips or repeats a session that didn't change meanwhile; nor does it
//! with one, while the pages are read one after another: they are cut from
//! one ranking ([`super::rank`]). Sessions listed only because they mention
//! a directory ([`Filter::mentions`]) come after the rest, in that same
//! order.

use std::collections::{HashMap, HashSet};

use rusqlite::OptionalExtension;

use super::rank::{Candidate, Ranked, Ranking};
use super::{
    COUNTS_SQL, Hit, Result, SCAN_CAP, Searcher, Snippet, TIME_SHIFT, TitleMatch, row_hit,
};
use crate::snippet::{self, Word};
use crate::{Harness, Role};

/// Which sessions a browse lists.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub harness: Option<Harness>,
    /// Last active at or after this time, in Unix milliseconds.
    pub since_ms: Option<i64>,
    /// Last active before this time.
    pub until_ms: Option<i64>,
    /// Where they ran; `None` lists sessions wherever they ran.
    pub scope: Option<Scope>,
    /// A directory whose mention in a prompt or reply lists a session that
    /// ran outside `scope` too, after those inside; see [`Mention`].
    pub mentions: Option<String>,
    /// Sessions other tools started are listed too ([`super::hidden`]);
    /// side chats' never are.
    pub hidden: bool,
    /// Only this profile's sessions; `None` lists every session, those of
    /// no known profile among them.
    pub profile: Option<String>,
    /// Only these sessions, by harness and native ID; `None` lists any.
    pub only: Option<Vec<(Harness, String)>>,
}

/// The order a browse lists the sessions a query matches in. Without a
/// query it is always [`Order::Newest`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// Most recently active first.
    #[default]
    Newest,
    /// Best match first.
    Best,
}

/// Which directories' sessions are listed, by the directories that hold
/// them: a session belongs to the deepest root that is its directory or
/// contains it, or, for an exact root, that is its directory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// Each root, with whether its sessions are listed.
    pub roots: Vec<(String, bool)>,
    /// The roots that hold only their own directory: a folder project's
    /// folder, whose sessions are only those started in it.
    pub exact: Vec<String>,
    /// Whether sessions under no root are, those with no known directory
    /// among them.
    pub others: bool,
}

impl Scope {
    /// Whether a session that ran in `cwd` (empty when unknown) is listed.
    pub fn admits(&self, cwd: &str) -> bool {
        let holds = |root: &str| {
            let exact = self.exact.iter().any(|e| e == root);
            // `/` holds every known directory.
            let root = root.trim_end_matches('/');
            !cwd.is_empty()
                && cwd
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.is_empty() || (!exact && rest.starts_with('/')))
        };
        self.roots
            .iter()
            .filter(|(root, _)| holds(root))
            .max_by_key(|(root, _)| root.trim_end_matches('/').len())
            .map_or(self.others, |&(_, admitted)| admitted)
    }
}

/// How prompts and replies name a directory: by the end of its path, since
/// they shorten what is before it.
///
/// That is its last two components, or more while the first of them is a
/// directory every repository's worktrees may be in, as in
/// `acme/.worktrees/fix`: `.worktrees/fix` alone names another's as well.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mention(String);

impl Mention {
    fn of(path: &str) -> Self {
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let mut from = parts.len().saturating_sub(2);
        while from > 0 && (parts[from].starts_with('.') || parts[from] == "worktrees") {
            from -= 1;
        }
        Self(parts[from..].join("/"))
    }

    /// The FTS5 phrase of its words, which every mention matches; none
    /// without a word to find.
    fn phrase(&self) -> Option<String> {
        let words: Vec<&str> = (self.0.split(|c: char| !c.is_alphanumeric()))
            .filter(|w| !w.is_empty())
            .collect();
        (!words.is_empty()).then(|| format!("\"{}\"", words.join(" ")))
    }

    /// Whether `text` names the directory or something in it, not one
    /// whose name only starts or ends the same, as `fix-2` for `fix`.
    fn is_in(&self, text: &str) -> bool {
        let in_name = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_');
        text.match_indices(&self.0).any(|(at, found)| {
            let before = text[..at].chars().next_back();
            let mut after = text[at + found.len()..].chars();
            let starts = before.is_none_or(|c| !in_name(c) && c != '.');
            let ends = match after.next() {
                // A sentence's end, not an extension.
                Some('.') => after.next().is_none_or(|c| !in_name(c)),
                Some(c) => !in_name(c),
                None => true,
            };
            starts && ends
        })
    }
}

/// Where a page ends: the next page starts after this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    pub last_ms: i64,
    /// The session's row ID, which orders sessions active at the same
    /// time.
    pub id: i64,
    /// It is listed for [`Filter::mentions`], after every session of the
    /// scope.
    pub mentioning: bool,
    /// What it scored, in a listing by [`Order::Best`].
    pub score: Option<i64>,
}

/// One page of a browse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub hits: Vec<Hit>,
    /// Where the next page starts; `None` on the last.
    pub next: Option<Position>,
}

/// One indexed prompt or reply of a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    /// Its place in the index: later messages have greater IDs.
    pub id: i64,
    pub role: Role,
    pub at_ms: i64,
    pub text: String,
}

/// A page of a session's messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Messages {
    /// Oldest first.
    pub messages: Vec<Message>,
    /// Messages before the first one are indexed.
    pub earlier: bool,
}

/// Messages of a session read at most for its snippet, newest first.
const SNIPPET_SCAN: i64 = 400;
/// Global `items_fts` matches scanned per query word for a browse page
/// before falling back to per-session `items_timeline` scans.
const SNIPPET_FTS_LIMIT: usize = 2048;

struct FtsWordHits {
    /// True when the global `items_fts` scan hit [`SNIPPET_FTS_LIMIT`].
    truncated: bool,
    /// Matching item IDs (newest first, up to [`SNIPPET_SCAN`]) per session
    /// on the current browse page.
    by_session: HashMap<i64, Vec<i64>>,
}

/// Bytes of messages past which a page reaches back no further
/// ([`Searcher::messages_page`]).
const REACH_BYTES: usize = 4 << 20;

/// The columns [`row_hit`] reads, before [`COUNTS_SQL`]'s.
const COLUMNS: &str = "s.harness, s.native_id, s.title, s.cwd, s.path, s.last_ms, s.profile_id";

/// Session `s` ran in the scope.
const INSIDE: &str = "s.cwd IN (SELECT value FROM json_each(:cwds))";
const INSIDE_OR_MENTIONING: &str = "(s.cwd IN (SELECT value FROM json_each(:cwds)) \
     OR s.id IN (SELECT value FROM json_each(:mentioning)))";
/// Session `s` is after the last page's, with those in the scope first.
const AFTER_WITH_MENTIONING: &str = "(s.cwd IN (SELECT value FROM json_each(:cwds)), \
     s.last_ms, s.id) < (:after_inside, :after_ms, :after_id)";

/// Where `row` is in a listing by `order`: the greatest first.
fn place(row: &Ranked, order: Order) -> (bool, i64, i64, i64) {
    let score = match order {
        Order::Best => row.score,
        Order::Newest => 0,
    };
    (row.inside, score, row.last_ms, row.id)
}

impl Searcher {
    /// Up to `limit` sessions after `after` that match `query` and
    /// `filter`, most recently active first, those only mentioning
    /// [`Filter::mentions`] last. A session matches when its title,
    /// directory and messages together contain the words of the query, in
    /// any spacing, the last as a prefix while it is being typed; one
    /// missing a word only when it matches nearly as well as the best. An
    /// empty query matches every session.
    pub fn browse(
        &self,
        query: &str,
        filter: &Filter,
        after: Option<Position>,
        limit: usize,
    ) -> Result<Page> {
        self.browse_with_titles(query, filter, Order::Newest, after, limit, &[])
    }

    /// Like [`Self::browse`], in `order` and including matches on Chasm's
    /// session names.
    pub fn browse_with_titles(
        &self,
        query: &str,
        filter: &Filter,
        order: Order,
        after: Option<Position>,
        limit: usize,
        titles: &[TitleMatch],
    ) -> Result<Page> {
        // Every read below sees one commit of the indexer.
        let _snapshot = self.conn.unchecked_transaction()?;
        if after.is_some()
            && let Some(ranking) = &*self.ranking.borrow()
            && (ranking.query.as_str(), &ranking.filter, ranking.order) == (query, filter, order)
        {
            return self.ranked_page(ranking, after, limit);
        }
        let words = self.words(query)?;
        let cwds = filter
            .scope
            .as_ref()
            .map(|scope| self.admitted(scope))
            .transpose()?;
        let mentioning = match (&cwds, &filter.mentions) {
            (Some(_), Some(path)) => Some(self.mentioning(&Mention::of(path))?),
            _ => None,
        };
        let only = filter.only.as_ref().map(|only| {
            let ids: Vec<_> = only.iter().map(|(h, id)| (h.as_str(), id)).collect();
            serde_json::to_string(&ids).expect("strings encode")
        });
        // Only the filters set, so SQLite seeks to the cursor in
        // `sessions_recent` rather than reading every session before it.
        let harness = filter.harness.map(Harness::as_str);
        let after_ms = after.map(|a| a.last_ms);
        let after_id = after.map(|a| a.id);
        let after_inside = after.map(|a| !a.mentioning);
        let limit_param = limit as i64 + 1;
        let mut conds = vec!["1"];
        conds.push(match filter.hidden {
            true => super::NOT_SIDE_CHAT,
            false => super::VISIBLE,
        });
        let mut params: Vec<(&str, &dyn rusqlite::ToSql)> = Vec::new();
        if let Some(harness) = &harness {
            conds.push("s.harness = :harness");
            params.push((":harness", harness));
        }
        if let Some(profile) = &filter.profile {
            conds.push("s.profile_id = :profile");
            params.push((":profile", profile));
        }
        if let Some(since) = &filter.since_ms {
            conds.push("s.last_ms >= :since");
            params.push((":since", since));
        }
        if let Some(until) = &filter.until_ms {
            conds.push("s.last_ms < :until");
            params.push((":until", until));
        }
        if let Some(cwds) = &cwds {
            conds.push(match mentioning {
                None => INSIDE,
                Some(_) => INSIDE_OR_MENTIONING,
            });
            params.push((":cwds", cwds));
        }
        if let Some(mentioning) = &mentioning {
            params.push((":mentioning", mentioning));
        }
        if let Some(only) = &only {
            conds.push(
                "(s.harness, s.native_id) IN \
                 (SELECT value ->> 0, value ->> 1 FROM json_each(:only))",
            );
            params.push((":only", only));
        }
        // Without mentions every session is inside, and SQLite reads them
        // in `sessions_recent`'s order.
        let (inside, order_by) = match mentioning {
            None => ("1", "s.last_ms DESC, s.id DESC"),
            Some(_) => (INSIDE, "inside DESC, s.last_ms DESC, s.id DESC"),
        };
        if !words.is_empty() {
            let mut stmt = self.conn.prepare_cached(&format!(
                "SELECT s.id, s.last_ms, {inside} FROM sessions s WHERE {}",
                conds.join(" AND ")
            ))?;
            let candidates: HashMap<i64, Candidate> = stmt
                .query_map(params.as_slice(), |r| {
                    Ok((r.get(0)?, Candidate::new(r.get(1)?, r.get(2)?)))
                })?
                .collect::<Result<_>>()?;
            let (mut rows, weights) = self.score(&words, titles, candidates)?;
            rows.sort_unstable_by_key(|r| std::cmp::Reverse(place(r, order)));
            let ranking = Ranking {
                query: query.to_owned(),
                filter: filter.clone(),
                order,
                words,
                weights,
                rows,
            };
            let page = self.ranked_page(&ranking, after, limit);
            *self.ranking.borrow_mut() = Some(ranking);
            return page;
        }
        if let (Some(ms), Some(id)) = (&after_ms, &after_id) {
            conds.push(match mentioning {
                None => "(s.last_ms, s.id) < (:after_ms, :after_id)",
                Some(_) => AFTER_WITH_MENTIONING,
            });
            if mentioning.is_some() {
                params.push((":after_inside", &after_inside));
            }
            params.push((":after_ms", ms));
            params.push((":after_id", id));
        }
        // One more than asked tells whether there is another page.
        params.push((":limit", &limit_param));
        let conds = conds.join(" AND ");
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLUMNS}, {COUNTS_SQL}, s.id, {inside} AS inside FROM sessions s \
             WHERE {conds} ORDER BY {order_by} LIMIT :limit"
        ))?;
        let mut rows: Vec<(Hit, i64, bool)> = stmt
            .query_map(params.as_slice(), |r| {
                Ok((row_hit(r)?, r.get(10)?, r.get(11)?))
            })?
            .collect::<Result<_>>()?;
        let mut next = None;
        if rows.len() > limit {
            rows.truncate(limit);
            next = rows.last().map(|(hit, id, inside)| Position {
                last_ms: hit.last_ms,
                id: *id,
                mentioning: !inside,
                score: None,
            });
        }
        let hits = rows.into_iter().map(|(hit, ..)| hit).collect();
        Ok(Page { hits, next })
    }

    /// The page of `ranking` after `after`.
    fn ranked_page(
        &self,
        ranking: &Ranking,
        after: Option<Position>,
        limit: usize,
    ) -> Result<Page> {
        let order = ranking.order;
        let from = after.map_or(0, |a| {
            let after = (!a.mentioning, a.score.unwrap_or(0), a.last_ms, a.id);
            (ranking.rows).partition_point(|row| place(row, order) >= after)
        });
        let rows = &ranking.rows[from..];
        let page = &rows[..rows.len().min(limit)];
        let next = (page.last().filter(|_| rows.len() > limit)).map(|row| Position {
            last_ms: row.last_ms,
            id: row.id,
            mentioning: !row.inside,
            score: (order == Order::Best).then_some(row.score),
        });
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLUMNS}, {COUNTS_SQL} FROM sessions s WHERE s.id = ?1"
        ))?;
        let words = &ranking.words;
        let page_ids: HashSet<i64> = page.iter().map(|r| r.id).collect();
        let mut fts_cache: Vec<Option<FtsWordHits>> = (0..words.len()).map(|_| None).collect();
        let mut hits = Vec::with_capacity(page.len());
        for row in page {
            // Gone since it was ranked.
            let Some(mut hit) = stmt.query_row([row.id], row_hit).optional()? else {
                continue;
            };
            hit.title_matches = snippet::matches(&hit.title, words);
            hit.snippet =
                self.best_message(row, words, &ranking.weights, &page_ids, &mut fts_cache)?;
            hit.missing = (words.iter().enumerate())
                .filter(|(k, _)| row.held & (1 << k) == 0)
                .map(|(_, w)| w.typed.clone())
                .collect();
            hits.push(hit);
        }
        Ok(Page { hits, next })
    }

    fn fts_word_hits(&self, word: &Word, page_ids: &HashSet<i64>) -> Result<FtsWordHits> {
        if word.is_stub() {
            return Ok(FtsWordHits {
                truncated: true,
                by_session: HashMap::new(),
            });
        }
        let expr = snippet::word_expr(word, false);
        let mut stmt = self.conn.prepare_cached(
            "SELECT f.rowid, i.session_id FROM items_fts f \
             JOIN items i ON i.id = f.rowid \
             WHERE items_fts MATCH ?1 \
             ORDER BY f.rowid DESC LIMIT ?2",
        )?;
        let mut rows = stmt.query(rusqlite::params![expr, SNIPPET_FTS_LIMIT as i64])?;
        let mut by_session: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut scanned = 0usize;
        while let Some(r) = rows.next()? {
            scanned += 1;
            let item_id: i64 = r.get(0)?;
            let session_id: i64 = r.get(1)?;
            if page_ids.contains(&session_id) {
                let list = by_session.entry(session_id).or_default();
                if list.len() < SNIPPET_SCAN as usize {
                    list.push(item_id);
                }
            }
        }
        Ok(FtsWordHits {
            truncated: scanned >= SNIPPET_FTS_LIMIT,
            by_session,
        })
    }

    /// The newest of the session's messages that holds every word the
    /// session does, else the newest of those that hold the most, among the
    /// last [`SNIPPET_SCAN`] holding the rarest; none when only its title or
    /// directory does.
    fn best_message(
        &self,
        row: &Ranked,
        words: &[Word],
        weights: &[f64],
        page_ids: &HashSet<i64>,
        fts_cache: &mut [Option<FtsWordHits>],
    ) -> Result<Option<Snippet>> {
        let mut rarest: Vec<usize> = (0..words.len())
            .filter(|k| row.held & (1 << k) != 0)
            .collect();
        rarest.sort_by(|&a, &b| weights[b].total_cmp(&weights[a]));
        let make_snippet = |id: i64, role: i64, body: &str| {
            let (text, matches) = snippet::snippet(body, words);
            Snippet {
                role: Role::from_i64(role),
                text,
                matches,
                at_ms: id >> TIME_SHIFT,
                message: id,
                find: snippet::exact(body, words),
            }
        };
        let mut by_id = self
            .conn
            .prepare_cached("SELECT role, text FROM items WHERE id = ?1")?;
        let mut timeline = self.conn.prepare_cached(
            "SELECT id, role, text FROM items INDEXED BY items_timeline \
             WHERE session_id = ?1 AND role IN (?2, ?3) \
             AND EXISTS (SELECT 1 FROM json_each(?5) WHERE items.text LIKE value) \
             ORDER BY id DESC LIMIT ?4",
        )?;
        let mut target_held = row.held;
        for k in rarest {
            if fts_cache[k].is_none() {
                fts_cache[k] = Some(self.fts_word_hits(&words[k], page_ids)?);
            }
            let fts = fts_cache[k].as_ref().expect("populated");
            if let Some(ids) = fts.by_session.get(&row.id) {
                let mut best: Option<(u32, i64, i64, String)> = None;
                for &id in ids {
                    let Some((role, body)) = by_id
                        .query_row([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
                        .optional()?
                    else {
                        continue;
                    };
                    let held = snippet::held(&body, words);
                    if held.count_ones() > best.as_ref().map_or(0, |b| b.0) {
                        best = Some((held.count_ones(), id, role, body));
                    }
                    if held & target_held == target_held {
                        let (_, id, role, body) = best.expect("just set");
                        return Ok(Some(make_snippet(id, role, &body)));
                    }
                }
                if !fts.truncated {
                    if let Some((_, id, role, body)) = best {
                        return Ok(Some(make_snippet(id, role, &body)));
                    }
                    target_held &= !(1 << k);
                    continue;
                }
            } else if !fts.truncated {
                // No message in this session holds word `k`; it only
                // appeared in the session's title or directory.
                target_held &= !(1 << k);
                continue;
            }
            // Global FTS scan was truncated without a full match for this
            // session: fall back to scanning its own messages newest first.
            let needles: Vec<String> = match words[k].is_ascii() {
                true => words[k].needles().map(|n| format!("%{n}%")).collect(),
                false => vec!["%".to_owned()],
            };
            let mut rows = timeline.query(rusqlite::params![
                row.id,
                Role::User.as_i64(),
                Role::Assistant.as_i64(),
                SNIPPET_SCAN,
                serde_json::to_string(&needles).expect("strings encode")
            ])?;
            let mut best: Option<(u32, i64, i64, String)> = None;
            while let Some(r) = rows.next()? {
                let text = r.get_ref(2)?.as_str()?;
                let held = snippet::held(text, words);
                if held.count_ones() > best.as_ref().map_or(0, |b| b.0) {
                    best = Some((held.count_ones(), r.get(0)?, r.get(1)?, text.to_owned()));
                }
                if held & target_held == target_held {
                    break;
                }
            }
            if let Some((_, id, role, body)) = best {
                return Ok(Some(make_snippet(id, role, &body)));
            }
            target_held &= !(1 << k);
        }
        Ok(None)
    }

    /// The directories sessions ran in that `scope` admits, as a JSON
    /// array; the empty one stands for sessions with none known.
    fn admitted(&self, scope: &Scope) -> Result<String> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT cwd FROM sessions")?;
        let cwds: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(|cwd| match cwd {
                Ok(cwd) if !scope.admits(&cwd) => None,
                other => Some(other),
            })
            .collect::<Result<_>>()?;
        Ok(serde_json::to_string(&cwds).expect("strings encode"))
    }

    /// The sessions with a prompt or reply that holds `mention`, as a JSON
    /// array of row IDs; of the messages with its words, only the newest
    /// [`SCAN_CAP`] are read.
    fn mentioning(&self, mention: &Mention) -> Result<String> {
        let mut found = std::collections::BTreeSet::new();
        if let Some(phrase) = mention.phrase() {
            let mut stmt = self.conn.prepare_cached(
                "SELECT i.session_id, i.text FROM items_fts f JOIN items i ON i.id = f.rowid \
                 WHERE items_fts MATCH ?1 ORDER BY f.rowid DESC LIMIT ?2",
            )?;
            let mut rows = stmt.query(rusqlite::params![phrase, SCAN_CAP as i64])?;
            while let Some(r) = rows.next()? {
                let session: i64 = r.get(0)?;
                if !found.contains(&session) && mention.is_in(r.get_ref(1)?.as_str()?) {
                    found.insert(session);
                }
            }
        }
        Ok(serde_json::to_string(&found).expect("numbers encode"))
    }

    /// An ID after those of every message of the millisecond `at_ms` and
    /// before those of the next, for a note put among the messages.
    pub fn id_after(at_ms: i64) -> i64 {
        ((at_ms + 1) << TIME_SHIFT) - 1
    }

    /// Up to `limit` messages of `harness`'s session `native_id` before
    /// the message `before` (from the newest when `None`), oldest first;
    /// `None` when the index doesn't hold the session. With `until`, the
    /// page goes on past `limit` back to that message, while its texts
    /// take at most [`REACH_BYTES`].
    pub fn messages_page(
        &self,
        harness: Harness,
        native_id: &str,
        before: Option<i64>,
        limit: usize,
        until: Option<i64>,
    ) -> Result<Option<Messages>> {
        let _snapshot = self.conn.unchecked_transaction()?;
        let session: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM sessions WHERE harness = ?1 AND native_id = ?2",
                rusqlite::params![harness.as_str(), native_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(session) = session else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, role, text FROM items WHERE session_id = ?1 AND id < ?2 \
             ORDER BY id DESC",
        )?;
        let mut rows = stmt.query(rusqlite::params![session, before.unwrap_or(i64::MAX)])?;
        let mut messages: Vec<Message> = Vec::new();
        let mut bytes = 0;
        let mut earlier = false;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            if messages.len() >= limit && (until.is_none_or(|u| id < u) || bytes > REACH_BYTES) {
                earlier = true;
                break;
            }
            let text: String = r.get(2)?;
            bytes += text.len();
            messages.push(Message {
                id,
                role: Role::from_i64(r.get(1)?),
                at_ms: id >> TIME_SHIFT,
                text,
            });
        }
        messages.reverse();
        Ok(Some(Messages { messages, earlier }))
    }

    /// Message `id` of `harness`'s session `native_id`, if the index still
    /// holds it.
    pub fn message(&self, harness: Harness, native_id: &str, id: i64) -> Result<Option<Message>> {
        (self.conn)
            .prepare_cached(
                "SELECT i.role, i.text FROM items i JOIN sessions s ON s.id = i.session_id \
                 WHERE i.id = ?1 AND s.harness = ?2 AND s.native_id = ?3",
            )?
            .query_row(rusqlite::params![id, harness.as_str(), native_id], |r| {
                Ok(Message {
                    id,
                    role: Role::from_i64(r.get(0)?),
                    at_ms: id >> TIME_SHIFT,
                    text: r.get(1)?,
                })
            })
            .optional()
    }
}
