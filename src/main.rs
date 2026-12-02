//! farlink — desktop app to view and control your computers.
//!
//! ```text
//! farlink                         # normal start
//! farlink https://…/g/TOKEN       # open a temporary link
//! farlink --demo                  # sample computers, no server needed
//! farlink --screenshot out.png    # draw ~120 frames, save the window, exit
//! farlink --tray                  # start hidden in the tray (at login)
//! farlink mcp [--server URL]      # MCP server for AI assistants (stdin/stdout)
//! farlink version                 # print the version and exit
//! ```

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use farlink::util::Args;
use farlink::viewer::{ViewerOptions, run};

fn main() -> eframe::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = Args::parse(std::env::args().skip(1), &["screenshot", "server", "user"]);
    // Asked by the previous version before an update replaces it.
    if args.command() == Some("version") || args.has("version") {
        println!("{}", farlink::VERSION);
        return Ok(());
    }
    run_newer_copy();
    if args.command() == Some("mcp") {
        // stdout carries the protocol: messages go to stderr only.
        if let Err(e) = farlink::mcp::run(&args) {
            eprintln!("farlink mcp: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    let opts = ViewerOptions {
        screenshot: args.get("screenshot").map(Into::into),
        demo: args.has("demo"),
        open_link: args.positional.iter().find(|a| a.contains("/g/")).cloned(),
        start_hidden: args.has("tray"),
    };
    run(opts)
}

/// An app that can't replace its own program file (from the .deb, or in
/// Program Files) keeps newer versions in the user's own folder
/// (`update::user_copy`): start that one while it is newer, and remove it
/// once this program caught up. Not for `version`, which the update asks
/// this very file.
fn run_newer_copy() {
    use farlink::update;
    let (Ok(me), Some(copy)) = (std::env::current_exe(), update::user_copy()) else {
        return;
    };
    let started_by_copy = std::env::var_os(update::LAUNCHER_ENV).is_some();
    match update::launch_choice(&me, &copy, farlink::VERSION, started_by_copy) {
        update::Launch::Copy => {}
        update::Launch::Here { forget } => {
            if forget {
                update::forget_old_copy(&copy, farlink::VERSION);
            }
            return;
        }
    }
    let mut cmd = std::process::Command::new(&copy);
    cmd.args(std::env::args_os().skip(1))
        .env(update::LAUNCHER_ENV, &me);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec(); // only returns on failure: go on as this version
        log::warn!("starting {}: {e}", copy.display());
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => log::warn!("starting {}: {e}", copy.display()),
    }
}
