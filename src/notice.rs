//! "Someone connected": when a session opens, the person at the computer gets
//! a small, quiet notice saying who it is ([`crate::proto::ConnectedBy`], sent
//! by the relay in `AgentMsg::OpenSession`) and whether they can only watch
//! or also use the mouse and keyboard.
//!
//! It is about the screen: a session is announced only once its viewer has
//! been watching a screen for a moment ([`SessionNotice`], [`WATCHING_FOR`]),
//! so the desktop app's shell and file windows (which watch no screens) stay
//! quiet; a watching session that gets the mouse and keyboard later is
//! announced again.
//!
//! Only Windows shows it: a small window of its own in the bottom-right
//! corner for [`NOTICE_FOR`] (a click closes it, and so does the end of the
//! session: [`Shown`] closes it when dropped), not a Windows notification:
//! those are dropped when the person turned notifications off or "Do not
//! disturb" is on, and a person who turned them off must still be told.
//! Other systems only log it for now ([`show`]). [`Notices`] keeps the same
//! viewer from being announced again and again, and never announces the
//! administrator's AI assistant (`farlink mcp`): it does checks and background
//! commands, often without touching the screen, and shouldn't distract the
//! person.

use crate::proto::ConnectedBy;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The same viewer (and the same view-only/control) is not announced again
/// within this time.
pub const REPEAT_AFTER: Duration = Duration::from_secs(10 * 60);
/// How long the notice stays on screen (unless the session ends sooner).
pub const NOTICE_FOR: Duration = Duration::from_secs(7);
/// How long after the hello a session must (still) be watching a screen
/// before it is announced: the desktop app's shell and file windows tell the
/// helper "no screens" right after the hello.
pub const WATCHING_FOR: Duration = Duration::from_secs(3);
/// Limits for the notice's title and text, in UTF-16 units (Windows' balloon
/// limits, kept so the notice stays short).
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
            ConnectedBy::Admin {
                assistant: false,
                name,
            } if name.trim().is_empty() => "Your administrator connected".to_string(),
            ConnectedBy::Admin {
                assistant: false,
                name,
            } => format!("{} connected", name.trim()),
            ConnectedBy::Admin {
                assistant: true,
                name,
            } if name.trim().is_empty() => {
                "Your administrator's AI assistant connected".to_string()
            }
            ConnectedBy::Admin {
                assistant: true,
                name,
            } => format!("{}'s AI assistant connected", name.trim()),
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
        if matches!(
            by,
            ConnectedBy::Admin {
                assistant: true,
                ..
            }
        ) {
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

/// When one session's notice is due: once its viewer is watching a screen
/// [`WATCHING_FOR`] after the hello, and again when a watching session that
/// could only watch gets the mouse and keyboard.
pub struct SessionNotice {
    since: Instant,
    /// The view-only of the last notice (`None` = none yet).
    said: Option<bool>,
}

impl SessionNotice {
    /// The hello went to the viewer at `now`.
    pub fn new(now: Instant) -> SessionNotice {
        SessionNotice {
            since: now,
            said: None,
        }
    }

    /// `Some(view_only)` when the person here should be told now.
    pub fn due(&mut self, now: Instant, watching: bool, view_only: bool) -> Option<bool> {
        if !watching || now.saturating_duration_since(self.since) < WATCHING_FOR {
            return None;
        }
        match self.said {
            Some(false) => None,
            Some(true) if view_only => None,
            _ => {
                self.said = Some(view_only);
                Some(view_only)
            }
        }
    }
}

/// A notice on screen (Windows): dropping it takes it away, so the session
/// that showed it keeps it and the notice goes when the viewer disconnects.
pub struct Shown {
    #[cfg(windows)]
    window: std::sync::Arc<win::Handle>,
}

impl Drop for Shown {
    fn drop(&mut self) {
        #[cfg(windows)]
        self.window.close();
    }
}

/// Shows the notice (Windows), without waiting for it; it stays for
/// [`NOTICE_FOR`] or until the returned [`Shown`] is dropped.
pub fn show(notice: &Notice) -> Shown {
    log::info!("notice: {} — {}", notice.title, notice.text);
    Shown {
        #[cfg(windows)]
        window: win::show(notice.clone()),
    }
}

#[cfg(windows)]
mod win {
    //! The notice as a small topmost window of its own in the bottom-right
    //! corner of the main screen's work area, on its own thread: never takes
    //! the focus, closed by a click, after [`super::NOTICE_FOR`] or by its
    //! [`Handle`] (the session ended). A newer notice replaces one still on
    //! screen. Not a Windows notification on
    //! purpose (see the module doc). Never run on real Windows yet.

    use super::{NOTICE_FOR, Notice};
    use crate::desktop::windows::wide;
    use std::cell::RefCell;
    use std::ptr::{null, null_mut};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
        DEFAULT_CHARSET, DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK, DeleteObject,
        DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, FrameRect, HGDIOBJ,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyWindow, DispatchMessageW,
        DrawIconEx, GetClientRect, GetMessageW, HICON, IDC_HAND, LoadCursorW, MSG, PostMessageW,
        PostQuitMessage, RegisterClassW, SPI_GETWORKAREA, SW_SHOWNOACTIVATE, SetTimer, ShowWindow,
        SystemParametersInfoW, TranslateMessage, WM_CLOSE, WM_DESTROY, WM_LBUTTONUP, WM_PAINT,
        WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_POPUP,
    };

    /// Size and margins in pixels at 100 % (96 dpi).
    const WIDTH: i32 = 380;
    const HEIGHT: i32 = 96;
    const MARGIN: i32 = 16;
    const ICON: i32 = 32;

    /// The notice window on screen, if any (a newer one closes it).
    static SHOWN: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

    /// One notice's window, to close it from another thread.
    #[derive(Default)]
    pub struct Handle {
        hwnd: AtomicPtr<core::ffi::c_void>,
        closed: AtomicBool,
    }

    impl Handle {
        /// Takes the notice away (also before its window exists: it then
        /// never shows).
        pub fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
            let hwnd = self.hwnd.load(Ordering::SeqCst);
            if !hwnd.is_null() {
                unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
            }
        }
    }

    struct Showing {
        title: Vec<u16>,
        text: Vec<u16>,
        icon: HICON,
    }

    thread_local! {
        /// What this thread's window draws (one window per thread).
        static SHOWING: RefCell<Option<Showing>> = const { RefCell::new(None) };
    }

    pub fn show(notice: Notice) -> Arc<Handle> {
        let handle = Arc::new(Handle::default());
        let h = handle.clone();
        let _ = std::thread::Builder::new()
            .name("notice".into())
            .spawn(move || unsafe { run(notice, &h) });
        handle
    }

    fn rgb(r: u8, g: u8, b: u8) -> u32 {
        r as u32 | (g as u32) << 8 | (b as u32) << 16
    }

    unsafe fn run(notice: Notice, handle: &Handle) {
        unsafe {
            let instance = GetModuleHandleW(null());
            let class = wide("FarlinkNotice");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                hCursor: LoadCursorW(null_mut(), IDC_HAND),
                ..std::mem::zeroed()
            };
            // Fails harmlessly when an earlier notice registered it.
            RegisterClassW(&wc);
            let dpi = GetDpiForSystem().max(96) as i32;
            let s = |v: i32| v * dpi / 96;
            let mut work: RECT = std::mem::zeroed();
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut RECT as *mut _, 0);
            let (w, h) = (s(WIDTH), s(HEIGHT));
            let x = work.right - w - s(MARGIN);
            let y = work.bottom - h - s(MARGIN);
            let title = wide("Farlink");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                class.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                instance,
                null(),
            );
            if hwnd.is_null() {
                log::warn!("notice: could not create its window");
                return;
            }
            let size = s(ICON) as u32;
            let icon = crate::tray::icon_from_rgba(crate::tray::icon::rgba(size), size);
            SHOWING.with(|v| {
                *v.borrow_mut() = Some(Showing {
                    title: wide(&notice.title),
                    text: wide(&notice.text),
                    icon,
                })
            });
            let older = SHOWN.swap(hwnd, Ordering::SeqCst);
            if !older.is_null() {
                PostMessageW(older, WM_CLOSE, 0, 0);
            }
            handle.hwnd.store(hwnd, Ordering::SeqCst);
            if handle.closed.load(Ordering::SeqCst) {
                // The session ended before the window was there.
                DestroyWindow(hwnd);
            } else {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetTimer(hwnd, 1, NOTICE_FOR.as_millis() as u32, None);
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            handle.hwnd.store(null_mut(), Ordering::SeqCst);
            let _ = SHOWN.compare_exchange(hwnd, null_mut(), Ordering::SeqCst, Ordering::SeqCst);
            DestroyIcon(icon);
        }
    }

    unsafe fn paint(hwnd: HWND) {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            let dpi = GetDpiForWindow(hwnd).max(96) as i32;
            let s = |v: i32| v * dpi / 96;
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let fill = |r: &RECT, color: u32| {
                let b = CreateSolidBrush(color);
                FillRect(dc, r, b);
                DeleteObject(b as HGDIOBJ);
            };
            fill(&rc, rgb(255, 255, 255));
            // Farlink's purple along the left edge, a thin grey border.
            fill(&RECT { right: s(6), ..rc }, rgb(0x6d, 0x4a, 0xd8));
            let border = CreateSolidBrush(rgb(0xb8, 0xb8, 0xc4));
            FrameRect(dc, &rc, border);
            DeleteObject(border as HGDIOBJ);
            SHOWING.with(|v| {
                let v = v.borrow();
                let Some(shown) = v.as_ref() else { return };
                DrawIconEx(
                    dc,
                    s(20),
                    s(18),
                    shown.icon,
                    s(ICON),
                    s(ICON),
                    0,
                    null_mut(),
                    DI_NORMAL,
                );
                SetBkMode(dc, TRANSPARENT as i32);
                let face = wide("Segoe UI");
                let font = |px: i32, weight: u32| {
                    CreateFontW(
                        -s(px),
                        0,
                        0,
                        0,
                        weight as i32,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET as u32,
                        OUT_DEFAULT_PRECIS as u32,
                        CLIP_DEFAULT_PRECIS as u32,
                        CLEARTYPE_QUALITY as u32,
                        0,
                        face.as_ptr(),
                    )
                };
                let left = s(20 + ICON + 14);
                let right = rc.right - s(14);
                let bold = font(15, FW_SEMIBOLD);
                let old = SelectObject(dc, bold as HGDIOBJ);
                SetTextColor(dc, rgb(0x1e, 0x1e, 0x28));
                let mut r = RECT {
                    left,
                    top: s(14),
                    right,
                    bottom: s(36),
                };
                DrawTextW(
                    dc,
                    shown.title.as_ptr(),
                    -1,
                    &mut r,
                    DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                let normal = font(13, FW_NORMAL);
                SelectObject(dc, normal as HGDIOBJ);
                SetTextColor(dc, rgb(0x44, 0x44, 0x50));
                let mut r = RECT {
                    left,
                    top: s(38),
                    right,
                    bottom: rc.bottom - s(8),
                };
                DrawTextW(
                    dc,
                    shown.text.as_ptr(),
                    -1,
                    &mut r,
                    DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                SelectObject(dc, old);
                DeleteObject(bold as HGDIOBJ);
                DeleteObject(normal as HGDIOBJ);
            });
            EndPaint(hwnd, &ps);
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
                WM_PAINT => {
                    paint(hwnd);
                    0
                }
                WM_TIMER | WM_LBUTTONUP | WM_RBUTTONUP | WM_CLOSE => {
                    DestroyWindow(hwnd);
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
        ConnectedBy::Admin {
            assistant: false,
            name: String::new(),
        }
    }

    fn assistant() -> ConnectedBy {
        ConnectedBy::Admin {
            assistant: true,
            name: String::new(),
        }
    }

    #[test]
    fn the_notice_says_who_connected() {
        let title = |by: ConnectedBy| Notice::connected(&by, false).title;
        assert_eq!(title(admin()), "Your administrator connected");
        assert_eq!(
            title(assistant()),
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
        // An administrator account is named (its name, not its sign-in).
        let named = |assistant: bool, name: &str| ConnectedBy::Admin {
            assistant,
            name: name.into(),
        };
        // Just "[NAME] connected": the popup cuts a longer title off.
        assert_eq!(title(named(false, " Bob Jones ")), "Bob Jones connected");
        assert_eq!(title(named(false, "  ")), "Your administrator connected");
        assert_eq!(
            title(named(true, "Bob Jones")),
            "Bob Jones's AI assistant connected"
        );
        // The same short title whether they control or only watch.
        assert_eq!(
            Notice::connected(&named(false, "Artem Ostretsov"), true).title,
            "Artem Ostretsov connected"
        );
    }

    #[test]
    fn the_administrators_name_crosses_the_wire_and_older_messages_still_read() {
        let by = ConnectedBy::Admin {
            assistant: false,
            name: "Bob Jones".into(),
        };
        let json = serde_json::to_string(&by).unwrap();
        assert_eq!(serde_json::from_str::<ConnectedBy>(&json).unwrap(), by);
        // The built-in admin sends no name; a relay before names sent none.
        assert_eq!(
            serde_json::to_string(&admin()).unwrap(),
            r#"{"kind":"admin","assistant":false}"#
        );
        assert_eq!(
            serde_json::from_str::<ConnectedBy>(r#"{"kind":"admin","assistant":false}"#).unwrap(),
            admin()
        );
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
            assistant(),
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
        let named = |name: &str| ConnectedBy::Admin {
            assistant: false,
            name: name.into(),
        };
        assert!(
            n.opened(&named("Bob"), false, t).is_some(),
            "another administrator"
        );
        assert!(n.opened(&named("Carol"), false, t).is_some(), "and another");
        assert!(n.opened(&named("Bob"), false, t).is_none());
    }

    #[test]
    fn the_ai_assistant_is_never_announced() {
        let mut n = Notices::default();
        let t = Instant::now();
        let assistant = assistant();
        assert!(n.opened(&assistant, false, t).is_none());
        let named = ConnectedBy::Admin {
            assistant: true,
            name: "Bob".into(),
        };
        assert!(
            n.opened(&named, false, t).is_none(),
            "nor a named administrator's"
        );
        assert!(n.opened(&assistant, true, t).is_none());
        assert!(n.opened(&assistant, false, t + REPEAT_AFTER * 2).is_none());
        assert!(
            n.opened(&admin(), false, t).is_some(),
            "the administrator themselves still is"
        );
    }

    #[test]
    fn a_session_is_announced_once_it_watches_a_screen() {
        let t = Instant::now();
        let later = t + WATCHING_FOR;
        let mut n = SessionNotice::new(t);
        assert_eq!(n.due(t, true, false), None, "not right at the hello");
        assert_eq!(
            n.due(later, false, false),
            None,
            "shell / files: no screens"
        );
        assert_eq!(n.due(later, true, false), Some(false));
        assert_eq!(n.due(later, true, false), None, "once");
        assert_eq!(n.due(later, true, true), None, "less rights: nothing new");

        let mut n = SessionNotice::new(t);
        assert_eq!(n.due(later, true, true), Some(true), "watching");
        assert_eq!(n.due(later, true, true), None);
        assert_eq!(
            n.due(later, true, false),
            Some(false),
            "now with mouse and keyboard"
        );
        assert_eq!(n.due(later, true, true), None);
        assert_eq!(n.due(later, true, false), None);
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
