//! "Locate": the administrator switches it on in the web admin or the app,
//! and every Windows helper shows a small purple icon in the tray (a dot with
//! circles going out from it). Whoever clicks it makes their computer stand
//! out in the administrator's list for [`crate::proto::LOCATE_SHOWN_SECS`],
//! so the administrator knows which computer the person is sitting at.
//!
//! The relay sends [`crate::proto::AgentMsg::Locate`]; a click goes back as
//! [`crate::proto::AgentMsg::Located`]. Only Windows shows the icon (on Linux
//! [`LocateIcon::set`] does nothing). The icon is still on purpose: moving
//! icons make people click out of curiosity. Windows 11 puts new icons in the
//! hidden "^" area, so the helper marks its icon as shown on the taskbar for
//! the signed-in person (`NotifyIconSettings\…\IsPromoted`), once each time
//! the icon appears.

use std::time::Instant;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Text next to the icon (the tray's tooltip).
pub const TIP: &str = "Farlink: click to show your administrator this computer";
/// Shown after a click (a Windows notification).
pub const THANKS_TITLE: &str = "Your administrator can see this computer now";
pub const THANKS: &str = "It is highlighted in their list for 30 seconds.";

/// The tray icon, while "Locate" is on. Clicks arrive on the receiver from
/// [`LocateIcon::new`], each with the moment it happened.
pub struct LocateIcon {
    clicks: UnboundedSender<Instant>,
    #[cfg(windows)]
    shown: Option<win::Handle>,
}

impl LocateIcon {
    pub fn new() -> (LocateIcon, UnboundedReceiver<Instant>) {
        let (clicks, rx) = unbounded_channel();
        (
            LocateIcon {
                clicks,
                #[cfg(windows)]
                shown: None,
            },
            rx,
        )
    }

    /// Shows (`on`) or removes the icon; nothing happens when it already is so.
    pub fn set(&mut self, on: bool) {
        #[cfg(windows)]
        {
            if on && self.shown.is_none() {
                log::info!("Locate: showing the tray icon");
                self.shown = Some(win::start(self.clicks.clone()));
            } else if !on && let Some(h) = self.shown.take() {
                log::info!("Locate: removing the tray icon");
                h.shutdown();
            }
        }
        #[cfg(not(windows))]
        {
            let _ = &self.clicks;
            log::debug!(
                "Locate {}: the tray icon is shown on Windows only",
                if on { "on" } else { "off" }
            );
        }
    }

    /// Is the icon shown?
    pub fn is_on(&self) -> bool {
        #[cfg(windows)]
        return self.shown.is_some();
        #[cfg(not(windows))]
        false
    }
}

impl Drop for LocateIcon {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// A click older than this (made while the relay could not be reached) is
/// not sent any more: its highlight would be over already.
pub fn click_still_useful(at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(at).as_secs() < crate::proto::LOCATE_SHOWN_SECS
}

type Rgb = (u8, u8, u8);

/// The round tile: the app icon's purple.
pub const PURPLE: Rgb = crate::tray::icon::PURPLE;
/// Dot and the inner circle.
pub const WHITE: Rgb = (0xff, 0xff, 0xff);
/// The outer circle, fading out like a wave going away.
pub const FADED: Rgb = (0xc4, 0xa8, 0xec);

/// Supersampling per axis (antialiasing).
const SS: u32 = 4;

/// The icon as straight (not premultiplied) RGBA, row by row: a purple disc
/// with a white dot in the middle, a white circle around it and a fainter one
/// further out.
pub fn icon_rgba(size: u32) -> Vec<u8> {
    let n = f64::from(size);
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut a, mut r, mut g, mut b) = (0.0, 0.0, 0.0, 0.0);
            for sy in 0..SS {
                for sx in 0..SS {
                    let u = (f64::from(x) + (f64::from(sx) + 0.5) / f64::from(SS)) / n;
                    let v = (f64::from(y) + (f64::from(sy) + 0.5) / f64::from(SS)) / n;
                    if let Some((cr, cg, cb)) = sample(u, v) {
                        a += 1.0;
                        r += f64::from(cr);
                        g += f64::from(cg);
                        b += f64::from(cb);
                    }
                }
            }
            if a > 0.0 {
                let samples = f64::from(SS * SS);
                out.extend_from_slice(&[
                    (r / a).round() as u8,
                    (g / a).round() as u8,
                    (b / a).round() as u8,
                    (a / samples * 255.0).round() as u8,
                ]);
            } else {
                out.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    out
}

/// Colour at a point (0..1 on both axes); `None` outside the disc.
fn sample(u: f64, v: f64) -> Option<Rgb> {
    let d = (u - 0.5).hypot(v - 0.5);
    if d > 0.5 {
        return None;
    }
    let ring = |radius: f64, width: f64| (d - radius).abs() <= width / 2.0;
    Some(if d <= 0.105 || ring(0.235, 0.07) {
        WHITE
    } else if ring(0.375, 0.055) {
        FADED
    } else {
        PURPLE
    })
}

/// Does a tray entry's `ExecutablePath` (Windows writes known folders as
/// `{GUID}\…`) name this program?
pub fn same_program(entry_path: &str, exe_name: &str) -> bool {
    let entry = entry_path
        .trim()
        .trim_end_matches('\0')
        .replace('/', "\\")
        .to_lowercase();
    let name = exe_name.to_lowercase();
    !name.is_empty() && (entry == name || entry.ends_with(&format!("\\{name}")))
}

#[cfg(windows)]
mod win {
    //! The icon on its own thread: a hidden window gets its clicks
    //! (`Shell_NotifyIconW`). Never run on real Windows yet.

    use super::{THANKS, THANKS_TITLE, TIP, icon_rgba, same_program};
    use crate::desktop::windows::wide;
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc::UnboundedSender;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_SUCCESS, HANDLE, HWND, LPARAM, LRESULT, LocalFree, POINT, WPARAM,
    };
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_USERS, KEY_READ, KEY_SET_VALUE, REG_DWORD, RegCloseKey, RegEnumKeyExW,
        RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcessToken,
    };
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_NOSOUND, NIM_ADD, NIM_DELETE,
        NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HICON,
        MF_STRING, MSG, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
        SM_CXSMICON, SendMessageW, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON,
        TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW,
    };

    const WM_TRAY: u32 = WM_APP + 2;
    const ID_LOCATE: usize = 1;
    /// How long to wait for Explorer (right after sign-in it may not be up).
    const ADD_FOR: Duration = Duration::from_secs(120);

    /// The hidden window (0 until it exists) and "stop" for a thread still
    /// waiting for Explorer.
    pub struct Handle {
        hwnd: Arc<AtomicIsize>,
        stop: Arc<AtomicBool>,
    }

    struct State {
        clicks: UnboundedSender<Instant>,
        icon: HICON,
        taskbar_created: u32,
    }

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    pub fn start(clicks: UnboundedSender<Instant>) -> Handle {
        let hwnd = Arc::new(AtomicIsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, s) = (hwnd.clone(), stop.clone());
        let _ = std::thread::Builder::new()
            .name("locate-tray".into())
            .spawn(move || unsafe { run(clicks, h, s) });
        Handle { hwnd, stop }
    }

    impl Handle {
        pub fn shutdown(self) {
            self.stop.store(true, Ordering::SeqCst);
            let hwnd = self.hwnd.swap(0, Ordering::SeqCst);
            if hwnd != 0 {
                unsafe { SendMessageW(hwnd as HWND, WM_CLOSE, 0, 0) };
            }
        }
    }

    unsafe fn run(
        clicks: UnboundedSender<Instant>,
        handle: Arc<AtomicIsize>,
        stop: Arc<AtomicBool>,
    ) {
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let class = wide("FarlinkLocate");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);
            let title = wide("Farlink locate");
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
                log::warn!("Locate: could not create the icon's window");
                return;
            }
            let size = GetSystemMetrics(SM_CXSMICON).clamp(16, 64) as u32;
            let icon = crate::tray::icon_from_rgba(icon_rgba(size), size);
            let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    clicks,
                    icon,
                    taskbar_created,
                })
            });
            let started = Instant::now();
            while Shell_NotifyIconW(NIM_ADD, &notify_data(hwnd, icon)) == 0 {
                if started.elapsed() >= ADD_FOR || stop.load(Ordering::SeqCst) {
                    log::warn!("Locate: could not add the tray icon");
                    DestroyWindow(hwnd);
                    DestroyIcon(icon);
                    return;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            handle.store(hwnd as isize, Ordering::SeqCst);
            if stop.load(Ordering::SeqCst) {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            // Explorer writes the icon's settings a moment after it appears.
            let stop_promote = stop.clone();
            std::thread::spawn(move || {
                for _ in 0..10 {
                    std::thread::sleep(Duration::from_secs(3));
                    if stop_promote.load(Ordering::SeqCst) {
                        return;
                    }
                    match promote() {
                        Ok(true) => return,
                        Ok(false) => {}
                        Err(e) => {
                            log::info!("Locate: cannot show the icon on the taskbar: {e}");
                            return;
                        }
                    }
                }
                log::info!("Locate: the icon's taskbar setting did not appear (Windows 10?)");
            });
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            STATE.with(|s| {
                if let Some(st) = s.borrow_mut().take() {
                    DestroyIcon(st.icon);
                }
            });
        }
    }

    fn copy_into(dst: &mut [u16], text: &str) {
        let room = dst.len() - 1;
        for (d, c) in dst.iter_mut().take(room).zip(text.encode_utf16()) {
            *d = c;
        }
    }

    fn notify_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 7;
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = icon;
        copy_into(&mut nid.szTip, TIP);
        nid
    }

    fn clicked(hwnd: HWND, st: &State) {
        let _ = st.clicks.send(Instant::now());
        // Tell the person it worked.
        let mut nid = notify_data(hwnd, st.icon);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
        copy_into(&mut nid.szInfoTitle, THANKS_TITLE);
        copy_into(&mut nid.szInfo, THANKS);
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) };
    }

    unsafe fn show_menu(hwnd: HWND) -> bool {
        unsafe {
            let menu = CreatePopupMenu();
            let item = wide("Show my administrator this computer");
            AppendMenuW(menu, MF_STRING, ID_LOCATE, item.as_ptr());
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                0,
                hwnd,
                std::ptr::null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            DestroyMenu(menu);
            cmd as usize == ID_LOCATE
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            let handled = STATE.with(|s| {
                let s = s.borrow();
                let st = s.as_ref()?;
                match msg {
                    WM_TRAY => {
                        match (lparam & 0xffff) as u32 {
                            WM_LBUTTONUP => clicked(hwnd, st),
                            WM_RBUTTONUP | WM_CONTEXTMENU => {
                                if show_menu(hwnd) {
                                    clicked(hwnd, st);
                                }
                            }
                            _ => {}
                        }
                        Some(0)
                    }
                    WM_CLOSE => {
                        Shell_NotifyIconW(NIM_DELETE, &notify_data(hwnd, st.icon));
                        DestroyWindow(hwnd);
                        Some(0)
                    }
                    WM_DESTROY => {
                        PostQuitMessage(0);
                        Some(0)
                    }
                    m if m == st.taskbar_created && m != 0 => {
                        Shell_NotifyIconW(NIM_ADD, &notify_data(hwnd, st.icon));
                        Some(0)
                    }
                    _ => None,
                }
            });
            match handled {
                Some(r) => r,
                None => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    /// The signed-in person's SID ("S-1-5-21-…"): the helper runs as SYSTEM
    /// in their session, so it asks for their token; run by hand, its own.
    fn user_sid() -> Result<String, String> {
        unsafe {
            let mut session = 0u32;
            ProcessIdToSessionId(GetCurrentProcessId(), &mut session);
            let mut token: HANDLE = std::ptr::null_mut();
            if WTSQueryUserToken(session, &mut token) == 0
                && OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0
            {
                return Err("no user token".into());
            }
            let mut buf = vec![0u8; 256];
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut len,
            );
            CloseHandle(token);
            if ok == 0 {
                return Err("GetTokenInformation failed".into());
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut text: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return Err("ConvertSidToStringSidW failed".into());
            }
            let mut n = 0;
            while *text.add(n) != 0 {
                n += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            if sid == "S-1-5-18" {
                return Err("nobody is signed in".into());
            }
            Ok(sid)
        }
    }

    /// Marks this program's tray icon as shown on the taskbar (Windows 11).
    /// `Ok(false)`: Explorer has not written the icon's settings yet.
    fn promote() -> Result<bool, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let name = exe
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let sid = user_sid()?;
        unsafe {
            let path = wide(&format!(r"{sid}\Control Panel\NotifyIconSettings"));
            let mut root: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_USERS, path.as_ptr(), 0, KEY_READ, &mut root) != ERROR_SUCCESS {
                return Ok(false);
            }
            let mut found = false;
            let mut i = 0;
            loop {
                let mut sub = [0u16; 256];
                let mut sub_len = sub.len() as u32;
                let r = RegEnumKeyExW(
                    root,
                    i,
                    sub.as_mut_ptr(),
                    &mut sub_len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                if r != ERROR_SUCCESS {
                    break;
                }
                i += 1;
                let mut key: HKEY = std::ptr::null_mut();
                let sub_name = &sub[..=sub_len as usize];
                if RegOpenKeyExW(
                    root,
                    sub_name.as_ptr(),
                    0,
                    KEY_READ | KEY_SET_VALUE,
                    &mut key,
                ) != ERROR_SUCCESS
                {
                    continue;
                }
                let mut data = [0u16; 1024];
                let mut size = (data.len() * 2) as u32;
                let value = wide("ExecutablePath");
                let mut kind = 0u32;
                let ok = RegQueryValueExW(
                    key,
                    value.as_ptr(),
                    std::ptr::null(),
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut size,
                ) == ERROR_SUCCESS;
                let entry = String::from_utf16_lossy(&data[..(size as usize / 2).min(data.len())]);
                if ok && same_program(&entry, &name) {
                    let one: u32 = 1;
                    let promoted = wide("IsPromoted");
                    RegSetValueExW(
                        key,
                        promoted.as_ptr(),
                        0,
                        REG_DWORD,
                        (&one as *const u32).cast(),
                        4,
                    );
                    found = true;
                }
                RegCloseKey(key);
            }
            RegCloseKey(root);
            if found {
                log::info!("Locate: icon set to show on the taskbar");
            }
            Ok(found)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn pixel(img: &[u8], size: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * size + x) * 4) as usize;
        img[i..i + 4].try_into().unwrap()
    }

    fn opaque(c: Rgb) -> [u8; 4] {
        [c.0, c.1, c.2, 255]
    }

    #[test]
    fn icon_is_a_purple_disc_with_a_dot_and_circles_going_out() {
        let size = 48;
        let img = icon_rgba(size);
        assert_eq!(img.len(), (size * size * 4) as usize);
        assert_eq!(pixel(&img, size, 0, 0)[3], 0, "round: corners are clear");
        assert_eq!(
            pixel(&img, size, 24, 24),
            opaque(WHITE),
            "dot in the middle"
        );
        // Walking right from the middle: dot, purple, white circle, purple,
        // fainter circle, purple.
        let row: Vec<[u8; 4]> = (24..47).map(|x| pixel(&img, size, x, 24)).collect();
        let starts = |c: Rgb| {
            row.windows(2)
                .filter(|w| w[0] != opaque(c) && w[1] == opaque(c))
                .count()
        };
        assert_eq!(starts(WHITE), 1, "one white circle around the dot: {row:?}");
        assert_eq!(starts(FADED), 1, "and a fainter one further out: {row:?}");
        let first = |c: Rgb| row.iter().position(|p| *p == opaque(c)).unwrap();
        assert!(first(FADED) > first(WHITE) + 3);
        assert_eq!(
            pixel(&img, size, 24 + 8, 24),
            opaque(PURPLE),
            "purple between dot and circle"
        );
        assert!(
            img.chunks(4).any(|p| p[3] > 0 && p[3] < 255),
            "antialiased edge"
        );
    }

    #[test]
    fn icon_has_every_tray_size() {
        for size in [16, 20, 24, 32, 64] {
            assert_eq!(icon_rgba(size).len(), (size * size * 4) as usize);
        }
    }

    #[test]
    fn tray_entries_of_this_program_are_recognised() {
        let exe = "farlink-host.exe";
        assert!(same_program(
            r"{6D809377-6AF0-444B-8957-A3773F02200E}\Farlink\farlink-host.exe",
            exe
        ));
        assert!(same_program(
            r"C:\Program Files\Farlink\FARLINK-HOST.EXE",
            exe
        ));
        assert!(same_program("farlink-host.exe\0", exe));
        assert!(!same_program(r"C:\Program Files\Farlink\farlink.exe", exe));
        assert!(!same_program(r"C:\Tools\not-farlink-host.exe", exe));
        assert!(!same_program(r"C:\x\farlink-host.exe", ""));
    }

    #[test]
    fn old_clicks_are_not_sent() {
        let now = Instant::now() + Duration::from_secs(100);
        assert!(click_still_useful(now - Duration::from_secs(1), now));
        assert!(!click_still_useful(now - Duration::from_secs(31), now));
    }

    #[test]
    fn icon_is_off_until_asked_and_never_on_linux() {
        let (mut icon, _rx) = LocateIcon::new();
        assert!(!icon.is_on());
        #[cfg(not(windows))]
        {
            icon.set(true);
            assert!(!icon.is_on());
        }
        icon.set(false);
    }
}
