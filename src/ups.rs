//! **UPS battery health**: is the battery of the UPS a computer is plugged
//! into worn out, so it can be replaced before a power cut finds out.
//!
//! * Helper ([`Watch`]): every [`POLL`] reads every UPS connected over USB
//!   (the USB "Power Device" class every CyberPower, APC and Eaton desktop UPS
//!   speaks; Windows: `hid.dll` feature reports, [`win`]) → [`Ups`] →
//!   `AgentMsg::Ups` when something changed enough ([`changed_enough`]: power
//!   lost or back, a flag, the self-test result at once; charge, runtime and
//!   load in bigger steps, or every [`REFRESH`]). Linux: what NUT's `upsd`
//!   knows ([`nut`]: its USB driver holds the UPS). The demo
//!   helper reports [`demo_ups`].
//! * Reading ([`decode`], pure, tested with a fake device): the values NUT's
//!   `usbhid-ups` reads for CyberPower (`cps-hid.c`), by HID usage and the
//!   collection they sit in ([`Field`]). CyberPower's battery voltage,
//!   output voltage and battery date are known to be wrong or missing, so
//!   they are not read.
//! * Relay ([`UpsStore`], `<data>/ups.json`): the newest reading per computer,
//!   per UPS the day it was first seen, one [`RuntimePoint`] per day (runtime
//!   at full charge on mains, with the load: the battery's capacity trend),
//!   and the power cuts ([`Outage`]). [`UpsStore::report`] → [`UpsReport`] =
//!   `MachineView.ups` (administrators only: app list icon + details card, web
//!   admin, MCP `list_computers`).
//! * Self-test on request (administrators: app UPS card "Run self-test",
//!   `POST /api/machines/{id}/ups-test`, MCP `ups_self_test`): relay →
//!   `AgentMsg::UpsTest` → [`Watch::start_test`] ([`may_start_test`]: a UPS,
//!   on mains, nothing running; Windows writes "quick test" (1) into the
//!   `Test` feature, keeping the rest of that report as the UPS gave it and
//!   refusing when the report also holds a shutdown/startup delay) →
//!   `AgentMsg::UpsTestDone`. The result comes with the next readings
//!   (running now → passed / failed). The demo helper's test passes after
//!   [`DEMO_TEST`].
//! * Judging ([`assess`]): [`Level::Replace`] when the UPS itself asks for a
//!   new battery, the battery failed the UPS's self-test, or runtime at full
//!   charge fell to ≤ [`RUNTIME_REPLACE`] of what it was at a similar load;
//!   [`Level::Watch`] for a self-test warning, a runtime fall to ≤
//!   [`RUNTIME_WATCH`], very short runtime at full charge, [`AGE_WATCH_YEARS`]
//!   years in use, or overload. Apart from that, [`shutdown_warning`]: the
//!   computer (Windows power plan) shuts down on battery only below
//!   [`SHUTDOWN_AT_LEAST`] % or never. The UPS knows best after a self-test: a UPS
//!   that never ran one is "healthy" only as far as it can tell.

use crate::disk_health::Level;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

/// How often the helper reads the UPS.
pub const POLL: Duration = Duration::from_secs(15);
/// A reading is sent at least this often while something changed a little.
pub const REFRESH: Duration = Duration::from_secs(10 * 60);
/// Runtime at full charge down to this share of the earlier one = Replace.
pub const RUNTIME_REPLACE: f64 = 0.5;
/// … down to this share = Watch.
pub const RUNTIME_WATCH: f64 = 0.7;
/// The computer should shut down on battery with at least this % left: an
/// old battery's charge falls fast near the end, and a lower limit leaves
/// too little for a clean shutdown ([`shutdown_warning`]).
pub const SHUTDOWN_AT_LEAST: u8 = 60;
/// Less runtime than this at full charge (and a light load) = Watch.
pub const SHORT_RUNTIME_SECS: u32 = 180;
/// UPS batteries last 3–5 years.
pub const AGE_WATCH_YEARS: f64 = 3.0;
/// After a self-test starts the UPS is read every [`FAST_POLL`] for this
/// long, so a test of ~10 s is seen running and its result comes at once.
pub const FAST_FOR: Duration = Duration::from_secs(90);
pub const FAST_POLL: Duration = Duration::from_secs(2);
/// How long the demo helper's self-test runs.
pub const DEMO_TEST: Duration = Duration::from_secs(3);
/// History kept per UPS.
pub const KEEP_DAYS: u64 = 400;
/// Power cuts counted in the report.
pub const OUTAGE_DAYS: u64 = 30;
const DAY: u64 = 86_400;
const YEAR: f64 = 365.25 * DAY as f64;

/// The UPS's own self-test result (HID `Test`: 1–7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestResult {
    Passed,
    Warning,
    Error,
    Aborted,
    InProgress,
    NotRun,
    Scheduled,
}

impl TestResult {
    pub fn from_hid(v: f64) -> Option<TestResult> {
        Some(match v as i64 {
            1 => TestResult::Passed,
            2 => TestResult::Warning,
            3 => TestResult::Error,
            4 => TestResult::Aborted,
            5 => TestResult::InProgress,
            6 => TestResult::NotRun,
            7 => TestResult::Scheduled,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            TestResult::Passed => "passed",
            TestResult::Warning => "passed with a warning",
            TestResult::Error => "failed",
            TestResult::Aborted => "aborted",
            TestResult::InProgress => "running now",
            TestResult::NotRun => "never run",
            TestResult::Scheduled => "scheduled",
        }
    }
}

/// One UPS as the helper read it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ups {
    /// "CP1500PFCLCD" (USB product name).
    pub model: String,
    /// "CyberPower", "APC"… (USB maker, cleaned up).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub maker: String,
    /// Empty when the UPS reports a placeholder ("000000000000", "CPS").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub serial: String,
    /// Mains power is gone: the computer runs on the battery.
    #[serde(default)]
    pub on_battery: bool,
    #[serde(default)]
    pub charging: bool,
    /// Battery charge %.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge: Option<u8>,
    /// Seconds the battery would last at the present load (the UPS's estimate).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<u32>,
    /// Load, % of what the UPS can carry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<u8>,
    /// Watts the UPS is rated for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watts: Option<u32>,
    /// Mains voltage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_volts: Option<f32>,
    /// °C (bigger models only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp: Option<f32>,
    /// The UPS says its battery must be replaced.
    #[serde(default)]
    pub replace_battery: bool,
    /// The battery is below the UPS's low limit.
    #[serde(default)]
    pub low_battery: bool,
    #[serde(default)]
    pub overload: bool,
    /// Result of the UPS's last self-test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<TestResult>,
    /// Battery % at which the computer shuts itself down (or hibernates)
    /// while it runs on this UPS: Windows' power plan, [`shutdown_level`].
    /// `Some(0)` = never; `None` = not known (Linux, hosts before this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_at: Option<u8>,
    /// The UPS is connected but not answering (NUT: `ERR DATA-STALE` /
    /// `DRIVER-NOT-CONNECTED`, usually a bad USB link): only who it is
    /// (and the last self-test) is known, nothing live ([`nut::not_answering`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_answer: bool,
}

/// What a UPS that isn't answering gets instead of a verdict on its battery.
pub const NO_ANSWER_WARNING: &str = "the UPS is not answering over USB, so its battery can't be checked: check its USB cable (a port on the computer itself, no hub); with NUT on Linux try `sudo systemctl restart nut-driver`";

impl Ups {
    /// Same UPS in every reading: its serial, else its model.
    pub fn key(&self) -> String {
        if self.serial.is_empty() {
            self.model.clone()
        } else {
            format!("{}|{}", self.model, self.serial)
        }
    }

    /// "CyberPower CP1500PFCLCD".
    pub fn name(&self) -> String {
        if self.maker.is_empty()
            || self
                .model
                .to_lowercase()
                .contains(&self.maker.to_lowercase())
        {
            self.model.clone()
        } else {
            format!("{} {}", self.maker, self.model)
        }
    }

    /// Full on mains: the runtime then says how much the battery holds.
    fn full_on_mains(&self) -> bool {
        !self.on_battery && self.charge.is_some_and(|c| c >= 98)
    }

    /// "64%, about 12 min left".
    pub fn charge_text(&self) -> String {
        let mut t = Vec::new();
        if let Some(c) = self.charge {
            t.push(format!("{c}%"));
        }
        if let Some(r) = self.runtime {
            t.push(format!("about {} left", minutes_text(r)));
        }
        t.join(", ")
    }
}

/// "12 min", "1 h 5 min", "40 s".
pub fn minutes_text(secs: u32) -> String {
    if secs < 60 {
        format!("{secs} s")
    } else if secs < 3600 {
        format!("{} min", (secs + 30) / 60)
    } else {
        let m = (secs + 30) / 60;
        if m.is_multiple_of(60) {
            format!("{} h", m / 60)
        } else {
            format!("{} h {} min", m / 60, m % 60)
        }
    }
}

/// "CPS" is what CyberPower calls itself over USB.
fn maker_name(s: &str) -> String {
    let s = s.trim();
    let l = s.to_lowercase();
    if l == "cps" || l.starts_with("cyber") || l.contains("cyber power") {
        "CyberPower".into()
    } else if l.starts_with("american power") || l == "apc" {
        "APC".into()
    } else {
        s.into()
    }
}

/// Serial numbers that say nothing.
fn real_serial(s: &str) -> String {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("cps") || s.chars().all(|c| c == '0' || c == ' ') {
        String::new()
    } else {
        s.into()
    }
}

// ------------------------------------------------------------------ reading

/// HID usage: page << 16 | id.
pub type Usage = u32;
const fn pd(id: u32) -> Usage {
    0x84 << 16 | id // Power Device page
}
const fn bs(id: u32) -> Usage {
    0x85 << 16 | id // Battery System page
}

pub const UPS: Usage = pd(0x04);
pub const POWER_SUMMARY: Usage = pd(0x24);
pub const PRESENT_STATUS: Usage = pd(0x02);
pub const INPUT: Usage = pd(0x1A);
pub const OUTPUT: Usage = pd(0x1C);
pub const BATTERY: Usage = pd(0x12);
pub const VOLTAGE: Usage = pd(0x30);
pub const PERCENT_LOAD: Usage = pd(0x35);
pub const TEMPERATURE: Usage = pd(0x36);
pub const CONFIG_ACTIVE_POWER: Usage = pd(0x44);
pub const TEST: Usage = pd(0x58);
pub const OVERLOAD: Usage = pd(0x65);
pub const BELOW_CAPACITY_LIMIT: Usage = bs(0x42);
pub const CHARGING: Usage = bs(0x44);
pub const DISCHARGING: Usage = bs(0x45);
pub const NEED_REPLACEMENT: Usage = bs(0x4B);
pub const REMAINING_CAPACITY: Usage = bs(0x66);
pub const RUN_TIME_TO_EMPTY: Usage = bs(0x68);
pub const AC_PRESENT: Usage = bs(0xD0);

/// A value to read: the collections it sits in (outermost first, not
/// necessarily every one between) and its own usage, last.
pub type Field = &'static [Usage];

/// Where each value is looked for, best first (NUT's CyberPower table, then
/// the places other makers use).
pub const CHARGE: &[Field] = &[
    &[POWER_SUMMARY, REMAINING_CAPACITY],
    &[BATTERY, REMAINING_CAPACITY],
];
pub const RUNTIME: &[Field] = &[
    &[POWER_SUMMARY, RUN_TIME_TO_EMPTY],
    &[BATTERY, RUN_TIME_TO_EMPTY],
];
pub const LOAD: &[Field] = &[&[OUTPUT, PERCENT_LOAD], &[POWER_SUMMARY, PERCENT_LOAD]];
pub const WATTS: &[Field] = &[&[OUTPUT, CONFIG_ACTIVE_POWER]];
pub const INPUT_VOLTS: &[Field] = &[&[INPUT, VOLTAGE]];
pub const TEMP: &[Field] = &[&[POWER_SUMMARY, TEMPERATURE], &[BATTERY, TEMPERATURE]];
pub const SELF_TEST: &[Field] = &[&[OUTPUT, TEST], &[BATTERY, TEST]];
pub const AC: &[Field] = &[
    &[POWER_SUMMARY, PRESENT_STATUS, AC_PRESENT],
    &[PRESENT_STATUS, AC_PRESENT],
];
pub const ON_BATTERY: &[Field] = &[
    &[POWER_SUMMARY, PRESENT_STATUS, DISCHARGING],
    &[PRESENT_STATUS, DISCHARGING],
];
pub const IS_CHARGING: &[Field] = &[
    &[POWER_SUMMARY, PRESENT_STATUS, CHARGING],
    &[PRESENT_STATUS, CHARGING],
];
pub const REPLACE: &[Field] = &[
    &[POWER_SUMMARY, PRESENT_STATUS, NEED_REPLACEMENT],
    &[PRESENT_STATUS, NEED_REPLACEMENT],
];
pub const LOW: &[Field] = &[
    &[POWER_SUMMARY, PRESENT_STATUS, BELOW_CAPACITY_LIMIT],
    &[PRESENT_STATUS, BELOW_CAPACITY_LIMIT],
];
pub const OVERLOADED: &[Field] = &[&[OUTPUT, OVERLOAD], &[PRESENT_STATUS, OVERLOAD]];

/// A UPS's values as the system gives them (feature reports, already in
/// their units: %, seconds, volts, watts, kelvin for temperature).
pub trait HidUps {
    /// The value at `field` ([`Field`]), `None` when the UPS has none there.
    fn value(&mut self, field: &[Usage]) -> Option<f64>;
}

/// Does a value with collections `chain` (outermost first) and usage
/// `usage` sit where `field` says? The field's collections must appear in
/// the chain in order (others may sit between).
pub fn field_matches(field: &[Usage], chain: &[Usage], usage: Usage) -> bool {
    let Some((&want, parents)) = field.split_last() else {
        return false;
    };
    if want != usage {
        return false;
    }
    let mut rest = chain.iter();
    parents.iter().all(|p| rest.any(|c| c == p))
}

/// HID unit (`Unit` item: system + exponents of length, mass, time…) and
/// unit exponent → factor from the raw value to SI (volts, watts, seconds,
/// kelvin). HID's "SI linear" system counts in centimetres and grams, so a
/// UPS reporting volts or watts (g·cm²/s³…) gives exponent 7 to mean "×1":
/// 10⁷ times the CGS factor 10⁻⁷. Taking the exponent alone made every
/// CyberPower "rated 4294967295 W" (810 × 10⁷, saturated).
pub fn hid_scale(units: u32, exp: u32) -> f64 {
    let signed = |n: u32| {
        let n = (n & 0xF) as i32;
        if n >= 8 { n - 16 } else { n }
    };
    let nibble = |i: u32| signed(units >> (4 * i));
    // System 1 = SI linear: length in cm (10⁻² m), mass in g (10⁻³ kg).
    let base = if units & 0xF == 1 {
        -2 * nibble(1) - 3 * nibble(2)
    } else {
        0
    };
    10f64.powi(signed(exp) + base)
}

/// No desktop or rack UPS is rated for more (a bad reading otherwise).
const MAX_WATTS: f64 = 100_000.0;

fn first(dev: &mut dyn HidUps, places: &[Field]) -> Option<f64> {
    places
        .iter()
        .find_map(|f| dev.value(f))
        .filter(|v| v.is_finite())
}

/// What a UPS reports → [`Ups`] (`None`: not a UPS that tells its charge,
/// runtime or power state).
pub fn decode(dev: &mut dyn HidUps, maker: &str, model: &str, serial: &str) -> Option<Ups> {
    let flag = |dev: &mut dyn HidUps, places: &[Field]| first(dev, places).map(|v| v != 0.0);
    let charge = first(dev, CHARGE).map(|c| c.clamp(0.0, 100.0) as u8);
    let runtime = first(dev, RUNTIME).filter(|&r| r >= 0.0).map(|r| r as u32);
    let ac = flag(dev, AC);
    let discharging = flag(dev, ON_BATTERY);
    if charge.is_none() && runtime.is_none() && ac.is_none() && discharging.is_none() {
        return None;
    }
    let on_battery = match ac {
        Some(ac) => !ac,
        None => discharging.unwrap_or(false),
    };
    let model = model.trim();
    Some(Ups {
        model: if model.is_empty() {
            "UPS".into()
        } else {
            model.into()
        },
        maker: maker_name(maker),
        serial: real_serial(serial),
        on_battery,
        charging: flag(dev, IS_CHARGING).unwrap_or(false),
        charge,
        runtime,
        load: first(dev, LOAD)
            .filter(|&l| l >= 0.0)
            .map(|l| l.min(255.0) as u8),
        watts: first(dev, WATTS)
            .filter(|&w| w > 0.0 && w <= MAX_WATTS)
            .map(|w| w as u32),
        input_volts: first(dev, INPUT_VOLTS)
            .filter(|v| (0.0..1000.0).contains(v))
            .map(|v| v as f32),
        temp: first(dev, TEMP)
            .map(|k| k - 273.15)
            .filter(|c| (-30.0..100.0).contains(c))
            .map(|c| c as f32),
        replace_battery: flag(dev, REPLACE).unwrap_or(false),
        low_battery: flag(dev, LOW).unwrap_or(false),
        overload: flag(dev, OVERLOADED).unwrap_or(false),
        test: first(dev, SELF_TEST).and_then(TestResult::from_hid),
        shutdown_at: None,
        no_answer: false,
    })
}

/// Is `new` worth telling the relay, after `old` was told?
pub fn changed_enough(old: &[Ups], new: &[Ups], since: Duration) -> bool {
    if old.len() != new.len() {
        return true;
    }
    old.iter().zip(new).any(|(a, b)| {
        let state = |u: &Ups| {
            (
                u.key(),
                u.on_battery,
                u.replace_battery,
                u.low_battery,
                u.overload,
                u.test,
                u.charging,
                u.shutdown_at,
                u.no_answer,
            )
        };
        if state(a) != state(b) {
            return true;
        }
        let differs = a != b;
        if b.on_battery {
            return differs; // every step while the battery runs down
        }
        let step = |x: Option<u32>, y: Option<u32>, by: u32| match (x, y) {
            (Some(x), Some(y)) => x.abs_diff(y) >= by,
            (x, y) => x.is_some() != y.is_some(),
        };
        let runtime_step = a.runtime.unwrap_or(0).max(b.runtime.unwrap_or(0)) / 5; // 20 %
        step(a.charge.map(u32::from), b.charge.map(u32::from), 5)
            || step(a.runtime, b.runtime, runtime_step.max(60))
            || step(a.load.map(u32::from), b.load.map(u32::from), 10)
            || (differs && since >= REFRESH)
    })
}

/// May a self-test start now, given the newest reading? It runs the
/// computer on the battery for ~10 s: never during a power cut, nor twice.
pub fn may_start_test(units: &[Ups]) -> Result<(), String> {
    let Some(u) = units.first() else {
        return Err("no UPS is connected to this computer over USB".into());
    };
    if units.iter().any(|u| u.on_battery) {
        return Err("the computer runs on battery now (power cut)".into());
    }
    if units.iter().any(|u| u.test == Some(TestResult::InProgress)) {
        return Err("a self-test is running already".into());
    }
    if u.low_battery || u.charge.is_some_and(|c| c < 50) {
        return Err("the battery is not charged enough for a test yet".into());
    }
    Ok(())
}

// ------------------------------------------------------------------ judging

/// A day's runtime at full charge on mains, with the load at the time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimePoint {
    pub at: u64,
    pub runtime: u32,
    pub load: u8,
}

/// A power cut seen by a UPS.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outage {
    pub start: u64,
    /// How long it ran on battery (as far as the helper saw).
    pub secs: u64,
    /// Lowest charge %.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lowest: Option<u8>,
}

/// What the relay keeps about one UPS.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsHistory {
    /// When Farlink first saw it (battery age at least this).
    pub first_seen: u64,
    /// One point per day, oldest first.
    #[serde(default)]
    pub days: Vec<RuntimePoint>,
    #[serde(default)]
    pub outages: Vec<Outage>,
    /// On battery since (now).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_battery_since: Option<u64>,
    /// Last reading on battery, and the lowest charge since the cut began.
    #[serde(default)]
    pub on_battery_last: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lowest: Option<u8>,
    /// When the self-test result last changed (≈ when the last test ran).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_at: Option<u64>,
}

/// Similar enough loads to compare runtimes.
fn similar_load(a: u8, b: u8) -> bool {
    let (a, b) = (a as f64, b as f64);
    (a - b).abs() <= (0.25 * a.max(b)).max(5.0)
}

/// Runtime at full charge now vs. the best one seen at a similar load at
/// least 30 days earlier: (now, then, share).
pub fn runtime_trend(days: &[RuntimePoint], now: u64) -> Option<(u32, u32, f64)> {
    let cur = days
        .last()
        .filter(|p| now.saturating_sub(p.at) <= 7 * DAY)?;
    let then = days
        .iter()
        .filter(|p| p.at + 30 * DAY <= cur.at && p.runtime >= 60 && similar_load(p.load, cur.load))
        .max_by_key(|p| p.runtime)?;
    Some((
        cur.runtime,
        then.runtime,
        cur.runtime as f64 / then.runtime as f64,
    ))
}

/// The verdict on a UPS's battery: level, reasons.
pub fn assess(u: &Ups, h: Option<&UpsHistory>, now: u64) -> (Level, Vec<String>) {
    if u.no_answer {
        // Nothing live to judge; `UpsView.warning` says why.
        return (Level::Unknown, Vec::new());
    }
    let mut replace = Vec::new();
    let mut watch = Vec::new();
    if u.replace_battery {
        replace.push("the UPS reports that its battery must be replaced".to_string());
    }
    match u.test {
        Some(TestResult::Error) => {
            replace.push("the battery failed the UPS's last self-test".into())
        }
        Some(TestResult::Warning) => watch.push("the UPS's last self-test gave a warning".into()),
        _ => {}
    }
    if let Some((cur, then, share)) = h.and_then(|h| runtime_trend(&h.days, now)) {
        let why = format!(
            "runtime at full charge fell from {} to {} at a similar load ({:.0}% left)",
            minutes_text(then),
            minutes_text(cur),
            share * 100.0
        );
        if share <= RUNTIME_REPLACE {
            replace.push(why);
        } else if share <= RUNTIME_WATCH {
            watch.push(why);
        }
    }
    if u.full_on_mains()
        && let Some(r) = u.runtime
        && r < SHORT_RUNTIME_SECS
        && u.load.is_some_and(|l| l <= 50)
    {
        watch.push(format!(
            "only {} of runtime at full charge with {}% load",
            minutes_text(r),
            u.load.unwrap_or(0)
        ));
    }
    if let Some(h) = h {
        let years = now.saturating_sub(h.first_seen) as f64 / YEAR;
        if years >= AGE_WATCH_YEARS {
            watch.push(format!(
                "in use for at least {years:.1} years (UPS batteries last 3–5)"
            ));
        }
    }
    if u.overload {
        watch.push(format!(
            "overloaded{}: too much is plugged into it",
            u.load.map(|l| format!(" ({l}% load)")).unwrap_or_default()
        ));
    }
    if !replace.is_empty() {
        replace.extend(watch);
        (Level::Replace, replace)
    } else if !watch.is_empty() {
        (Level::Watch, watch)
    } else if u.charge.is_some() || u.runtime.is_some() || u.test.is_some() {
        (Level::Ok, Vec::new())
    } else {
        (
            Level::Unknown,
            vec!["the UPS reports nothing about its battery".into()],
        )
    }
}

/// What Windows does when the battery reaches a level (power plan
/// "Low/Critical battery action", on battery).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatteryAction {
    Nothing,
    Sleep,
    Hibernate,
    ShutDown,
}

impl BatteryAction {
    /// The power plan's value (0–3).
    pub fn from_index(v: u32) -> BatteryAction {
        match v {
            1 => BatteryAction::Sleep,
            2 => BatteryAction::Hibernate,
            3 => BatteryAction::ShutDown,
            _ => BatteryAction::Nothing,
        }
    }
}

/// Battery % at which the computer shuts down or hibernates, from the power
/// plan's (level %, action) pairs ("low" and "critical"): the highest level
/// that does either, 0 = none does. Sleep doesn't count: a sleeping
/// computer keeps drawing from the battery and loses its work when it runs
/// out.
pub fn shutdown_level(rules: &[(u32, BatteryAction)]) -> u8 {
    rules
        .iter()
        .filter(|(_, a)| matches!(a, BatteryAction::Hibernate | BatteryAction::ShutDown))
        .map(|&(l, _)| l.min(100) as u8)
        .max()
        .unwrap_or(0)
}

/// A warning when the computer would run its UPS down too far before
/// shutting down (under [`SHUTDOWN_AT_LEAST`] %, or never).
pub fn shutdown_warning(u: &Ups) -> Option<String> {
    let at = u.shutdown_at?;
    let fix = format!(
        "set Windows' critical battery level to {SHUTDOWN_AT_LEAST}% or more, action Shut down (Power Options)"
    );
    if at == 0 {
        Some(format!(
            "the computer never shuts down on battery, it runs the UPS empty: {fix}"
        ))
    } else if at < SHUTDOWN_AT_LEAST {
        Some(format!(
            "the computer shuts down on battery only at {at}%: {fix}"
        ))
    } else {
        None
    }
}

/// Level in words, for a UPS battery.
pub fn level_label(l: Level) -> &'static str {
    match l {
        Level::Unknown => "not known",
        Level::Ok => "battery healthy",
        Level::Watch => "battery: watch",
        Level::Replace => "replace battery",
    }
}

/// A UPS with its verdict and history, as shown everywhere.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsView {
    #[serde(flatten)]
    pub ups: Ups,
    pub level: Level,
    #[serde(default)]
    pub reasons: Vec<String>,
    /// A setting to change on the computer ([`shutdown_warning`]): apart
    /// from the battery's health.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// When Farlink first saw it.
    #[serde(default)]
    pub first_seen: u64,
    /// Running on battery since (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_battery_since: Option<u64>,
    /// Power cuts in the last [`OUTAGE_DAYS`] days, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outages: Vec<Outage>,
    /// When the self-test result last changed (seen by Farlink).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_at: Option<u64>,
    /// Runtime at full charge: (now, at first, share), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_trend: Option<(u32, u32, f64)>,
}

impl UpsView {
    /// The level its marks are drawn in: at least Watch while a setting
    /// needs changing.
    pub fn shown_level(&self) -> Level {
        if self.warning.is_some() {
            self.level.max(Level::Watch)
        } else {
            self.level
        }
    }

    /// Its verdict in words: "not answering" or the battery's level.
    pub fn verdict(&self) -> &'static str {
        if self.ups.no_answer {
            "not answering"
        } else {
            level_label(self.level)
        }
    }
}

/// The UPSes of a computer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsReport {
    /// When the helper last sent a reading.
    pub checked: u64,
    /// The worst UPS's level.
    pub level: Level,
    pub units: Vec<UpsView>,
}

impl UpsReport {
    /// The first UPS (what the list icon shows).
    pub fn main(&self) -> Option<&UpsView> {
        self.units.iter().max_by_key(|u| u.shown_level())
    }

    /// Whether any UPS needs a look: its battery, or a setting.
    pub fn needs_look(&self) -> bool {
        self.units.iter().any(|u| u.shown_level() >= Level::Watch)
    }

    /// One line per UPS: "CyberPower CP1500PFCLCD: replace battery — why; why".
    pub fn summary(&self) -> Vec<String> {
        self.units
            .iter()
            .map(|u| {
                let mut s = format!("{}: {}", u.ups.name(), u.verdict());
                if u.ups.on_battery {
                    s.push_str(&format!(" · ON BATTERY ({})", u.ups.charge_text()));
                } else if let Some(c) = u.ups.charge {
                    s.push_str(&format!(" · {c}%"));
                }
                let why: Vec<&str> = u
                    .reasons
                    .iter()
                    .chain(&u.warning)
                    .map(String::as_str)
                    .collect();
                if !why.is_empty() {
                    s.push_str(&format!(" — {}", why.join("; ")));
                }
                s
            })
            .collect()
    }
}

// ------------------------------------------------------------------ relay

/// The relay's UPS readings (`<data>/ups.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpsStore {
    #[serde(default)]
    pub machines: BTreeMap<String, MachineUps>,
}

/// One computer's newest reading and the history of its UPSes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MachineUps {
    pub checked: u64,
    pub units: Vec<Ups>,
    /// Per [`Ups::key`].
    #[serde(default)]
    pub history: BTreeMap<String, UpsHistory>,
}

impl UpsStore {
    /// A reading from a computer's helper. `true` when it is worth saving
    /// (a new day, a power cut starting or ending, another state).
    pub fn record(&mut self, machine: &str, units: Vec<Ups>, now: u64) -> bool {
        if units.is_empty() && !self.machines.contains_key(machine) {
            return false; // no UPS, never had one
        }
        let m = self.machines.entry(machine.to_string()).or_default();
        let mut save = m.units.len() != units.len()
            || m.units.iter().zip(&units).any(|(a, b)| {
                let state = |u: &Ups| {
                    (
                        u.key(),
                        u.on_battery,
                        u.replace_battery,
                        u.test,
                        u.overload,
                        u.no_answer,
                    )
                };
                state(a) != state(b)
            });
        let before: BTreeMap<String, Option<TestResult>> =
            m.units.iter().map(|u| (u.key(), u.test)).collect();
        for u in &units {
            let h = m.history.entry(u.key()).or_insert_with(|| {
                save = true;
                UpsHistory {
                    first_seen: now,
                    ..Default::default()
                }
            });
            if u.no_answer {
                // Nothing known now: a power cut on the way stays open, no
                // runtime point, the self-test result kept.
                continue;
            }
            if before.get(&u.key()).is_some_and(|t| *t != u.test) {
                h.test_at = Some(now);
                save = true;
            }
            if u.on_battery {
                if h.on_battery_since.is_none() {
                    h.on_battery_since = Some(now);
                    h.lowest = u.charge;
                }
                h.on_battery_last = now;
                h.lowest = match (h.lowest, u.charge) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
            } else if let Some(start) = h.on_battery_since.take() {
                // Back on mains (or the computer went off on the way: the cut
                // counts until the last reading on battery).
                h.outages.push(Outage {
                    start,
                    secs: h.on_battery_last.saturating_sub(start) + POLL.as_secs(),
                    lowest: h.lowest.take(),
                });
                save = true;
            }
            if u.full_on_mains()
                && let (Some(runtime), Some(load)) = (u.runtime, u.load)
            {
                let point = RuntimePoint {
                    at: now,
                    runtime,
                    load,
                };
                match h.days.last_mut() {
                    Some(last) if now.saturating_sub(last.at) < DAY => {
                        *last = RuntimePoint {
                            at: last.at,
                            ..point
                        };
                    }
                    _ => {
                        h.days.push(point);
                        save = true;
                    }
                }
            }
        }
        let keep_from = now.saturating_sub(KEEP_DAYS * DAY);
        for h in m.history.values_mut() {
            h.days.retain(|p| p.at >= keep_from);
            h.outages.retain(|o| o.start >= keep_from);
        }
        m.checked = now;
        m.units = units;
        save
    }

    /// A removed computer.
    pub fn forget(&mut self, machine: &str) {
        self.machines.remove(machine);
    }

    /// What to show for a computer (`None`: no UPS connected).
    pub fn report(&self, machine: &str, now: u64) -> Option<UpsReport> {
        let m = self.machines.get(machine).filter(|m| !m.units.is_empty())?;
        let units: Vec<UpsView> = m
            .units
            .iter()
            .map(|u| {
                let h = m.history.get(&u.key());
                let (level, reasons) = assess(u, h, now);
                let since = now.saturating_sub(OUTAGE_DAYS * DAY);
                let mut outages: Vec<Outage> = h
                    .map(|h| {
                        h.outages
                            .iter()
                            .filter(|o| o.start >= since)
                            .copied()
                            .collect()
                    })
                    .unwrap_or_default();
                outages.reverse();
                UpsView {
                    ups: u.clone(),
                    level,
                    reasons,
                    warning: if u.no_answer {
                        Some(NO_ANSWER_WARNING.to_string())
                    } else {
                        shutdown_warning(u)
                    },
                    first_seen: h.map_or(m.checked, |h| h.first_seen),
                    on_battery_since: h.and_then(|h| h.on_battery_since).filter(|_| u.on_battery),
                    outages,
                    test_at: h.and_then(|h| h.test_at),
                    runtime_trend: h.and_then(|h| runtime_trend(&h.days, now)),
                }
            })
            .collect();
        let level = units.iter().map(|u| u.level).max().unwrap_or_default();
        Some(UpsReport {
            checked: m.checked,
            level,
            units,
        })
    }
}

// ------------------------------------------------------------------ helper

/// The helper's UPS readings, on their own thread for its whole life.
#[derive(Clone, Default)]
pub struct Watch {
    /// Reading number (0: none yet) and the UPSes.
    latest: std::sync::Arc<std::sync::Mutex<(u64, Vec<Ups>)>>,
    /// Demo helper: when its self-test was started.
    demo_test: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// Read often until then (a self-test was started).
    fast_until: std::sync::Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    demo: bool,
}

impl Watch {
    /// Start reading (the demo helper reports [`demo_ups`]).
    pub fn start(demo: bool) -> Watch {
        let w = Watch {
            demo,
            ..Default::default()
        };
        if !demo && !cfg!(any(windows, target_os = "linux")) {
            return w;
        }
        let latest = w.latest.clone();
        let demo_test = w.demo_test.clone();
        let fast_until = w.fast_until.clone();
        let poll = if demo {
            Duration::from_millis(500)
        } else {
            POLL
        };
        let spawned = std::thread::Builder::new()
            .name("ups".into())
            .spawn(move || {
                let mut told: Vec<Ups> = Vec::new();
                let mut told_at = std::time::Instant::now();
                let mut first = true;
                loop {
                    let units = if demo {
                        let started = *demo_test.lock().unwrap();
                        vec![demo_reading(started.map(|t| t.elapsed()))]
                    } else {
                        read()
                    };
                    if first || changed_enough(&told, &units, told_at.elapsed()) {
                        if units.len() != told.len() {
                            log::info!(
                                "UPS: {}",
                                if units.is_empty() {
                                    "none connected".to_string()
                                } else {
                                    units.iter().map(Ups::name).collect::<Vec<_>>().join(", ")
                                }
                            );
                        }
                        let mut l = latest.lock().unwrap();
                        *l = (l.0 + 1, units.clone());
                        told = units;
                        told_at = std::time::Instant::now();
                        first = false;
                    }
                    // Short naps, so a self-test started meanwhile is
                    // followed closely at once.
                    let slept = std::time::Instant::now();
                    loop {
                        let fast = fast_until
                            .lock()
                            .unwrap()
                            .is_some_and(|t| t > std::time::Instant::now());
                        let gap = if fast { poll.min(FAST_POLL) } else { poll };
                        if slept.elapsed() >= gap {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(250).min(gap));
                    }
                }
            });
        if let Err(e) = spawned {
            log::warn!("UPS readings not started: {e}");
        }
        w
    }

    /// The newest reading, if newer than reading number `sent`.
    pub fn newer_than(&self, sent: u64) -> Option<(u64, Vec<Ups>)> {
        let l = self.latest.lock().unwrap();
        (l.0 != 0 && l.0 != sent).then(|| l.clone())
    }

    /// Start the UPS's quick self-test (blocking: run it off the async
    /// runtime). `Err` says why not.
    pub fn start_test(&self) -> Result<(), String> {
        let units = self.latest.lock().unwrap().1.clone();
        may_start_test(&units)?;
        *self.fast_until.lock().unwrap() = Some(std::time::Instant::now() + FAST_FOR);
        if self.demo {
            *self.demo_test.lock().unwrap() = Some(std::time::Instant::now());
            log::info!("demo: UPS self-test started");
            return Ok(());
        }
        start_quick_test()
    }
}

/// The demo UPS, `since` its self-test started (if it did).
fn demo_reading(since: Option<Duration>) -> Ups {
    let mut u = demo_ups();
    match since {
        Some(t) if t < DEMO_TEST => u.test = Some(TestResult::InProgress),
        _ => {}
    }
    u
}

#[cfg(windows)]
fn start_quick_test() -> Result<(), String> {
    win::start_quick_test()
}

#[cfg(not(windows))]
fn start_quick_test() -> Result<(), String> {
    Err(
        "starting a UPS self-test from Farlink works on Windows only for now \
         (Linux: NUT's `upscmd <ups> test.battery.start.quick`)"
            .into(),
    )
}

/// A made-up CyberPower for the demo helper and tests: on mains, full,
/// self-test passed.
pub fn demo_ups() -> Ups {
    Ups {
        model: "CP1500PFCLCD".into(),
        maker: "CyberPower".into(),
        on_battery: false,
        charge: Some(100),
        runtime: Some(1530),
        load: Some(25),
        watts: Some(900),
        input_volts: Some(121.0),
        test: Some(TestResult::Passed),
        shutdown_at: Some(SHUTDOWN_AT_LEAST),
        ..Default::default()
    }
}

/// Every UPS connected to this computer over USB.
#[cfg(windows)]
pub fn read() -> Vec<Ups> {
    win::read_all()
}

/// Linux: what NUT's `upsd` on this computer knows ([`nut`]). NUT's USB
/// driver claims the UPS for itself, so asking it is the only way while it
/// runs; without NUT no UPS is seen.
#[cfg(not(windows))]
pub fn read() -> Vec<Ups> {
    nut::read_all()
}

/// **NUT** (Network UPS Tools, `apt install nut`): its `upsd` answers a
/// plain-text protocol on TCP 3493 (localhost by default, no password to
/// read). `LIST UPS` → names, `LIST VAR <ups>` → variables
/// (`battery.charge`, `ups.status` "OL CHRG"…) → [`from_vars`] (pure).
pub mod nut {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpStream};

    pub const PORT: u16 = 3493;
    const TIMEOUT: Duration = Duration::from_secs(2);
    /// A list longer than this is not a UPS's.
    const MAX_LINES: usize = 2000;

    /// Every UPS the local `upsd` knows (none when NUT doesn't run).
    pub fn read_all() -> Vec<Ups> {
        static LAST: std::sync::Mutex<BTreeMap<String, Ups>> =
            std::sync::Mutex::new(BTreeMap::new());
        let upsmon = upsmon_running();
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        [
            SocketAddr::from(([127, 0, 0, 1], PORT)),
            SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, PORT)),
        ]
        .into_iter()
        .find_map(|a| read_from(a, upsmon, &mut last).ok())
        .unwrap_or_default()
    }

    /// `upsd`'s answer for a UPS whose driver has no data from it.
    fn is_not_answering(e: &std::io::Error) -> bool {
        let m = e.to_string();
        m.contains("ERR DATA-STALE") || m.contains("ERR DRIVER-NOT-CONNECTED")
    }

    /// A UPS `upsd` knows but has no data from: who it was at its last good
    /// reading (`last`), else its NUT description or name; nothing live.
    pub fn not_answering(last: Option<&Ups>, name: &str, desc: &str) -> Ups {
        match last {
            Some(u) => Ups {
                model: u.model.clone(),
                maker: u.maker.clone(),
                serial: u.serial.clone(),
                watts: u.watts,
                test: u.test,
                shutdown_at: u.shutdown_at,
                no_answer: true,
                ..Ups::default()
            },
            None => Ups {
                model: if desc.trim().is_empty() { name } else { desc.trim() }.to_string(),
                no_answer: true,
                ..Ups::default()
            },
        }
    }

    /// Every UPS the `upsd` at `addr` knows. One whose driver has no data
    /// (`ERR DATA-STALE`, `DRIVER-NOT-CONNECTED`) comes as
    /// [`not_answering`], named after its last good reading in `last` (per
    /// NUT name, updated here).
    pub fn read_from(
        addr: SocketAddr,
        upsmon: bool,
        last: &mut BTreeMap<String, Ups>,
    ) -> std::io::Result<Vec<Ups>> {
        let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut c = Client {
            r: BufReader::new(stream.try_clone()?),
            w: stream,
        };
        let names: Vec<(String, String)> = c
            .list("UPS")?
            .iter()
            .filter_map(|l| match words(l).as_slice() {
                [t, name, rest @ ..] if t == "UPS" => {
                    Some((name.clone(), rest.first().cloned().unwrap_or_default()))
                }
                _ => None,
            })
            .collect();
        last.retain(|n, _| names.iter().any(|(name, _)| name == n));
        let mut out = Vec::new();
        for (name, desc) in names {
            let lines = match c.list(&format!("VAR {name}")) {
                Ok(lines) => lines,
                Err(e) if is_not_answering(&e) => {
                    out.push(not_answering(last.get(&name), &name, &desc));
                    continue;
                }
                Err(_) => continue,
            };
            let vars: BTreeMap<String, String> = lines
                .iter()
                .filter_map(|l| match words(l).as_slice() {
                    [t, ups, var, value] if t == "VAR" && *ups == name => {
                        Some((var.clone(), value.clone()))
                    }
                    _ => None,
                })
                .collect();
            if let Some(u) = from_vars(&vars, upsmon) {
                last.insert(name, u.clone());
                out.push(u);
            }
        }
        let _ = c.w.write_all(b"LOGOUT\n");
        Ok(out)
    }

    struct Client {
        r: BufReader<TcpStream>,
        w: TcpStream,
    }

    impl Client {
        /// `LIST <what>` → the lines between `BEGIN LIST` and `END LIST`.
        fn list(&mut self, what: &str) -> std::io::Result<Vec<String>> {
            let bad = |m: String| std::io::Error::other(m);
            self.w.write_all(format!("LIST {what}\n").as_bytes())?;
            let begin = format!("BEGIN LIST {what}");
            let end = format!("END LIST {what}");
            let mut first = true;
            let mut out = Vec::new();
            loop {
                let mut line = String::new();
                if self.r.read_line(&mut line)? == 0 {
                    return Err(bad("upsd closed the connection".into()));
                }
                let line = line.trim_end_matches(['\r', '\n']);
                if first {
                    if line != begin {
                        return Err(bad(format!("upsd: {line}")));
                    }
                    first = false;
                } else if line == end {
                    return Ok(out);
                } else if out.len() >= MAX_LINES {
                    return Err(bad("upsd: list too long".into()));
                } else {
                    out.push(line.to_string());
                }
            }
        }
    }

    /// A protocol line's words: spaces apart, `"…"` with `\"` and `\\`.
    pub fn words(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut chars = line.chars().peekable();
        loop {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            let Some(c) = chars.next() else { return out };
            let mut w = String::new();
            if c == '"' {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => w.extend(chars.next()),
                        c => w.push(c),
                    }
                }
            } else {
                w.push(c);
                while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                    w.push(c);
                }
            }
            out.push(w);
        }
    }

    /// `ups.test.result` → [`TestResult`] (NUT's own words: "Done and
    /// passed", "No test initiated"…).
    pub fn test_result(s: &str) -> Option<TestResult> {
        let s = s.to_lowercase();
        Some(if s.contains("no test") || s.contains("not run") {
            TestResult::NotRun
        } else if s.contains("progress") {
            TestResult::InProgress
        } else if s.contains("abort") {
            TestResult::Aborted
        } else if s.contains("warning") {
            TestResult::Warning
        } else if s.contains("error") || s.contains("fail") {
            TestResult::Error
        } else if s.contains("passed") {
            TestResult::Passed
        } else if s.contains("scheduled") {
            TestResult::Scheduled
        } else {
            return None;
        })
    }

    /// One UPS's variables → [`Ups`] (`None`: it tells neither charge,
    /// runtime nor status). `upsmon` = NUT's monitor runs here: it shuts the
    /// computer down on battery at the low-battery flag, which the driver
    /// raises at `battery.charge.low` → [`Ups::shutdown_at`]; without it
    /// nothing is known about shutting down.
    pub fn from_vars(vars: &BTreeMap<String, String>, upsmon: bool) -> Option<Ups> {
        let text = |names: &[&str]| {
            names
                .iter()
                .filter_map(|n| vars.get(*n))
                .map(|v| v.trim())
                .find(|v| !v.is_empty())
                .unwrap_or("")
                .to_string()
        };
        let num = |name: &str| {
            vars.get(name)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite())
        };
        let status = text(&["ups.status"]);
        let flags: Vec<&str> = status.split_whitespace().collect();
        let has = |f: &str| flags.contains(&f);
        let charge = num("battery.charge").map(|c| c.clamp(0.0, 100.0) as u8);
        let runtime = num("battery.runtime")
            .filter(|&r| r >= 0.0)
            .map(|r| r as u32);
        if charge.is_none() && runtime.is_none() && flags.is_empty() {
            return None;
        }
        Some(Ups {
            model: match text(&["device.model", "ups.model"]) {
                m if m.is_empty() => "UPS".into(),
                m => m,
            },
            maker: maker_name(&text(&["device.mfr", "ups.mfr"])),
            serial: real_serial(&text(&["device.serial", "ups.serial"])),
            on_battery: has("OB") || (has("DISCHRG") && !has("OL")),
            charging: has("CHRG"),
            charge,
            runtime,
            load: num("ups.load")
                .filter(|&l| l >= 0.0)
                .map(|l| l.min(255.0) as u8),
            watts: num("ups.realpower.nominal")
                .filter(|&w| w > 0.0 && w <= MAX_WATTS)
                .map(|w| w as u32),
            input_volts: num("input.voltage")
                .filter(|v| (0.0..1000.0).contains(v))
                .map(|v| v as f32),
            temp: num("ups.temperature")
                .or_else(|| num("battery.temperature"))
                .filter(|c| (-30.0..100.0).contains(c))
                .map(|c| c as f32),
            replace_battery: has("RB"),
            low_battery: has("LB"),
            overload: has("OVER"),
            test: test_result(&text(&["ups.test.result"])),
            shutdown_at: if upsmon {
                num("battery.charge.low").map(|c| c.clamp(0.0, 100.0) as u8)
            } else {
                None
            },
            no_answer: false,
        })
    }

    /// NUT's `upsmon` (the part that shuts the computer down) runs here.
    fn upsmon_running() -> bool {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return false;
        };
        dir.flatten().any(|e| {
            std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == "upsmon")
        })
    }
}

/// Windows: HID feature reports through `hid.dll` (Windows' own UPS
/// battery driver keeps working: both only read). Never run on real
/// Windows yet.
#[cfg(windows)]
mod win {
    use super::*;
    use std::collections::HashMap;
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows_sys::Win32::Devices::HumanInterfaceDevice::*;
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::Storage::FileSystem::*;

    /// One opened UPS.
    struct Device {
        handle: HANDLE,
        ppd: PHIDP_PREPARSED_DATA,
        report_len: usize,
        /// Per link collection: its usage and its parent's index.
        nodes: Vec<(Usage, u16)>,
        /// Feature reports read in this round, by report id.
        reports: HashMap<u8, Option<Vec<u8>>>,
    }

    impl Drop for Device {
        fn drop(&mut self) {
            unsafe {
                HidD_FreePreparsedData(self.ppd);
                CloseHandle(self.handle);
            }
        }
    }

    impl Device {
        /// Collections a value sits in, outermost first.
        fn chain(&self, mut link: u16) -> Vec<Usage> {
            let mut out = Vec::new();
            let mut guard = 0;
            while let Some(&(usage, parent)) = self.nodes.get(link as usize) {
                out.push(usage);
                if link == 0 || guard > 32 {
                    break;
                }
                link = parent;
                guard += 1;
            }
            out.reverse();
            out
        }

        fn report(&mut self, id: u8) -> Option<Vec<u8>> {
            if let Some(r) = self.reports.get(&id) {
                return r.clone();
            }
            // CyberPower refuses requests that come too fast (NUT #3808).
            std::thread::sleep(Duration::from_millis(5));
            let mut buf = vec![0u8; self.report_len.max(2)];
            buf[0] = id;
            let ok =
                unsafe { HidD_GetFeature(self.handle, buf.as_mut_ptr().cast(), buf.len() as u32) };
            let r = ok.then_some(buf);
            self.reports.insert(id, r.clone());
            r
        }

        fn string(
            &self,
            f: unsafe extern "system" fn(HANDLE, *mut core::ffi::c_void, u32) -> bool,
        ) -> String {
            let mut buf = [0u16; 128];
            let ok = unsafe { f(self.handle, buf.as_mut_ptr().cast(), (buf.len() * 2) as u32) };
            if !ok {
                return String::new();
            }
            let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..n]).trim().to_string()
        }
    }

    impl HidUps for Device {
        fn value(&mut self, field: &[Usage]) -> Option<f64> {
            let &usage = field.last()?;
            let (page, id) = ((usage >> 16) as u16, usage as u16);
            // Values first.
            let mut caps = vec![HIDP_VALUE_CAPS::default(); 16];
            let mut n = caps.len() as u16;
            let st = unsafe {
                HidP_GetSpecificValueCaps(
                    HidP_Feature,
                    page,
                    0,
                    id,
                    caps.as_mut_ptr(),
                    &mut n,
                    self.ppd,
                )
            };
            if st == HIDP_STATUS_SUCCESS {
                for c in caps.iter().take(n as usize) {
                    if !field_matches(field, &self.chain(c.LinkCollection), usage) {
                        continue;
                    }
                    let report = self.report(c.ReportID)?;
                    let mut raw = 0u32;
                    let st = unsafe {
                        HidP_GetUsageValue(
                            HidP_Feature,
                            page,
                            c.LinkCollection,
                            id,
                            &mut raw,
                            self.ppd,
                            report.as_ptr(),
                            report.len() as u32,
                        )
                    };
                    if st != HIDP_STATUS_SUCCESS {
                        continue;
                    }
                    let bits = c.BitSize.clamp(1, 32) as u32;
                    let mut v = raw as i64;
                    if c.LogicalMin < 0 && bits < 64 && v >= 1 << (bits - 1) {
                        v -= 1 << bits; // signed
                    }
                    return Some(v as f64 * hid_scale(c.Units, c.UnitsExp));
                }
            }
            // 1-bit flags are "buttons" to Windows.
            let mut caps = vec![HIDP_BUTTON_CAPS::default(); 16];
            let mut n = caps.len() as u16;
            let st = unsafe {
                HidP_GetSpecificButtonCaps(
                    HidP_Feature,
                    page,
                    0,
                    id,
                    caps.as_mut_ptr(),
                    &mut n,
                    self.ppd,
                )
            };
            if st != HIDP_STATUS_SUCCESS {
                return None;
            }
            for c in caps.iter().take(n as usize) {
                if !field_matches(field, &self.chain(c.LinkCollection), usage) {
                    continue;
                }
                let mut report = self.report(c.ReportID)?;
                let mut list = [0u16; 64];
                let mut len = list.len() as u32;
                let st = unsafe {
                    HidP_GetUsages(
                        HidP_Feature,
                        page,
                        c.LinkCollection,
                        list.as_mut_ptr(),
                        &mut len,
                        self.ppd,
                        report.as_mut_ptr(),
                        report.len() as u32,
                    )
                };
                if st == HIDP_STATUS_SUCCESS {
                    let on = list[..len as usize].contains(&id);
                    return Some(if on { 1.0 } else { 0.0 });
                }
            }
            None
        }
    }

    fn wide(s: &[u16]) -> Vec<u16> {
        let n = s.iter().position(|&c| c == 0).unwrap_or(s.len());
        let mut v = s[..n].to_vec();
        v.push(0);
        v
    }

    /// Paths of every HID device present.
    fn hid_paths() -> Vec<Vec<u16>> {
        let mut out = Vec::new();
        unsafe {
            let mut guid = std::mem::zeroed();
            HidD_GetHidGuid(&mut guid);
            let set = SetupDiGetClassDevsW(
                &guid,
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            );
            if set as isize == -1 {
                return out;
            }
            for i in 0.. {
                let mut data: SP_DEVICE_INTERFACE_DATA = std::mem::zeroed();
                data.cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
                if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, i, &mut data) == 0 {
                    break;
                }
                let mut need = 0u32;
                SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &data,
                    std::ptr::null_mut(),
                    0,
                    &mut need,
                    std::ptr::null_mut(),
                );
                if need < 8 {
                    continue;
                }
                // u32-aligned buffer: cbSize, then the path.
                let mut buf = vec![0u32; (need as usize).div_ceil(4) + 1];
                let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
                (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
                if SetupDiGetDeviceInterfaceDetailW(
                    set,
                    &data,
                    detail,
                    need,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ) == 0
                {
                    continue;
                }
                let path = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
                let len = (need as usize - 4) / 2;
                out.push(wide(std::slice::from_raw_parts(path, len)));
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        out
    }

    /// Opens a HID device if it is a UPS (top collection on the Power Device
    /// or Battery System page).
    fn open(path: &[u16]) -> Option<Device> {
        unsafe {
            let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
            let mut handle = INVALID_HANDLE_VALUE;
            for access in [GENERIC_READ | GENERIC_WRITE, 0] {
                handle = CreateFileW(
                    path.as_ptr(),
                    access,
                    share,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    0,
                    std::ptr::null_mut(),
                );
                if handle != INVALID_HANDLE_VALUE {
                    break;
                }
            }
            if handle == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut ppd: PHIDP_PREPARSED_DATA = 0;
            if !HidD_GetPreparsedData(handle, &mut ppd) {
                CloseHandle(handle);
                return None;
            }
            let mut dev = Device {
                handle,
                ppd,
                report_len: 0,
                nodes: Vec::new(),
                reports: HashMap::new(),
            };
            let mut caps: HIDP_CAPS = std::mem::zeroed();
            if HidP_GetCaps(ppd, &mut caps) != HIDP_STATUS_SUCCESS
                || !(caps.UsagePage == 0x84 || caps.UsagePage == 0x85)
                || caps.FeatureReportByteLength == 0
            {
                return None; // not a UPS (dropping closes it)
            }
            dev.report_len = caps.FeatureReportByteLength as usize;
            let mut nodes = vec![
                HIDP_LINK_COLLECTION_NODE::default();
                caps.NumberLinkCollectionNodes.max(1) as usize
            ];
            let mut n = nodes.len() as u32;
            if HidP_GetLinkCollectionNodes(nodes.as_mut_ptr(), &mut n, ppd) == HIDP_STATUS_SUCCESS {
                dev.nodes = nodes[..n as usize]
                    .iter()
                    .map(|c| {
                        (
                            (c.LinkUsagePage as u32) << 16 | c.LinkUsage as u32,
                            c.Parent,
                        )
                    })
                    .collect();
            }
            Some(dev)
        }
    }

    /// Delays that must never be written back by accident (a 0 there
    /// would switch the UPS's outlets off).
    const DELAYS: [Usage; 3] = [pd(0x55), pd(0x56), pd(0x57)];

    impl Device {
        /// Writes 1 (quick test) into the Test feature, keeping the rest of
        /// its report as the UPS gave it.
        fn quick_test(&mut self) -> Result<(), String> {
            let (page, id) = ((TEST >> 16) as u16, TEST as u16);
            let mut caps = vec![HIDP_VALUE_CAPS::default(); 16];
            let mut n = caps.len() as u16;
            let st = unsafe {
                HidP_GetSpecificValueCaps(
                    HidP_Feature,
                    page,
                    0,
                    id,
                    caps.as_mut_ptr(),
                    &mut n,
                    self.ppd,
                )
            };
            if st != HIDP_STATUS_SUCCESS {
                return Err("this UPS has no self-test that can be started over USB".into());
            }
            let cap = caps
                .iter()
                .take(n as usize)
                .find(|c| {
                    SELF_TEST
                        .iter()
                        .any(|f| field_matches(f, &self.chain(c.LinkCollection), TEST))
                })
                .copied()
                .ok_or("this UPS has no self-test that can be started over USB")?;
            // Nothing else risky in the same report.
            let mut all = vec![HIDP_VALUE_CAPS::default(); 256];
            let mut n = all.len() as u16;
            if unsafe { HidP_GetValueCaps(HidP_Feature, all.as_mut_ptr(), &mut n, self.ppd) }
                == HIDP_STATUS_SUCCESS
                && all.iter().take(n as usize).any(|c| {
                    let usage =
                        (c.UsagePage as u32) << 16 | unsafe { c.Anonymous.NotRange.Usage } as u32;
                    c.ReportID == cap.ReportID && !c.IsRange && DELAYS.contains(&usage)
                })
            {
                return Err("this UPS keeps its self-test next to its shutdown timer: not started, to be safe".into());
            }
            self.reports.clear();
            let mut report = self.report(cap.ReportID).ok_or("the UPS did not answer")?;
            let st = unsafe {
                HidP_SetUsageValue(
                    HidP_Feature,
                    page,
                    cap.LinkCollection,
                    id,
                    1,
                    self.ppd,
                    report.as_mut_ptr(),
                    report.len() as u32,
                )
            };
            if st != HIDP_STATUS_SUCCESS {
                return Err("could not prepare the self-test request".into());
            }
            if !unsafe { HidD_SetFeature(self.handle, report.as_ptr().cast(), report.len() as u32) }
            {
                return Err(format!(
                    "the UPS refused the self-test ({})",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    /// Quick self-test on the (first) UPS that can run one.
    pub fn start_quick_test() -> Result<(), String> {
        let mut why = "no UPS is connected to this computer over USB".to_string();
        for path in hid_paths() {
            let Some(mut dev) = open(&path) else { continue };
            match dev.quick_test() {
                Ok(()) => {
                    log::info!("UPS self-test started");
                    return Ok(());
                }
                Err(e) => why = e,
            }
        }
        Err(why)
    }

    pub fn read_all() -> Vec<Ups> {
        let mut out = Vec::new();
        for path in hid_paths() {
            let Some(mut dev) = open(&path) else { continue };
            let maker = dev.string(HidD_GetManufacturerString);
            let model = dev.string(HidD_GetProductString);
            let serial = dev.string(HidD_GetSerialNumberString);
            if let Some(u) = decode(&mut dev, &maker, &model, &serial) {
                out.push(u);
            }
        }
        if !out.is_empty() {
            let at = shutdown_at();
            for u in &mut out {
                u.shutdown_at = at;
            }
        }
        out
    }

    /// The active power plan's "on battery" low and critical battery
    /// levels and actions → [`shutdown_level`] (`None`: not readable).
    fn shutdown_at() -> Option<u8> {
        use windows_sys::Win32::System::Power::{PowerGetActiveScheme, PowerReadDCValueIndex};
        use windows_sys::core::GUID;
        const SUB_BATTERY: GUID = GUID::from_u128(0xe73a048d_bf27_4f12_9731_8b2076e8891f);
        const CRITICAL_LEVEL: GUID = GUID::from_u128(0x9a66d8d7_4ff7_4ef9_b5a2_5a326ca2a469);
        const CRITICAL_ACTION: GUID = GUID::from_u128(0x637ea02f_bbcb_4015_8e2c_a1c7b9c0b546);
        const LOW_LEVEL: GUID = GUID::from_u128(0x8183ba9a_e910_48da_8769_14ae6dc1170a);
        const LOW_ACTION: GUID = GUID::from_u128(0xd8742dcb_3e6a_4b3c_b3fe_374623cdcf06);
        unsafe {
            let mut scheme: *mut GUID = std::ptr::null_mut();
            if PowerGetActiveScheme(std::ptr::null_mut(), &mut scheme) != 0 || scheme.is_null() {
                return None;
            }
            let read = |setting: &GUID| {
                let mut v = 0u32;
                (PowerReadDCValueIndex(std::ptr::null_mut(), scheme, &SUB_BATTERY, setting, &mut v)
                    == 0)
                    .then_some(v)
            };
            let critical = read(&CRITICAL_LEVEL).zip(read(&CRITICAL_ACTION));
            let low = read(&LOW_LEVEL).zip(read(&LOW_ACTION));
            LocalFree(scheme as _);
            let rules: Vec<(u32, BatteryAction)> = [critical?]
                .into_iter()
                .chain(low)
                .map(|(l, a)| (l, BatteryAction::from_index(a)))
                .collect();
            Some(shutdown_level(&rules))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A UPS as a list of (collections…, usage) → value, matched the way
    /// Windows' values are.
    struct Fake(Vec<(Vec<Usage>, f64)>);

    impl HidUps for Fake {
        fn value(&mut self, field: &[Usage]) -> Option<f64> {
            self.0.iter().find_map(|(path, v)| {
                let (&usage, chain) = path.split_last()?;
                field_matches(field, chain, usage).then_some(*v)
            })
        }
    }

    /// What a CyberPower CP1500PFCLCD reports (NUT's device dumps).
    fn cyberpower(ac: bool, charge: f64, runtime: f64, replace: bool, test: f64) -> Fake {
        let ps = |u: Usage| vec![UPS, POWER_SUMMARY, u];
        let st = |u: Usage| vec![UPS, POWER_SUMMARY, PRESENT_STATUS, u];
        Fake(vec![
            (ps(REMAINING_CAPACITY), charge),
            (ps(RUN_TIME_TO_EMPTY), runtime),
            (ps(VOLTAGE), 16.0), // CyberPower's wrong battery voltage: not read
            (st(AC_PRESENT), if ac { 1.0 } else { 0.0 }),
            (st(CHARGING), if ac && charge < 100.0 { 1.0 } else { 0.0 }),
            (st(DISCHARGING), if ac { 0.0 } else { 1.0 }),
            (st(NEED_REPLACEMENT), if replace { 1.0 } else { 0.0 }),
            (st(BELOW_CAPACITY_LIMIT), 0.0),
            (vec![UPS, INPUT, VOLTAGE], if ac { 121.0 } else { 0.0 }),
            (vec![UPS, OUTPUT, VOLTAGE], 136.0),
            (vec![UPS, OUTPUT, PERCENT_LOAD], 25.0),
            (vec![UPS, OUTPUT, CONFIG_ACTIVE_POWER], 900.0),
            (vec![UPS, OUTPUT, TEST], test),
            (vec![UPS, OUTPUT, OVERLOAD], 0.0),
        ])
    }

    #[test]
    fn reads_what_a_cyberpower_reports() {
        let u = decode(
            &mut cyberpower(true, 100.0, 1530.0, false, 1.0),
            "CPS",
            "CP1500PFCLCD",
            "000000000000",
        )
        .unwrap();
        assert_eq!(
            u,
            Ups {
                model: "CP1500PFCLCD".into(),
                maker: "CyberPower".into(),
                serial: String::new(),
                on_battery: false,
                charging: false,
                charge: Some(100),
                runtime: Some(1530),
                load: Some(25),
                watts: Some(900),
                input_volts: Some(121.0),
                temp: None,
                replace_battery: false,
                low_battery: false,
                overload: false,
                test: Some(TestResult::Passed),
                shutdown_at: None,
                no_answer: false,
            }
        );
        assert_eq!(u.name(), "CyberPower CP1500PFCLCD");
        assert_eq!(u.key(), "CP1500PFCLCD", "placeholder serials are not used");

        let u = decode(
            &mut cyberpower(false, 64.0, 700.0, true, 3.0),
            "CPS",
            "CP850PFCLCD",
            "CDQHW2009217",
        )
        .unwrap();
        assert!(u.on_battery && u.replace_battery);
        assert_eq!(u.test, Some(TestResult::Error));
        assert_eq!(u.key(), "CP850PFCLCD|CDQHW2009217");
        assert_eq!(u.charge_text(), "64%, about 12 min left");

        // A keyboard or anything else that tells nothing about power.
        assert_eq!(
            decode(&mut Fake(vec![]), "Logitech", "USB Keyboard", ""),
            None
        );
    }

    #[test]
    fn other_makers_and_missing_values() {
        // Only Discharging (no ACPresent), values in the Battery collection,
        // temperature in kelvin.
        let mut f = Fake(vec![
            (vec![UPS, BATTERY, REMAINING_CAPACITY], 140.0), // clamped
            (vec![UPS, BATTERY, RUN_TIME_TO_EMPTY], 2400.0),
            (vec![UPS, BATTERY, TEMPERATURE], 298.15),
            (vec![UPS, PRESENT_STATUS, DISCHARGING], 1.0),
        ]);
        let u = decode(
            &mut f,
            "American Power Conversion",
            "Back-UPS ES 700",
            "4B1234P56789",
        )
        .unwrap();
        assert_eq!(u.maker, "APC");
        assert!(u.on_battery);
        assert_eq!(u.charge, Some(100));
        assert_eq!(u.temp.map(|t| t.round()), Some(25.0));
        assert_eq!((u.load, u.test, u.input_volts), (None, None, None));
        assert_eq!(u.name(), "APC Back-UPS ES 700");
    }

    #[test]
    fn fields_match_their_collections() {
        // Output.Voltage is not Input.Voltage, nor the battery's.
        assert!(field_matches(&[INPUT, VOLTAGE], &[UPS, INPUT], VOLTAGE));
        assert!(!field_matches(&[INPUT, VOLTAGE], &[UPS, OUTPUT], VOLTAGE));
        assert!(!field_matches(
            &[INPUT, VOLTAGE],
            &[UPS, POWER_SUMMARY],
            VOLTAGE
        ));
        // Collections between the named ones don't matter; order does.
        assert!(field_matches(
            &[POWER_SUMMARY, AC_PRESENT],
            &[UPS, POWER_SUMMARY, PRESENT_STATUS],
            AC_PRESENT
        ));
        assert!(!field_matches(
            &[PRESENT_STATUS, POWER_SUMMARY, AC_PRESENT],
            &[UPS, POWER_SUMMARY, PRESENT_STATUS],
            AC_PRESENT
        ));
        assert!(!field_matches(&[], &[UPS], AC_PRESENT));
    }

    #[test]
    fn sends_power_cuts_at_once_and_small_changes_seldom() {
        let a = demo_ups();
        let soon = Duration::from_secs(15);
        assert!(
            !changed_enough(std::slice::from_ref(&a), std::slice::from_ref(&a), REFRESH),
            "nothing new"
        );
        let mut b = a.clone();
        b.runtime = Some(1500);
        b.load = Some(27);
        assert!(
            !changed_enough(std::slice::from_ref(&a), std::slice::from_ref(&b), soon),
            "a little"
        );
        assert!(
            changed_enough(std::slice::from_ref(&a), std::slice::from_ref(&b), REFRESH),
            "now and then"
        );
        b.load = Some(40);
        assert!(
            changed_enough(std::slice::from_ref(&a), &[b], soon),
            "a big load change"
        );
        let mut cut = a.clone();
        cut.on_battery = true;
        assert!(
            changed_enough(std::slice::from_ref(&a), std::slice::from_ref(&cut), soon),
            "power cut"
        );
        let mut lower = cut.clone();
        lower.charge = Some(99);
        assert!(
            changed_enough(&[cut], &[lower], soon),
            "every step on battery"
        );
        let mut bad = a.clone();
        bad.test = Some(TestResult::Error);
        assert!(changed_enough(std::slice::from_ref(&a), &[bad], soon));
        assert!(
            changed_enough(std::slice::from_ref(&a), &[], soon),
            "unplugged"
        );
        assert!(changed_enough(&[], &[a], soon), "plugged in");
    }

    #[test]
    fn judges_batteries() {
        let now = 3000 * DAY;
        let ok = demo_ups();
        assert_eq!(assess(&ok, None, now), (Level::Ok, vec![]));

        let mut u = ok.clone();
        u.replace_battery = true;
        let (l, why) = assess(&u, None, now);
        assert_eq!(l, Level::Replace);
        assert_eq!(why, ["the UPS reports that its battery must be replaced"]);

        let mut u = ok.clone();
        u.test = Some(TestResult::Error);
        assert_eq!(assess(&u, None, now).0, Level::Replace);
        u.test = Some(TestResult::Warning);
        assert_eq!(assess(&u, None, now).0, Level::Watch);

        // Little runtime at full charge with a light load.
        let mut u = ok.clone();
        u.runtime = Some(100);
        let (l, why) = assess(&u, None, now);
        assert_eq!(l, Level::Watch);
        assert_eq!(why, ["only 2 min of runtime at full charge with 25% load"]);
        u.load = Some(90);
        assert_eq!(
            assess(&u, None, now).0,
            Level::Ok,
            "a heavy load explains it"
        );

        // Old.
        let h = UpsHistory {
            first_seen: now - 4 * 365 * DAY,
            ..Default::default()
        };
        let (l, why) = assess(&ok, Some(&h), now);
        assert_eq!(l, Level::Watch);
        assert!(
            why[0].starts_with("in use for at least 4.0 years"),
            "{why:?}"
        );

        let mut u = ok.clone();
        u.overload = true;
        u.load = Some(112);
        assert_eq!(
            assess(&u, None, now).1,
            ["overloaded (112% load): too much is plugged into it"]
        );

        let nothing = Ups {
            model: "UPS".into(),
            ..Default::default()
        };
        assert_eq!(assess(&nothing, None, now).0, Level::Unknown);
    }

    #[test]
    fn runtime_falling_at_a_similar_load_means_a_worn_battery() {
        let now = 1000 * DAY;
        let p = |days_ago: u64, runtime: u32, load: u8| RuntimePoint {
            at: now - days_ago * DAY,
            runtime,
            load,
        };
        let h = |days: Vec<RuntimePoint>| UpsHistory {
            first_seen: now - 300 * DAY,
            days,
            ..Default::default()
        };
        let u = demo_ups();
        // 25 min → 10 min at ~25 % load: replace.
        let (l, why) = assess(&u, Some(&h(vec![p(200, 1500, 24), p(1, 600, 26)])), now);
        assert_eq!(l, Level::Replace);
        assert_eq!(
            why,
            ["runtime at full charge fell from 25 min to 10 min at a similar load (40% left)"]
        );
        // To 65 %: watch.
        assert_eq!(
            assess(&u, Some(&h(vec![p(200, 1500, 25), p(1, 975, 25)])), now).0,
            Level::Watch
        );
        // A different load says nothing; nor does a recent first point.
        assert_eq!(
            assess(&u, Some(&h(vec![p(200, 1500, 10), p(1, 600, 40)])), now).0,
            Level::Ok
        );
        assert_eq!(
            assess(&u, Some(&h(vec![p(20, 1500, 25), p(1, 600, 25)])), now).0,
            Level::Ok
        );
        // Nothing recent: no verdict from old numbers.
        assert_eq!(
            runtime_trend(&[p(200, 1500, 25), p(30, 600, 25)], now),
            None
        );
    }

    #[test]
    fn relay_keeps_days_and_power_cuts() {
        let mut s = UpsStore::default();
        let t0 = 1000 * DAY;
        assert!(!s.record("pc", vec![], t0), "no UPS, nothing kept");
        assert!(s.machines.is_empty());
        assert!(s.report("pc", t0).is_none());

        let u = demo_ups();
        assert!(s.record("pc", vec![u.clone()], t0), "a new UPS is saved");
        assert!(
            !s.record("pc", vec![u.clone()], t0 + 60),
            "same day, same state"
        );
        assert_eq!(s.machines["pc"].history["CP1500PFCLCD"].days.len(), 1);
        assert!(s.record("pc", vec![u.clone()], t0 + DAY), "a new day");

        // A power cut: 3 readings on battery, then back.
        let on_batt = |charge: u8| Ups {
            on_battery: true,
            charge: Some(charge),
            runtime: Some(900),
            ..u.clone()
        };
        let t = t0 + DAY + 3600;
        assert!(s.record("pc", vec![on_batt(95)], t));
        let r = s.report("pc", t + 30).unwrap();
        assert_eq!(r.units[0].on_battery_since, Some(t));
        assert!(
            r.summary()[0].contains("ON BATTERY (95%, about 15 min left)"),
            "{:?}",
            r.summary()
        );
        s.record("pc", vec![on_batt(80)], t + 60);
        s.record("pc", vec![on_batt(70)], t + 120);
        assert!(s.record("pc", vec![u.clone()], t + 135));
        let r = s.report("pc", t + 140).unwrap();
        assert_eq!(r.units[0].on_battery_since, None);
        assert_eq!(
            r.units[0].outages,
            [Outage {
                start: t,
                secs: 120 + POLL.as_secs(),
                lowest: Some(70)
            }]
        );
        assert_eq!(r.units[0].first_seen, t0);
        // Older cuts are not listed.
        assert!(
            s.report("pc", t + 40 * DAY).unwrap().units[0]
                .outages
                .is_empty()
        );

        // A self-test: running, then failed; when it changed is kept.
        let mut testing = u.clone();
        testing.test = Some(TestResult::InProgress);
        assert!(s.record("pc", vec![testing], t + 150));
        let mut failed = u.clone();
        failed.test = Some(TestResult::Error);
        assert!(s.record("pc", vec![failed.clone()], t + 165));
        assert!(!s.record("pc", vec![failed], t + 180), "same result");
        let r = s.report("pc", t + 190).unwrap();
        assert_eq!(
            (r.units[0].test_at, r.level),
            (Some(t + 165), Level::Replace)
        );
        s.record("pc", vec![u.clone()], t + 195);

        // Unplugged: no report, the history stays.
        assert!(s.record("pc", vec![], t + 200));
        assert!(s.report("pc", t + 200).is_none());
        assert_eq!(s.machines["pc"].history.len(), 1);
        s.forget("pc");
        assert!(s.machines.is_empty());
    }

    #[test]
    fn a_report_shows_the_worst_ups() {
        let mut s = UpsStore::default();
        let mut bad = demo_ups();
        bad.serial = "X1".into();
        bad.replace_battery = true;
        s.record("pc", vec![demo_ups(), bad], 0);
        let r = s.report("pc", 0).unwrap();
        assert_eq!(r.level, Level::Replace);
        assert!(r.main().unwrap().ups.replace_battery);
        assert_eq!(
            r.summary()[1],
            "CyberPower CP1500PFCLCD: replace battery · 100% — the UPS reports that its battery must be replaced"
        );
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["units"][0]["model"], "CP1500PFCLCD", "flattened");
        assert_eq!(json["level"], "replace");
        let _: HashMap<String, serde_json::Value> = serde_json::from_value(json).unwrap();
    }

    #[test]
    fn a_self_test_starts_only_when_it_is_safe() {
        let ok = demo_ups();
        assert_eq!(may_start_test(std::slice::from_ref(&ok)), Ok(()));
        assert!(may_start_test(&[]).unwrap_err().contains("no UPS"));
        let mut cut = ok.clone();
        cut.on_battery = true;
        assert!(may_start_test(&[cut]).unwrap_err().contains("power cut"));
        let mut busy = ok.clone();
        busy.test = Some(TestResult::InProgress);
        assert!(
            may_start_test(&[busy])
                .unwrap_err()
                .contains("running already")
        );
        let mut low = ok.clone();
        low.charge = Some(30);
        assert!(may_start_test(&[low]).unwrap_err().contains("not charged"));
    }

    #[test]
    fn the_demo_ups_runs_its_test_then_passes() {
        assert_eq!(demo_reading(None).test, Some(TestResult::Passed));
        assert_eq!(
            demo_reading(Some(Duration::ZERO)).test,
            Some(TestResult::InProgress)
        );
        assert_eq!(demo_reading(Some(DEMO_TEST)).test, Some(TestResult::Passed));
        let w = Watch {
            demo: true,
            ..Default::default()
        };
        assert!(w.start_test().is_err(), "nothing read yet");
        *w.latest.lock().unwrap() = (1, vec![demo_ups()]);
        assert_eq!(w.start_test(), Ok(()));
        assert!(w.demo_test.lock().unwrap().is_some());
    }

    #[test]
    fn the_shutdown_level_counts_only_shutting_down_or_hibernating() {
        use BatteryAction::*;
        assert_eq!(shutdown_level(&[(5, ShutDown), (10, Nothing)]), 5);
        assert_eq!(shutdown_level(&[(5, ShutDown), (65, Hibernate)]), 65);
        assert_eq!(
            shutdown_level(&[(70, Sleep), (5, Nothing)]),
            0,
            "sleep runs it empty"
        );
        assert_eq!(shutdown_level(&[]), 0);
        assert_eq!(shutdown_level(&[(250, ShutDown)]), 100);
        assert_eq!(BatteryAction::from_index(3), ShutDown);
        assert_eq!(BatteryAction::from_index(2), Hibernate);
        assert_eq!(BatteryAction::from_index(1), Sleep);
        assert_eq!(BatteryAction::from_index(0), Nothing);
        assert_eq!(BatteryAction::from_index(9), Nothing);
    }

    #[test]
    fn shutting_down_below_60_percent_is_a_warning() {
        let at = |p: Option<u8>| Ups {
            shutdown_at: p,
            ..demo_ups()
        };
        assert_eq!(shutdown_warning(&at(None)), None, "not known: quiet");
        assert_eq!(shutdown_warning(&at(Some(60))), None);
        assert_eq!(shutdown_warning(&at(Some(95))), None);
        let low = shutdown_warning(&at(Some(59))).unwrap();
        assert!(low.contains("only at 59%") && low.contains("60%"), "{low}");
        let never = shutdown_warning(&at(Some(0))).unwrap();
        assert!(never.contains("never shuts down"), "{never}");

        // In the report: apart from the battery's health, yet marked.
        let mut s = UpsStore::default();
        s.record("pc", vec![at(Some(5))], 0);
        let r = s.report("pc", 0).unwrap();
        let u = &r.units[0];
        assert_eq!(u.level, Level::Ok, "the battery itself is fine");
        assert!(u.reasons.is_empty());
        assert!(u.warning.as_deref().unwrap().contains("only at 5%"));
        assert_eq!(u.shown_level(), Level::Watch);
        assert!(r.needs_look());
        assert!(r.summary()[0].contains("only at 5%"), "{:?}", r.summary());
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(json["units"][0]["shutdown_at"], 5);
        assert!(json["units"][0]["warning"].is_string());

        // A battery to replace stays red.
        let mut bad = at(Some(5));
        bad.replace_battery = true;
        s.record("pc", vec![bad], 1);
        let r = s.report("pc", 1).unwrap();
        assert_eq!(r.units[0].shown_level(), Level::Replace);

        s.record("pc", vec![at(Some(60))], 2);
        let r = s.report("pc", 2).unwrap();
        assert_eq!(r.units[0].warning, None);
        assert!(!r.needs_look());
    }

    #[test]
    fn a_new_shutdown_level_is_sent_at_once() {
        let a = demo_ups();
        let b = Ups {
            shutdown_at: Some(5),
            ..a.clone()
        };
        assert!(changed_enough(
            std::slice::from_ref(&a),
            &[b],
            Duration::ZERO
        ));
        assert!(!changed_enough(
            std::slice::from_ref(&a),
            &[a.clone()],
            Duration::ZERO
        ));
    }

    #[test]
    fn minutes_read_well() {
        assert_eq!(minutes_text(40), "40 s");
        assert_eq!(minutes_text(700), "12 min");
        assert_eq!(minutes_text(3600), "1 h");
        assert_eq!(minutes_text(3900), "1 h 5 min");
    }

    #[test]
    fn hid_units_give_volts_and_watts_not_ten_million_times_more() {
        // What a CyberPower's descriptor says (NUT device dumps).
        const VOLTS: u32 = 0x00F0_D121; // g·cm²/(s³·A), SI linear
        const WATTS: u32 = 0x0000_D121; // g·cm²/s³
        const SECONDS: u32 = 0x0000_1001;
        const KELVIN: u32 = 0x0001_0001;
        let close = |a: f64, b: f64| (a - b).abs() < 1e-9 * b.abs().max(1.0);
        assert!(close(810.0 * hid_scale(WATTS, 7), 810.0));
        assert!(close(121.0 * hid_scale(VOLTS, 7), 121.0));
        assert!(close(2730.0 * hid_scale(VOLTS, 5), 27.3), "decivolts");
        assert!(close(hid_scale(SECONDS, 0), 1.0));
        assert!(close(hid_scale(KELVIN, 0), 1.0));
        // No unit: the exponent alone (4-bit signed: 0xE = -2).
        assert!(close(hid_scale(0, 0), 1.0));
        assert!(close(hid_scale(0, 0xE), 0.01));
        assert!(close(hid_scale(0, 3), 1000.0));
        // Other systems (English linear): no CGS correction.
        assert!(close(hid_scale(0x0000_D123, 0), 1.0));

        // A rating no UPS has is left out instead of shown.
        let mut f = cyberpower(true, 100.0, 1530.0, false, 1.0);
        for (path, v) in &mut f.0 {
            if path.last() == Some(&CONFIG_ACTIVE_POWER) {
                *v = 810.0 * 1e7;
            }
        }
        let u = decode(&mut f, "CPS", "CST135UC2", "").unwrap();
        assert_eq!(u.watts, None);
    }

    /// What NUT 2.7.4's `upsc` shows for a CyberPower CST135UC2 on Ubuntu
    /// (serial made up).
    fn nut_cst135(status: &str) -> BTreeMap<String, String> {
        [
            ("battery.charge", "100"),
            ("battery.charge.low", "60"),
            ("battery.charge.warning", "20"),
            ("battery.mfr.date", "CPS"),
            ("battery.runtime", "25600"),
            ("battery.runtime.low", "300"),
            ("battery.type", "PbAcid"),
            ("battery.voltage", "27.3"),
            ("battery.voltage.nominal", "24"),
            ("device.mfr", "CPS"),
            ("device.model", "CST135UC2"),
            ("device.serial", "CXXXX0000001"),
            ("device.type", "ups"),
            ("driver.name", "usbhid-ups"),
            ("input.voltage", "121.0"),
            ("input.voltage.nominal", "120"),
            ("output.voltage", "121.0"),
            ("ups.load", "0"),
            ("ups.mfr", "CPS"),
            ("ups.model", "CST135UC2"),
            ("ups.realpower.nominal", "810"),
            ("ups.serial", "CXXXX0000001"),
            ("ups.status", status),
            ("ups.test.result", "No test initiated"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }

    #[test]
    fn reads_what_nut_knows() {
        let u = nut::from_vars(&nut_cst135("OL"), true).unwrap();
        assert_eq!(
            u,
            Ups {
                model: "CST135UC2".into(),
                maker: "CyberPower".into(),
                serial: "CXXXX0000001".into(),
                on_battery: false,
                charging: false,
                charge: Some(100),
                runtime: Some(25600),
                load: Some(0),
                watts: Some(810),
                input_volts: Some(121.0),
                temp: None,
                replace_battery: false,
                low_battery: false,
                overload: false,
                test: Some(TestResult::NotRun),
                shutdown_at: Some(60),
                no_answer: false,
            }
        );
        assert_eq!(u.name(), "CyberPower CST135UC2");
        // Without upsmon nothing shuts the computer down that we know of.
        assert_eq!(
            nut::from_vars(&nut_cst135("OL"), false)
                .unwrap()
                .shutdown_at,
            None
        );

        // Power cut, battery low and worn out, overloaded.
        let u = nut::from_vars(&nut_cst135("OB DISCHRG LB RB OVER"), true).unwrap();
        assert!(u.on_battery && u.low_battery && u.replace_battery && u.overload);
        assert!(!u.charging);
        let u = nut::from_vars(&nut_cst135("OL CHRG"), true).unwrap();
        assert!(!u.on_battery && u.charging);
        // Only DISCHRG (no OL / OB) still means the battery runs it.
        assert!(
            nut::from_vars(&nut_cst135("DISCHRG"), true)
                .unwrap()
                .on_battery
        );

        // Missing or odd values; ups.* when device.* is absent; temperature.
        let mut v = nut_cst135("OL");
        for k in ["device.model", "device.mfr", "device.serial"] {
            v.remove(k);
        }
        v.insert("ups.serial".into(), "000000000000".into());
        v.insert("ups.realpower.nominal".into(), "8100000000".into());
        v.insert("ups.load".into(), "-1".into());
        v.insert("battery.charge".into(), "140".into());
        v.insert("ups.temperature".into(), "31.5".into());
        let u = nut::from_vars(&v, true).unwrap();
        assert_eq!(
            (u.model.as_str(), u.maker.as_str()),
            ("CST135UC2", "CyberPower")
        );
        assert_eq!(u.serial, "", "placeholder serials are not used");
        assert_eq!(
            (u.watts, u.load, u.charge, u.temp),
            (None, None, Some(100), Some(31.5))
        );

        // Nothing about power: not a UPS reading.
        let mut v = BTreeMap::new();
        v.insert("device.model".to_string(), "X".to_string());
        assert_eq!(nut::from_vars(&v, true), None);
    }

    #[test]
    fn nut_test_results_and_quoting() {
        use nut::test_result;
        for (text, want) in [
            ("No test initiated", Some(TestResult::NotRun)),
            ("Done and passed", Some(TestResult::Passed)),
            ("Done and warning", Some(TestResult::Warning)),
            ("Done and error", Some(TestResult::Error)),
            ("Aborted", Some(TestResult::Aborted)),
            ("In progress", Some(TestResult::InProgress)),
            ("Test scheduled", Some(TestResult::Scheduled)),
            ("", None),
            ("Bogus", None),
        ] {
            assert_eq!(test_result(text), want, "{text}");
        }
        assert_eq!(
            nut::words(r#"VAR ups  ups.status "OL CHRG""#),
            ["VAR", "ups", "ups.status", "OL CHRG"]
        );
        assert_eq!(
            nut::words(r#"UPS cyberpower "a \"quoted\" desc \\ here""#),
            ["UPS", "cyberpower", r#"a "quoted" desc \ here"#]
        );
        assert_eq!(nut::words(r#"VAR u x """#), ["VAR", "u", "x", ""]);
        assert!(nut::words("   ").is_empty());
    }

    /// A tiny `upsd` on 127.0.0.1, one connection per entry of `rounds`
    /// (`true` = "cyberpower" has no data that time): answers LIST UPS /
    /// LIST VAR like NUT, `ERR DATA-STALE` for "stale", `ERR
    /// DRIVER-NOT-CONNECTED` for "unplugged"; returns its address and what
    /// it was asked.
    fn fake_upsd(
        rounds: Vec<bool>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for cyberpower_stale in rounds {
                let (s, _) = l.accept().unwrap();
                let mut w = s.try_clone().unwrap();
                for line in BufReader::new(s).lines() {
                    let line = line.unwrap();
                    asked.push(line.clone());
                    let reply = match line.as_str() {
                        "LIST UPS" => "BEGIN LIST UPS\nUPS cyberpower \"CyberPower \\\"by the server\\\"\"\n\
                                       UPS stale \"driver away\"\nUPS unplugged \"\"\nEND LIST UPS\n"
                            .to_string(),
                        "LIST VAR cyberpower" if cyberpower_stale => "ERR DATA-STALE\n".into(),
                        "LIST VAR cyberpower" => {
                            let mut r = "BEGIN LIST VAR cyberpower\n".to_string();
                            for (k, v) in nut_cst135("OL CHRG") {
                                r += &format!("VAR cyberpower {k} \"{v}\"\n");
                            }
                            r + "END LIST VAR cyberpower\n"
                        }
                        "LIST VAR stale" => "ERR DATA-STALE\n".into(),
                        "LIST VAR unplugged" => "ERR DRIVER-NOT-CONNECTED\n".into(),
                        "LOGOUT" => {
                            let _ = w.write_all(b"OK Goodbye\n");
                            break;
                        }
                        _ => "ERR UNKNOWN-COMMAND\n".into(),
                    };
                    w.write_all(reply.as_bytes()).unwrap();
                }
            }
            asked
        });
        (addr, t)
    }

    #[test]
    fn asks_upsd_over_the_network() {
        let (addr, upsd) = fake_upsd(vec![false]);
        let mut last = BTreeMap::new();
        let units = nut::read_from(addr, false, &mut last).unwrap();
        assert_eq!(units.len(), 3);
        let u = &units[0];
        assert_eq!(u.name(), "CyberPower CST135UC2");
        assert_eq!(
            (u.charge, u.runtime, u.watts),
            (Some(100), Some(25600), Some(810))
        );
        assert!(u.charging && !u.on_battery && !u.no_answer);
        assert_eq!(u.shutdown_at, None);
        // Never read: named after NUT's description, else its NUT name.
        assert_eq!(
            units[1],
            Ups {
                model: "driver away".into(),
                no_answer: true,
                ..Ups::default()
            }
        );
        assert_eq!(
            units[2],
            Ups {
                model: "unplugged".into(),
                no_answer: true,
                ..Ups::default()
            }
        );
        assert_eq!(last.keys().collect::<Vec<_>>(), ["cyberpower"]);
        assert_eq!(
            upsd.join().unwrap(),
            [
                "LIST UPS",
                "LIST VAR cyberpower",
                "LIST VAR stale",
                "LIST VAR unplugged",
                "LOGOUT"
            ]
        );

        // Nobody listening: an error (the host then reports no UPS).
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gone = free.local_addr().unwrap();
        drop(free);
        assert!(nut::read_from(gone, false, &mut last).is_err());
    }

    /// The server of 2026-12-12: NUT's driver lost its USB link to the UPS,
    /// upsd said DATA-STALE and the UPS vanished from Farlink. Now it stays,
    /// as itself, marked "not answering", and comes back whole.
    #[test]
    fn a_ups_that_stops_answering_stays_as_itself() {
        let (addr, upsd) = fake_upsd(vec![false, true, false]);
        let mut last = BTreeMap::new();
        let good = nut::read_from(addr, true, &mut last).unwrap()[0].clone();
        assert!(!good.no_answer);

        let stale = nut::read_from(addr, true, &mut last).unwrap()[0].clone();
        assert_eq!(
            stale,
            Ups {
                model: good.model.clone(),
                maker: good.maker.clone(),
                serial: good.serial.clone(),
                watts: good.watts,
                test: good.test,
                shutdown_at: good.shutdown_at,
                no_answer: true,
                ..Ups::default()
            },
            "who it is and its last self-test, nothing live"
        );
        assert_eq!(stale.key(), good.key(), "the same UPS to the relay");
        assert!(changed_enough(
            std::slice::from_ref(&good),
            std::slice::from_ref(&stale),
            Duration::ZERO
        ));

        let back = nut::read_from(addr, true, &mut last).unwrap()[0].clone();
        assert_eq!(back, good);
        assert!(changed_enough(
            std::slice::from_ref(&stale),
            std::slice::from_ref(&back),
            Duration::ZERO
        ));
        upsd.join().unwrap();

        // A UPS upsd no longer lists is forgotten.
        last.insert("gone".into(), good);
        let (addr, upsd) = fake_upsd(vec![false]);
        nut::read_from(addr, true, &mut last).unwrap();
        assert!(!last.contains_key("gone"));
        upsd.join().unwrap();
    }

    #[test]
    fn a_ups_not_answering_is_shown_with_a_warning() {
        let now = 1_000 * DAY;
        let good = nut::from_vars(&nut_cst135("OL"), true).unwrap();
        let mut stale = nut::not_answering(Some(&good), "cyberpower", "");
        let mut store = UpsStore::default();
        assert!(store.record("m", vec![good.clone()], now));
        assert!(
            store.record("m", vec![stale.clone()], now + 60),
            "starting not to answer is saved"
        );
        let r = store.report("m", now + 60).unwrap();
        let v = &r.units[0];
        assert_eq!((v.level, v.reasons.is_empty()), (Level::Unknown, true));
        assert_eq!(v.warning.as_deref(), Some(NO_ANSWER_WARNING));
        assert_eq!(v.shown_level(), Level::Watch, "amber in the list");
        assert!(r.needs_look(), "under the Warnings chip");
        assert_eq!(v.verdict(), "not answering");
        assert_eq!(v.first_seen, now, "the same UPS as before");
        assert!(r.summary()[0].starts_with("CyberPower CST135UC2: not answering — the UPS is not answering"));
        let days = store.machines["m"].history[&good.key()].days.len();

        // A power cut that started before stays open while nothing is known,
        // and no runtime point is taken.
        let mut cut = good.clone();
        cut.on_battery = true;
        cut.charge = Some(90);
        store.record("m", vec![cut], now + 2 * DAY);
        store.record("m", vec![stale.clone()], now + 2 * DAY + 60);
        let h = &store.machines["m"].history[&good.key()];
        assert_eq!(h.on_battery_since, Some(now + 2 * DAY));
        assert!(h.outages.is_empty());
        assert_eq!(h.days.len(), days);
        store.record("m", vec![good.clone()], now + 2 * DAY + 120);
        let h = &store.machines["m"].history[&good.key()];
        assert_eq!((h.on_battery_since, h.outages.len()), (None, 1));

        // On the wire: left out while false, so older relays and hosts agree.
        let json = serde_json::to_string(&good).unwrap();
        assert!(!json.contains("no_answer"));
        assert!(!serde_json::from_str::<Ups>(&json).unwrap().no_answer);
        stale.model = "x".into();
        assert!(serde_json::to_string(&stale).unwrap().contains("\"no_answer\":true"));
    }

    /// The real `upsd` of this computer (NUT running): `cargo test -- --ignored real_nut --nocapture`.
    #[test]
    #[ignore]
    fn real_nut_upsd() {
        let units = nut::read_all();
        println!("{units:#?}");
        assert!(!units.is_empty(), "no UPS from upsd on localhost:3493");
        assert!(
            units
                .iter()
                .all(|u| u.charge.is_some() || u.runtime.is_some())
        );
    }

    /// A server that isn't upsd (or a NUT that refuses) is an error, not a hang.
    #[test]
    fn something_else_on_the_nut_port_is_refused() {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut w = s.try_clone().unwrap();
            let mut line = String::new();
            BufReader::new(s).read_line(&mut line).unwrap();
            w.write_all(b"ERR ACCESS-DENIED\n").unwrap();
        });
        let e = nut::read_from(addr, false, &mut BTreeMap::new()).unwrap_err();
        assert!(e.to_string().contains("ACCESS-DENIED"), "{e}");
        t.join().unwrap();
    }
}
