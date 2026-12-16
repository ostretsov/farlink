//! **Activity history** on the relay: when each computer is used, so the
//! administrator can pick a quiet maintenance window.
//!
//! Helpers add up mouse and keyboard use per 10-minute slot
//! (`crate::activity::SlotBook`; an administrator's own input never counts, a
//! person's or a temporary link's does) and send finished slots as
//! [`crate::proto::AgentMsg::ActivitySlots`]. The relay keeps them in SQLite,
//! `<data>/activity.sqlite`, for [`KEEP_DAYS`] (older rows are deleted every
//! hour and the file shrinks with them).
//!
//! The data is nice to have, nothing more, so the database never gets in the
//! relay's way: it lives on its own thread ([`History`]); the relay only
//! queues writes (dropped when the queue is full) and waits at most
//! [`QUERY_TIMEOUT`] for a read. A database that can't be opened or fails a
//! write is deleted and started again; if even that fails, the history is off
//! for [`RETRY_OPEN`] and then tried again.
//!
//! [`summarize`] turns the rows into what the app and the web admin show:
//! days from [`DAY_STARTS_AT`] to the same time the next day, in the
//! computer's own clock, one number per slot; the `profile` is the average
//! day, and `quietest` the start of the calmest [`QUIET_SLOTS`] stretch of it.

use crate::activity::{SLOT_SECS, Slot};
use crate::app_usage::AppTime;
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// File in the relay's data folder.
pub const FILE: &str = "activity.sqlite";
/// Slots older than this many days are deleted (about three months).
pub const KEEP_DAYS: u64 = 92;
/// A day of the history starts (and ends) at this hour of the computer's clock.
pub const DAY_STARTS_AT: u32 = 6;
/// Slots in one day.
pub const SLOTS_PER_DAY: usize = (86_400 / SLOT_SECS) as usize;
/// The quiet stretch looked for: 2 hours.
pub const QUIET_SLOTS: usize = 12;
/// How long the relay waits for a read.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a read may wait in all while the database is still being opened
/// (made, checked): on a busy Windows machine the first open of a new file took
/// longer than [`QUERY_TIMEOUT`], and the first look at a computer's history
/// answered "not readable".
pub const OPEN_WAIT: Duration = Duration::from_secs(30);
/// After the database could not be opened at all, the next try.
pub const RETRY_OPEN: Duration = Duration::from_secs(300);
/// Old rows are deleted this often.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// Writes and reads waiting for the database thread (more are dropped).
const QUEUE: usize = 2048;
/// At most this many slots are taken from one message.
const MAX_SLOTS_PER_MESSAGE: usize = 2 * crate::activity::MAX_UNSENT_SLOTS;
/// Version of the tables (`PRAGMA user_version`); another one = start again
/// (1 = slots only: the `apps` table is added to it).
const SCHEMA_VERSION: i64 = 2;
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS slots (
        machine TEXT NOT NULL,
        start INTEGER NOT NULL,
        utc_offset INTEGER NOT NULL,
        mouse REAL NOT NULL,
        keys INTEGER NOT NULL,
        PRIMARY KEY (machine, start)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS slots_by_start ON slots (start);
";
/// Time in the foreground per program and day (`crate::app_usage`).
const APPS_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS apps (
        machine TEXT NOT NULL,
        day INTEGER NOT NULL,
        exe TEXT NOT NULL,
        secs INTEGER NOT NULL,
        PRIMARY KEY (machine, day, exe)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS apps_by_day ON apps (day);
";

enum Cmd {
    Record {
        machine: String,
        slots: Vec<Slot>,
    },
    Read {
        machine: String,
        since: u64,
        reply: oneshot::Sender<Option<Vec<Slot>>>,
    },
    RecordApps {
        machine: String,
        times: Vec<AppTime>,
    },
    ReadApps {
        machine: String,
        since_day: i64,
        reply: oneshot::Sender<Option<Vec<AppTime>>>,
    },
    Forget(String),
    Prune(u64),
    /// Answered once everything queued before it is done (tests).
    Sync(oneshot::Sender<bool>),
}

/// The activity history: a handle to the database thread. Never blocks.
pub struct History {
    path: PathBuf,
    retry: Duration,
    tx: Mutex<SyncSender<Cmd>>,
    /// The database thread is opening the database right now.
    opening: Arc<AtomicBool>,
    /// Tests: how long each open takes extra.
    slow_open: Duration,
}

impl History {
    /// Starts the database thread for `path` (created when missing).
    pub fn open(path: PathBuf) -> History {
        History::open_with(path, RETRY_OPEN)
    }

    /// [`History::open`] with another wait before a failed database is tried again.
    pub fn open_with(path: PathBuf, retry: Duration) -> History {
        History::open_slow(path, retry, Duration::ZERO)
    }

    /// [`History::open_with`] where opening the database takes `slow_open`
    /// longer (tests: a slow disk).
    fn open_slow(path: PathBuf, retry: Duration, slow_open: Duration) -> History {
        let opening = Arc::new(AtomicBool::new(true));
        let tx = spawn(path.clone(), retry, opening.clone(), slow_open);
        History {
            path,
            retry,
            tx: Mutex::new(tx),
            opening,
            slow_open,
        }
    }

    /// Waits for a database answer: [`QUERY_TIMEOUT`], or up to [`OPEN_WAIT`]
    /// while the database is still being opened.
    async fn answer<T>(&self, mut rx: oneshot::Receiver<T>) -> Option<T> {
        let start = Instant::now();
        loop {
            match tokio::time::timeout(QUERY_TIMEOUT, &mut rx).await {
                Ok(got) => return got.ok(),
                Err(_) if self.opening.load(Ordering::SeqCst) && start.elapsed() < OPEN_WAIT => {}
                Err(_) => return None,
            }
        }
    }

    /// Queues a command; `false` when it was dropped (queue full, or the
    /// thread is gone and could not be started again).
    fn send(&self, cmd: Cmd) -> bool {
        let mut tx = self.tx.lock().unwrap();
        match tx.try_send(cmd) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                log::debug!("activity history busy: dropped");
                false
            }
            Err(TrySendError::Disconnected(cmd)) => {
                log::warn!("activity history: the database thread stopped; starting it again");
                *tx = spawn(
                    self.path.clone(),
                    self.retry,
                    self.opening.clone(),
                    self.slow_open,
                );
                tx.try_send(cmd).is_ok()
            }
        }
    }

    /// Keeps the slots a helper sent (checked and trimmed first).
    pub fn record(&self, machine: &str, slots: Vec<Slot>, now: u64) {
        let slots = clean(slots, now);
        if !slots.is_empty() {
            self.send(Cmd::Record {
                machine: machine.to_string(),
                slots,
            });
        }
    }

    /// The slots of one computer of the last [`KEEP_DAYS`], oldest first;
    /// `None` when the database can't answer (now).
    pub async fn read(&self, machine: &str, now: u64) -> Option<Vec<Slot>> {
        let (reply, rx) = oneshot::channel();
        let cmd = Cmd::Read {
            machine: machine.to_string(),
            since: cutoff(now),
            reply,
        };
        if !self.send(cmd) {
            return None;
        }
        self.answer(rx).await?
    }

    /// Adds the foreground time a helper sent (`crate::app_usage`; checked
    /// and trimmed first).
    pub fn record_apps(&self, machine: &str, times: Vec<AppTime>, now: u64) {
        let times = crate::app_usage::clean(times, now);
        if !times.is_empty() {
            self.send(Cmd::RecordApps {
                machine: machine.to_string(),
                times,
            });
        }
    }

    /// The foreground time of one computer of the last
    /// [`crate::app_usage::KEEP_DAYS`], by day; `None` when the database
    /// can't answer (now).
    pub async fn read_apps(&self, machine: &str, now: u64) -> Option<Vec<AppTime>> {
        let (reply, rx) = oneshot::channel();
        let cmd = Cmd::ReadApps {
            machine: machine.to_string(),
            since_day: crate::app_usage::first_kept_day(now),
            reply,
        };
        if !self.send(cmd) {
            return None;
        }
        self.answer(rx).await?
    }

    /// A removed computer's history goes.
    pub fn forget(&self, machine: &str) {
        self.send(Cmd::Forget(machine.to_string()));
    }

    /// Deletes slots too old to keep at `now` (the thread also does this
    /// every hour by itself).
    pub fn prune(&self, now: u64) {
        self.send(Cmd::Prune(now));
    }

    /// Waits until everything queued so far is done; `false` when the
    /// database is not working.
    pub async fn sync(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        if !self.send(Cmd::Sync(tx)) {
            return false;
        }
        self.answer(rx).await == Some(true)
    }
}

/// The first slot start still kept at `now`.
fn cutoff(now: u64) -> u64 {
    now.saturating_sub(KEEP_DAYS * 86_400)
}

/// Drops what can't be right: too old, from the future, not on a slot
/// boundary (moved to it), impossible time zones or numbers.
pub fn clean(mut slots: Vec<Slot>, now: u64) -> Vec<Slot> {
    slots.truncate(MAX_SLOTS_PER_MESSAGE);
    slots
        .into_iter()
        .filter_map(|mut s| {
            s.start -= s.start % SLOT_SECS;
            let ok = s.start >= cutoff(now)
                && s.start <= now + 86_400
                && s.offset.abs() <= 18 * 60
                && s.mouse.is_finite()
                && s.mouse >= 0.0;
            s.mouse = s.mouse.min(1e6);
            ok.then_some(s)
        })
        .collect()
}

fn spawn(
    path: PathBuf,
    retry: Duration,
    opening: Arc<AtomicBool>,
    slow_open: Duration,
) -> SyncSender<Cmd> {
    let (tx, rx) = std::sync::mpsc::sync_channel(QUEUE);
    let started = std::thread::Builder::new()
        .name("activity-db".into())
        .spawn(move || {
            let mut db = Db::new(path, retry);
            db.opening = opening;
            db.slow_open = slow_open;
            run(db, rx)
        });
    if let Err(e) = started {
        log::warn!("activity history off: {e}");
    }
    tx
}

fn run(mut db: Db, rx: Receiver<Cmd>) {
    let mut next_prune = Instant::now();
    loop {
        if Instant::now() >= next_prune {
            db.prune(crate::util::now_secs());
            next_prune = Instant::now() + PRUNE_EVERY;
        }
        let cmd = match rx.recv_timeout(next_prune.saturating_duration_since(Instant::now())) {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        match cmd {
            Cmd::Record { machine, slots } => db.record(&machine, &slots),
            Cmd::Read {
                machine,
                since,
                reply,
            } => {
                let _ = reply.send(db.read(&machine, since));
            }
            Cmd::RecordApps { machine, times } => db.record_apps(&machine, &times),
            Cmd::ReadApps {
                machine,
                since_day,
                reply,
            } => {
                let _ = reply.send(db.read_apps(&machine, since_day));
            }
            Cmd::Forget(machine) => db.forget(&machine),
            Cmd::Prune(now) => db.prune(now),
            Cmd::Sync(reply) => {
                let ok = db.conn().is_some();
                let _ = reply.send(ok);
            }
        }
    }
}

/// The database, on its thread.
struct Db {
    path: PathBuf,
    conn: Option<Connection>,
    retry: Duration,
    retry_at: Option<Instant>,
    /// Shared with [`History`]: on while the database is being opened.
    opening: Arc<AtomicBool>,
    slow_open: Duration,
}

impl Db {
    fn new(path: PathBuf, retry: Duration) -> Db {
        Db {
            path,
            conn: None,
            retry,
            retry_at: None,
            opening: Arc::new(AtomicBool::new(false)),
            slow_open: Duration::ZERO,
        }
    }

    /// The open database; opened (or made anew) when needed, unless that
    /// failed less than `retry` ago.
    fn conn(&mut self) -> Option<&mut Connection> {
        if self.conn.is_none() {
            if self.retry_at.is_some_and(|t| Instant::now() < t) {
                self.opening.store(false, Ordering::SeqCst);
                return None;
            }
            self.opening.store(true, Ordering::SeqCst);
            std::thread::sleep(self.slow_open);
            let opened = open(&self.path);
            self.opening.store(false, Ordering::SeqCst);
            match opened {
                Ok(c) => {
                    self.conn = Some(c);
                    self.retry_at = None;
                }
                Err(e) => {
                    log::warn!(
                        "activity history off for now: {} ({e:#})",
                        self.path.display()
                    );
                    self.retry_at = Some(Instant::now() + self.retry);
                }
            }
        }
        self.conn.as_mut()
    }

    /// Runs `f`; when it fails the database is deleted and made anew on next use.
    fn with<T>(
        &mut self,
        what: &str,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Option<T> {
        let c = self.conn()?;
        match f(c) {
            Ok(v) => Some(v),
            Err(e) => {
                log::warn!("activity history: {what} failed ({e}); starting a new database");
                self.conn = None;
                erase(&self.path);
                None
            }
        }
    }

    fn record(&mut self, machine: &str, slots: &[Slot]) {
        self.with("saving", |c| {
            let t = c.transaction()?;
            {
                // A slot sent twice (or again after a helper restart) keeps
                // the bigger numbers: never counted twice.
                let mut put = t.prepare_cached(
                    "INSERT INTO slots (machine, start, utc_offset, mouse, keys)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (machine, start) DO UPDATE SET
                       utc_offset = excluded.utc_offset,
                       mouse = max(mouse, excluded.mouse),
                       keys = max(keys, excluded.keys)",
                )?;
                for s in slots {
                    put.execute(rusqlite::params![
                        machine,
                        s.start as i64,
                        s.offset,
                        s.mouse as f64,
                        s.keys as i64
                    ])?;
                }
            }
            t.commit()
        });
    }

    fn read(&mut self, machine: &str, since: u64) -> Option<Vec<Slot>> {
        self.with("reading", |c| {
            let mut q = c.prepare_cached(
                "SELECT start, utc_offset, mouse, keys FROM slots
                 WHERE machine = ?1 AND start >= ?2 ORDER BY start",
            )?;
            let rows = q.query_map(rusqlite::params![machine, since as i64], |r| {
                Ok(Slot {
                    start: r.get::<_, i64>(0)?.max(0) as u64,
                    offset: r.get(1)?,
                    mouse: r.get::<_, f64>(2)? as f32,
                    keys: r.get::<_, i64>(3)?.clamp(0, u32::MAX as i64) as u32,
                })
            })?;
            rows.collect()
        })
    }

    fn record_apps(&mut self, machine: &str, times: &[AppTime]) {
        self.with("saving program times", |c| {
            let t = c.transaction()?;
            {
                // Helpers send what was added since they last sent.
                let mut put = t.prepare_cached(
                    "INSERT INTO apps (machine, day, exe, secs) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (machine, day, exe) DO UPDATE SET
                       secs = min(secs + excluded.secs, 86400)",
                )?;
                for a in times {
                    put.execute(rusqlite::params![machine, a.day, a.exe, a.secs as i64])?;
                }
            }
            t.commit()
        });
    }

    fn read_apps(&mut self, machine: &str, since_day: i64) -> Option<Vec<AppTime>> {
        self.with("reading program times", |c| {
            let mut q = c.prepare_cached(
                "SELECT day, exe, secs FROM apps
                 WHERE machine = ?1 AND day >= ?2 ORDER BY day, exe",
            )?;
            let rows = q.query_map(rusqlite::params![machine, since_day], |r| {
                Ok(AppTime {
                    day: r.get(0)?,
                    exe: r.get(1)?,
                    secs: r.get::<_, i64>(2)?.clamp(0, u32::MAX as i64) as u32,
                })
            })?;
            rows.collect()
        })
    }

    fn forget(&mut self, machine: &str) {
        self.with("forgetting a computer", |c| {
            c.execute("DELETE FROM slots WHERE machine = ?1", [machine])?;
            c.execute("DELETE FROM apps WHERE machine = ?1", [machine])
                .map(|_| ())
        });
    }

    fn prune(&mut self, now: u64) {
        self.with("deleting old slots", |c| {
            let n = c.execute("DELETE FROM slots WHERE start < ?1", [cutoff(now) as i64])?
                + c.execute(
                    "DELETE FROM apps WHERE day < ?1",
                    [crate::app_usage::first_kept_day(now)],
                )?;
            if n > 0 {
                log::debug!("activity history: {n} old slots deleted");
                // Give the freed pages back (auto_vacuum = INCREMENTAL): each
                // step of this pragma frees one page, so step to the end.
                let mut q = c.prepare("PRAGMA incremental_vacuum")?;
                let mut rows = q.query([])?;
                while rows.next()?.is_some() {}
            }
            Ok(())
        });
    }
}

/// Opens the database; one that is damaged or from another version is
/// deleted and made anew.
fn open(path: &Path) -> Result<Connection> {
    match open_existing(path) {
        Ok(c) => Ok(c),
        Err(e) => {
            if path.exists() {
                log::warn!(
                    "activity history {} unusable ({e:#}): starting a new one",
                    path.display()
                );
            }
            erase(path);
            open_existing(path)
        }
    }
}

fn open_existing(path: &Path) -> Result<Connection> {
    let c = Connection::open(path).context("opening")?;
    c.busy_timeout(Duration::from_secs(2))?;
    // Only takes effect on a new, empty file: freed pages can then be given back.
    c.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
    c.pragma_update(None, "synchronous", "NORMAL")?;
    let check: String = c
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .context("checking")?;
    if check != "ok" {
        bail!("damaged: {check}");
    }
    let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    match version {
        0 => {
            c.execute_batch(SCHEMA).context("making the tables")?;
            c.execute_batch(APPS_SCHEMA).context("making the tables")?;
            c.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        // Made before program times were kept: the slots stay.
        1 => {
            c.execute_batch(APPS_SCHEMA)
                .context("adding the program table")?;
            c.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        SCHEMA_VERSION => {}
        v => bail!("made by another version ({v})"),
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(c)
}

/// Deletes the database and SQLite's files beside it.
fn erase(path: &Path) {
    let _ = std::fs::remove_file(path);
    for end in ["-journal", "-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(end);
        let _ = std::fs::remove_file(PathBuf::from(p));
    }
}

// ------------------------------------------------------------ what is shown

/// One computer's history as shown in the app and the web admin
/// (`GET /api/machines/{id}/activity`, administrators only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HistoryView {
    /// A day starts at this hour of the computer's clock ([`DAY_STARTS_AT`]).
    pub day_starts_at: u32,
    /// Minutes per slot.
    pub slot_minutes: u32,
    /// The computer's clock, minutes ahead of UTC (newest slot).
    pub offset: i32,
    /// The average day: score per slot over all days below
    /// ([`SLOTS_PER_DAY`] numbers; empty when nothing was recorded yet).
    pub profile: Vec<f32>,
    /// Every day from the first recorded one to today, newest first.
    pub days: Vec<DayRow>,
    /// The calmest [`QUIET_SLOTS`] stretch of the average day: its first slot.
    pub quietest: Option<usize>,
}

/// One day, [`DAY_STARTS_AT`] to the same hour the next day.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DayRow {
    /// The date the day starts on, "2026-12-02".
    pub date: String,
    /// "Mon".."Sun".
    pub weekday: String,
    /// Score per slot ([`SLOTS_PER_DAY`] numbers); empty = no use at all.
    #[serde(default)]
    pub slots: Vec<u32>,
}

impl HistoryView {
    /// The busiest slot of the average day.
    pub fn profile_max(&self) -> f32 {
        self.profile.iter().copied().fold(0.0, f32::max)
    }

    /// The busiest slot of any day.
    pub fn days_max(&self) -> u32 {
        self.days
            .iter()
            .flat_map(|d| d.slots.iter().copied())
            .max()
            .unwrap_or(0)
    }

    /// "06:00" for the first slot, "05:50" for the last.
    pub fn slot_time(i: usize) -> String {
        let m = (DAY_STARTS_AT as usize * 60 + i * SLOT_SECS as usize / 60) % 1440;
        format!("{:02}:{:02}", m / 60, m % 60)
    }

    /// "UTC+2", "UTC-3:30".
    pub fn zone(&self) -> String {
        let (sign, o) = if self.offset < 0 {
            ('-', -self.offset)
        } else {
            ('+', self.offset)
        };
        match (o / 60, o % 60) {
            (0, 0) => "UTC".into(),
            (h, 0) => format!("UTC{sign}{h}"),
            (h, m) => format!("UTC{sign}{h}:{m:02}"),
        }
    }

    /// "02:10–04:10", the quietest stretch.
    pub fn quietest_text(&self) -> Option<String> {
        let q = self.quietest?;
        Some(format!(
            "{}–{}",
            Self::slot_time(q),
            Self::slot_time((q + QUIET_SLOTS) % SLOTS_PER_DAY)
        ))
    }
}

/// How red a slot is drawn: 0 (no use) to 1 (the busiest), on a square-root
/// scale so light use still shows while busy and very busy times differ
/// (`web/admin.js` `histLevel` does the same).
pub fn level(score: f32, max: f32) -> f32 {
    if score <= 0.0 || max <= 0.0 {
        return 0.0;
    }
    (score / max).sqrt().clamp(0.0, 1.0)
}

/// Which day (days since 1970 of the day's start) and slot a slot start is
/// in, on the computer's clock with days starting at [`DAY_STARTS_AT`].
pub fn day_and_slot(start: u64, offset: i32) -> (i64, usize) {
    let local = start as i64 + offset as i64 * 60 - DAY_STARTS_AT as i64 * 3600;
    (
        local.div_euclid(86_400),
        (local.rem_euclid(86_400) / SLOT_SECS as i64) as usize,
    )
}

/// The rows of one computer (oldest first) as days and the average day.
pub fn summarize(slots: &[Slot], now: u64) -> HistoryView {
    let mut v = HistoryView {
        day_starts_at: DAY_STARTS_AT,
        slot_minutes: (SLOT_SECS / 60) as u32,
        ..Default::default()
    };
    let Some(last) = slots.iter().max_by_key(|s| s.start) else {
        return v;
    };
    v.offset = last.offset;
    let today = day_and_slot(now, last.offset).0;
    let placed: Vec<(i64, usize, f32)> = slots
        .iter()
        .map(|s| {
            let (d, i) = day_and_slot(s.start, s.offset);
            (d, i, s.score())
        })
        .filter(|(d, _, _)| *d <= today && *d > today - KEEP_DAYS as i64 - 1)
        .collect();
    let Some(first) = placed.iter().map(|p| p.0).min() else {
        return v;
    };
    let count = (today - first + 1) as usize;
    let mut days = vec![vec![0u32; SLOTS_PER_DAY]; count];
    for (d, i, score) in placed {
        let cell = &mut days[(d - first) as usize][i];
        // Two slots can share one (a clock change): added up.
        *cell = cell.saturating_add(score.round() as u32);
    }
    let mut profile = vec![0f32; SLOTS_PER_DAY];
    for day in &days {
        for (p, s) in profile.iter_mut().zip(day) {
            *p += *s as f32;
        }
    }
    v.profile = profile
        .into_iter()
        .map(|p| (p / count as f32 * 100.0).round() / 100.0)
        .collect();
    v.quietest = quietest(&v.profile);
    v.days = days
        .into_iter()
        .enumerate()
        .rev()
        .map(|(n, slots)| {
            let day = first + n as i64;
            let (y, m, d) = civil_from_days(day);
            DayRow {
                date: format!("{y:04}-{m:02}-{d:02}"),
                weekday: WEEKDAYS[(day + 4).rem_euclid(7) as usize].into(),
                slots: if slots.iter().all(|&s| s == 0) {
                    Vec::new()
                } else {
                    slots
                },
            }
        })
        .collect();
    v
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// The start of the [`QUIET_SLOTS`] stretch (around the clock) with the least
/// use; when several are equally quiet (a long calm night), the one in the
/// middle of them. `None` when there was no use at all.
pub fn quietest(profile: &[f32]) -> Option<usize> {
    let n = profile.len();
    if n == 0 || profile.iter().all(|&p| p <= 0.0) {
        return None;
    }
    let sums: Vec<f32> = (0..n)
        .map(|i| (0..QUIET_SLOTS).map(|k| profile[(i + k) % n]).sum())
        .collect();
    let best = sums.iter().copied().fold(f32::INFINITY, f32::min);
    let tied: Vec<bool> = sums.iter().map(|&x| x <= best + 1e-3).collect();
    // Runs of tied starts, around the clock, from a start that isn't one.
    let Some(from) = tied.iter().position(|t| !t) else {
        return Some(0);
    };
    let (mut longest, mut run) = ((0, 0), None::<(usize, usize)>);
    for k in 1..=n {
        let i = (from + k) % n;
        if tied[i] {
            let r = run.get_or_insert((i, 0));
            r.1 += 1;
            if r.1 > longest.1 {
                longest = *r;
            }
        } else {
            run = None;
        }
    }
    Some((longest.0 + (longest.1 - 1) / 2) % n)
}

/// (year, month, day) of days since 1970-01-01 (Howard Hinnant's algorithm).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// A made-up office computer for the demo app and screenshots: busy on
/// weekdays 9–12:30 and 13:30–18, now and then in the evening, quiet at night.
pub fn sample_slots(now: u64, days: u64, offset: i32) -> Vec<Slot> {
    let mut seed: u64 = 0x2545_F491_4F6C_DD1D;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % 1000) as f32 / 1000.0
    };
    let mut out = Vec::new();
    let end = now - now % SLOT_SECS;
    let mut t = end.saturating_sub(days * 86_400);
    while t < end {
        let local = t as i64 + offset as i64 * 60;
        let weekday = (local.div_euclid(86_400) + 4).rem_euclid(7);
        let h = local.rem_euclid(86_400) as f32 / 3600.0;
        let work = (1..=5).contains(&weekday);
        let busy = if work && ((9.0..12.5).contains(&h) || (13.5..18.0).contains(&h)) {
            0.85
        } else if work && (18.0..20.0).contains(&h) {
            0.25
        } else if (20.0..23.0).contains(&h) {
            0.08
        } else {
            0.0
        };
        if rnd() < busy {
            out.push(Slot {
                start: t,
                offset,
                mouse: (rnd() * 40.0 * 10.0).round() / 10.0,
                keys: (rnd() * 600.0) as u32,
            });
        }
        t += SLOT_SECS;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    /// 2026-12-01 00:00 UTC, a Tuesday (for the pure functions).
    const DEC1: u64 = 1_796_083_200;

    /// Midnight UTC three days ago: the database thread deletes what is
    /// older than [`KEEP_DAYS`] by the real clock when it starts.
    fn recent() -> u64 {
        let now = crate::util::now_secs();
        now - now % DAY - 3 * DAY
    }

    fn slot(start: u64, offset: i32, keys: u32) -> Slot {
        Slot {
            start,
            offset,
            mouse: 0.0,
            keys,
        }
    }

    fn temp() -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("farlink-acthist-{}", crate::util::random_token(8)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn dates_and_weekdays() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days((DEC1 / DAY) as i64), (2026, 12, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        let v = summarize(&[slot(DEC1 + 7 * 3600, 0, 5)], DEC1 + 8 * 3600);
        assert_eq!(v.days[0].date, "2026-12-01");
        assert_eq!(v.days[0].weekday, "Tue");
    }

    #[test]
    fn a_day_runs_from_six_to_six_on_the_computers_clock() {
        // 05:50 UTC belongs to the day before; with UTC+1 it is 06:50 = slot 5.
        assert_eq!(
            day_and_slot(DEC1 + 5 * 3600 + 3000, 0),
            ((DEC1 / DAY) as i64 - 1, 143)
        );
        assert_eq!(
            day_and_slot(DEC1 + 5 * 3600 + 3000, 60),
            ((DEC1 / DAY) as i64, 5)
        );
        assert_eq!(day_and_slot(DEC1 + 6 * 3600, 0), ((DEC1 / DAY) as i64, 0));
        // West of UTC: 03:00 UTC with UTC-5 is 22:00 the day before.
        assert_eq!(
            day_and_slot(DEC1 + 3 * 3600, -300),
            ((DEC1 / DAY) as i64 - 1, 96)
        );
        assert_eq!(HistoryView::slot_time(0), "06:00");
        assert_eq!(HistoryView::slot_time(96), "22:00");
        assert_eq!(HistoryView::slot_time(143), "05:50");
    }

    #[test]
    fn the_profile_is_the_average_day_and_empty_days_count() {
        let now = DEC1 + 2 * DAY + 12 * 3600; // Dec 3, noon
        let slots = vec![
            slot(DEC1 + 9 * 3600, 0, 30), // Dec 1, 09:00 → slot 18
            slot(DEC1 + 2 * DAY + 9 * 3600, 0, 60), // Dec 3, 09:00
                                          // Dec 2 had nothing.
        ];
        let v = summarize(&slots, now);
        assert_eq!(v.days.len(), 3);
        assert_eq!(v.days[0].date, "2026-12-03", "newest first");
        assert!(v.days[1].slots.is_empty(), "a day without use");
        assert_eq!(v.days[2].slots[18], 30);
        assert_eq!(v.profile.len(), SLOTS_PER_DAY);
        assert_eq!(v.profile[18], 30.0, "(30 + 0 + 60) / 3 days");
        assert_eq!(v.profile_max(), 30.0);
        assert_eq!(v.days_max(), 60);
        assert_eq!(v.zone(), "UTC");
    }

    #[test]
    fn mouse_counts_like_in_the_live_activity() {
        let s = Slot {
            start: DEC1,
            offset: 0,
            mouse: 2.0,
            keys: 1,
        };
        let v = summarize(&[s], DEC1 + 60);
        assert_eq!(v.days[0].slots[108], 11, "1 key + 5 per screen height");
    }

    #[test]
    fn nothing_recorded_shows_nothing() {
        let v = summarize(&[], DEC1);
        assert!(v.days.is_empty() && v.profile.is_empty() && v.quietest.is_none());
        assert_eq!(v.slot_minutes, 10);
        assert_eq!(v.day_starts_at, 6);
    }

    #[test]
    fn the_quietest_stretch_sits_in_the_middle_of_the_night() {
        // Busy 06:00–02:00 every slot, quiet 02:00–06:00 (slots 120..144).
        let mut p = vec![5.0; SLOTS_PER_DAY];
        for x in &mut p[120..] {
            *x = 0.0;
        }
        assert_eq!(
            quietest(&p),
            Some(126),
            "03:00–05:00, an hour from each busy edge"
        );
        // A calm stretch across the end of the day (05:00–08:00) is found too.
        let mut p = vec![5.0; SLOTS_PER_DAY];
        for i in (138..144).chain(0..12) {
            p[i] = 0.0;
        }
        let q = quietest(&p).unwrap();
        assert_eq!(HistoryView::slot_time(q), "05:30");
        let v = HistoryView {
            quietest: Some(q),
            ..Default::default()
        };
        assert_eq!(v.quietest_text().unwrap(), "05:30–07:30");
        assert_eq!(quietest(&[0.0; SLOTS_PER_DAY]), None, "no use at all");
    }

    #[test]
    fn levels_rise_with_the_square_root_up_to_the_busiest() {
        assert_eq!(level(0.0, 100.0), 0.0);
        assert_eq!(level(100.0, 100.0), 1.0);
        assert_eq!(level(500.0, 100.0), 1.0);
        assert_eq!(level(25.0, 100.0), 0.5);
        assert!(level(1.0, 100.0) >= 0.1, "light use still shows");
        assert_eq!(level(5.0, 0.0), 0.0);
    }

    #[test]
    fn the_time_zone_is_written_like_people_say_it() {
        let z = |offset| {
            HistoryView {
                offset,
                ..Default::default()
            }
            .zone()
        };
        assert_eq!(z(0), "UTC");
        assert_eq!(z(120), "UTC+2");
        assert_eq!(z(-210), "UTC-3:30");
        assert_eq!(z(345), "UTC+5:45");
    }

    #[test]
    fn days_older_than_three_months_are_not_shown() {
        let now = DEC1;
        let slots = vec![slot(now - 200 * DAY, 0, 9), slot(now - 2 * DAY, 0, 9)];
        let v = summarize(&slots, now);
        assert_eq!(v.days.len(), 3);
    }

    #[test]
    fn wrong_slots_are_dropped_or_fixed() {
        let now = DEC1;
        let ok = slot(now - 600, 60, 1);
        let mut odd = slot(now - 1000, 60, 1);
        odd.start = now - 1000; // not on a boundary
        let mut nan = ok;
        nan.mouse = f32::NAN;
        let cleaned = clean(
            vec![
                ok,
                odd,
                nan,
                slot(now - (KEEP_DAYS + 1) * DAY, 0, 1),
                slot(now + 3 * DAY, 0, 1),
                slot(now - 600, 24 * 60, 1),
            ],
            now,
        );
        assert_eq!(cleaned.len(), 2);
        assert_eq!(cleaned[1].start, now - 1200);
    }

    #[test]
    fn the_sample_office_is_busy_in_working_hours() {
        let v = summarize(&sample_slots(DEC1, 60, 60), DEC1);
        assert!(v.days.len() >= 60);
        let q = v.quietest.unwrap();
        let t = HistoryView::slot_time(q);
        assert!(
            t.as_str() >= "00:00" && t.as_str() < "06:00",
            "quiet at night, got {t}"
        );
        let ten = (10 - DAY_STARTS_AT) as usize * 6;
        assert!(v.profile[ten] > 0.0);
    }

    // ---------------------------------------------------- the database

    /// [`History::sync`] for up to 60 s: on a slow disk the queue takes
    /// longer than one [`QUERY_TIMEOUT`] to empty.
    /// Everything queued is done and the database works; waits for slow
    /// disks (and Windows, where a removed file may linger a moment): a
    /// failed open keeps the database off for its retry time, so tries
    /// right after each other would all land inside it.
    /// Waits until the database thread has done everything queued so far and
    /// works. A slow disk only makes it wait longer: what's tested is the
    /// outcome, not the disk's speed.
    ///
    /// CI (Windows, v0.1.88): `old_slots_are_deleted_and_the_file_shrinks`,
    /// `a_database_that_fails_while_running_starts_again` and
    /// `a_database_that_cannot_be_made_never_holds_the_relay_up` failed together:
    /// with three of these tests writing at once, GitHub's Windows disk took
    /// longer than the 15 s this used to allow (3 s per look), and a working
    /// database looked broken.
    async fn settled(h: &History) -> bool {
        let until = Instant::now() + Duration::from_secs(180);
        loop {
            let (tx, rx) = oneshot::channel();
            if h.send(Cmd::Sync(tx)) {
                let left = until.saturating_duration_since(Instant::now());
                if matches!(tokio::time::timeout(left, rx).await, Ok(Ok(true))) {
                    return true;
                }
            }
            if Instant::now() >= until {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn slots_are_kept_read_and_never_counted_twice() {
        let t0 = recent();
        let dir = temp();
        let h = History::open(dir.join(FILE));
        let now = t0 + DAY;
        h.record("pc1", vec![slot(t0, 60, 5), slot(t0 + 600, 60, 7)], now);
        h.record("pc2", vec![slot(t0, 0, 100)], now);
        // Sent again after a lost connection, and the same slot after a
        // helper restart with fewer keys: the bigger number stays.
        h.record("pc1", vec![slot(t0, 60, 5), slot(t0 + 600, 60, 3)], now);
        assert!(settled(&h).await);
        let got = h.read("pc1", now).await.unwrap();
        assert_eq!(got, vec![slot(t0, 60, 5), slot(t0 + 600, 60, 7)]);
        h.forget("pc1");
        assert_eq!(h.read("pc1", now).await.unwrap(), vec![]);
        assert_eq!(h.read("pc2", now).await.unwrap().len(), 1);
        drop(h);
        // Survives a relay restart.
        let h = History::open(dir.join(FILE));
        assert!(settled(&h).await);
        assert_eq!(h.read("pc2", now).await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn old_slots_are_deleted_and_the_file_shrinks() {
        let t0 = recent();
        let dir = temp();
        let path = dir.join(FILE);
        let h = History::open(path.clone());
        // Two months of busy slots for 5 computers.
        for pc in 0..5 {
            let slots: Vec<Slot> = (0..60 * SLOTS_PER_DAY as u64)
                .map(|i| slot(t0 + i * SLOT_SECS, 0, 1 + (i % 50) as u32))
                .collect();
            for part in slots.chunks(2000) {
                h.record(&format!("pc{pc}"), part.to_vec(), t0 + 61 * DAY);
            }
        }
        // Writing takes a while on slow disks (GitHub's Windows machines).
        assert!(settled(&h).await);
        let full = std::fs::metadata(&path).unwrap().len();
        assert!(full > 600_000, "{full}");
        // Three months later the first month is gone…
        let later = t0 + (KEEP_DAYS + 30) * DAY;
        h.prune(later);
        assert!(settled(&h).await);
        let left = h.read("pc0", later).await.unwrap();
        assert!(left.iter().all(|s| s.start >= later - KEEP_DAYS * DAY));
        assert_eq!(left.len(), 30 * SLOTS_PER_DAY);
        // …and so is the room it took.
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < full * 7 / 10, "{after} of {full}");
        let mode: i64 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, 2, "INCREMENTAL");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn app(day: i64, exe: &str, secs: u32) -> AppTime {
        AppTime {
            day,
            exe: exe.into(),
            secs,
        }
    }

    #[tokio::test]
    async fn program_times_add_up_and_go_with_their_computer() {
        let now = crate::util::now_secs();
        let today = (now / DAY) as i64;
        let dir = temp();
        let h = History::open(dir.join(FILE));
        h.record_apps(
            "pc1",
            vec![app(today, "outlook.exe", 60), app(today, "chrome.exe", 5)],
            now,
        );
        h.record_apps("pc1", vec![app(today, "outlook.exe", 40)], now);
        h.record_apps("pc1", vec![app(today - 1, "outlook.exe", 10)], now);
        h.record_apps("pc2", vec![app(today, "excel.exe", 7)], now);
        // Days past the 60 kept never get in.
        h.record_apps("pc1", vec![app(today - 200, "old.exe", 7)], now);
        assert!(settled(&h).await);
        assert_eq!(
            h.read_apps("pc1", now).await.unwrap(),
            vec![
                app(today - 1, "outlook.exe", 10),
                app(today, "chrome.exe", 5),
                app(today, "outlook.exe", 100)
            ]
        );
        // Two months later yesterday's are gone, today's still there.
        h.record("pc1", vec![slot(now - now % SLOT_SECS, 0, 3)], now);
        h.prune(now + crate::app_usage::KEEP_DAYS as u64 * DAY);
        assert!(settled(&h).await);
        let later = h
            .read_apps("pc1", now + crate::app_usage::KEEP_DAYS as u64 * DAY)
            .await
            .unwrap();
        assert_eq!(later.len(), 2, "{later:?}");
        assert!(later.iter().all(|a| a.day == today));
        h.forget("pc1");
        assert!(settled(&h).await);
        assert_eq!(h.read_apps("pc1", now).await.unwrap(), vec![]);
        assert_eq!(h.read("pc1", now).await.unwrap(), vec![]);
        assert_eq!(h.read_apps("pc2", now).await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_database_from_before_program_times_keeps_its_slots() {
        let t0 = recent();
        let dir = temp();
        let path = dir.join(FILE);
        {
            // What version 1 made.
            let c = Connection::open(&path).unwrap();
            c.execute_batch(SCHEMA).unwrap();
            c.pragma_update(None, "user_version", 1).unwrap();
            c.execute(
                "INSERT INTO slots (machine, start, utc_offset, mouse, keys) VALUES ('pc1', ?1, 0, 0, 9)",
                [t0 as i64],
            )
            .unwrap();
        }
        let h = History::open(path.clone());
        let now = t0 + DAY;
        h.record_apps("pc1", vec![app((t0 / DAY) as i64, "outlook.exe", 30)], now);
        assert!(settled(&h).await);
        assert_eq!(h.read("pc1", now).await.unwrap(), vec![slot(t0, 0, 9)]);
        assert_eq!(h.read_apps("pc1", now).await.unwrap().len(), 1);
        let version: i64 = Connection::open(&path)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_damaged_database_is_replaced() {
        let t0 = recent();
        let dir = temp();
        let path = dir.join(FILE);
        std::fs::write(&path, vec![0x5au8; 64 * 1024]).unwrap();
        let h = History::open(path.clone());
        h.record("pc1", vec![slot(t0, 0, 4)], t0 + 600);
        assert!(settled(&h).await);
        assert_eq!(h.read("pc1", t0 + 600).await.unwrap().len(), 1);
        let head = std::fs::read(&path).unwrap();
        assert!(head.starts_with(b"SQLite format 3\0"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_database_from_another_version_is_replaced() {
        let t0 = recent();
        let dir = temp();
        let path = dir.join(FILE);
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("CREATE TABLE slots (x TEXT); PRAGMA user_version = 99;")
                .unwrap();
        }
        let h = History::open(path.clone());
        h.record("pc1", vec![slot(t0, 0, 4)], t0 + 600);
        assert!(settled(&h).await);
        assert_eq!(h.read("pc1", t0 + 600).await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_database_that_fails_while_running_starts_again() {
        let t0 = recent();
        let dir = temp();
        let path = dir.join(FILE);
        let h = History::open(path.clone());
        h.record("pc1", vec![slot(t0, 0, 4)], t0 + 600);
        assert!(settled(&h).await);
        // Someone breaks the table under the relay's feet.
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch("DROP TABLE slots;").unwrap();
        }
        assert_eq!(h.read("pc1", t0 + 600).await, None, "this read fails…");
        h.record("pc1", vec![slot(t0 + 600, 0, 4)], t0 + 1200);
        assert!(settled(&h).await);
        assert_eq!(
            h.read("pc1", t0 + 1200).await.unwrap().len(),
            1,
            "…then a new database works"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// CI (Windows, v0.1.63): `settled` tried 20 times back to back, all
    /// inside the retry time a failed open had just started, and gave up
    /// although the database was fine again.
    #[tokio::test]
    async fn settled_waits_out_the_retry_time_of_a_failed_open() {
        let t0 = recent();
        let dir = temp();
        let path = dir.join(FILE);
        std::fs::create_dir_all(path.join("inside")).unwrap();
        let h = History::open_with(path.clone(), Duration::from_millis(1500));
        assert!(!h.sync().await, "the open fails: off for 1.5 s");
        std::fs::remove_dir_all(&path).unwrap();
        let t = Instant::now();
        assert!(settled(&h).await, "works again once the retry time is over");
        assert!(
            t.elapsed() >= Duration::from_millis(1000),
            "{:?}",
            t.elapsed()
        );
        h.record("pc1", vec![slot(t0, 0, 4)], t0 + 600);
        assert!(settled(&h).await);
        assert_eq!(h.read("pc1", t0 + 600).await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// CI (Windows, v0.1.86): `programs_used_are_added_up_and_shown_to_administrators_only`
    /// (and before it `activity_history_is_kept_and_shown_to_administrators_only`)
    /// got 503 for the first look at a computer: making the new database file took
    /// longer than one [`QUERY_TIMEOUT`] there, and the read gave up.
    #[tokio::test]
    async fn the_first_read_waits_for_a_slow_database_to_open() {
        let t0 = recent();
        let dir = temp();
        let h = History::open_slow(
            dir.join(FILE),
            RETRY_OPEN,
            QUERY_TIMEOUT + Duration::from_secs(1),
        );
        assert_eq!(h.read("pc1", t0 + 600).await, Some(vec![]));
        assert_eq!(h.read_apps("pc1", t0 + 600).await, Some(vec![]));
        assert!(settled(&h).await);
    }

    #[tokio::test]
    async fn a_database_that_cannot_be_made_never_holds_the_relay_up() {
        let t0 = recent();
        let dir = temp();
        // A folder where the file should be: SQLite can't open it, nor can it be deleted.
        let path = dir.join(FILE);
        std::fs::create_dir_all(path.join("inside")).unwrap();
        let h = History::open_with(path.clone(), Duration::from_millis(200));
        let t = Instant::now();
        for _ in 0..(QUEUE * 3) {
            h.record("pc1", vec![slot(t0, 0, 4)], t0 + 600);
        }
        assert_eq!(h.read("pc1", t0 + 600).await, None);
        assert!(!h.sync().await);
        assert!(t.elapsed() < QUERY_TIMEOUT * 2, "{:?}", t.elapsed());
        // Fixed later: it starts working by itself.
        std::fs::remove_dir_all(&path).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(settled(&h).await);
        h.record("pc1", vec![slot(t0, 0, 4)], t0 + 600);
        assert!(settled(&h).await);
        assert_eq!(h.read("pc1", t0 + 600).await.unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
