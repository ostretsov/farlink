//! **Message for everyone**: an administrator writes a message (maintenance
//! tonight, a new rule, anything the company must not miss) and every
//! computer shows it on top of everything, with OK usable only after a few
//! seconds (`read_secs`, 5 unless the administrator says otherwise), so it is
//! read rather than clicked away.
//!
//! The relay keeps it (`grants::Store.announcement`) and sends
//! [`AgentMsg::Announce`](crate::proto::AgentMsg::Announce) to every helper
//! right after it connects, whenever it changes, and when someone confirms
//! it; `None` = switched off, the message closes everywhere. Confirmations
//! are **per person** (the user signed in to the helper's Windows session,
//! case ignored): OK goes back as `AnnounceConfirmed`, the relay passes the
//! list of people who confirmed to every helper, so the same person is not
//! asked again on another computer, and someone signing in later still gets
//! it. Nobody signed in (the sign-in screen): nothing is shown.
//!
//! [`Announcer`] decides what to show (pure, tested); [`Dialog`] shows it.
//! Windows: a TaskDialog (`win`) on its own thread, topmost, with a progress
//! bar and a footer counting down, its OK button disabled until then and no
//! way to close it otherwise (no ×, Esc or Alt+F4). TaskDialog is in Common
//! Controls 6 only, which a program without a manifest doesn't get: the
//! thread activates the system's own Common Controls 6 manifest (shell32.dll
//! resource 124) and finds `TaskDialogIndirect` at run time (a direct import
//! would stop the helper from starting at all). Never run on real Windows yet.
//! Other systems only log it; the demo helper "reads" it for `read_secs` and
//! confirms as user `demo` (tests).

use crate::grants::person_key;
use crate::proto::Announcement;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Window title of the message.
pub const WINDOW_TITLE: &str = "Message from your administrator";
/// Text of the OK button.
pub const OK_TEXT: &str = "OK, I have read it";
/// Under the message once OK can be pressed.
pub const READY_TEXT: &str = "Press OK to confirm that you have read this message.";
/// A message that could not be shown is tried again after this long.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Under the message while OK still waits.
pub fn wait_text(secs_left: u32) -> String {
    match secs_left {
        1 => "You can press OK in 1 second.".into(),
        n => format!("You can press OK in {n} seconds."),
    }
}

/// How a shown message ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The person pressed OK.
    Confirmed { id: String, user: String },
    /// It could not be shown (or Windows closed it).
    Failed {
        id: String,
        user: String,
        error: String,
    },
    /// We closed it (switched off, another message, someone else signed in).
    Closed,
}

/// The message on screen: for whom.
struct Shown {
    id: String,
    key: String,
    dialog: Dialog,
}

/// What this computer shows, across relay connections.
pub struct Announcer {
    demo: bool,
    message: Option<Announcement>,
    /// People who confirmed `message` anywhere (from the relay; keys).
    confirmed: HashSet<String>,
    /// (message id, person key) confirmed here; kept while the relay hears
    /// of it (or can't be reached).
    here: HashSet<(String, String)>,
    /// Confirmations not sent to the relay yet: (message id, user).
    unsent: Vec<(String, String)>,
    shown: Option<Shown>,
    /// The last message that could not be shown: (id, person key, when).
    failed: Option<(String, String, Instant)>,
    done: UnboundedSender<Outcome>,
}

impl Announcer {
    /// The announcer and where its dialogs say how they ended (hand those to
    /// [`Announcer::outcome`]).
    pub fn new(demo: bool) -> (Announcer, UnboundedReceiver<Outcome>) {
        let (done, rx) = unbounded_channel();
        (
            Announcer {
                demo,
                message: None,
                confirmed: HashSet::new(),
                here: HashSet::new(),
                unsent: Vec::new(),
                shown: None,
                failed: None,
                done,
            },
            rx,
        )
    }

    /// The relay's word: this message (or none) and who confirmed it.
    pub fn set(&mut self, message: Option<Announcement>, confirmed: Vec<String>) {
        if message.as_ref().map(|m| &m.id) != self.message.as_ref().map(|m| &m.id) {
            match &message {
                Some(m) => log::info!("message for everyone: {}", m.title),
                None if self.message.is_some() => log::info!("message for everyone: off"),
                None => {}
            }
            #[cfg(not(windows))]
            if message.is_some() && !self.demo {
                log::info!("messages for everyone are shown on Windows only");
            }
        }
        self.message = message;
        self.confirmed = confirmed.iter().map(|u| person_key(u)).collect();
        // What the relay knows needn't be remembered here any more.
        let (current, confirmed) = (self.message.as_ref().map(|m| m.id.clone()), &self.confirmed);
        self.here
            .retain(|(id, key)| Some(id) == current.as_ref() && !confirmed.contains(key));
    }

    /// Looks at who is signed in now and opens or closes the message.
    pub fn tick(&mut self, now: Instant) {
        if self.message.is_none() && self.shown.is_none() {
            return;
        }
        let user = session_user(self.demo);
        self.step(user.as_deref(), now);
    }

    /// The message `user` should see now, if any.
    fn wanted(&self, user: Option<&str>, now: Instant) -> Option<(Announcement, String)> {
        let m = self.message.as_ref()?;
        let user = user.map(str::trim).filter(|u| !u.is_empty())?;
        let key = person_key(user);
        if self.confirmed.contains(&key) || self.here.contains(&(m.id.clone(), key.clone())) {
            return None;
        }
        if let Some((id, k, at)) = &self.failed
            && *id == m.id
            && *k == key
            && now.saturating_duration_since(*at) < RETRY_AFTER
        {
            return None;
        }
        Some((m.clone(), user.to_string()))
    }

    /// Opens or closes the message for `user` (the one signed in now).
    pub fn step(&mut self, user: Option<&str>, now: Instant) {
        let want = self.wanted(user, now);
        if let Some(s) = &self.shown {
            let same = want
                .as_ref()
                .is_some_and(|(m, u)| m.id == s.id && person_key(u) == s.key);
            if same {
                return;
            }
            if let Some(s) = self.shown.take() {
                s.dialog.close();
            }
        }
        if let Some((m, user)) = want {
            log::info!("showing the message for everyone to {user}");
            self.shown = Some(Shown {
                id: m.id.clone(),
                key: person_key(&user),
                dialog: Dialog::open(&m, &user, self.demo, self.done.clone()),
            });
        }
    }

    /// A dialog ended.
    pub fn outcome(&mut self, o: Outcome, now: Instant) {
        let is_shown = |s: &Option<Shown>, id: &str, user: &str| {
            s.as_ref()
                .is_some_and(|s| s.id == id && s.key == person_key(user))
        };
        match o {
            Outcome::Confirmed { id, user } => {
                log::info!("{user} confirmed the message for everyone");
                if is_shown(&self.shown, &id, &user) {
                    self.shown = None;
                }
                self.here.insert((id.clone(), person_key(&user)));
                self.unsent.push((id, user));
            }
            Outcome::Failed { id, user, error } => {
                log::warn!("could not show the message for everyone: {error}");
                if is_shown(&self.shown, &id, &user) {
                    self.shown = None;
                }
                self.failed = Some((id, person_key(&user), now));
            }
            Outcome::Closed => {}
        }
    }

    /// Confirmations for the relay: (message id, user).
    pub fn take_unsent(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.unsent)
    }

    /// Is a message on screen?
    pub fn is_shown(&self) -> bool {
        self.shown.is_some()
    }
}

/// The person signed in to this helper's session: Windows asks for the
/// session the helper runs in (the service starts one per session), the demo
/// helper is `demo`; other systems: nobody (nothing is shown there).
pub fn session_user(demo: bool) -> Option<String> {
    if demo {
        return Some("demo".into());
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        let mut session = 0u32;
        if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } == 0 {
            return None;
        }
        crate::sysstat::user_of_session(session)
    }
    #[cfg(not(windows))]
    None
}

/// One message on screen, on its own thread; it closes when dropped.
pub struct Dialog {
    stop: Arc<AtomicBool>,
}

impl Dialog {
    pub fn open(
        m: &Announcement,
        user: &str,
        demo: bool,
        done: UnboundedSender<Outcome>,
    ) -> Dialog {
        let stop = Arc::new(AtomicBool::new(false));
        let (m, user, flag) = (m.clone(), user.to_string(), stop.clone());
        if demo {
            // The demo computer "reads" it, then presses OK.
            let _ = std::thread::Builder::new()
                .name("announce".into())
                .spawn(move || {
                    let until = Instant::now() + Duration::from_secs(m.read_secs.into());
                    while Instant::now() < until {
                        if flag.load(Ordering::SeqCst) {
                            let _ = done.send(Outcome::Closed);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    log::info!("demo: {user} read the message \"{}\"", m.title);
                    let _ = done.send(Outcome::Confirmed { id: m.id, user });
                });
            return Dialog { stop };
        }
        #[cfg(windows)]
        {
            let _ = std::thread::Builder::new()
                .name("announce".into())
                .spawn(move || {
                    let outcome = match win::show(&m, &flag) {
                        Ok(true) => Outcome::Confirmed { id: m.id, user },
                        Ok(false) => Outcome::Closed,
                        Err(error) => Outcome::Failed {
                            id: m.id,
                            user,
                            error,
                        },
                    };
                    let _ = done.send(outcome);
                });
        }
        #[cfg(not(windows))]
        {
            let _ = (m, user, flag, done);
        }
        Dialog { stop }
    }

    /// Closes it (without a confirmation).
    pub fn close(self) {}
}

impl Drop for Dialog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

#[cfg(windows)]
mod win {
    //! The TaskDialog. Never run on real Windows yet.

    use super::{OK_TEXT, READY_TEXT, WINDOW_TITLE, wait_text};
    use crate::desktop::windows::wide;
    use crate::proto::Announcement;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::{
        HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, S_FALSE, S_OK, WPARAM,
    };
    use windows_sys::Win32::System::ApplicationInstallationAndServicing::{
        ACTCTXW, ActivateActCtx, CreateActCtxW, DeactivateActCtx, ReleaseActCtx,
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows_sys::Win32::UI::Controls::{
        TASKDIALOG_BUTTON, TASKDIALOGCONFIG, TD_INFORMATION_ICON, TDE_FOOTER, TDF_CALLBACK_TIMER,
        TDF_SHOW_PROGRESS_BAR, TDM_CLICK_BUTTON, TDM_ENABLE_BUTTON, TDM_SET_ELEMENT_TEXT,
        TDM_SET_PROGRESS_BAR_POS, TDM_SET_PROGRESS_BAR_RANGE, TDN_BUTTON_CLICKED, TDN_CREATED,
        TDN_TIMER,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SendMessageW, SetForegroundWindow,
        SetWindowPos,
    };
    use windows_sys::core::{BOOL, HRESULT};

    /// `ACTCTX_FLAG_ASSEMBLY_DIRECTORY_VALID` | `ACTCTX_FLAG_RESOURCE_NAME_VALID`.
    const ACTCTX_FLAGS: u32 = 0x4 | 0x8;
    /// shell32.dll's manifest that asks for Common Controls 6.
    const COMCTL6_MANIFEST: usize = 124;
    const OK_ID: i32 = 100;
    /// The progress bar counts tenths of a second.
    const TICK_MS: u32 = 100;

    type TaskDialogIndirect = unsafe extern "system" fn(
        *const TASKDIALOGCONFIG,
        *mut i32,
        *mut i32,
        *mut BOOL,
    ) -> HRESULT;

    /// What the callback needs, alive while the dialog is.
    struct State<'a> {
        read_ms: u32,
        stop: &'a AtomicBool,
        ready: bool,
        closing: bool,
        secs_left: u32,
        last_raise: u32,
        footer: Vec<u16>,
    }

    /// Common Controls 6 on this thread while it lives.
    struct Comctl6 {
        ctx: HANDLE,
        cookie: usize,
    }

    impl Comctl6 {
        fn activate() -> Result<Comctl6, String> {
            let mut dir = [0u16; 260];
            let n = unsafe { GetSystemDirectoryW(dir.as_mut_ptr(), dir.len() as u32) } as usize;
            if n == 0 || n >= dir.len() {
                return Err("no system folder".into());
            }
            let dir = String::from_utf16_lossy(&dir[..n]);
            let (source, dir_w) = (wide(&format!("{dir}\\shell32.dll")), wide(&dir));
            let ctx = ACTCTXW {
                cbSize: size_of::<ACTCTXW>() as u32,
                dwFlags: ACTCTX_FLAGS,
                lpSource: source.as_ptr(),
                lpAssemblyDirectory: dir_w.as_ptr(),
                lpResourceName: COMCTL6_MANIFEST as *const u16,
                ..Default::default()
            };
            let handle = unsafe { CreateActCtxW(&ctx) };
            if handle == INVALID_HANDLE_VALUE {
                return Err(format!(
                    "no Common Controls 6 ({})",
                    std::io::Error::last_os_error()
                ));
            }
            let mut cookie = 0usize;
            if unsafe { ActivateActCtx(handle, &mut cookie) } == 0 {
                let e = std::io::Error::last_os_error();
                unsafe { ReleaseActCtx(handle) };
                return Err(format!("Common Controls 6 not activated ({e})"));
            }
            Ok(Comctl6 {
                ctx: handle,
                cookie,
            })
        }
    }

    impl Drop for Comctl6 {
        fn drop(&mut self) {
            unsafe {
                DeactivateActCtx(0, self.cookie);
                ReleaseActCtx(self.ctx);
            }
        }
    }

    fn task_dialog() -> Result<TaskDialogIndirect, String> {
        let lib = unsafe { LoadLibraryW(wide("comctl32.dll").as_ptr()) };
        if lib.is_null() {
            return Err(format!(
                "comctl32.dll not loaded ({})",
                std::io::Error::last_os_error()
            ));
        }
        let f = unsafe { GetProcAddress(lib, c"TaskDialogIndirect".as_ptr().cast()) }
            .ok_or("this Windows has no TaskDialogIndirect")?;
        Ok(unsafe { std::mem::transmute::<_, TaskDialogIndirect>(f) })
    }

    fn raise(hwnd: HWND) {
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
    }

    fn enable_ok(hwnd: HWND, st: &mut State) {
        st.ready = true;
        unsafe { SendMessageW(hwnd, TDM_ENABLE_BUTTON as u32, OK_ID as WPARAM, 1) };
        set_footer(hwnd, st, READY_TEXT);
        if st.read_ms > 0 {
            let full = (st.read_ms / TICK_MS) as WPARAM;
            unsafe { SendMessageW(hwnd, TDM_SET_PROGRESS_BAR_POS as u32, full, 0) };
        }
    }

    fn set_footer(hwnd: HWND, st: &mut State, text: &str) {
        st.footer = wide(text);
        unsafe {
            SendMessageW(
                hwnd,
                TDM_SET_ELEMENT_TEXT as u32,
                TDE_FOOTER as WPARAM,
                st.footer.as_ptr() as LPARAM,
            )
        };
    }

    unsafe extern "system" fn callback(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        _lparam: LPARAM,
        data: isize,
    ) -> HRESULT {
        let st = unsafe { &mut *(data as *mut State) };
        match msg as i32 {
            TDN_CREATED => {
                raise(hwnd);
                unsafe { SetForegroundWindow(hwnd) };
                if st.read_ms > 0 {
                    unsafe {
                        SendMessageW(hwnd, TDM_ENABLE_BUTTON as u32, OK_ID as WPARAM, 0);
                        let range = ((st.read_ms / TICK_MS) as LPARAM) << 16;
                        SendMessageW(hwnd, TDM_SET_PROGRESS_BAR_RANGE as u32, 0, range);
                    }
                } else {
                    st.ready = true;
                }
            }
            TDN_TIMER => {
                // `wparam`: milliseconds since the dialog opened.
                let ms = wparam as u32;
                if st.stop.load(Ordering::SeqCst) && !st.closing {
                    st.closing = true;
                    unsafe {
                        SendMessageW(hwnd, TDM_ENABLE_BUTTON as u32, OK_ID as WPARAM, 1);
                        SendMessageW(hwnd, TDM_CLICK_BUTTON as u32, OK_ID as WPARAM, 0);
                    }
                    return S_OK;
                }
                if !st.ready {
                    if ms >= st.read_ms {
                        enable_ok(hwnd, st);
                    } else {
                        let pos = (ms / TICK_MS) as WPARAM;
                        unsafe { SendMessageW(hwnd, TDM_SET_PROGRESS_BAR_POS as u32, pos, 0) };
                        let left = (st.read_ms - ms).div_ceil(1000);
                        if left != st.secs_left {
                            st.secs_left = left;
                            set_footer(hwnd, st, &wait_text(left));
                        }
                    }
                }
                // Programs that put themselves on top don't cover it for long.
                if ms.saturating_sub(st.last_raise) >= 2000 {
                    st.last_raise = ms;
                    raise(hwnd);
                }
            }
            TDN_BUTTON_CLICKED => {
                // Only OK closes it, and only once it may be pressed.
                if !st.closing && (wparam as i32 != OK_ID || !st.ready) {
                    return S_FALSE;
                }
            }
            _ => {}
        }
        S_OK
    }

    /// Shows the message until OK (`Ok(true)`) or `stop` (`Ok(false)`).
    pub fn show(m: &Announcement, stop: &AtomicBool) -> Result<bool, String> {
        let _comctl6 = Comctl6::activate()?;
        let task_dialog = task_dialog()?;
        let read_ms = m.read_secs.saturating_mul(1000);
        let (window_title, title, ok) = (wide(WINDOW_TITLE), wide(&m.title), wide(OK_TEXT));
        let text = (!m.text.is_empty()).then(|| wide(&m.text.replace("\r\n", "\n")));
        let first_footer = if read_ms > 0 {
            wait_text(m.read_secs)
        } else {
            READY_TEXT.to_string()
        };
        let mut st = State {
            read_ms,
            stop,
            ready: false,
            closing: false,
            secs_left: m.read_secs,
            last_raise: 0,
            footer: wide(&first_footer),
        };
        let buttons = [TASKDIALOG_BUTTON {
            nButtonID: OK_ID,
            pszButtonText: ok.as_ptr(),
        }];
        let mut cfg = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            dwFlags: TDF_CALLBACK_TIMER
                | if read_ms > 0 {
                    TDF_SHOW_PROGRESS_BAR
                } else {
                    0
                },
            pszWindowTitle: window_title.as_ptr(),
            pszMainInstruction: title.as_ptr(),
            pszContent: text.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()),
            cButtons: buttons.len() as u32,
            pButtons: buttons.as_ptr(),
            nDefaultButton: OK_ID,
            pszFooter: st.footer.as_ptr(),
            pfCallback: Some(callback),
            lpCallbackData: &mut st as *mut State as isize,
            ..Default::default()
        };
        cfg.Anonymous1.pszMainIcon = TD_INFORMATION_ICON;
        let mut pressed = 0i32;
        let hr = unsafe {
            task_dialog(
                &cfg,
                &mut pressed,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if hr < 0 {
            return Err(format!("TaskDialogIndirect failed ({hr:#x})"));
        }
        Ok(pressed == OK_ID && !st.closing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, read_secs: u32) -> Announcement {
        Announcement {
            id: id.into(),
            title: "Maintenance tonight".into(),
            text: "Save your work before 8 pm.".into(),
            read_secs,
            created: 1,
        }
    }

    fn shown(a: &Announcer) -> Option<(String, String)> {
        a.shown.as_ref().map(|s| (s.id.clone(), s.key.clone()))
    }

    #[test]
    fn countdown_words() {
        assert_eq!(wait_text(5), "You can press OK in 5 seconds.");
        assert_eq!(wait_text(1), "You can press OK in 1 second.");
    }

    #[test]
    fn shown_to_each_signed_in_person_until_they_confirm() {
        let now = Instant::now();
        let (mut a, _rx) = Announcer::new(false);
        a.step(Some("OFFICE\\Anna"), now);
        assert!(!a.is_shown(), "no message");

        a.set(Some(msg("m1", 5)), vec![]);
        a.step(None, now);
        assert!(!a.is_shown(), "nobody signed in");
        a.step(Some("  "), now);
        assert!(!a.is_shown());
        a.step(Some("OFFICE\\Anna"), now);
        assert_eq!(shown(&a), Some(("m1".into(), "office\\anna".into())));
        // Same person: stays as it is.
        a.step(Some("office\\ANNA"), now);
        assert_eq!(shown(&a), Some(("m1".into(), "office\\anna".into())));

        // Anna presses OK: gone for her, sent to the relay once.
        a.outcome(
            Outcome::Confirmed {
                id: "m1".into(),
                user: "OFFICE\\Anna".into(),
            },
            now,
        );
        assert!(!a.is_shown());
        a.step(Some("OFFICE\\Anna"), now);
        assert!(!a.is_shown(), "not again for her");
        assert_eq!(
            a.take_unsent(),
            vec![("m1".to_string(), "OFFICE\\Anna".to_string())]
        );
        assert!(a.take_unsent().is_empty());

        // Bob signs in here later: he gets it.
        a.step(Some("bob"), now);
        assert_eq!(shown(&a), Some(("m1".into(), "bob".into())));
        // Bob confirmed on another computer: it closes here too.
        a.set(
            Some(msg("m1", 5)),
            vec!["office\\anna".into(), "Bob".into()],
        );
        a.step(Some("bob"), now);
        assert!(!a.is_shown());
        a.step(Some("office\\anna"), now);
        assert!(!a.is_shown(), "the relay's list covers Anna now");
        assert!(a.here.is_empty(), "nothing left to remember here");

        // A new message: everyone again.
        a.set(Some(msg("m2", 5)), vec![]);
        a.step(Some("office\\anna"), now);
        assert_eq!(shown(&a), Some(("m2".into(), "office\\anna".into())));
        // Someone else signs in: the message is for them now.
        a.step(Some("carl"), now);
        assert_eq!(shown(&a), Some(("m2".into(), "carl".into())));
        // Switched off: it closes.
        a.set(None, vec![]);
        a.step(Some("carl"), now);
        assert!(!a.is_shown());
    }

    #[test]
    fn a_message_that_cannot_be_shown_is_tried_again_later() {
        let now = Instant::now();
        let (mut a, _rx) = Announcer::new(false);
        a.set(Some(msg("m1", 5)), vec![]);
        a.step(Some("anna"), now);
        a.outcome(
            Outcome::Failed {
                id: "m1".into(),
                user: "anna".into(),
                error: "no".into(),
            },
            now,
        );
        assert!(!a.is_shown());
        a.step(Some("anna"), now + Duration::from_secs(10));
        assert!(!a.is_shown(), "not every second");
        a.step(Some("bob"), now + Duration::from_secs(10));
        assert!(a.is_shown(), "someone else still gets it");
        a.step(Some("anna"), now + RETRY_AFTER);
        assert!(a.is_shown());
    }

    #[test]
    fn the_demo_computer_reads_and_confirms() {
        let (mut a, mut rx) = Announcer::new(true);
        a.set(Some(msg("m1", 0)), vec![]);
        a.tick(Instant::now());
        assert!(a.is_shown());
        let o = rx.blocking_recv().unwrap();
        assert_eq!(
            o,
            Outcome::Confirmed {
                id: "m1".into(),
                user: "demo".into()
            }
        );
        a.outcome(o, Instant::now());
        assert!(!a.is_shown());
        assert_eq!(a.take_unsent(), vec![("m1".into(), "demo".into())]);

        // Closed before the time is up: no confirmation.
        a.set(Some(msg("m2", 30)), vec![]);
        a.tick(Instant::now());
        assert!(a.is_shown());
        a.set(None, vec![]);
        a.tick(Instant::now());
        assert!(!a.is_shown());
        assert_eq!(rx.blocking_recv().unwrap(), Outcome::Closed);
    }
}
