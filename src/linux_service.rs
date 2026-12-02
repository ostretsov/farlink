//! **Linux system service** (`farlink-host service`, root, systemd system unit
//! [`crate::install::LINUX_SYSTEM_UNIT`]): the Linux side of what
//! `host::service` does on Windows. It follows the active graphical session
//! of seat0 (logind) and keeps one helper (`farlink-host run`, root too) in
//! it, so the sign-in screen (greeter) can be seen and used as well as a
//! signed-in desktop. When the active session changes (sign-in, sign-out,
//! switching user, a greeter on lock) the helper is stopped and started again
//! for the new one, like the Windows service does on a session change.
//!
//! The helper gets the session's `DISPLAY` and the X server's cookie
//! (`XAUTHORITY`), found by [`xauth_candidates`] and tried one by one
//! (`farlink-host probe-display`). Without a usable X session (text console,
//! a Wayland greeter, nobody signed in) it runs with no display at all
//! ([`Target::Headless`]): the computer stays online for the shell, files,
//! wake-up and updates, and a viewer is told no desktop is running.
//!
//! The helper runs as root (like SYSTEM on Windows) because it updates the
//! program the root service starts; a user able to replace it would become
//! root. What belongs to the signed-in person is pointed at for it:
//! `FARLINK_SESSION_USER` (shown as the signed-in user), `FARLINK_SESSION_HOME`
//! (where the shell starts) and the person's sound server (`PULSE_SERVER` +
//! `PULSE_COOKIE`). Files the helper creates take the owner of their folder
//! (`files::own_like_parent`). Its `HOME` stays root's, so nothing it writes
//! lands in the person's home as root.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The program's exit code after an update; the service exits with it and
/// systemd starts the (new) program again.
pub use crate::update::EXIT_UPDATED;

/// What logind says about a session (`loginctl show-session`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionInfo {
    pub id: String,
    /// `x11`, `wayland`, `tty`, `mir`, `unspecified`.
    pub kind: String,
    /// `user`, `greeter`, `lock-screen`, `background`.
    pub class: String,
    pub display: String,
    pub user: String,
    pub uid: u32,
    pub state: String,
    pub remote: bool,
    pub leader: u32,
    /// `XAUTHORITY` of the session's programs, when the display had to be
    /// found from them (`session_display`).
    pub xauthority: Option<String>,
}

impl SessionInfo {
    /// A local X11 session with a display: one the helper can show.
    pub fn shows_x11(&self) -> bool {
        self.kind == "x11" && !self.display.is_empty() && !self.remote
    }

    /// The sign-in screen (nobody's desktop): no signed-in user, sound or home.
    pub fn is_greeter(&self) -> bool {
        self.class == "greeter"
    }
}

/// `Key=value` lines (`loginctl show-… -p …`).
pub fn parse_props(text: &str) -> HashMap<String, String> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect()
}

pub fn parse_session(text: &str) -> Option<SessionInfo> {
    let p = parse_props(text);
    let get = |k: &str| p.get(k).cloned().unwrap_or_default();
    let id = get("Id");
    if id.is_empty() {
        return None;
    }
    Some(SessionInfo {
        id,
        kind: get("Type"),
        class: get("Class"),
        display: get("Display"),
        user: get("Name"),
        uid: get("User").parse().unwrap_or(u32::MAX),
        state: get("State"),
        remote: get("Remote") == "yes",
        leader: get("Leader").parse().unwrap_or(0),
        xauthority: None,
    })
}

/// The X cookie named by an X server's command line (`-auth FILE`), and
/// whether that command line names `display` itself (LightDM, SDDM: `:0`)
/// or none (GDM: `-displayfd`), so the cookie may or may not be for it.
pub fn xserver_auth(args: &[String], display: &str) -> Option<(PathBuf, bool)> {
    let prog = args.first()?;
    let name = prog.rsplit('/').next().unwrap_or(prog);
    if !matches!(name, "Xorg" | "X" | "Xorg.bin" | "Xwayland") {
        return None;
    }
    let auth = args
        .windows(2)
        .find(|w| w[0] == "-auth")
        .map(|w| PathBuf::from(&w[1]))?;
    let names_display = args.iter().skip(1).any(|a| a.starts_with(':'));
    let exact = args.iter().skip(1).any(|a| a == display);
    if names_display && !exact {
        return None;
    }
    Some((auth, exact))
}

/// `XAUTHORITY=` in a process environment (`/proc/PID/environ`).
pub fn environ_value(environ: &[u8], key: &str) -> Option<String> {
    environ
        .split(|b| *b == 0)
        .filter_map(|e| std::str::from_utf8(e).ok())
        .find_map(|e| e.strip_prefix(key)?.strip_prefix('='))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// A process as far as finding a session's display goes.
#[derive(Debug, Clone, Default)]
pub struct ProcEnv {
    pub uid: u32,
    /// `/proc/PID/cgroup`.
    pub cgroup: String,
    /// `/proc/PID/environ`.
    pub environ: Vec<u8>,
}

/// The display (and the cookie named with it) of an X11 session logind
/// knows no display for: GDM starts Xorg with `-displayfd` and never tells
/// logind (`Display=` stays empty). The session's own programs have it in
/// their environment: first those in the session's scope
/// (`session-ID.scope`), else the same user's (GNOME's systemd user units),
/// the display most of them name. Only local displays (`:N`).
pub fn session_display(
    procs: &[ProcEnv],
    session_id: &str,
    uid: u32,
) -> Option<(String, Option<String>)> {
    let scope = format!("/session-{session_id}.scope");
    let local = |p: &ProcEnv| {
        environ_value(&p.environ, "DISPLAY")
            .filter(|d| d.starts_with(':'))
            .map(|d| (d, environ_value(&p.environ, "XAUTHORITY")))
    };
    let pick = |found: Vec<(String, Option<String>)>| -> Option<(String, Option<String>)> {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for (d, _) in &found {
            match counts.iter_mut().find(|(c, _)| c == d) {
                Some((_, n)) => *n += 1,
                None => counts.push((d.clone(), 1)),
            }
        }
        let best = counts.iter().max_by_key(|(_, n)| *n)?.0.clone();
        let xauth = found
            .iter()
            .filter(|(d, _)| *d == best)
            .find_map(|(_, x)| x.clone());
        Some((best, xauth))
    };
    let in_scope: Vec<_> = procs
        .iter()
        .filter(|p| p.uid == uid && p.cgroup.lines().any(|l| l.ends_with(&scope)))
        .filter_map(local)
        .collect();
    if !in_scope.is_empty() {
        return pick(in_scope);
    }
    pick(
        procs
            .iter()
            .filter(|p| p.uid == uid)
            .filter_map(local)
            .collect(),
    )
}

/// Cookies that may open `display`, best first, without repeats: the X
/// server naming this display, the session programs' and the session
/// leader's `XAUTHORITY`, GDM's
/// per-user file, X servers that name no display, `~/.Xauthority`.
pub fn xauth_candidates(
    display: &str,
    uid: u32,
    home: Option<&Path>,
    xservers: &[Vec<String>],
    leader_environ: Option<&[u8]>,
    session_xauthority: Option<&str>,
) -> Vec<PathBuf> {
    let mut exact = Vec::new();
    let mut unnamed = Vec::new();
    for args in xservers {
        if let Some((auth, is_exact)) = xserver_auth(args, display) {
            if is_exact {
                exact.push(auth)
            } else {
                unnamed.push(auth)
            }
        }
    }
    let mut all = exact;
    if let Some(v) = session_xauthority {
        all.push(PathBuf::from(v));
    }
    if let Some(v) = leader_environ.and_then(|e| environ_value(e, "XAUTHORITY")) {
        all.push(PathBuf::from(v));
    }
    if uid != u32::MAX {
        all.push(PathBuf::from(format!("/run/user/{uid}/gdm/Xauthority")));
    }
    all.extend(unnamed);
    if let Some(h) = home {
        all.push(PathBuf::from(format!("{}/.Xauthority", h.display())));
    }
    let mut seen = std::collections::HashSet::new();
    all.retain(|p| seen.insert(p.clone()));
    all
}

/// Where the helper runs and what it is told.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Desktop {
        session: String,
        display: String,
        xauthority: PathBuf,
        /// The signed-in person (`None` on the sign-in screen).
        person: Option<Person>,
    },
    /// No X session to show: online without a screen.
    Headless,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Person {
    pub name: String,
    pub uid: u32,
    pub home: PathBuf,
}

/// The environment the helper gets for `target` (set, or removed when `None`).
pub fn helper_env(target: &Target) -> Vec<(&'static str, Option<String>)> {
    match target {
        Target::Headless => vec![
            ("DISPLAY", None),
            ("XAUTHORITY", None),
            ("FARLINK_SESSION_USER", Some(String::new())),
            ("FARLINK_SESSION_HOME", None),
            ("PULSE_SERVER", None),
            ("PULSE_COOKIE", None),
        ],
        Target::Desktop {
            display,
            xauthority,
            person,
            ..
        } => {
            let mut env = vec![
                ("DISPLAY", Some(display.clone())),
                ("XAUTHORITY", Some(xauthority.display().to_string())),
            ];
            match person {
                Some(p) => env.extend([
                    ("FARLINK_SESSION_USER", Some(p.name.clone())),
                    ("FARLINK_SESSION_HOME", Some(p.home.display().to_string())),
                    (
                        "PULSE_SERVER",
                        Some(format!("unix:/run/user/{}/pulse/native", p.uid)),
                    ),
                    (
                        "PULSE_COOKIE",
                        Some(format!("{}/.config/pulse/cookie", p.home.display())),
                    ),
                ]),
                None => env.extend([
                    ("FARLINK_SESSION_USER", Some(String::new())),
                    ("FARLINK_SESSION_HOME", None),
                    ("PULSE_SERVER", None),
                    ("PULSE_COOKIE", None),
                ]),
            }
            env
        }
    }
}

/// The session the helper should follow now, from logind's answers.
/// `None` = no X session to show (headless).
pub fn session_to_show(active: Option<&SessionInfo>) -> Option<&SessionInfo> {
    active.filter(|s| s.shows_x11())
}

/// What the service does on a look at the sessions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Next {
    Keep,
    /// No helper: start one (on the desktop if it opens, else headless).
    Start,
    /// The helper follows a session that is no longer the one to show: stop
    /// it and start one for the new state.
    Replace,
    /// A headless helper while a desktop is there to show: if it opens now,
    /// move the helper there (else keep it as it is).
    TryDesktop,
}

/// `running` = the session the helper follows (`""` = headless, `None` = no
/// helper); `wanted` = the session to show (`""` = none); `retry_due` = the
/// wanted desktop was not found unusable just now.
pub fn next_step(running: Option<&str>, wanted: &str, retry_due: bool) -> Next {
    match running {
        None => Next::Start,
        Some(r) if r == wanted => Next::Keep,
        Some("") if retry_due => Next::TryDesktop,
        Some("") => Next::Keep,
        Some(_) => Next::Replace,
    }
}

/// True when this process runs in the cgroup of a Farlink helper unit, so
/// stopping that unit (as an installer does) would end this process too.
pub fn inside_helper_unit(proc_self_cgroup: &str) -> bool {
    proc_self_cgroup
        .lines()
        .filter_map(|l| l.rsplit(':').next())
        .any(|path| path.split('/').any(|part| part == "farlink-host.service"))
}

#[cfg(target_os = "linux")]
pub use imp::run;

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use anyhow::Result;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    const TICK: Duration = Duration::from_secs(1);
    /// A session whose display could not be opened is tried again this often
    /// (its X server may still be starting).
    const RETRY_PROBE: Duration = Duration::from_secs(5);
    const STOP_WAIT: Duration = Duration::from_secs(3);

    fn loginctl(args: &[&str]) -> Option<String> {
        let out = Command::new("loginctl")
            .args(args)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn active_session_id() -> Option<String> {
        let id = loginctl(&["show-seat", "seat0", "-p", "ActiveSession", "--value"])?;
        let id = id.trim();
        (!id.is_empty()).then(|| id.to_string())
    }

    fn session_info(id: &str) -> Option<SessionInfo> {
        parse_session(&loginctl(&[
            "show-session",
            id,
            "-p",
            "Id",
            "-p",
            "Type",
            "-p",
            "Class",
            "-p",
            "Display",
            "-p",
            "Name",
            "-p",
            "User",
            "-p",
            "State",
            "-p",
            "Remote",
            "-p",
            "Leader",
        ])?)
    }

    fn x_servers() -> Vec<Vec<String>> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
            .map(|raw| {
                raw.split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect::<Vec<_>>()
            })
            .filter(|args| args.iter().any(|a| a == "-auth"))
            .collect()
    }

    fn processes() -> Vec<ProcEnv> {
        use std::os::unix::fs::MetadataExt;
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            })
            .filter_map(|e| {
                let p = e.path();
                Some(ProcEnv {
                    uid: std::fs::metadata(&p).ok()?.uid(),
                    cgroup: std::fs::read_to_string(p.join("cgroup")).unwrap_or_default(),
                    environ: std::fs::read(p.join("environ")).ok()?,
                })
            })
            .collect()
    }

    /// Fill in the display of an X11 session logind has none for (GDM),
    /// remembered per session so `/proc` is not read every second.
    fn complete(
        mut s: SessionInfo,
        known: &mut Option<(String, String, Option<String>)>,
    ) -> SessionInfo {
        if s.kind != "x11" || !s.display.is_empty() {
            return s;
        }
        if known.as_ref().is_none_or(|(id, ..)| *id != s.id) {
            *known = session_display(&processes(), &s.id, s.uid).map(|(d, x)| {
                log::info!(
                    "session {} has no display in logind; its programs use {d}",
                    s.id
                );
                (s.id.clone(), d, x)
            });
        }
        if let Some((_, d, x)) = known.as_ref().filter(|(id, ..)| *id == s.id) {
            s.display = d.clone();
            s.xauthority = x.clone();
        }
        s
    }

    fn person(s: &SessionInfo) -> Option<Person> {
        if s.is_greeter() || s.uid == u32::MAX {
            return None;
        }
        let pw = unsafe { libc::getpwuid(s.uid) };
        let home = if pw.is_null() {
            PathBuf::from(format!("/home/{}", s.user))
        } else {
            PathBuf::from(
                unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) }
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        Some(Person {
            name: s.user.clone(),
            uid: s.uid,
            home,
        })
    }

    /// Does `farlink-host probe-display` open `display` with this cookie?
    fn opens(exe: &Path, display: &str, xauth: &Path) -> bool {
        if !xauth.is_file() {
            return false;
        }
        let Ok(mut child) = Command::new(exe)
            .arg("probe-display")
            .env("DISPLAY", display)
            .env("XAUTHORITY", xauth)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if started.elapsed() < STOP_WAIT => {
                    std::thread::sleep(Duration::from_millis(50))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }

    fn desktop_target(exe: &Path, s: &SessionInfo) -> Option<Target> {
        let person = person(s);
        let leader_env = (s.leader != 0)
            .then(|| std::fs::read(format!("/proc/{}/environ", s.leader)).ok())
            .flatten();
        let candidates = xauth_candidates(
            &s.display,
            s.uid,
            person.as_ref().map(|p| p.home.as_path()),
            &x_servers(),
            leader_env.as_deref(),
            s.xauthority.as_deref(),
        );
        let xauthority = candidates.into_iter().find(|c| opens(exe, &s.display, c))?;
        Some(Target::Desktop {
            session: s.id.clone(),
            display: s.display.clone(),
            xauthority,
            person,
        })
    }

    struct Running {
        child: Child,
        /// Session id followed ("" = headless).
        session: String,
    }

    fn stop(mut r: Running) {
        let pid = r.child.id() as libc::pid_t;
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let started = Instant::now();
        while started.elapsed() < STOP_WAIT {
            if let Ok(Some(_)) = r.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = r.child.kill();
        let _ = r.child.wait();
    }

    fn start(exe: &Path, target: &Target) -> Result<Child> {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(exe);
        cmd.arg("run").stdin(Stdio::null());
        // The helper ends with the service, however the service ends.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        for (k, v) in helper_env(target) {
            match v {
                Some(v) => cmd.env(k, v),
                None => cmd.env_remove(k),
            };
        }
        Ok(cmd.spawn()?)
    }

    /// Run until the helper was updated ([`EXIT_UPDATED`]: systemd starts
    /// the new program); otherwise forever.
    pub fn run() -> Result<i32> {
        let exe = std::env::current_exe()?;
        let mut running: Option<Running> = None;
        // Session whose display could not be opened, and when it was tried.
        let mut unusable: Option<(String, Instant)> = None;
        let mut last_active: Option<String> = None;
        // Display found from the session's programs (session id, display, cookie).
        let mut found: Option<(String, String, Option<String>)> = None;
        loop {
            if let Some(r) = &mut running
                && let Ok(Some(status)) = r.child.try_wait()
            {
                running = None;
                if status.code() == Some(EXIT_UPDATED) {
                    log::info!("the helper was updated; restarting the service");
                    return Ok(EXIT_UPDATED);
                }
                log::warn!("the helper stopped ({status}); starting it again");
                std::thread::sleep(Duration::from_secs(2));
            }
            let active = active_session_id()
                .and_then(|id| session_info(&id))
                .map(|s| complete(s, &mut found));
            let id = active.as_ref().map(|s| s.id.clone());
            if id != last_active {
                match &active {
                    Some(s) => log::info!(
                        "active session {} ({} {}, display {:?}, {})",
                        s.id,
                        s.class,
                        s.kind,
                        s.display,
                        s.user
                    ),
                    None => log::info!("no active session on seat0"),
                }
                last_active = id;
            }
            let show = session_to_show(active.as_ref());
            let wanted = show.map(|s| s.id.as_str()).unwrap_or("");
            let retry_due = unusable
                .as_ref()
                .is_none_or(|(id, at)| id != wanted || at.elapsed() >= RETRY_PROBE);
            let target = match next_step(
                running.as_ref().map(|r| r.session.as_str()),
                wanted,
                retry_due,
            ) {
                Next::Keep => None,
                Next::Replace => {
                    log::info!("the active session changed; stopping the helper");
                    stop(running.take().unwrap());
                    Some(Target::Headless) // decided below
                }
                Next::Start => Some(Target::Headless),
                Next::TryDesktop => match show.and_then(|s| desktop_target(&exe, s)) {
                    Some(t) => {
                        log::info!(
                            "the desktop of session {wanted} opens now; moving the helper there"
                        );
                        stop(running.take().unwrap());
                        Some(t)
                    }
                    None => {
                        unusable = Some((wanted.to_string(), Instant::now()));
                        None
                    }
                },
            };
            if let Some(mut target) = target {
                if matches!(target, Target::Headless)
                    && let Some(s) = show
                {
                    match desktop_target(&exe, s) {
                        Some(t) => target = t,
                        None => {
                            log::warn!(
                                "cannot open display {} of session {}; running without a screen",
                                s.display,
                                s.id
                            );
                            unusable = Some((s.id.clone(), Instant::now()));
                        }
                    }
                }
                let session = match &target {
                    Target::Desktop { session, .. } => session.clone(),
                    Target::Headless => String::new(),
                };
                running = spawn(&exe, &target, &session);
                if running.is_none() {
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
            std::thread::sleep(TICK);
        }
    }

    fn spawn(exe: &Path, target: &Target, session: &str) -> Option<Running> {
        match start(exe, target) {
            Ok(child) => {
                match target {
                    Target::Desktop {
                        display,
                        xauthority,
                        person,
                        ..
                    } => log::info!(
                        "helper started on display {display} ({}, cookie {})",
                        person
                            .as_ref()
                            .map(|p| p.name.as_str())
                            .unwrap_or("sign-in screen"),
                        xauthority.display()
                    ),
                    Target::Headless => log::info!("helper started without a screen"),
                }
                Some(Running {
                    child,
                    session: session.to_string(),
                })
            }
            Err(e) => {
                log::error!("starting the helper: {e:#}");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn logind_session_is_read() {
        let s = parse_session(
            "Id=c1\nUser=1000\nName=artem\nDisplay=:0\nRemote=no\nLeader=3811\nType=x11\nClass=user\nState=active\n",
        )
        .unwrap();
        assert_eq!(s.id, "c1");
        assert_eq!(s.uid, 1000);
        assert_eq!(s.user, "artem");
        assert_eq!(s.leader, 3811);
        assert!(s.shows_x11());
        assert!(!s.is_greeter());
        assert_eq!(parse_session("Type=x11\n"), None);
    }

    #[test]
    fn only_local_x11_sessions_with_a_display_are_shown() {
        let base = parse_session(
            "Id=2\nType=x11\nClass=greeter\nDisplay=:0\nRemote=no\nUser=127\nName=gdm\n",
        )
        .unwrap();
        assert!(base.shows_x11() && base.is_greeter());
        assert_eq!(session_to_show(Some(&base)), Some(&base));
        let wayland = SessionInfo {
            kind: "wayland".into(),
            ..base.clone()
        };
        let tty = SessionInfo {
            kind: "tty".into(),
            display: String::new(),
            ..base.clone()
        };
        let starting = SessionInfo {
            display: String::new(),
            ..base.clone()
        };
        let remote = SessionInfo {
            remote: true,
            ..base.clone()
        };
        for s in [&wayland, &tty, &starting, &remote] {
            assert_eq!(session_to_show(Some(s)), None, "{s:?}");
        }
        assert_eq!(session_to_show(None), None);
    }

    #[test]
    fn x_server_cookie_from_its_command_line() {
        let lightdm = args(
            "/usr/lib/xorg/Xorg -core :0 -seat seat0 -auth /var/run/lightdm/root/:0 -nolisten tcp vt7",
        );
        assert_eq!(
            xserver_auth(&lightdm, ":0"),
            Some(("/var/run/lightdm/root/:0".into(), true))
        );
        // Another display's server is not this one's.
        assert_eq!(xserver_auth(&lightdm, ":1"), None);
        let gdm = args(
            "/usr/lib/xorg/Xorg vt1 -displayfd 3 -auth /run/user/127/gdm/Xauthority -nolisten tcp",
        );
        assert_eq!(
            xserver_auth(&gdm, ":0"),
            Some(("/run/user/127/gdm/Xauthority".into(), false))
        );
        assert_eq!(xserver_auth(&args("/usr/bin/bash -auth x"), ":0"), None);
        assert_eq!(xserver_auth(&args("/usr/lib/xorg/Xorg :0"), ":0"), None);
    }

    #[test]
    fn cookie_candidates_best_first_without_repeats() {
        let servers = vec![
            args("/usr/lib/xorg/Xorg vt1 -displayfd 3 -auth /run/user/127/gdm/Xauthority"),
            args("/usr/lib/xorg/Xorg :1 -auth /var/run/lightdm/root/:1"),
            args("/usr/lib/xorg/Xorg :0 -auth /var/run/lightdm/root/:0"),
        ];
        let env = b"HOME=/home/v\0XAUTHORITY=/home/v/.Xauthority\0DISPLAY=:0\0";
        let c = xauth_candidates(
            ":0",
            1000,
            Some(Path::new("/home/v")),
            &servers,
            Some(env),
            None,
        );
        let c: Vec<String> = c.iter().map(|p| p.display().to_string()).collect();
        assert_eq!(
            c,
            [
                "/var/run/lightdm/root/:0",
                "/home/v/.Xauthority",
                "/run/user/1000/gdm/Xauthority",
                "/run/user/127/gdm/Xauthority",
            ]
        );
        // The greeter (no person, no home).
        let c = xauth_candidates(":0", 127, None, &servers[..1], None, None);
        assert_eq!(c, [PathBuf::from("/run/user/127/gdm/Xauthority")]);
    }

    fn proc_env(uid: u32, cgroup: &str, env: &str) -> ProcEnv {
        ProcEnv {
            uid,
            cgroup: cgroup.into(),
            environ: env.replace(' ', "\0").into_bytes(),
        }
    }

    #[test]
    fn gdm_session_display_comes_from_its_programs() {
        // What velox-desktop showed: logind Display= empty, Xorg -displayfd.
        let scope = "0::/user.slice/user-1000.slice/session-1.scope";
        let user_unit = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/org.gnome.Shell@x11.service";
        let procs = vec![
            proc_env(1000, scope, "HOME=/home/velox"), // Xorg itself: no DISPLAY
            proc_env(
                1000,
                scope,
                "DISPLAY=:0 XAUTHORITY=/run/user/1000/gdm/Xauthority",
            ),
            proc_env(1000, user_unit, "DISPLAY=:0"),
            proc_env(1000, user_unit, "DISPLAY=localhost:10.0"), // ssh -X: not local
            proc_env(0, scope, "DISPLAY=:5"),                    // another user's process
        ];
        assert_eq!(
            session_display(&procs, "1", 1000),
            Some((":0".into(), Some("/run/user/1000/gdm/Xauthority".into())))
        );
        // Nothing in the session's scope names it: the user's programs do.
        let procs = vec![
            proc_env(1000, user_unit, "DISPLAY=:1"),
            proc_env(1000, user_unit, "DISPLAY=:1 XAUTHORITY=/x"),
            proc_env(1000, user_unit, "DISPLAY=:9"),
        ];
        assert_eq!(
            session_display(&procs, "1", 1000),
            Some((":1".into(), Some("/x".into())))
        );
        // Session 12's scope is not session 1's.
        let procs = vec![proc_env(
            1000,
            "0::/user.slice/user-1000.slice/session-12.scope",
            "DISPLAY=:2",
        )];
        assert_eq!(
            session_display(&procs, "1", 1000),
            Some((":2".into(), None))
        );
        assert_eq!(
            session_display(
                &[proc_env(1000, scope, "DISPLAY=localhost:10.0")],
                "1",
                1000
            ),
            None
        );
        assert_eq!(session_display(&[], "1", 1000), None);
    }

    #[test]
    fn the_sessions_own_cookie_is_tried_first_after_the_x_server_naming_it() {
        let gdm = vec![args(
            "/usr/lib/xorg/Xorg vt2 -displayfd 3 -auth /run/user/1000/gdm/Xauthority",
        )];
        let c = xauth_candidates(
            ":0",
            1000,
            Some(Path::new("/home/velox")),
            &gdm,
            None,
            Some("/run/user/1000/gdm/Xauthority"),
        );
        assert_eq!(
            c,
            [
                PathBuf::from("/run/user/1000/gdm/Xauthority"),
                PathBuf::from("/home/velox/.Xauthority")
            ]
        );
    }

    #[test]
    fn environment_values() {
        let env = b"A=1\0XAUTHORITY=/x\0XAUTHORITY_B=2\0EMPTY=\0";
        assert_eq!(environ_value(env, "XAUTHORITY").as_deref(), Some("/x"));
        assert_eq!(environ_value(env, "EMPTY"), None);
        assert_eq!(environ_value(env, "MISSING"), None);
    }

    fn env_of(t: &Target) -> HashMap<&'static str, Option<String>> {
        helper_env(t).into_iter().collect()
    }

    #[test]
    fn helper_environment_per_target() {
        let person = Person {
            name: "velox".into(),
            uid: 1000,
            home: "/home/velox".into(),
        };
        let desk = Target::Desktop {
            session: "2".into(),
            display: ":1".into(),
            xauthority: "/run/user/1000/gdm/Xauthority".into(),
            person: Some(person),
        };
        let e = env_of(&desk);
        assert_eq!(e["DISPLAY"].as_deref(), Some(":1"));
        assert_eq!(
            e["XAUTHORITY"].as_deref(),
            Some("/run/user/1000/gdm/Xauthority")
        );
        assert_eq!(e["FARLINK_SESSION_USER"].as_deref(), Some("velox"));
        assert_eq!(e["FARLINK_SESSION_HOME"].as_deref(), Some("/home/velox"));
        assert_eq!(
            e["PULSE_SERVER"].as_deref(),
            Some("unix:/run/user/1000/pulse/native")
        );
        assert_eq!(
            e["PULSE_COOKIE"].as_deref(),
            Some("/home/velox/.config/pulse/cookie")
        );
        // HOME is never pointed at the person's: root would write there.
        assert!(!e.contains_key("HOME"));

        let greeter = Target::Desktop {
            session: "1".into(),
            display: ":0".into(),
            xauthority: "/a".into(),
            person: None,
        };
        let e = env_of(&greeter);
        assert_eq!(e["DISPLAY"].as_deref(), Some(":0"));
        assert_eq!(e["FARLINK_SESSION_USER"].as_deref(), Some(""));
        assert_eq!(e["PULSE_SERVER"], None);

        let e = env_of(&Target::Headless);
        assert_eq!(e["DISPLAY"], None);
        assert_eq!(e["XAUTHORITY"], None);
    }

    #[test]
    fn the_helper_follows_the_active_session() {
        // Nothing running yet.
        assert_eq!(next_step(None, "c1", true), Next::Start);
        assert_eq!(next_step(None, "", true), Next::Start);
        // Same session (or still nothing to show): keep it.
        assert_eq!(next_step(Some("c1"), "c1", true), Next::Keep);
        assert_eq!(next_step(Some(""), "", true), Next::Keep);
        // Signed in, signed out, switched user, text console: follow.
        assert_eq!(next_step(Some("c1"), "c2", true), Next::Replace);
        assert_eq!(next_step(Some("c2"), "", true), Next::Replace);
        // Headless while a desktop is there: try it, but not on every look.
        assert_eq!(next_step(Some(""), "c3", true), Next::TryDesktop);
        assert_eq!(next_step(Some(""), "c3", false), Next::Keep);
    }

    #[test]
    fn helper_unit_cgroup_is_recognised() {
        assert!(inside_helper_unit(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/farlink-host.service\n"
        ));
        assert!(inside_helper_unit(
            "0::/system.slice/farlink-host.service\n"
        ));
        assert!(!inside_helper_unit(
            "0::/user.slice/user-1000.slice/session-c1.scope\n"
        ));
        assert!(!inside_helper_unit(
            "0::/system.slice/farlink-host.service-extra\n"
        ));
    }
}
