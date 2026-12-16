//! Mouse and keyboard activity of the person at a computer, so the
//! administrator can see where someone is working ("Sort by activity" in the
//! app and the web admin, the colour behind the OS icon).
//!
//! The helper looks at the pointer position and the pressed keys every
//! [`POLL`] (never at what is typed: only *how many* keys went down) and adds
//! up, per second, how far the pointer travelled (in screen heights, so a 4K
//! and a laptop screen count alike) and how many keys were pressed. The sum
//! of the last [`WINDOW_SECS`] is sent to the relay as
//! [`crate::proto::AgentMsg::Activity`] every [`SEND_EVERY`] when it changed;
//! the relay keeps it in memory while the helper is connected.
//!
//! Input that an administrator injects through Farlink does not count: for
//! [`INJECTED_QUIET`] after it, nothing is measured. A person's own session
//! or a temporary link is someone using the computer, so their input counts
//! ([`counts_as_use`]).
//!
//! For the history (`crate::activity_history` on the relay: when is each
//! computer busy, to find a quiet maintenance window) the same measurements
//! are also added up per wall-clock [`SLOT_SECS`] slot ([`SlotBook`]); the
//! helper sends finished slots as [`crate::proto::AgentMsg::ActivitySlots`]
//! and keeps them (up to [`MAX_UNSENT_SLOTS`]) while the relay is out of reach.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Activity is summed over this many seconds.
pub const WINDOW_SECS: u64 = 300;
/// The helper looks at the pointer and the keys this often.
pub const POLL: Duration = Duration::from_millis(50);
/// The helper sends its activity this often (when it changed).
pub const SEND_EVERY: Duration = Duration::from_secs(5);
/// Nothing is measured this long after Farlink injected input.
pub const INJECTED_QUIET: Duration = Duration::from_millis(1500);
/// One screen height of pointer travel counts like this many key presses.
pub const MOUSE_WEIGHT: f32 = 5.0;
/// A score this high (or more) is shown fully red.
pub const FULL_SCORE: f32 = 1000.0;
/// More pointer travel than this between two looks is a jump (a monitor or
/// desktop switch, a program moving the pointer), not a hand: counted as this.
const MAX_STEP: f64 = 1.5;

/// The last [`WINDOW_SECS`] of mouse and keyboard use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    /// How far the pointer travelled, in screen heights.
    pub mouse: f32,
    /// How many keys were pressed.
    pub keys: u32,
}

impl Activity {
    /// One number to sort by: key presses plus [`MOUSE_WEIGHT`] per screen height.
    pub fn score(&self) -> f32 {
        self.keys as f32 + MOUSE_WEIGHT * self.mouse.max(0.0)
    }

    /// 0 (nobody touched anything) to 1 (very busy), on a log scale so a few
    /// key presses already show and very busy computers still differ.
    pub fn level(&self) -> f32 {
        let s = self.score();
        if s <= 0.0 {
            return 0.0;
        }
        ((1.0 + s).ln() / (1.0 + FULL_SCORE).ln()).clamp(0.0, 1.0)
    }

    /// Colour behind the OS icon: near black when inactive, through deep blue to
    /// bright sky blue when very busy (`web/admin.js` `activityColor` does the
    /// same). Not red: red means "something is wrong" everywhere else, and a busy
    /// computer is not a problem.
    pub fn rgb(&self) -> [u8; 3] {
        activity_rgb(self.level())
    }

    /// "4.2 screens of mouse · 120 keys in the last 5 min".
    pub fn describe(&self) -> String {
        if self.score() <= 0.0 {
            return "No mouse or keyboard use in the last 5 min".into();
        }
        let keys = if self.keys == 1 {
            "1 key".to_string()
        } else {
            format!("{} keys", self.keys)
        };
        format!(
            "Mouse moved {:.1} screens · {keys} in the last 5 min",
            self.mouse
        )
    }
}

/// [`Activity::rgb`] for a level 0–1.
pub fn activity_rgb(level: f32) -> [u8; 3] {
    let l = level.clamp(0.0, 1.0);
    let lerp = |a: f32, b: f32| (a + (b - a) * l).round() as u8;
    [lerp(14.0, 56.0), lerp(14.0, 189.0), lerp(16.0, 248.0)]
}

/// Which keys are down: one bit per key code (X11 keycode / Windows VK).
pub type Keys = [u64; 4];

/// One look at the pointer and keyboard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub x: i32,
    pub y: i32,
    /// Height of the screen in pixels (pointer travel is counted in these).
    pub screen_h: u32,
    pub keys: Keys,
}

/// Counts pointer travel and key presses per second and sums the last
/// [`WINDOW_SECS`]. Pure: fed with [`Probe`]s and the time.
#[derive(Debug, Default)]
pub struct Meter {
    /// (second, screen heights, keys), oldest first.
    seconds: VecDeque<(u64, f64, u32)>,
    last: Option<Probe>,
}

impl Meter {
    /// One more look at second `now`. `probe` is `None` when the pointer and
    /// keys could not be read (the next look starts over); `injected`: Farlink
    /// moved the pointer or pressed keys just now, so this look only becomes
    /// the new starting point. Returns what this look added: (screen heights,
    /// key presses).
    pub fn observe(&mut self, now: u64, probe: Option<Probe>, injected: bool) -> (f64, u32) {
        let mut added = (0.0, 0);
        let Some(p) = probe else {
            self.last = None;
            return added;
        };
        if let Some(last) = self.last.replace(p)
            && !injected
        {
            let h = p.screen_h.max(1) as f64;
            let (dx, dy) = ((p.x - last.x) as f64, (p.y - last.y) as f64);
            let travel = ((dx * dx + dy * dy).sqrt() / h).min(MAX_STEP);
            let pressed: u32 = p
                .keys
                .iter()
                .zip(last.keys.iter())
                .map(|(now, before)| (now & !before).count_ones())
                .sum();
            if travel > 0.0 || pressed > 0 {
                added = (travel, pressed);
                match self.seconds.back_mut() {
                    Some(s) if s.0 == now => {
                        s.1 += travel;
                        s.2 += pressed;
                    }
                    _ => self.seconds.push_back((now, travel, pressed)),
                }
            }
        }
        self.forget(now);
        added
    }

    fn forget(&mut self, now: u64) {
        while self
            .seconds
            .front()
            .is_some_and(|s| s.0 + WINDOW_SECS <= now)
        {
            self.seconds.pop_front();
        }
    }

    /// The sum of the last [`WINDOW_SECS`] up to second `now`.
    pub fn total(&mut self, now: u64) -> Activity {
        self.forget(now);
        let (mouse, keys) = self
            .seconds
            .iter()
            .fold((0.0, 0), |(m, k), s| (m + s.1, k + s.2));
        Activity {
            mouse: (mouse * 10.0).round() as f32 / 10.0,
            keys,
        }
    }
}

// ------------------------------------------------------------ input injected by Farlink

fn epoch() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Milliseconds after [`epoch`] (+1, so 0 = never) of the last injected input.
static INJECTED_AT: AtomicU64 = AtomicU64::new(0);

/// Farlink is about to move the pointer or press a key on this computer.
pub fn note_injected() {
    INJECTED_AT.store(epoch().elapsed().as_millis() as u64 + 1, Ordering::Relaxed);
}

/// Does input injected for this viewer count as someone using the computer?
/// An administrator's doesn't (looking after a computer is not its normal
/// use); a person's own session or a temporary link does. An older relay that
/// doesn't say who connected: not counted.
pub fn counts_as_use(by: &crate::proto::ConnectedBy) -> bool {
    use crate::proto::ConnectedBy;
    matches!(by, ConnectedBy::Person { .. } | ConnectedBy::Link { .. })
}

/// Did Farlink inject input within [`INJECTED_QUIET`]?
pub fn injected_recently() -> bool {
    let at = INJECTED_AT.load(Ordering::Relaxed);
    at != 0 && epoch().elapsed().as_millis() as u64 + 1 - at < INJECTED_QUIET.as_millis() as u64
}

// ------------------------------------------------------------ the helper's watcher

/// Reads the pointer position and the pressed keys.
pub trait InputProbe: Send {
    fn probe(&mut self) -> Option<Probe>;
}

/// Activity measured on a background thread (one per helper process).
#[derive(Clone)]
pub struct Watch {
    meter: Arc<Mutex<Meter>>,
    book: Arc<Mutex<SlotBook>>,
    working: Arc<std::sync::atomic::AtomicBool>,
    /// Unix second of the last mouse or keyboard use that counted (0 = none yet).
    last_use: Arc<AtomicU64>,
    start: Instant,
}

impl Watch {
    /// Starts watching this computer (or the demo computer's pretend user).
    pub fn start(demo: bool) -> Watch {
        let w = Watch {
            meter: Arc::default(),
            book: Arc::default(),
            working: Arc::default(),
            last_use: Arc::default(),
            start: Instant::now(),
        };
        let w2 = w.clone();
        let spawned = std::thread::Builder::new()
            .name("activity".into())
            .spawn(move || {
                loop {
                    match open_probe(demo) {
                        Ok(probe) => w2.run(probe),
                        Err(e) => log::debug!("activity: {e:#}"),
                    }
                    w2.working.store(false, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_secs(30));
                }
            });
        if let Err(e) = spawned {
            log::warn!("activity: {e}");
        }
        w
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_secs()
    }

    /// Looks every [`POLL`] while the probe keeps answering (a probe that
    /// fails for a minute is opened again).
    fn run(&self, mut probe: Box<dyn InputProbe>) {
        let mut failed_since: Option<Instant> = None;
        let mut offset = (Instant::now(), local_offset_minutes());
        loop {
            let p = probe.probe();
            if p.is_some() {
                failed_since = None;
                self.working.store(true, Ordering::Relaxed);
            } else if failed_since.get_or_insert_with(Instant::now).elapsed()
                > Duration::from_secs(60)
            {
                return;
            }
            let now = self.now();
            let (mouse, keys) = self
                .meter
                .lock()
                .unwrap()
                .observe(now, p, injected_recently());
            if mouse > 0.0 || keys > 0 {
                self.last_use.store(unix_now(), Ordering::Relaxed);
                if offset.0.elapsed() > Duration::from_secs(60) {
                    offset = (Instant::now(), local_offset_minutes());
                }
                self.book
                    .lock()
                    .unwrap()
                    .add(unix_now(), offset.1, mouse, keys);
            }
            std::thread::sleep(POLL);
        }
    }

    /// The last 5 minutes, or `None` while nothing can be measured (no
    /// display yet, an older system).
    pub fn current(&self) -> Option<Activity> {
        if !self.working.load(Ordering::Relaxed) {
            return None;
        }
        let now = self.now();
        Some(self.meter.lock().unwrap().total(now))
    }
}

impl Watch {
    /// Seconds since the person here last used the mouse or keyboard
    /// (Farlink's administrators' input doesn't count); `None` = not since the
    /// helper started, or it can't be measured.
    pub fn idle_secs(&self) -> Option<u64> {
        match self.last_use.load(Ordering::Relaxed) {
            0 => None,
            at => Some(unix_now().saturating_sub(at)),
        }
    }

    /// Slots of the history that are over, to send to the relay (oldest first).
    pub fn take_slots(&self) -> Vec<Slot> {
        self.book.lock().unwrap().take_finished(unix_now())
    }

    /// Slots that [`Self::take_slots`] gave but could not be sent: kept for
    /// the next connection.
    pub fn put_back(&self, slots: Vec<Slot>) {
        self.book.lock().unwrap().put_back(slots);
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ------------------------------------------------------------ history slots

/// The history counts activity in slots this long (wall clock, from the hour).
pub const SLOT_SECS: u64 = 600;
/// Finished slots the helper keeps while the relay is out of reach (a week).
pub const MAX_UNSENT_SLOTS: usize = 7 * 24 * 3600 / SLOT_SECS as usize;

/// Mouse and keyboard use in one [`SLOT_SECS`] slot.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Slot {
    /// When it starts, Unix seconds (a multiple of [`SLOT_SECS`]).
    pub start: u64,
    /// The computer's clock: minutes ahead of UTC then (negative west of it).
    pub offset: i32,
    /// Pointer travel, screen heights.
    pub mouse: f32,
    /// Key presses.
    pub keys: u32,
}

impl Slot {
    /// [`Activity::score`] of this slot.
    pub fn score(&self) -> f32 {
        Activity {
            mouse: self.mouse,
            keys: self.keys,
        }
        .score()
    }
}

/// Slots being filled and slots finished but not sent yet, oldest first.
/// Pure: given the time.
#[derive(Debug, Default)]
pub struct SlotBook {
    slots: VecDeque<Slot>,
}

impl SlotBook {
    /// Adds pointer travel and key presses at Unix second `unix`.
    pub fn add(&mut self, unix: u64, offset: i32, mouse: f64, keys: u32) {
        let start = unix - unix % SLOT_SECS;
        let slot = match self.slots.iter_mut().rev().find(|s| s.start == start) {
            Some(s) => s,
            None => {
                self.slots.push_back(Slot {
                    start,
                    offset,
                    mouse: 0.0,
                    keys: 0,
                });
                // The clock was set back: keep them in order.
                self.slots.make_contiguous().sort_by_key(|s| s.start);
                self.trim();
                self.slots.iter_mut().find(|s| s.start == start).unwrap()
            }
        };
        slot.offset = offset;
        slot.mouse = ((slot.mouse as f64 + mouse) * 100.0).round() as f32 / 100.0;
        slot.keys = slot.keys.saturating_add(keys);
    }

    /// Takes the slots that ended by `unix` (the one still running stays).
    pub fn take_finished(&mut self, unix: u64) -> Vec<Slot> {
        let n = self
            .slots
            .iter()
            .take_while(|s| s.start + SLOT_SECS <= unix)
            .count();
        self.slots.drain(..n).collect()
    }

    /// Slots that could not be sent go back in front.
    pub fn put_back(&mut self, slots: Vec<Slot>) {
        for s in slots.into_iter().rev() {
            if !self.slots.iter().any(|x| x.start == s.start) {
                self.slots.push_front(s);
            }
        }
        self.slots.make_contiguous().sort_by_key(|s| s.start);
        self.trim();
    }

    /// Oldest ones go first when the relay has been away too long.
    fn trim(&mut self) {
        while self.slots.len() > MAX_UNSENT_SLOTS + 1 {
            self.slots.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

/// How many minutes this computer's clock is ahead of UTC right now.
pub fn local_offset_minutes() -> i32 {
    #[cfg(unix)]
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return 0;
        }
        (tm.tm_gmtoff / 60) as i32
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Time::{GetTimeZoneInformation, TIME_ZONE_INFORMATION};
        let mut tz: TIME_ZONE_INFORMATION = std::mem::zeroed();
        // 2 = TIME_ZONE_ID_DAYLIGHT; Bias is minutes *behind* UTC.
        let bias = match GetTimeZoneInformation(&mut tz) {
            2 => tz.Bias + tz.DaylightBias,
            u32::MAX => return 0,
            _ => tz.Bias + tz.StandardBias,
        };
        -bias
    }
    #[cfg(not(any(unix, windows)))]
    0
}

fn open_probe(demo: bool) -> anyhow::Result<Box<dyn InputProbe>> {
    if demo {
        return Ok(Box::new(DemoProbe::default()));
    }
    #[cfg(target_os = "linux")]
    return Ok(Box::new(x11::X11Probe::open()?));
    #[cfg(windows)]
    return Ok(Box::new(win::WinProbe::default()));
    #[cfg(not(any(target_os = "linux", windows)))]
    anyhow::bail!("not available on this system")
}

/// The demo computer's pretend user: moves the pointer around in a circle
/// and presses a key now and then.
#[derive(Default)]
pub struct DemoProbe {
    n: u64,
}

impl InputProbe for DemoProbe {
    fn probe(&mut self) -> Option<Probe> {
        self.n += 1;
        let a = self.n as f64 * 0.05;
        let mut keys = [0; 4];
        if self.n % 30 < 2 {
            keys[0] = 1 << 38; // "a", pressed about every 1.5 s
        }
        Some(Probe {
            x: 800 + (a.cos() * 200.0) as i32,
            y: 450 + (a.sin() * 200.0) as i32,
            screen_h: 900,
            keys,
        })
    }
}

#[cfg(target_os = "linux")]
mod x11 {
    use super::{InputProbe, Keys, Probe};
    use anyhow::{Context, Result};
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    /// X11: `QueryPointer` and `QueryKeymap` on its own connection.
    pub struct X11Probe {
        conn: RustConnection,
        root: u32,
        screen_h: u32,
    }

    impl X11Probe {
        pub fn open() -> Result<X11Probe> {
            let (conn, n) = x11rb::connect(None).context("cannot open the X11 display")?;
            let s = &conn.setup().roots[n];
            let (root, screen_h) = (s.root, s.height_in_pixels as u32);
            Ok(X11Probe {
                conn,
                root,
                screen_h,
            })
        }
    }

    impl InputProbe for X11Probe {
        fn probe(&mut self) -> Option<Probe> {
            let pointer = self.conn.query_pointer(self.root).ok()?;
            let keymap = self.conn.query_keymap().ok()?;
            let (pointer, keymap) = (pointer.reply().ok()?, keymap.reply().ok()?);
            let mut keys: Keys = [0; 4];
            for (i, byte) in keymap.keys.iter().enumerate() {
                keys[i / 8] |= (*byte as u64) << ((i % 8) * 8);
            }
            Some(Probe {
                x: pointer.root_x as i32,
                y: pointer.root_y as i32,
                screen_h: self.screen_h,
                keys,
            })
        }
    }
}

#[cfg(windows)]
pub(crate) mod win {
    //! Windows: `GetCursorPos` + `GetAsyncKeyState` on the desktop that gets
    //! input (the thread follows it: lock screen, UAC). Never run on real
    //! Windows yet.
    use super::{InputProbe, Keys, Probe};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{GENERIC_ALL, POINT};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, HDESK, OpenInputDesktop, SetThreadDesktop,
    };
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CYSCREEN,
    };

    #[derive(Default)]
    pub struct WinProbe {
        desk: InputDesktop,
    }

    /// Keeps the calling thread on the desktop that gets input (looked at
    /// again once a second, or at once after [`InputDesktop::lost`]).
    pub struct InputDesktop {
        desk: HDESK,
        followed: Option<Instant>,
    }

    impl Default for InputDesktop {
        fn default() -> Self {
            InputDesktop {
                desk: std::ptr::null_mut(),
                followed: None,
            }
        }
    }

    // The desktop handle is only used on the thread that follows it.
    unsafe impl Send for InputDesktop {}

    impl InputDesktop {
        /// Moves this thread to the input desktop when it is time to look.
        pub fn follow(&mut self) {
            if self
                .followed
                .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
            {
                self.follow_now();
            }
        }

        /// Look again on the next [`InputDesktop::follow`].
        pub fn lost(&mut self) {
            self.followed = None;
        }

        fn follow_now(&mut self) {
            unsafe {
                let desk = OpenInputDesktop(0, 0, GENERIC_ALL);
                if desk.is_null() {
                    return;
                }
                if SetThreadDesktop(desk) != 0 {
                    if !self.desk.is_null() {
                        CloseDesktop(self.desk);
                    }
                    self.desk = desk;
                } else {
                    CloseDesktop(desk);
                }
            }
            self.followed = Some(Instant::now());
        }
    }

    impl InputProbe for WinProbe {
        fn probe(&mut self) -> Option<Probe> {
            self.desk.follow();
            let mut pos = POINT { x: 0, y: 0 };
            if unsafe { GetCursorPos(&mut pos) } == 0 {
                self.desk.lost();
                return None;
            }
            let mut keys: Keys = [0; 4];
            // Keyboard keys only (1–6 are mouse buttons). Down now, or pressed
            // and let go again since the last look.
            for vk in 8..=254i32 {
                let state = unsafe { GetAsyncKeyState(vk) } as u16;
                if state & 0x8001 != 0 {
                    keys[vk as usize / 64] |= 1 << (vk % 64);
                }
            }
            let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(1) as u32;
            Some(Probe {
                x: pos.x,
                y: pos.y,
                screen_h,
                keys,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: i32, y: i32, keys: &[usize]) -> Option<Probe> {
        let mut k: Keys = [0; 4];
        for &key in keys {
            k[key / 64] |= 1 << (key % 64);
        }
        Some(Probe {
            x,
            y,
            screen_h: 1000,
            keys: k,
        })
    }

    #[test]
    fn observe_says_what_it_added() {
        let mut m = Meter::default();
        assert_eq!(
            m.observe(0, at(0, 0, &[]), false),
            (0.0, 0),
            "first look: nothing to compare"
        );
        assert_eq!(m.observe(0, at(0, 500, &[7]), false), (0.5, 1));
        assert_eq!(
            m.observe(1, at(0, 0, &[]), true),
            (0.0, 0),
            "injected: not counted"
        );
        assert_eq!(m.observe(1, None, false), (0.0, 0));
    }

    #[test]
    fn slots_follow_the_wall_clock_and_only_finished_ones_are_taken() {
        let mut b = SlotBook::default();
        let t0 = 1_700_000_400; // a multiple of 600
        assert_eq!(t0 % SLOT_SECS, 0);
        b.add(t0 + 5, 120, 0.5, 3);
        b.add(t0 + 599, 120, 0.25, 1);
        b.add(t0 + 600, 120, 1.0, 0);
        assert!(
            b.take_finished(t0 + 599).is_empty(),
            "the first slot is still running"
        );
        let done = b.take_finished(t0 + 600);
        assert_eq!(
            done,
            vec![Slot {
                start: t0,
                offset: 120,
                mouse: 0.75,
                keys: 4
            }]
        );
        assert_eq!(b.len(), 1, "the running slot stays");
        assert!(b.take_finished(t0 + 1199).is_empty());
        assert_eq!(b.take_finished(t0 + 1200)[0].start, t0 + 600);
        assert!(b.is_empty());
    }

    #[test]
    fn slots_that_could_not_be_sent_go_back_in_order() {
        let mut b = SlotBook::default();
        let t0 = 6_000_000;
        b.add(t0, 0, 0.0, 1);
        b.add(t0 + 600, 0, 0.0, 2);
        let taken = b.take_finished(t0 + 1200);
        assert_eq!(taken.len(), 2);
        b.add(t0 + 1200, 0, 0.0, 3);
        b.put_back(taken.clone());
        b.put_back(taken); // twice: still once each
        let all = b.take_finished(t0 + 1800);
        let keys: Vec<u32> = all.iter().map(|s| s.keys).collect();
        assert_eq!(keys, vec![1, 2, 3]);
    }

    #[test]
    fn a_clock_set_back_keeps_slots_in_order() {
        let mut b = SlotBook::default();
        let t0 = 6_000_000;
        b.add(t0 + 1200, 0, 0.0, 1);
        b.add(t0, 0, 0.0, 2);
        b.add(t0 + 1200, 0, 0.0, 1);
        let all = b.take_finished(t0 + 1800);
        assert_eq!(
            all.iter().map(|s| (s.start, s.keys)).collect::<Vec<_>>(),
            vec![(t0, 2), (t0 + 1200, 2)]
        );
    }

    #[test]
    fn at_most_a_week_waits_for_the_relay() {
        let mut b = SlotBook::default();
        let t0 = 6_000_000;
        for i in 0..(MAX_UNSENT_SLOTS as u64 + 50) {
            b.add(t0 + i * SLOT_SECS, 0, 0.0, 1);
        }
        assert_eq!(b.len(), MAX_UNSENT_SLOTS + 1);
        let all = b.take_finished(u64::MAX / 2);
        assert_eq!(all[0].start, t0 + 49 * SLOT_SECS, "the oldest went first");
    }

    #[test]
    fn only_people_and_links_count_as_using_the_computer() {
        use crate::proto::ConnectedBy;
        assert!(counts_as_use(&ConnectedBy::Person { name: "ana".into() }));
        assert!(counts_as_use(&ConnectedBy::Link {
            label: String::new()
        }));
        for assistant in [false, true] {
            for name in ["", "Bob Jones"] {
                assert!(!counts_as_use(&ConnectedBy::Admin {
                    assistant,
                    name: name.into()
                }));
            }
        }
        assert!(!counts_as_use(&ConnectedBy::Unknown));
    }

    #[test]
    fn the_local_offset_is_a_real_time_zone() {
        let o = local_offset_minutes();
        assert!((-14 * 60..=14 * 60).contains(&o), "{o}");
    }

    #[test]
    fn pointer_travel_is_counted_in_screen_heights() {
        let mut m = Meter::default();
        m.observe(0, at(0, 0, &[]), false);
        m.observe(0, at(300, 400, &[]), false); // 500 px = half a screen
        m.observe(1, at(300, 900, &[]), false);
        assert_eq!(
            m.total(1),
            Activity {
                mouse: 1.0,
                keys: 0
            }
        );
    }

    #[test]
    fn a_key_counts_once_when_it_goes_down() {
        let mut m = Meter::default();
        m.observe(0, at(0, 0, &[]), false);
        m.observe(0, at(0, 0, &[38]), false);
        m.observe(0, at(0, 0, &[38]), false); // still held: not again
        m.observe(0, at(0, 0, &[38, 200]), false); // a second key, high bit set
        m.observe(1, at(0, 0, &[]), false);
        m.observe(1, at(0, 0, &[38]), false); // pressed again
        assert_eq!(
            m.total(1),
            Activity {
                mouse: 0.0,
                keys: 3
            }
        );
    }

    #[test]
    fn only_the_last_five_minutes_count() {
        let mut m = Meter::default();
        m.observe(0, at(0, 0, &[]), false);
        m.observe(0, at(0, 1000, &[]), false);
        m.observe(100, at(0, 0, &[]), false);
        assert_eq!(m.total(100).mouse, 2.0);
        assert_eq!(m.total(WINDOW_SECS - 1).mouse, 2.0);
        assert_eq!(m.total(WINDOW_SECS).mouse, 1.0, "the first second is gone");
        assert_eq!(m.total(100 + WINDOW_SECS), Activity::default());
    }

    #[test]
    fn farlinks_own_input_and_jumps_do_not_count_as_a_person() {
        let mut m = Meter::default();
        m.observe(0, at(0, 0, &[]), false);
        // Someone controls this computer through Farlink: nothing counted ...
        m.observe(0, at(500, 0, &[5]), true);
        m.observe(0, at(900, 0, &[5, 6]), true);
        assert_eq!(m.total(0), Activity::default());
        // ... and the measuring goes on from where that left the pointer.
        m.observe(1, at(1000, 0, &[5, 6]), false);
        assert_eq!(
            m.total(1),
            Activity {
                mouse: 0.1,
                keys: 0
            }
        );
        // A look that failed starts over instead of counting the gap.
        m.observe(2, None, false);
        m.observe(2, at(0, 0, &[]), false);
        assert_eq!(m.total(2).mouse, 0.1);
        // A pointer jump far across the screen counts as at most MAX_STEP.
        m.observe(3, at(0, 50_000, &[]), false);
        assert_eq!(m.total(3).mouse, 1.6);
    }

    #[test]
    fn injected_input_quiets_the_meter_for_a_moment() {
        note_injected();
        assert!(injected_recently());
    }

    #[test]
    fn score_level_and_colour() {
        let none = Activity::default();
        assert_eq!(none.level(), 0.0);
        assert_eq!(none.rgb(), [14, 14, 16], "inactive = black");
        let typing = Activity {
            mouse: 0.0,
            keys: 10,
        };
        let wiggling = Activity {
            mouse: 20.0,
            keys: 0,
        };
        let busy = Activity {
            mouse: 100.0,
            keys: 800,
        };
        assert_eq!(wiggling.score(), 100.0);
        assert!(
            none.level() < typing.level()
                && typing.level() < wiggling.level()
                && wiggling.level() < busy.level()
        );
        assert!(
            typing.level() > 0.25,
            "a few keys already show: {}",
            typing.level()
        );
        assert_eq!(busy.level(), 1.0);
        assert_eq!(busy.rgb(), [56, 189, 248], "very busy = sky blue");
        let mid = wiggling.rgb();
        assert!(mid[2] > 100 && mid[2] > mid[0], "{mid:?}");
        assert!(none.describe().starts_with("No mouse"));
        assert_eq!(
            Activity {
                mouse: 4.3,
                keys: 1
            }
            .describe(),
            "Mouse moved 4.3 screens · 1 key in the last 5 min"
        );
    }

    /// Real X11 (needs a display): the probe reads the pointer and keyboard.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn x11_activity_probe() {
        let mut p = x11::X11Probe::open().expect("X11 display");
        let probe = p.probe().expect("pointer and keys");
        assert!(probe.screen_h > 0);
    }

    #[test]
    fn the_demo_user_is_busy_after_a_while() {
        let mut m = Meter::default();
        let mut p = DemoProbe::default();
        for i in 0..200 {
            m.observe(i / 20, p.probe(), false);
        }
        let a = m.total(10);
        assert!(a.mouse > 1.0 && a.keys >= 5, "{a:?}");
    }
}
