//! Messages exchanged between viewer, relay server and host.
//!
//! Control messages are JSON text frames (easy for the browser viewer too).
//! Screen pictures are binary frames: a 20-byte [`TileHeader`] followed by a
//! JPEG or PNG image that browsers and the desktop viewer decode directly.

use crate::quality::Quality;
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

/// One physical monitor on the remote machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u8,
    pub name: String,
    /// Position in the remote virtual desktop (can be negative on Windows).
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn label(&self) -> String {
        format!("Screen {} · {}×{}", self.index + 1, self.width, self.height)
    }
}

/// Short monitor fingerprint so remembered window positions are only reused
/// for the same monitor setup.
pub fn monitor_fingerprint(m: &MonitorInfo) -> String {
    format!("{}:{}x{}@{},{}", m.index, m.width, m.height, m.x, m.y)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Something the viewer's person did with mouse or keyboard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "snake_case")]
pub enum InputEvent {
    /// `x`, `y` are 0..1 inside monitor `mon`.
    MouseMove { mon: u8, x: f32, y: f32 },
    MouseButton {
        mon: u8,
        x: f32,
        y: f32,
        button: MouseButton,
        down: bool,
    },
    /// Wheel steps; positive `dy` scrolls up.
    Scroll { dx: f32, dy: f32 },
    /// A named key (see [`crate::keys`]) pressed or released.
    Key { key: String, down: bool },
    /// Typed text (letters, digits, any language).
    Text { text: String },
    /// Ctrl+Alt+Del (Windows secure attention sequence).
    CtrlAltDel,
    /// Show the remote person a spot: a dot with waves spreading out from
    /// it for a moment (see [`crate::ping`]). `x`, `y` are 0..1 inside `mon`.
    Ping { mon: u8, x: f32, y: f32 },
}

/// Messages inside one viewing session (viewer <-> host, through the relay).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum SessionMsg {
    /// host -> viewer, first message.
    Hello {
        hostname: String,
        os: String,
        version: String,
        monitors: Vec<MonitorInfo>,
        view_only: bool,
        /// This helper can send H.264 video (`Codec::Video`). Missing from
        /// older helpers = no.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        video: bool,
        /// This helper can send the computer's sound ([`SessionMsg::Audio`]).
        /// Missing from older helpers = no.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        audio: bool,
    },
    /// host -> viewer when monitors were added/removed/re-arranged.
    Monitors { monitors: Vec<MonitorInfo> },
    /// host -> viewer, a short notice for the status bar.
    Notice { text: String },
    /// viewer -> host.
    Quality { quality: Quality },
    /// viewer -> host. Dropped by the relay for view-only sessions.
    Input { event: InputEvent },
    /// viewer -> host: picture `seq` fully received (flow control).
    Ack { seq: u32 },
    /// viewer -> host: send every tile again (e.g. after a window reopened).
    Refresh,
    /// relay -> viewer: the session ended (access withdrawn, expired, host left).
    Closed { reason: String },
    /// viewer -> host: only these monitors are on screen; the host stops
    /// capturing the others (saves CPU and bandwidth).
    Watch { monitors: Vec<u8> },
    /// viewer -> relay: switch between watching only and control.
    /// relay -> host: the (checked) new mode.
    SetViewOnly { view_only: bool },
    /// relay -> viewer: the current mode, and whether it may be changed
    /// (`locked` = a view-only temporary link).
    ViewMode { view_only: bool, locked: bool },
    /// viewer -> host: send what this computer plays (`on`), or stop (muted).
    /// Nothing is recorded until a viewer asks. The sound comes as binary
    /// [`AUDIO_MAGIC`] messages (see `crate::audio`). Allowed while
    /// watching only: hearing is part of watching.
    Audio { on: bool },

    // ---- file transfer (control sessions only) ----
    /// viewer -> host: list a folder. Empty path = starting places (drives / home).
    FsList { req: u32, path: String },
    /// host -> viewer.
    FsListing {
        req: u32,
        path: String,
        parent: Option<String>,
        entries: Vec<FsEntry>,
        error: Option<String>,
    },
    /// viewer -> host: send me this file (binary [`FileChunk`]s follow).
    FsDownload { req: u32, path: String },
    /// host -> viewer: a download starts.
    FsBegin { req: u32, name: String, size: u64 },
    /// viewer -> host: a file of `size` bytes follows as [`FileChunk`]s.
    FsUpload {
        req: u32,
        dir: String,
        name: String,
        size: u64,
    },
    /// host -> viewer: `done` bytes of upload `req` are written on the
    /// remote computer (every [`FileChunk::PROGRESS_EVERY`] bytes, not after
    /// the last piece: [`SessionMsg::FsDone`] follows then). What the viewer
    /// has sent can be many MB ahead of this (socket and relay buffers), so
    /// this is how far the upload really got. Older helpers never send it.
    FsProgress { req: u32, done: u64 },
    /// viewer -> host: make a folder.
    FsMkdir { req: u32, path: String },
    /// host -> viewer: an upload / mkdir finished (or a download failed).
    FsDone {
        req: u32,
        path: String,
        error: Option<String>,
    },

    /// Text copied on one side, for the other side's clipboard (both
    /// directions, control sessions only: the relay drops it otherwise).
    Clipboard { text: String },

    // ---- mouse pointer drawn by the viewer ----
    /// viewer -> host: `local` = the viewer draws the mouse pointer itself
    /// (it moves without waiting for the network), so leave it out of the
    /// pictures and send [`SessionMsg::PointerShape`] / [`SessionMsg::Pointer`]
    /// instead. A host that can't do that keeps drawing it into the pictures
    /// and never sends a shape.
    PointerMode { local: bool },
    /// host -> viewer: a pointer shape, sent once per `id`. `rgba` is
    /// base64 of `width * height` straight (not premultiplied) RGBA pixels;
    /// (`hot_x`, `hot_y`) is the point that touches things.
    PointerShape {
        id: u32,
        width: u32,
        height: u32,
        hot_x: u32,
        hot_y: u32,
        rgba: String,
    },
    /// host -> viewer: the pointer's hot spot in virtual-desktop pixels (as
    /// [`MonitorInfo`] positions) and its shape (`0` = hidden).
    Pointer { x: i32, y: i32, shape: u32 },

    /// host -> viewer, about once a second while pictures go out: average
    /// milliseconds per picture to read the screen (`capture_ms`) and to
    /// scale + compress it (`encode_ms`), and the round trip from sending a
    /// picture to its ack arriving (`rtt_ms`; `None` before the first ack).
    /// `pace_fps`: the pictures per second the helper chose itself
    /// (`Quality::auto_fps`; `None` = fixed pace or an older helper).
    Timing {
        capture_ms: f32,
        encode_ms: f32,
        rtt_ms: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pace_fps: Option<f32>,
    },

    // ---- direct (peer-to-peer) path, see `crate::direct` ----
    /// relay -> viewer and host at the start of a session: direct
    /// connections are allowed; ask the relay's STUN answerer on this UDP
    /// port for your public address. Never sent when the relay has them off.
    /// `stun_servers`: more STUN servers (`host:port`) to ask from the same
    /// socket; different answers = a hard NAT, so no hole punching.
    DirectInfo {
        stun_port: u16,
        #[serde(default)]
        stun_servers: Vec<String>,
    },
    /// viewer <-> host through the relay: try me at `addrs` (at most
    /// [`crate::direct::MAX_ADDRS`]); my certificate's SHA-256 is `fp`.
    /// `hard_nat`: my NAT gives every destination its own port (only my
    /// LAN address is offered). A newer `attempt` replaces the direct
    /// connection (if any) and everything about earlier attempts.
    DirectOffer {
        fp: String,
        addrs: Vec<std::net::SocketAddr>,
        #[serde(default)]
        hard_nat: bool,
        /// Which try this is (0 = the first, at the start of the session;
        /// the viewer counts up when it tries again).
        #[serde(default)]
        attempt: u32,
    },
    /// viewer <-> host through the relay: from now on my messages come on
    /// the direct connection (`direct`), or on the relay again (the direct
    /// connection broke). The last message of this direction on the relay
    /// before switching, so nothing arrives out of order.
    PathSwitch { direct: bool },

    // ---- remote shell (the administrator, control sessions only) ----
    /// viewer -> host: run `command` in this session's shell folder
    /// (`bash -c` / `cmd /C` / PowerShell, no terminal: full-screen programs don't work).
    /// `cd <folder>` alone changes the folder. Empty `command`: nothing runs,
    /// the [`SessionMsg::ShellDone`] answer only names the folder. One
    /// command at a time per session. `powershell`: on Windows, run it with
    /// PowerShell instead of cmd (ignored elsewhere).
    ShellRun {
        req: u32,
        command: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        powershell: bool,
    },
    /// viewer -> host: text for the running command's standard input.
    ShellInput { req: u32, text: String },
    /// viewer -> host: stop the running command and what it started.
    ShellStop { req: u32 },
    /// host -> viewer: a piece of the command's output (`err` = standard error).
    ShellOutput {
        req: u32,
        text: String,
        #[serde(default)]
        err: bool,
    },
    /// host -> viewer: the command ended (`code` = its exit code; `None` when
    /// it was stopped or never ran, then `error` says why). `cwd` = the
    /// shell's folder now.
    ShellDone {
        req: u32,
        code: Option<i32>,
        cwd: String,
        error: Option<String>,
    },

    /// host -> relay, always on the relay socket (also while the session
    /// runs on the direct path): something done on this computer, for the
    /// relay's audit log ([`crate::audit`]). Never forwarded to the viewer;
    /// the relay drops it from viewers and the helper ignores it.
    Audit { action: crate::audit::Action },

    /// host -> relay, on the relay socket while the session runs on the
    /// direct path (the relay can't read `Timing` there): the latest
    /// picture -> ack round trip, for the web admin's "Connected now".
    /// Never forwarded; on the relay path the relay reads `Timing` itself.
    Latency { rtt_ms: f32 },
}

/// One entry of a folder listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: u64,
}

impl SessionMsg {
    /// Messages that change or read the remote machine and so are blocked
    /// in view-only sessions.
    pub fn is_control(&self) -> bool {
        matches!(
            self,
            SessionMsg::Input { .. }
                | SessionMsg::FsList { .. }
                | SessionMsg::FsDownload { .. }
                | SessionMsg::FsUpload { .. }
                | SessionMsg::FsMkdir { .. }
                | SessionMsg::Clipboard { .. }
                | SessionMsg::ShellRun { .. }
                | SessionMsg::ShellInput { .. }
                | SessionMsg::ShellStop { .. }
        )
    }

    /// Shell requests from the viewer (handled by [`crate::shell`]): only the
    /// administrator's sessions may send them.
    pub fn is_shell_request(&self) -> bool {
        matches!(
            self,
            SessionMsg::ShellRun { .. }
                | SessionMsg::ShellInput { .. }
                | SessionMsg::ShellStop { .. }
        )
    }
}

impl SessionMsg {
    /// File requests from the viewer (handled by [`crate::files`]).
    pub fn is_file_request(&self) -> bool {
        matches!(
            self,
            SessionMsg::FsList { .. }
                | SessionMsg::FsDownload { .. }
                | SessionMsg::FsUpload { .. }
                | SessionMsg::FsMkdir { .. }
        )
    }
}

pub const FILE_MAGIC: u8 = 0x46; // 'F'
pub const FILE_HEADER_LEN: usize = 6;

/// A piece of a file being transferred (binary message, both directions):
/// `0 'F' | 1..5 request id (LE) | 5 flags (1 = last piece) | data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileChunk {
    pub req: u32,
    pub last: bool,
}

impl FileChunk {
    pub const SIZE: usize = 256 * 1024;
    /// How often a helper reports an upload's progress ([`SessionMsg::FsProgress`]).
    pub const PROGRESS_EVERY: u64 = 1024 * 1024;

    pub fn encode(&self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(FILE_HEADER_LEN + data.len());
        out.push(FILE_MAGIC);
        out.extend_from_slice(&self.req.to_le_bytes());
        out.push(self.last as u8);
        out.extend_from_slice(data);
        out
    }

    pub fn decode(msg: &[u8]) -> Option<(FileChunk, &[u8])> {
        if msg.len() < FILE_HEADER_LEN || msg[0] != FILE_MAGIC {
            return None;
        }
        let req = u32::from_le_bytes([msg[1], msg[2], msg[3], msg[4]]);
        Some((
            FileChunk {
                req,
                last: msg[5] & 1 != 0,
            },
            &msg[FILE_HEADER_LEN..],
        ))
    }
}

pub const AUDIO_MAGIC: u8 = 0x41; // 'A'
pub const AUDIO_HEADER_LEN: usize = 2;
/// [`AUDIO_MAGIC`] format byte: one Opus packet, 48 kHz stereo, 20 ms.
pub const AUDIO_OPUS: u8 = 0;

/// A piece of the remote computer's sound (binary, host -> viewer):
/// `0 'A' | 1 format (`AUDIO_OPUS`) | Opus packet`.
pub fn audio_encode(packet: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + packet.len());
    out.push(AUDIO_MAGIC);
    out.push(AUDIO_OPUS);
    out.extend_from_slice(packet);
    out
}

/// The Opus packet of a sound message (`None`: not one, or a format this
/// program doesn't know).
pub fn audio_decode(msg: &[u8]) -> Option<&[u8]> {
    (msg.len() > AUDIO_HEADER_LEN && msg[0] == AUDIO_MAGIC && msg[1] == AUDIO_OPUS)
        .then(|| &msg[AUDIO_HEADER_LEN..])
}

/// Who opens a session ([`AgentMsg::OpenSession::by`]): told to the person
/// at the computer, never used for permissions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConnectedBy {
    /// An older relay that does not say.
    #[default]
    Unknown,
    /// The administrator; `assistant`: through `farlink mcp` (an AI assistant).
    /// `name`: the administrator account's name (the Name column of the
    /// users page, never the sign-in name); empty for the built-in "admin"
    /// and from older relays.
    Admin {
        #[serde(default)]
        assistant: bool,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        name: String,
    },
    /// A person signed in with their own account (their own computer).
    Person { name: String },
    /// A temporary link; `label` as the administrator named it (may be empty).
    Link {
        #[serde(default)]
        label: String,
    },
}

/// Messages on the host's permanent control connection to the relay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum AgentMsg {
    /// host -> relay. First time a host uses `enroll_token`; afterwards it
    /// presents the `machine_id` + `secret` it was given.
    Register {
        enroll_token: Option<String>,
        machine_id: Option<String>,
        secret: Option<String>,
        hostname: String,
        os: String,
        version: String,
        target: String,
        monitors: Vec<MonitorInfo>,
        /// Installation this helper came from (`HostConfig.install_id`): the
        /// relay links that install's log to the new computer. Only sent
        /// while enrolling; missing from older helpers.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        install_id: Option<String>,
    },
    /// relay -> host after a successful register.
    Registered {
        machine_id: String,
        secret: String,
        name: String,
    },
    /// relay -> host: refused (bad token, machine removed).
    Rejected { reason: String },
    /// relay -> host: someone wants to see this machine; open a session socket.
    /// `shell`: the viewer is the administrator, so the remote shell may be
    /// used (older relays never send it: no shell). `by`: who it is, for the
    /// notice the person at the computer gets (`notice.rs`; older relays:
    /// [`ConnectedBy::Unknown`]).
    OpenSession {
        session_id: String,
        view_only: bool,
        #[serde(default)]
        shell: bool,
        #[serde(default)]
        by: ConnectedBy,
    },
    /// relay -> host: a newer version is published, update now. `force`
    /// (the administrator pressed "Update"): install the published version
    /// even if it is not newer, and report a failure with
    /// [`AgentMsg::UpdateFailed`].
    UpdateAvailable {
        version: String,
        #[serde(default)]
        force: bool,
    },
    /// host -> relay: installing an update did not work (a successful update
    /// restarts the helper, which then registers with its new version).
    /// `log`: the whole story (`update::failure_report`), kept by the relay
    /// with the computer's logs; older helpers send only `error`.
    UpdateFailed {
        version: String,
        error: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        log: String,
    },
    /// host -> relay: monitors changed / still alive, with CPU, memory and
    /// disks (older helpers send no `stats`).
    Heartbeat {
        monitors: Vec<MonitorInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stats: Option<crate::sysstat::SystemStats>,
    },
    /// relay -> host: send small pictures of every screen (the preview of a
    /// computer selected in the list). With `full`: only that monitor, at full
    /// size and lossless when it fits ("Take screenshot"; older helpers ignore
    /// it and answer with the small pictures).
    PreviewRequest {
        req: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        full: Option<u8>,
    },
    /// host -> relay: the answer to [`AgentMsg::PreviewRequest`].
    Preview { req: u32, shots: Vec<PreviewShot> },
    /// relay -> host: show (`on`) or hide the "Locate" tray icon. Sent right
    /// after [`AgentMsg::Registered`] and whenever the administrator switches
    /// it; older relays never send it (no icon), older helpers ignore it.
    Locate { on: bool },
    /// host -> relay: the person at this computer clicked the "Locate" icon:
    /// the computer is highlighted in the list for [`LOCATE_SHOWN_SECS`].
    Located,
    /// relay -> host: the administrators' message for everyone
    /// (`crate::announce`), or `None` = no message (close it). Sent right
    /// after [`AgentMsg::Locate`] on every connection, whenever an
    /// administrator changes it, and when someone confirms it: `confirmed` =
    /// the people (signed-in user names, lowercase) who did, anywhere. Older
    /// helpers ignore it.
    Announce {
        #[serde(default)]
        message: Option<Announcement>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        confirmed: Vec<String>,
    },
    /// host -> relay: `user` (the person signed in at this computer) pressed
    /// OK on the message `id`. Older relays ignore it.
    AnnounceConfirmed { id: String, user: String },
    /// relay -> host: send the Wake-on-LAN packet for another computer in
    /// this LAN (`crate::wake::send`): its network cards `macs`, plus its
    /// networks' broadcast addresses `to`. Older helpers ignore it (the relay
    /// only asks helpers that report their networks).
    Wake {
        macs: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to: Vec<String>,
    },
    /// host -> relay: mouse and keyboard use of the person at this computer
    /// in the last 5 minutes (`crate::activity`), every few seconds when it
    /// changed. Older relays ignore it.
    Activity { mouse: f32, keys: u32 },
    /// host -> relay: finished 10-minute slots of mouse and keyboard use
    /// (`crate::activity::SlotBook`) for the activity history
    /// (`crate::activity_history`), oldest first; slots kept while the relay
    /// was out of reach come on the next connection. Older relays ignore it.
    ActivitySlots { slots: Vec<crate::activity::Slot> },
    /// host -> relay: seconds each program's window was in the foreground
    /// while the person here worked, per day (`crate::app_usage`): what was
    /// added since the last one, every minute; kept while the relay was out
    /// of reach. Older relays ignore it.
    AppUsage {
        times: Vec<crate::app_usage::AppTime>,
    },
    /// host -> relay: the health of the computer's physical disks
    /// (`crate::disk_health`), on connecting and after every new check
    /// (Windows helpers, every 6 h). Older relays ignore it.
    DiskHealth {
        disks: Vec<crate::disk_health::PhysicalDisk>,
    },
    /// host -> relay: the UPSes connected to this computer over USB
    /// (`crate::ups`), on connecting and whenever they change enough (power
    /// cut at once); empty = none (any more). Older relays ignore it.
    Ups { units: Vec<crate::ups::Ups> },
    /// relay -> host: start the UPS's quick self-test (an administrator
    /// asked). Answered with [`AgentMsg::UpsTestDone`]; older helpers ignore
    /// it, so no answer means "update the helper first".
    UpsTest { req: u32 },
    /// host -> relay: the answer to [`AgentMsg::UpsTest`]: `error` = not
    /// started (why), none = started (the result comes with the readings).
    UpsTestDone {
        req: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// host -> relay: this computer is about to go to sleep (Windows said so).
    /// The relay shows it as asleep (a wake signal makes sense) and closes the
    /// connection; older relays ignore it and notice the silence instead.
    Sleeping,
    /// relay -> host: restart or switch off this computer now (an
    /// administrator asked and confirmed). The helper answers with
    /// [`AgentMsg::PowerDone`] once the system took the order; older helpers
    /// ignore it, so no answer means "update the helper first".
    Power { req: u32, action: PowerAction },
    /// host -> relay: the answer to [`AgentMsg::Power`]: `error` = the system
    /// refused (nothing happens), none = it is restarting / shutting down.
    PowerDone {
        req: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// relay -> host: remove the Farlink host from this computer for good
    /// (an administrator asked and typed the computer's name; see
    /// `crate::uninstall`). Older helpers ignore it: no answer.
    Uninstall { req: u32 },
    /// host -> relay: the answer to [`AgentMsg::Uninstall`]: `error` = not
    /// removed (why), none = it is going away now.
    UninstallDone {
        req: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

/// The administrators' message for everyone (`crate::announce`): shown on
/// top of everything, with OK only after `read_secs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    /// New for every message an administrator sends (a changed message is
    /// shown again, also to people who confirmed the one before).
    pub id: String,
    pub title: String,
    pub text: String,
    /// Seconds before OK can be pressed.
    pub read_secs: u32,
    /// When it was sent (Unix seconds).
    pub created: u64,
}

/// What [`AgentMsg::Power`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerAction {
    Restart,
    Shutdown,
}

impl PowerAction {
    /// The audit event and the API path segment.
    pub fn name(self) -> &'static str {
        match self {
            PowerAction::Restart => "restart",
            PowerAction::Shutdown => "shutdown",
        }
    }
}

/// The relay pings every helper's control connection this often (and a helper
/// pings the relay the same way), so a connection that went quiet without
/// closing (sleep, power cut, unplugged cable) is noticed in time.
pub const AGENT_PING_SECS: u64 = 15;
/// Nothing at all heard on a control connection for this many pings (45 s):
/// it is dead, whatever the operating system thinks.
pub const AGENT_SILENT_PINGS: u32 = 3;

/// How long a computer stays highlighted after its "Locate" icon was clicked.
pub const LOCATE_SHOWN_SECS: u64 = 30;

/// Longest side of a preview picture.
pub const PREVIEW_MAX: u32 = 480;

/// A small JPEG of one monitor, for the preview of a selected computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewShot {
    pub index: u8,
    pub width: u32,
    pub height: u32,
    /// Base64 JPEG (a full-size screenshot may be a PNG instead: decoders
    /// look at the bytes).
    pub jpeg: String,
}

/// `GET /api/machines/{id}/preview` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Preview {
    /// Seconds since 1970 when the pictures were taken.
    pub taken: u64,
    pub shots: Vec<PreviewShot>,
}

/// Picture compression of one tile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TileFormat {
    Jpeg = 0,
    Png = 1,
    /// One H.264 frame of the whole monitor plus the parts that changed
    /// (see `crate::video`). Only to viewers that chose `Codec::Video`.
    H264 = 2,
}

pub const TILE_MAGIC: u8 = 0x54; // 'T'
pub const TILE_HEADER_LEN: usize = 20;
/// Flag: last tile of picture `seq`.
pub const FLAG_LAST: u8 = 1;

/// Header in front of every binary picture message (little endian).
///
/// ```text
/// 0 magic 'T' | 1 monitor | 2 format | 3 flags | 4..6 frame width | 6..8 frame height
/// 8..10 x | 10..12 y | 12..14 w | 14..16 h | 16..20 seq
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileHeader {
    pub monitor: u8,
    pub format: TileFormat,
    pub flags: u8,
    /// Size of the whole (scaled) monitor picture this tile belongs to.
    pub frame_w: u16,
    pub frame_h: u16,
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub seq: u32,
}

impl TileHeader {
    pub fn is_last(&self) -> bool {
        self.flags & FLAG_LAST != 0
    }

    pub fn encode(&self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(TILE_HEADER_LEN + data.len());
        out.push(TILE_MAGIC);
        out.push(self.monitor);
        out.push(self.format as u8);
        out.push(self.flags);
        for v in [self.frame_w, self.frame_h, self.x, self.y, self.w, self.h] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(data);
        out
    }

    /// Split a binary message into header and image bytes.
    pub fn decode(msg: &[u8]) -> Option<(TileHeader, &[u8])> {
        if msg.len() < TILE_HEADER_LEN || msg[0] != TILE_MAGIC {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([msg[i], msg[i + 1]]);
        let format = match msg[2] {
            0 => TileFormat::Jpeg,
            1 => TileFormat::Png,
            2 => TileFormat::H264,
            _ => return None,
        };
        let h = TileHeader {
            monitor: msg[1],
            format,
            flags: msg[3],
            frame_w: u16_at(4),
            frame_h: u16_at(6),
            x: u16_at(8),
            y: u16_at(10),
            w: u16_at(12),
            h: u16_at(14),
            seq: u32::from_le_bytes([msg[16], msg[17], msg[18], msg[19]]),
        };
        if h.w == 0
            || h.h == 0
            || h.x as u32 + h.w as u32 > h.frame_w as u32
            || h.y as u32 + h.h as u32 > h.frame_h as u32
        {
            return None;
        }
        Some((h, &msg[TILE_HEADER_LEN..]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tile_header_round_trip() {
        let h = TileHeader {
            monitor: 1,
            format: TileFormat::Png,
            flags: FLAG_LAST,
            frame_w: 1920,
            frame_h: 1080,
            x: 64,
            y: 1016,
            w: 128,
            h: 64,
            seq: 123_456,
        };
        let msg = h.encode(b"hello");
        assert_eq!(msg.len(), TILE_HEADER_LEN + 5);
        let (back, data) = TileHeader::decode(&msg).unwrap();
        assert_eq!(back, h);
        assert!(back.is_last());
        assert_eq!(data, b"hello");
    }

    #[test]
    fn sound_messages_round_trip_and_never_pass_for_pictures_or_files() {
        let msg = audio_encode(&[1, 2, 3]);
        assert_eq!(msg, [AUDIO_MAGIC, AUDIO_OPUS, 1, 2, 3]);
        assert_eq!(audio_decode(&msg), Some(&[1u8, 2, 3][..]));
        assert!(TileHeader::decode(&msg).is_none());
        assert!(FileChunk::decode(&msg).is_none());
        // Empty, unknown format, other messages: not sound.
        assert_eq!(audio_decode(&audio_encode(&[])), None);
        assert_eq!(audio_decode(&[AUDIO_MAGIC, 7, 1]), None);
        assert_eq!(
            audio_decode(
                &FileChunk {
                    req: 1,
                    last: false
                }
                .encode(b"xyz")
            ),
            None
        );
        // The viewer's request, and helpers that never said they can.
        let on = serde_json::to_string(&SessionMsg::Audio { on: true }).unwrap();
        assert_eq!(on, r#"{"t":"audio","on":true}"#);
        assert!(
            !SessionMsg::Audio { on: true }.is_control(),
            "watching only may listen"
        );
        let old = r#"{"t":"hello","hostname":"h","os":"o","version":"0.1.0","monitors":[],"view_only":false}"#;
        let SessionMsg::Hello { audio, .. } = serde_json::from_str(old).unwrap() else {
            panic!()
        };
        assert!(!audio);
    }

    #[test]
    fn tile_header_rejects_garbage() {
        assert!(TileHeader::decode(b"short").is_none());
        let mut bad = TileHeader {
            monitor: 0,
            format: TileFormat::Jpeg,
            flags: 0,
            frame_w: 100,
            frame_h: 100,
            x: 90,
            y: 0,
            w: 20,
            h: 10,
            seq: 1,
        }
        .encode(&[]);
        assert!(TileHeader::decode(&bad).is_none(), "tile outside frame");
        bad[0] = b'X';
        assert!(TileHeader::decode(&bad).is_none());
    }

    #[test]
    fn json_messages_round_trip() {
        let msgs = vec![
            SessionMsg::Input {
                event: InputEvent::MouseButton {
                    mon: 1,
                    x: 0.5,
                    y: 0.25,
                    button: MouseButton::Left,
                    down: true,
                },
            },
            SessionMsg::Input {
                event: InputEvent::Key {
                    key: "Enter".into(),
                    down: false,
                },
            },
            SessionMsg::Input {
                event: InputEvent::CtrlAltDel,
            },
            SessionMsg::Ack { seq: 9 },
            SessionMsg::Refresh,
            SessionMsg::Closed {
                reason: "Access withdrawn".into(),
            },
            SessionMsg::Timing {
                capture_ms: 4.5,
                encode_ms: 9.25,
                rtt_ms: Some(31.0),
                pace_fps: Some(12.5),
            },
            SessionMsg::Timing {
                capture_ms: 0.0,
                encode_ms: 0.0,
                rtt_ms: None,
                pace_fps: None,
            },
            SessionMsg::DirectInfo {
                stun_port: 3478,
                stun_servers: vec!["stun.cloudflare.com:3478".into()],
            },
            SessionMsg::DirectOffer {
                fp: "ab01".into(),
                addrs: vec![
                    "192.168.1.5:40000".parse().unwrap(),
                    "203.0.113.4:61000".parse().unwrap(),
                ],
                hard_nat: false,
                attempt: 2,
            },
            SessionMsg::PathSwitch { direct: true },
        ];
        for m in msgs {
            let s = serde_json::to_string(&m).unwrap();
            let back: SessionMsg = serde_json::from_str(&s).unwrap();
            assert_eq!(back, m);
        }
        let s = serde_json::to_string(&SessionMsg::Ack { seq: 3 }).unwrap();
        assert_eq!(
            s, r#"{"t":"ack","seq":3}"#,
            "browser viewer relies on this shape"
        );
    }

    #[test]
    fn ping_is_control_input_in_the_shape_browsers_send() {
        let ping = SessionMsg::Input {
            event: InputEvent::Ping {
                mon: 1,
                x: 0.5,
                y: 0.25,
            },
        };
        // web/viewer.js sends exactly this.
        let from_browser = r#"{"t":"input","event":{"k":"ping","mon":1,"x":0.5,"y":0.25}}"#;
        assert_eq!(
            serde_json::from_str::<SessionMsg>(from_browser).unwrap(),
            ping
        );
        assert_eq!(serde_json::to_string(&ping).unwrap(), from_browser);
        assert!(ping.is_control(), "view-only viewers can't ping");
    }

    #[test]
    fn file_chunks_round_trip() {
        let c = FileChunk {
            req: 77,
            last: true,
        };
        let msg = c.encode(b"abc");
        assert_eq!(FileChunk::decode(&msg), Some((c, &b"abc"[..])));
        assert!(
            FileChunk::decode(b"T12345").is_none(),
            "picture tiles are not file chunks"
        );
        assert!(FileChunk::decode(b"F1").is_none());
    }

    #[test]
    fn only_input_is_control() {
        assert!(
            SessionMsg::FsList {
                req: 1,
                path: "/".into()
            }
            .is_control(),
            "view-only can't browse files"
        );
        assert!(
            SessionMsg::FsUpload {
                req: 1,
                dir: "/".into(),
                name: "a".into(),
                size: 1
            }
            .is_control()
        );
        assert!(!SessionMsg::Watch { monitors: vec![0] }.is_control());
        assert!(
            SessionMsg::Input {
                event: InputEvent::Text { text: "x".into() }
            }
            .is_control()
        );
        assert!(!SessionMsg::Refresh.is_control());
        assert!(
            !SessionMsg::Quality {
                quality: Quality::default()
            }
            .is_control()
        );
    }

    #[test]
    fn preview_messages_round_trip() {
        let shot = PreviewShot {
            index: 1,
            width: 480,
            height: 270,
            jpeg: "/9j/".into(),
        };
        let msgs = [
            AgentMsg::PreviewRequest { req: 5, full: None },
            AgentMsg::PreviewRequest {
                req: 6,
                full: Some(1),
            },
            AgentMsg::Preview {
                req: 5,
                shots: vec![shot.clone()],
            },
        ];
        for m in msgs {
            let s = serde_json::to_string(&m).unwrap();
            assert_eq!(serde_json::from_str::<AgentMsg>(&s).unwrap(), m);
        }
        assert_eq!(
            serde_json::to_string(&AgentMsg::PreviewRequest { req: 5, full: None }).unwrap(),
            r#"{"t":"preview_request","req":5}"#
        );
        // Older relays ask without `full`.
        assert_eq!(
            serde_json::from_str::<AgentMsg>(r#"{"t":"preview_request","req":5}"#).unwrap(),
            AgentMsg::PreviewRequest { req: 5, full: None }
        );
        let p = Preview {
            taken: 1,
            shots: vec![shot],
        };
        assert_eq!(
            serde_json::from_str::<Preview>(&serde_json::to_string(&p).unwrap()).unwrap(),
            p
        );
    }

    #[test]
    fn agent_register_json() {
        let m = AgentMsg::Register {
            enroll_token: Some("abc".into()),
            machine_id: None,
            secret: None,
            hostname: "pc".into(),
            os: "Windows".into(),
            version: "0.1.0".into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: vec![],
            install_id: Some("0d8c2f6e-1111".into()),
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.starts_with(r#"{"t":"register""#));
        assert_eq!(serde_json::from_str::<AgentMsg>(&s).unwrap(), m);
    }
}
