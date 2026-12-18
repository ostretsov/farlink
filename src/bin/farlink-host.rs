//! farlink-host — the helper on every remote computer. It can only be
//! controlled, never controls others, and only connects out to your server.
//!
//! ```text
//! farlink-host install --server https://remote.example.com --token TOKEN   # done by the install link
//! farlink-host run [--demo]                                                # normal operation
//! farlink-host service                                                     # system service entry (Windows, Linux)
//! farlink-host uninstall
//! ```

// Console program on purpose: the installer shows its progress, and the
// service starts the helper with CREATE_NO_WINDOW so no window appears.

use anyhow::{Context, Result};
use farlink::config::{HostConfig, load_host_config, save_json};
use farlink::host::{FileLogger, HostOptions, run_agent};
use farlink::instance::HelperLock;
use farlink::util::Args;

const HELP: &str = "farlink-host — Farlink host for remote computers

USAGE:
  farlink-host install --server URL --token TOKEN [--user NAME] [--install-id ID] [--dry-run]
  farlink-host run [--demo] [--server URL --token TOKEN]
  farlink-host service          (started by the system service)
  farlink-host uninstall [--dry-run]
  farlink-host version";

#[cfg(windows)]
const STOP_HINT: &str = "sc stop FarlinkHost";
#[cfg(not(windows))]
const STOP_HINT: &str = "sudo systemctl stop farlink-host";

fn main() {
    let args = Args::parse(
        std::env::args().skip(1),
        &["server", "token", "user", "install-id"],
    );
    let code = match real_main(&args) {
        Ok(code) => code,
        Err(e) => {
            log::error!("{e:#}");
            eprintln!("error: {e:#}");
            1
        }
    };
    std::process::exit(code);
}

fn real_main(args: &Args) -> Result<i32> {
    match args.command().unwrap_or("run") {
        "run" => {
            let (path, mut cfg) = load_host_config();
            if std::env::var_os("FARLINK_LOG_STDERR").is_some() || args.has("verbose") {
                env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                    .init();
            } else {
                let _ = FileLogger::install(&path.with_file_name("host.log"));
            }
            // One helper per computer: a second copy would push this one off the
            // relay (same computer id) and the computer would look offline.
            let lock_path = farlink::instance::lock_path(&path);
            let Some(_lock) = HelperLock::take(&lock_path)
                .with_context(|| format!("cannot take {}", lock_path.display()))?
            else {
                let pid = HelperLock::holder(&lock_path)
                    .map(|p| format!(" (process {p})"))
                    .unwrap_or_default();
                let msg = format!(
                    "another Farlink host is already running on this computer{pid}; this copy stops. \
                     To run one by hand, stop the installed one first ({STOP_HINT})"
                );
                log::warn!("{msg}");
                eprintln!("{msg}");
                return Ok(0);
            };
            if let (Some(s), Some(t)) = (args.get("server"), args.get("token")) {
                cfg = HostConfig {
                    server_url: farlink::util::normalize_server_url(s),
                    enroll_token: Some(t.into()),
                    ..Default::default()
                };
                save_json(&path, &cfg)?;
            }
            log::info!("Farlink host {} starting", farlink::VERSION);
            let opts = HostOptions {
                demo: args.has("demo"),
                no_update: args.has("no-update"),
            };
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(run_agent(path, cfg, opts))
        }
        "install" => {
            let server = farlink::util::normalize_server_url(
                args.get("server").context("--server is required")?,
            );
            let token = args.get("token").context("--token is required")?;
            let dry = args.has("dry-run");
            // The install scripts pass the id their own log part uses; run
            // by hand, the helper makes one up.
            let install_id = args
                .get("install-id")
                .filter(|id| farlink::install_log::valid_id(id))
                .map(str::to_string)
                .unwrap_or_else(|| farlink::util::random_token(16));
            let all_args: Vec<String> = std::env::args().skip(1).collect();
            let mut log = farlink::install::install_log_header(&all_args, dry);
            // Every line goes to the relay as it happens: a step that hangs
            // or a restart in the middle still shows how far it got.
            let mut live =
                (!dry).then(|| farlink::install::LiveLog::to_relay(&server, token, &install_id));
            let mut report = |text: &str| {
                if let Some(live) = live.as_mut() {
                    live.update(text);
                }
            };
            report(&log);
            let result = install_helper(
                args,
                &server,
                token,
                &install_id,
                dry,
                &mut log,
                &mut report,
            );
            if let Err(e) = &result
                && !log.contains("error: ")
            {
                log.push_str(&format!("error: {e:#}\n"));
            }
            if let Some(live) = live {
                let took = live.elapsed();
                let all_sent = live.finish(&log, std::time::Duration::from_secs(20));
                let outcome = if result.is_ok() { "ok" } else { "failed" };
                let text =
                    farlink::install::final_install_part(&log, all_sent, result.is_ok(), took);
                if let Err(e) =
                    farlink::install::send_install_log(&server, token, &install_id, outcome, &text)
                {
                    println!("(The installation log could not be sent to the server: {e})");
                }
            }
            result.map(|_| 0)
        }
        "uninstall" => {
            #[cfg(windows)]
            {
                let pf =
                    std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
                let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
                farlink::install::execute(
                    &farlink::install::host_windows_uninstall_plan(pf.as_ref(), pd.as_ref()),
                    args.has("dry-run"),
                )?;
            }
            #[cfg(not(windows))]
            {
                if !args.has("dry-run") && unsafe { libc::geteuid() } != 0 {
                    anyhow::bail!(
                        "run it as root: sudo {} uninstall",
                        std::env::current_exe()?.display()
                    );
                }
                farlink::install::execute(
                    &farlink::install::host_linux_uninstall_plan(),
                    args.has("dry-run"),
                )?;
            }
            Ok(0)
        }
        "service" => {
            let (path, _) = load_host_config();
            if std::env::var_os("FARLINK_LOG_STDERR").is_some() || args.has("verbose") {
                env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                    .init();
            } else {
                let _ = FileLogger::install(&path.with_file_name("service.log"));
            }
            #[cfg(windows)]
            {
                farlink::host::service::run()?;
                Ok(0)
            }
            #[cfg(target_os = "linux")]
            {
                log::info!("Farlink service {} starting", farlink::VERSION);
                farlink::linux_service::run()
            }
            #[cfg(not(any(windows, target_os = "linux")))]
            Ok(0)
        }
        // The Linux service asks whether a display opens with a cookie
        // (`linux_service`): 0 = yes.
        "probe-display" => Ok(if farlink::desktop::open_desktop().is_ok() {
            0
        } else {
            1
        }),
        "version" | "--version" => {
            println!("{}", farlink::VERSION);
            Ok(0)
        }
        _ => {
            println!("{HELP}");
            Ok(0)
        }
    }
}

/// Install the helper on this computer; everything shown also goes to `log`.
fn install_helper(
    args: &Args,
    server: &str,
    token: &str,
    install_id: &str,
    dry: bool,
    log: &mut String,
    report: &mut dyn FnMut(&str),
) -> Result<()> {
    #[cfg(windows)]
    let steps = {
        let _ = args;
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        // An earlier install's identity is kept (running the command again
        // must not make this a second computer).
        let previous: HostConfig = farlink::config::load_json(
            &std::path::Path::new(&pd).join("Farlink").join("host.json"),
        );
        farlink::install::host_windows_plan(
            server,
            token,
            Some(install_id),
            pf.as_ref(),
            pd.as_ref(),
            &[previous],
        )
    };
    #[cfg(not(windows))]
    let steps = {
        use farlink::install::{LinuxHost, OldLinuxUser};
        // The desktop user only matters for a helper installed before the
        // system service (it ran as that user's service).
        let user = args
            .get("user")
            .map(str::to_string)
            .or_else(|| std::env::var("SUDO_USER").ok())
            .filter(|u| !u.is_empty() && u != "root");
        let old_user = match user {
            Some(name) => {
                let (uid, home) =
                    user_entry(&name).with_context(|| format!("user '{name}' not found"))?;
                Some(OldLinuxUser { name, uid, home })
            }
            None => None,
        };
        if !dry && unsafe { libc::geteuid() } != 0 {
            anyhow::bail!("the host is installed as root: run the install command with sudo");
        }
        if !dry && detach_if_inside_helper(args, server, token, install_id, old_user.as_ref(), log)?
        {
            return Ok(());
        }
        let mut previous = vec![farlink::config::load_json::<HostConfig>(
            farlink::config::LINUX_HOST_CONFIG.as_ref(),
        )];
        if let Some(u) = &old_user {
            log.push_str(&format!("Desktop user before: {}\n", u.name));
            previous.push(farlink::config::load_json(
                &u.home.join(".config/farlink/host.json"),
            ));
        }
        let here = LinuxHost {
            previous,
            old_user,
            gdm: std::path::Path::new(farlink::install::GDM_CONF).exists(),
        };
        farlink::install::host_linux_plan(server, token, Some(install_id), &here)
    };
    report(log);
    let done = farlink::install::execute_reported(&steps, dry, log, report);
    // The copy `detach_if_inside_helper` made is not needed any more.
    #[cfg(not(windows))]
    if args.has("detached")
        && let Ok(me) = std::env::current_exe()
        && me.starts_with("/run/farlink-install")
    {
        let _ = std::fs::remove_file(me);
    }
    done
}

/// Uid and home folder of `name` (also users from LDAP and the like).
#[cfg(not(windows))]
fn user_entry(name: &str) -> Option<(u32, std::path::PathBuf)> {
    let c = std::ffi::CString::new(name).ok()?;
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        return farlink::install::passwd_entry(name, &passwd);
    }
    let home = unsafe { std::ffi::CStr::from_ptr((*pw).pw_dir) }
        .to_string_lossy()
        .into_owned();
    Some((unsafe { (*pw).pw_uid }, home.into()))
}

/// Run from Farlink's own remote shell, the installer would be ended with
/// the helper it replaces (same systemd unit). It then goes on as its own
/// transient unit (`systemd-run`) from a copy of the program, and this copy
/// says so and returns `true`.
#[cfg(not(windows))]
fn detach_if_inside_helper(
    args: &Args,
    server: &str,
    token: &str,
    install_id: &str,
    old_user: Option<&farlink::install::OldLinuxUser>,
    log: &mut String,
) -> Result<bool> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    if args.has("detached") || !farlink::linux_service::inside_helper_unit(&cgroup) {
        return Ok(false);
    }
    let dir = std::path::Path::new("/run/farlink-install");
    std::fs::create_dir_all(dir)?;
    let exe = dir.join(format!("farlink-host-{install_id}"));
    std::fs::copy(std::env::current_exe()?, &exe).context("copying the installer")?;
    let unit = format!("farlink-install-{}", &install_id[..install_id.len().min(8)]);
    let mut cmd = std::process::Command::new("systemd-run");
    cmd.args(["--unit", &unit, "--collect", "--quiet", "--"])
        .arg(&exe)
        .args([
            "install",
            "--server",
            server,
            "--token",
            token,
            "--install-id",
            install_id,
            "--detached",
        ]);
    if let Some(u) = old_user {
        cmd.args(["--user", &u.name]);
    }
    let status = cmd.status().context("starting systemd-run")?;
    if !status.success() {
        anyhow::bail!("systemd-run failed ({status})");
    }
    let msg = format!(
        "Started from Farlink's own shell: the installation goes on in the background \
         (systemd unit {unit}), because it replaces the host this shell runs in.\n\
         This connection ends in a moment; the computer is back in Farlink about 10 seconds later.\n\
         The rest of the installation log appears in the web admin's Logs page."
    );
    println!("{msg}");
    log.push_str(&msg);
    log.push('\n');
    Ok(true)
}
