//! Audit log: who connected to which computer and what they did there.
//!
//! Kept on the relay only (`<data>/audit/`), so it survives a computer being
//! wiped and can't be changed by someone working on that computer. What the
//! relay sees itself (connections, mode switches, the pictures' path,
//! administrator actions in the API, sign-ins) it writes directly. What only
//! the helper sees (files, shell commands, copied text, Ctrl+Alt+Del, how
//! much mouse and keyboard were used) the helper reports as
//! [`SessionMsg::Audit`](crate::proto::SessionMsg::Audit) on the session's
//! relay socket. That socket stays open on the direct (peer-to-peer) path
//! too, so the relay hears about everything even when it does not see it.
//!
//! Never recorded: typed text or keys, copied text (only how long it was),
//! file contents, command output, screen pictures.
//!
//! Files: one JSON object per line ([`Entry`]), one file per UTC day
//! (`2026-11-30.jsonl`). Finished days are compressed (`.jsonl.gz`: `zgrep`,
//! `zcat | jq` read them). A day that grows past a quarter of the size limit
//! is closed as `2026-11-30-01.jsonl.gz` and continued in a new file. When
//! all files together pass [`AuditSettings::max_mb`] (default 50 MB), the
//! oldest go first; `keep_days` (0 = no limit) removes old days anyway.
//! Owner-only files, no API to change or remove them.

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// What the helper saw in a session (`SessionMsg::Audit { action }`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "a", rename_all = "snake_case")]
pub enum Action {
    /// A file was uploaded to the computer (`path` = where it was saved).
    Upload {
        path: String,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A file was downloaded from the computer (`size` once it started).
    Download {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        size: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A folder was made.
    Mkdir {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A shell command was started (`shell`: sh, cmd or powershell; `cwd`:
    /// the folder it ran in).
    Command {
        req: u32,
        command: String,
        shell: String,
        cwd: String,
    },
    /// That command ended (`code` = exit code; `None` = stopped or never ran).
    CommandDone {
        req: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        secs: u64,
    },
    /// Copied text was put on the computer's clipboard (only its length).
    ClipboardIn { chars: usize },
    /// Text copied on the computer went to the viewer (only its length).
    ClipboardOut { chars: usize },
    /// Ctrl+Alt+Del was sent.
    CtrlAltDel,
    /// Mouse and keyboard used since the last report (at most one a minute):
    /// key presses, mouse clicks, typed characters, wheel steps. What was
    /// typed is never recorded.
    Input {
        keys: u32,
        clicks: u32,
        chars: u32,
        scrolls: u32,
    },
    /// How the picture went since the last report (every few minutes while
    /// pictures go out, and at the end): to diagnose a slow connection
    /// later (`crate::stream_test::Tally`).
    Stream(crate::stream_test::StreamSummary),
}

impl Action {
    /// The `event` name it is written under.
    pub fn event(&self) -> &'static str {
        match self {
            Action::Upload { .. } => "upload",
            Action::Download { .. } => "download",
            Action::Mkdir { .. } => "mkdir",
            Action::Command { .. } => "command",
            Action::CommandDone { .. } => "command_done",
            Action::ClipboardIn { .. } => "clipboard_in",
            Action::ClipboardOut { .. } => "clipboard_out",
            Action::CtrlAltDel => "ctrl_alt_del",
            Action::Input { .. } => "input",
            Action::Stream(_) => "stream",
        }
    }

    /// Its fields, for the log line (without the tag).
    pub fn details(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut v = match serde_json::to_value(self) {
            Ok(serde_json::Value::Object(m)) => m,
            _ => serde_json::Map::new(),
        };
        v.remove("a");
        // Cut what a helper could make huge.
        for (_, x) in v.iter_mut() {
            if let serde_json::Value::String(s) = x
                && s.len() > MAX_FIELD
            {
                *s = format!("{}…", cut(s, MAX_FIELD));
            }
        }
        v
    }
}

/// Longest text kept in one field of a line (a long shell command).
pub const MAX_FIELD: usize = 8 * 1024;

fn cut(s: &str, max: usize) -> &str {
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Who did something.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Actor {
    /// "admin", "person" or "link".
    pub role: &'static str,
    /// The account's name ("admin" for the administrator), or the link's label.
    pub name: String,
    /// "app", "browser" or "mcp" (an AI assistant through `farlink mcp`);
    /// empty when not known.
    pub client: &'static str,
    /// Address they came from.
    pub ip: String,
}

/// One line of the log. Fields that don't apply are left out.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    /// UTC time, `2026-11-30T14:02:11Z` (sorts and compares as text).
    pub ts: String,
    pub event: String,
    /// The computer's id and its name at the time.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub machine: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub computer: String,
    /// Connection the event belongs to: `grep` it for a whole session.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ip: String,
    #[serde(flatten)]
    pub details: serde_json::Map<String, serde_json::Value>,
}

impl Entry {
    pub fn new(event: &str) -> Entry {
        Entry {
            ts: timestamp(crate::util::now_secs()),
            event: event.into(),
            ..Default::default()
        }
    }

    pub fn by(mut self, a: &Actor) -> Entry {
        self.role = a.role.into();
        self.user = a.name.clone();
        self.client = a.client.into();
        self.ip = a.ip.clone();
        self
    }

    pub fn on(mut self, machine_id: &str, name: &str) -> Entry {
        self.machine = machine_id.into();
        self.computer = name.into();
        self
    }

    pub fn session(mut self, id: &str) -> Entry {
        self.session = id.into();
        self
    }

    pub fn with(mut self, key: &str, value: impl Into<serde_json::Value>) -> Entry {
        self.details.insert(key.into(), value.into());
        self
    }
}

/// Size and age limits (server config `audit`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditSettings {
    /// All files together stay below this many megabytes.
    #[serde(default = "default_max_mb")]
    pub max_mb: u64,
    /// Days are removed after this many days (0 = only the size limit).
    #[serde(default)]
    pub keep_days: u32,
}

fn default_max_mb() -> u64 {
    50
}

impl Default for AuditSettings {
    fn default() -> Self {
        AuditSettings {
            max_mb: default_max_mb(),
            keep_days: 0,
        }
    }
}

/// One file of the log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    /// The UTC day it covers, `2026-11-30`.
    pub day: String,
    pub size: u64,
    /// `.jsonl.gz` (a finished day or part).
    pub compressed: bool,
}

/// Which lines [`AuditLog::search`] returns.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Computer id.
    pub machine: Option<String>,
    /// First and last UTC day (`2026-11-30`), both included.
    pub from: Option<String>,
    pub to: Option<String>,
    /// Text the line must contain (any case).
    pub text: Option<String>,
}

impl Filter {
    fn wants_day(&self, day: &str) -> bool {
        self.from.as_deref().is_none_or(|f| day >= f) && self.to.as_deref().is_none_or(|t| day <= t)
    }

    fn wants(&self, line: &str) -> bool {
        if let Some(t) = &self.text
            && !line.to_lowercase().contains(&t.to_lowercase())
        {
            return false;
        }
        if let Some(m) = &self.machine {
            // Cheap check first, then the real one.
            if !line.contains(m.as_str()) {
                return false;
            }
            let Ok(e) = serde_json::from_str::<Entry>(line) else {
                return false;
            };
            if &e.machine != m {
                return false;
            }
        }
        true
    }
}

struct Open {
    day: String,
    file: std::fs::File,
    size: u64,
}

struct State {
    open: Option<Open>,
    /// All files together, as last counted plus what was written since.
    total: u64,
    /// Day that was last tidied (finished files compressed, old ones removed).
    tidied: String,
}

/// The relay's audit log (see the module documentation).
pub struct AuditLog {
    dir: PathBuf,
    settings: AuditSettings,
    state: Mutex<State>,
}

impl AuditLog {
    pub fn new(dir: PathBuf, settings: AuditSettings) -> AuditLog {
        AuditLog {
            dir,
            settings,
            state: Mutex::new(State {
                open: None,
                total: 0,
                tidied: String::new(),
            }),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn max_bytes(&self) -> u64 {
        self.settings.max_mb.max(1) * 1024 * 1024
    }

    /// Add one line (written at once; errors only go to the server log).
    pub fn record(&self, e: Entry) {
        let mut line = match serde_json::to_string(&e) {
            Ok(l) => l,
            Err(_) => return,
        };
        line.push('\n');
        let day = e.ts.get(..10).unwrap_or("").to_string();
        if let Err(err) = self.write(&day, line.as_bytes()) {
            log::warn!("audit log: {err}");
        }
    }

    fn write(&self, day: &str, line: &[u8]) -> std::io::Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.tidied != day {
            st.open = None;
            self.tidy(&mut st, day);
            st.tidied = day.to_string();
        }
        // A very busy day is closed and continued, so the size limit can
        // still remove its older part.
        if st
            .open
            .as_ref()
            .is_some_and(|o| o.size + line.len() as u64 > self.max_bytes() / 4)
        {
            st.open = None;
            let live = self.dir.join(format!("{day}.jsonl"));
            let part = (1..1000)
                .map(|n| self.dir.join(format!("{day}-{n:02}.jsonl.gz")))
                .find(|p| !p.exists())
                .unwrap_or_else(|| self.dir.join(format!("{day}-999.jsonl.gz")));
            compress(&live, &part)?;
            self.limit(&mut st, day);
        }
        if st.open.is_none() {
            std::fs::create_dir_all(&self.dir)?;
            private_dir(&self.dir);
            let path = self.dir.join(format!("{day}.jsonl"));
            let file = open_private(&path)?;
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            st.open = Some(Open {
                day: day.to_string(),
                file,
                size,
            });
        }
        let o = st.open.as_mut().unwrap();
        debug_assert_eq!(o.day, day);
        o.file.write_all(line)?;
        o.size += line.len() as u64;
        st.total += line.len() as u64;
        if st.total > self.max_bytes() {
            self.limit(&mut st, day);
        }
        Ok(())
    }

    /// Compress finished days, then apply the limits.
    fn tidy(&self, st: &mut State, today: &str) {
        for f in self.files() {
            if !f.compressed && f.day.as_str() < today {
                let from = self.dir.join(&f.name);
                let to = self.dir.join(format!("{}.gz", f.name));
                if let Err(e) = compress(&from, &to) {
                    log::warn!("audit log: compressing {}: {e}", f.name);
                }
            }
        }
        self.limit(st, today);
    }

    /// Remove the oldest files until the rest fit (never today's open file),
    /// and days older than `keep_days`.
    fn limit(&self, st: &mut State, today: &str) {
        let oldest_kept = (self.settings.keep_days > 0).then(|| {
            let now = crate::util::now_secs();
            day_of(now.saturating_sub(self.settings.keep_days as u64 * 86_400))
        });
        let files = self.files();
        let mut total: u64 = files.iter().map(|f| f.size).sum();
        for f in &files {
            let live = f.day == today && !f.compressed;
            let too_old = oldest_kept.as_deref().is_some_and(|k| f.day.as_str() < k);
            if live || (total <= self.max_bytes() && !too_old) {
                continue;
            }
            if std::fs::remove_file(self.dir.join(&f.name)).is_ok() {
                total -= f.size;
                log::info!("audit log: removed {} (size or age limit)", f.name);
            }
        }
        st.total = total;
    }

    /// Every file, oldest first.
    pub fn files(&self) -> Vec<FileInfo> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out: Vec<FileInfo> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let day = file_day(&name)?;
                Some(FileInfo {
                    compressed: name.ends_with(".gz"),
                    day,
                    size: e.metadata().ok()?.len(),
                    name,
                })
            })
            .collect();
        // Within a day: its parts (`-01`, `-02`, …), then the open file.
        out.sort_by(|a, b| sort_key(&a.name).cmp(&sort_key(&b.name)));
        out
    }

    /// One file's bytes as stored (`None`: no such file).
    pub fn read_file(&self, name: &str) -> Option<Vec<u8>> {
        file_day(name)?;
        std::fs::read(self.dir.join(name)).ok()
    }

    /// One file's lines as text (compressed ones unpacked).
    fn text_of(&self, f: &FileInfo) -> String {
        let Some(data) = self.read_file(&f.name) else {
            return String::new();
        };
        if !f.compressed {
            return String::from_utf8_lossy(&data).into_owned();
        }
        let mut s = String::new();
        let _ = flate2::read::MultiGzDecoder::new(&data[..]).read_to_string(&mut s);
        s
    }

    /// The newest `limit` matching lines, oldest first; `true` when older
    /// matching lines were left out.
    pub fn search(&self, filter: &Filter, limit: usize) -> (Vec<String>, bool) {
        let mut found: Vec<String> = Vec::new();
        let mut more = false;
        'files: for f in self.files().iter().rev() {
            if !filter.wants_day(&f.day) {
                continue;
            }
            let text = self.text_of(f);
            for line in text.lines().rev() {
                if line.trim().is_empty() || !filter.wants(line) {
                    continue;
                }
                if found.len() == limit {
                    more = true;
                    break 'files;
                }
                found.push(line.to_string());
            }
        }
        found.reverse();
        (found, more)
    }
}

/// `2026-11-30` / `2026-11-30-01` part of a log file's name.
fn file_day(name: &str) -> Option<String> {
    let stem = name
        .strip_suffix(".jsonl.gz")
        .or_else(|| name.strip_suffix(".jsonl"))?;
    let (day, part) = (stem.get(..10)?, &stem[10.min(stem.len())..]);
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    let ok_day = day.len() == 10
        && digits(&day[..4])
        && &day[4..5] == "-"
        && digits(&day[5..7])
        && &day[7..8] == "-"
        && digits(&day[8..]);
    let ok_part =
        part.is_empty() || (part.len() >= 3 && part.starts_with('-') && digits(&part[1..]));
    (ok_day && ok_part).then(|| day.to_string())
}

/// Sort order: day, then parts by number, then the day's open/whole file.
fn sort_key(name: &str) -> (String, u32, bool) {
    let stem = name.strip_suffix(".gz").unwrap_or(name);
    let stem = stem.strip_suffix(".jsonl").unwrap_or(stem);
    let day = stem.get(..10).unwrap_or("").to_string();
    match stem.get(11..).and_then(|p| p.parse::<u32>().ok()) {
        Some(n) => (day, n, false),
        None => (day, u32::MAX, true),
    }
}

/// Gzip `from` into `to` (through a temporary file), then remove `from`.
fn compress(from: &Path, to: &Path) -> std::io::Result<()> {
    let data = std::fs::read(from)?;
    let tmp = to.with_extension("gz.tmp");
    {
        let f = open_private_new(&tmp)?;
        let mut gz = flate2::write::GzEncoder::new(f, flate2::Compression::default());
        gz.write_all(&data)?;
        gz.finish()?.sync_all()?;
    }
    std::fs::rename(&tmp, to)?;
    std::fs::remove_file(from)
}

fn open_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

fn private_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// (year, month, day) of a day counted from 1970-01-01 (Howard Hinnant's
/// civil_from_days).
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m, d)
}

/// `2026-11-30` (UTC) for seconds since 1970.
pub fn day_of(secs: u64) -> String {
    let (y, m, d) = civil((secs / 86_400) as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// `2026-11-30T14:02:11Z` for seconds since 1970.
pub fn timestamp(secs: u64) -> String {
    let rem = secs % 86_400;
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        day_of(secs),
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Is this the name of an audit log file (`2026-11-30.jsonl`,
/// `2026-11-30-01.jsonl.gz`, …)? Never a path.
pub fn valid_file_name(name: &str) -> bool {
    file_day(name).is_some()
}

/// Is this a day as the filters take it (`2026-11-30`)?
pub fn valid_day(s: &str) -> bool {
    file_day(&format!("{s}.jsonl")).is_some_and(|d| d == s)
}

// ------------------------------------------------------------ helper side

/// Mouse and keyboard use counted on the helper between two
/// [`Action::Input`] reports.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct InputTally {
    pub keys: u32,
    pub clicks: u32,
    pub chars: u32,
    pub scrolls: u32,
}

impl InputTally {
    pub fn count(&mut self, e: &crate::proto::InputEvent) {
        use crate::proto::InputEvent as I;
        match e {
            I::Key { down: true, .. } => self.keys += 1,
            I::MouseButton { down: true, .. } => self.clicks += 1,
            I::Text { text } => self.chars += text.chars().count() as u32,
            I::Scroll { .. } => self.scrolls += 1,
            _ => {}
        }
    }

    /// The report, if anything was used; starts counting again.
    pub fn take(&mut self) -> Option<Action> {
        let t = std::mem::take(self);
        (t != InputTally::default()).then_some(Action::Input {
            keys: t.keys,
            clicks: t.clicks,
            chars: t.chars,
            scrolls: t.scrolls,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_in(dir: &Path, max_mb: u64) -> AuditLog {
        AuditLog::new(
            dir.join("audit"),
            AuditSettings {
                max_mb,
                keep_days: 0,
            },
        )
    }

    fn entry(ts: &str, event: &str, machine: &str) -> Entry {
        Entry {
            ts: ts.into(),
            event: event.into(),
            machine: machine.into(),
            ..Default::default()
        }
    }

    #[test]
    fn times_are_utc_text() {
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(1_796_047_331), "2026-11-30T14:02:11Z");
        assert_eq!(day_of(1_796_047_331), "2026-11-30");
        assert!(valid_day("2026-11-30"));
        assert!(!valid_day("2026-11-3"));
        assert!(!valid_day("../x"));
    }

    #[test]
    fn lines_are_flat_json_with_time_first() {
        let a = Actor {
            role: "admin",
            name: "admin".into(),
            client: "mcp",
            ip: "203.0.113.5".into(),
        };
        let mut e = Entry::new("connect")
            .by(&a)
            .on("m1", "PC-1")
            .session("s1")
            .with("mode", "control");
        e.ts = "2026-11-30T14:02:11Z".into();
        let line = serde_json::to_string(&e).unwrap();
        assert!(line.starts_with(r#"{"ts":"2026-11-30T14:02:11Z","event":"connect","machine":"m1","computer":"PC-1","session":"s1","role":"admin","user":"admin","client":"mcp","ip":"203.0.113.5""#), "{line}");
        assert!(line.ends_with(r#""mode":"control"}"#), "{line}");
        let back: Entry = serde_json::from_str(&line).unwrap();
        assert_eq!(back, e);
        // Empty fields are left out.
        let bare = serde_json::to_string(&entry("2026-11-30T00:00:00Z", "x", "")).unwrap();
        assert_eq!(bare, r#"{"ts":"2026-11-30T00:00:00Z","event":"x"}"#);
    }

    #[test]
    fn helper_actions_become_details() {
        let a = Action::Command {
            req: 3,
            command: "whoami".into(),
            shell: "sh".into(),
            cwd: "/root".into(),
        };
        assert_eq!(a.event(), "command");
        let d = a.details();
        assert_eq!(d["command"], "whoami");
        assert!(!d.contains_key("a"));
        let long = Action::Command {
            req: 1,
            command: "é".repeat(MAX_FIELD),
            shell: "sh".into(),
            cwd: String::new(),
        };
        let d = long.details();
        assert!(d["command"].as_str().unwrap().len() <= MAX_FIELD + 3);
        // The wire form.
        let msg = crate::proto::SessionMsg::Audit {
            action: Action::CtrlAltDel,
        };
        assert_eq!(
            serde_json::to_string(&msg).unwrap(),
            r#"{"t":"audit","action":{"a":"ctrl_alt_del"}}"#
        );
    }

    #[test]
    fn days_go_to_their_own_files_and_old_ones_are_compressed() {
        let dir = crate::util::unique_temp_dir("farlink-audit-days");
        let log = log_in(&dir, 50);
        log.record(entry("2026-11-28T10:00:00Z", "connect", "m1"));
        log.record(entry("2026-11-28T11:00:00Z", "disconnect", "m1"));
        log.record(entry("2026-11-29T09:00:00Z", "connect", "m2"));
        log.record(entry("2026-11-30T08:00:00Z", "connect", "m1"));
        let names: Vec<String> = log.files().into_iter().map(|f| f.name).collect();
        assert_eq!(
            names,
            [
                "2026-11-28.jsonl.gz",
                "2026-11-29.jsonl.gz",
                "2026-11-30.jsonl"
            ]
        );
        // Compressed days read back.
        let (lines, more) = log.search(&Filter::default(), 100);
        assert!(!more);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("2026-11-28T10:00:00Z") && lines[3].contains("2026-11-30"));
        let gz = log.read_file("2026-11-28.jsonl.gz").unwrap();
        let mut s = String::new();
        flate2::read::GzDecoder::new(&gz[..])
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s.lines().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for f in log.files() {
                let mode = std::fs::metadata(log.dir().join(&f.name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{}", f.name);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn search_filters_and_keeps_the_newest() {
        let dir = crate::util::unique_temp_dir("farlink-audit-search");
        let log = log_in(&dir, 50);
        for (i, day) in ["2026-11-28", "2026-11-29", "2026-11-30"]
            .iter()
            .enumerate()
        {
            log.record(entry(&format!("{day}T10:00:00Z"), "connect", "m1"));
            log.record(
                entry(&format!("{day}T10:00:0{i}Z"), "command", "m22")
                    .with("command", "Get-Process"),
            );
        }
        let m1 = Filter {
            machine: Some("m1".into()),
            ..Default::default()
        };
        let (lines, more) = log.search(&m1, 100);
        assert_eq!(lines.len(), 3, "m22 is another computer: {lines:?}");
        assert!(!more);
        let (lines, more) = log.search(&m1, 2);
        assert!(more);
        assert!(
            lines[0].contains("2026-11-29") && lines[1].contains("2026-11-30"),
            "newest kept, in order"
        );
        let days = Filter {
            from: Some("2026-11-29".into()),
            to: Some("2026-11-29".into()),
            ..Default::default()
        };
        assert_eq!(log.search(&days, 100).0.len(), 2);
        let text = Filter {
            text: Some("get-process".into()),
            ..Default::default()
        };
        assert_eq!(log.search(&text, 100).0.len(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_oldest_files_go_when_the_limit_is_reached() {
        let dir = crate::util::unique_temp_dir("farlink-audit-limit");
        let log = log_in(&dir, 1);
        // Hard to compress, so the sizes really add up.
        let noise = |n: u64| -> String {
            let mut x = n.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            (0..300)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    char::from(b'a' + (x % 26) as u8)
                })
                .collect()
        };
        let mut n = 0;
        for day in 1..=9 {
            for _ in 0..800 {
                n += 1;
                log.record(
                    entry(&format!("2026-11-{day:02}T10:00:00Z"), "input", "m1")
                        .with("x", noise(n)),
                );
            }
        }
        let files = log.files();
        let total: u64 = files.iter().map(|f| f.size).sum();
        assert!(total <= 1024 * 1024, "{total} {files:?}");
        assert!(
            !files.iter().any(|f| f.day == "2026-11-01"),
            "oldest removed: {files:?}"
        );
        assert_eq!(
            files.last().unwrap().name,
            "2026-11-09.jsonl",
            "today's file stays"
        );
        // A busy day was cut into parts that sort before the open file.
        assert!(
            files.iter().any(|f| f.name.starts_with("2026-11-09-01")),
            "{files:?}"
        );
        let (lines, _) = log.search(&Filter::default(), 1_000_000);
        assert!(lines.last().unwrap().contains("2026-11-09"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn keep_days_removes_old_days() {
        let dir = crate::util::unique_temp_dir("farlink-audit-keep");
        let log = AuditLog::new(
            dir.join("audit"),
            AuditSettings {
                max_mb: 50,
                keep_days: 30,
            },
        );
        log.record(entry("2001-01-01T00:00:00Z", "connect", "m1"));
        log.record(Entry::new("connect"));
        let files = log.files();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(files[0].day, day_of(crate::util::now_secs()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_log_files_are_served() {
        let dir = crate::util::unique_temp_dir("farlink-audit-names");
        let log = log_in(&dir, 50);
        log.record(entry("2026-11-30T10:00:00Z", "connect", "m1"));
        std::fs::write(log.dir().join("notes.txt"), "x").unwrap();
        assert!(log.read_file("2026-11-30.jsonl").is_some());
        assert!(log.read_file("notes.txt").is_none());
        assert!(log.read_file("../state.json").is_none());
        assert!(log.read_file("2026-11-30-01/../../x.jsonl").is_none());
        assert_eq!(log.files().len(), 1);
        assert_eq!(
            file_day("2026-11-30-01.jsonl.gz").as_deref(),
            Some("2026-11-30")
        );
        assert_eq!(sort_key("2026-11-30-02.jsonl.gz").1, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One of every helper action (adding a variant breaks the match below,
    /// so it can't be forgotten here).
    pub fn every_action() -> Vec<Action> {
        let all = vec![
            Action::Upload {
                path: "/x".into(),
                size: 1,
                error: None,
            },
            Action::Download {
                path: "/x".into(),
                size: Some(1),
                error: None,
            },
            Action::Mkdir {
                path: "/x".into(),
                error: None,
            },
            Action::Command {
                req: 1,
                command: "ls".into(),
                shell: "sh".into(),
                cwd: "/".into(),
            },
            Action::CommandDone {
                req: 1,
                code: Some(0),
                error: None,
                secs: 0,
            },
            Action::ClipboardIn { chars: 1 },
            Action::ClipboardOut { chars: 1 },
            Action::CtrlAltDel,
            Action::Input {
                keys: 1,
                clicks: 0,
                chars: 0,
                scrolls: 0,
            },
            Action::Stream(crate::stream_test::StreamSummary {
                secs: 60,
                pictures: 100,
                kb: 2000,
                direct_pct: 50,
                lan: true,
                video_kb: 1000,
                jpeg_kb: 500,
                png_kb: 500,
                rtt_ms: Some(80),
                rtt_p95_ms: Some(200),
                capture_ms: Some(10),
                encode_ms: Some(12),
                pace_fps: Some(20.0),
                relay_why: Some("no direct path found (firewall or NAT)".into()),
                settings: "video q60 100% ≤30fps auto colour optimised".into(),
            }),
        ];
        for a in &all {
            match a {
                Action::Upload { .. }
                | Action::Download { .. }
                | Action::Mkdir { .. }
                | Action::Command { .. }
                | Action::CommandDone { .. }
                | Action::ClipboardIn { .. }
                | Action::ClipboardOut { .. }
                | Action::CtrlAltDel
                | Action::Input { .. }
                | Action::Stream(_) => {}
            }
        }
        all
    }

    #[test]
    fn the_audit_page_describes_every_helper_action() {
        let js = include_str!("web/audit.js");
        for a in every_action() {
            assert!(
                js.contains(&format!("case '{}':", a.event())),
                "web/audit.js has no words for {}",
                a.event()
            );
            // The fields it reads are the ones the line has.
            for key in a.details().keys() {
                assert!(
                    js.contains(&format!("e.{key}")) || key == "req",
                    "web/audit.js never shows {key} of {}",
                    a.event()
                );
            }
        }
    }

    #[test]
    fn input_is_counted_never_kept() {
        use crate::proto::{InputEvent, MouseButton};
        let mut t = InputTally::default();
        assert_eq!(t.take(), None);
        t.count(&InputEvent::Text {
            text: "pässword".into(),
        });
        t.count(&InputEvent::Key {
            key: "Return".into(),
            down: true,
        });
        t.count(&InputEvent::Key {
            key: "Return".into(),
            down: false,
        });
        t.count(&InputEvent::MouseButton {
            mon: 0,
            x: 0.1,
            y: 0.1,
            button: MouseButton::Left,
            down: true,
        });
        t.count(&InputEvent::MouseButton {
            mon: 0,
            x: 0.1,
            y: 0.1,
            button: MouseButton::Left,
            down: false,
        });
        t.count(&InputEvent::MouseMove {
            mon: 0,
            x: 0.2,
            y: 0.2,
        });
        assert_eq!(
            t.take(),
            Some(Action::Input {
                keys: 1,
                clicks: 1,
                chars: 8,
                scrolls: 0
            })
        );
        assert_eq!(t.take(), None);
    }
}
