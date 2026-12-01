//! farlink-host — the helper on every remote computer. It can only be
//! controlled, never controls others, and only connects out to your server.
//!
//! ```text
//! farlink-host install --server https://remote.example.com --token TOKEN   # done by the install link
//! farlink-host run [--demo]                                                # normal operation
//! farlink-host service                                                     # Windows service entry
//! farlink-host uninstall
//! ```

// Console program on purpose: the installer shows its progress, and the
// service starts the helper with CREATE_NO_WINDOW so no window appears.

use anyhow::{Context, Result};
use farlink::config::{HostConfig, load_host_config, save_json};
use farlink::host::{FileLogger, HostOptions, run_agent};
use farlink::instance::HelperLock;
use farlink::util::Args;

const HELP: &str = "farlink-host — Farlink helper for remote computers

USAGE:
  farlink-host install --server URL --token TOKEN [--user NAME] [--install-id ID] [--dry-run]
  farlink-host run [--demo] [--server URL --token TOKEN]
  farlink-host uninstall [--dry-run]
  farlink-host version";

#[cfg(windows)]
const STOP_HINT: &str = "sc stop FarlinkHost";
#[cfg(not(windows))]
const STOP_HINT: &str = "systemctl --user stop farlink-host";

fn main() {
    let args = Args::parse(std::env::args().skip(1), &["server", "token", "user", "install-id"]);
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
                    "another Farlink helper is already running on this computer{pid}; this copy stops. \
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
            log::info!("Farlink helper {} starting", farlink::VERSION);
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
            let result = install_helper(args, &server, token, &install_id, dry, &mut log);
            if let Err(e) = &result
                && !log.contains("error: ")
            {
                log.push_str(&format!("error: {e:#}\n"));
            }
            if !dry {
                let outcome = if result.is_ok() { "ok" } else { "failed" };
                if let Err(e) =
                    farlink::install::send_install_log(&server, token, &install_id, outcome, &log)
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
                println!(
                    "Run: sudo systemctl --global disable farlink-host.service && sudo rm -rf /opt/farlink /etc/farlink {}",
                    farlink::install::LINUX_USER_UNIT
                );
            }
            Ok(0)
        }
        "service" => {
            #[cfg(windows)]
            {
                let (path, _) = load_host_config();
                let _ = FileLogger::install(&path.with_file_name("service.log"));
                farlink::host::service::run()?;
            }
            Ok(0)
        }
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
) -> Result<()> {
    #[cfg(windows)]
    let steps = {
        let _ = args;
        let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
        let pd = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        farlink::install::host_windows_plan(server, token, Some(install_id), pf.as_ref(), pd.as_ref())
    };
    #[cfg(not(windows))]
    let steps = {
        let user = args
            .get("user")
            .map(str::to_string)
            .or_else(|| std::env::var("SUDO_USER").ok())
            .context("--user is required (the desktop user)")?;
        log.push_str(&format!("Desktop user: {user}\n"));
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let uid = farlink::install::uid_of(&user, &passwd)
            .with_context(|| format!("user '{user}' not found"))?;
        farlink::install::host_linux_plan(server, token, Some(install_id), &user, uid)
    };
    farlink::install::execute_logged(&steps, dry, log)
}
