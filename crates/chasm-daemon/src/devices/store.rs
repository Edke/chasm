//! The records of the simulators chasmd made.
//!
//! What a record says comes before what it is about: a simulator's name is
//! stored before it is made, that it is booted before it boots, and that it
//! is to be deleted before it is. So whatever a crash leaves half done is
//! found again, and what no record names was never chasmd's.

use super::asks::Ask;
use chasm_protocol::{DevicePlatform, DeviceProblem, ProjectId, WorktreeRef};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Device {
    pub platform: DevicePlatform,
    pub id: String,
    pub worktree: WorktreeRef,
    pub base: String,
    pub model: String,
    pub system: String,
    pub sim: Made,
    pub used_ms: i64,
    pub problem: Option<DeviceProblem>,
    /// The [`super::slim::Profile`] it was last booted with; `None` if with
    /// all services.
    pub profile: Option<String>,
}

/// The simulator made for a device or a base.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Made {
    /// Its name, which no other try at making one shares. Without a `udid`
    /// it may or may not exist.
    pub name: Option<String>,
    pub udid: Option<String>,
    /// The boot of the machine in which it was last started, until it was
    /// seen shut down.
    pub booted_in: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Base {
    pub platform: DevicePlatform,
    pub id: String,
    pub model: String,
    pub model_id: String,
    pub system: String,
    pub system_id: String,
    pub apps: Vec<String>,
    pub sim: Made,
    pub prepared_ms: Option<i64>,
    pub asked_ms: Option<i64>,
    pub used_ms: i64,
    pub problem: Option<DeviceProblem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Lease {
    pub platform: DevicePlatform,
    pub device: String,
    pub asked_ms: i64,
    pub used_ms: i64,
    pub session: Option<String>,
    /// The [`super::slim::Profile`] it is to run with.
    pub profile: String,
}

/// What a device took of the memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Cost {
    pub platform: DevicePlatform,
    pub system: String,
    pub profile: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Trash {
    pub platform: DevicePlatform,
    pub id: i64,
    pub sim_name: Option<String>,
    pub udid: Option<String>,
    /// The device whose directory goes too.
    pub device: Option<String>,
    pub since_ms: i64,
}

/// Whose simulator a [`Made`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Of<'a> {
    Device(&'a str),
    Base(&'a str),
}

impl<'a> Of<'a> {
    /// The table, its key's column and the ID.
    fn at(self) -> (&'static str, &'static str, &'a str) {
        match self {
            Of::Device(id) => ("devices", "device_id", id),
            Of::Base(id) => ("device_bases", "base_id", id),
        }
    }

    /// The statement that sets `set` on the row whose ID is `?1`.
    fn update(self, set: &str) -> (String, &'a str) {
        let (table, key, id) = self.at();
        (format!("UPDATE {table} SET {set} WHERE {key} = ?1"), id)
    }
}

type Result<T> = rusqlite::Result<T>;

fn key(p: DevicePlatform) -> &'static str {
    match p {
        DevicePlatform::Ios => "ios",
        DevicePlatform::Android => "android",
    }
}

fn platform(r: &Row<'_>) -> Result<DevicePlatform> {
    match r.get::<_, String>("platform")?.as_str() {
        "ios" => Ok(DevicePlatform::Ios),
        "android" => Ok(DevicePlatform::Android),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn problem(r: &Row<'_>, at: &str) -> Result<Option<DeviceProblem>> {
    let text: Option<String> = r.get(at)?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

fn made(r: &Row<'_>) -> Result<Made> {
    Ok(Made {
        name: r.get("sim_name")?,
        udid: r.get("udid")?,
        booted_in: r.get("booted_in")?,
    })
}

fn rows<T>(db: &Connection, sql: &str, read: impl FnMut(&Row<'_>) -> Result<T>) -> Result<Vec<T>> {
    db.prepare_cached(sql)?.query_map([], read)?.collect()
}

pub(super) fn devices(db: &Connection) -> Result<Vec<Device>> {
    rows(db, "SELECT * FROM devices ORDER BY device_id", |r| {
        Ok(Device {
            platform: platform(r)?,
            id: r.get("device_id")?,
            worktree: WorktreeRef {
                project: ProjectId(r.get("project_id")?),
                path: r.get("worktree")?,
            },
            base: r.get("base_id")?,
            model: r.get("model")?,
            system: r.get("system")?,
            sim: made(r)?,
            used_ms: r.get("used_ms")?,
            problem: problem(r, "problem")?,
            profile: r.get("profile")?,
        })
    })
}

pub(super) fn device(db: &Connection, id: &str) -> Result<Option<Device>> {
    Ok(devices(db)?.into_iter().find(|d| d.id == id))
}

/// The worktree's device.
pub(super) fn of_worktree(db: &Connection, path: &str) -> Result<Option<Device>> {
    Ok(devices(db)?.into_iter().find(|d| d.worktree.path == path))
}

pub(super) fn bases(db: &Connection) -> Result<Vec<Base>> {
    rows(db, "SELECT * FROM device_bases ORDER BY base_id", |r| {
        let apps: String = r.get("apps")?;
        Ok(Base {
            platform: platform(r)?,
            id: r.get("base_id")?,
            model: r.get("model")?,
            model_id: r.get("model_id")?,
            system: r.get("system")?,
            system_id: r.get("system_id")?,
            apps: serde_json::from_str(&apps).unwrap_or_default(),
            sim: made(r)?,
            prepared_ms: r.get("prepared_ms")?,
            asked_ms: r.get("asked_ms")?,
            used_ms: r.get("used_ms")?,
            problem: problem(r, "problem")?,
        })
    })
}

pub(super) fn base(db: &Connection, id: &str) -> Result<Option<Base>> {
    Ok(bases(db)?.into_iter().find(|b| b.id == id))
}

pub(super) fn leases(db: &Connection) -> Result<Vec<Lease>> {
    // The row's number tells apart those asked for in the same millisecond.
    let sql = "SELECT l.*, d.platform FROM device_leases l JOIN devices d USING(device_id) ORDER BY l.asked_ms, l.rowid";
    rows(db, sql, |r| {
        Ok(Lease {
            platform: platform(r)?,
            device: r.get("device_id")?,
            asked_ms: r.get("asked_ms")?,
            used_ms: r.get("used_ms")?,
            session: r.get("session_id")?,
            profile: r.get("profile")?,
        })
    })
}

pub(super) fn trash(db: &Connection) -> Result<Vec<Trash>> {
    rows(db, "SELECT * FROM device_trash ORDER BY trash_id", |r| {
        Ok(Trash {
            platform: platform(r)?,
            id: r.get("trash_id")?,
            sim_name: r.get("sim_name")?,
            udid: r.get("udid")?,
            device: r.get("device_id")?,
            since_ms: r.get("since_ms")?,
        })
    })
}

pub(super) fn add_device(db: &Connection, device: &Device) -> Result<()> {
    db.execute(
        "INSERT INTO devices (device_id, project_id, worktree, base_id, model, system, used_ms, platform) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            device.id,
            device.worktree.project.0,
            device.worktree.path,
            device.base,
            device.model,
            device.system,
            device.used_ms,key(device.platform)
        ],
    )
    .map(drop)
}

/// Has a device without a simulator be cloned from `base`.
pub(super) fn rebase(db: &Connection, id: &str, base: &Base) -> Result<()> {
    db.execute(
        "UPDATE devices SET base_id = ?2, model = ?3, system = ?4, platform = ?5 \
         WHERE device_id = ?1 AND sim_name IS NULL",
        params![id, base.id, base.model, base.system, key(base.platform)],
    )
    .map(drop)
}

pub(super) fn add_base(db: &Connection, base: &Base) -> Result<()> {
    db.execute(
        "INSERT INTO device_bases \
         (base_id, model, model_id, system, system_id, apps, asked_ms, used_ms, platform) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            base.id,
            base.model,
            base.model_id,
            base.system,
            base.system_id,
            serde_json::to_string(&base.apps).expect("strings encode"),
            base.asked_ms,
            base.used_ms,
            key(base.platform)
        ],
    )
    .map(drop)
}

pub(super) fn ask_base(db: &Connection, id: &str, asked_ms: Option<i64>) -> Result<()> {
    db.execute(
        "UPDATE device_bases SET asked_ms = ?2 WHERE base_id = ?1",
        params![id, asked_ms],
    )
    .map(drop)
}

pub(super) fn prepared(db: &Connection, id: &str, at: Option<i64>) -> Result<()> {
    db.execute(
        "UPDATE device_bases SET prepared_ms = ?2 WHERE base_id = ?1",
        params![id, at],
    )
    .map(drop)
}

/// The simulator `source` is about to be copied as `name`, in this `boot`
/// of the machine.
pub(super) fn add_copy(
    db: &Connection,
    p: DevicePlatform,
    name: &str,
    source: &str,
    boot: &str,
) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO device_copies (sim_name, source, boot, platform) VALUES (?1, ?2, ?3, ?4)",
        params![name, source, boot,key(p)],
    )
    .map(drop)
}

pub(super) fn end_copy(db: &Connection, name: &str) -> Result<()> {
    db.execute("DELETE FROM device_copies WHERE sim_name = ?1", [name])
        .map(drop)
}

/// The names and sources of the copies that may go on in this `boot` of the
/// machine. Earlier ones are forgotten.
pub(super) fn copies(db: &Connection, boot: &str) -> Result<Vec<(DevicePlatform, String, String)>> {
    db.execute("DELETE FROM device_copies WHERE boot != ?1", [boot])?;
    rows(
        db,
        "SELECT sim_name, source, platform FROM device_copies",
        |r| Ok((platform(r)?, r.get(0)?, r.get(1)?)),
    )
}

/// A simulator is about to be made under `name`.
pub(super) fn making(db: &Connection, of: Of<'_>, name: &str) -> Result<()> {
    let (sql, id) = of.update("sim_name = ?2, udid = NULL, booted_in = NULL");
    db.execute(&sql, params![id, name]).map(drop)
}

/// The simulator `name` was made. Whether it is still wanted: whoever it
/// was for may have gone, or have been given up, meanwhile.
pub(super) fn was_made(db: &Connection, of: Of<'_>, name: &str, udid: &str) -> Result<bool> {
    let (sql, id) = of.update("udid = ?3");
    let n = db.execute(&format!("{sql} AND sim_name = ?2"), params![id, name, udid])?;
    db.execute(
        "UPDATE device_trash SET udid = ?2 WHERE sim_name = ?1",
        params![name, udid],
    )?;
    Ok(n == 1)
}

pub(super) fn booted(db: &Connection, of: Of<'_>, boot: Option<&str>) -> Result<()> {
    let (sql, id) = of.update("booted_in = ?2");
    db.execute(&sql, params![id, boot]).map(drop)
}

pub(super) fn used(db: &Connection, of: Of<'_>, now: i64) -> Result<()> {
    let (sql, id) = of.update("used_ms = ?2");
    db.execute(&sql, params![id, now])?;
    if let Of::Device(id) = of {
        db.execute(
            "UPDATE device_leases SET used_ms = ?2 WHERE device_id = ?1",
            params![id, now],
        )?;
    }
    Ok(())
}

pub(super) fn set_problem(
    db: &Connection,
    of: Of<'_>,
    problem: Option<&DeviceProblem>,
) -> Result<()> {
    let (sql, id) = of.update("problem = ?2");
    let problem = problem.map(|p| serde_json::to_string(p).expect("a problem encodes"));
    db.execute(&sql, params![id, problem]).map(drop)
}

/// Leases the device to run with `profile`. A lease it has goes to
/// `session`, the last to ask, but the user's stays theirs.
pub(super) fn lease(
    db: &Connection,
    id: &str,
    session: Option<&str>,
    profile: &str,
    now: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO device_leases (device_id, asked_ms, used_ms, session_id, profile) \
         VALUES (?1, ?2, ?2, ?3, ?4) ON CONFLICT (device_id) \
         DO UPDATE SET used_ms = excluded.used_ms, \
         session_id = iif(session_id IS NULL, NULL, excluded.session_id), \
         profile = excluded.profile",
        params![id, now, session, profile],
    )
    .map(drop)
}

pub(super) fn release(db: &Connection, id: &str) -> Result<bool> {
    let n = db.execute("DELETE FROM device_leases WHERE device_id = ?1", [id])?;
    Ok(n > 0)
}

/// Notes that a session waits for control, unless another already does:
/// that one's request is returned.
pub(super) fn ask(db: &Connection, ask: &Ask) -> Result<Option<Ask>> {
    let n = db.execute(
        "INSERT INTO device_asks (device_id, session_id, why, asked_ms) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (device_id) DO UPDATE SET why = excluded.why \
         WHERE session_id = excluded.session_id",
        params![ask.device, ask.session, ask.why, ask.asked_ms],
    )?;
    if n > 0 {
        return Ok(None);
    }
    Ok(asks(db)?.into_iter().find(|a| a.device == ask.device))
}

pub(super) fn asks(db: &Connection) -> Result<Vec<Ask>> {
    db.prepare("SELECT device_id, session_id, why, asked_ms FROM device_asks")?
        .query_map([], |r| {
            Ok(Ask {
                device: r.get(0)?,
                session: r.get(1)?,
                why: r.get(2)?,
                asked_ms: r.get(3)?,
            })
        })?
        .collect()
}

/// Whether `session` waits for control of a device, whose answer will prompt
/// it.
pub(crate) fn awaits_control(db: &Connection, session: &str) -> Result<bool> {
    db.prepare_cached("SELECT 1 FROM device_asks WHERE session_id = ?1")?
        .exists([session])
}

/// Forgets the device's request, only `session`'s if given. Whether there
/// was one.
pub(super) fn forget_ask(db: &Connection, device: &str, session: Option<&str>) -> Result<bool> {
    let n = db.execute(
        "DELETE FROM device_asks WHERE device_id = ?1 AND (?2 IS NULL OR session_id = ?2)",
        params![device, session],
    )?;
    Ok(n > 0)
}

/// `session` and its side chats.
pub(crate) fn with_side_chats(db: &Connection, session: &str) -> Result<Vec<String>> {
    let sql = "SELECT session_id FROM sessions WHERE side_chat_of = ?1";
    let mut all: Vec<String> = (db.prepare(sql)?)
        .query_map([session], |r| r.get(0))?
        .collect::<Result<_>>()?;
    all.push(session.to_owned());
    Ok(all)
}

/// Gives up the lease of `worktree`'s device if `session` or a side chat of
/// it took it. Whether one did.
pub(super) fn release_taken_by(db: &Connection, worktree: &str, session: &str) -> Result<bool> {
    let n = db.execute(
        "DELETE FROM device_leases \
         WHERE device_id IN (SELECT device_id FROM devices WHERE worktree = ?1) \
         AND (session_id = ?2 \
           OR session_id IN (SELECT session_id FROM sessions WHERE side_chat_of = ?2))",
        params![worktree, session],
    )?;
    Ok(n > 0)
}

/// The device's next boot is with `profile`.
pub(super) fn set_profile(db: &Connection, id: &str, profile: &str) -> Result<()> {
    db.execute(
        "UPDATE devices SET profile = ?2 WHERE device_id = ?1",
        params![id, profile],
    )
    .map(drop)
}

/// What devices took under version `host` of macOS.
pub(super) fn costs(db: &Connection, host: &str) -> Result<Vec<Cost>> {
    let sql = "SELECT * FROM device_costs WHERE host = ?1 ORDER BY system, profile";
    let read = |r: &Row<'_>| {
        Ok(Cost {
            platform: platform(r)?,
            system: r.get("system")?,
            profile: r.get("profile")?,
            bytes: r.get::<_, i64>("bytes")? as u64,
        })
    };
    db.prepare_cached(sql)?.query_map([host], read)?.collect()
}

pub(super) fn set_cost(db: &Connection, host: &str, cost: &Cost) -> Result<()> {
    db.execute(
        "INSERT OR REPLACE INTO device_costs (host, system, profile, bytes, platform) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            host,
            cost.system,
            cost.profile,
            cost.bytes as i64,
            key(cost.platform)
        ],
    )
    .map(drop)
}

fn discard(
    db: &Connection,
    p: DevicePlatform,
    sim: &Made,
    device: Option<&str>,
    now: i64,
) -> Result<()> {
    if sim.name.is_none() && device.is_none() {
        return Ok(());
    }
    db.execute(
        "INSERT INTO device_trash (sim_name, udid, device_id, since_ms, platform) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![sim.name, sim.udid, device, now,key(p)],
    )
    .map(drop)
}

fn sim_of(db: &Connection, of: Of<'_>) -> Result<Option<(DevicePlatform, Made)>> {
    let (table, key, id) = of.at();
    let sql = format!("SELECT platform, sim_name, udid, booted_in FROM {table} WHERE {key} = ?1");
    db.query_row(&sql, [id], |r| Ok((platform(r)?, made(r)?)))
        .optional()
}

/// Gives up the simulator of a device or base, to be deleted.
pub(super) fn drop_sim(db: &mut Connection, of: Of<'_>, now: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some((p, sim)) = sim_of(&tx, of)? {
        discard(&tx, p, &sim, None, now)?;
        let (sql, id) = of.update("sim_name = NULL, udid = NULL, booted_in = NULL");
        tx.execute(&sql, [id])?;
        if let Of::Base(id) = of {
            prepared(&tx, id, None)?;
        }
    }
    tx.commit()
}

/// Forgets a device or base and has all that is its deleted.
pub(super) fn remove(db: &mut Connection, of: Of<'_>, now: i64) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some((p, sim)) = sim_of(&tx, of)? {
        let device = match of {
            Of::Device(id) => Some(id),
            Of::Base(_) => None,
        };
        discard(&tx, p, &sim, device, now)?;
        if let Some(id) = device {
            release(&tx, id)?;
        }
        let (table, key, id) = of.at();
        tx.execute(&format!("DELETE FROM {table} WHERE {key} = ?1"), [id])?;
    }
    tx.commit()
}

pub(super) fn emptied(db: &Connection, trash: i64) -> Result<()> {
    db.execute("DELETE FROM device_trash WHERE trash_id = ?1", [trash])
        .map(drop)
}
