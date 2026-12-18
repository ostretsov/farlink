//! Installation plans. Each plan is a list of plain steps, built as data so it
//! can be tested here and printed with `--dry-run` before running.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const WIN_SERVICE: &str = "FarlinkHost";
pub const WIN_SERVICE_DISPLAY: &str = "Farlink Remote Host";
pub const FIREWALL_RULE: &str = "Farlink Remote Host";
pub const SERVER_PORT: u16 = 8470;
/// Longest any program of an install may run before it is stopped
/// (`systemctl stop` may legitimately wait 90 s for an old service).
pub const RUN_LIMIT: Duration = Duration::from_secs(180);
/// Firewall and Defender changes: usually under a second, but another
/// antivirus in front of them (seen with AVG) can make them hang for good.
/// The host only dials out, so it works without them: give up and go on.
pub const SECURITY_LIMIT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Mkdir(PathBuf),
    /// Copy the running program to this path.
    CopySelf(PathBuf),
    /// Copy a folder (e.g. published releases) if it exists.
    CopyDir {
        from: PathBuf,
        to: PathBuf,
    },
    WriteFile {
        path: PathBuf,
        contents: String,
        mode: Option<u32>,
    },
    /// Add `line` to the file unless it is already there.
    EnsureLine {
        path: PathBuf,
        line: String,
    },
    Run {
        program: String,
        args: Vec<String>,
        ignore_failure: bool,
        /// Killed when it takes longer (a hung program must never stop the
        /// install for good: e.g. `netsh` behind another antivirus' firewall).
        limit: Duration,
    },
    /// Set `key=value` in `[section]` of an INI-style file that exists
    /// (nothing happens when the file is not there).
    SetIni {
        path: PathBuf,
        section: String,
        key: String,
        value: String,
    },
    Note(String),
}

impl Step {
    fn run(program: &str, args: &[&str]) -> Step {
        Step::Run {
            program: program.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            ignore_failure: false,
            limit: RUN_LIMIT,
        }
    }
    fn try_run(program: &str, args: &[&str]) -> Step {
        Step::Run {
            program: program.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            ignore_failure: true,
            limit: RUN_LIMIT,
        }
    }
    /// The same step with a shorter time limit.
    fn within(mut self, secs: u64) -> Step {
        if let Step::Run { limit, .. } = &mut self {
            *limit = Duration::from_secs(secs);
        }
        self
    }

    pub fn describe(&self) -> String {
        match self {
            Step::Mkdir(p) => format!("create folder {}", p.display()),
            Step::CopySelf(p) => format!("copy program to {}", p.display()),
            Step::CopyDir { from, to } => format!("copy {} to {}", from.display(), to.display()),
            Step::WriteFile { path, .. } => format!("write {}", path.display()),
            Step::EnsureLine { path, line } => {
                format!("make sure {} contains `{line}`", path.display())
            }
            Step::Run {
                program,
                args,
                ignore_failure,
                ..
            } => {
                format!(
                    "run {program} {}{}",
                    args.join(" "),
                    if *ignore_failure { "  (may fail)" } else { "" }
                )
            }
            Step::SetIni {
                path,
                section,
                key,
                value,
            } => {
                format!("set {key}={value} in [{section}] of {}", path.display())
            }
            Step::Note(n) => format!("note: {n}"),
        }
    }
}

fn host_json(cfg: &crate::config::HostConfig) -> String {
    serde_json::to_string_pretty(cfg).unwrap()
}

// ------------------------------------------------------------------ Windows

/// Install the host on Windows 10/11 / Server 2016+ (run as Administrator).
///
/// The host runs as a SYSTEM service that starts the screen helper inside the
/// active console session, so the lock screen, sign-in screen and UAC prompts
/// can be seen and controlled.
///
/// `previous` = the settings already in `<ProgramData>\Farlink\host.json`:
/// an enrolled one for the same server keeps the computer's identity, so
/// running the install command again (a repair, a double click) doesn't
/// make it a second computer.
pub fn host_windows_plan(
    server: &str,
    token: &str,
    install_id: Option<&str>,
    program_files: &Path,
    program_data: &Path,
    previous: &[crate::config::HostConfig],
) -> Vec<Step> {
    let cfg = host_config(server, token, install_id, previous);
    let keeps = cfg.is_enrolled();
    let dir = program_files.join("Farlink");
    let exe = dir.join("farlink-host.exe");
    let exe_s = exe.display().to_string();
    let data = program_data.join("Farlink");
    let data_s = data.display().to_string();
    let bin_path = format!("\"{exe_s}\" service");
    vec![
        Step::try_run("sc.exe", &["stop", WIN_SERVICE]),
        // Windows Defender often flags new, unsigned remote-control programs;
        // allow our folders before the program is copied there (and so
        // self-updates are not removed). May fail with another antivirus.
        defender_exclusion("Add-MpPreference", &dir, &data),
        Step::Mkdir(dir.clone()),
        Step::CopySelf(exe.clone()),
        Step::Mkdir(data.clone()),
        Step::WriteFile {
            path: data.join("host.json"),
            contents: host_json(&cfg),
            mode: None,
        },
        // Only SYSTEM and Administrators may read the machine key.
        Step::try_run(
            "icacls.exe",
            &[
                &data_s,
                "/inheritance:r",
                "/grant:r",
                "*S-1-5-18:(OI)(CI)F",
                "/grant:r",
                "*S-1-5-32-544:(OI)(CI)F",
            ],
        ),
        // Allow a service to send Ctrl+Alt+Del (SendSAS).
        Step::run(
            "reg.exe",
            &[
                "add",
                r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
                "/v",
                "SoftwareSASGeneration",
                "/t",
                "REG_DWORD",
                "/d",
                "1",
                "/f",
            ],
        ),
        Step::try_run(
            "sc.exe",
            &[
                "create",
                WIN_SERVICE,
                "binPath=",
                &bin_path,
                "start=",
                "auto",
                "DisplayName=",
                WIN_SERVICE_DISPLAY,
            ],
        ),
        Step::run(
            "sc.exe",
            &[
                "config",
                WIN_SERVICE,
                "binPath=",
                &bin_path,
                "start=",
                "auto",
            ],
        ),
        Step::try_run(
            "sc.exe",
            &[
                "description",
                WIN_SERVICE,
                "Lets your Farlink server show and control this computer.",
            ],
        ),
        // Restart automatically (also used after background updates).
        Step::run(
            "sc.exe",
            &[
                "failure",
                WIN_SERVICE,
                "reset=",
                "86400",
                "actions=",
                "restart/3000/restart/3000/restart/3000",
            ],
        ),
        Step::try_run("sc.exe", &["failureflag", WIN_SERVICE, "1"]),
        Step::run("sc.exe", &["start", WIN_SERVICE]),
        // Firewall: allow the program in both directions (idempotent). Last,
        // and allowed to fail or time out: the host already runs and only
        // dials out; the rules just help the direct path.
        Step::try_run(
            "netsh.exe",
            &[
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                &format!("name={FIREWALL_RULE}"),
            ],
        )
        .within(SECURITY_LIMIT_SECS),
        Step::try_run(
            "netsh.exe",
            &[
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={FIREWALL_RULE}"),
                "dir=out",
                "action=allow",
                &format!("program={exe_s}"),
                "enable=yes",
                "profile=any",
            ],
        )
        .within(SECURITY_LIMIT_SECS),
        Step::try_run(
            "netsh.exe",
            &[
                "advfirewall",
                "firewall",
                "add",
                "rule",
                &format!("name={FIREWALL_RULE}"),
                "dir=in",
                "action=allow",
                &format!("program={exe_s}"),
                "enable=yes",
                "profile=any",
            ],
        )
        .within(SECURITY_LIMIT_SECS),
        Step::Note(if keeps {
            "Installed. This computer keeps its place in Farlink (same computer, same name).".into()
        } else {
            "Installed. This computer will appear in your Farlink list within a few seconds.".into()
        }),
    ]
}

/// `Add-MpPreference` / `Remove-MpPreference` for the program and data folders.
fn defender_exclusion(cmdlet: &str, dir: &Path, data: &Path) -> Step {
    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', "''"));
    let cmd = format!("{cmdlet} -ExclusionPath {},{}", q(dir), q(data));
    Step::try_run(
        "powershell.exe",
        &["-NoProfile", "-NonInteractive", "-Command", &cmd],
    )
    .within(SECURITY_LIMIT_SECS)
}

pub fn host_windows_uninstall_plan(program_files: &Path, program_data: &Path) -> Vec<Step> {
    let mut steps = vec![Step::try_run("sc.exe", &["stop", WIN_SERVICE])];
    steps.extend(host_windows_self_uninstall_plan(
        program_files,
        program_data,
    ));
    steps.push(Step::Note(format!(
        "Remove the folders {} and {} to finish.",
        program_files.join("Farlink").display(),
        program_data.join("Farlink").display()
    )));
    steps
}

/// What the service itself runs when an administrator uninstalls it from
/// Farlink (`crate::uninstall`): no `sc stop` (it is the service; marked for
/// deletion, Windows removes it once it stops); the folders are removed
/// after it exited.
pub fn host_windows_self_uninstall_plan(program_files: &Path, program_data: &Path) -> Vec<Step> {
    vec![
        Step::try_run("sc.exe", &["delete", WIN_SERVICE]),
        Step::try_run(
            "netsh.exe",
            &[
                "advfirewall",
                "firewall",
                "delete",
                "rule",
                &format!("name={FIREWALL_RULE}"),
            ],
        ),
        defender_exclusion(
            "Remove-MpPreference",
            &program_files.join("Farlink"),
            &program_data.join("Farlink"),
        ),
    ]
}

// ------------------------------------------------------------------ Linux host

pub const LINUX_HOST_DIR: &str = "/opt/farlink";
/// Where the helper's user service was installed before the system service
/// (removed when a computer is moved over).
pub const LINUX_USER_UNIT: &str = "/etc/systemd/user/farlink-host.service";
/// The helper's system service (root): `linux_service`.
pub const LINUX_SYSTEM_UNIT: &str = "/etc/systemd/system/farlink-host.service";
/// GDM's settings: `WaylandEnable=false` makes its sign-in screen X11.
pub const GDM_CONF: &str = "/etc/gdm3/custom.conf";

pub fn linux_system_unit() -> String {
    format!(
        "[Unit]\nDescription=Farlink remote desktop host\n\
         After=network-online.target systemd-logind.service display-manager.service\nWants=network-online.target\n\n\
         [Service]\nEnvironment=FARLINK_HOST_CONFIG={}\nExecStart={LINUX_HOST_DIR}/farlink-host service\n\
         Restart=always\nRestartSec=2\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        crate::config::LINUX_HOST_CONFIG
    )
}

/// The desktop user of a helper installed before the system service.
#[derive(Debug, Clone, PartialEq)]
pub struct OldLinuxUser {
    pub name: String,
    pub uid: u32,
    pub home: PathBuf,
}

/// What the Linux installer needs to know about this computer.
#[derive(Debug, Clone, Default)]
pub struct LinuxHost {
    /// Settings found on this computer (an earlier install: system service,
    /// user service, its seed): an enrolled one for the same server keeps
    /// the computer's identity, so it doesn't come back as a new computer.
    pub previous: Vec<crate::config::HostConfig>,
    /// The user whose desktop ran the helper before (to stop and remove it).
    pub old_user: Option<OldLinuxUser>,
    /// GDM is installed: its sign-in screen is switched to X11.
    pub gdm: bool,
}

/// The settings to write (Windows and Linux): a fresh enrolment, or the
/// identity this computer already has with `server`.
pub fn host_config(
    server: &str,
    token: &str,
    install_id: Option<&str>,
    previous: &[crate::config::HostConfig],
) -> crate::config::HostConfig {
    let server = server.trim_end_matches('/');
    let mut cfg = crate::config::HostConfig {
        server_url: server.to_string(),
        enroll_token: Some(token.to_string()),
        machine_id: None,
        secret: None,
        install_id: install_id.map(str::to_string),
    };
    if let Some(old) = previous
        .iter()
        .find(|p| p.is_enrolled() && p.server_url.trim_end_matches('/') == server)
    {
        cfg.machine_id = old.machine_id.clone();
        cfg.secret = old.secret.clone();
    }
    cfg
}

/// Install the host on Linux (X11), run as root. The helper runs as a
/// system service that follows the active graphical session, sign-in screen
/// included (`linux_service`); a helper installed before as the desktop
/// user's service is stopped and removed, keeping the computer's identity.
pub fn host_linux_plan(
    server: &str,
    token: &str,
    install_id: Option<&str>,
    here: &LinuxHost,
) -> Vec<Step> {
    let exe = PathBuf::from(LINUX_HOST_DIR).join("farlink-host");
    let cfg = host_config(server, token, install_id, &here.previous);
    let keeps = cfg.is_enrolled();
    let mut steps = vec![
        Step::Mkdir(LINUX_HOST_DIR.into()),
        Step::CopySelf(exe),
        // Root's only: the root service runs what is in it.
        Step::run("chown", &["-R", "root:root", LINUX_HOST_DIR]),
        Step::run("chmod", &["755", LINUX_HOST_DIR]),
        Step::Mkdir(LINUX_HOST_DATA.into()),
        Step::run("chmod", &["700", LINUX_HOST_DATA]),
        Step::WriteFile {
            path: crate::config::LINUX_HOST_CONFIG.into(),
            contents: host_json(&cfg),
            mode: Some(0o600),
        },
        // The old seed was readable by everyone.
        Step::try_run("rm", &["-rf", "/etc/farlink"]),
    ];
    // The helper as the desktop user's service (before the system service).
    steps.push(Step::try_run(
        "systemctl",
        &["--global", "disable", "farlink-host.service"],
    ));
    if let Some(u) = &here.old_user {
        let runtime = format!("XDG_RUNTIME_DIR=/run/user/{}", u.uid);
        let bus = format!("DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/{}/bus", u.uid);
        let user_ctl = |what: &[&str]| {
            let mut a = vec![
                "-u",
                &u.name,
                "--",
                "env",
                &runtime,
                &bus,
                "systemctl",
                "--user",
            ];
            a.extend_from_slice(what);
            Step::try_run("runuser", &a)
        };
        steps.push(user_ctl(&["stop", "farlink-host.service"]));
        steps.push(Step::try_run(
            "pkill",
            &["-u", &u.name, "-x", "farlink-host"],
        ));
        steps.push(Step::try_run("rm", &["-f", LINUX_USER_UNIT]));
        steps.push(user_ctl(&["daemon-reload"]));
        let old_cfg = format!("{}/.config/farlink/host.json", u.home.display());
        steps.push(Step::try_run("rm", &["-f", &old_cfg]));
    } else {
        steps.push(Step::try_run("rm", &["-f", LINUX_USER_UNIT]));
    }
    if here.gdm {
        steps.push(Step::SetIni {
            path: GDM_CONF.into(),
            section: "daemon".into(),
            key: "WaylandEnable".into(),
            value: "false".into(),
        });
    }
    steps.extend([
        Step::WriteFile { path: LINUX_SYSTEM_UNIT.into(), contents: linux_system_unit(), mode: Some(0o644) },
        Step::run("systemctl", &["daemon-reload"]),
        Step::run("systemctl", &["enable", "farlink-host.service"]),
        Step::run("systemctl", &["restart", "farlink-host.service"]),
        Step::Note(if keeps {
            "Installed. This computer keeps its place in Farlink (same computer, same name).".into()
        } else {
            "Installed. The computer appears in Farlink in a few seconds.".into()
        }),
        Step::Note(
            "The host now runs all the time as a system service: the sign-in screen, the lock screen \
             and whoever is signed in to the X11 desktop can be seen and used."
                .into(),
        ),
    ]);
    if here.gdm {
        steps.push(Step::Note(
            "The sign-in screen switches to X11 (WaylandEnable=false) after the next restart of this computer."
                .into(),
        ));
    }
    steps
}

/// Remove the Linux helper (system service, and the user service of older installs).
pub fn host_linux_uninstall_plan() -> Vec<Step> {
    vec![
        Step::try_run("systemctl", &["disable", "--now", "farlink-host.service"]),
        Step::try_run("rm", &["-f", LINUX_SYSTEM_UNIT]),
        Step::try_run("systemctl", &["daemon-reload"]),
        Step::try_run(
            "systemctl",
            &["--global", "disable", "farlink-host.service"],
        ),
        Step::try_run("rm", &["-f", LINUX_USER_UNIT]),
        Step::try_run("pkill", &["-x", "farlink-host"]),
        Step::try_run(
            "rm",
            &["-rf", LINUX_HOST_DIR, LINUX_HOST_DATA, "/etc/farlink"],
        ),
        Step::Note(format!(
            "Removed. {GDM_CONF} keeps WaylandEnable=false if the installer set it (remove that line for Wayland)."
        )),
    ]
}

/// Settings folder of the Linux helper (root only).
pub const LINUX_HOST_DATA: &str = "/var/lib/farlink";

/// The `/etc/passwd` line of `user`: uid and home folder.
pub fn passwd_entry(user: &str, passwd: &str) -> Option<(u32, PathBuf)> {
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        (f.len() >= 6 && f[0] == user).then(|| Some((f[2].parse().ok()?, PathBuf::from(f[5]))))?
    })
}

// ------------------------------------------------------------------ server

pub fn server_unit(bin: &Path) -> String {
    format!(
        "[Unit]\nDescription=Farlink relay and web admin\nAfter=network-online.target\nWants=network-online.target\n\n\
         [Service]\nUser=farlink\nExecStart={} serve --config {}\nRestart=always\nRestartSec=2\n\
         AmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE\n\
         NoNewPrivileges=true\nProtectSystem=strict\nReadWritePaths=/var/lib/farlink-server /opt/farlink-server\n\n\
         [Install]\nWantedBy=multi-user.target\n",
        bin.display(),
        crate::config::SERVER_CONFIG_PATH
    )
}

/// Older installs put Caddy in front of the server; it holds ports 80/443.
const OLD_CADDY_SITE: &str = "/etc/caddy/farlink.caddy";

/// Check a domain name typed at install time.
pub fn valid_domain(d: &str) -> bool {
    let d = d.trim();
    !d.is_empty()
        && d.len() <= 253
        && d.contains('.')
        && d.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Install relay + web admin on a public Ubuntu/Debian server for `domain`.
/// The server answers HTTPS on `port` itself. On 443 it fetches and renews a
/// Let's Encrypt certificate on its own; on any other port Let's Encrypt can't
/// check the domain, so `cert` (full chain + key PEM files) is required.
/// Linux slows a connection down to its starting speed after every short
/// pause (`tcp_slow_start_after_idle`, on by default). A remote desktop is
/// mostly pauses: the big picture after a click then needs several round
/// trips instead of one (measured: +540 ms for 300 KB at 180 ms away). The
/// relay's installer switches that off; [`tcp_stays_warm`] checks it.
pub const TCP_WARM_SYSCTL: &str = "/etc/sysctl.d/60-farlink.conf";
pub const TCP_WARM_CONTENTS: &str =
    "# Farlink relay: keep connections at speed after a pause (pictures after a click arrive in one go).
net.ipv4.tcp_slow_start_after_idle = 0
";
/// The command that fixes an already installed relay (run as root).
pub const TCP_WARM_FIX: &str = "echo 'net.ipv4.tcp_slow_start_after_idle = 0' | sudo tee /etc/sysctl.d/60-farlink.conf && sudo sysctl -p /etc/sysctl.d/60-farlink.conf";

/// Does this Linux keep connections at speed after a pause? `None`: not
/// Linux, or it can't be read.
pub fn tcp_stays_warm() -> Option<bool> {
    let v = std::fs::read_to_string("/proc/sys/net/ipv4/tcp_slow_start_after_idle").ok()?;
    Some(v.trim() == "0")
}

/// `github` (`owner/repo`): the server then installs that repository's
/// releases on its own (itself + the programs for computers).
pub fn server_linux_plan(
    domain: &str,
    port: u16,
    cert: Option<(PathBuf, PathBuf)>,
    github: Option<&str>,
    releases_src: Option<&Path>,
) -> Result<Vec<Step>> {
    if !valid_domain(domain) {
        bail!("'{domain}' is not a valid domain name (example: remote.example.com)");
    }
    if let Some(repo) = github
        && !crate::server_update::valid_repo(repo)
    {
        bail!("'{repo}' is not a GitHub repository like owner/farlink");
    }
    let tls = match cert {
        Some((cert, key)) => crate::config::Tls::Files { cert, key },
        None if port == 443 => crate::config::Tls::Auto {
            domain: domain.to_string(),
            email: String::new(),
            staging: false,
        },
        None => bail!(
            "automatic certificates only work on port 443 (Let's Encrypt checks the domain there).\n\
             For port {port} give your own certificate: --tls-cert fullchain.pem --tls-key privkey.pem"
        ),
    };
    let public_url = if port == 443 {
        format!("https://{domain}")
    } else {
        format!("https://{domain}:{port}")
    };
    let mut notes = vec![];
    if let crate::config::Tls::Files { cert, key } = &tls {
        notes.push(Step::Note(format!(
            "The service runs as user 'farlink': it must be able to read {} and {}. Restart it after renewing them: systemctl restart farlink-server",
            cert.display(),
            key.display()
        )));
    }
    let bin = PathBuf::from("/opt/farlink-server/farlink-server");
    let data = PathBuf::from("/var/lib/farlink-server");
    let cfg = crate::config::ServerConfig {
        public_url: public_url.clone(),
        bind: format!("0.0.0.0:{port}"),
        data_dir: data.clone(),
        releases_dir: data.join("releases"),
        tls,
        update_from_github: github.map(str::to_string),
        stun_port: crate::stun::DEFAULT_PORT,
        extra_stun_servers: crate::config::default_extra_stun(),
        agent_ping: None,
        audit: Default::default(),
        person_idle_secs: 3600,
        update_quiet_secs: 900,
    };
    let mut steps = vec![
        Step::Mkdir("/opt/farlink-server".into()),
        Step::CopySelf(bin.clone()),
        Step::Mkdir(data.join("releases")),
        Step::Mkdir("/etc/farlink-server".into()),
        Step::WriteFile {
            path: crate::config::SERVER_CONFIG_PATH.into(),
            contents: serde_json::to_string_pretty(&cfg)?,
            mode: Some(0o644),
        },
    ];
    if let Some(src) = releases_src {
        steps.push(Step::CopyDir {
            from: src.to_path_buf(),
            to: data.join("releases"),
        });
    }
    steps.extend([
        Step::try_run(
            "useradd",
            &[
                "--system",
                "--home",
                "/var/lib/farlink-server",
                "--shell",
                "/usr/sbin/nologin",
                "farlink",
            ],
        ),
        Step::run(
            "chown",
            &["-R", "farlink:farlink", "/var/lib/farlink-server"],
        ),
        // The service replaces its own program when it updates itself.
        Step::run("chown", &["-R", "farlink:farlink", "/opt/farlink-server"]),
        Step::WriteFile {
            path: "/etc/systemd/system/farlink-server.service".into(),
            contents: server_unit(&bin),
            mode: Some(0o644),
        },
        // Keep connections fast after a pause (see `TCP_WARM_SYSCTL`).
        Step::WriteFile {
            path: TCP_WARM_SYSCTL.into(),
            contents: TCP_WARM_CONTENTS.into(),
            mode: Some(0o644),
        },
        Step::try_run("sysctl", &["-p", TCP_WARM_SYSCTL]),
    ]);
    if Path::new(OLD_CADDY_SITE).exists() {
        // Upgrading from the Caddy setup: its Farlink site points at the old
        // local port, which is gone now.
        steps.extend([
            Step::try_run("sed", &["-i", "\\#import /etc/caddy/farlink.caddy#d", "/etc/caddy/Caddyfile"]),
            Step::try_run("rm", &["-f", OLD_CADDY_SITE]),
            Step::try_run("systemctl", &["reload", "caddy"]),
            Step::Note("Removed the Farlink site from Caddy. If Caddy serves nothing else, stop it: systemctl disable --now caddy".into()),
        ]);
    }
    steps.extend([
        Step::run("systemctl", &["daemon-reload"]),
        Step::run("systemctl", &["enable", "--now", "farlink-server.service"]),
        Step::run("systemctl", &["restart", "farlink-server.service"]),
        Step::try_run("ufw", &["allow", &format!("{port}/tcp")]),
        // Direct connections: viewers and helpers ask here for their public address.
        Step::try_run(
            "ufw",
            &["allow", &format!("{}/udp", crate::stun::DEFAULT_PORT)],
        ),
    ]);
    steps.extend(notes);
    if let Some(repo) = github {
        steps.push(Step::Note(format!(
            "Updates: the server checks https://github.com/{repo}/releases every hour and updates itself and the computers."
        )));
    }
    steps.push(Step::Note(format!(
        "Point the DNS record of {domain} to this server, then open {public_url} (problems: journalctl -u farlink-server)"
    )));
    Ok(steps)
}

// ------------------------------------------------------------------ running

/// Run every step. With `dry_run` only print them.
pub fn execute(steps: &[Step], dry_run: bool) -> Result<()> {
    run_steps(steps, dry_run, None, &mut |_| {})
}

/// Like [`execute`], and everything shown also goes into `log` (the
/// installation log the relay keeps, see `install_log`): each step, the
/// output of the programs run (captured, then shown) and the error.
pub fn execute_logged(steps: &[Step], dry_run: bool, log: &mut String) -> Result<()> {
    execute_reported(steps, dry_run, log, &mut |_| {})
}

/// Like [`execute_logged`], calling `report` with the whole log so far after
/// every line, so it can go out while the install runs ([`LiveLog`]).
pub fn execute_reported(
    steps: &[Step],
    dry_run: bool,
    log: &mut String,
    report: &mut dyn FnMut(&str),
) -> Result<()> {
    let result = run_steps(steps, dry_run, Some(log), report);
    if let Err(e) = &result {
        log.push_str(&format!("error: {e:#}\n"));
    }
    result
}

/// What [`run_limited`] saw: `status` is `None` when the program was still
/// running at the time limit (then it was killed).
struct Ran {
    status: Option<std::process::ExitStatus>,
    output: String,
}

/// Run `cmd`, killing it after `limit`. With `capture` its output is
/// collected (stdout, then stderr) instead of shown as it comes.
fn run_limited(mut cmd: std::process::Command, capture: bool, limit: Duration) -> Result<Ran> {
    use std::io::Read;
    use std::process::Stdio;
    cmd.stdin(Stdio::null());
    if capture {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }
    let mut child = cmd.spawn()?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let out = read(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err = read(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = std::time::Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // A killed program's own children may still hold its pipes open: wait
    // a moment for what it printed, never for them.
    let grace = std::time::Instant::now() + Duration::from_secs(1);
    let mut output = String::new();
    for reader in [out, err] {
        while status.is_none() && !reader.is_finished() && std::time::Instant::now() < grace {
            std::thread::sleep(Duration::from_millis(10));
        }
        if status.is_some() || reader.is_finished() {
            output.push_str(&String::from_utf8_lossy(&reader.join().unwrap_or_default()));
            output.push('\n');
        }
    }
    Ok(Ran { status, output })
}

fn run_steps(
    steps: &[Step],
    dry_run: bool,
    mut log: Option<&mut String>,
    report: &mut dyn FnMut(&str),
) -> Result<()> {
    let capture = log.is_some();
    let mut say = |line: &str| {
        println!("{line}");
        if let Some(log) = log.as_deref_mut() {
            log.push_str(line);
            log.push('\n');
            report(log);
        }
    };
    for (i, step) in steps.iter().enumerate() {
        say(&format!("[{}/{}] {}", i + 1, steps.len(), step.describe()));
        if dry_run {
            continue;
        }
        let started = std::time::Instant::now();
        let result = run_step(step, capture, &mut say);
        let took = format!("{:.1} s", started.elapsed().as_secs_f64());
        match &result {
            Ok(()) if matches!(step, Step::Note(_)) => {}
            Ok(()) => say(&format!("    done in {took}")),
            Err(e) => say(&format!("    FAILED after {took}: {e:#}")),
        }
        result?;
    }
    Ok(())
}

/// Carry out one step; what it prints goes through `say`.
fn run_step(step: &Step, capture: bool, say: &mut dyn FnMut(&str)) -> Result<()> {
    match step {
        Step::Mkdir(p) => {
            std::fs::create_dir_all(p).with_context(|| format!("creating {}", p.display()))?
        }
        Step::CopySelf(to) => {
            let me = std::env::current_exe()?;
            if me != *to {
                // A running copy cannot be overwritten on Windows: move it aside.
                if to.exists() {
                    let _ = crate::update::replace_exe(to, &std::fs::read(&me)?);
                } else {
                    std::fs::copy(&me, to)
                        .with_context(|| format!("copying to {}", to.display()))?;
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o755))?;
            }
        }
        Step::CopyDir { from, to } => {
            if from.is_dir() {
                copy_dir(from, to)?;
            }
        }
        Step::WriteFile {
            path,
            contents,
            mode,
        } => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, contents)
                .with_context(|| format!("writing {}", path.display()))?;
            #[cfg(unix)]
            if let Some(mode) = mode {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
        }
        Step::EnsureLine { path, line } => {
            let current = std::fs::read_to_string(path).unwrap_or_default();
            if let Some(updated) = with_line(&current, line) {
                std::fs::write(path, updated)?;
            }
        }
        Step::Run {
            program,
            args,
            ignore_failure,
            limit,
        } => {
            // Logged: the output is captured so it is in the log too.
            let mut cmd = std::process::Command::new(program);
            cmd.args(args);
            let outcome = run_limited(cmd, capture, *limit);
            if let Ok(Ran { output, .. }) = &outcome {
                for line in output.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
                    say(&format!("    {line}"));
                }
            }
            let secs = limit.as_secs();
            match outcome {
                Ok(Ran {
                    status: Some(s), ..
                }) if s.success() => {}
                Ok(Ran {
                    status: Some(s), ..
                }) if *ignore_failure => say(&format!("    (failed: {s}, not needed)")),
                Ok(Ran { status: None, .. }) if *ignore_failure => say(&format!(
                    "    (still running after {secs} s: stopped, not needed)"
                )),
                Err(e) if *ignore_failure => {
                    say(&format!("    (could not start: {e}, not needed)"))
                }
                Ok(Ran {
                    status: Some(s), ..
                }) => {
                    bail!("`{}` failed ({s})", step.describe())
                }
                Ok(Ran { status: None, .. }) => {
                    bail!("`{}` was still running after {secs} s", step.describe())
                }
                Err(e) => bail!("`{}` could not start: {e}", step.describe()),
            }
        }
        Step::SetIni {
            path,
            section,
            key,
            value,
        } => {
            if let Ok(current) = std::fs::read_to_string(path) {
                if let Some(updated) = with_ini_value(&current, section, key, value) {
                    std::fs::write(path, updated)
                        .with_context(|| format!("writing {}", path.display()))?;
                }
            } else {
                say(&format!(
                    "    ({} is not there, not needed)",
                    path.display()
                ));
            }
        }
        Step::Note(n) => say(&format!("    {n}")),
    }
    Ok(())
}

// ------------------------------------------------------------------ install log

/// Where an installer sends its part of the installation log
/// (`server::install_log_upload`).
pub fn install_log_url(
    server: &str,
    token: &str,
    install_id: &str,
    source: &str,
    outcome: &str,
) -> String {
    use crate::util::url_encode as e;
    format!(
        "{}/install/{}/log?id={}&source={}&outcome={}&host={}&os={}",
        server.trim_end_matches('/'),
        e(token),
        e(install_id),
        e(source),
        e(outcome),
        e(&crate::util::hostname()),
        e(&crate::util::os_label()),
    )
}

/// Send `text` (what `farlink-host install` showed) to the relay. Failing
/// to send never fails the install.
pub fn send_install_log(
    server: &str,
    token: &str,
    install_id: &str,
    outcome: &str,
    text: &str,
) -> Result<()> {
    let agent = crate::dns::agent(
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(15)))
            .build(),
    );
    agent
        .post(&install_log_url(server, token, install_id, "host", outcome))
        .header("Content-Type", "text/plain; charset=utf-8")
        .send(text.as_bytes())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// Sends the installation log to the relay **while** the install runs, so a
/// step that hangs, or a computer that restarts in the middle, still leaves
/// the steps so far (each started, then done / failed with its time) in the
/// relay's log. Sending happens on its own thread: a slow or unreachable
/// relay never holds up the install. Lines that could not be sent are tried
/// again with the next ones.
pub struct LiveLog {
    tx: Option<std::sync::mpsc::Sender<String>>,
    /// Bytes of the log handed to the thread so far.
    handed: usize,
    /// The thread's last word: was everything delivered?
    done: std::sync::mpsc::Receiver<bool>,
    started: std::time::Instant,
}

impl LiveLog {
    /// `send` delivers one piece of text (called on the sending thread).
    pub fn new(mut send: impl FnMut(&str) -> Result<()> + Send + 'static) -> LiveLog {
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let (done_tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut pending = String::new();
            while let Ok(text) = rx.recv() {
                pending.push_str(&text);
                while let Ok(more) = rx.try_recv() {
                    pending.push_str(&more);
                }
                if send(&pending).is_ok() {
                    pending.clear();
                }
            }
            if !pending.is_empty() && send(&pending).is_ok() {
                pending.clear();
            }
            let _ = done_tx.send(pending.is_empty());
        });
        LiveLog {
            tx: Some(tx),
            handed: 0,
            done,
            started: std::time::Instant::now(),
        }
    }

    /// Live parts of `farlink-host install` (`outcome=progress`).
    pub fn to_relay(server: &str, token: &str, install_id: &str) -> LiveLog {
        let url = install_log_url(server, token, install_id, "host", "progress");
        let agent = crate::dns::agent(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(10)))
                .build(),
        );
        LiveLog::new(move |text| {
            agent
                .post(&url)
                .header("Content-Type", "text/plain; charset=utf-8")
                .send(text.as_bytes())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(())
        })
    }

    /// `log` is the whole log so far; what is new in it goes out.
    pub fn update(&mut self, log: &str) {
        if log.len() < self.handed || !log.is_char_boundary(self.handed) {
            self.handed = 0;
        }
        if log.len() > self.handed
            && let Some(tx) = &self.tx
        {
            let _ = tx.send(log[self.handed..].to_string());
            self.handed = log.len();
        }
    }

    /// Hand over the rest of `log` and wait up to `wait` for it to go out.
    /// True when the relay has every line.
    pub fn finish(mut self, log: &str, wait: Duration) -> bool {
        self.update(log);
        self.tx = None;
        self.done.recv_timeout(wait).unwrap_or(false)
    }

    /// Time since the install started.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// The last part `farlink-host install` sends (with the final outcome):
/// when every line already went out live, only the result; otherwise the
/// whole log, so nothing is missing.
pub fn final_install_part(log: &str, all_sent: bool, ok: bool, took: Duration) -> String {
    let result = format!(
        "Host installer {} after {:.1} s.\n",
        if ok { "finished" } else { "FAILED" },
        took.as_secs_f64()
    );
    if all_sent {
        result
    } else {
        format!(
            "{log}(Not every line reached the server while installing: this is the whole log.)\n{result}"
        )
    }
}

/// The first lines of the helper's installation log: what it was asked to
/// do and where. The install token never appears (the relay blanks it too).
pub fn install_log_header(args: &[String], dry_run: bool) -> String {
    let mut shown = Vec::new();
    let mut hide_next = false;
    for a in args {
        if hide_next {
            shown.push(crate::install_log::TOKEN_MARK.to_string());
            hide_next = false;
        } else if a == "--token" {
            shown.push(a.clone());
            hide_next = true;
        } else if a.starts_with("--token=") {
            shown.push(format!("--token={}", crate::install_log::TOKEN_MARK));
        } else {
            shown.push(a.clone());
        }
    }
    let run_by = std::env::var("SUDO_USER")
        .or_else(|_| std::env::var("USERNAME"))
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_default();
    let mut s = format!(
        "Farlink host {} installer\nComputer: {}\nSystem:   {}\nTarget:   {}\nRun by:   {}\nCommand:  farlink-host {}\n",
        crate::VERSION,
        crate::util::hostname(),
        crate::util::os_label(),
        crate::util::current_target(),
        if run_by.is_empty() { "-" } else { &run_by },
        shown.join(" "),
    );
    if dry_run {
        s.push_str("Dry run: nothing is changed.\n");
    }
    s
}

/// The INI text with `key=value` in `[section]` (a commented-out or other
/// value of `key` there replaced, the section added when missing), or
/// `None` when it is already so.
pub fn with_ini_value(current: &str, section: &str, key: &str, value: &str) -> Option<String> {
    let wanted = format!("{key}={value}");
    let header = format!("[{section}]");
    let lines: Vec<&str> = current.lines().collect();
    let key_of = |l: &str| -> Option<String> {
        let t = l.trim().trim_start_matches(['#', ';']).trim();
        Some(t.split_once('=')?.0.trim().to_string())
    };
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut found_section = false;
    let mut done = false;
    for l in &lines {
        let t = l.trim();
        if t.starts_with('[') {
            if in_section && !done {
                out.push(wanted.clone());
                done = true;
            }
            in_section = t == header;
            found_section |= in_section;
            out.push(l.to_string());
            continue;
        }
        if in_section && done && key_of(l).as_deref() == Some(key) && !t.starts_with(['#', ';']) {
            continue; // a later value would win over ours
        }
        if in_section && !done && key_of(l).as_deref() == Some(key) {
            let active = !t.starts_with(['#', ';']);
            if active && t.replace(' ', "") == wanted {
                return None;
            }
            out.push(wanted.clone());
            done = true;
            continue;
        }
        out.push(l.to_string());
    }
    if !done {
        if found_section {
            out.push(wanted);
        } else {
            if out.last().is_some_and(|l| !l.trim().is_empty()) {
                out.push(String::new());
            }
            out.push(header);
            out.push(wanted);
        }
    }
    let mut text = out.join("\n");
    text.push('\n');
    Some(text)
}

/// The text with `line` added, or `None` if it's already present.
pub fn with_line(current: &str, line: &str) -> Option<String> {
    if current.lines().any(|l| l.trim() == line.trim()) {
        return None;
    }
    let mut s = current.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str(line);
    s.push('\n');
    Some(s)
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

/// Look up a user's numeric id in /etc/passwd (Linux installer).
pub fn uid_of(user: &str, passwd: &str) -> Option<u32> {
    passwd.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == user).then(|| f.nth(1)?.parse().ok())?
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Run { program, args, .. } => Some(format!("{program} {}", args.join(" "))),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn windows_plan_opens_firewall_and_installs_service() {
        let steps = host_windows_plan(
            "https://rd.example.com/",
            "tok123",
            None,
            Path::new(r"C:\Program Files"),
            Path::new(r"C:\ProgramData"),
            &[],
        );
        let cmds = runs(&steps);
        let fw: Vec<_> = cmds
            .iter()
            .filter(|c| c.contains("advfirewall firewall add rule"))
            .collect();
        assert_eq!(fw.len(), 2, "inbound and outbound rules");
        assert!(
            fw.iter().any(|c| c.contains("dir=in")) && fw.iter().any(|c| c.contains("dir=out"))
        );
        assert!(fw.iter().all(|c| c.contains("farlink-host.exe")));
        // Old rule removed first so re-installing doesn't duplicate rules.
        let del = cmds.iter().position(|c| c.contains("delete rule")).unwrap();
        let add = cmds.iter().position(|c| c.contains("add rule")).unwrap();
        assert!(del < add);
        assert!(
            cmds.iter()
                .any(|c| c.starts_with("sc.exe create FarlinkHost") && c.contains("service"))
        );
        assert!(
            cmds.iter()
                .any(|c| c.contains("failure FarlinkHost") && c.contains("restart/3000"))
        );
        assert!(cmds.iter().any(|c| c.contains("SoftwareSASGeneration")));
        let mp = cmds.iter().position(|c| {
            c.starts_with("powershell.exe")
                && c.contains("Add-MpPreference -ExclusionPath 'C:\\Program Files")
                && c.contains("ProgramData")
        });
        let copy = steps
            .iter()
            .position(|s| matches!(s, Step::CopySelf(_)))
            .unwrap();
        assert!(
            mp.is_some(),
            "Defender exclusion for the install folders: {cmds:?}"
        );
        assert!(
            steps
                .iter()
                .position(|s| s.describe().contains("Add-MpPreference"))
                .unwrap()
                < copy,
            "before copying"
        );
        // The service starts before the firewall rules (they may time out).
        let start = cmds
            .iter()
            .position(|c| c == "sc.exe start FarlinkHost")
            .unwrap();
        assert!(cmds[start + 1..].iter().all(|c| c.starts_with("netsh.exe")));
        let cfg = steps
            .iter()
            .find_map(|s| match s {
                Step::WriteFile { path, contents, .. } if path.ends_with("host.json") => {
                    Some(contents.clone())
                }
                _ => None,
            })
            .unwrap();
        let parsed: crate::config::HostConfig = serde_json::from_str(&cfg).unwrap();
        assert_eq!(parsed.server_url, "https://rd.example.com");
        assert_eq!(parsed.enroll_token.as_deref(), Some("tok123"));
    }

    #[test]
    fn windows_uninstall_removes_service_and_rule() {
        let cmds = runs(&host_windows_uninstall_plan(
            Path::new("C:/PF"),
            Path::new("C:/PD"),
        ));
        assert!(cmds.iter().any(|c| c == "sc.exe delete FarlinkHost"));
        assert!(cmds.iter().any(|c| c.contains("Remove-MpPreference")));
        assert!(cmds.iter().any(|c| c.contains("delete rule")));
        assert_eq!(cmds[0], "sc.exe stop FarlinkHost");
    }

    #[test]
    fn the_service_removing_itself_does_not_stop_itself() {
        let cmds = runs(&host_windows_self_uninstall_plan(
            Path::new("C:/PF"),
            Path::new("C:/PD"),
        ));
        assert_eq!(cmds[0], "sc.exe delete FarlinkHost");
        assert!(!cmds.iter().any(|c| c.contains(" stop ")), "{cmds:?}");
        assert!(cmds.iter().any(|c| c.contains("delete rule")));
        assert!(cmds.iter().any(|c| c.contains("Remove-MpPreference")));
    }

    fn old_user() -> OldLinuxUser {
        OldLinuxUser {
            name: "ana".into(),
            uid: 1000,
            home: "/home/ana".into(),
        }
    }

    fn written_host_config(steps: &[Step]) -> crate::config::HostConfig {
        let json = steps
            .iter()
            .find_map(|s| match s {
                Step::WriteFile { path, contents, .. } if path.ends_with("host.json") => {
                    Some(contents.clone())
                }
                _ => None,
            })
            .unwrap();
        serde_json::from_str(&json).unwrap()
    }

    #[test]
    fn linux_plan_installs_a_root_system_service() {
        let here = LinuxHost {
            gdm: true,
            ..Default::default()
        };
        let steps = host_linux_plan("https://rd.example.com", "tok", Some("inst-1234"), &here);
        let cmds = runs(&steps);
        assert!(
            cmds.contains(&"chown -R root:root /opt/farlink".to_string()),
            "nobody else may change the program"
        );
        assert!(cmds.contains(&"systemctl enable farlink-host.service".to_string()));
        assert!(cmds.contains(&"systemctl restart farlink-host.service".to_string()));
        assert!(steps.iter().any(
            |s| matches!(s, Step::WriteFile { path, mode: Some(0o600), .. }
            if path == Path::new("/var/lib/farlink/host.json"))
        ));
        assert!(
            steps
                .iter()
                .any(|s| matches!(s, Step::SetIni { path, key, value, .. }
            if path == Path::new(GDM_CONF) && key == "WaylandEnable" && value == "false"))
        );
        let unit = linux_system_unit();
        assert!(unit.contains("ExecStart=/opt/farlink/farlink-host service"));
        assert!(unit.contains("Environment=FARLINK_HOST_CONFIG=/var/lib/farlink/host.json"));
        assert!(unit.contains("Restart=always"));
        assert!(
            unit.contains("WantedBy=multi-user.target"),
            "runs without anyone signed in"
        );
        // The unit is written before it is enabled and started.
        let pos = |f: &dyn Fn(&Step) -> bool| steps.iter().position(f).unwrap();
        let unit_at = pos(
            &|s| matches!(s, Step::WriteFile { path, .. } if path == Path::new(LINUX_SYSTEM_UNIT)),
        );
        let start_at = pos(&|s| s.describe().contains("restart farlink-host.service"));
        assert!(unit_at < start_at);
        // No GDM: nothing to switch.
        let steps = host_linux_plan("https://rd.example.com", "tok", None, &LinuxHost::default());
        assert!(!steps.iter().any(|s| matches!(s, Step::SetIni { .. })));
    }

    #[test]
    fn linux_plan_moves_the_old_user_service_over_keeping_the_computer() {
        let enrolled = crate::config::HostConfig {
            server_url: "https://rd.example.com/".into(),
            enroll_token: None,
            machine_id: Some("m-1".into()),
            secret: Some("s-1".into()),
            install_id: None,
        };
        let here = LinuxHost {
            previous: vec![enrolled.clone()],
            old_user: Some(old_user()),
            gdm: false,
        };
        let steps = host_linux_plan("https://rd.example.com", "tok", Some("inst-2"), &here);
        let cmds = runs(&steps);
        let stop = cmds
            .iter()
            .position(|c| c.contains("/run/user/1000") && c.ends_with("stop farlink-host.service"))
            .unwrap();
        let kill = cmds
            .iter()
            .position(|c| c == "pkill -u ana -x farlink-host")
            .unwrap();
        let start = cmds
            .iter()
            .position(|c| c == "systemctl restart farlink-host.service")
            .unwrap();
        assert!(
            stop < kill && kill < start,
            "the old host is gone before the new one starts"
        );
        assert!(cmds.contains(&"systemctl --global disable farlink-host.service".to_string()));
        assert!(cmds.contains(&format!("rm -f {LINUX_USER_UNIT}")));
        assert!(cmds.contains(&"rm -f /home/ana/.config/farlink/host.json".to_string()));
        let cfg = written_host_config(&steps);
        assert_eq!(cfg.machine_id.as_deref(), Some("m-1"));
        assert_eq!(cfg.secret.as_deref(), Some("s-1"));
        // Another server: a new computer there.
        let cfg = host_config(
            "https://other.example.com",
            "tok",
            None,
            &[enrolled.clone()],
        );
        assert!(!cfg.is_enrolled());
        assert_eq!(cfg.enroll_token.as_deref(), Some("tok"));
        // Not enrolled yet: nothing to keep.
        let fresh = crate::config::HostConfig {
            machine_id: None,
            ..enrolled
        };
        assert!(!host_config("https://rd.example.com", "tok", None, &[fresh]).is_enrolled());
    }

    #[test]
    fn windows_reinstall_keeps_the_computer() {
        let enrolled = crate::config::HostConfig {
            server_url: "https://rd.example.com".into(),
            enroll_token: Some("old".into()),
            machine_id: Some("m-1".into()),
            secret: Some("s-1".into()),
            install_id: Some("inst-1".into()),
        };
        let plan = |previous: &[crate::config::HostConfig]| {
            host_windows_plan(
                "https://rd.example.com/",
                "tok",
                Some("inst-2"),
                Path::new(r"C:\Program Files"),
                Path::new(r"C:\ProgramData"),
                previous,
            )
        };
        // Run again on an enrolled computer: same identity, new install id.
        let steps = plan(&[enrolled.clone()]);
        let cfg = written_host_config(&steps);
        assert_eq!(cfg.machine_id.as_deref(), Some("m-1"));
        assert_eq!(cfg.secret.as_deref(), Some("s-1"));
        assert_eq!(cfg.install_id.as_deref(), Some("inst-2"));
        assert!(
            steps
                .iter()
                .any(|s| s.describe().contains("keeps its place"))
        );
        // First install, or enrolled with another relay: a new computer.
        for previous in [
            vec![],
            vec![crate::config::HostConfig {
                server_url: "https://other.example.com".into(),
                ..enrolled
            }],
        ] {
            let steps = plan(&previous);
            assert!(!written_host_config(&steps).is_enrolled());
            assert!(
                !steps
                    .iter()
                    .any(|s| s.describe().contains("keeps its place"))
            );
        }
    }

    #[test]
    fn linux_uninstall_removes_both_kinds_of_service() {
        let cmds = runs(&host_linux_uninstall_plan());
        assert!(cmds.contains(&"systemctl disable --now farlink-host.service".to_string()));
        assert!(cmds.contains(&"systemctl --global disable farlink-host.service".to_string()));
        assert!(
            cmds.iter()
                .any(|c| c.starts_with("rm -rf /opt/farlink /var/lib/farlink"))
        );
    }

    #[test]
    fn ini_values_are_set_in_their_section() {
        let gdm = "# GDM configuration storage\n\n[daemon]\n# Uncomment the line below to force the login screen to use Xorg\n#WaylandEnable=false\n\n# Enabling automatic login\nAutomaticLoginEnable = true\nAutomaticLogin = velox\n\n[security]\n\n[debug]\n#Enable=true\n";
        let out = with_ini_value(gdm, "daemon", "WaylandEnable", "false").unwrap();
        assert!(out.contains("[daemon]\n# Uncomment the line below to force the login screen to use Xorg\nWaylandEnable=false\n"));
        assert!(out.contains("AutomaticLogin = velox"));
        assert_eq!(
            with_ini_value(&out, "daemon", "WaylandEnable", "false"),
            None,
            "already set"
        );
        // Another value of it, a later duplicate, a missing key, a missing section.
        let out = with_ini_value(
            "[daemon]\nWaylandEnable=true\n",
            "daemon",
            "WaylandEnable",
            "false",
        )
        .unwrap();
        assert_eq!(out, "[daemon]\nWaylandEnable=false\n");
        let out = with_ini_value(
            "[daemon]\n#WaylandEnable=false\nWaylandEnable=true\n[x]\n",
            "daemon",
            "WaylandEnable",
            "false",
        )
        .unwrap();
        assert_eq!(out, "[daemon]\nWaylandEnable=false\n[x]\n");
        let out = with_ini_value(
            "[daemon]\nA=1\n[security]\n",
            "daemon",
            "WaylandEnable",
            "false",
        )
        .unwrap();
        assert_eq!(out, "[daemon]\nA=1\nWaylandEnable=false\n[security]\n");
        let out = with_ini_value("[security]\n", "daemon", "WaylandEnable", "false").unwrap();
        assert_eq!(out, "[security]\n\n[daemon]\nWaylandEnable=false\n");
        // Another section's key of the same name is left alone.
        let out = with_ini_value(
            "[debug]\nWaylandEnable=true\n[daemon]\n",
            "daemon",
            "WaylandEnable",
            "false",
        )
        .unwrap();
        assert_eq!(
            out,
            "[debug]\nWaylandEnable=true\n[daemon]\nWaylandEnable=false\n"
        );
    }

    #[test]
    fn set_ini_step_changes_only_existing_files() {
        let dir = crate::util::unique_temp_dir("farlink-ini");
        let conf = dir.join("custom.conf");
        std::fs::write(&conf, "[daemon]\n#WaylandEnable=false\n").unwrap();
        let step = |path: &Path| Step::SetIni {
            path: path.into(),
            section: "daemon".into(),
            key: "WaylandEnable".into(),
            value: "false".into(),
        };
        execute(&[step(&conf), step(&dir.join("missing.conf"))], false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&conf).unwrap(),
            "[daemon]\nWaylandEnable=false\n"
        );
        assert!(!dir.join("missing.conf").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    fn written_config(steps: &[Step]) -> crate::config::ServerConfig {
        let cfg = steps
            .iter()
            .find_map(|s| match s {
                Step::WriteFile { path, contents, .. } if path.ends_with("config.json") => {
                    Some(contents.clone())
                }
                _ => None,
            })
            .unwrap();
        serde_json::from_str(&cfg).unwrap()
    }

    #[test]
    fn server_plan_needs_valid_domain_and_sets_up_https() {
        assert!(server_linux_plan("not a domain", 443, None, None, None).is_err());
        assert!(server_linux_plan("localhost", 443, None, None, None).is_err());
        let steps = server_linux_plan(
            "remote.example.com",
            443,
            None,
            None,
            Some(Path::new("/tmp/rel")),
        )
        .unwrap();
        let cfg = written_config(&steps);
        assert_eq!(cfg.public_url, "https://remote.example.com");
        assert_eq!(cfg.bind, "0.0.0.0:443");
        assert!(
            matches!(&cfg.tls, crate::config::Tls::Auto { domain, .. } if domain == "remote.example.com")
        );
        assert!(steps.iter().any(|s| matches!(s, Step::CopyDir { .. })));
        assert!(
            server_unit(Path::new("/x")).contains("CAP_NET_BIND_SERVICE"),
            "port 443 without root"
        );
        let cmds = runs(&steps);
        assert!(cmds.contains(&"ufw allow 443/tcp".to_string()));
        assert!(
            !cmds.iter().any(|c| c.contains("80/tcp")),
            "port 80 is left alone"
        );
        assert!(
            steps.iter().any(|s| matches!(s, Step::WriteFile { path, contents, .. }
                if path == Path::new(TCP_WARM_SYSCTL) && contents.contains("net.ipv4.tcp_slow_start_after_idle = 0"))),
            "connections stay at speed after a pause"
        );
        assert!(cmds.contains(&format!("sysctl -p {TCP_WARM_SYSCTL}")));
        assert!(
            !cmds.iter().any(|c| c.contains("apt-get install")),
            "no Caddy any more"
        );
        assert_eq!(cfg.update_from_github, None);
        assert!(
            server_unit(Path::new("/x"))
                .contains("ReadWritePaths=/var/lib/farlink-server /opt/farlink-server")
        );
        assert!(
            cmds.contains(&"chown -R farlink:farlink /opt/farlink-server".to_string()),
            "can replace itself"
        );
        let steps = server_linux_plan("remote.example.com", 443, None, Some("artem/farlink"), None)
            .unwrap();
        assert_eq!(
            written_config(&steps).update_from_github.as_deref(),
            Some("artem/farlink")
        );
        assert!(
            server_linux_plan("remote.example.com", 443, None, Some("not a repo"), None).is_err()
        );
    }

    #[test]
    fn server_plan_on_another_port_needs_certificate_files() {
        let err = server_linux_plan("remote.example.com", 8443, None, None, None).unwrap_err();
        assert!(err.to_string().contains("--tls-cert"), "{err}");
        let files = Some((
            "/etc/ssl/rd/fullchain.pem".into(),
            "/etc/ssl/rd/privkey.pem".into(),
        ));
        let steps = server_linux_plan("remote.example.com", 8443, files, None, None).unwrap();
        let cfg = written_config(&steps);
        assert_eq!(cfg.public_url, "https://remote.example.com:8443");
        assert_eq!(cfg.bind, "0.0.0.0:8443");
        assert!(
            matches!(&cfg.tls, crate::config::Tls::Files { cert, .. } if cert.ends_with("fullchain.pem"))
        );
        let cmds = runs(&steps);
        assert!(cmds.contains(&"ufw allow 8443/tcp".to_string()));
        assert!(
            !cmds
                .iter()
                .any(|c| c.contains("443/tcp") && !c.contains("8443"))
        );
    }

    #[test]
    fn domain_validation() {
        assert!(valid_domain("rd.example.com"));
        assert!(valid_domain("a-b.c.io"));
        assert!(!valid_domain("-bad.com"));
        assert!(!valid_domain("bad..com"));
        assert!(!valid_domain("https://x.com"));
    }

    #[test]
    fn ensure_line_is_idempotent() {
        assert_eq!(with_line("", "import x").unwrap(), "import x\n");
        assert_eq!(with_line("a", "import x").unwrap(), "a\nimport x\n");
        assert!(with_line("a\nimport x\n", "import x").is_none());
    }

    #[test]
    fn execute_writes_files_and_runs_commands() {
        let dir = crate::util::unique_temp_dir("farlink-inst");
        let f = dir.join("deep/conf.txt");
        let steps = vec![
            Step::Mkdir(dir.join("a")),
            Step::WriteFile {
                path: f.clone(),
                contents: "hello".into(),
                mode: Some(0o600),
            },
            Step::EnsureLine {
                path: f.clone(),
                line: "more".into(),
            },
            Step::try_run("this-program-does-not-exist", &[]),
        ];
        execute(&steps, false).unwrap();
        assert!(dir.join("a").is_dir());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "hello\nmore\n");
        let failing = vec![Step::run("this-program-does-not-exist", &[])];
        assert!(execute(&failing, false).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn each_step_reports_its_start_at_once_then_its_time_and_result() {
        let steps = vec![
            Step::run("sh", &["-c", "sleep 0.3"]),
            Step::try_run("sh", &["-c", "exit 4"]),
            Step::run("sh", &["-c", "echo broke >&2; exit 2"]),
        ];
        let mut seen: Vec<String> = Vec::new();
        let mut log = String::new();
        assert!(
            execute_reported(&steps, false, &mut log, &mut |l| seen.push(l.to_string())).is_err()
        );
        // The start went out before the slow step finished.
        assert!(
            seen.iter()
                .any(|l| l.contains("[1/3]") && !l.contains("done in")),
            "{seen:?}"
        );
        let first_done = log.lines().find(|l| l.contains("done in")).unwrap();
        let secs: f64 = first_done.trim()["done in ".len()..]
            .trim_end_matches(" s")
            .parse()
            .unwrap();
        assert!(secs >= 0.3, "{first_done}");
        assert!(
            log.contains("not needed)\n    done in"),
            "ignored failure goes on: {log}"
        );
        assert!(log.contains("    FAILED after "), "{log}");
        assert!(log.contains("broke"), "{log}");
        // Every report is the whole log so far (the failure line included).
        let last = seen.last().unwrap();
        assert!(
            log.starts_with(last.as_str()) && last.contains("FAILED after"),
            "{last}"
        );
    }

    #[test]
    fn live_log_sends_in_order_and_retries_what_failed() {
        use std::sync::{Arc, Mutex};
        let got = Arc::new(Mutex::new(String::new()));
        let fails = Arc::new(Mutex::new(1));
        let (g, f) = (got.clone(), fails.clone());
        let mut live = LiveLog::new(move |text| {
            let mut f = f.lock().unwrap();
            if *f > 0 {
                *f -= 1;
                anyhow::bail!("relay away");
            }
            g.lock().unwrap().push_str(text);
            Ok(())
        });
        let mut log = String::from("one\n");
        live.update(&log);
        std::thread::sleep(Duration::from_millis(100));
        log.push_str("two\n");
        live.update(&log);
        live.update(&log);
        log.push_str("three\n");
        assert!(live.finish(&log, Duration::from_secs(5)));
        assert_eq!(
            *got.lock().unwrap(),
            "one\ntwo\nthree\n",
            "first failure resent, nothing twice"
        );

        // The relay never answers: finish says so (the last part then has it all).
        let live = LiveLog::new(|_| anyhow::bail!("down"));
        assert!(!live.finish("x\n", Duration::from_secs(5)));
        let all = final_install_part("[1/2] a\n", false, false, Duration::from_millis(1500));
        assert!(
            all.starts_with("[1/2] a\n") && all.ends_with("Host installer FAILED after 1.5 s.\n"),
            "{all}"
        );
        assert_eq!(
            final_install_part("[1/2] a\n", true, true, Duration::from_secs(42)),
            "Host installer finished after 42.0 s.\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_hung_program_is_stopped_at_its_time_limit() {
        let started = std::time::Instant::now();
        let steps = vec![
            Step::try_run("sh", &["-c", "echo before; exec sleep 30"]).within(1),
            Step::Note("went on".into()),
        ];
        let mut log = String::new();
        execute_logged(&steps, false, &mut log).unwrap();
        assert!(log.contains("    before\n"), "output so far kept: {log}");
        assert!(log.contains("still running after 1 s"), "{log}");
        assert!(log.contains("went on"), "{log}");
        let needed = vec![Step::run("sh", &["-c", "sleep 30"]).within(1)];
        let err = execute(&needed, false).unwrap_err().to_string();
        assert!(err.contains("still running after 1 s"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn windows_firewall_and_defender_steps_never_hold_up_the_install() {
        let steps = host_windows_plan(
            "https://rd.example.com/",
            "tok123",
            None,
            Path::new(r"C:\Program Files"),
            Path::new(r"C:\ProgramData"),
            &[],
        );
        let cmds = runs(&steps);
        let start = cmds
            .iter()
            .position(|c| c == "sc.exe start FarlinkHost")
            .unwrap();
        for (i, step) in steps.iter().enumerate() {
            let Step::Run {
                program,
                ignore_failure,
                limit,
                ..
            } = step
            else {
                continue;
            };
            if program == "netsh.exe" || program == "powershell.exe" {
                assert!(*ignore_failure, "{}", step.describe());
                assert_eq!(*limit, Duration::from_secs(SECURITY_LIMIT_SECS));
            }
            if program == "netsh.exe" {
                let at = runs(&steps[..=i]).len() - 1;
                assert!(at > start, "firewall after the service runs");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn logged_execute_keeps_steps_output_and_the_error() {
        let dir = crate::util::unique_temp_dir("farlink-inst-log");
        let steps = vec![
            Step::Mkdir(dir.join("a")),
            Step::run("sh", &["-c", "echo out-line; echo err-line >&2"]),
            Step::try_run("sh", &["-c", "exit 3"]),
            Step::Note("almost there".into()),
            Step::run("sh", &["-c", "echo boom >&2; exit 2"]),
            Step::Note("never reached".into()),
        ];
        let mut log = String::new();
        assert!(execute_logged(&steps, false, &mut log).is_err());
        assert!(
            log.contains("[1/6] create folder") || log.contains("[1/6]"),
            "{log}"
        );
        assert!(log.contains("    out-line\n"), "{log}");
        assert!(log.contains("    err-line\n"), "{log}");
        assert!(log.contains("not needed"), "ignored failure noted: {log}");
        assert!(log.contains("    almost there"), "{log}");
        assert!(log.contains("    boom"), "{log}");
        assert!(log.contains("error: `"), "{log}");
        assert!(!log.contains("never reached"));
        // Dry run: only the steps.
        let mut log = String::new();
        execute_logged(&steps[..2], true, &mut log).unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(!dir.join("b").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn log_header_hides_the_token() {
        let args: Vec<String> = [
            "install",
            "--server",
            "https://x.y",
            "--token",
            "SECRET1",
            "--user",
            "ana",
            "--token=SECRET2",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let h = install_log_header(&args, true);
        assert!(!h.contains("SECRET"), "{h}");
        assert!(
            h.contains("--token <install-token> --user ana --token=<install-token>"),
            "{h}"
        );
        assert!(h.contains("Dry run"));
        assert!(h.contains(crate::VERSION));
    }

    #[test]
    fn log_url_is_encoded() {
        let u = install_log_url("https://x.y/", "t o", "id-1234", "host", "ok");
        assert!(
            u.starts_with("https://x.y/install/t%20o/log?id=id-1234&source=host&outcome=ok&host="),
            "{u}"
        );
    }

    #[test]
    fn host_config_written_by_the_installer_carries_the_install_id() {
        for steps in [
            host_linux_plan(
                "https://rd.example.com",
                "tok",
                Some("inst-1234"),
                &LinuxHost::default(),
            ),
            host_windows_plan(
                "https://rd.example.com",
                "tok",
                Some("inst-1234"),
                Path::new(r"C:\Program Files"),
                Path::new(r"C:\ProgramData"),
                &[],
            ),
        ] {
            let json = steps
                .iter()
                .find_map(|s| match s {
                    Step::WriteFile { path, contents, .. } if path.ends_with("host.json") => {
                        Some(contents.clone())
                    }
                    _ => None,
                })
                .unwrap();
            let cfg: crate::config::HostConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(cfg.install_id.as_deref(), Some("inst-1234"));
            assert_eq!(cfg.enroll_token.as_deref(), Some("tok"));
        }
        let json = host_json(&host_config("https://x", "t", None, &[]));
        assert!(!json.contains("install_id"), "nothing written without one");
    }

    #[test]
    fn passwd_lookup() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\nana:x:1000:1000:Ana:/home/ana:/bin/bash\n";
        assert_eq!(uid_of("ana", passwd), Some(1000));
        assert_eq!(uid_of("root", passwd), Some(0));
        assert_eq!(uid_of("bob", passwd), None);
        assert_eq!(
            passwd_entry("ana", passwd),
            Some((1000, PathBuf::from("/home/ana")))
        );
        assert_eq!(passwd_entry("bob", passwd), None);
    }
}
