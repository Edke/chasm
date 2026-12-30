//! Answers what was used in a range of time.
//!
//! A chasm session's use is its rows of `chat_usage`, those its popover adds
//! up, which stay when it is deleted. Every other call of a log is a
//! session's outside chasm: a call that a chasm session's runs made is
//! counted already ([`super::whose`]). Antigravity's runs don't report what
//! subagents used, so the calls of those count from their logs, for the chat
//! that started them.
//!
//! A cost is the agent's own where it says one, and otherwise worked out from
//! the list of prices ([`super::prices`]). What a chasm session's runs
//! reported doesn't say how long its cache writes last or whether it was
//! served faster, which prices depend on, so that is taken from its logged
//! calls of the same model.
//!
//! The split of the weekly limit goes over the reports in order: each rise
//! belongs to the calls since the report before, by their cost, which the
//! limit follows best. A call whose price isn't known counts by its new
//! tokens, at what the week's others cost for each. A rise with no call since
//! goes to the next that has some. Only a week of the limit needs each call;
//! any other range is read added up ([`super::totals`]).
//!
//! However many sessions there are, a report lists the [`LISTED`] that used
//! the most, each with those that worked for it, and adds up the rest by
//! project.

use std::collections::{BTreeMap, HashMap, HashSet};

use chasm_model::{Harness, PlanSpan, SessionId, canonical_model_id};
use chasm_protocol::{UsageChat, UsageQuery, UsageRange, UsageReport, UsageUse, UsageWeek};
use rusqlite::{Connection, Result, params};

use super::prices::{self, Prices};
use super::totals;
use super::whose::{Row, Whose};

pub(super) struct Dbs<'a> {
    pub usage: &'a Connection,
    pub chasm: &'a Connection,
}

const WEEK_MS: i64 = PlanSpan::SevenDays.duration_ms();
/// How many chats that no other started are listed, and how many of those
/// each started.
pub(super) const LISTED: usize = 150;
pub(super) const WORKERS: usize = 50;
/// How many projects the others are added up by at most; those that used the
/// least go together.
const PROJECTS: usize = 200;

/// A line of the report's chats.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Who {
    Chasm(String),
    Outside(Harness, String),
}

/// A range of time, with the week's end if it is one of the limit.
struct Range {
    from: i64,
    to: i64,
    resets: Option<i64>,
}

pub(super) fn report(
    dbs: &Dbs,
    query: &UsageQuery,
    now: i64,
    titles: &HashMap<SessionId, String>,
    prices: &Prices,
) -> Result<UsageReport> {
    // Both as they are now, whatever is written meanwhile.
    let (_usage, _chasm) = (
        dbs.usage.unchecked_transaction()?,
        dbs.chasm.unchecked_transaction()?,
    );
    let weeks = weeks(dbs.usage, query)?;
    let range = range(query, &weeks, now);
    let bars = match query.bars.is_empty() {
        true => &query.midnights,
        false => &query.bars,
    };
    let mut days = vec![range.from];
    days.extend((bars.iter().copied()).filter(|at| *at > range.from && *at < range.to));
    let mut to = Builder {
        titles,
        prices,
        whose: Whose::read(dbs.usage, dbs.chasm)?,
        query,
        days,
        models: Vec::new(),
        model_ids: HashMap::new(),
        chats: Vec::new(),
        chat_ids: HashMap::new(),
        uses: BTreeMap::new(),
        first: i64::MAX,
    };
    let mut calls = to.calls(dbs.usage, &range)?;
    to.reported(dbs.chasm, &range, &mut calls)?;
    let limit = match range.resets {
        Some(resets) => to.split(dbs.usage, resets, calls.events)?,
        None => None,
    };
    let last_week = last_week(&weeks, now).is_some();
    to.finish(dbs.usage, dbs.chasm, &range, limit, last_week)
}

/// The ends of the weeks of the limit asked about, latest first.
fn weeks(usage: &Connection, query: &UsageQuery) -> Result<Vec<i64>> {
    let Some(harness) = query.harness else {
        return Ok(Vec::new());
    };
    usage
        .prepare_cached(
            "SELECT DISTINCT resets_ms FROM limits \
             WHERE harness = ?1 AND (?2 IS NULL OR profile_id = ?2) ORDER BY resets_ms DESC",
        )?
        .query_map(params![harness.as_str(), query.profile], |r| r.get(0))?
        .collect()
}

/// The week before the current one, or the one that just ended while nothing
/// is known of the next; `None` if a week or more went by since.
fn last_week(weeks: &[i64], now: i64) -> Option<Range> {
    let current = weeks.first().filter(|r| **r > now);
    let start = current.map_or(now, |resets| resets - WEEK_MS);
    let resets = *weeks.get(usize::from(current.is_some()))?;
    (resets > start - WEEK_MS).then(|| Range {
        from: resets - WEEK_MS,
        // One that was reset early ended when the next began.
        to: resets.min(start),
        resets: Some(resets),
    })
}

fn range(query: &UsageQuery, weeks: &[i64], now: i64) -> Range {
    let days = |days: u32| {
        let first = query.midnights.len().saturating_sub(days as usize);
        Range {
            from: (query.midnights.get(first).copied())
                .unwrap_or(now - i64::from(days) * 86_400_000),
            to: now + 1,
            resets: None,
        }
    };
    let latest = weeks.first().copied().filter(|r| *r > now - WEEK_MS);
    match (query.range, latest) {
        (UsageRange::Days { days: n }, _) => days(n),
        (UsageRange::All {}, _) => Range {
            from: 0,
            to: now + 1,
            resets: None,
        },
        (UsageRange::LimitWeek {}, Some(resets)) if resets > now => Range {
            from: resets - WEEK_MS,
            to: now + 1,
            resets: Some(resets),
        },
        // It reset, and nothing reported on it since.
        (UsageRange::LimitWeek {}, Some(reset)) => Range {
            from: reset,
            to: now + 1,
            resets: None,
        },
        (UsageRange::LimitWeek {}, None) => days(7),
        (UsageRange::LastLimitWeek {}, _) => last_week(weeks, now).unwrap_or_else(|| days(7)),
    }
}

/// What the logs told: when each chat made calls, for the split, and the
/// models each called.
#[derive(Default)]
struct Calls {
    events: Vec<Event>,
    /// What each chat's calls of each model were like.
    models: HashMap<u32, HashMap<u32, Told>>,
}

#[derive(Default)]
struct Told {
    calls: u64,
    fast: u64,
    /// Not served faster.
    plain: u64,
    tokens: u64,
    cache_write: u64,
    cache_write_1h: u64,
}

impl Told {
    /// Gives `row` what it doesn't say from the logged calls it is like.
    fn tell(&self, row: &mut Row) {
        row.fast = match self.calls {
            n if n == self.plain => Some(false),
            n if n == self.fast => Some(true),
            _ => None,
        };
        row.cache_write_1h = match (row.cache_write, self.cache_write) {
            (0, _) => Some(0),
            (_, 0) => None,
            (n, of) => Some((n as f64 * self.cache_write_1h as f64 / of as f64).round() as u64),
        };
    }
}

struct Event {
    at: i64,
    of: (u32, u32, u32),
    new_tokens: u64,
    cost: Option<f64>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Used {
    input: u64,
    cached: u64,
    output: u64,
    cost: Option<f64>,
    unknown_cost: bool,
    listed_cost: bool,
    limit: Option<f64>,
}

impl Used {
    fn add(&mut self, o: &Self) {
        let sum = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0.) + b.unwrap_or(0.)),
        };
        self.input += o.input;
        self.cached += o.cached;
        self.output += o.output;
        self.cost = sum(self.cost, o.cost);
        self.unknown_cost |= o.unknown_cost;
        self.listed_cost |= o.listed_cost;
        self.limit = sum(self.limit, o.limit);
    }
}

struct Builder<'a> {
    titles: &'a HashMap<SessionId, String>,
    prices: &'a Prices,
    whose: Whose,
    query: &'a UsageQuery,
    days: Vec<i64>,
    models: Vec<String>,
    model_ids: HashMap<String, u32>,
    chats: Vec<UsageChat>,
    chat_ids: HashMap<Who, u32>,
    /// By chat, model and day.
    uses: BTreeMap<(u32, u32, u32), Used>,
    /// When the first of it was used.
    first: i64,
}

impl Builder<'_> {
    fn day(&self, at: i64) -> u32 {
        (self.days.partition_point(|d| *d <= at).max(1) - 1) as u32
    }

    fn model(&mut self, id: &str) -> u32 {
        let id = canonical_model_id(id);
        let id = id.split('[').next().unwrap_or_default();
        if let Some(at) = self.model_ids.get(id) {
            return *at;
        }
        let at = self.models.len() as u32;
        self.models.push(id.to_owned());
        self.model_ids.insert(id.to_owned(), at);
        at
    }

    /// Reads the logs' calls in `range`: those made outside chasm's runs are
    /// used, and all are told of in what it returns.
    fn calls(&mut self, usage: &Connection, range: &Range) -> Result<Calls> {
        let mut told = Calls::default();
        let quarters = self.days.iter().all(|at| at % totals::STEP_MS == 0);
        let (span, prices) = ((range.from, range.to), self.prices);
        // Taken out so that `self` can be written to meanwhile.
        let whose = std::mem::take(&mut self.whose);
        let mut shown: HashMap<(i64, Option<String>), bool> = HashMap::new();
        let mut each = |session: i64, run: Option<&str>, row: Row| {
            let place = &whose.places[&session];
            let shown = *shown
                .entry((session, run.map(str::to_owned)))
                .or_insert_with(|| {
                    let profile = match run {
                        Some(id) => Some(&whose.sessions[id].profile),
                        None => place.profile.as_ref(),
                    };
                    self.query.harness.is_none_or(|h| h == place.harness)
                        && (self.query.profile.is_none() || self.query.profile.as_ref() == profile)
                });
            if shown {
                let who = match run {
                    Some(id) => Who::Chasm(id.to_owned()),
                    None => Who::Outside(place.harness, place.native_id.clone()),
                };
                let reported = run.is_some() && !place.unreported;
                let each = range.resets.is_some();
                self.call(&whose, &row, &who, reported, each, &mut told);
            }
        };
        match range.resets.is_none() && quarters {
            true => totals::read(usage, &whose, prices, span, &mut each)?,
            false => whose.calls(usage, span.0, span.1, &mut each)?,
        }
        self.whose = whose;
        Ok(told)
    }

    /// `reported`: whether a run's report has it. `each`: whether when it was
    /// made matters.
    fn call(
        &mut self,
        whose: &Whose,
        row: &Row,
        who: &Who,
        reported: bool,
        each: bool,
        told: &mut Calls,
    ) {
        let chat = self.chat(whose, who);
        let model = self.model(&row.model);
        let of = (chat, model, self.day(row.at));
        if reported {
            let like = (told.models.entry(chat).or_default().entry(model)).or_default();
            like.calls += row.calls;
            match row.fast {
                Some(true) => like.fast += row.calls,
                Some(false) => like.plain += row.calls,
                None => {}
            }
            like.tokens += row.new_tokens() + row.cache_read;
            like.cache_write += row.cache_write;
            like.cache_write_1h += row.cache_write_1h.unwrap_or(0);
        }
        if each || !reported {
            let cost = self.cost(chat, &row.model, row);
            if each {
                told.events.push(Event {
                    at: row.at,
                    of,
                    new_tokens: row.new_tokens(),
                    cost,
                });
            }
            if !reported {
                self.used(of, row, cost);
            }
        }
        self.last(chat, row.last);
    }

    fn last(&mut self, chat: u32, at: i64) {
        let last = &mut self.chats[chat as usize].last_ms;
        *last = (*last).max(at);
    }

    /// What `row` of `chat` cost, by its agent or else at `model`'s price.
    fn cost(&self, chat: u32, model: &str, row: &Row) -> Option<f64> {
        row.cost.or_else(|| {
            let harness = self.chats[chat as usize].harness;
            let tokens = prices::Tokens {
                input: row.input,
                cache_read: row.cache_read,
                cache_write: row.cache_write,
                cache_write_1h: row.cache_write_1h?,
                output: row.output,
                fast: row.fast?,
                context: row.context,
            };
            self.prices.cost(harness, model, &tokens)
        })
    }

    fn used(&mut self, of: (u32, u32, u32), row: &Row, cost: Option<f64>) {
        // What nothing dates is at 0.
        if row.at > 0 {
            self.first = self.first.min(row.at);
        }
        let used = self.uses.entry(of).or_default();
        used.input += row.input + row.cache_write;
        used.cached += row.cache_read;
        used.output += row.output;
        match cost {
            Some(cost) => {
                *used.cost.get_or_insert(0.) += cost;
                used.listed_cost |= row.cost.is_none();
            }
            None => used.unknown_cost = true,
        }
    }

    /// Adds what chasm sessions' runs reported in `range`, and when for those
    /// whose calls no log `told` of.
    fn reported(&mut self, chasm: &Connection, range: &Range, told: &mut Calls) -> Result<()> {
        let logged: HashSet<u32> = told.events.iter().map(|e| e.of.0).collect();
        let mut stmt = chasm.prepare_cached(
            "SELECT session_id, model, at_ms, input, cache_read, cache_write, output, cost_usd \
             FROM chat_usage WHERE at_ms >= ?1 AND at_ms < ?2",
        )?;
        let whose = std::mem::take(&mut self.whose);
        let mut rows = stmt.query([range.from, range.to])?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let shown = whose.sessions.get(&id).is_some_and(|s| {
                self.query.harness.is_none_or(|h| h == s.harness)
                    && self.query.profile.as_ref().is_none_or(|p| *p == s.profile)
            });
            if !shown {
                continue;
            }
            let mut row = Row {
                at: r.get(2)?,
                last: r.get(2)?,
                model: r.get(1)?,
                input: r.get(3)?,
                cache_read: r.get(4)?,
                cache_write: r.get(5)?,
                output: r.get(6)?,
                cost: r.get(7)?,
                calls: 1,
                cache_write_1h: None,
                fast: None,
                context: None,
            };
            let chat = self.chat(&whose, &Who::Chasm(id));
            // One the report doesn't name is the one its log names most.
            let model = match row.model.is_empty() {
                true => (told.models.get(&chat))
                    .and_then(|m| {
                        (m.iter())
                            .filter(|(at, _)| !self.models[**at as usize].is_empty())
                            .max_by_key(|(at, n)| (n.tokens, **at))
                    })
                    .map(|(at, _)| *at),
                false => None,
            };
            let model = model.unwrap_or_else(|| self.model(&row.model));
            let of = (chat, model, self.day(row.at));
            if let Some(like) = told.models.get(&chat).and_then(|m| m.get(&model)) {
                like.tell(&mut row);
            }
            let harness = self.chats[chat as usize].harness;
            // Their logs never tell of either.
            if matches!(harness, Harness::Pi | Harness::OpenCode | Harness::Agy) {
                (row.cache_write_1h, row.fast) = (Some(0), Some(false));
            }
            // These report after each call.
            if matches!(harness, Harness::Codex | Harness::Agy | Harness::Pi) {
                row.context = Some(row.whole_input());
            }
            let cost = self.cost(chat, &self.models[model as usize], &row);
            self.used(of, &row, cost);
            if range.resets.is_some() && !logged.contains(&chat) {
                told.events.push(Event {
                    at: row.at,
                    of,
                    new_tokens: row.new_tokens(),
                    cost,
                });
            }
            self.last(chat, row.at);
        }
        self.whose = whose;
        Ok(())
    }

    /// The report's line for `who`, with those for its leads.
    fn chat(&mut self, whose: &Whose, who: &Who) -> u32 {
        if let Some(at) = self.chat_ids.get(who) {
            return *at;
        }
        let at = self.chats.len() as u32;
        self.chat_ids.insert(who.clone(), at);
        let mut lead = None;
        let chat = match who {
            Who::Chasm(id) => {
                let session = &whose.sessions[id];
                lead = (session.lead.clone()).filter(|l| {
                    (whose.sessions.get(l)).is_some_and(|l| l.profile == session.profile)
                });
                let id: Option<SessionId> = id.parse().ok();
                let title = id.and_then(|id| self.titles.get(&id).cloned());
                UsageChat {
                    session: id,
                    title: match (session.deleted, session.side) {
                        (true, _) => String::new(),
                        (_, true) => title.unwrap_or_else(|| "Side chat".to_owned()),
                        (_, false) => title.unwrap_or_default(),
                    },
                    cwd: session.cwd.clone(),
                    deleted: session.deleted,
                    gone: session.deleted,
                    ..UsageChat::new(session.harness)
                }
            }
            Who::Outside(harness, native) => {
                let log = whose.log(*harness, native);
                UsageChat {
                    native_id: Some(native.clone()),
                    title: log.map(|l| l.title.clone()).unwrap_or_default(),
                    cwd: log.map(|l| l.cwd.clone()).unwrap_or_default(),
                    deleted: log.is_some_and(|l| l.deleted),
                    gone: log.is_none_or(|l| !l.listed),
                    ..UsageChat::new(*harness)
                }
            }
        };
        self.chats.push(chat);
        if let Some(lead) = lead {
            let lead = self.chat(whose, &Who::Chasm(lead));
            self.chats[at as usize].lead = Some(lead);
        }
        at
    }

    /// Splits what was reported used of the week ending at `resets` over
    /// `events`.
    fn split(
        &mut self,
        usage: &Connection,
        resets: i64,
        mut events: Vec<Event>,
    ) -> Result<Option<UsageWeek>> {
        let harness = self.query.harness.expect("a week is a harness's");
        let reports: Vec<(i64, u16)> = usage
            .prepare_cached(
                "SELECT at_ms, used_pct FROM limits WHERE harness = ?1 AND resets_ms = ?2 \
                 AND (?3 IS NULL OR profile_id = ?3) ORDER BY at_ms, used_pct",
            )?
            .query_map(params![harness.as_str(), resets, self.query.profile], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<Result<_>>()?;
        let Some(used_pct) = reports.iter().map(|(_, pct)| *pct).max() else {
            return Ok(None);
        };
        // Only Claude's follows what its chats use closely enough.
        if harness == Harness::Claude {
            events.sort_by_key(|e| e.at);
            events.retain(|e| e.new_tokens > 0);
            let weights = weights(&events);
            let (mut next, mut top, mut owed) = (0, 0., 0.);
            for (at, pct) in &reports {
                let pct = f64::from(*pct);
                owed += (pct - top).max(0.);
                top = pct.max(top);
                let end = next + events[next..].partition_point(|e| e.at <= *at);
                if end > next && owed > 0. {
                    self.share(&events[next..end], &weights[next..end], owed);
                    owed = 0.;
                    next = end;
                }
            }
            if owed > 0. {
                self.share(&events, &weights, owed);
            }
        }
        Ok(Some(UsageWeek {
            used_pct,
            resets_at_ms: resets,
        }))
    }

    fn share(&mut self, events: &[Event], weights: &[f64], points: f64) {
        let sum: f64 = weights.iter().sum();
        for (event, weight) in events.iter().zip(weights) {
            let used = self.uses.entry(event.of).or_default();
            *used.limit.get_or_insert(0.) += points * weight / sum;
        }
    }

    /// Leaves the chats that used the most and adds up the others: those that
    /// worked for one that stays with it, the rest by project. The number of
    /// those left, which come first.
    fn fold(&mut self, by_limit: bool) -> usize {
        let count = self.chats.len();
        let mut score = vec![(0., 0); count];
        for ((chat, ..), used) in &self.uses {
            let (limit, tokens) = &mut score[*chat as usize];
            *limit += used.limit.filter(|_| by_limit).unwrap_or(0.);
            *tokens += used.input + used.output;
        }
        let sum = |chats: &[usize]| {
            (chats.iter()).fold((0., 0), |(limit, tokens), at| {
                (limit + score[*at].0, tokens + score[*at].1)
            })
        };
        let more = |a: (f64, u64), b: (f64, u64)| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1));
        let mut families: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for at in 0..count {
            let mut root = at;
            // As many steps as there are chats end even a loop.
            for _ in 0..count {
                match self.chats[root].lead {
                    Some(lead) if lead as usize == at => root = at,
                    Some(lead) => {
                        root = lead as usize;
                        continue;
                    }
                    None => {}
                }
                break;
            }
            families.entry(root).or_default().push(at);
        }
        let mut families: Vec<((f64, u64), usize, Vec<usize>)> = (families.into_iter())
            .map(|(root, chats)| (sum(&chats), root, chats))
            .collect();
        families.sort_by(|a, b| more(a.0, b.0));
        // Where each chat goes: itself, or to the rest of a family or project.
        let mut kept = Vec::new();
        let mut rest: Vec<(Option<usize>, Vec<usize>)> = Vec::new();
        let mut projects: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
        for (n, (_, root, mut chats)) in families.into_iter().enumerate() {
            if n >= LISTED {
                for at in chats {
                    let chat = &self.chats[at];
                    let of = (chat.harness.as_str(), project_dir(&chat.cwd));
                    projects.entry(of).or_default().push(at);
                }
                continue;
            }
            chats.retain(|at| *at != root);
            chats.sort_by(|a, b| more(score[*a], score[*b]));
            let others = chats.split_off(chats.len().min(WORKERS));
            kept.push(root);
            kept.extend(chats);
            // By project too: a worker may be in another than its lead.
            let mut by: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
            for at in others {
                let chat = &self.chats[at];
                let of = (chat.harness.as_str(), project_dir(&chat.cwd));
                by.entry(of).or_default().push(at);
            }
            rest.extend(by.into_values().map(|chats| (Some(root), chats)));
        }
        rest.extend(projects.into_values().map(|chats| (None, chats)));
        if rest.is_empty() {
            return count;
        }
        if rest.len() > PROJECTS {
            rest.sort_by(|(_, a), (_, b)| more(sum(a), sum(b)));
            let mut least: BTreeMap<_, Vec<usize>> = BTreeMap::new();
            for (root, chats) in rest.split_off(PROJECTS) {
                let of = (root, self.chats[chats[0]].harness.as_str());
                least.entry(of).or_default().extend(chats);
            }
            rest.extend(least.into_iter().map(|((root, _), chats)| (root, chats)));
        }
        let mut to = vec![None; count];
        for (new, old) in kept.iter().enumerate() {
            to[*old] = Some(new as u32);
        }
        // The nearest lead that stays.
        let lead = |chat: &UsageChat| {
            let mut lead = chat.lead;
            for _ in 0..count {
                match lead {
                    Some(at) if to[at as usize].is_none() => lead = self.chats[at as usize].lead,
                    _ => break,
                }
            }
            lead.and_then(|at| to[at as usize])
        };
        let mut chats: Vec<UsageChat> = (kept.iter())
            .map(|at| UsageChat {
                lead: lead(&self.chats[*at]),
                ..self.chats[*at].clone()
            })
            .collect();
        for (root, others) in &rest {
            let chat = &self.chats[others[0]];
            let last = others.iter().map(|at| self.chats[*at].last_ms).max();
            let cwd = project_dir(&chat.cwd);
            let one = (others.iter()).all(|at| project_dir(&self.chats[*at].cwd) == cwd);
            chats.push(UsageChat {
                cwd: if one { cwd } else { "" }.to_owned(),
                lead: root.and_then(|at| to[at]),
                last_ms: last.unwrap_or(0),
                together: Some(others.len() as u32),
                ..UsageChat::new(chat.harness)
            });
        }
        for (n, (_, others)) in rest.iter().enumerate() {
            for at in others {
                to[*at] = Some((kept.len() + n) as u32);
            }
        }
        for ((chat, model, day), used) in std::mem::take(&mut self.uses) {
            let chat = to[chat as usize].expect("each goes somewhere");
            self.uses.entry((chat, model, day)).or_default().add(&used);
        }
        self.chats = chats;
        kept.len()
    }

    fn finish(
        mut self,
        usage: &Connection,
        chasm: &Connection,
        range: &Range,
        limit: Option<UsageWeek>,
        last_week: bool,
    ) -> Result<UsageReport> {
        let kept = self.fold(limit.is_some());
        let mut beyond = chasm.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM chat_usage \
             WHERE session_id = ?1 AND (at_ms < ?2 OR at_ms >= ?3))",
        )?;
        for chat in &mut self.chats[..kept] {
            if let Some(id) = chat.session.map(|id| id.to_string())
                && beyond.query_row(params![id, range.from, range.to], |r| r.get(0))?
            {
                chat.whole = crate::spent::total(chasm, &id)?;
            }
        }
        let nothing = self.uses.is_empty()
            && !usage.query_row("SELECT EXISTS (SELECT 1 FROM calls)", [], |r| r.get(0))?
            && !chasm.query_row("SELECT EXISTS (SELECT 1 FROM chat_usage)", [], |r| r.get(0))?;
        let mut from = range.from;
        if self.query.range == (UsageRange::All {}) {
            from = self.first.min(range.to - 1);
            // The bars before the first use have none.
            let empty = self.day(from);
            self.days.drain(..empty as usize);
            self.days[0] = from;
            self.uses = (std::mem::take(&mut self.uses).into_iter()).fold(
                BTreeMap::new(),
                |mut uses, ((chat, model, day), used)| {
                    let of = (chat, model, day.saturating_sub(empty));
                    uses.entry(of).or_insert_with(Used::default).add(&used);
                    uses
                },
            );
        }
        let uses: Vec<UsageUse> = (self.uses.iter())
            .map(|((chat, model, day), used)| UsageUse {
                chat: *chat,
                model: *model,
                day: *day,
                input: used.input,
                cached: used.cached,
                output: used.output,
                cost_usd: used.cost,
                cost_listed: used.listed_cost,
                cost_partial: used.cost.is_some() && used.unknown_cost,
                limit: used.limit,
            })
            .collect();
        Ok(UsageReport {
            from_ms: from,
            to_ms: range.to,
            days: self.days,
            models: self.models,
            chats: self.chats,
            uses,
            nothing,
            limit,
            last_week,
            reading: None,
        })
    }
}

/// How much of the limit each of `events` is taken to have used, by the
/// others.
fn weights(events: &[Event]) -> Vec<f64> {
    let (cost, tokens) = (events.iter())
        .filter_map(|e| Some((e.cost?, e.new_tokens)))
        .fold((0., 0), |(cost, tokens), (c, t)| (cost + c, tokens + t));
    let each = match cost > 0. {
        true => cost / tokens as f64,
        false => 1.,
    };
    (events.iter())
        .map(|e| {
            e.cost
                .filter(|c| *c > 0.)
                .unwrap_or(e.new_tokens as f64 * each)
        })
        .collect()
}

/// The directory that stands for `cwd`'s project: worktrees that chasm made
/// of one are in a directory together.
fn project_dir(cwd: &str) -> &str {
    let mut end = 0;
    for part in cwd.split_inclusive('/') {
        end += part.len();
        if part.trim_end_matches('/').ends_with("__worktrees") {
            return cwd[..end].trim_end_matches('/');
        }
    }
    cwd
}
