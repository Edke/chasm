use std::io::Write;
use std::path::PathBuf;

use chasm_history::Source;
use chasm_history::cursor::Stat;
use chasm_history::usage::{Call, Tokens};
use chasm_protocol::{UsageRange, UsageReport};
use rusqlite::params;

use super::*;

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;
/// When the tests' days are: one that starts at a midnight.
const T: i64 = 20_000 * DAY;
const CHAT: &str = "01K0A7Z8B4C5D6E7F8G9HJKMNP";
const WORKER: &str = "01K0A7Z8B4C5D6E7F8G9HJKMNQ";

fn log_of(harness: Harness, native_id: &str, born_ms: i64) -> store::Of<'_> {
    store::Of {
        harness,
        native_id,
        parent: None,
        cwd: None,
        born_ms,
    }
}

struct World {
    dir: tempfile::TempDir,
    usage: Connection,
    chasm: Connection,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            usage: store::open(&dir.path().join(store::FILE)).unwrap(),
            chasm: crate::db::open(&dir.path().join(crate::db::DB_FILE)).unwrap(),
            dir,
        }
    }

    /// Where the chats' runs would be.
    fn runs(&self) -> crate::source::RunSource {
        let channel = chasm_core::channel::Channel::parse("test-usage").unwrap();
        let paths = chasm_core::channel::ChannelPaths::new(channel, self.dir.path(), 501);
        crate::source::RunSource::new(paths)
    }

    /// A chasm session that ran agent session `native` from `from` to `to`.
    fn chat(&self, id: &str, native: &str, from: i64, to: i64, lead: Option<&str>) {
        self.chasm
            .execute(
                "INSERT INTO sessions (session_id, profile_id, cwd, created_at, harness, \
                 parent_session) VALUES (?1, 'p', '/w/app', ?2, 'claude', ?3)",
                params![id, from, lead],
            )
            .unwrap();
        self.chasm
            .execute(
                "INSERT INTO provider_sessions VALUES (?1, ?2)",
                [native, id],
            )
            .unwrap();
        self.chasm
            .execute(
                "INSERT INTO runs (session_id, run_id, end_reason, ended_at) \
                 VALUES (?1, '1', 'exited', ?2)",
                params![id, to],
            )
            .unwrap();
        self.usage
            .execute("INSERT INTO runs VALUES (?1, 1, ?2)", params![id, from])
            .unwrap();
    }

    fn reported(&self, id: &str, at: i64, input: i64, cost: Option<f64>) {
        self.chasm
            .execute(
                "INSERT INTO chat_usage VALUES (?1, 1, ?2, 'claude-x[1m]', 0, ?2, ?3, 1000, 0, \
                 10, ?4)",
                params![id, at, input, cost],
            )
            .unwrap();
    }

    fn call(&mut self, native: &str, key: i64, at_ms: i64, input: u64) {
        self.logged(native, key, at_ms, |call| call.tokens.input = input);
    }

    fn logged(&mut self, native: &str, key: i64, at_ms: i64, with: impl FnOnce(&mut Call)) {
        self.logged_in(native, 0, key, at_ms, with);
    }

    /// A call in a log made at `born_ms`.
    fn logged_in(
        &mut self,
        native: &str,
        born_ms: i64,
        key: i64,
        at_ms: i64,
        with: impl FnOnce(&mut Call),
    ) {
        let tx = self.usage.transaction().unwrap();
        let session = store::session(&tx, &log_of(Harness::Claude, native, born_ms)).unwrap();
        tx.execute(
            "UPDATE sessions SET profile_id = coalesce(profile_id, 'p') WHERE id = ?1",
            [session],
        )
        .unwrap();
        let mut call = Call {
            key,
            at_ms,
            model: "claude-x".into(),
            tokens: Tokens::default(),
            fast: Some(false),
            cost_usd: None,
        };
        with(&mut call);
        store::add(&tx, session, &call).unwrap();
        tx.commit().unwrap();
    }

    fn limit(&self, resets: i64, pct: u16, at: i64) {
        store::limit(&self.usage, "p", Harness::Claude, resets, pct, at).unwrap();
    }

    fn report(&self, range: UsageRange, now: i64) -> UsageReport {
        self.report_of("p", range, now)
    }

    fn report_of(&self, profile: &str, range: UsageRange, now: i64) -> UsageReport {
        let query = UsageQuery {
            profile: Some(profile.into()),
            harness: Some(Harness::Claude),
            range,
            midnights: (0..40)
                .rev()
                .map(|n| now.div_euclid(DAY) * DAY - n * DAY)
                .collect(),
            bars: Vec::new(),
        };
        self.answer(&query, now, &prices::Prices::shipped())
    }

    fn answer(&self, query: &UsageQuery, now: i64, prices: &prices::Prices) -> UsageReport {
        let dbs = report::Dbs {
            usage: &self.usage,
            chasm: &self.chasm,
        };
        report::report(&dbs, query, now, &HashMap::new(), prices).unwrap()
    }
}

/// Each chat's name in the tests, uncached input, and points of the limit.
fn used(report: &UsageReport) -> Vec<(String, u64, f64)> {
    let mut out: Vec<_> = (report.chats.iter().enumerate())
        .map(|(at, chat)| {
            let uses = report.uses.iter().filter(|u| u.chat == at as u32);
            let (input, limit) = uses.fold((0, 0.), |(input, limit), u| {
                (input + u.input, limit + u.limit.unwrap_or(0.))
            });
            let name = (chat.session.map(|s| s.to_string()))
                .or(chat.native_id.clone())
                .unwrap();
            (name, input, limit)
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

const WEEK: UsageRange = UsageRange::Days { days: 7 };

#[test]
fn a_chat_uses_what_its_runs_reported_and_its_log_adds_only_what_ran_outside() {
    let mut w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    w.reported(CHAT, T + 1, 500, Some(0.25));
    // The same turn as the log tells it, then a turn in a terminal.
    w.call("n1", 1, T + 1, 480);
    w.call("n1", 2, T + 5 * HOUR, 70);
    // A fork outside chasm repeats both and adds one.
    w.call("fork", 1, T + 1, 480);
    w.call("fork", 2, T + 5 * HOUR, 70);
    w.call("fork", 3, T + 6 * HOUR, 5);
    let report = w.report(WEEK, T + 7 * HOUR);
    let total: u64 = used(&report).iter().map(|(_, n, _)| n).sum();
    assert_eq!(total, 575);
    assert_eq!(used(&report)[0], (CHAT.into(), 500, 0.));
    assert_eq!(report.uses[0].cached, 1000);
    assert_eq!(report.models, ["claude-x"]);
    let chat = report.chats.iter().find(|c| c.session.is_some()).unwrap();
    assert_eq!(chat.whole, None);
    // Only the profile asked about shows, with its limit.
    w.limit(T + DAY, 40, T);
    let other = w.report_of("other", UsageRange::LimitWeek {}, T + 7 * HOUR);
    assert!(other.chats.is_empty() && other.limit.is_none());
}

/// Each rise goes to the calls since the report before, and one with none
/// to the calls after it; together they make up what was reported.
#[test]
fn a_rise_of_the_limit_is_split_between_the_chats_that_ran() {
    let mut w = World::new();
    let resets = T + 7 * DAY;
    w.call("a", 1, T + HOUR, 300);
    w.call("b", 2, T + HOUR, 100);
    w.limit(resets, 4, T + 2 * HOUR);
    // Nothing ran: the rise is the next calls'.
    w.limit(resets, 5, T + 3 * HOUR);
    w.call("b", 3, T + 4 * HOUR, 10);
    // Reported a second later, of the same week.
    w.limit(resets + 1000, 10, T + 5 * HOUR);
    w.limit(resets, 10, T + 6 * HOUR);
    w.call("a", 4, T + 7 * HOUR, 1000);
    let report = w.report(UsageRange::LimitWeek {}, T + DAY);
    assert_eq!(report.from_ms, T);
    let limit = report.limit.clone().unwrap();
    assert_eq!((limit.used_pct, limit.resets_at_ms), (10, resets));
    assert_eq!(
        used(&report),
        [("a".into(), 1300, 3.), ("b".into(), 110, 7.)]
    );
}

#[test]
fn a_cost_the_agent_does_not_say_is_worked_out_as_its_log_tells() {
    const OPUS: &str = "claude-opus-5-6";
    let mut w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    let write = |w: &World, at: i64, cost: Option<f64>| {
        w.chasm
            .execute(
                "INSERT INTO chat_usage VALUES (?1, 1, ?2, ?3, 0, ?2, 0, 0, 1000000, 0, ?4)",
                params![CHAT, at, OPUS, cost],
            )
            .unwrap();
    };
    write(&w, T + 10, Some(1.));
    write(&w, T + 20, None);
    let cost = |w: &World| {
        let report = w.report(WEEK, T + 2 * HOUR);
        let used = report.uses[0];
        (used.cost_usd.unwrap(), used.cost_listed, used.cost_partial)
    };
    // Nothing tells how long the cache writes last.
    assert_eq!(cost(&w), (1., false, true));
    // Half of them, an hour.
    w.logged("n1", 1, T + 20, |call| {
        call.model = OPUS.into();
        call.tokens = Tokens {
            cache_write: 100,
            cache_write_1h: 50,
            ..Tokens::default()
        };
    });
    let (sum, listed, partial) = cost(&w);
    assert!((sum - (1. + 2.5 + 4.)).abs() < 1e-6, "{sum}");
    assert_eq!((listed, partial), (true, false));
}

#[test]
fn a_run_at_a_speed_of_unknown_price_has_no_cost() {
    let mut w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    w.chasm
        .execute(
            "INSERT INTO chat_usage VALUES (?1, 1, ?2, 'claude-opus-5-6', 0, ?2, 100, 0, 0, 0, NULL)",
            params![CHAT, T + 10],
        )
        .unwrap();
    w.logged("n1", 1, T + 10, |call| {
        call.model = "claude-opus-5-6".into();
        call.tokens.input = 100;
        call.fast = None;
    });
    let used = w.report(WEEK, T + 2 * HOUR).uses[0];
    assert_eq!((used.input, used.cost_usd), (100, None));
}

/// Pi's calls are priced from the list without a log to tell of them, a large
/// one too, and what names no model is of the one the chat used most.
#[test]
fn a_pi_chat_s_unknown_costs_are_those_of_the_list() {
    let mut w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    w.chasm
        .execute("UPDATE sessions SET harness = 'pi'", [])
        .unwrap();
    let write = |w: &World, at: i64, model: &str, input: i64| {
        w.chasm
            .execute(
                "INSERT INTO chat_usage VALUES (?1, 1, ?2, ?3, 0, ?2, ?4, 0, 0, 0, NULL)",
                params![CHAT, at, model, input],
            )
            .unwrap();
    };
    let report = |w: &World| {
        let query = UsageQuery {
            profile: None,
            harness: None,
            range: WEEK,
            midnights: Vec::new(),
            bars: Vec::new(),
        };
        let dbs = report::Dbs {
            usage: &w.usage,
            chasm: &w.chasm,
        };
        let prices = prices::Prices::shipped();
        report::report(&dbs, &query, T + HOUR, &HashMap::new(), &prices).unwrap()
    };
    write(&w, T + 1, "google/gemma-4-31b-it", 100);
    write(
        &w,
        T + 2,
        "google/deep-research-max-preview-04-2026",
        300_000,
    );
    let costs: Vec<_> = report(&w).uses.iter().map(|u| u.cost_usd).collect();
    assert_eq!(costs[0], Some(0.));
    assert!(costs[1].is_some_and(|c| c > 0.), "{costs:?}");

    let tx = w.usage.transaction().unwrap();
    let session = store::session(&tx, &log_of(Harness::Pi, "n1", 0)).unwrap();
    for (key, model, input) in [(1, "", 500), (2, "google/gemma-4-31b-it", 100)] {
        let call = Call {
            key,
            at_ms: T + 3,
            model: model.into(),
            tokens: Tokens {
                input,
                ..Tokens::default()
            },
            fast: Some(false),
            cost_usd: None,
        };
        store::add(&tx, session, &call).unwrap();
    }
    tx.commit().unwrap();
    write(&w, T + 3, "", 500);
    let report = report(&w);
    let of = |input: u64| {
        let used = report.uses.iter().find(|u| u.input == input).unwrap();
        report.models[used.model as usize].as_str()
    };
    assert_eq!(of(600), "google/gemma-4-31b-it");
}

/// What an Antigravity run reports is its own conversation's alone, so its
/// subagents' calls are added to it, and don't say which model it used.
#[test]
fn antigravity_s_subagents_count_for_the_chat_that_started_them() {
    let mut w = World::new();
    w.chat(CHAT, "lead", T, T + HOUR, None);
    w.chasm
        .execute("UPDATE sessions SET harness = 'agy'", [])
        .unwrap();
    w.chasm
        .execute(
            "INSERT INTO chat_usage VALUES (?1, 1, ?2, '', 0, ?2, 100, 0, 0, 0, NULL)",
            params![CHAT, T + 10],
        )
        .unwrap();
    let tx = w.usage.transaction().unwrap();
    for (key, native, model, input) in [
        (1, "lead", "gemini-4-neon-high", 100),
        (2, "child", "gemini-4-carbon-high", 7000),
        (3, "outside", "gemini-4-neon-high", 20),
        (4, "outside-child", "gemini-4-neon-high", 3),
    ] {
        let session = store::session(&tx, &log_of(Harness::Agy, native, 0)).unwrap();
        let call = Call {
            key,
            at_ms: T + 10,
            model: model.into(),
            tokens: Tokens {
                input,
                ..Tokens::default()
            },
            fast: Some(false),
            cost_usd: None,
        };
        store::add(&tx, session, &call).unwrap();
    }
    tx.commit().unwrap();
    let parents = [("child", "lead"), ("outside-child", "outside")]
        .map(|(child, parent)| (child.to_owned(), parent.to_owned()));
    store::parents(&mut w.usage, Harness::Agy, &parents.into()).unwrap();
    let query = UsageQuery {
        profile: None,
        harness: None,
        range: WEEK,
        midnights: Vec::new(),
        bars: Vec::new(),
    };
    let dbs = report::Dbs {
        usage: &w.usage,
        chasm: &w.chasm,
    };
    let prices = prices::Prices::shipped();
    let report = report::report(&dbs, &query, T + HOUR, &HashMap::new(), &prices).unwrap();
    assert_eq!(
        used(&report),
        [(CHAT.into(), 7100, 0.), ("outside".into(), 23, 0.)]
    );
    let own = report.uses.iter().find(|u| u.input == 100).unwrap();
    assert_eq!(report.models[own.model as usize], "gemini-4-neon-high");
}

#[test]
fn the_limit_is_split_by_cost_and_by_tokens_where_that_is_not_known() {
    let mut w = World::new();
    for (key, native, model) in [
        (1, "opus", "claude-opus-5-6"),
        (2, "sonnet", "claude-sonnet-5-6"),
        (3, "new", "claude-unheard-of"),
    ] {
        w.logged(native, key, T + key, |call| {
            call.model = model.into();
            call.tokens.input = 1000;
        });
    }
    w.limit(T + 7 * DAY, 9, T + HOUR);
    let report = w.report(UsageRange::LimitWeek {}, T + DAY);
    let part = |name: &str| used(&report).iter().find(|u| u.0 == name).unwrap().2;
    // At $4 and $2 for a million, and at what those two come to together.
    assert!((part("opus") - 4.).abs() < 1e-6);
    assert!((part("sonnet") - 2.).abs() < 1e-6);
    assert!((part("new") - 3.).abs() < 1e-6);
}

fn reply(id: &str, output: u64) -> String {
    format!(
        "{{\"type\":\"assistant\",\"timestamp\":\"2026-12-10T09:00:00Z\",\"message\":\
         {{\"id\":\"{id}\",\"model\":\"m\",\"usage\":{{\"input_tokens\":1,\
         \"output_tokens\":{output}}}}}}}\n"
    )
}

/// A log is read on from where it was left, also by the next chasmd; one
/// read again whole adds nothing, and one cut short or gone takes nothing.
#[test]
fn a_log_is_read_once_however_it_changes() {
    let w = World::new();
    let path: PathBuf = w.dir.path().join("s1.jsonl");
    let source = Source {
        harness: Harness::Claude,
        path: path.clone(),
        compressed: false,
        native_id: Some("s1".into()),
    };
    let look = || {
        let mut db = store::open(&w.dir.path().join(store::FILE)).unwrap();
        let read = store::files(&db).unwrap();
        let stat = Stat::of(&path).unwrap();
        let done = reader::log(&mut db, &source, &stat, &read);
        assert!(matches!(done, Ok(Ok(()))));
        let count = "SELECT count(*), sum(output) FROM calls";
        w.usage
            .query_row(count, [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
    };
    std::fs::write(&path, reply("a", 1) + &reply("a", 5)).unwrap();
    assert_eq!(look(), (1, 5));
    let mut file = std::fs::File::options().append(true).open(&path).unwrap();
    // The end of a reply, then one still being written.
    file.write_all((reply("a", 6) + &reply("b", 2)[..40]).as_bytes())
        .unwrap();
    assert_eq!(look(), (1, 6));
    file.write_all(&reply("b", 2).as_bytes()[40..]).unwrap();
    assert_eq!(look(), (2, 8));
    std::fs::write(&path, reply("b", 2)).unwrap();
    assert_eq!(look(), (2, 8));
}

#[test]
fn a_newer_store_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(store::FILE);
    let db = store::open(&path).unwrap();
    db.pragma_update(None, "user_version", 999).unwrap();
    assert!(store::open(&path).is_err());
}

impl World {
    /// Totals all days before `now`'s.
    fn total(&mut self, prices: &prices::Prices, now: i64) {
        totals::update(&self.usage, &self.chasm, prices, i64::MIN, now).unwrap();
    }

    fn all(&self, now: i64, bars: Vec<i64>, prices: &prices::Prices) -> UsageReport {
        let query = UsageQuery {
            profile: None,
            harness: None,
            range: UsageRange::All {},
            midnights: Vec::new(),
            bars,
        };
        self.answer(&query, now, prices)
    }

    /// `ask`'s answer, which must be what the calls alone make it.
    fn same(&self, ask: impl Fn(&World) -> UsageReport) -> UsageReport {
        let world = World::new();
        for (from, name) in [
            (&self.usage, store::FILE),
            (&self.chasm, crate::db::DB_FILE),
        ] {
            let path = world.dir.path().join(format!("copy-{name}"));
            from.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
                .unwrap();
        }
        let open = |name| Connection::open(world.dir.path().join(format!("copy-{name}"))).unwrap();
        let world = World {
            usage: open(store::FILE),
            chasm: open(crate::db::DB_FILE),
            dir: world.dir,
        };
        (world.usage)
            .execute_batch("DELETE FROM totals; DELETE FROM sizes;")
            .unwrap();
        let (by_calls, got) = (ask(&world), ask(self));
        let uses = |report: &UsageReport| {
            let mut uses: Vec<_> = (report.uses.iter())
                .map(|u| {
                    let chat = &report.chats[u.chat as usize];
                    let of = (chat.session, chat.native_id.clone());
                    let cents = u.cost_usd.map(|c| (c * 1e8).round() as i64);
                    let tokens = (u.input, u.cached, u.output);
                    let model = report.models[u.model as usize].clone();
                    (
                        of,
                        model,
                        u.day,
                        tokens,
                        cents,
                        u.cost_partial,
                        u.cost_listed,
                    )
                })
                .collect();
            uses.sort();
            uses
        };
        assert_eq!(uses(&got), uses(&by_calls));
        let times = |report: &UsageReport| {
            let last = report
                .chats
                .iter()
                .map(|c| (c.session, c.native_id.clone(), c.last_ms));
            let mut last: Vec<_> = last.collect();
            last.sort();
            (report.from_ms, report.days.clone(), last)
        };
        assert_eq!(times(&got), times(&by_calls));
        got
    }
}

fn input(report: &UsageReport) -> u64 {
    report.uses.iter().map(|u| u.input).sum()
}

/// Whichever log is read first, a call that several have is the chat's whose
/// log is the oldest, when it was made, with the most tokens any tells of.
#[test]
fn a_copied_call_counts_once_for_its_original() {
    let copies = [
        ("original", T - 9 * DAY, T - 9 * DAY, 10, 5),
        ("fork", T, T + 1, 10, 7),
        ("resumed", T - DAY, T - 9 * DAY, 10, 6),
    ];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let mut w = World::new();
        for (name, born, at, input, output) in order.map(|n| copies[n]) {
            w.logged_in(name, born, 1, at, |call| {
                call.tokens.input = input;
                call.tokens.output = output;
            });
        }
        // The fork's own.
        w.logged_in("fork", T, 2, T + HOUR, |call| call.tokens.input = 3);
        for _ in 0..2 {
            // It was made before the range, whatever time the fork gave it.
            let week = w.report(WEEK, T + DAY);
            assert_eq!(used(&week), [("fork".into(), 3, 0.)]);
            let all = w.same(|w| w.all(T + DAY, Vec::new(), &prices::Prices::shipped()));
            assert_eq!(used(&all)[1], ("original".into(), 10, 0.));
            assert_eq!(all.uses.iter().map(|u| u.output).sum::<u64>(), 7);
            assert_eq!(all.from_ms, T - 9 * DAY);
            w.total(&prices::Prices::shipped(), T + DAY);
        }
    }
}

/// A run of chasm's made what a fork outside copied, though that has another
/// time there; a fork in chasm didn't make what it copied from outside.
#[test]
fn a_run_has_its_own_calls_and_not_those_it_copied() {
    let mut w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    w.reported(CHAT, T + 1, 500, None);
    w.logged_in("n1", T, 1, T + 1, |call| call.tokens.input = 480);
    w.logged_in("outside", T + DAY, 1, T + DAY, |call| {
        call.tokens.input = 480
    });
    w.chat(WORKER, "n2", T + 2 * DAY, T + 3 * DAY, None);
    w.logged_in("source", T, 2, T + 2, |call| call.tokens.input = 30);
    w.logged_in("n2", T + 2 * DAY, 2, T + 2 * DAY, |call| {
        call.tokens.input = 30
    });
    let report = w.report(WEEK, T + 4 * DAY);
    assert_eq!(
        used(&report),
        [(CHAT.into(), 500, 0.), ("source".into(), 30, 0.)]
    );
}

/// Prices of one model with a price for calls over `size`.
fn tiered(rate: u32, size: u32) -> prices::Prices {
    let model = |id: &str| {
        format!(
            r#"{{"models": {{"{id}": {{"cost": {{"input": {rate}, "output": 10, "cache_read": 1,
               "cache_write": 5, "tiers": [{{"input": 50, "output": 60, "cache_read": 7,
               "cache_write": 70, "tier": {{"size": {size}}}}}]}},
               "experimental": {{"modes": {{"fast": {{"cost": {{"input": 90, "output": 95,
               "cache_read": 9, "cache_write": 99}}}}}}}}}}}}}}"#
        )
    };
    let json = format!(
        r#"{{"anthropic": {}, "openai": {}, "google": {}}}"#,
        model("claude-x"),
        model("o"),
        model("g")
    );
    prices::Prices::read(json.as_bytes()).unwrap()
}

/// Totals say what the calls do: of every kind of price, once more is read,
/// with other prices, in other time zones, and as chasm's runs change.
#[test]
fn totals_tell_what_the_calls_do() {
    let mut w = World::new();
    let now = T + 100 * DAY;
    let list = tiered(3, 1000);
    w.chat(CHAT, "s1", T + 10 * DAY, T + 20 * DAY, None);
    let mut key = 0;
    let mut fill = |w: &mut World, sessions: std::ops::Range<i64>| {
        for session in sessions {
            for n in 0..200 {
                key += 1;
                let at = T + session * DAY + n * 7 * HOUR + n * 61_000;
                w.logged_in(&format!("s{session}"), T + session, key, at, |call| {
                    call.tokens = Tokens {
                        input: 13 * (n as u64 % 11),
                        cache_read: 97 * (n as u64 % 17),
                        cache_write: 10 * (n as u64 % 5),
                        cache_write_1h: 10 * (n as u64 % 3).min(n as u64 % 5),
                        output: n as u64,
                    };
                    call.fast = [Some(true), None, Some(false)][(n as usize % 13).min(2)];
                    call.cost_usd = (n % 19 == 0).then_some(0.01);
                });
            }
        }
    };
    let months = |shift: i64| (0..9).map(|n| T + 11 * n * DAY + shift).collect::<Vec<_>>();
    fill(&mut w, 1..4);
    w.total(&list, now);
    let rows = |w: &World, table: &str| -> i64 {
        let count = format!("SELECT count(*) FROM {table}");
        w.usage.query_row(&count, [], |r| r.get(0)).unwrap()
    };
    assert_eq!(rows(&w, "untotalled"), 0);
    let first = w.same(|w| w.all(now, months(0), &list));
    assert!(first.uses.iter().any(|u| u.cost_usd.is_some()));
    // In a zone 5:45 off, on a day and at an odd time.
    w.same(|w| w.all(now, months(-23 * HOUR / 4), &list));
    w.same(|w| w.all(now, months(1234), &list));
    // With other prices, of the same sizes and of another.
    w.same(|w| w.all(now, months(0), &tiered(8, 1000)));
    let other = tiered(8, 500);
    w.same(|w| w.all(now, months(0), &other));
    w.total(&other, now);
    w.same(|w| w.all(now, months(0), &other));
    // Older logs are read, and an older original of a copied call.
    fill(&mut w, 0..1);
    w.logged_in("older", T - 5 * DAY, 1, T - 5 * DAY, |call| {
        call.tokens.input = 1
    });
    let late = w.same(|w| w.all(now, months(0), &other));
    assert_eq!(late.from_ms, T - 5 * DAY);
    w.total(&other, now);
    w.same(|w| w.all(now, months(0), &other));
    // A run turns out to have ended before.
    w.chasm
        .execute("UPDATE runs SET ended_at = ?1", [T + 12 * DAY])
        .unwrap();
    let ended = w.same(|w| w.all(now, months(0), &other));
    assert!(input(&ended) > input(&late));
    w.total(&other, now);
    w.same(|w| w.all(now, months(0), &other));
    // Days that the range starts or ends in.
    let query = |w: &World| {
        let query = UsageQuery {
            profile: None,
            harness: None,
            range: UsageRange::Days { days: 3 },
            midnights: (0..3).map(|n| T + (20 + n) * DAY + 5 * HOUR).collect(),
            bars: Vec::new(),
        };
        w.answer(&query, T + 22 * DAY + 9 * HOUR + 123_456, &other)
    };
    assert_eq!(w.same(query).days.len(), 3);
}

#[test]
fn a_deleted_chat_keeps_all_but_its_title() {
    let mut w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    w.chat(WORKER, "n2", T, T + HOUR, Some(CHAT));
    w.chasm
        .execute(
            "INSERT INTO dispositions (session_id, generation, kind, since_ms, action_id) \
             SELECT session_id, 1, 'archived', 0, 'a' FROM sessions",
            [],
        )
        .unwrap();
    w.reported(CHAT, T + 1, 500, Some(0.25));
    w.reported(WORKER, T + 1, 40, None);
    w.call("n1", 1, T + 1, 480);
    w.call("n1", 2, T + 5 * HOUR, 70);
    let ask = |w: &World| w.report(WEEK, T + 7 * HOUR);
    let before = ask(&w);
    assert!(before.chats.iter().all(|c| !c.deleted));
    assert!(crate::history_delete::purge(&w.chasm, &w.runs(), CHAT).unwrap());
    store::forget(&w.usage, Harness::Claude, "n1").unwrap();
    // The log is read once more.
    w.call("n1", 2, T + 5 * HOUR, 70);
    let after = ask(&w);
    assert_eq!(used(&after), used(&before));
    let cost = |r: &UsageReport| r.uses.iter().filter_map(|u| u.cost_usd).sum::<f64>();
    assert_eq!(cost(&after), cost(&before));
    assert_eq!(after.models, before.models);
    let lead = (after.chats.iter())
        .position(|c| c.session.is_some_and(|s| s.to_string() == CHAT))
        .unwrap();
    let chat = &after.chats[lead];
    assert_eq!(
        (chat.deleted, chat.gone, &*chat.cwd),
        (true, true, "/w/app")
    );
    let outside = (after.chats.iter()).find(|c| c.native_id.is_some());
    assert!(outside.is_some_and(|c| c.deleted && c.gone));
    let worker = after.chats.iter().find(|c| c.lead.is_some()).unwrap();
    assert_eq!((worker.lead, worker.deleted), (Some(lead as u32), false));
}

/// A title goes for good with a session deleted in chasm, and stays with one
/// whose log went otherwise.
#[test]
fn what_the_history_has_is_named_and_can_be_opened() {
    let mut w = World::new();
    for (key, native) in [(1, "a"), (2, "b")] {
        w.call(native, key, T, 5);
    }
    let history = w.dir.path().join(chasm_history::index::INDEX_FILE);
    let index = Connection::open(&history).unwrap();
    index
        .execute_batch(
            "CREATE TABLE sessions (harness, native_id, title, cwd, profile_id); \
             INSERT INTO sessions VALUES ('claude', 'a', 'One', '/w/a', 'p'), \
               ('claude', 'b', 'Two', '/w/b', 'p');",
        )
        .unwrap();
    let look = |change: &str| {
        index.execute_batch(change).unwrap();
        if change.is_empty() {
            store::forget(&w.usage, Harness::Claude, "a").unwrap();
        }
        reader::describe(&w.usage, &history, None).unwrap();
        let mut chats = w.report(WEEK, T + HOUR).chats;
        chats.sort_by(|a, b| a.native_id.cmp(&b.native_id));
        (chats.into_iter())
            .map(|c| (c.title, c.cwd, c.deleted, c.gone))
            .collect::<Vec<_>>()
    };
    let chat = |title: &str, cwd: &str, deleted, gone| (title.into(), cwd.into(), deleted, gone);
    let named = [
        chat("One", "/w/a", false, false),
        chat("Two", "/w/b", false, false),
    ];
    assert_eq!(look("SELECT 1"), named);
    // Deleted, with the history as it was read before.
    assert_eq!(look("")[0], chat("", "/w/a", true, false));
    let gone = [
        chat("", "/w/a", true, true),
        chat("Two", "/w/b", false, true),
    ];
    assert_eq!(look("DELETE FROM sessions"), gone);
}

/// A report lists so many chats and adds up the rest, which leaves every sum
/// as it is.
#[test]
fn a_report_lists_the_chats_that_used_the_most() {
    let mut w = World::new();
    let (lead, workers) = (10_000, report::WORKERS as u64 + 10);
    w.chat(CHAT, "lead", T, T + HOUR, None);
    w.reported(CHAT, T + 1, lead, None);
    for n in 0..workers {
        let id = format!("01K0A7Z8B4C5D6E7F8G9HJ{n:04}");
        w.chat(&id, &format!("w{n}"), T, T + HOUR, Some(CHAT));
        w.reported(&id, T + 1, 1 + n as i64, None);
    }
    let others = report::LISTED as i64 + 30;
    for n in 0..others {
        w.call(&format!("o{n}"), n, T, 5000 + n as u64);
        let cwd = format!("/w/{}__worktrees/t{n}/x", ["app", "web"][n as usize % 2]);
        w.usage
            .execute(
                "UPDATE sessions SET cwd = ?1 WHERE native_id = ?2",
                [cwd, format!("o{n}")],
            )
            .unwrap();
    }
    let report = w.report(WEEK, T + HOUR);
    let sum = lead as u64
        + (1..=workers).sum::<u64>()
        + (0..others as u64).map(|n| 5000 + n).sum::<u64>();
    assert_eq!(input(&report), sum);
    let at = (report.chats.iter()).position(|c| c.session.is_some_and(|s| s.to_string() == CHAT));
    let of = |chat: usize| -> u64 {
        let uses = report.uses.iter().filter(|u| u.chat as usize == chat);
        uses.map(|u| u.input).sum()
    };
    let together: Vec<_> = (report.chats.iter().enumerate())
        .filter_map(|(n, c)| {
            Some((
                c.cwd.as_str(),
                c.together?,
                c.lead.map(|l| l as usize),
                of(n),
            ))
        })
        .collect();
    // Its lead's workers used the least, as did the first of the others.
    let dropped = |web: i64| {
        (0..31)
            .filter(|n| n % 2 == web)
            .map(|n| 5000 + n as u64)
            .sum()
    };
    assert_eq!(
        together,
        [
            ("/w/app", 10, at, 55),
            ("/w/app__worktrees", 16, None, dropped(0)),
            ("/w/web__worktrees", 15, None, dropped(1)),
        ]
    );
    let listed = report.chats.len() - together.len();
    assert_eq!(listed, report::LISTED + report::WORKERS);
}

/// A log told of a call at one time and then at an earlier one, in another
/// file of the session or as it is read once more.
#[test]
fn a_call_that_turns_out_older_moves_out_of_its_day_s_total() {
    let mut w = World::new();
    let list = prices::Prices::shipped();
    w.call("a", 1, T + 3 * DAY, 10);
    w.total(&list, T + 9 * DAY);
    w.call("a", 1, T + DAY, 10);
    w.total(&list, T + 9 * DAY);
    let bars = (0..9).map(|n| T + n * DAY).collect::<Vec<_>>();
    let all = w.same(|w| w.all(T + 9 * DAY, bars.clone(), &list));
    assert_eq!(input(&all), 10);
}

/// A log whose session came after the sessions were read stays to be totalled.
#[test]
fn what_is_read_while_a_day_is_totalled_is_not_lost() {
    let mut w = World::new();
    w.call("a", 1, T, 10);
    let mut reader = store::open(&w.dir.path().join(store::FILE)).unwrap();
    let tx = reader.transaction().unwrap();
    let whose = whose::Whose::read(&tx, &w.chasm).unwrap();
    tx.commit().unwrap();
    w.call("b", 2, T, 20);
    let sizes = Default::default();
    assert!(!totals::total(&reader, &whose, &sizes, T / DAY).unwrap());
    let all = w.same(|w| w.all(T + DAY, Vec::new(), &tiered(1, 1)));
    assert_eq!(input(&all), 30);
    let left: i64 = (w.usage)
        .query_row("SELECT count(*) FROM untotalled", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 1);
}

#[test]
fn a_deleted_lead_that_used_nothing_still_leads() {
    let w = World::new();
    w.chat(CHAT, "n1", T, T + HOUR, None);
    w.chat(WORKER, "n2", T, T + HOUR, Some(CHAT));
    w.reported(WORKER, T + 1, 40, None);
    w.chasm
        .execute(
            "INSERT INTO dispositions (session_id, generation, kind, since_ms, action_id) \
             VALUES (?1, 1, 'archived', 0, 'a')",
            [CHAT],
        )
        .unwrap();
    assert!(crate::history_delete::purge(&w.chasm, &w.runs(), CHAT).unwrap());
    let report = w.report(WEEK, T + HOUR);
    let lead = report.chats.iter().find_map(|c| c.lead).expect("a lead");
    assert!(report.chats[lead as usize].deleted);
}

/// Of a model whose list has no price for what is read from the cache or
/// written to it, only the calls that did either have no cost.
#[test]
fn calls_with_a_known_cost_keep_it_beside_those_without() {
    let model = r#"{"models": {"claude-x": {"cost": {"input": 3, "output": 10,
        "tiers": [{"input": 6, "output": 20, "tier": {"size": 9000000}}]}}}}"#;
    let json = format!(r#"{{"anthropic": {model}, "openai": {model}, "google": {model}}}"#);
    let list = prices::Prices::read(json.as_bytes()).unwrap();
    let mut w = World::new();
    for (key, cache_read, cache_write) in [(1, 0, 0), (2, 5, 0), (3, 0, 5), (4, 5, 5)] {
        w.logged("a", key, T + key, |call| {
            call.tokens = Tokens {
                input: 1_000_000,
                cache_read,
                cache_write,
                ..Tokens::default()
            };
        });
    }
    w.total(&list, T + 2 * DAY);
    let all = w.same(|w| w.all(T + 2 * DAY, Vec::new(), &list));
    assert_eq!(
        (all.uses[0].cost_usd, all.uses[0].cost_partial),
        (Some(3.), true)
    );
}

#[test]
fn the_last_limit_week_is_offered_when_there_is_one() {
    let offered = |resets: &[i64], now: i64| {
        let mut w = World::new();
        w.call("a", 1, T - 100 * DAY, 1);
        for at in resets {
            w.limit(*at, 50, at - HOUR);
        }
        let last = w.report(UsageRange::LastLimitWeek {}, now);
        for range in [UsageRange::LimitWeek {}, WEEK] {
            assert_eq!(w.report(range, now).last_week, last.last_week);
        }
        assert_eq!(last.last_week, last.limit.is_some());
        last.limit
            .map(|l| (l.resets_at_ms, last.from_ms, last.to_ms))
    };
    let week = |at: i64| Some((at, at - 7 * DAY, at));
    assert_eq!(offered(&[], T), None);
    assert_eq!(offered(&[T + DAY], T), None);
    // It just ended, and nothing is known of the next yet.
    assert_eq!(offered(&[T], T + HOUR), week(T));
    assert_eq!(offered(&[T - 7 * DAY, T], T + HOUR), week(T));
    assert_eq!(offered(&[T, T + 7 * DAY], T + HOUR), week(T));
    // The next began some days after it.
    assert_eq!(offered(&[T, T + 10 * DAY], T + 4 * DAY), week(T));
    // A week or more went by with none.
    assert_eq!(offered(&[T, T + 14 * DAY], T + 8 * DAY), None);
    assert_eq!(offered(&[T - 7 * DAY, T], T + 7 * DAY), None);
    assert_eq!(offered(&[T - 107 * DAY, T - 100 * DAY], T), None);
}

/// A fork still has what it copied once its source is deleted in OpenCode,
/// whose calls these stay.
#[test]
fn an_opencode_fork_doesn_t_take_over_its_deleted_source_s_calls() {
    let w = World::new();
    let path = w.dir.path().join("opencode.db");
    let opencode = Connection::open(&path).unwrap();
    let message = r#"{"tokens": {"input": 7}, "model": {"id": "m", "providerID": "openai"}}"#;
    opencode
        .execute_batch(&format!(
            "CREATE TABLE session_v2 (id TEXT, parent_id TEXT, directory TEXT, \
               fork_session_id TEXT, time_created INTEGER);
             CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, \
               time_created INTEGER, data TEXT);
             INSERT INTO session_v2 VALUES ('z', NULL, '/w', NULL, {T});
             INSERT INTO session_message VALUES ('z1', 'z', 'assistant', 1, {T} + 10, '{message}');"
        ))
        .unwrap();
    let mut reader = reader::Reader {
        shared: Weak::new(),
        flags: Arc::default(),
        inbox: channel().1,
        db: store::open(&w.dir.path().join(store::FILE)).unwrap(),
        prices: Arc::new(Mutex::new(Arc::new(prices::Prices::shipped()))),
        settled_chats: HashMap::new(),
    };
    assert!(reader.database(&path).is_ok());
    opencode
        .execute_batch(&format!(
            "DELETE FROM session_v2; DELETE FROM session_message;
             INSERT INTO session_v2 VALUES ('a', NULL, '/w', 'z', {T} + 100);
             INSERT INTO session_message VALUES ('a1', 'a', 'assistant', 1, {T} + 10, '{message}');"
        ))
        .unwrap();
    assert!(reader.database(&path).is_ok());
    let all = w.all(T + DAY, Vec::new(), &prices::Prices::shipped());
    assert_eq!(used(&all), [("z".into(), 7, 0.)]);
}

/// Batched commits and in-memory `untotalled`/`sessions` bound aggregation
/// produce identical `first_ms`, `last_ms`, `untotalled` days, and totals
/// (including shared call keys across sessions and earlier `born_ms` within
/// the same batch).
#[test]
fn batched_store_add_matches_single_call_bounds_and_untotalled() {
    let mut w_batch = World::new();
    let mut w_single = World::new();
    let mk_call = |key, at_ms, input| Call {
        key,
        at_ms,
        model: "claude-opus-5-6".into(),
        tokens: Tokens {
            input,
            ..Tokens::default()
        },
        fast: Some(false),
        cost_usd: None,
    };

    // Feed the exact same sequence:
    // - session "a" (born_ms = 200) gets call 1 (day 2) and call 2 (day 4)
    // - session "b" (born_ms = 300) shares call 1 at an earlier time (day 1)
    // - session "a" appears again in the same batch with an earlier born_ms (100)
    // - session "b" gets a token bump on call 1
    let seq = [
        ("a", 200, mk_call(1, T + 2 * DAY, 100)),
        ("a", 200, mk_call(2, T + 4 * DAY, 200)),
        ("b", 300, mk_call(1, T + DAY, 100)),
        ("a", 100, mk_call(3, T + 5 * DAY, 50)),
        ("b", 300, mk_call(1, T + DAY, 150)),
    ];

    {
        let tx = w_batch.usage.transaction().unwrap();
        let mut batch = store::Batch::default();
        for (native, born, call) in &seq {
            let sid = batch
                .session(&tx, &log_of(Harness::Claude, native, *born))
                .unwrap();
            batch.add(&tx, sid, call).unwrap();
        }
        batch.flush(&tx).unwrap();
        tx.commit().unwrap();
    }
    for (native, born, call) in &seq {
        let tx = w_single.usage.transaction().unwrap();
        let sid = store::session(&tx, &log_of(Harness::Claude, native, *born)).unwrap();
        store::add(&tx, sid, call).unwrap();
        tx.commit().unwrap();
    }

    let snapshot = |db: &Connection| {
        let sessions: Vec<(String, i64, i64, i64)> = db
            .prepare(
                "SELECT native_id, born_ms, first_ms, last_ms FROM sessions ORDER BY native_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let untotalled: Vec<i64> = db
            .prepare("SELECT day FROM untotalled ORDER BY day")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (sessions, untotalled)
    };
    assert_eq!(snapshot(&w_batch.usage), snapshot(&w_single.usage));

    let prices = prices::Prices::shipped();
    w_batch.total(&prices, T + 10 * DAY);
    w_single.total(&prices, T + 10 * DAY);
    let r_batch = w_batch.all(T + 10 * DAY, Vec::new(), &prices);
    let r_single = w_single.all(T + 10 * DAY, Vec::new(), &prices);
    assert_eq!(used(&r_batch), used(&r_single));
}

/// Parallel bulk scanning via `Reader::read` deduplicates shared call keys
/// across files and is idempotent on repeat passes.
#[test]
fn parallel_log_scan_is_exact_and_idempotent() {
    use chasm_history::adapters::{Store, Stores};

    let w = World::new();
    let claude_root = w.dir.path().join("claude");
    let proj_dir = claude_root.join("projects").join("proj-a");
    std::fs::create_dir_all(&proj_dir).unwrap();

    // 12 files (>= PARALLEL_FILES) with 10 calls each, including 1 shared call
    // between adjacent files.
    for f in 0..12usize {
        let mut buf = String::new();
        for c in 0..10usize {
            let msg_id = if c == 0 && f > 0 {
                format!("m_{}_0", f - 1)
            } else {
                format!("m_{f}_{c}")
            };
            buf.push_str(&reply(&msg_id, (c + 1) as u64));
        }
        std::fs::write(proj_dir.join(format!("s{f:02}.jsonl")), buf).unwrap();
    }

    let history_path = w.dir.path().join(chasm_history::index::INDEX_FILE);
    let hist = Connection::open(&history_path).unwrap();
    hist.execute_batch(
        "CREATE TABLE sessions (harness, native_id, title, cwd, profile_id);
         INSERT INTO sessions VALUES ('claude', 's00', 'First', '/w/a', 'p');",
    )
    .unwrap();
    drop(hist);

    let stores = Stores::new(vec![Store::new(Harness::Claude, claude_root, "p")]);
    let chasm_path = w.dir.path().join(crate::db::DB_FILE);
    let usage_path = w.dir.path().join(store::FILE);
    let mut reader = reader::Reader {
        shared: Weak::new(),
        flags: Arc::default(),
        inbox: channel().1,
        db: store::open(&usage_path).unwrap(),
        prices: Arc::new(Mutex::new(Arc::new(prices::Prices::shipped()))),
        settled_chats: HashMap::new(),
    };
    assert!(
        reader
            .read(&w.runs(), &chasm_path, &history_path, stores.clone())
            .is_ok()
    );
    let calls_after_first: i64 = reader
        .db
        .query_row("SELECT count(*) FROM calls", [], |r| r.get(0))
        .unwrap();
    let files_after_first: i64 = reader
        .db
        .query_row("SELECT count(*) FROM files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(files_after_first, 12);
    assert_eq!(calls_after_first, 120);

    // Repeat pass changes nothing.
    assert!(
        reader
            .read(&w.runs(), &chasm_path, &history_path, stores)
            .is_ok()
    );
    let calls_after_second: i64 = reader
        .db
        .query_row("SELECT count(*) FROM calls", [], |r| r.get(0))
        .unwrap();
    assert_eq!(calls_after_second, calls_after_first);

    // `describe(only: Some(...))` updates only the requested session.
    let hist = Connection::open(&history_path).unwrap();
    hist.execute(
        "UPDATE sessions SET title = 'Renamed' WHERE native_id = 's00'",
        [],
    )
    .unwrap();
    drop(hist);
    reader::describe(&reader.db, &history_path, Some("s00")).unwrap();
    let title: String = reader
        .db
        .query_row(
            "SELECT title FROM sessions WHERE native_id = 's00'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(title, "Renamed");
}

/// Skipping already-ended chats on repeat passes still picks up a chat once it
/// is resumed with a new run.
#[test]
fn settled_ended_chat_is_picked_up_when_resumed() {
    use chasm_history::adapters::Stores;

    let w = World::new();
    let run_source = w.runs();
    let history_path = w.dir.path().join(chasm_history::index::INDEX_FILE);
    Connection::open(&history_path)
        .unwrap()
        .execute_batch("CREATE TABLE sessions (harness, native_id, title, cwd, profile_id);")
        .unwrap();

    // Ended session at run 1.
    w.chasm
        .execute(
            "INSERT INTO sessions (session_id, profile_id, cwd, current_run, created_at, harness) \
             VALUES (?1, 'p', '/w/app', '1', ?2, 'claude')",
            params![CHAT, T],
        )
        .unwrap();
    w.chasm
        .execute(
            "INSERT INTO runs (session_id, run_id, end_reason, ended_at) \
             VALUES (?1, '1', 'exited', ?2)",
            params![CHAT, T + HOUR],
        )
        .unwrap();
    let dir1 = run_source.dir(CHAT, chasm_model::RunSeq(1));
    std::fs::create_dir_all(&dir1).unwrap();
    std::fs::write(
        dir1.join("child.json"),
        format!(
            r#"{{"pid":1,"pgid":1,"boot_uuid":"b","start_us":{}}}"#,
            T * 1000
        ),
    )
    .unwrap();
    let result_line = |input: u64| {
        format!(
            "{{\"type\":\"result\",\"total_cost_usd\":0.1,\"modelUsage\":\
             {{\"claude-opus-5-6\":{{\"inputTokens\":{input},\"outputTokens\":10,\
             \"cacheReadInputTokens\":0,\"cacheCreationInputTokens\":0,\"costUSD\":0.1}}}}}}\n"
        )
    };
    std::fs::write(dir1.join("out.bin"), result_line(100)).unwrap();

    let chasm_path = w.dir.path().join(crate::db::DB_FILE);
    let usage_path = w.dir.path().join(store::FILE);
    let mut reader = reader::Reader {
        shared: Weak::new(),
        flags: Arc::default(),
        inbox: channel().1,
        db: store::open(&usage_path).unwrap(),
        prices: Arc::new(Mutex::new(Arc::new(prices::Prices::shipped()))),
        settled_chats: HashMap::new(),
    };
    let stores = Stores::default();

    // First pass indexes run 1 and marks CHAT settled at run "1".
    assert!(
        reader
            .read(&run_source, &chasm_path, &history_path, stores.clone())
            .is_ok()
    );
    assert_eq!(
        reader.settled_chats.get(CHAT).map(String::as_str),
        Some("1")
    );
    let runs_count = |db: &Connection| -> i64 {
        db.query_row(
            "SELECT count(*) FROM runs WHERE session_id = ?1",
            [CHAT],
            |r| r.get(0),
        )
        .unwrap()
    };
    let spent_input = |db: &Connection| -> i64 {
        db.query_row(
            "SELECT coalesce(sum(input), 0) FROM chat_usage WHERE session_id = ?1",
            [CHAT],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(runs_count(&reader.db), 1);
    assert_eq!(spent_input(&w.chasm), 100);

    // Second pass skips CHAT without error.
    assert!(
        reader
            .read(&run_source, &chasm_path, &history_path, stores.clone())
            .is_ok()
    );

    // Resume CHAT with run 2 (live, not yet in `runs`).
    w.chasm
        .execute(
            "UPDATE sessions SET current_run = '2' WHERE session_id = ?1",
            [CHAT],
        )
        .unwrap();
    let dir2 = run_source.dir(CHAT, chasm_model::RunSeq(2));
    std::fs::create_dir_all(&dir2).unwrap();
    std::fs::write(
        dir2.join("child.json"),
        format!(
            r#"{{"pid":2,"pgid":2,"boot_uuid":"b","start_us":{}}}"#,
            (T + 2 * HOUR) * 1000
        ),
    )
    .unwrap();
    std::fs::write(dir2.join("out.bin"), result_line(250)).unwrap();

    // Next pass picks up run 2 immediately!
    assert!(
        reader
            .read(&run_source, &chasm_path, &history_path, stores)
            .is_ok()
    );
    assert_eq!(runs_count(&reader.db), 2);
    // Claude `modelUsage` is a running total across runs, so run 2 adds +150.
    assert_eq!(spent_input(&w.chasm), 250);
}
