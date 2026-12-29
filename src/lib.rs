//! Farlink — a small self-hosted remote desktop system.
//!
//! Three programs share this library:
//! * `farlink`        — desktop viewer (egui): one window per remote monitor,
//!   remembered window positions, quality settings, view-only mode.
//! * `farlink-server` — relay + web admin + install links + update feed.
//! * `farlink-host`   — helper on every remote machine. It can only be
//!   controlled (never controls others) and only connects out to the relay.

pub mod activity;
pub mod activity_history;
pub mod announce;
pub mod app_install;
pub mod app_usage;
pub mod audio;
pub mod audit;
pub mod autostart;
pub mod claude_desktop;
pub mod clipboard;
pub mod codec;
pub mod config;
pub mod crypto;
pub mod desktop;
pub mod direct;
pub mod disk_health;
pub mod dns;
pub mod files;
pub mod grants;
pub mod guard;
pub mod host;
pub mod install;
pub mod install_log;
pub mod instance;
pub mod keygrab;
pub mod keys;
pub mod layout;
pub mod linux_service;
pub mod locate;
pub mod mcp;
pub mod memory;
pub mod net;
pub mod notice;
pub mod palette;
pub mod ping;
pub mod power;
pub mod proto;
pub mod quality;
pub mod record;
pub mod server;
pub mod server_update;
pub mod shell;
pub mod stream_test;
pub mod stun;
pub mod sysstat;
pub mod tls;
pub mod tray;
pub mod uninstall;
pub mod update;
pub mod ups;
pub mod util;
pub mod version;
pub mod video;
pub mod viewer;
pub mod wake;

/// Version of all three programs (they are always released together).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Product name shown in windows, services and firewall rules.
pub const PRODUCT: &str = "Farlink";
