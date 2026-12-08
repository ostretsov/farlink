//! **Disk health**: is a disk wearing out or failing, so it can be replaced
//! before it dies.
//!
//! * Helper ([`Watch`]): every [`CHECK_EVERY`] (first a minute after start)
//!   Windows is asked through PowerShell ([`SCRIPT`]: `MSFT_PhysicalDisk` +
//!   its `MSFT_StorageReliabilityCounter`, the same data as `Get-PhysicalDisk`
//!   / `Get-StorageReliabilityCounter`) → [`PhysicalDisk`]s → sent as
//!   `AgentMsg::DiskHealth` on every relay connection when there is a new
//!   reading. Other systems send nothing yet; the demo helper sends
//!   [`demo_disks`].
//! * Relay ([`DiskStore`], `<data>/disk-health.json`): the newest reading per
//!   computer plus one [`HealthPoint`] per disk and day for [`KEEP_DAYS`],
//!   so a *trend* shows (errors going up, wear going fast), kept while the
//!   computer is offline. [`DiskStore::report`] → [`DiskReport`] =
//!   `MachineView.disk_health` (app details card + list mark, web admin,
//!   MCP `list_computers` / `disk_health`).
//! * Judging ([`assess`]): [`Level::Replace`] when Windows calls the disk
//!   unhealthy or predicts its failure, ≥ [`WEAR_REPLACE`] % of its rated life
//!   is used, or errors it could not correct keep coming; [`Level::Watch`] for
//!   a Windows warning, other bad states, ≥ [`WEAR_WATCH`] % wear, wear that
//!   runs out within [`PACE_MONTHS`] months at the pace seen, more than
//!   [`ERRORS_IGNORED`] errors it could not correct (not rising) or heat. A
//!   count that only returns to a level seen before is not rising. No data (RAID controllers, many USB
//!   cases) = [`Level::Unknown`], never "healthy".
//!
//! Many disks still die without any warning: this finds the ones that do warn.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// How often the helper asks Windows (the PowerShell run takes a second or two).
pub const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
/// The first check after the helper starts (not right at sign-in).
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(60);
/// A PowerShell run that takes longer is stopped.
#[cfg_attr(not(windows), allow(dead_code))]
const RUN_LIMIT: Duration = Duration::from_secs(90);

/// SSD wear (% of the rated life used) that means "replace it".
pub const WEAR_REPLACE: u8 = 95;
/// SSD wear that means "keep an eye on it".
pub const WEAR_WATCH: u8 = 80;
/// Wear running out within this many months (at the pace seen) = Watch.
pub const PACE_MONTHS: f64 = 6.0;
/// This many errors the disk could not correct, steady, are not a problem:
/// Crucial MX500 SSDs (and others) are known to report 0 ↔ 1 now and then
/// while healthy, and one old error says nothing on its own.
pub const ERRORS_IGNORED: u64 = 1;
/// Errors that rose within this many days count as rising.
const RISING_DAYS: u64 = 30;
/// History kept per disk.
pub const KEEP_DAYS: u64 = 180;
const DAY: u64 = 86_400;

/// What Windows says about a disk as a whole.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Healthy,
    Warning,
    Unhealthy,
    #[default]
    Unknown,
}

/// One physical disk as the helper saw it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PhysicalDisk {
    /// "Samsung SSD 980 1TB".
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub serial: String,
    /// "SSD", "HDD" or "" (not known).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub media: String,
    /// "NVMe", "SATA", "USB", "RAID"…
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub bus: String,
    /// Bytes.
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub health: Health,
    /// Bad states Windows reports besides "OK" ("Predictive Failure", "Degraded"…).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status: Vec<String>,
    /// Drive letters on it: "C:", "D:".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    /// SSDs: % of the rated life used (100 = used up; may go beyond).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wear: Option<u8>,
    /// °C now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp: Option<u16>,
    /// °C the disk is made for at most (0 / missing: not told).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_max: Option<u16>,
    /// Hours it has been running in its life.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hours: Option<u64>,
    /// Read errors the disk could not correct, in its life.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_errors: Option<u64>,
    /// Write errors the disk could not correct, in its life.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_errors: Option<u64>,
}

impl PhysicalDisk {
    /// Same disk in every reading: its serial number, else model and size.
    pub fn key(&self) -> String {
        if self.serial.is_empty() {
            format!("{}|{}", self.model, self.size)
        } else {
            self.serial.clone()
        }
    }

    /// Errors it could not correct, reads and writes together.
    pub fn errors(&self) -> Option<u64> {
        match (self.read_errors, self.write_errors) {
            (None, None) => None,
            (r, w) => Some(r.unwrap_or(0) + w.unwrap_or(0)),
        }
    }

    /// "NVMe SSD", "SATA HDD", "USB", "disk".
    pub fn kind(&self) -> String {
        let k = [self.bus.as_str(), self.media.as_str()]
            .iter()
            .filter(|s| !s.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        if k.is_empty() { "disk".into() } else { k }
    }

    fn is_ssd(&self) -> bool {
        self.media == "SSD" || self.bus == "NVMe"
    }

    /// Hotter than this (°C) is too hot.
    pub fn temp_limit(&self) -> u16 {
        match self.temp_max.filter(|&m| m >= 40) {
            Some(m) => m,
            None if self.is_ssd() => 70,
            None => 55,
        }
    }

    /// Windows told anything at all about its health.
    fn known(&self) -> bool {
        self.health != Health::Unknown
            || self.wear.is_some()
            || self.errors().is_some()
            || self.temp.is_some()
            || !self.status.is_empty()
    }
}

/// Overall verdict, worst last.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// No health data (RAID controller, USB case, older helper).
    #[default]
    Unknown,
    Ok,
    /// Worth watching; plan a replacement.
    Watch,
    /// Replace it soon, and keep backups now.
    Replace,
}

impl Level {
    pub fn label(self) -> &'static str {
        match self {
            Level::Unknown => "not known",
            Level::Ok => "healthy",
            Level::Watch => "watch",
            Level::Replace => "replace soon",
        }
    }
}

/// One day of one disk on the relay (for trends).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthPoint {
    /// When this day's point was started (seconds).
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wear: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<u64>,
}

/// A disk with its verdict.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiskView {
    #[serde(flatten)]
    pub disk: PhysicalDisk,
    pub level: Level,
    /// Why, in words (empty when healthy).
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// All disks of a computer, as shown everywhere.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DiskReport {
    /// When the helper last looked (seconds).
    pub checked: u64,
    /// The worst disk's level.
    pub level: Level,
    pub disks: Vec<DiskView>,
}

impl DiskReport {
    /// Disks that need attention, "Model: reason; reason" each.
    pub fn problems(&self) -> Vec<String> {
        self.disks
            .iter()
            .filter(|d| d.level >= Level::Watch)
            .map(|d| format!("{}: {}", d.disk.model, d.reasons.join("; ")))
            .collect()
    }
}

/// The verdict on one disk now, given its earlier days (oldest first).
pub fn assess(d: &PhysicalDisk, past: &[HealthPoint], now: u64) -> (Level, Vec<String>) {
    let mut replace = Vec::new();
    let mut watch = Vec::new();
    match d.health {
        Health::Unhealthy => replace.push("Windows reports it as unhealthy".to_string()),
        Health::Warning => watch.push("Windows reports a warning for it".to_string()),
        _ => {}
    }
    for s in &d.status {
        if s == "Predictive Failure" {
            replace.push("the disk itself predicts that it will fail (SMART)".into());
        } else {
            watch.push(format!("state: {s}"));
        }
    }
    if let Some(w) = d.wear.filter(|_| d.is_ssd()) {
        if w >= WEAR_REPLACE {
            replace.push(format!("{w}% of its rated life is used"));
        } else if w >= WEAR_WATCH {
            watch.push(format!("{w}% of its rated life is used"));
        } else if let Some(months) = months_left(w, past, now)
            && months < PACE_MONTHS
        {
            watch.push(format!(
                "{w}% of its rated life is used; at this pace the rest lasts about {}",
                months_text(months)
            ));
        }
    }
    if let Some(e) = d.errors().filter(|&e| e > ERRORS_IGNORED) {
        let since = now.saturating_sub(RISING_DAYS * DAY);
        let before = past
            .iter()
            .find(|p| p.at >= since && p.errors.is_some())
            .and_then(|p| Some((p.errors?, p.at)));
        // A count going back up to where it already was on an earlier day
        // (some disks flicker 0 ↔ 1) is not new errors. The relay's history
        // already holds today's reading: that day doesn't count.
        let peak = past
            .iter()
            .filter(|p| p.at + DAY <= now)
            .filter_map(|p| p.errors)
            .max()
            .unwrap_or(0);
        match before {
            Some((b, at)) if e > b && e > peak => {
                let days = now.saturating_sub(at) / DAY;
                replace.push(format!(
                    "errors it could not correct are rising: from {b} to {e} in {}",
                    days_text(days)
                ))
            }
            _ => watch.push(format!("{e} errors it could not correct (not rising)")),
        }
    }
    if let Some(t) = d.temp
        && t >= d.temp_limit()
    {
        watch.push(format!("hot: {t} °C (limit {} °C)", d.temp_limit()));
    }
    if !replace.is_empty() {
        replace.extend(watch);
        (Level::Replace, replace)
    } else if !watch.is_empty() {
        (Level::Watch, watch)
    } else if d.known() {
        (Level::Ok, Vec::new())
    } else {
        (
            Level::Unknown,
            vec![
                "Windows gives no health data for this disk (RAID controller or USB case?)".into(),
            ],
        )
    }
}

/// Months until the wear reaches 100 % at the pace since the oldest point of
/// the last 90 days (at least 30 days back and 2 points of wear apart).
fn months_left(wear: u8, past: &[HealthPoint], now: u64) -> Option<f64> {
    let since = now.saturating_sub(90 * DAY);
    let first = past.iter().find(|p| p.at >= since && p.wear.is_some())?;
    let days = now.saturating_sub(first.at) as f64 / DAY as f64;
    let rose = wear.saturating_sub(first.wear?) as f64;
    if days < 30.0 || rose < 2.0 {
        return None;
    }
    let left = (100.0 - wear as f64).max(0.0);
    Some(left / (rose / days) / 30.0)
}

fn months_text(m: f64) -> String {
    if m < 1.0 {
        "less than a month".into()
    } else {
        format!(
            "{:.0} month{}",
            m.round(),
            if m.round() == 1.0 { "" } else { "s" }
        )
    }
}

fn days_text(d: u64) -> String {
    match d {
        0 => "less than a day".into(),
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

/// Disk size the way disks are sold: "240 GB", "1 TB", "1.5 TB".
pub fn size_text(bytes: u64) -> String {
    let (v, unit) = if bytes >= 1_000_000_000_000 {
        (bytes as f64 / 1e12, "TB")
    } else if bytes >= 1_000_000_000 {
        (bytes as f64 / 1e9, "GB")
    } else {
        (bytes as f64 / 1e6, "MB")
    };
    let s = if v >= 10.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    };
    format!("{} {unit}", s.trim_end_matches(".0"))
}

// ------------------------------------------------------------------ relay

/// The relay's disk readings (`<data>/disk-health.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiskStore {
    #[serde(default)]
    pub machines: BTreeMap<String, MachineDisks>,
}

/// One computer's newest reading and the history of its disks.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MachineDisks {
    pub checked: u64,
    pub disks: Vec<PhysicalDisk>,
    /// Per [`PhysicalDisk::key`], one point per day, oldest first.
    #[serde(default)]
    pub history: BTreeMap<String, Vec<HealthPoint>>,
}

impl DiskStore {
    /// A new reading from a computer's helper.
    pub fn record(&mut self, machine: &str, disks: Vec<PhysicalDisk>, now: u64) {
        let m = self.machines.entry(machine.to_string()).or_default();
        for d in &disks {
            let h = m.history.entry(d.key()).or_default();
            let point = HealthPoint {
                at: now,
                wear: d.wear,
                errors: d.errors(),
            };
            match h.last_mut() {
                // Still the same day: newest values, the day keeps its start.
                Some(last) if now.saturating_sub(last.at) < DAY => {
                    *last = HealthPoint {
                        at: last.at,
                        ..point
                    };
                }
                _ => h.push(point),
            }
        }
        let keep_from = now.saturating_sub(KEEP_DAYS * DAY);
        m.history.retain(|_, h| {
            h.retain(|p| p.at >= keep_from);
            !h.is_empty()
        });
        m.checked = now;
        m.disks = disks;
    }

    /// A removed computer.
    pub fn forget(&mut self, machine: &str) {
        self.machines.remove(machine);
    }

    /// What to show for a computer (`None`: never reported).
    pub fn report(&self, machine: &str, now: u64) -> Option<DiskReport> {
        let m = self.machines.get(machine)?;
        let disks: Vec<DiskView> = m
            .disks
            .iter()
            .map(|d| {
                let past = m
                    .history
                    .get(&d.key())
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let (level, reasons) = assess(d, past, now);
                DiskView {
                    disk: d.clone(),
                    level,
                    reasons,
                }
            })
            .collect();
        let level = disks.iter().map(|d| d.level).max().unwrap_or_default();
        Some(DiskReport {
            checked: m.checked,
            level,
            disks,
        })
    }
}

// ------------------------------------------------------------------ helper

/// The helper's disk checks, on their own thread for its whole life.
#[derive(Clone, Default)]
pub struct Watch {
    /// Reading number (0: none yet) and the disks.
    latest: std::sync::Arc<std::sync::Mutex<(u64, Vec<PhysicalDisk>)>>,
}

impl Watch {
    /// Start checking (the demo helper reports [`demo_disks`] at once).
    pub fn start(demo: bool) -> Watch {
        let w = Watch::default();
        if !demo && !cfg!(windows) {
            return w; // nothing to read here yet
        }
        let latest = w.latest.clone();
        let spawned = std::thread::Builder::new()
            .name("disk-health".into())
            .spawn(move || {
                if !demo {
                    std::thread::sleep(FIRST_CHECK_AFTER);
                }
                loop {
                    let disks = if demo { Some(demo_disks()) } else { read() };
                    match disks {
                        Some(d) => {
                            let mut l = latest.lock().unwrap();
                            *l = (l.0 + 1, d);
                        }
                        None => log::warn!("could not read the disks' health"),
                    }
                    std::thread::sleep(CHECK_EVERY);
                }
            });
        if let Err(e) = spawned {
            log::warn!("disk health checks not started: {e}");
        }
        w
    }

    /// The newest reading, if newer than reading number `sent`.
    pub fn newer_than(&self, sent: u64) -> Option<(u64, Vec<PhysicalDisk>)> {
        let l = self.latest.lock().unwrap();
        (l.0 != 0 && l.0 != sent).then(|| l.clone())
    }
}

/// Made-up disks for the demo helper and tests: a healthy NVMe SSD and a hard
/// disk with a few errors it could not correct.
pub fn demo_disks() -> Vec<PhysicalDisk> {
    const G: u64 = 1_000_000_000;
    vec![
        PhysicalDisk {
            model: "Samsung SSD 980 PRO 1TB".into(),
            serial: "S5GXNF0R123456".into(),
            media: "SSD".into(),
            bus: "NVMe".into(),
            size: 1000 * G,
            health: Health::Healthy,
            volumes: vec!["C:".into()],
            wear: Some(7),
            temp: Some(41),
            temp_max: Some(82),
            hours: Some(3120),
            read_errors: Some(0),
            write_errors: Some(0),
            ..Default::default()
        },
        PhysicalDisk {
            model: "WDC WD10EZEX-08WN4A0".into(),
            serial: "WD-WCC6Y1234567".into(),
            media: "HDD".into(),
            bus: "SATA".into(),
            size: 1000 * G,
            health: Health::Healthy,
            volumes: vec!["D:".into()],
            temp: Some(38),
            hours: Some(41_250),
            read_errors: Some(3),
            write_errors: Some(0),
            ..Default::default()
        },
    ]
}

/// What the helper runs in PowerShell (as SYSTEM): one JSON array, one
/// object per physical disk, plain numbers only (Windows PowerShell 5.1
/// writes enums as numbers anyway).
pub const SCRIPT: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$ns = 'root\Microsoft\Windows\Storage'
$parts = @(Get-CimInstance -Namespace $ns -ClassName MSFT_Partition)
$out = @(foreach ($d in @(Get-CimInstance -Namespace $ns -ClassName MSFT_PhysicalDisk)) {
  $r = Get-CimAssociatedInstance -InputObject $d -ResultClassName MSFT_StorageReliabilityCounter | Select-Object -First 1
  $n = [string]$d.DeviceId
  [pscustomobject]@{
    model = [string]$d.FriendlyName
    serial = ([string]$d.SerialNumber).Trim()
    media = [int]$d.MediaType
    bus = [int]$d.BusType
    size = [uint64]$d.Size
    health = [int]$d.HealthStatus
    status = @($d.OperationalStatus | ForEach-Object { [int]$_ })
    letters = @($parts | Where-Object { [string]$_.DiskNumber -eq $n -and [int]$_.DriveLetter -gt 0 } | ForEach-Object { [string]$_.DriveLetter })
    wear = $r.Wear
    temp = $r.Temperature
    temp_max = $r.TemperatureMax
    hours = $r.PowerOnHours
    read_errors = $r.ReadErrorsUncorrected
    write_errors = $r.WriteErrorsUncorrected
  }
})
ConvertTo-Json -InputObject $out -Compress -Depth 3"#;

/// Asks Windows ([`SCRIPT`]); `None` when PowerShell did not answer.
#[cfg(windows)]
pub fn read() -> Option<Vec<PhysicalDisk>> {
    use std::io::Read;
    use std::os::windows::process::CommandExt;
    let ps = std::env::var_os("SystemRoot")
        .map(|r| {
            std::path::PathBuf::from(r).join(r"System32\WindowsPowerShell\v1.0\powershell.exe")
        })
        .filter(|p| p.exists())
        .unwrap_or_else(|| "powershell.exe".into());
    let mut child = std::process::Command::new(ps)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ])
        .arg(crate::shell::powershell_encoded(SCRIPT))
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| log::warn!("disk health: PowerShell did not start: {e}"))
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < RUN_LIMIT => {
                std::thread::sleep(Duration::from_millis(200))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                log::warn!("disk health: PowerShell took too long");
                return None;
            }
        }
    }
    let out = reader.join().ok()?;
    let disks = parse_windows(&out);
    if disks.is_none() {
        log::warn!(
            "disk health: PowerShell answered something unexpected: {}",
            out.chars().take(300).collect::<String>()
        );
    }
    disks
}

#[cfg(not(windows))]
pub fn read() -> Option<Vec<PhysicalDisk>> {
    None
}

/// [`SCRIPT`]'s answer → disks (file-backed virtual disks left out).
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_windows(json: &str) -> Option<Vec<PhysicalDisk>> {
    use serde_json::Value;
    let v: Value = serde_json::from_str(json.trim().trim_start_matches('\u{feff}')).ok()?;
    let list = match v {
        Value::Array(a) => a,
        Value::Object(_) => vec![v],
        Value::Null => Vec::new(),
        _ => return None,
    };
    // One or many: PowerShell may write a single value without the array.
    let many = |v: &Value| -> Vec<Value> {
        match v {
            Value::Array(a) => a.clone(),
            Value::Null => Vec::new(),
            other => vec![other.clone()],
        }
    };
    let num = |v: &Value| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0);
    let text = |v: &Value| v.as_str().unwrap_or("").trim().to_string();
    let mut out = Vec::new();
    for d in &list {
        let bus = num(&d["bus"]).unwrap_or(0.0) as u32;
        if bus == 15 {
            continue; // a VHD file
        }
        let media = match num(&d["media"]).unwrap_or(0.0) as u32 {
            3 => "HDD",
            4 => "SSD",
            5 => "SCM",
            _ => "",
        };
        let health = match num(&d["health"]).map(|n| n as u32) {
            Some(0) => Health::Healthy,
            Some(1) => Health::Warning,
            Some(2) => Health::Unhealthy,
            _ => Health::Unknown,
        };
        let status = many(&d["status"])
            .iter()
            .filter_map(num)
            .filter_map(|n| bad_state(n as u32))
            .map(String::from)
            .collect();
        let mut volumes: Vec<String> = many(&d["letters"])
            .iter()
            .map(text)
            .filter(|l| l.len() == 1)
            .map(|l| format!("{l}:"))
            .collect();
        volumes.sort();
        let disk = PhysicalDisk {
            model: Some(text(&d["model"]))
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "Disk".into()),
            serial: text(&d["serial"]),
            media: media.into(),
            bus: bus_name(bus).into(),
            size: num(&d["size"]).unwrap_or(0.0) as u64,
            health,
            status,
            volumes,
            wear: num(&d["wear"])
                .map(|w| w.min(255.0) as u8)
                .filter(|_| media == "SSD" || bus == 17),
            temp: num(&d["temp"]).filter(|&t| t > 0.0).map(|t| t as u16),
            temp_max: num(&d["temp_max"]).filter(|&t| t > 0.0).map(|t| t as u16),
            hours: num(&d["hours"]).filter(|&h| h > 0.0).map(|h| h as u64),
            read_errors: num(&d["read_errors"]).map(|e| e as u64),
            write_errors: num(&d["write_errors"]).map(|e| e as u64),
        };
        out.push(disk);
    }
    Some(out)
}

/// `MSFT_PhysicalDisk.BusType` in words.
fn bus_name(n: u32) -> &'static str {
    match n {
        1 => "SCSI",
        2 => "ATAPI",
        3 => "ATA",
        4 => "FireWire",
        5 => "SSA",
        6 => "Fibre Channel",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        16 => "Storage Spaces",
        17 => "NVMe",
        _ => "",
    }
}

/// `MSFT_PhysicalDisk.OperationalStatus` values worth telling ("OK",
/// "Online" and the like are not).
fn bad_state(n: u32) -> Option<&'static str> {
    Some(match n {
        3 => "Degraded",
        4 => "Stressed",
        5 => "Predictive Failure",
        6 => "Error",
        7 => "Non-Recoverable Error",
        12 => "No Contact",
        13 => "Lost Communication",
        16 => "Supporting Entity in Error",
        0xD012 => "Failed Media",
        0xD013 => "Split",
        0xD014 => "Stale Metadata",
        0xD015 => "IO Error",
        0xD016 => "Unrecognized Metadata",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ssd(wear: u8) -> PhysicalDisk {
        PhysicalDisk {
            model: "SSD".into(),
            serial: "S1".into(),
            media: "SSD".into(),
            bus: "NVMe".into(),
            health: Health::Healthy,
            wear: Some(wear),
            read_errors: Some(0),
            write_errors: Some(0),
            ..Default::default()
        }
    }

    #[test]
    fn reads_what_powershell_answers() {
        // Shapes Windows PowerShell 5.1 really writes: an array, nulls for a
        // disk without counters, single values not wrapped.
        let json = r#"[{"model":"Samsung SSD 980 1TB","serial":"S64ANS0T1234  ","media":4,"bus":17,"size":1000204886016,"health":0,
            "status":[2],"letters":["C","E"],"wear":3,"temp":44,"temp_max":0,"hours":2210,"read_errors":0,"write_errors":0},
            {"model":"WDC WD20EZRZ","serial":"WD-1","media":3,"bus":11,"size":2000398934016,"health":1,"status":[2,5],
            "letters":"D","wear":0,"temp":52,"temp_max":null,"hours":30000,"read_errors":12,"write_errors":null},
            {"model":"Msft Virtual Disk","serial":"","media":0,"bus":15,"size":1,"health":0,"status":[2],"letters":[]},
            {"model":"USB stick","serial":"","media":0,"bus":7,"size":16000000000,"health":5,"status":[53264],"letters":[],
            "wear":null,"temp":null,"temp_max":null,"hours":null,"read_errors":null,"write_errors":null}]"#;
        let d = parse_windows(json).unwrap();
        assert_eq!(d.len(), 3, "the VHD is left out");
        assert_eq!(d[0].kind(), "NVMe SSD");
        assert_eq!(d[0].serial, "S64ANS0T1234");
        assert_eq!(d[0].volumes, ["C:", "E:"]);
        assert_eq!(
            (d[0].wear, d[0].temp, d[0].temp_max, d[0].hours),
            (Some(3), Some(44), None, Some(2210))
        );
        assert!(d[0].status.is_empty(), "OK is not a bad state");
        assert_eq!(d[1].kind(), "SATA HDD");
        assert_eq!(d[1].health, Health::Warning);
        assert_eq!(d[1].status, ["Predictive Failure"]);
        assert_eq!(d[1].volumes, ["D:"]);
        assert_eq!(d[1].wear, None, "hard disks do not wear like SSDs");
        assert_eq!(d[1].errors(), Some(12));
        assert_eq!(d[2].health, Health::Unknown);
        assert_eq!(d[2].errors(), None);
        // One disk only: PowerShell may leave out the array.
        assert_eq!(
            parse_windows(r#"{"model":"X","bus":17,"media":4,"health":0}"#)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(parse_windows("\u{feff}[]").unwrap(), Vec::new());
        assert_eq!(parse_windows("Get-CimInstance : Access denied"), None);
    }

    #[test]
    fn judges_disks() {
        let now = 1_000 * DAY;
        assert_eq!(assess(&ssd(7), &[], now), (Level::Ok, vec![]));
        assert_eq!(assess(&ssd(85), &[], now).0, Level::Watch);
        let (l, why) = assess(&ssd(97), &[], now);
        assert_eq!(l, Level::Replace);
        assert_eq!(why, ["97% of its rated life is used"]);

        let mut d = ssd(5);
        d.health = Health::Unhealthy;
        assert_eq!(assess(&d, &[], now).0, Level::Replace);
        d.health = Health::Warning;
        assert_eq!(assess(&d, &[], now).0, Level::Watch);
        d.health = Health::Healthy;
        d.status = vec!["Predictive Failure".into()];
        assert_eq!(assess(&d, &[], now).0, Level::Replace);

        // Errors: some = watch; more than a few weeks ago = replace.
        let mut d = ssd(5);
        d.read_errors = Some(4);
        let (l, why) = assess(&d, &[], now);
        assert_eq!(l, Level::Watch);
        assert_eq!(why, ["4 errors it could not correct (not rising)"]);
        let past = [
            HealthPoint {
                at: now - 60 * DAY,
                errors: Some(0),
                ..Default::default()
            },
            HealthPoint {
                at: now - 10 * DAY,
                errors: Some(1),
                ..Default::default()
            },
        ];
        let (l, why) = assess(&d, &past, now);
        assert_eq!(l, Level::Replace);
        assert_eq!(
            why,
            ["errors it could not correct are rising: from 1 to 4 in 10 days"]
        );
        let steady = [HealthPoint {
            at: now - 10 * DAY,
            errors: Some(4),
            ..Default::default()
        }];
        assert_eq!(assess(&d, &steady, now).0, Level::Watch);

        // One error, or a count flickering 0 ↔ 1 (Crucial MX500): fine.
        let mut one = ssd(0);
        one.read_errors = Some(1);
        assert_eq!(assess(&one, &[], now), (Level::Ok, vec![]));
        let flicker = [0, 1, 0].map(|e| HealthPoint {
            at: now - (3 - e as u64) * DAY,
            errors: Some(e),
            ..Default::default()
        });
        assert_eq!(assess(&one, &flicker, now), (Level::Ok, vec![]));
        // Back up to a count seen before is not rising either.
        let mut two = ssd(0);
        two.read_errors = Some(2);
        let seen = [2, 0].map(|e| HealthPoint {
            at: now - (10 - e as u64) * DAY,
            errors: Some(e),
            ..Default::default()
        });
        assert_eq!(assess(&two, &seen, now).0, Level::Watch);
        let first = [0].map(|e| HealthPoint {
            at: now - 5 * DAY,
            errors: Some(e),
            ..Default::default()
        });
        assert_eq!(assess(&two, &first, now).0, Level::Replace);

        // Heat: the disk's own limit, else a sane one per kind.
        let mut hot = ssd(5);
        hot.temp = Some(72);
        assert_eq!(assess(&hot, &[], now).0, Level::Watch);
        hot.temp_max = Some(85);
        assert_eq!(assess(&hot, &[], now).0, Level::Ok);
        let hdd = PhysicalDisk {
            media: "HDD".into(),
            health: Health::Healthy,
            temp: Some(56),
            ..Default::default()
        };
        assert_eq!(assess(&hdd, &[], now).1, ["hot: 56 °C (limit 55 °C)"]);

        // Nothing known is not "healthy".
        assert_eq!(assess(&PhysicalDisk::default(), &[], now).0, Level::Unknown);
    }

    #[test]
    fn fast_wear_is_seen_months_ahead() {
        let now = 1_000 * DAY;
        // 40 → 60 % in 60 days: the remaining 40 % last 4 months.
        let past = [HealthPoint {
            at: now - 60 * DAY,
            wear: Some(40),
            ..Default::default()
        }];
        let (l, why) = assess(&ssd(60), &past, now);
        assert_eq!(l, Level::Watch);
        assert_eq!(
            why,
            ["60% of its rated life is used; at this pace the rest lasts about 4 months"]
        );
        // Slow wear, or too short a history, is fine.
        let slow = [HealthPoint {
            at: now - 60 * DAY,
            wear: Some(58),
            ..Default::default()
        }];
        assert_eq!(assess(&ssd(60), &slow, now).0, Level::Ok);
        let short = [HealthPoint {
            at: now - 10 * DAY,
            wear: Some(40),
            ..Default::default()
        }];
        assert_eq!(assess(&ssd(60), &short, now).0, Level::Ok);
    }

    #[test]
    fn relay_keeps_a_point_per_day_and_reports() {
        let mut s = DiskStore::default();
        let t0 = 1_000 * DAY;
        let mut d = ssd(10);
        d.read_errors = Some(0);
        s.record("pc", vec![d.clone()], t0);
        s.record("pc", vec![d.clone()], t0 + 6 * 3600);
        s.record("pc", vec![d.clone()], t0 + 18 * 3600);
        assert_eq!(
            s.machines["pc"].history["S1"].len(),
            1,
            "readings every 6 h make one point a day"
        );
        assert_eq!(
            s.machines["pc"].history["S1"][0].at, t0,
            "the day keeps its start"
        );
        s.record("pc", vec![d.clone()], t0 + DAY);
        assert_eq!(s.machines["pc"].history["S1"].len(), 2);

        // Errors appear and then grow: watch, then replace.
        d.read_errors = Some(2);
        s.record("pc", vec![d.clone()], t0 + 3 * DAY);
        let r = s.report("pc", t0 + 3 * DAY).unwrap();
        assert_eq!(r.level, Level::Replace, "0 → 2 within 30 days");
        assert_eq!(r.checked, t0 + 3 * DAY);
        assert_eq!(r.problems().len(), 1);
        assert!(s.report("other", t0).is_none());

        // Old days go; a removed computer is forgotten.
        s.record("pc", vec![d.clone()], t0 + (KEEP_DAYS + 2) * DAY);
        assert_eq!(
            s.machines["pc"].history["S1"].len(),
            2,
            "only the last {KEEP_DAYS} days"
        );
        s.forget("pc");
        assert!(s.machines.is_empty());
    }

    #[test]
    fn demo_disks_show_one_to_watch() {
        let mut s = DiskStore::default();
        s.record("demo", demo_disks(), 0);
        let r = s.report("demo", 0).unwrap();
        assert_eq!(r.level, Level::Watch);
        assert_eq!(r.disks[0].level, Level::Ok);
        assert_eq!(
            r.problems(),
            ["WDC WD10EZEX-08WN4A0: 3 errors it could not correct (not rising)"]
        );
    }

    #[test]
    fn sizes_read_like_on_the_box() {
        assert_eq!(size_text(1_000_204_886_016), "1 TB");
        assert_eq!(size_text(1_500_000_000_000), "1.5 TB");
        assert_eq!(size_text(240_057_409_536), "240 GB");
        assert_eq!(size_text(16_000_000_000), "16 GB");
    }

    #[test]
    fn levels_order_worst_last() {
        assert!(
            Level::Replace > Level::Watch && Level::Watch > Level::Ok && Level::Ok > Level::Unknown
        );
        assert_eq!(
            serde_json::to_string(&Level::Replace).unwrap(),
            "\"replace\""
        );
    }
}
