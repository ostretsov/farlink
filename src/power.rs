//! The computer going to sleep and waking up, as the helper hears it.
//!
//! Windows: `PowerRegisterSuspendResumeNotification` with a callback (no
//! window needed, works in the helper's own process). On suspend the callback
//! waits up to [`GOODBYE_WAIT`] for the helper to tell the relay
//! ([`crate::proto::AgentMsg::Sleeping`]), since Windows carries on going to
//! sleep as soon as it returns. Other systems: nothing is ever reported (the
//! relay's pings notice a sleeping computer instead).

use crate::proto::PowerAction;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// How long going to sleep is held up for the goodbye to the relay.
pub const GOODBYE_WAIT: Duration = Duration::from_millis(1500);

#[derive(Debug)]
pub enum PowerEvent {
    /// About to sleep: answer on the sender once the relay was told (or give up).
    Suspend(std::sync::mpsc::SyncSender<()>),
    /// Awake again: the old connections are most likely dead.
    Resume,
}

/// Starts listening (once per process; later calls get a channel that stays quiet).
pub fn watch() -> UnboundedReceiver<PowerEvent> {
    let (tx, rx) = unbounded_channel();
    #[cfg(windows)]
    if let Err(e) = win::register(tx.clone()) {
        log::warn!("cannot follow sleep and wake-up: {e}");
    }
    // Kept so the channel never closes: a closed one would wake every `select!`.
    std::mem::forget(tx);
    rx
}

/// What a Windows power broadcast means for the helper.
#[cfg_attr(not(windows), allow(dead_code))]
fn event_kind(kind: u32) -> Option<bool> {
    const PBT_APMSUSPEND: u32 = 4;
    const PBT_APMRESUMESUSPEND: u32 = 7;
    const PBT_APMRESUMEAUTOMATIC: u32 = 18;
    match kind {
        PBT_APMSUSPEND => Some(true),
        PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => Some(false),
        _ => None,
    }
}

/// Hands a broadcast to the helper; on suspend waits for its goodbye.
#[cfg_attr(not(windows), allow(dead_code))]
fn deliver(tx: &UnboundedSender<PowerEvent>, kind: u32) {
    match event_kind(kind) {
        Some(true) => {
            let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
            if tx.send(PowerEvent::Suspend(done_tx)).is_ok() {
                let _ = done_rx.recv_timeout(GOODBYE_WAIT);
            }
        }
        Some(false) => {
            let _ = tx.send(PowerEvent::Resume);
        }
        None => {}
    }
}

/// Windows waits this long before restarting / shutting down, so the helper's
/// answer still reaches the relay.
const WINDOWS_DELAY_SECS: u32 = 3;

/// The program and its arguments that restart / switch off this computer
/// (Windows: `shutdown.exe`, open programs are closed without asking; Linux:
/// `systemctl`, the helper runs as root).
fn power_command(action: PowerAction, windows: bool) -> (String, Vec<String>) {
    if windows {
        let exe = std::env::var("SystemRoot")
            .map(|r| format!(r"{r}\System32\shutdown.exe"))
            .unwrap_or_else(|_| "shutdown.exe".into());
        let what = if action == PowerAction::Restart {
            "/r"
        } else {
            "/s"
        };
        let args = [
            what,
            "/f",
            "/t",
            &WINDOWS_DELAY_SECS.to_string(),
            "/d",
            "p:0:0",
            "/c",
            "Farlink: asked by the administrator",
        ];
        (exe, args.iter().map(|a| a.to_string()).collect())
    } else {
        let what = if action == PowerAction::Restart {
            "reboot"
        } else {
            "poweroff"
        };
        (
            "systemctl".into(),
            vec!["--no-ask-password".into(), what.into()],
        )
    }
}

/// Restart or switch off this computer (blocking: waits for the system to
/// take the order). The demo helper only logs it.
pub fn perform(action: PowerAction, demo: bool) -> Result<(), String> {
    let (program, args) = power_command(action, cfg!(windows));
    if demo {
        log::info!("demo: would run {program} {}", args.join(" "));
        return Ok(());
    }
    log::warn!(
        "{} asked by the administrator: {program} {}",
        action.name(),
        args.join(" ")
    );
    let mut cmd = std::process::Command::new(&program);
    cmd.args(&args).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        .output()
        .map_err(|e| format!("{program} did not start: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let said = if said.is_empty() {
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    } else {
        said
    };
    Err(if said.is_empty() {
        format!("{program} failed ({})", out.status)
    } else {
        said
    })
}

#[cfg(windows)]
mod win {
    use super::PowerEvent;
    use std::sync::OnceLock;
    use tokio::sync::mpsc::UnboundedSender;
    use windows_sys::Win32::System::Power::{
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, PowerRegisterSuspendResumeNotification,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;

    static SENDER: OnceLock<UnboundedSender<PowerEvent>> = OnceLock::new();

    unsafe extern "system" fn callback(
        _context: *const core::ffi::c_void,
        kind: u32,
        _setting: *const core::ffi::c_void,
    ) -> u32 {
        if let Some(tx) = SENDER.get() {
            super::deliver(tx, kind);
        }
        0
    }

    pub fn register(tx: UnboundedSender<PowerEvent>) -> Result<(), String> {
        if SENDER.set(tx).is_err() {
            return Ok(()); // already listening
        }
        // Windows keeps using these for as long as the program runs.
        let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
            Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(callback),
                Context: std::ptr::null_mut(),
            }));
        let mut handle: *mut core::ffi::c_void = std::ptr::null_mut();
        let err = unsafe {
            PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                params as *mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS as _,
                &mut handle,
            )
        };
        if err == 0 {
            Ok(())
        } else {
            Err(format!("error {err}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suspend_waits_for_the_goodbye_and_resume_does_not() {
        let (tx, mut rx) = unbounded_channel();
        let t = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            deliver(&tx, 4);
            let waited = start.elapsed();
            deliver(&tx, 18);
            deliver(&tx, 10); // a battery broadcast: nothing
            waited
        });
        let Some(PowerEvent::Suspend(done)) = rx.blocking_recv() else {
            panic!("no suspend")
        };
        std::thread::sleep(Duration::from_millis(50));
        done.send(()).unwrap();
        let waited = t.join().unwrap();
        assert!(
            waited >= Duration::from_millis(50) && waited < GOODBYE_WAIT,
            "{waited:?}"
        );
        assert!(matches!(rx.blocking_recv(), Some(PowerEvent::Resume)));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn restart_and_shutdown_commands() {
        let (p, a) = power_command(PowerAction::Restart, false);
        assert_eq!(
            (p.as_str(), a.join(" ").as_str()),
            ("systemctl", "--no-ask-password reboot")
        );
        let (_, a) = power_command(PowerAction::Shutdown, false);
        assert_eq!(a.last().unwrap(), "poweroff");
        let (p, a) = power_command(PowerAction::Restart, true);
        assert!(p.ends_with("shutdown.exe"), "{p}");
        assert_eq!(&a[..4], ["/r", "/f", "/t", "3"]);
        let (_, a) = power_command(PowerAction::Shutdown, true);
        assert_eq!(a[0], "/s");
    }

    #[test]
    fn the_demo_helper_never_switches_anything_off() {
        assert_eq!(perform(PowerAction::Shutdown, true), Ok(()));
    }

    #[test]
    fn suspend_gives_up_when_nobody_answers() {
        let (tx, mut rx) = unbounded_channel();
        let start = std::time::Instant::now();
        let t = std::thread::spawn(move || deliver(&tx, 4));
        let _held = rx.blocking_recv(); // received, never answered
        t.join().unwrap();
        assert!(start.elapsed() >= GOODBYE_WAIT);
    }
}
