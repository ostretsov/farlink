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
//! Input that Farlink itself injects (someone controlling the computer)
//! does not count: for [`INJECTED_QUIET`] after it, nothing is measured.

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

    /// Colour behind the OS icon: black when inactive, through dark red to
    /// bright red when very busy (`web/admin.js` `activityColor` does the same).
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
    [lerp(14.0, 240.0), lerp(14.0, 40.0), lerp(16.0, 36.0)]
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
    /// the new starting point.
    pub fn observe(&mut self, now: u64, probe: Option<Probe>, injected: bool) {
        let Some(p) = probe else {
            self.last = None;
            return;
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
    working: Arc<std::sync::atomic::AtomicBool>,
    start: Instant,
}

impl Watch {
    /// Starts watching this computer (or the demo computer's pretend user).
    pub fn start(demo: bool) -> Watch {
        let w = Watch {
            meter: Arc::default(),
            working: Arc::default(),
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
            self.meter
                .lock()
                .unwrap()
                .observe(now, p, injected_recently());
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
mod win {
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

    pub struct WinProbe {
        desk: HDESK,
        followed: Option<Instant>,
    }

    impl Default for WinProbe {
        fn default() -> Self {
            WinProbe {
                desk: std::ptr::null_mut(),
                followed: None,
            }
        }
    }

    // The desktop handle is only used on the activity thread.
    unsafe impl Send for WinProbe {}

    impl WinProbe {
        fn follow_input_desktop(&mut self) {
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
            if self
                .followed
                .is_none_or(|t| t.elapsed() > Duration::from_secs(1))
            {
                self.follow_input_desktop();
            }
            let mut pos = POINT { x: 0, y: 0 };
            if unsafe { GetCursorPos(&mut pos) } == 0 {
                self.followed = None;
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
        assert_eq!(busy.rgb(), [240, 40, 36], "very busy = red");
        let mid = wiggling.rgb();
        assert!(mid[0] > 100 && mid[1] < 40, "{mid:?}");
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
