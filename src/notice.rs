//! "Someone connected": when a session opens, the person at the computer gets
//! a small, quiet notice saying who it is ([`crate::proto::ConnectedBy`], sent
//! by the relay in `AgentMsg::OpenSession`) and whether they can only watch
//! or also use the mouse and keyboard.
//!
//! Only Windows shows it, the same way as Locate's "thank you": a tray balloon
//! (a Windows notification) without sound, from a tray icon that is there only
//! while the notice is ([`NOTICE_FOR`]). Other systems only log it for now
//! ([`show`]). [`Notices`] keeps the same viewer from being announced again
//! and again, and never announces the administrator's AI assistant
//! (`farlink mcp`): it does checks and background commands, often without
//! touching the screen, and shouldn't distract the person.

use crate::proto::ConnectedBy;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The same viewer (and the same view-only/control) is not announced again
/// within this time.
pub const REPEAT_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long the notice's tray icon stays (Windows hides the balloon itself
/// after a few seconds).
pub const NOTICE_FOR: Duration = Duration::from_secs(30);
/// Windows' limits for a balloon's title and text, in UTF-16 units (without
/// the closing zero).
pub const TITLE_MAX: usize = 63;
pub const TEXT_MAX: usize = 255;

/// The notice's text, as the person at the computer reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub text: String,
}

impl Notice {
    pub fn connected(by: &ConnectedBy, view_only: bool) -> Notice {
        let title = match by {
            ConnectedBy::Unknown => "Someone connected".to_string(),
            ConnectedBy::Admin { assistant: false } => "Your administrator connected".to_string(),
            ConnectedBy::Admin { assistant: true } => {
                "Your administrator's AI assistant connected".to_string()
            }
            ConnectedBy::Person { name } if name.trim().is_empty() => {
                "Someone connected".to_string()
            }
            ConnectedBy::Person { name } => format!("{} connected", name.trim()),
            ConnectedBy::Link { label } if label.trim().is_empty() => {
                "Someone with a temporary link connected".to_string()
            }
            ConnectedBy::Link { label } => format!("{} connected (temporary link)", label.trim()),
        };
        let text = if view_only {
            "They can see your screen through Farlink."
        } else {
            "They can see your screen and use the mouse and keyboard through Farlink."
        };
        Notice {
            title: shorten(&title, TITLE_MAX),
            text: shorten(text, TEXT_MAX),
        }
    }
}

/// `text` cut to `max` UTF-16 units, ending in "…" when it was cut.
pub fn shorten(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        if used + c.len_utf16() > max - 1 {
            break;
        }
        used += c.len_utf16();
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out.push('…');
    out
}

/// Which sessions get a notice: each viewer once per [`REPEAT_AFTER`], the
/// AI assistant never.
#[derive(Default)]
pub struct Notices {
    last: HashMap<(ConnectedBy, bool), Instant>,
}

impl Notices {
    /// A session opened at `now`: the notice to show, or `None` when the same
    /// viewer was announced a moment ago or it is the AI assistant.
    pub fn opened(&mut self, by: &ConnectedBy, view_only: bool, now: Instant) -> Option<Notice> {
        if matches!(by, ConnectedBy::Admin { assistant: true }) {
            log::info!("no notice: the administrator's AI assistant connected");
            return None;
        }
        self.last
            .retain(|_, at| now.saturating_duration_since(*at) < REPEAT_AFTER);
        let key = (by.clone(), view_only);
        if self.last.contains_key(&key) {
            return None;
        }
        self.last.insert(key, now);
        Some(Notice::connected(by, view_only))
    }
}

/// Shows the notice (Windows), without waiting for it.
pub fn show(notice: &Notice) {
    log::info!("notice: {} — {}", notice.title, notice.text);
    #[cfg(windows)]
    win::show(notice.clone());
}

#[cfg(windows)]
mod win {
    //! A tray icon of its own on its own thread, with the balloon; removed
    //! after [`super::NOTICE_FOR`] or once the balloon goes away. Never run
    //! on real Windows yet.

    use super::{NOTICE_FOR, Notice};
    use crate::desktop::windows::wide;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_NOSOUND, NIM_ADD, NIM_DELETE,
        NIN_BALLOONTIMEOUT, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, MSG, PostQuitMessage, RegisterClassW, SM_CXSMICON, SetTimer,
        TranslateMessage, WM_APP, WM_DESTROY, WM_TIMER, WNDCLASSW,
    };

    const WM_TRAY: u32 = WM_APP + 3;
    const ICON_ID: u32 = 8;
    /// Right after sign-in Explorer may not be up yet; a notice later than
    /// this would be about a session long started.
    const ADD_FOR: Duration = Duration::from_secs(15);

    pub fn show(notice: Notice) {
        let _ = std::thread::Builder::new()
            .name("notice".into())
            .spawn(move || unsafe { run(notice) });
    }

    fn copy_into(dst: &mut [u16], text: &str) {
        let room = dst.len() - 1;
        for (d, c) in dst.iter_mut().take(room).zip(text.encode_utf16()) {
            *d = c;
        }
    }

    unsafe fn run(notice: Notice) {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide("FarlinkNotice");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            // Fails harmlessly when an earlier notice registered it.
            RegisterClassW(&wc);
            let title = wide("Farlink notice");
            let hwnd = CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                log::warn!("notice: could not create its window");
                return;
            }
            let size = GetSystemMetrics(SM_CXSMICON).clamp(16, 64) as u32;
            let icon = crate::tray::icon_from_rgba(crate::tray::icon::rgba(size), size);
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = ICON_ID;
            nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_INFO;
            nid.uCallbackMessage = WM_TRAY;
            nid.hIcon = icon;
            copy_into(&mut nid.szTip, &format!("Farlink: {}", notice.title));
            // Quiet, like Locate's: no sound.
            nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
            copy_into(&mut nid.szInfoTitle, &notice.title);
            copy_into(&mut nid.szInfo, &notice.text);
            let started = Instant::now();
            while Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
                if started.elapsed() >= ADD_FOR {
                    log::info!("notice: no tray to show it in (nobody signed in?)");
                    DestroyWindow(hwnd);
                    DestroyIcon(icon);
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            SetTimer(hwnd, 1, NOTICE_FOR.as_millis() as u32, None);
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            DestroyIcon(icon);
        }
    }

    unsafe fn remove(hwnd: HWND) {
        unsafe {
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = ICON_ID;
            Shell_NotifyIconW(NIM_DELETE, &nid);
            DestroyWindow(hwnd);
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            match msg {
                WM_TIMER => {
                    remove(hwnd);
                    0
                }
                WM_TRAY
                    if matches!(
                        (lparam & 0xffff) as u32,
                        NIN_BALLOONTIMEOUT | NIN_BALLOONUSERCLICK
                    ) =>
                {
                    remove(hwnd);
                    0
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    0
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn admin() -> ConnectedBy {
        ConnectedBy::Admin { assistant: false }
    }

    #[test]
    fn the_notice_says_who_connected() {
        let title = |by: ConnectedBy| Notice::connected(&by, false).title;
        assert_eq!(title(admin()), "Your administrator connected");
        assert_eq!(
            title(ConnectedBy::Admin { assistant: true }),
            "Your administrator's AI assistant connected"
        );
        assert_eq!(
            title(ConnectedBy::Person {
                name: " Anna ".into()
            }),
            "Anna connected"
        );
        assert_eq!(
            title(ConnectedBy::Person { name: "".into() }),
            "Someone connected"
        );
        assert_eq!(
            title(ConnectedBy::Link { label: "".into() }),
            "Someone with a temporary link connected"
        );
        assert_eq!(
            title(ConnectedBy::Link {
                label: "IT support".into()
            }),
            "IT support connected (temporary link)"
        );
        assert_eq!(title(ConnectedBy::Unknown), "Someone connected");
    }

    #[test]
    fn the_notice_says_whether_they_can_use_the_computer() {
        let watch = Notice::connected(&admin(), true).text;
        let control = Notice::connected(&admin(), false).text;
        assert!(
            watch.contains("see your screen") && !watch.contains("mouse"),
            "{watch}"
        );
        assert!(control.contains("mouse and keyboard"), "{control}");
    }

    #[test]
    fn every_notice_fits_in_a_windows_balloon() {
        let long = "Ж".repeat(200);
        for by in [
            ConnectedBy::Unknown,
            admin(),
            ConnectedBy::Admin { assistant: true },
            ConnectedBy::Person { name: long.clone() },
            ConnectedBy::Link {
                label: long.clone(),
            },
            ConnectedBy::Link {
                label: "😀".repeat(100),
            },
        ] {
            for view_only in [false, true] {
                let n = Notice::connected(&by, view_only);
                assert!(n.title.encode_utf16().count() <= TITLE_MAX, "{}", n.title);
                assert!(n.text.encode_utf16().count() <= TEXT_MAX, "{}", n.text);
            }
        }
        let cut = Notice::connected(&ConnectedBy::Person { name: long }, false).title;
        assert!(cut.starts_with("ЖЖЖ") && cut.ends_with('…'), "{cut}");
    }

    #[test]
    fn shorten_keeps_short_text_and_whole_characters() {
        assert_eq!(shorten("hello", 5), "hello");
        assert_eq!(shorten("hello world", 7), "hello…");
        // A character made of two UTF-16 units is never split.
        let s = shorten("ab😀cd", 4);
        assert_eq!(s, "ab…");
        assert!(s.encode_utf16().count() <= 4);
    }

    #[test]
    fn the_same_viewer_is_announced_once_in_a_while() {
        let mut n = Notices::default();
        let t = Instant::now();
        assert!(n.opened(&admin(), false, t).is_some(), "first session");
        assert!(
            n.opened(&admin(), false, t + Duration::from_secs(5))
                .is_none(),
            "a second window right after"
        );
        assert!(
            n.opened(&admin(), false, t + Duration::from_secs(9 * 60))
                .is_none()
        );
        assert!(
            n.opened(&admin(), false, t + REPEAT_AFTER + Duration::from_secs(1))
                .is_some(),
            "later again"
        );
    }

    #[test]
    fn someone_else_or_more_rights_is_announced_at_once() {
        let mut n = Notices::default();
        let t = Instant::now();
        assert!(n.opened(&admin(), true, t).is_some());
        assert!(
            n.opened(&admin(), false, t).is_some(),
            "now with mouse and keyboard"
        );
        assert!(
            n.opened(&ConnectedBy::Link { label: "x".into() }, false, t)
                .is_some()
        );
        assert!(
            n.opened(&ConnectedBy::Link { label: "y".into() }, false, t)
                .is_some(),
            "another link"
        );
        assert!(
            n.opened(&ConnectedBy::Link { label: "y".into() }, false, t)
                .is_none()
        );
    }

    #[test]
    fn the_ai_assistant_is_never_announced() {
        let mut n = Notices::default();
        let t = Instant::now();
        let assistant = ConnectedBy::Admin { assistant: true };
        assert!(n.opened(&assistant, false, t).is_none());
        assert!(n.opened(&assistant, true, t).is_none());
        assert!(n.opened(&assistant, false, t + REPEAT_AFTER * 2).is_none());
        assert!(
            n.opened(&admin(), false, t).is_some(),
            "the administrator themselves still is"
        );
    }

    #[test]
    fn old_entries_are_forgotten() {
        let mut n = Notices::default();
        let t = Instant::now();
        for i in 0..50 {
            n.opened(
                &ConnectedBy::Person {
                    name: format!("p{i}"),
                },
                false,
                t,
            );
        }
        n.opened(&admin(), false, t + REPEAT_AFTER * 2);
        assert_eq!(n.last.len(), 1);
    }
}
