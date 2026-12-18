//! Installation logs kept on the relay (plain files, nothing in `state.json`).
//!
//! The install scripts (`server::linux_script` / `windows_script`) and
//! `farlink-host install` send what they showed on the remote computer to
//! `POST /install/{token}/log?id=…`. All parts of one install share the id the
//! script made up; the helper keeps it in `HostConfig.install_id` and sends it
//! once with its first `AgentMsg::Register`, which links the log to the new
//! computer's record (`link`).
//!
//! On disk, in `<data>/install-logs/`: `<id>.log` = the text (parts appended,
//! each under a `=== time · source · outcome ===` line), `<id>.json` = `LogInfo`.
//! Both owner-only. Size is capped (`MAX_LOG_BYTES` per log, `MAX_LOGS` logs:
//! the oldest go first), so a leaked install link can't fill the disk.
//! Passwords are never asked for through the logged output (sudo and UAC ask
//! on their own), and the install token is replaced by `TOKEN_MARK`.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Most text kept per install (all parts together).
pub const MAX_LOG_BYTES: usize = 512 * 1024;
/// Most text taken from one upload.
pub const MAX_PART_BYTES: usize = 256 * 1024;
/// Most install logs kept; older ones are removed.
pub const MAX_LOGS: usize = 500;
/// What the install token is replaced with in a saved log.
pub const TOKEN_MARK: &str = "<install-token>";

/// What is known about one install (`<id>.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LogInfo {
    pub id: String,
    /// First and last part received (seconds since 1970).
    pub started: u64,
    pub updated: u64,
    /// Computer name and system, as the installer reported them.
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub os: String,
    /// Person whose install link was used (empty = the general link).
    #[serde(default)]
    pub person: String,
    /// "started", "ok" or "failed" (the latest final word wins).
    #[serde(default)]
    pub outcome: String,
    /// Which programs sent parts ("script", "helper").
    #[serde(default)]
    pub sources: Vec<String>,
    /// The computer this install created, once its helper connected.
    #[serde(default)]
    pub machine_id: Option<String>,
    /// Size of the text in bytes.
    #[serde(default)]
    pub size: u64,
    /// More text arrived than `MAX_LOG_BYTES`: the rest was dropped.
    #[serde(default)]
    pub truncated: bool,
}

/// One upload from an installer.
#[derive(Clone, Debug, Default)]
pub struct Part<'a> {
    pub source: &'a str,
    pub outcome: &'a str,
    pub hostname: &'a str,
    pub os: &'a str,
    pub text: &'a str,
}

/// A log of a helper's updates (`server::update_log_id`), not of an install.
pub fn is_update_log(info: &LogInfo) -> bool {
    info.id.starts_with("update-") && info.sources.iter().all(|s| s == "update")
}

/// Install ids are made by the scripts (a GUID / UUID): letters, digits and
/// dashes only, so they are safe as file names.
pub fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Short, printable field from an installer (computer name, system, source).
fn field(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

/// `outcome` as one of the known words ("" when unknown).
fn outcome_word(s: &str) -> &'static str {
    match s {
        "started" => "started",
        "ok" => "ok",
        "failed" => "failed",
        "progress" => "progress",
        _ => "",
    }
}

/// `HH:MM:SS` (UTC) of `secs`.
fn clock(secs: u64) -> String {
    let t = secs % 86_400;
    format!("{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

/// The text cut to at most `max` bytes without splitting a character.
fn cut(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub struct InstallLogs {
    dir: PathBuf,
    /// One change at a time (appends and their `.json`).
    lock: Mutex<()>,
}

impl InstallLogs {
    pub fn new(dir: PathBuf) -> InstallLogs {
        InstallLogs {
            dir,
            lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn info_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn text_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    fn load_info(&self, id: &str) -> Option<LogInfo> {
        let bytes = std::fs::read(self.info_path(id)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Add one part to the install `id` (made when it is new). `token` is
    /// blanked out of the text; `person` names the owner of the install link.
    pub fn append(
        &self,
        id: &str,
        token: &str,
        person: &str,
        part: &Part,
        now: u64,
    ) -> anyhow::Result<LogInfo> {
        self.append_for(id, token, person, part, now, None)
    }

    /// `append`, also linking the log to computer `machine_id` in the same
    /// save, so nobody listing the logs sees it unlinked in between.
    pub fn append_for(
        &self,
        id: &str,
        token: &str,
        person: &str,
        part: &Part,
        now: u64,
        machine_id: Option<&str>,
    ) -> anyhow::Result<LogInfo> {
        anyhow::ensure!(valid_id(id), "invalid install id");
        let _guard = self.lock.lock().unwrap();
        std::fs::create_dir_all(&self.dir)?;
        let mut info = match self.load_info(id) {
            Some(info) => info,
            None => {
                self.make_room(MAX_LOGS.saturating_sub(1));
                LogInfo {
                    id: id.to_string(),
                    started: now,
                    person: field(person, 80),
                    ..Default::default()
                }
            }
        };
        info.updated = now;
        if let Some(m) = machine_id {
            info.machine_id = Some(m.to_string());
        }
        let hostname = field(part.hostname, 80);
        if !hostname.is_empty() {
            info.hostname = hostname;
        }
        let os = field(part.os, 120);
        if !os.is_empty() {
            info.os = os;
        }
        let outcome = outcome_word(part.outcome);
        let live = outcome == "progress";
        // "started" (and a live part) never hides an earlier final word.
        if live {
            if info.outcome.is_empty() {
                info.outcome = "started".to_string();
            }
        } else if !outcome.is_empty() && (outcome != "started" || info.outcome.is_empty()) {
            info.outcome = outcome.to_string();
        }
        let source = match field(part.source, 20) {
            s if s.is_empty() => "installer".to_string(),
            s => s,
        };
        if !info.sources.contains(&source) {
            info.sources.push(source.clone());
        }

        let mut text = cut(part.text, MAX_PART_BYTES).to_string();
        if !token.is_empty() {
            text = text.replace(token, TOKEN_MARK);
        }
        let text = text.replace("\r\n", "\n");
        let mut chunk = if live {
            // Lines sent while installing: each marked with the time it
            // arrived and who sent it, no part header (many small parts).
            let time = clock(now);
            text.lines()
                .map(|l| format!("{time} {source:<6} {l}\n"))
                .collect::<String>()
        } else {
            let mut chunk = format!(
                "=== {} UTC · {source}{} ===\n{}",
                crate::mcp::date(now),
                if outcome.is_empty() {
                    String::new()
                } else {
                    format!(" · {outcome}")
                },
                text
            );
            if !chunk.ends_with('\n') {
                chunk.push('\n');
            }
            chunk.push('\n');
            chunk
        };
        let room = MAX_LOG_BYTES.saturating_sub(info.size as usize);
        if chunk.len() > room {
            info.truncated = true;
            chunk = cut(&chunk, room).to_string();
        }
        if !chunk.is_empty() {
            let mut f = open_private(&self.text_path(id))?;
            f.write_all(chunk.as_bytes())?;
            info.size += chunk.len() as u64;
        }
        crate::config::save_json(&self.info_path(id), &info)?;
        Ok(info)
    }

    /// The install `id` created computer `machine_id` (its helper connected).
    pub fn link(&self, id: &str, machine_id: &str) -> bool {
        if !valid_id(id) {
            return false;
        }
        let _guard = self.lock.lock().unwrap();
        let Some(mut info) = self.load_info(id) else {
            return false;
        };
        if info.machine_id.as_deref() == Some(machine_id) {
            return true;
        }
        info.machine_id = Some(machine_id.to_string());
        crate::config::save_json(&self.info_path(id), &info).is_ok()
    }

    /// Every install log, newest first.
    pub fn list(&self) -> Vec<LogInfo> {
        let mut all: Vec<LogInfo> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let id = name.strip_suffix(".json")?;
                valid_id(id).then(|| self.load_info(id)).flatten()
            })
            .collect();
        all.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| b.id.cmp(&a.id)));
        all
    }

    /// The text of one install log.
    pub fn read(&self, id: &str) -> Option<(LogInfo, String)> {
        if !valid_id(id) {
            return None;
        }
        let info = self.load_info(id)?;
        let text = std::fs::read_to_string(self.text_path(id)).unwrap_or_default();
        Some((info, text))
    }

    /// Remove the oldest logs until at most `keep` are left.
    fn make_room(&self, keep: usize) {
        let all = self.list();
        for old in all.iter().skip(keep) {
            let _ = std::fs::remove_file(self.text_path(&old.id));
            let _ = std::fs::remove_file(self.info_path(&old.id));
        }
    }

    /// Every log as one ZIP file: a readable `.txt` per install (summary on
    /// top, then the text) plus `index.csv`.
    pub fn zip_all(&self, machine_name: impl Fn(&str) -> Option<String>) -> Vec<u8> {
        let mut zip = Zip::default();
        let mut index = String::from(
            "file,started_utc,computer,system,link_of,outcome,linked_computer,truncated\n",
        );
        for info in self.list() {
            let Some((_, text)) = self.read(&info.id) else {
                continue;
            };
            let linked = info
                .machine_id
                .as_deref()
                .map(|m| machine_name(m).unwrap_or_else(|| format!("{m} (removed)")));
            let name = file_name(&info);
            index.push_str(
                &[
                    name.clone(),
                    crate::mcp::date(info.started),
                    info.hostname.clone(),
                    info.os.clone(),
                    info.person.clone(),
                    info.outcome.clone(),
                    linked.clone().unwrap_or_default(),
                    info.truncated.to_string(),
                ]
                .iter()
                .map(|f| csv(f))
                .collect::<Vec<_>>()
                .join(","),
            );
            index.push('\n');
            let body = format!("{}\n{text}", summary(&info, linked.as_deref()));
            zip.add(&name, body.as_bytes(), info.updated);
        }
        zip.add("index.csv", index.as_bytes(), crate::util::now_secs());
        zip.finish()
    }
}

/// The header of a downloaded log.
pub fn summary(info: &LogInfo, linked: Option<&str>) -> String {
    if is_update_log(info) {
        let mut s = format!(
            "Farlink update log {}\nFirst try: {} UTC\nLast part: {} UTC\nComputer: {}\nSystem:   {}\nResult:   {}\nComputer record: {}\n",
            info.id,
            crate::mcp::date(info.started),
            crate::mcp::date(info.updated),
            or_dash(&info.hostname),
            or_dash(&info.os),
            match info.outcome.as_str() {
                "ok" => "updated",
                "failed" => "update failed",
                _ => "unknown",
            },
            linked.unwrap_or("none"),
        );
        if info.truncated {
            s.push_str("Note: the log was longer than the relay keeps; the end is missing.\n");
        }
        return s;
    }
    let mut s = format!(
        "Farlink installation log {}\nStarted:  {} UTC\nLast part: {} UTC\nComputer: {}\nSystem:   {}\nLink of:  {}\nResult:   {}\nComputer record: {}\n",
        info.id,
        crate::mcp::date(info.started),
        crate::mcp::date(info.updated),
        or_dash(&info.hostname),
        or_dash(&info.os),
        if info.person.is_empty() {
            "general install link"
        } else {
            &info.person
        },
        match info.outcome.as_str() {
            "ok" => "installed",
            "failed" => "failed",
            "started" => "started, no result reported",
            _ => "unknown",
        },
        linked.unwrap_or("none (the host never connected)"),
    );
    if info.truncated {
        s.push_str("Note: the log was longer than the relay keeps; the end is missing.\n");
    }
    s
}

fn or_dash(s: &str) -> &str {
    if s.is_empty() { "-" } else { s }
}

/// `install-2026-11-28_14-05-<computer>-<id8>.txt`, safe on every system.
pub fn file_name(info: &LogInfo) -> String {
    let date = crate::mcp::date(info.started)
        .replace(' ', "_")
        .replace(':', "-");
    let host: String = info
        .hostname
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let short: String = info.id.chars().take(8).collect();
    if host.is_empty() {
        format!("install-{date}-{short}.txt")
    } else {
        format!("install-{date}-{host}-{short}.txt")
    }
}

fn csv(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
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

// ------------------------------------------------------------------ zip

/// Minimal ZIP writer (entries stored, not compressed: logs are small and
/// this needs no extra crate). Every system opens it.
#[derive(Default)]
pub struct Zip {
    out: Vec<u8>,
    central: Vec<u8>,
    count: u16,
}

impl Zip {
    pub fn add(&mut self, name: &str, data: &[u8], modified: u64) {
        let crc = crc32(data);
        let (time, date) = dos_time(modified);
        let offset = self.out.len() as u32;
        let size = data.len() as u32;
        let name = name.as_bytes();
        // Local header. Flag bit 11: names are UTF-8.
        let mut h = Vec::with_capacity(30 + name.len());
        h.extend(0x0403_4b50u32.to_le_bytes());
        h.extend(20u16.to_le_bytes());
        h.extend(0x0800u16.to_le_bytes());
        h.extend(0u16.to_le_bytes());
        h.extend(time.to_le_bytes());
        h.extend(date.to_le_bytes());
        h.extend(crc.to_le_bytes());
        h.extend(size.to_le_bytes());
        h.extend(size.to_le_bytes());
        h.extend((name.len() as u16).to_le_bytes());
        h.extend(0u16.to_le_bytes());
        h.extend(name);
        self.out.extend(&h);
        self.out.extend(data);
        // Central directory entry.
        let c = &mut self.central;
        c.extend(0x0201_4b50u32.to_le_bytes());
        c.extend(20u16.to_le_bytes());
        c.extend(20u16.to_le_bytes());
        c.extend(0x0800u16.to_le_bytes());
        c.extend(0u16.to_le_bytes());
        c.extend(time.to_le_bytes());
        c.extend(date.to_le_bytes());
        c.extend(crc.to_le_bytes());
        c.extend(size.to_le_bytes());
        c.extend(size.to_le_bytes());
        c.extend((name.len() as u16).to_le_bytes());
        c.extend([0u8; 8]); // extra, comment, disk, internal attributes
        c.extend(0u32.to_le_bytes()); // external attributes
        c.extend(offset.to_le_bytes());
        c.extend(name);
        self.count += 1;
    }

    pub fn finish(mut self) -> Vec<u8> {
        let start = self.out.len() as u32;
        let len = self.central.len() as u32;
        self.out.extend(&self.central);
        self.out.extend(0x0605_4b50u32.to_le_bytes());
        self.out.extend([0u8; 4]);
        self.out.extend(self.count.to_le_bytes());
        self.out.extend(self.count.to_le_bytes());
        self.out.extend(len.to_le_bytes());
        self.out.extend(start.to_le_bytes());
        self.out.extend(0u16.to_le_bytes());
        self.out
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// MS-DOS time and date (UTC) for seconds since 1970.
fn dos_time(secs: u64) -> (u16, u16) {
    // "YYYY-MM-DD HH:MM"
    let d = crate::mcp::date(secs);
    let n = |a: usize, b: usize| d.get(a..b).and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
    let year = n(0, 4).clamp(1980, 2107);
    let time = (n(11, 13) << 11) | (n(14, 16) << 5) | ((secs % 60) as u16 / 2);
    let date = ((year - 1980) << 9) | (n(5, 7) << 5) | n(8, 10);
    (time, date)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logs() -> InstallLogs {
        InstallLogs::new(crate::util::unique_temp_dir("farlink-install-logs").join("install-logs"))
    }

    fn part<'a>(source: &'a str, outcome: &'a str, text: &'a str) -> Part<'a> {
        Part {
            source,
            outcome,
            hostname: "office-pc",
            os: "Windows 11 Pro",
            text,
        }
    }

    const ID: &str = "0d8c2f6e-1111-4c2a-9a55-3c1e8a7b9f00";

    #[test]
    fn ids_are_safe_file_names() {
        assert!(valid_id(ID));
        assert!(valid_id("abcdef12"));
        assert!(!valid_id("short"));
        assert!(!valid_id("../../etc/passwd"));
        assert!(!valid_id("a/b/c/d/e/f/g"));
        assert!(!valid_id("abc def ghi"));
        assert!(!valid_id(&"a".repeat(65)));
    }

    #[test]
    fn parts_are_appended_in_order_and_the_token_is_hidden() {
        let l = logs();
        l.append(
            ID,
            "SECRET",
            "",
            &part("script", "started", "Install started by bob"),
            1000,
        )
        .unwrap();
        l.append(
            ID,
            "SECRET",
            "",
            &part("host", "ok", "[1/3] mkdir\r\n--token SECRET\r\n"),
            1010,
        )
        .unwrap();
        let info = l
            .append(ID, "SECRET", "", &part("script", "ok", "Done."), 1020)
            .unwrap();
        assert_eq!(info.started, 1000);
        assert_eq!(info.updated, 1020);
        assert_eq!(info.outcome, "ok");
        assert_eq!(info.sources, ["script", "host"]);
        assert_eq!(info.hostname, "office-pc");
        let (_, text) = l.read(ID).unwrap();
        let a = text.find("Install started by bob").unwrap();
        let b = text.find("[1/3] mkdir").unwrap();
        let c = text.find("Done.").unwrap();
        assert!(a < b && b < c, "{text}");
        assert!(!text.contains("SECRET"), "{text}");
        assert!(text.contains(&format!("--token {TOKEN_MARK}")));
        assert!(!text.contains('\r'));
        assert!(text.contains("· host · ok ==="), "{text}");
        assert_eq!(info.size as usize, text.len());
    }

    #[test]
    fn started_never_hides_a_failure() {
        let l = logs();
        l.append(
            ID,
            "",
            "",
            &part("host", "failed", "error: access denied"),
            1,
        )
        .unwrap();
        let info = l
            .append(ID, "", "", &part("script", "started", "again"), 2)
            .unwrap();
        assert_eq!(info.outcome, "failed");
        let info = l
            .append(ID, "", "", &part("script", "nonsense", "x"), 3)
            .unwrap();
        assert_eq!(info.outcome, "failed");
    }

    #[test]
    fn live_lines_get_their_time_and_never_set_the_outcome() {
        let l = logs();
        // 2026-12-18 10:20:30 UTC
        let t = 1_797_589_230;
        let info = l
            .append(
                ID,
                "",
                "",
                &part("host", "progress", "[1/2] run a\n    done in 0.1 s\n"),
                t,
            )
            .unwrap();
        assert_eq!(info.outcome, "started", "running");
        l.append(
            ID,
            "",
            "",
            &part("script", "progress", "Downloading"),
            t + 61,
        )
        .unwrap();
        let info = l
            .append(
                ID,
                "",
                "",
                &part("host", "failed", "Host installer FAILED after 9 s."),
                t + 62,
            )
            .unwrap();
        assert_eq!(info.outcome, "failed");
        let info = l
            .append(ID, "", "", &part("host", "progress", "late line"), t + 63)
            .unwrap();
        assert_eq!(
            info.outcome, "failed",
            "a late live line never hides the result"
        );
        let (_, text) = l.read(ID).unwrap();
        assert!(
            text.starts_with(
                "10:20:30 host   [1/2] run a\n10:20:30 host       done in 0.1 s\n10:21:31 script Downloading\n=== "
            ),
            "{text}"
        );
        assert!(
            text.contains("· host · failed ===\nHost installer FAILED after 9 s.\n\n"),
            "{text}"
        );
        assert!(text.ends_with("10:21:33 host   late line\n"), "{text}");
    }

    #[test]
    fn person_is_kept_from_the_first_part_and_fields_are_cleaned() {
        let l = logs();
        let p = Part {
            source: "script",
            outcome: "started",
            hostname: "pc\n\u{1b}[31mevil",
            os: "",
            text: "",
        };
        let info = l.append(ID, "", "Anna", &p, 5).unwrap();
        assert_eq!(info.person, "Anna");
        assert_eq!(info.hostname, "pc[31mevil");
        let info = l
            .append(ID, "", "Someone else", &part("host", "ok", ""), 6)
            .unwrap();
        assert_eq!(info.person, "Anna");
        assert_eq!(info.os, "Windows 11 Pro");
    }

    #[test]
    fn bad_ids_are_refused() {
        let l = logs();
        assert!(
            l.append("../x/../../y", "", "", &part("script", "ok", "x"), 1)
                .is_err()
        );
        assert!(l.read("../state").is_none());
        assert!(!l.link("../state", "m1"));
        assert!(l.list().is_empty());
    }

    #[test]
    fn size_is_capped() {
        let l = logs();
        let big = "é".repeat(MAX_PART_BYTES); // 2 bytes each: cut in half, on a character
        for i in 0..4 {
            l.append(ID, "", "", &part("host", "", &big), i).unwrap();
        }
        let (info, text) = l.read(ID).unwrap();
        assert!(info.truncated);
        assert!(text.len() <= MAX_LOG_BYTES);
        assert_eq!(info.size as usize, text.len());
        assert!(summary(&info, None).contains("end is missing"));
    }

    #[test]
    fn oldest_logs_make_room() {
        let l = logs();
        for i in 0..(MAX_LOGS + 3) {
            let id = format!("install-{i:08}");
            l.append(&id, "", "", &part("script", "started", "x"), i as u64)
                .unwrap();
        }
        let all = l.list();
        assert_eq!(all.len(), MAX_LOGS);
        assert_eq!(
            all[0].id,
            format!("install-{:08}", MAX_LOGS + 2),
            "newest first"
        );
        assert!(l.read("install-00000000").is_none(), "oldest removed");
        assert!(l.read("install-00000003").is_some());
    }

    #[test]
    fn linking_to_a_computer() {
        let l = logs();
        assert!(!l.link(ID, "m1"), "no such log");
        l.append(ID, "", "", &part("script", "ok", "Done."), 1)
            .unwrap();
        assert!(l.link(ID, "m1"));
        assert_eq!(l.read(ID).unwrap().0.machine_id.as_deref(), Some("m1"));
    }

    #[cfg(unix)]
    #[test]
    fn files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let l = logs();
        l.append(ID, "", "", &part("script", "ok", "x"), 1).unwrap();
        for ext in ["log", "json"] {
            let mode = std::fs::metadata(l.dir().join(format!("{ID}.{ext}")))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "{ext}: {mode:o}");
        }
    }

    #[test]
    fn crc32_matches_the_standard() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn dos_time_of_a_known_date() {
        // 2026-11-28 14:05:30 UTC
        let (time, date) = dos_time(1_795_874_730);
        assert_eq!(crate::mcp::date(1_795_874_730), "2026-11-28 14:05");
        assert_eq!(time, (14 << 11) | (5 << 5) | 15);
        assert_eq!(date, ((2026 - 1980) << 9) | (11 << 5) | 28);
    }

    /// Read back a stored ZIP: (name, data) per entry, checking every CRC
    /// and the central directory.
    pub fn unzip(z: &[u8]) -> Vec<(String, Vec<u8>)> {
        let u16_at = |i: usize| u16::from_le_bytes([z[i], z[i + 1]]) as usize;
        let u32_at = |i: usize| u32::from_le_bytes([z[i], z[i + 1], z[i + 2], z[i + 3]]) as usize;
        let end = z.len() - 22;
        assert_eq!(u32_at(end), 0x0605_4b50);
        let count = u16_at(end + 10);
        let mut at = u32_at(end + 16);
        let mut out = vec![];
        for _ in 0..count {
            assert_eq!(u32_at(at), 0x0201_4b50);
            let crc = u32_at(at + 16) as u32;
            let size = u32_at(at + 20);
            let name_len = u16_at(at + 28);
            let local = u32_at(at + 42);
            let name = String::from_utf8(z[at + 46..at + 46 + name_len].to_vec()).unwrap();
            assert_eq!(u32_at(local), 0x0403_4b50);
            let data_at = local + 30 + u16_at(local + 26) + u16_at(local + 28);
            let data = z[data_at..data_at + size].to_vec();
            assert_eq!(crc32(&data), crc, "{name}");
            out.push((name, data));
            at += 46 + name_len;
        }
        out
    }

    #[test]
    fn zip_holds_every_log_and_an_index() {
        let l = logs();
        l.append(
            ID,
            "",
            "Anna",
            &part("script", "ok", "Done, all good"),
            1_795_874_730,
        )
        .unwrap();
        l.link(ID, "m1");
        let other = "ffffffff-2222-4c2a-9a55-3c1e8a7b9f00";
        let p = Part {
            source: "script",
            outcome: "failed",
            hostname: "",
            os: "",
            text: "Could not download, \"quoted\"",
        };
        l.append(other, "", "", &p, 1_795_874_800).unwrap();
        let z = l.zip_all(|id| (id == "m1").then(|| "Office PC".to_string()));
        let files = unzip(&z);
        assert_eq!(files.len(), 3);
        assert_eq!(files[2].0, "index.csv");
        let first = String::from_utf8(files[0].1.clone()).unwrap();
        assert_eq!(
            files[0].0, "install-2026-11-28_14-06-ffffffff.txt",
            "newest first"
        );
        assert!(first.contains("Could not download"));
        assert!(first.contains("Result:   failed"));
        assert!(first.contains("none (the host never connected)"));
        let second = String::from_utf8(files[1].1.clone()).unwrap();
        assert_eq!(
            files[1].0,
            "install-2026-11-28_14-05-office-pc-0d8c2f6e.txt"
        );
        assert!(second.contains("Computer record: Office PC"));
        assert!(second.contains("Link of:  Anna"));
        assert!(second.contains("Done, all good"));
        let index = String::from_utf8(files[2].1.clone()).unwrap();
        assert_eq!(index.lines().count(), 3);
        assert!(index.contains(",Office PC,"), "{index}");
        // A removed computer is still named by its id.
        let z = l.zip_all(|_| None);
        let files = unzip(&z);
        assert!(String::from_utf8_lossy(&files[1].1).contains("m1 (removed)"));
    }

    #[test]
    fn empty_zip_is_valid() {
        let files = unzip(&logs().zip_all(|_| None));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "index.csv");
    }
}
