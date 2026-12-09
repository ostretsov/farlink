//! **Programs used** on each computer: which program's window is in the
//! foreground while the person there works, added up per day, so an
//! administrator can see what someone really uses (outlook.exe 60 %,
//! chrome.exe 20 %…) before moving them to a new PC. Shown in the web admin
//! only (row menu "Programs used…"), to administrators only.
//!
//! The helper looks every [`POLL`] at the window in the foreground (Windows:
//! `GetForegroundWindow` on the input desktop, UWP apps through their
//! ApplicationFrameHost child; Linux X11: `_NET_ACTIVE_WINDOW` →
//! `_NET_WM_PID` → `/proc/<pid>/exe`), so only programs with windows count.
//! Only the **program file name** is kept, never window titles or what is in
//! them. Time counts only while the person has used the mouse or keyboard in
//! the last [`IDLE_AFTER`] (`crate::activity::Watch::idle_secs`; an
//! administrator's input through Farlink doesn't count), so a computer left
//! on overnight doesn't make its last window the favourite; the lock screen
//! ([`IGNORED`]) never counts.
//!
//! Seconds are added per program and per day of the computer's own calendar
//! ([`AppBook`]) and sent every [`SEND_EVERY`] as
//! [`crate::proto::AgentMsg::AppUsage`] (what was added since the last send;
//! kept, up to [`MAX_UNSENT`], while the relay is out of reach). The relay
//! adds them up in the activity database (`crate::activity_history`, table
//! `apps`) for [`KEEP_DAYS`]; [`summarize`] makes the shares shown by
//! `GET /api/machines/{id}/apps?days=N`.

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Days of program use the relay keeps (and the most that can be shown).
pub const KEEP_DAYS: i64 = 60;
/// The helper looks at the foreground window this often.
pub const POLL: Duration = Duration::from_secs(5);
/// Foreground time counts while the person used the mouse or keyboard
/// within this many seconds.
pub const IDLE_AFTER: u64 = 120;
/// The helper sends what it added up this often.
pub const SEND_EVERY: Duration = Duration::from_secs(60);
/// Program + day entries the helper keeps while the relay is away (the
/// newest days stay).
pub const MAX_UNSENT: usize = 5000;
/// A longer gap between two looks (the computer slept, the thread stalled)
/// counts as this many seconds.
const MAX_STEP_MS: u64 = 2 * POLL.as_millis() as u64;
/// Longest program name kept.
const MAX_NAME: usize = 100;
/// Windows of the lock and sign-in screens: never someone's work.
pub const IGNORED: &[&str] = &["logonui.exe", "lockapp.exe"];

/// Seconds one program was in the foreground on one day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppTime {
    /// Days since 1970-01-01 on the computer's own calendar.
    pub day: i64,
    /// Program file name: "outlook.exe" (Windows: lower case), "firefox".
    pub exe: String,
    pub secs: u32,
}

/// The day (days since 1970 on the computer's calendar) of Unix second
/// `unix` on a clock `offset` minutes ahead of UTC.
pub fn local_day(unix: u64, offset: i32) -> i64 {
    (unix as i64 + offset as i64 * 60).div_euclid(86_400)
}

/// The program's file name from its path (or name): `windows` = lower case,
/// `\` separates too. `None` for nothing usable and for [`IGNORED`] ones.
pub fn program_name(path: &str, windows: bool) -> Option<String> {
    let path = path.trim().trim_end_matches(" (deleted)");
    let name = if windows {
        path.rsplit(['\\', '/']).next()
    } else {
        path.rsplit('/').next()
    }?
    .trim();
    let name = if windows {
        name.to_lowercase()
    } else {
        name.to_string()
    };
    if name.is_empty() || name.chars().any(char::is_control) || IGNORED.contains(&name.as_str()) {
        return None;
    }
    Some(name.chars().take(MAX_NAME).collect())
}

// ------------------------------------------------------------ adding up (helper)

/// Foreground seconds per program and day not sent yet. Pure.
#[derive(Debug, Default)]
pub struct AppBook {
    times: Vec<AppTime>,
}

impl AppBook {
    pub fn add(&mut self, day: i64, exe: &str, secs: u32) {
        if secs == 0 {
            return;
        }
        match self.times.iter_mut().find(|t| t.day == day && t.exe == exe) {
            Some(t) => t.secs = t.secs.saturating_add(secs),
            None => {
                self.times.push(AppTime {
                    day,
                    exe: exe.to_string(),
                    secs,
                });
                self.trim();
            }
        }
    }

    /// Everything added up so far (to send).
    pub fn take(&mut self) -> Vec<AppTime> {
        std::mem::take(&mut self.times)
    }

    /// What [`AppBook::take`] gave but could not be sent: added back.
    pub fn put_back(&mut self, times: Vec<AppTime>) {
        for t in times {
            self.add(t.day, &t.exe, t.secs);
        }
    }

    /// The oldest days go first when the relay has been away too long.
    fn trim(&mut self) {
        if self.times.len() > MAX_UNSENT {
            self.times.sort_by_key(|t| std::cmp::Reverse(t.day));
            self.times.truncate(MAX_UNSENT);
        }
    }

    pub fn len(&self) -> usize {
        self.times.len()
    }

    pub fn is_empty(&self) -> bool {
        self.times.is_empty()
    }
}

/// Turns looks at the foreground window into seconds per program. Pure:
/// given the times.
#[derive(Debug, Default)]
pub struct Tracker {
    /// Milliseconds (any steady clock) of the last look.
    last: Option<u64>,
    /// Milliseconds counted but not yet a whole second.
    carry: u64,
}

impl Tracker {
    /// One look at steady millisecond `mono`: the time since the last look
    /// (at most [`MAX_STEP_MS`]) goes to `program` on `day` when the person
    /// was `in_use`.
    pub fn look(
        &mut self,
        book: &mut AppBook,
        mono: u64,
        day: i64,
        in_use: bool,
        program: Option<&str>,
    ) {
        let gap = self
            .last
            .replace(mono)
            .map_or(0, |l| mono.saturating_sub(l).min(MAX_STEP_MS));
        let Some(program) = program.filter(|_| in_use) else {
            self.carry = 0;
            return;
        };
        self.carry += gap;
        let secs = self.carry / 1000;
        self.carry %= 1000;
        book.add(day, program, secs as u32);
    }
}

/// Reads which program's window is in the foreground.
pub trait ForegroundProbe: Send {
    /// `Ok(None)` = no window in the foreground (or one not counted);
    /// `Err` = can't look any more (open the probe again).
    fn foreground(&mut self) -> anyhow::Result<Option<String>>;
}

/// Program use measured on a background thread (one per helper process).
#[derive(Clone)]
pub struct Watch {
    book: Arc<Mutex<AppBook>>,
}

impl Watch {
    /// Starts watching; time counts while `activity` says the person is there.
    pub fn start(demo: bool, activity: crate::activity::Watch) -> Watch {
        let w = Watch {
            book: Arc::default(),
        };
        let book = w.book.clone();
        let spawned = std::thread::Builder::new()
            .name("app-usage".into())
            .spawn(move || {
                loop {
                    match open_probe(demo) {
                        Ok(probe) => run(probe, &book, &activity),
                        Err(e) => log::debug!("programs used: {e:#}"),
                    }
                    std::thread::sleep(Duration::from_secs(30));
                }
            });
        if let Err(e) = spawned {
            log::warn!("programs used: {e}");
        }
        w
    }

    /// What was added up since the last call (to send to the relay).
    pub fn take(&self) -> Vec<AppTime> {
        self.book.lock().unwrap().take()
    }

    /// What [`Watch::take`] gave but could not be sent.
    pub fn put_back(&self, times: Vec<AppTime>) {
        self.book.lock().unwrap().put_back(times);
    }
}

fn run(
    mut probe: Box<dyn ForegroundProbe>,
    book: &Mutex<AppBook>,
    activity: &crate::activity::Watch,
) {
    let start = Instant::now();
    let mut tracker = Tracker::default();
    let mut offset = (Instant::now(), crate::activity::local_offset_minutes());
    loop {
        let program = match probe.foreground() {
            Ok(p) => p,
            Err(e) => {
                log::debug!("programs used: {e:#}");
                return;
            }
        };
        if offset.0.elapsed() > Duration::from_secs(60) {
            offset = (Instant::now(), crate::activity::local_offset_minutes());
        }
        let in_use = activity.idle_secs().is_some_and(|s| s <= IDLE_AFTER);
        let day = local_day(crate::util::now_secs(), offset.1);
        tracker.look(
            &mut book.lock().unwrap(),
            start.elapsed().as_millis() as u64,
            day,
            in_use,
            program.as_deref(),
        );
        std::thread::sleep(POLL);
    }
}

fn open_probe(demo: bool) -> anyhow::Result<Box<dyn ForegroundProbe>> {
    if demo {
        return Ok(Box::new(DemoForeground::default()));
    }
    #[cfg(target_os = "linux")]
    return Ok(Box::new(x11::X11Foreground::open()?));
    #[cfg(windows)]
    return Ok(Box::new(win::WinForeground::default()));
    #[cfg(not(any(target_os = "linux", windows)))]
    anyhow::bail!("not available on this system")
}

/// The demo computer's pretend user: mostly mail, then the browser, now and
/// then a spreadsheet.
#[derive(Default)]
pub struct DemoForeground {
    n: u64,
}

impl ForegroundProbe for DemoForeground {
    fn foreground(&mut self) -> anyhow::Result<Option<String>> {
        self.n += 1;
        Ok(Some(
            match self.n % 20 {
                0..12 => "outlook.exe",
                12..17 => "chrome.exe",
                _ => "excel.exe",
            }
            .into(),
        ))
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    //! X11: the window manager's `_NET_ACTIVE_WINDOW`, its `_NET_WM_PID`, and
    //! that process's program (`/proc/<pid>/exe`; the helper runs as root).
    //! Without a process id, the window's class names it.
    use super::{ForegroundProbe, program_name};
    use anyhow::{Context, Result};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    use x11rb::rust_connection::RustConnection;

    pub struct X11Foreground {
        conn: RustConnection,
        root: u32,
        active: u32,
        pid: u32,
    }

    impl X11Foreground {
        pub fn open() -> Result<X11Foreground> {
            let (conn, n) = x11rb::connect(None).context("cannot open the X11 display")?;
            let root = conn.setup().roots[n].root;
            let active = conn
                .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
                .reply()?
                .atom;
            let pid = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
            Ok(X11Foreground {
                conn,
                root,
                active,
                pid,
            })
        }
    }

    impl ForegroundProbe for X11Foreground {
        fn foreground(&mut self) -> Result<Option<String>> {
            let c = &self.conn;
            let active = c
                .get_property(false, self.root, self.active, AtomEnum::WINDOW, 0, 1)?
                .reply()?;
            let Some(window) = active
                .value32()
                .and_then(|mut v| v.next())
                .filter(|&w| w != 0)
            else {
                return Ok(None);
            };
            // The window may be gone already: no program, not an error.
            let pid = c
                .get_property(false, window, self.pid, AtomEnum::CARDINAL, 0, 1)?
                .reply()
                .ok()
                .and_then(|p| p.value32().and_then(|mut v| v.next()))
                .filter(|&p| p != 0);
            if let Some(pid) = pid {
                if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
                    return Ok(program_name(&exe.to_string_lossy(), false));
                }
                if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                    return Ok(program_name(&comm, false));
                }
            }
            let class = c
                .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)?
                .reply()
                .ok();
            Ok(class.and_then(|p| {
                // "instance\0Class\0": the class.
                let text = String::from_utf8_lossy(&p.value).into_owned();
                let parts: Vec<&str> = text.split('\0').filter(|s| !s.is_empty()).collect();
                parts.last().and_then(|c| program_name(c, false))
            }))
        }
    }
}

#[cfg(windows)]
mod win {
    //! Windows: `GetForegroundWindow` on the input desktop → its process's
    //! program file (`QueryFullProcessImageNameW`; the helper runs as SYSTEM,
    //! so any process opens). Store apps are hosted by
    //! ApplicationFrameHost.exe: the child window of another process names
    //! the app. Never run on real Windows yet.
    use super::{ForegroundProbe, program_name};
    use crate::activity::win::InputDesktop;
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, GetForegroundWindow, GetWindowThreadProcessId,
    };
    use windows_sys::core::BOOL;

    #[derive(Default)]
    pub struct WinForeground {
        desk: InputDesktop,
    }

    fn pid_of(hwnd: HWND) -> u32 {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        pid
    }

    fn image_of(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
            CloseHandle(h);
            (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    /// (the frame host's process, the first other process found)
    struct Search(u32, u32);

    unsafe extern "system" fn other_process(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let s = unsafe { &mut *(lparam as *mut Search) };
        let pid = pid_of(hwnd);
        if pid != 0 && pid != s.0 {
            s.1 = pid;
            return 0;
        }
        1
    }

    impl ForegroundProbe for WinForeground {
        fn foreground(&mut self) -> anyhow::Result<Option<String>> {
            self.desk.follow();
            let hwnd = unsafe { GetForegroundWindow() };
            if hwnd.is_null() {
                self.desk.lost();
                return Ok(None);
            }
            let pid = pid_of(hwnd);
            let Some(mut name) = image_of(pid).and_then(|p| program_name(&p, true)) else {
                return Ok(None);
            };
            if name == "applicationframehost.exe" {
                let mut s = Search(pid, 0);
                unsafe {
                    EnumChildWindows(hwnd, Some(other_process), &mut s as *mut Search as LPARAM)
                };
                if let Some(app) = image_of(s.1).and_then(|p| program_name(&p, true)) {
                    name = app;
                }
            }
            Ok(Some(name))
        }
    }
}

// ------------------------------------------------------------ the relay

/// The first day kept at Unix second `now` (a day of slack for time zones).
pub fn first_kept_day(now: u64) -> i64 {
    (now / 86_400) as i64 - KEEP_DAYS
}

/// Drops what can't be right: days too old or in the future, no name, more
/// than a day's seconds.
pub fn clean(mut times: Vec<AppTime>, now: u64) -> Vec<AppTime> {
    times.truncate(MAX_UNSENT);
    let today = (now / 86_400) as i64;
    times
        .into_iter()
        .filter_map(|mut t| {
            t.exe = t.exe.trim().chars().take(MAX_NAME).collect();
            let ok = t.day >= first_kept_day(now)
                && t.day <= today + 1
                && t.secs > 0
                && !t.exe.is_empty()
                && !t.exe.chars().any(char::is_control);
            t.secs = t.secs.min(86_400);
            ok.then_some(t)
        })
        .collect()
}

/// Program use of one computer over the last `days` days
/// (`GET /api/machines/{id}/apps`, administrators only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppsView {
    /// Days looked at.
    pub days: u32,
    /// First and last day looked at, "2026-10-11".
    pub from: String,
    pub to: String,
    /// Foreground time of all programs together.
    pub total_secs: u64,
    /// Days with any use.
    pub days_used: u32,
    /// Most used first.
    pub apps: Vec<AppShare>,
}

/// One program's part.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppShare {
    pub exe: String,
    pub secs: u64,
    /// Share of [`AppsView::total_secs`], percent with one decimal.
    pub pct: f32,
    /// Days it was used on.
    pub days: u32,
}

/// The rows of one computer as shares of the last `days` days (1 to
/// [`KEEP_DAYS`]) up to Unix second `now`.
pub fn summarize(times: &[AppTime], now: u64, days: u32) -> AppsView {
    let days = days.clamp(1, KEEP_DAYS as u32);
    // The computer's calendar can be a day ahead of the relay's.
    let today = (now / 86_400) as i64;
    let last = times
        .iter()
        .map(|t| t.day)
        .filter(|&d| d <= today + 1)
        .max()
        .unwrap_or(today)
        .max(today);
    let first = last - days as i64 + 1;
    let date = |d: i64| {
        let (y, m, dd) = crate::activity_history::civil_from_days(d);
        format!("{y:04}-{m:02}-{dd:02}")
    };
    let mut v = AppsView {
        days,
        from: date(first),
        to: date(last),
        ..Default::default()
    };
    let mut apps: std::collections::BTreeMap<&str, (u64, std::collections::BTreeSet<i64>)> =
        Default::default();
    let mut used = std::collections::BTreeSet::new();
    for t in times
        .iter()
        .filter(|t| t.day >= first && t.day <= last && t.secs > 0)
    {
        let a = apps.entry(&t.exe).or_default();
        a.0 += t.secs as u64;
        a.1.insert(t.day);
        used.insert(t.day);
        v.total_secs += t.secs as u64;
    }
    v.days_used = used.len() as u32;
    let total = v.total_secs.max(1) as f64;
    v.apps = apps
        .into_iter()
        .map(|(exe, (secs, ds))| AppShare {
            exe: exe.to_string(),
            secs,
            pct: ((secs as f64 / total * 1000.0).round() / 10.0) as f32,
            days: ds.len() as u32,
        })
        .collect();
    v.apps
        .sort_by(|a, b| b.secs.cmp(&a.secs).then_with(|| a.exe.cmp(&b.exe)));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;
    /// 2026-12-01 00:00 UTC.
    const DEC1: u64 = 1_796_083_200;

    fn t(day: i64, exe: &str, secs: u32) -> AppTime {
        AppTime {
            day,
            exe: exe.into(),
            secs,
        }
    }

    #[test]
    fn program_names_are_file_names() {
        assert_eq!(
            program_name(
                r"C:\Program Files\Microsoft Office\root\Office16\OUTLOOK.EXE",
                true
            )
            .as_deref(),
            Some("outlook.exe")
        );
        assert_eq!(
            program_name("/usr/lib/firefox/firefox", false).as_deref(),
            Some("firefox")
        );
        assert_eq!(
            program_name("/opt/app/App (deleted)", false).as_deref(),
            Some("App"),
            "an updated program keeps its name"
        );
        assert_eq!(program_name(r"C:\Windows\System32\LogonUI.exe", true), None);
        assert_eq!(
            program_name(r"C:\Windows\SystemApps\x\LockApp.exe", true),
            None
        );
        assert_eq!(program_name("", true), None);
        assert_eq!(program_name("/usr/bin/", false), None);
    }

    #[test]
    fn days_follow_the_computers_calendar() {
        let d = local_day(DEC1, 0);
        assert_eq!(crate::activity_history::civil_from_days(d), (2026, 12, 1));
        assert_eq!(local_day(DEC1 - 60, 0), d - 1, "23:59 UTC");
        assert_eq!(local_day(DEC1 - 60, 120), d, "01:59 two hours east");
        assert_eq!(
            local_day(DEC1 + 60, -300),
            d - 1,
            "19:01 the evening before, New York"
        );
    }

    #[test]
    fn time_counts_only_while_the_person_is_there() {
        let mut b = AppBook::default();
        let mut tr = Tracker::default();
        let d = 20_000;
        tr.look(&mut b, 0, d, true, Some("outlook.exe"));
        assert!(b.is_empty(), "the first look only starts the clock");
        tr.look(&mut b, 5_000, d, true, Some("outlook.exe"));
        tr.look(&mut b, 10_000, d, true, Some("chrome.exe"));
        tr.look(&mut b, 15_000, d, false, Some("chrome.exe")); // away: not counted
        tr.look(&mut b, 20_000, d, true, None); // the desktop, no window
        tr.look(&mut b, 25_000, d, true, Some("chrome.exe"));
        // The computer slept for an hour: one long gap counts as 10 s at most.
        tr.look(&mut b, 3_625_000, d + 1, true, Some("chrome.exe"));
        let mut got = b.take();
        got.sort_by(|a, b| (a.day, &a.exe).cmp(&(b.day, &b.exe)));
        assert_eq!(
            got,
            vec![
                t(d, "chrome.exe", 10),
                t(d, "outlook.exe", 5),
                t(d + 1, "chrome.exe", 10)
            ]
        );
        assert!(b.is_empty());
    }

    #[test]
    fn parts_of_seconds_are_carried_over() {
        let mut b = AppBook::default();
        let mut tr = Tracker::default();
        tr.look(&mut b, 0, 1, true, Some("a"));
        for i in 1..=10 {
            tr.look(&mut b, i * 5_100, 1, true, Some("a"));
        }
        assert_eq!(b.take(), vec![t(1, "a", 51)]);
    }

    #[test]
    fn what_could_not_be_sent_is_added_back_and_bounded() {
        let mut b = AppBook::default();
        b.add(5, "a.exe", 10);
        let taken = b.take();
        b.add(5, "a.exe", 3);
        b.put_back(taken);
        assert_eq!(b.take(), vec![t(5, "a.exe", 13)]);

        for i in 0..(MAX_UNSENT as i64 + 10) {
            b.add(i, "a.exe", 1);
        }
        assert_eq!(b.len(), MAX_UNSENT);
        let kept = b.take();
        assert!(kept.iter().all(|x| x.day >= 10), "the oldest days went");
    }

    #[test]
    fn the_relay_drops_what_cant_be_right() {
        let now = DEC1 + 3600;
        let today = (now / DAY) as i64;
        let got = clean(
            vec![
                t(today, " outlook.exe ", 100),
                t(today - KEEP_DAYS - 1, "old.exe", 5),
                t(today + 5, "future.exe", 5),
                t(today, "", 5),
                t(today, "zero.exe", 0),
                t(today, "bad\nname", 5),
                t(today + 1, "ahead.exe", 999_999),
            ],
            now,
        );
        assert_eq!(
            got,
            vec![
                t(today, "outlook.exe", 100),
                t(today + 1, "ahead.exe", 86_400)
            ]
        );
    }

    #[test]
    fn shares_of_the_chosen_days() {
        let now = DEC1 + 12 * 3600;
        let today = (now / DAY) as i64;
        let rows = vec![
            t(today - 70, "ancient.exe", 9999), // outside every window
            t(today - 20, "excel.exe", 2000),
            t(today - 2, "outlook.exe", 3000),
            t(today - 1, "outlook.exe", 3000),
            t(today - 1, "chrome.exe", 2000),
            t(today, "chrome.exe", 1000),
            t(today, "excel.exe", 1000),
        ];
        let v = summarize(&rows, now, 60);
        assert_eq!(v.days, 60);
        assert_eq!(v.to, "2026-12-01");
        assert_eq!(v.from, "2026-10-03");
        assert_eq!(v.total_secs, 12_000);
        assert_eq!(v.days_used, 4);
        let shares: Vec<(&str, f32, u32)> = v
            .apps
            .iter()
            .map(|a| (a.exe.as_str(), a.pct, a.days))
            .collect();
        assert_eq!(
            shares,
            vec![
                ("outlook.exe", 50.0, 2),
                ("chrome.exe", 25.0, 2),
                ("excel.exe", 25.0, 2)
            ]
        );

        let week = summarize(&rows, now, 7);
        assert_eq!(week.total_secs, 10_000);
        assert_eq!(week.apps[0].exe, "outlook.exe");
        assert_eq!(week.apps[0].pct, 60.0);
        assert_eq!(
            week.apps.iter().find(|a| a.exe == "excel.exe").unwrap().pct,
            10.0
        );

        let one = summarize(&rows, now, 0);
        assert_eq!(one.days, 1, "at least today");
        assert_eq!(summarize(&rows, now, 500).days, KEEP_DAYS as u32);
        assert_eq!(summarize(&[], now, 30).apps, vec![]);
    }

    #[test]
    fn a_computer_a_day_ahead_counts_its_today() {
        let now = DEC1 + 23 * 3600; // 23:00 UTC, already tomorrow in Tokyo
        let today = (now / DAY) as i64;
        let rows = [
            t(today + 1, "a.exe", 60),
            t(today - 5, "b.exe", 60),
            t(today - 6, "c.exe", 60),
        ];
        let v = summarize(&rows, now, 7);
        assert_eq!(
            (v.from.as_str(), v.to.as_str()),
            ("2026-11-26", "2026-12-02")
        );
        let names: Vec<&str> = v.apps.iter().map(|a| a.exe.as_str()).collect();
        assert_eq!(names, vec!["a.exe", "b.exe"], "seven days of its calendar");
    }

    /// The program in front on this machine's X display, read like the helper
    /// does (`cargo test -- --ignored x11_foreground --nocapture`).
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn x11_foreground() {
        let mut p = x11::X11Foreground::open().expect("an X11 display");
        let name = p.foreground().unwrap();
        println!("in front: {name:?}");
        assert!(name.is_some(), "a window is in front");
    }

    #[test]
    fn the_demo_person_mostly_reads_mail() {
        let mut p = DemoForeground::default();
        let names: Vec<String> = (0..20).map(|_| p.foreground().unwrap().unwrap()).collect();
        let outlook = names.iter().filter(|n| *n == "outlook.exe").count();
        assert_eq!(outlook, 12);
    }
}
