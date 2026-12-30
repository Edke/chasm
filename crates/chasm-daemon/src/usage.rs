//! What agents used, for the usage page: every session's tokens and cost by
//! day and model, and an estimate of what of Claude's weekly limit each took.
//!
//! What a chasm session used is what its runs reported ([`crate::spent`]), as
//! the chat itself shows it. What sessions outside chasm used is read from
//! the harnesses' logs into `usage.sqlite` ([`store`]) by a thread of its own
//! ([`reader`]), at utility priority and only after the history is read. It
//! goes on where it left off after a restart, reads of a log only what is
//! new, and keeps all it ever read. Another thread answers
//! [`FetchReq::Usage`](chasm_protocol::FetchReq::Usage) ([`report`]). Where an
//! agent doesn't say what a call cost, it goes by a list of prices
//! ([`prices`]).
//!
//! The logs of chasm's own sessions are read too: they say when in a turn
//! each call was made, which the split of the limit goes by, and hold what
//! such a session used in a terminal, outside its runs.
//!
//! A deleted session loses its title and keeps the rest: what it used that
//! isn't read yet is read before its files go ([`Usage::keep`]).

mod prices;
mod reader;
mod report;
mod store;
mod totals;
mod whose;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::thread;

use chasm_model::{Harness, PlanUsage, SessionId};
use chasm_protocol::{FetchBody, FetchError, UsageQuery, UsageReading};
use rusqlite::{Connection, OpenFlags};

use crate::Shared;
use crate::history::Reply;

enum Msg {
    /// A pass was asked for.
    Look,
    /// How full `profile`'s limits are.
    Limit {
        profile: String,
        harness: Harness,
        usage: PlanUsage,
    },
    Stop,
}

struct Ask {
    conn: u64,
    query: UsageQuery,
    reply: Reply,
}

#[derive(Default)]
struct Flags {
    /// How far the first pass is; `None` once it is over.
    reading: Mutex<Option<UsageReading>>,
    /// A pass was asked for since the last one ended.
    look: AtomicBool,
}

impl Flags {
    fn asked(&self) -> bool {
        self.look.swap(false, Ordering::AcqRel)
    }
}

pub(crate) struct Usage {
    flags: Arc<Flags>,
    reader: Sender<Msg>,
    asks: Sender<Ask>,
    /// The ends the threads take when they start.
    inbox: Mutex<Option<(Receiver<Msg>, Receiver<Ask>)>>,
    titles: Arc<Mutex<HashMap<SessionId, String>>>,
}

impl Usage {
    pub(crate) fn new() -> Self {
        let (reader, inbox) = channel();
        let (asks, asked) = channel();
        Self {
            flags: Arc::default(),
            reader,
            asks,
            inbox: Mutex::new(Some((inbox, asked))),
            titles: Arc::default(),
        }
    }

    /// Starts reading and answering, once.
    pub(crate) fn start(&self, shared: &Arc<Shared>) {
        let Some((inbox, asked)) = self.inbox.lock().unwrap().take() else {
            return;
        };
        let path = shared.paths.data_dir.join(store::FILE);
        let db = match store::open(&path) {
            Ok(db) => db,
            Err(e) => {
                // Dropping their ends fails what is asked.
                eprintln!("chasmd: cannot open {}: {e}", path.display());
                return;
            }
        };
        let book = prices::Book::open(&shared.paths.data_dir);
        let reader = reader::Reader {
            prices: book.shared(),
            shared: Arc::downgrade(shared),
            flags: self.flags.clone(),
            inbox,
            db,
            settled_chats: HashMap::new(),
        };
        thread::Builder::new()
            .name("usage-read".into())
            .spawn(move || reader.run())
            .expect("spawn the usage reader");
        let (weak, flags) = (Arc::downgrade(shared), self.flags.clone());
        let titles = self.titles.clone();
        thread::Builder::new()
            .name("usage-report".into())
            .spawn(move || answer(&weak, &path, &flags, &titles, book, &asked))
            .expect("spawn the usage reporter");
    }

    /// Answers connection `conn`'s `query` through `reply`, and has what was
    /// used since the last pass read.
    pub(crate) fn ask(&self, conn: u64, query: UsageQuery, reply: Reply) {
        let ask = Ask { conn, query, reply };
        if let Err(e) = self.asks.send(ask) {
            (e.0.reply)(Err(FetchError::Internal {
                message: "what agents used can't be read; see chasmd.log".into(),
            }));
        }
        self.flags.look.store(true, Ordering::Release);
        let _ = self.reader.send(Msg::Look);
    }

    /// Notes how full `profile`'s limits are.
    pub(crate) fn limits(&self, profile: &str, harness: Harness, usage: &PlanUsage) {
        let _ = self.reader.send(Msg::Limit {
            profile: profile.to_owned(),
            harness,
            usage: usage.clone(),
        });
    }

    /// Reads what the harnesses' sessions `natives` and those that chasm's
    /// `sessions` ran used so far, before they are deleted.
    pub(crate) fn keep(shared: &Shared, natives: &[String], sessions: &[String]) {
        if let Err(e) = reader::keep(shared, natives, sessions) {
            eprintln!("chasmd: cannot keep all that a deleted session used: {e}");
        }
    }

    /// Erases what a deleted session was called.
    pub(crate) fn forget(shared: &Shared, harness: Harness, native_id: &str) {
        let done = store::open(&shared.paths.data_dir.join(store::FILE))
            .and_then(|db| store::forget(&db, harness, native_id).map_err(|e| e.to_string()));
        if let Err(e) = done {
            eprintln!("chasmd: cannot erase a deleted session's title: {e}");
        }
    }

    /// Keeps chats named as the sidebar names them.
    pub(crate) fn set_title(&self, id: SessionId, title: Option<String>) {
        let mut titles = self.titles.lock().unwrap();
        match title {
            Some(title) => titles.insert(id, title),
            None => titles.remove(&id),
        };
    }
}

impl Drop for Usage {
    fn drop(&mut self) {
        let _ = self.reader.send(Msg::Stop);
    }
}

fn answer(
    shared: &Weak<Shared>,
    path: &std::path::Path,
    flags: &Flags,
    titles: &Mutex<HashMap<SessionId, String>>,
    mut book: prices::Book,
    asked: &Receiver<Ask>,
) {
    let open_usage = |path: &std::path::Path| -> rusqlite::Result<Connection> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let db = Connection::open_with_flags(path, flags)?;
        db.busy_timeout(std::time::Duration::from_secs(1))?;
        Ok(db)
    };
    let mut usage_db: Option<Connection> = None;
    let mut chasm_db: Option<Connection> = None;
    while let Ok(first) = asked.recv() {
        book.refresh(prices::fetch);
        let mut latest: Vec<Ask> = Vec::new();
        for ask in std::iter::once(first).chain(asked.try_iter()) {
            if let Some(at) = latest.iter().position(|a| a.conn == ask.conn) {
                (latest.remove(at).reply)(Err(FetchError::Superseded {}));
            }
            latest.push(ask);
        }
        for Ask { query, reply, .. } in latest {
            let Some(chasm) = (shared.upgrade()).map(|s| s.paths.data_dir.join(crate::db::DB_FILE))
            else {
                return;
            };
            let report = (|| -> rusqlite::Result<_> {
                if usage_db.is_none() {
                    usage_db = Some(open_usage(path)?);
                }
                if chasm_db.is_none() {
                    chasm_db = Some(crate::db::open_reader(&chasm)?);
                }
                let dbs = report::Dbs {
                    usage: usage_db.as_ref().expect("opened"),
                    chasm: chasm_db.as_ref().expect("opened"),
                };
                let prices = book.prices();
                report::report(
                    &dbs,
                    &query,
                    crate::now_ms(),
                    &titles.lock().unwrap(),
                    &prices,
                )
            })();
            if report.is_err() {
                usage_db = None;
                chasm_db = None;
            }
            reply(match report {
                Ok(mut report) => {
                    report.reading = *flags.reading.lock().unwrap();
                    Ok(FetchBody::Usage {
                        report: Box::new(report),
                    })
                }
                Err(e) => Err(FetchError::Internal {
                    message: format!("cannot read what agents used: {e}"),
                }),
            });
        }
    }
}

#[cfg(test)]
mod tests;
