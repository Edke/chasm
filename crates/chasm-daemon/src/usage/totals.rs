//! The calls added up, so that a report over a long time needn't read each.
//!
//! A row is what one session's calls of one model used in a quarter of an
//! hour ([`STEP_MS`]): days start on one wherever the user is, so the rows
//! make up the days of any time zone. Calls that a price could tell apart
//! are in rows of their own: those served faster or at an unknown price, those
//! whose agent said what they cost, those over a size from which some model
//! has another price, and those that read from the cache or wrote to it, for
//! which a model may have none. So the rows cost what their calls would,
//! whatever the prices are then.
//!
//! `untotalled` has the days (in UTC) with calls added or changed since they
//! were totalled, which a report reads call by call, today's among them. Whose a call is depends on
//! chasm's runs as well, which `sessions.ran` has as they were taken: where
//! they are others now ([`Whose::changed`]), the days since are read so too.

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, Result, params};

use super::prices::Prices;
use super::store::{self, DAY_MS};
use super::whose::{Row, Whose};

pub(super) const STEP_MS: i64 = 15 * 60_000;

fn sizes(usage: &Connection) -> Result<BTreeSet<u64>> {
    usage
        .prepare_cached("SELECT size FROM sizes")?
        .query_map([], |r| r.get(0))?
        .collect()
}

/// Totals the days before `before_ms` that aren't, but for those before
/// `after_ms`, whose calls are still being read.
pub(super) fn update(
    usage: &Connection,
    chasm: &Connection,
    prices: &Prices,
    after_ms: i64,
    before_ms: i64,
) -> Result<()> {
    let now = prices.sizes();
    let tx = usage.unchecked_transaction()?;
    if !now.is_subset(&sizes(&tx)?) {
        for size in &now {
            tx.execute("INSERT OR IGNORE INTO sizes (size) VALUES (?1)", [size])?;
        }
        tx.execute("DELETE FROM totals", [])?;
        tx.execute(
            "INSERT OR IGNORE INTO untotalled \
             SELECT DISTINCT at_ms / ?1 - (at_ms % ?1 < 0) FROM calls",
            [DAY_MS],
        )?;
    }
    let sizes = sizes(&tx)?;
    let whose = Whose::read(&tx, chasm)?;
    for (id, from, to) in whose.changed() {
        store::untotal(&tx, from, to)?;
        let ran = serde_json::to_string(&whose.places[&id].ran).expect("times serialize");
        tx.execute(
            "UPDATE sessions SET ran = ?2 WHERE id = ?1",
            params![id, ran],
        )?;
    }
    let days: Vec<i64> = tx
        .prepare("SELECT day FROM untotalled WHERE day > ?1 AND day < ?2 ORDER BY day DESC")?
        .query_map(
            [after_ms.div_euclid(DAY_MS), before_ms.div_euclid(DAY_MS)],
            |r| r.get(0),
        )?
        .collect::<Result<_>>()?;
    tx.commit()?;
    for day in days {
        // Each by itself, so that nothing else waits for all of them.
        let tx = usage.unchecked_transaction()?;
        if !total(&tx, &whose, &sizes, day)? {
            return Ok(());
        }
        tx.commit()?;
    }
    Ok(())
}

/// Totals `day`; `false`, with nothing done, if `whose` may lack sessions
/// that were written since, which are left to the next pass.
pub(super) fn total(
    usage: &Connection,
    whose: &Whose,
    sizes: &BTreeSet<u64>,
    day: i64,
) -> Result<bool> {
    if !whose.stands(usage)? {
        return Ok(false);
    }
    let (from, to) = (day * DAY_MS, (day + 1) * DAY_MS);
    let mut rows: HashMap<_, Row> = HashMap::new();
    whose.calls(usage, from, to, &mut |session, run, call| {
        let over = (sizes.range(..call.whole_input()).next_back()).copied();
        let key = (
            call.at.div_euclid(STEP_MS) * STEP_MS,
            session,
            run.unwrap_or_default().to_owned(),
            call.model.clone(),
            call.fast.map_or(2, i64::from),
            over.unwrap_or(0),
            call.cost.is_some(),
            i64::from(call.cache_read > 0) + 2 * i64::from(call.cache_write > 0),
        );
        match rows.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => drop(e.insert(call)),
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let sum = e.get_mut();
                sum.at = sum.at.min(call.at);
                sum.last = sum.last.max(call.last);
                sum.calls += call.calls;
                sum.input += call.input;
                sum.cache_read += call.cache_read;
                sum.cache_write += call.cache_write;
                sum.output += call.output;
                sum.cache_write_1h = sum
                    .cache_write_1h
                    .zip(call.cache_write_1h)
                    .map(|(a, b)| a + b);
                sum.cost = sum.cost.zip(call.cost).map(|(a, b)| a + b);
            }
        }
    })?;
    usage
        .prepare_cached("DELETE FROM totals WHERE at_ms >= ?1 AND at_ms < ?2")?
        .execute([from, to])?;
    let mut add = usage.prepare_cached(
        "INSERT INTO totals (at_ms, session, owner, model, fast, over, stated, cached, first_ms, \
         last_ms, calls, input, cache_read, cache_write, cache_write_1h, output, cost_usd) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )?;
    for ((at, session, owner, model, fast, over, stated, cached), sum) in rows {
        add.execute(params![
            at,
            session,
            owner,
            model,
            fast,
            over,
            stated,
            cached,
            sum.at,
            sum.last,
            sum.calls,
            sum.input,
            sum.cache_read,
            sum.cache_write,
            sum.cache_write_1h,
            sum.output,
            sum.cost,
        ])?;
    }
    usage
        .prepare_cached("DELETE FROM untotalled WHERE day = ?1")?
        .execute([day])
        .map(|_| true)
}

/// Gives `each` what [`Whose::calls`] would from `from` on and before `to`,
/// added up where it is totalled. A row may be of all calls in one
/// [`STEP_MS`], so `from`, and what the rows are sorted into, must be at the
/// start of one.
pub(super) fn read(
    usage: &Connection,
    whose: &Whose,
    prices: &Prices,
    (from, to): (i64, i64),
    each: &mut dyn FnMut(i64, Option<&str>, Row),
) -> Result<()> {
    if !prices.sizes().is_subset(&sizes(usage)?) {
        return whose.calls(usage, from, to, each);
    }
    let mut days: BTreeSet<i64> = usage
        .prepare_cached("SELECT day FROM untotalled")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_>>()?;
    for (_, from, to) in whose.changed() {
        days.extend(from.div_euclid(DAY_MS)..=to.div_euclid(DAY_MS));
    }
    if to % STEP_MS != 0 {
        days.insert(to.div_euclid(DAY_MS));
    }
    // Days after each other are read together.
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for day in &days {
        let (start, end) = ((day * DAY_MS).max(from), ((day + 1) * DAY_MS).min(to));
        match spans.last_mut() {
            _ if start >= end => {}
            Some((_, last)) if *last == start => *last = end,
            _ => spans.push((start, end)),
        }
    }
    for (from, to) in spans {
        whose.calls(usage, from, to, each)?;
    }
    let mut stmt = usage.prepare_cached(
        "SELECT at_ms, session, owner, model, fast, over, calls, input, cache_read, cache_write, \
         cache_write_1h, output, cost_usd, first_ms, last_ms FROM totals WHERE at_ms >= ?1 AND at_ms < ?2",
    )?;
    let mut rows = stmt.query([from, to])?;
    while let Some(r) = rows.next()? {
        let at: i64 = r.get(0)?;
        let session: i64 = r.get(1)?;
        if days.contains(&at.div_euclid(DAY_MS)) || !whose.places.contains_key(&session) {
            continue;
        }
        let over: u64 = r.get(5)?;
        let row = Row {
            at: r.get(13)?,
            last: r.get(14)?,
            model: r.get(3)?,
            fast: match r.get(4)? {
                2 => None,
                fast => Some(fast == 1),
            },
            context: Some(if over > 0 { over + 1 } else { 0 }),
            calls: r.get(6)?,
            input: r.get(7)?,
            cache_read: r.get(8)?,
            cache_write: r.get(9)?,
            cache_write_1h: Some(r.get(10)?),
            output: r.get(11)?,
            cost: r.get(12)?,
        };
        let owner = r.get_ref(2)?.as_str()?;
        each(session, (!owner.is_empty()).then_some(owner), row);
    }
    Ok(())
}
